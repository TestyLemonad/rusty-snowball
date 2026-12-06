//! Runtime configuration.
//!
//! Everything is read from the environment (optionally seeded by a `.env`
//! file), so the binary can run unchanged inside Docker, systemd or a shell.
//! Lookup is abstracted behind [`Config::from_lookup`] to keep the parsing
//! logic unit-testable without touching the process environment.

use std::time::Duration;

use anyhow::{Context, Result};

/// Default MCP endpoint of the Snow Geek-Battle arena.
pub const DEFAULT_ENDPOINT: &str = "https://snowgeekbattle.ru/api/v1/mcp";
/// Default MCP protocol revision negotiated during `initialize`.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// Fully resolved bot configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// MCP endpoint (`MCP_ENDPOINT`).
    pub endpoint: String,
    /// Bearer token (`MCP_TOKEN`, required).
    pub token: String,
    /// Nickname passed to `arena_join` (`BOT_NAME`).
    pub bot_name: String,
    /// Protocol revision sent in `initialize` / `MCP-Protocol-Version`.
    pub protocol_version: String,
    /// Per-request HTTP timeout (`REQUEST_TIMEOUT_SECS`).
    pub request_timeout: Duration,
    /// Pause between `arena_state` polls (`POLL_INTERVAL_MS`).
    pub poll_interval: Duration,
    /// How many formulas may be validated with `arena_preview_formula`
    /// per turn (`MAX_PREVIEWS`).
    pub max_previews: usize,
    /// Stop after this many turns; `None` runs forever (`MAX_TURNS`).
    pub max_turns: Option<u64>,
    /// Do not submit anything, only log the decision (`DRY_RUN`).
    pub dry_run: bool,
    /// Exponential backoff settings for transport errors.
    pub retry: RetrySettings,
}

/// Backoff parameters shared by every network call.
#[derive(Debug, Clone, Copy)]
pub struct RetrySettings {
    /// Total attempts (including the first one).
    pub max_attempts: u32,
    /// Delay before the second attempt.
    pub base_delay: Duration,
    /// Upper bound for a single delay.
    pub max_delay: Duration,
}

impl Default for RetrySettings {
    fn default() -> Self {
        Self {
            max_attempts: 6,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(15),
        }
    }
}

impl Config {
    /// Reads the configuration from the process environment.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Reads the configuration from an arbitrary key/value source.
    ///
    /// `lookup` returns `None` for unset variables, mirroring
    /// [`std::env::var`] without forcing a [`std::env::VarError`] on the caller.
    pub fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let token = non_empty(lookup("MCP_TOKEN")).context(
            "переменная окружения MCP_TOKEN не задана — получите токен на \
             https://snowgeekbattle.ru/arena и добавьте MCP_TOKEN=... в .env",
        )?;
        if token.to_ascii_lowercase().starts_with("your_") {
            anyhow::bail!(
                "MCP_TOKEN выглядит как заглушка из .env.example ({token}) — \
                 подставьте настоящий токен арены"
            );
        }

        let endpoint =
            non_empty(lookup("MCP_ENDPOINT")).unwrap_or_else(|| DEFAULT_ENDPOINT.to_string());
        if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
            anyhow::bail!(
                "MCP_ENDPOINT должен начинаться с http:// или https://, получено: {endpoint}"
            );
        }

        let request_timeout =
            duration_secs(lookup("REQUEST_TIMEOUT_SECS"), 30, "REQUEST_TIMEOUT_SECS")?;
        let poll_interval = duration_ms(lookup("POLL_INTERVAL_MS"), 2_000, "POLL_INTERVAL_MS")?;
        let max_previews = number(lookup("MAX_PREVIEWS"), 12, "MAX_PREVIEWS")? as usize;
        let max_turns = match number(lookup("MAX_TURNS"), 0, "MAX_TURNS")? {
            0 => None,
            turns => Some(turns),
        };

        let retry = RetrySettings {
            max_attempts: number(lookup("RETRY_MAX_ATTEMPTS"), 6, "RETRY_MAX_ATTEMPTS")?.max(1)
                as u32,
            base_delay: duration_ms(lookup("RETRY_BASE_MS"), 500, "RETRY_BASE_MS")?,
            max_delay: duration_ms(lookup("RETRY_MAX_MS"), 15_000, "RETRY_MAX_MS")?,
        };

        Ok(Self {
            endpoint,
            token,
            bot_name: non_empty(lookup("BOT_NAME")).unwrap_or_else(|| "rusty-snowball".to_string()),
            protocol_version: non_empty(lookup("MCP_PROTOCOL_VERSION"))
                .unwrap_or_else(|| DEFAULT_PROTOCOL_VERSION.to_string()),
            request_timeout,
            poll_interval,
            max_previews: max_previews.max(1),
            max_turns,
            dry_run: flag(lookup("DRY_RUN"), false, "DRY_RUN")?,
            retry,
        })
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn number(value: Option<String>, default: u64, name: &str) -> Result<u64> {
    match non_empty(value) {
        None => Ok(default),
        Some(raw) => raw.parse::<u64>().with_context(|| {
            format!("{name} должен быть целым неотрицательным числом, получено: {raw}")
        }),
    }
}

fn duration_secs(value: Option<String>, default: u64, name: &str) -> Result<Duration> {
    let secs = number(value, default, name)?;
    if secs == 0 {
        anyhow::bail!("{name} должен быть больше нуля");
    }
    Ok(Duration::from_secs(secs))
}

fn duration_ms(value: Option<String>, default: u64, name: &str) -> Result<Duration> {
    let ms = number(value, default, name)?;
    if ms == 0 {
        anyhow::bail!("{name} должен быть больше нуля");
    }
    Ok(Duration::from_millis(ms))
}

/// Parses the usual "truthy" spellings of a boolean environment variable.
fn flag(value: Option<String>, default: bool, name: &str) -> Result<bool> {
    match non_empty(value) {
        None => Ok(default),
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            other => Err(anyhow::anyhow!(
                "{name} должен быть одним из 1/0/true/false/yes/no/on/off, получено: {other}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg_from(pairs: &[(&str, &str)]) -> Result<Config> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Config::from_lookup(|key| map.get(key).cloned())
    }

    #[test]
    fn minimal_configuration_uses_defaults() {
        let cfg = cfg_from(&[("MCP_TOKEN", "secret")]).expect("config");
        assert_eq!(cfg.token, "secret");
        assert_eq!(cfg.endpoint, DEFAULT_ENDPOINT);
        assert_eq!(cfg.bot_name, "rusty-snowball");
        assert_eq!(cfg.max_previews, 12);
        assert_eq!(cfg.max_turns, None);
        assert!(!cfg.dry_run);
        assert_eq!(cfg.retry.max_attempts, 6);
    }

    #[test]
    fn missing_token_is_a_readable_error() {
        let err = cfg_from(&[]).expect_err("token is required");
        let text = format!("{err:#}");
        assert!(text.contains("MCP_TOKEN"), "{text}");
    }

    #[test]
    fn placeholder_token_is_rejected() {
        let err = cfg_from(&[("MCP_TOKEN", "your_token_here")]).expect_err("placeholder");
        assert!(format!("{err:#}").contains("заглушка"));
    }

    #[test]
    fn overrides_are_parsed() {
        let cfg = cfg_from(&[
            ("MCP_TOKEN", "secret"),
            ("BOT_NAME", " snowman "),
            ("MAX_TURNS", "5"),
            ("MAX_PREVIEWS", "3"),
            ("DRY_RUN", "yes"),
            ("POLL_INTERVAL_MS", "1500"),
            ("MCP_ENDPOINT", "http://localhost:8080/mcp"),
        ])
        .expect("config");
        assert_eq!(cfg.bot_name, "snowman");
        assert_eq!(cfg.max_turns, Some(5));
        assert_eq!(cfg.max_previews, 3);
        assert!(cfg.dry_run);
        assert_eq!(cfg.poll_interval, Duration::from_millis(1500));
        assert_eq!(cfg.endpoint, "http://localhost:8080/mcp");
    }

    #[test]
    fn invalid_values_are_reported_with_the_variable_name() {
        let err =
            cfg_from(&[("MCP_TOKEN", "secret"), ("MAX_PREVIEWS", "many")]).expect_err("bad number");
        assert!(format!("{err:#}").contains("MAX_PREVIEWS"));

        let err =
            cfg_from(&[("MCP_TOKEN", "secret"), ("DRY_RUN", "sometimes")]).expect_err("bad flag");
        assert!(format!("{err:#}").contains("DRY_RUN"));

        let err =
            cfg_from(&[("MCP_TOKEN", "secret"), ("MCP_ENDPOINT", "ftp://x")]).expect_err("bad url");
        assert!(format!("{err:#}").contains("MCP_ENDPOINT"));
    }
}
