use std::sync::Arc;
use std::time::{Duration, Instant};

use laravel_rust_discord_logger::{
    DiscordLayer, DiscordLoggerConfig, Gate, Grouping, Outgoing, Record, Redactor, fingerprint,
    payload,
};
use tokio::sync::mpsc;
use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

fn record(message: &str, line: u32) -> Record {
    Record {
        level: Level::ERROR,
        target: "app::billing".into(),
        file: Some("src/billing.rs".into()),
        line: Some(line),
        message: message.into(),
        fields: vec![],
    }
}

#[test]
fn normalized_messages_share_a_fingerprint() {
    let a = record("User 123 not found", 1);
    let b = record("User 456 not found", 2);
    assert_eq!(
        fingerprint(&a, Grouping::Message, true),
        fingerprint(&b, Grouping::Message, true)
    );
    assert_ne!(
        fingerprint(&a, Grouping::Message, false),
        fingerprint(&b, Grouping::Message, false)
    );
    assert_ne!(
        fingerprint(&a, Grouping::Callsite, true),
        fingerprint(&b, Grouping::Callsite, true)
    );
}

#[test]
fn gate_deduplicates_within_the_window_and_summarizes_repeats() {
    let gate = Gate::new(&DiscordLoggerConfig::default());
    let now = Instant::now();
    let r = record("boom", 1);

    assert!(gate.allow(1, &r, now));
    assert!(!gate.allow(1, &r, now + Duration::from_secs(10)));
    assert!(!gate.allow(1, &r, now + Duration::from_secs(20)));
    assert!(gate.expired(now + Duration::from_secs(30)).is_empty());

    let closed = gate.expired(now + Duration::from_secs(61));
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].1, 2);
    assert!(
        gate.allow(1, &r, now + Duration::from_secs(62)),
        "new window"
    );
}

#[test]
fn gate_rate_limits_globally_and_per_fingerprint() {
    let gate = Gate::new(&DiscordLoggerConfig {
        dedup_window: Duration::ZERO,
        rate_limit_global: 3,
        rate_limit_per_fingerprint: 2,
        ..DiscordLoggerConfig::default()
    });
    let now = Instant::now();
    let r = record("boom", 1);

    assert!(gate.allow(1, &r, now));
    assert!(gate.allow(1, &r, now));
    assert!(!gate.allow(1, &r, now), "per-fingerprint cap");
    assert!(gate.allow(2, &r, now));
    assert!(!gate.allow(3, &r, now), "global cap");
    assert!(
        gate.allow(3, &r, now + Duration::from_secs(60)),
        "next minute"
    );
}

#[test]
fn redacts_keys_values_and_the_webhook_token() {
    let redactor = Redactor::new(&DiscordLoggerConfig::default());
    assert_eq!(redactor.field("user_password", "hunter2"), "[REDACTED]");
    assert_eq!(
        redactor.field("auth", "Bearer abc.def"),
        "Bearer [REDACTED]"
    );
    assert_eq!(
        redactor.text("https://discord.com/api/webhooks/123/s3cr3t-token failed"),
        "https://discord.com/api/webhooks/123/[REDACTED] failed"
    );
    assert_eq!(
        redactor.text("GET /cb?token=abc&page=2"),
        "GET /cb?token=[REDACTED]&page=2"
    );
}

#[test]
fn payload_has_title_mention_and_redacted_context() {
    let mut config = DiscordLoggerConfig {
        name: Some("Shop".into()),
        ..DiscordLoggerConfig::default()
    };
    config.mentions.insert(Level::ERROR, "@here".into());
    let redactor = Redactor::new(&config);
    let mut r = record("Payment failed", 42);
    r.fields = vec![
        ("order_id".into(), "7".into()),
        ("api_key".into(), "xyz".into()),
    ];

    let body = payload(&r, 0, &config, &redactor);
    let embed = &body["embeds"][0];
    assert_eq!(embed["title"], "🚨 ERROR · Shop");
    assert_eq!(embed["description"], "Payment failed");
    assert_eq!(
        embed["fields"][0]["value"],
        "app::billing @ src/billing.rs:42"
    );
    let context = embed["fields"][1]["value"].as_str().unwrap();
    assert!(context.contains("\"order_id\": \"7\""));
    assert!(context.contains("[REDACTED]") && !context.contains("xyz"));
    assert_eq!(body["content"], "@here");

    let summary = payload(&r, 4, &config, &redactor);
    assert!(
        summary["embeds"][0]["title"]
            .as_str()
            .unwrap()
            .starts_with("🔁 occurred 5×")
    );
    assert!(summary.get("content").is_none(), "summaries don't ping");
}

#[test]
fn layer_queues_events_at_or_above_the_level_once_per_group() {
    let config = DiscordLoggerConfig {
        webhook_url: Some("https://discord.com/api/webhooks/1/x".into()),
        ..DiscordLoggerConfig::default()
    };
    let (sender, mut receiver) = mpsc::channel(16);
    let layer = DiscordLayer::new(config.clone(), Arc::new(Gate::new(&config)), sender);
    let subscriber = tracing_subscriber::registry().with(layer);

    tracing::subscriber::with_default(subscriber, || {
        tracing::warn!("below the level");
        for id in 0..3 {
            tracing::error!(user_id = id, password = "x", "User {id} not found");
        }
    });

    let Ok(Outgoing::Record(record)) = receiver.try_recv() else {
        panic!("expected one record");
    };
    assert_eq!(record.message, "User 0 not found");
    assert!(record.fields.iter().any(|(key, _)| key == "user_id"));
    assert!(receiver.try_recv().is_err(), "repeats are deduplicated");
}
