//! Send Laravel for Rust logs to Discord.
//!
//! A `tracing` layer with error grouping, deduplication (plus a "occurred N×" summary), rate
//! limiting, redaction, per-level webhooks and mentions, and background delivery with 429/5xx
//! retries. Without a webhook URL it registers nothing, so local and test runs stay silent.

mod discord;
mod layer;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::config::{Config, Env};
use laravel::container::{Container, Registrar};
use laravel::foundation::ServiceProvider;
use tokio::sync::mpsc;
use tracing::Level;

pub use discord::{Redactor, payload};
pub use layer::{DiscordLayer, Gate, Grouping, Record, fingerprint};

/// Package config. Env vars set the common fields; override the rest in `with_config`.
#[derive(Debug, Clone)]
pub struct DiscordLoggerConfig {
    /// `LOG_DISCORD_WEBHOOK_URL`. Empty = nothing is sent.
    pub webhook_url: Option<String>,
    /// Lowest level sent. `LOG_DISCORD_LEVEL`, default `error`.
    pub level: Level,
    /// Shown in the embed title and as the webhook username. Defaults to `APP_NAME`.
    pub name: Option<String>,
    /// What makes two events "the same error".
    pub grouping: Grouping,
    /// Strip numbers, UUIDs and hashes from messages before grouping.
    pub normalize: bool,
    /// Only the first event of a group is sent within this window. `DISCORD_LOGGER_DEDUP_WINDOW`
    /// (seconds), default 60, 0 = off.
    pub dedup_window: Duration,
    /// Send "🔁 occurred N×" when a window with repeats closes.
    pub dedup_summary: bool,
    /// Max messages per minute app-wide. `DISCORD_LOGGER_RATE_LIMIT`, default 30, 0 = unlimited.
    pub rate_limit_global: u32,
    /// Max messages per minute for one group, default 5, 0 = unlimited.
    pub rate_limit_per_fingerprint: u32,
    /// Route a level to its own webhook.
    pub webhooks: HashMap<Level, String>,
    /// Ping someone for a level, e.g. `@here` or `<@&role_id>`.
    pub mentions: HashMap<Level, String>,
    /// Case-insensitive field-name fragments whose values are masked.
    pub redact: Vec<String>,
    /// Regexes matched against values and the message; a `(?<safe>..)` group is kept.
    pub redact_value_patterns: Vec<String>,
    /// Event targets never sent (prefix match). The HTTP stack is always ignored.
    pub ignore_targets: Vec<String>,
}

impl Default for DiscordLoggerConfig {
    fn default() -> Self {
        Self {
            webhook_url: None,
            level: Level::ERROR,
            name: None,
            grouping: Grouping::Callsite,
            normalize: true,
            dedup_window: Duration::from_secs(60),
            dedup_summary: true,
            rate_limit_global: 30,
            rate_limit_per_fingerprint: 5,
            webhooks: HashMap::new(),
            mentions: HashMap::new(),
            redact: [
                "password",
                "secret",
                "token",
                "authorization",
                "api_key",
                "apikey",
            ]
            .map(String::from)
            .to_vec(),
            redact_value_patterns: vec![
                r"(?i)(?<safe>bearer\s+)[a-z0-9._~+/=-]+".into(),
                r"eyJ[\w-]+\.[\w-]+\.[\w-]+".into(),
                r"(?i)(?<safe>[?&](?:token|key|secret|signature|password)=)[^&\s]+".into(),
            ],
            ignore_targets: Vec::new(),
        }
    }
}

impl DiscordLoggerConfig {
    /// The webhook for a level, falling back to `webhook_url`.
    #[must_use]
    pub fn webhook_for(&self, level: Level) -> Option<&str> {
        self.webhooks
            .get(&level)
            .or(self.webhook_url.as_ref())
            .map(String::as_str)
            .filter(|url| !url.is_empty())
    }

    fn enabled(&self) -> bool {
        self.webhook_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
            || self.webhooks.values().any(|url| !url.is_empty())
    }
}

/// What the worker sends.
#[derive(Debug)]
pub enum Outgoing {
    Record(Record),
    Summary { record: Record, repeats: u32 },
}

/// Holds the receiving end until `boot` starts the delivery task on the runtime.
struct Worker {
    receiver: Mutex<Option<mpsc::Receiver<Outgoing>>>,
    gate: Arc<Gate>,
    config: DiscordLoggerConfig,
}

/// Registers the Discord layer when a webhook is configured.
pub struct DiscordLoggerServiceProvider;

impl ServiceProvider for DiscordLoggerServiceProvider {
    fn config(&self, config: &mut Config, env: &Env) {
        let defaults = DiscordLoggerConfig::default();
        config.set(DiscordLoggerConfig {
            webhook_url: env
                .get::<String>("LOG_DISCORD_WEBHOOK_URL")
                .filter(|url| !url.is_empty()),
            level: env.get("LOG_DISCORD_LEVEL").unwrap_or(defaults.level),
            dedup_window: env
                .get("DISCORD_LOGGER_DEDUP_WINDOW")
                .map_or(defaults.dedup_window, Duration::from_secs),
            rate_limit_global: env
                .get("DISCORD_LOGGER_RATE_LIMIT")
                .unwrap_or(defaults.rate_limit_global),
            ..defaults
        });
    }

    fn register(&self, app: &mut Registrar) {
        let mut config = app.config().section::<DiscordLoggerConfig>().clone();
        if !config.enabled() {
            return;
        }
        if config.name.is_none() {
            config.name = Some(app.config().app.name.clone());
        }

        // ponytail: bounded queue, events past 256 pending are dropped (rate limit keeps it far below).
        let (sender, receiver) = mpsc::channel(256);
        let gate = Arc::new(Gate::new(&config));
        app.logging()
            .layer(DiscordLayer::new(config.clone(), Arc::clone(&gate), sender));
        app.instance(Worker {
            receiver: Mutex::new(Some(receiver)),
            gate,
            config,
        });
    }

    async fn boot(&self, app: &Container) -> laravel::Result<()> {
        if !app.config().section::<DiscordLoggerConfig>().enabled() {
            return Ok(());
        }
        let worker = app.resolve::<Worker>().await?;
        let receiver = worker.receiver.lock().expect("worker lock").take();
        if let Some(receiver) = receiver {
            tokio::spawn(discord::deliver(
                receiver,
                Arc::clone(&worker.gate),
                worker.config.clone(),
            ));
        }
        Ok(())
    }
}
