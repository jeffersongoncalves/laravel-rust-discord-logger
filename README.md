![Laravel Rust Discord Logger](banners/laravel-rust-discord-logger.png)

# Laravel Rust Discord Logger

[![Release](https://img.shields.io/github/v/release/jeffersongoncalves/laravel-rust-discord-logger?style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-discord-logger/releases)
[![Tests](https://img.shields.io/github/actions/workflow/status/jeffersongoncalves/laravel-rust-discord-logger/tests.yml?branch=main&label=tests&style=flat-square)](https://github.com/jeffersongoncalves/laravel-rust-discord-logger/actions/workflows/tests.yml)
[![License](https://img.shields.io/github/license/jeffersongoncalves/laravel-rust-discord-logger?style=flat-square)](LICENSE.md)

Send [Laravel for Rust](https://laravel.com/rust) logs to Discord — built for production: **error grouping**, **deduplication** with a summary, **rate limiting**, **redaction**, **per-level webhooks and mentions**, and **background delivery** with 429/5xx retries. Without a webhook URL it registers nothing, so local and test runs stay silent.

Rust port of [jeffersongoncalves/laravel-discord-logger](https://github.com/jeffersongoncalves/laravel-discord-logger).

> Laravel for Rust is in beta (0.x). This crate follows it and may break with it until 1.0.

## Installation

```toml
[dependencies]
laravel-rust-discord-logger = { git = "https://github.com/jeffersongoncalves/laravel-rust-discord-logger" }
```

Register the provider in `src/app.rs`:

```rust
Application::configure()
    .with_providers(|providers| {
        providers.add(laravel_rust_discord_logger::DiscordLoggerServiceProvider);
    })
```

```dotenv
LOG_DISCORD_WEBHOOK_URL=https://discord.com/api/webhooks/xxx/yyy
```

Every `tracing` event at or above the level is sent:

```rust
tracing::error!(order_id = order.id, "Payment failed");
```

## Configuration

| Env | Default | Meaning |
|---|---|---|
| `LOG_DISCORD_WEBHOOK_URL` | — | Webhook. Empty = nothing is sent |
| `LOG_DISCORD_LEVEL` | `error` | Lowest level sent (`trace`, `debug`, `info`, `warn`, `error`) |
| `DISCORD_LOGGER_DEDUP_WINDOW` | `60` | Seconds; only the first event of a group is sent per window. `0` = off |
| `DISCORD_LOGGER_RATE_LIMIT` | `30` | Max messages per minute app-wide. `0` = unlimited |

Everything else lives in `DiscordLoggerConfig`, overridden in the application's config:

```rust
use laravel_rust_discord_logger::{DiscordLoggerConfig, Grouping};
use tracing::Level;

Application::configure()
    .with_config(|config, _| {
        let discord = config.section_mut::<DiscordLoggerConfig>();
        discord.grouping = Grouping::LevelMessage;
        discord.webhooks.insert(Level::ERROR, "https://discord.com/api/webhooks/alerts/zzz".into());
        discord.mentions.insert(Level::ERROR, "<@&123456789012345678>".into()); // role
        discord.redact.push("cpf".into());
    })
```

## How it works

- **Grouping** — `Callsite` *(default: level + file + line of the log call)*, `Message`, or `LevelMessage`. With `normalize` on, numbers, UUIDs and hashes are stripped first, so `User 123 not found` and `User 456 not found` group together.
- **Deduplication** — within the window only the first event of a group is sent; repeats are counted and, when the window closes, one `🔁 occurred N×` summary is sent (`dedup_summary`).
- **Rate limiting** — `rate_limit_global` and `rate_limit_per_fingerprint` per minute.
- **Background delivery** — the layer never blocks: events go to a bounded queue drained by a Tokio task started at boot. 429 honours `Retry-After`, 5xx and network errors back off (1s, 5s, 15s), other 4xx (deleted webhook, bad token) give up. Failures are written to stderr, never back into the log, so Discord can't log about itself.
- **Redaction** — field names containing `password`, `secret`, `token`, `authorization`, `api_key`, `apikey` are masked; value patterns catch `Bearer` tokens, JWTs and `?token=` query strings in values and in the message. The webhook token is always masked.
- **Mentions** — `allowed_mentions` is set, so `@here`, roles and users actually ping. Summaries never ping.

Not ported yet from the PHP package: runtime context (request/job/command fields), the stacktrace attachment, the fallback channel, and the test command.

## Testing

```bash
cargo test
```

## License

The MIT License (MIT). See [LICENSE](LICENSE.md).
