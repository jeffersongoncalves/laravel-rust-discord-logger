use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tracing::Level;

use crate::layer::{Gate, Record};
use crate::{DiscordLoggerConfig, Outgoing};

const EMBED_MAX: usize = 6000;
const FIELD_VALUE_MAX: usize = 1024;
const DESCRIPTION_MAX: usize = 4000;
const PLACEHOLDER: &str = "[REDACTED]";

/// Masks secrets in field values and free text.
pub struct Redactor {
    keys: Vec<String>,
    patterns: Vec<Regex>,
}

impl Redactor {
    #[must_use]
    pub fn new(config: &DiscordLoggerConfig) -> Self {
        // The webhook token is always masked, whatever the configured patterns.
        static WEBHOOK_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)(?<safe>discord(?:app)?\.com/api(?:/v\d+)?/webhooks/\d+/)[\w-]+")
                .expect("valid pattern")
        });
        Self {
            keys: config.redact.iter().map(|key| key.to_lowercase()).collect(),
            patterns: std::iter::once(WEBHOOK_TOKEN.clone())
                // ponytail: invalid custom patterns are skipped, not fatal.
                .chain(
                    config
                        .redact_value_patterns
                        .iter()
                        .filter_map(|pattern| Regex::new(pattern).ok()),
                )
                .collect(),
        }
    }

    /// Mask matches of the value patterns, keeping a `(?<safe>..)` group.
    #[must_use]
    pub fn text(&self, value: &str) -> String {
        self.patterns
            .iter()
            .fold(value.to_owned(), |text, pattern| {
                pattern
                    .replace_all(&text, |caps: &regex::Captures<'_>| {
                        format!(
                            "{}{PLACEHOLDER}",
                            caps.name("safe").map_or("", |safe| safe.as_str())
                        )
                    })
                    .into_owned()
            })
    }

    /// Mask a field: by key fragment, else by value patterns.
    #[must_use]
    pub fn field(&self, key: &str, value: &str) -> String {
        let key = key.to_lowercase();
        if self
            .keys
            .iter()
            .any(|needle| !needle.is_empty() && key.contains(needle.as_str()))
        {
            PLACEHOLDER.to_owned()
        } else {
            self.text(value)
        }
    }
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        value.to_owned()
    } else {
        value
            .chars()
            .take(max - 1)
            .chain(std::iter::once('…'))
            .collect()
    }
}

fn color(level: Level) -> u32 {
    match level {
        Level::ERROR => 0x00E7_4C3C,
        Level::WARN => 0x00F1_C40F,
        Level::INFO => 0x0034_98DB,
        _ => 0x0060_7D8B,
    }
}

fn emoji(level: Level) -> &'static str {
    match level {
        Level::ERROR => "🚨",
        Level::WARN => "⚠️",
        Level::INFO => "ℹ️",
        _ => "🐛",
    }
}

/// The webhook JSON body for a record (`repeats` > 0 makes it a dedup summary).
#[must_use]
pub fn payload(
    record: &Record,
    repeats: u32,
    config: &DiscordLoggerConfig,
    redactor: &Redactor,
) -> Value {
    let name = config.name.as_deref().unwrap_or("Log");
    let mut title = format!("{} {} · {name}", emoji(record.level), record.level);
    if repeats > 0 {
        title = format!("🔁 occurred {}× · {title}", repeats + 1);
    }
    let description = truncate(&redactor.text(&record.message), DESCRIPTION_MAX);

    let mut fields = Vec::new();
    let location = match (&record.file, record.line) {
        (Some(file), Some(line)) => format!("{} @ {file}:{line}", record.target),
        _ => record.target.clone(),
    };
    fields.push(json!({ "name": "Location", "value": truncate(&location, FIELD_VALUE_MAX) }));
    if !record.fields.is_empty() {
        let context: serde_json::Map<String, Value> = record
            .fields
            .iter()
            .map(|(key, value)| (key.clone(), Value::String(redactor.field(key, value))))
            .collect();
        let pretty = serde_json::to_string_pretty(&context).unwrap_or_default();
        let block = format!("```\n{}\n```", truncate(&pretty, FIELD_VALUE_MAX - 8));
        fields.push(json!({ "name": "Context", "value": block }));
    }

    // Drop fields from the end until the embed fits Discord's 6000-char limit.
    let mut used = title.chars().count() + description.chars().count();
    fields.retain(|field| {
        let size = field["name"].as_str().map_or(0, |s| s.chars().count())
            + field["value"].as_str().map_or(0, |s| s.chars().count());
        used += size;
        used <= EMBED_MAX
    });

    let mut body = json!({
        "username": name,
        "embeds": [{
            "title": title,
            "description": description,
            "color": color(record.level),
            "timestamp": laravel::time::Timestamp::now().to_string(),
            "fields": fields,
        }],
    });
    if let Some(mention) = config.mentions.get(&record.level).filter(|_| repeats == 0) {
        body["content"] = json!(mention);
        body["allowed_mentions"] = json!({ "parse": ["everyone", "roles", "users"] });
    }
    body
}

/// Background task: send queued records and close dedup windows every second.
pub(crate) async fn deliver(
    mut receiver: mpsc::Receiver<Outgoing>,
    gate: Arc<Gate>,
    config: DiscordLoggerConfig,
) {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build();
    let Ok(client) = client else {
        eprintln!("[discord-logger] could not build the HTTP client; Discord delivery is off");
        return;
    };
    let redactor = Redactor::new(&config);
    let mut tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        let outgoing = tokio::select! {
            message = receiver.recv() => match message {
                Some(message) => vec![message],
                None => return,
            },
            _ = tick.tick() => gate
                .expired(Instant::now())
                .into_iter()
                .map(|(record, repeats)| Outgoing::Summary { record, repeats })
                .collect(),
        };
        for message in outgoing {
            let (record, repeats) = match message {
                Outgoing::Record(record) => (record, 0),
                Outgoing::Summary { record, repeats } => (record, repeats),
            };
            if let Some(url) = config.webhook_for(record.level) {
                send(
                    &client,
                    url,
                    &payload(&record, repeats, &config, &redactor),
                    &redactor,
                )
                .await;
            }
        }
    }
}

/// POST with retries: 429 honours `Retry-After`, 5xx/network back off, other 4xx give up.
async fn send(client: &reqwest::Client, url: &str, body: &Value, redactor: &Redactor) {
    let body = body.to_string();
    for backoff in [1, 5, 15, 0] {
        let response = client
            .post(url)
            .header("content-type", "application/json")
            .body(body.clone())
            .send()
            .await;
        let wait = match response {
            Ok(response) if response.status().is_success() => return,
            Ok(response) if response.status().as_u16() == 429 => response
                .headers()
                .get("retry-after")
                .and_then(|value| value.to_str().ok()?.parse::<f64>().ok())
                .map_or(backoff, |seconds| seconds.ceil().clamp(1.0, 60.0) as u64),
            Ok(response) if response.status().is_client_error() => {
                eprintln!(
                    "[discord-logger] {} rejected the message: HTTP {}",
                    redactor.text(url),
                    response.status()
                );
                return;
            }
            Ok(_) | Err(_) => backoff,
        };
        if wait == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    eprintln!(
        "[discord-logger] gave up sending to {} after retries",
        redactor.text(url)
    );
}
