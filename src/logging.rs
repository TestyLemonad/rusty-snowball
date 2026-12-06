//! Conversational-friendly, dependency-free logging setup.
//!
//! `tracing-subscriber` only ships the `fmt` layer here, so the `EnvFilter`
//! directive language is replaced by a tiny parser that understands the two
//! forms that matter in practice:
//!
//! * `RUST_LOG=debug`                  — global level
//! * `RUST_LOG=warn,rusty_snowball=debug` — global level plus our own crate

use tracing::Level;
use tracing_subscriber::fmt;

/// Crate name as it shows up in `tracing` targets (`rusty_snowball`).
const CRATE_TARGET: &str = "rusty_snowball";

/// Installs the global subscriber. Safe to call once per process.
pub fn init() {
    let level = filter_from_env(std::env::var("RUST_LOG").ok().as_deref());
    let subscriber = fmt()
        .with_max_level(level)
        .with_target(true)
        .with_level(true)
        .compact();
    // `try_init` keeps us panic-free if a subscriber is already installed
    // (e.g. when `init()` is called from an integration test).
    let _ = subscriber.try_init();
    tracing::debug!(level = %level, "tracing initialised");
}

/// Resolves the effective level from a `RUST_LOG`-style directive string.
///
/// Unknown directives are ignored; the default level is [`Level::INFO`].
pub fn filter_from_env(value: Option<&str>) -> Level {
    let Some(raw) = value else {
        return Level::INFO;
    };

    let mut global = None;
    let mut own = None;
    for directive in raw.split(',') {
        let directive = directive.trim();
        if directive.is_empty() {
            continue;
        }
        let (target, level) = match directive.split_once('=') {
            Some((target, level)) => (Some(target.trim()), level.trim()),
            None => (None, directive),
        };
        let Some(level) = parse_level(level) else {
            continue;
        };
        match target {
            Some(target) if target.replace('-', "_") == CRATE_TARGET => own = Some(level),
            Some(_) => {}
            None => global = Some(level),
        }
    }

    own.or(global).unwrap_or(Level::INFO)
}

fn parse_level(value: &str) -> Option<Level> {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" => None,
        "error" => Some(Level::ERROR),
        "warn" | "warning" => Some(Level::WARN),
        "info" => Some(Level::INFO),
        "debug" => Some(Level::DEBUG),
        "trace" => Some(Level::TRACE),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_info() {
        assert_eq!(filter_from_env(None), Level::INFO);
        assert_eq!(filter_from_env(Some("")), Level::INFO);
        assert_eq!(filter_from_env(Some("nonsense")), Level::INFO);
    }

    #[test]
    fn parses_plain_levels_case_insensitively() {
        assert_eq!(filter_from_env(Some("DEBUG")), Level::DEBUG);
        assert_eq!(filter_from_env(Some(" warn ")), Level::WARN);
        assert_eq!(filter_from_env(Some("trace")), Level::TRACE);
    }

    #[test]
    fn crate_target_wins_over_global() {
        assert_eq!(
            filter_from_env(Some("warn,rusty_snowball=debug")),
            Level::DEBUG
        );
        assert_eq!(filter_from_env(Some("debug,hyper=warn")), Level::DEBUG);
        assert_eq!(
            filter_from_env(Some("rusty-snowball=trace,info")),
            Level::TRACE
        );
    }

    #[test]
    fn foreign_targets_do_not_override_the_global_level() {
        assert_eq!(filter_from_env(Some("info,hyper=debug")), Level::INFO);
    }
}
