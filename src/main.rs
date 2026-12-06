//! `rusty-snowball` — autonomous bot for the Snow Geek-Battle AI Arena.
//!
//! The bot speaks the official MCP Streamable HTTP protocol:
//! `initialize` → `notifications/initialized` → `tools/list` → `arena_join`,
//! then it plays turn by turn: read `arena_state`, pick a target, validate a
//! trajectory with `arena_preview_formula`, submit it with `arena_submit_turn`
//! (or reposition with `arena_move_to` when every curve is blocked).

use std::process::ExitCode;

use anyhow::Result;

use rusty_snowball::bot::Bot;
use rusty_snowball::config::Config;
use rusty_snowball::logging;

#[tokio::main]
async fn main() -> ExitCode {
    // `.env` is optional: variables may come from Docker/systemd directly.
    dotenvy::dotenv().ok();
    logging::init();

    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %format!("{err:#}"), "бот остановлен с ошибкой");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let config = Config::from_env()?;
    tracing::info!(
        version = rusty_snowball::VERSION,
        endpoint = %config.endpoint,
        bot_name = %config.bot_name,
        protocol = %config.protocol_version,
        dry_run = config.dry_run,
        max_previews = config.max_previews,
        "запуск rusty-snowball"
    );

    Bot::new(config)?.run().await
}
