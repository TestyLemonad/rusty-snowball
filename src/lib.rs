//! `rusty-snowball` — autonomous bot for the Snow Geek-Battle AI Arena.
//!
//! The crate is split into three layers:
//!
//! | module | responsibility |
//! |---|---|
//! | [`mcp`] | JSON-RPC 2.0 over MCP Streamable HTTP (TLS, SSE, sessions) |
//! | [`game`] | state parsing, target choice, trajectory math, turn strategy |
//! | [`bot`] | the autonomous loop with retries and re-joins |
//!
//! Everything is configured through the environment, see [`config`].

pub mod bot;
pub mod config;
pub mod game;
pub mod logging;
pub mod mcp;
pub mod retry;

/// Version reported to the MCP server and in logs.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
