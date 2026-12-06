//! Typed wrapper around the six arena tools of the MCP server.
//!
//! The important part here is *adaptivity*: the argument names of
//! `arena_preview_formula` / `arena_submit_turn` are not pinned down by the
//! specification, so every call tries a list of plausible spellings
//! (`formula`, `expression`, `equation`, …) and remembers the one the server
//! accepted. Rotating to the next spelling only happens when the error looks
//! like an argument/schema problem, so a network hiccup is not mistaken for a
//! protocol mismatch.

use std::collections::HashMap;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use crate::config::Config;
use crate::game::geo::Point;
use crate::game::schema::{self, ToolSchema};
use crate::game::state::ArenaState;
use crate::mcp::payload::{self, Payload};
use crate::mcp::{McpClient, ToolInfo};

/// Possible argument names for the bot name in `arena_join`.
const NAME_KEYS: &[&str] = &["name", "nickname", "player_name", "bot_name"];

/// Result of `arena_preview_formula`, normalised.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewOutcome {
    /// The formula is expected to hit the target.
    pub hit: bool,
    /// The trajectory is expected to hit an obstacle.
    pub blocked: bool,
    /// Distance to the target when the server reports it.
    pub distance: Option<f64>,
    /// Free-form explanation (or the raw payload when nothing matched).
    pub detail: Option<String>,
}

impl PreviewOutcome {
    /// `true` when the shot should be submitted.
    pub fn is_usable(&self) -> bool {
        self.hit && !self.blocked
    }
}

/// Arena API client.
#[derive(Debug, Clone)]
pub struct ArenaApi {
    client: McpClient,
    bot_name: String,
    name_key: usize,
    /// Argument variants the server already accepted, per tool.
    preferred: HashMap<String, usize>,
    /// Input schemas published by `tools/list`, per tool.
    schemas: HashMap<String, ToolSchema>,
    aims: u64,
    hits: u64,
}

impl ArenaApi {
    /// Creates the client from the configuration.
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            client: McpClient::new(config)?,
            bot_name: config.bot_name.clone(),
            name_key: 0,
            preferred: HashMap::new(),
            schemas: HashMap::new(),
            aims: 0,
            hits: 0,
        })
    }

    /// Session id assigned by the server (useful in logs).
    pub fn session_id(&self) -> Option<&str> {
        self.client.session_id()
    }

    /// Number of previewed formulas and confirmed hits so far.
    pub fn statistics(&self) -> (u64, u64) {
        (self.aims, self.hits)
    }

    /// Runs `initialize`, `notifications/initialized` and `tools/list`.
    pub async fn handshake(&mut self) -> Result<Vec<ToolInfo>> {
        self.client.initialize().await?;
        let tools = self.client.list_tools().await?;
        if tools.is_empty() {
            tracing::warn!("сервер не объявил ни одного инструмента — продолжаю по именам");
        }
        Ok(tools)
    }

    /// Remembers the `inputSchema` of every tool so arguments can be built the
    /// way the server declares them.
    pub fn apply_tools(&mut self, tools: &[ToolInfo]) {
        for tool in tools {
            let schema = ToolSchema::from_tool(tool);
            if !schema.is_empty() {
                tracing::debug!(
                    tool = %tool.name,
                    schema = %trim(&tool.input_schema, 1200),
                    "схема аргументов инструмента"
                );
            }
            self.schemas.insert(tool.name.clone(), schema);
        }
    }

    /// `true` when the server offers the given tool.
    pub fn has_tool(&self, name: &str) -> bool {
        self.schemas.contains_key(name)
    }

    /// Joins the arena.
    pub async fn join(&mut self) -> Result<Value> {
        let mut last_error = None;
        for offset in 0..=NAME_KEYS.len() {
            // the last attempt uses an empty object, which the specification allows
            let index = (self.name_key + offset) % NAME_KEYS.len();
            let arguments = if offset == NAME_KEYS.len() {
                json!({})
            } else {
                json!({ NAME_KEYS[index]: self.bot_name })
            };
            match self
                .client
                .call_tool_payload("arena_join", arguments.clone())
                .await
            {
                Ok(value) => {
                    self.name_key = index;
                    tracing::info!(
                        arguments = %arguments,
                        response = %trim(&value, 300),
                        "arena_join выполнен"
                    );
                    return Ok(value);
                }
                Err(err) => {
                    if !looks_like_argument_error(&err) {
                        return Err(err).map_err(|err| err.context("arena_join"));
                    }
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("arena_join: не удалось подобрать аргументы")))
    }

    /// Fetches and parses the current arena state.
    pub async fn state(&mut self) -> Result<ArenaState> {
        let payload = self
            .client
            .call_tool_payload("arena_state", json!({}))
            .await?;
        Ok(ArenaState::parse(&payload))
    }

    /// Simulates a shot with `arena_preview_formula`.
    pub async fn preview(&mut self, formula: &str) -> Result<PreviewOutcome> {
        self.aims += 1;
        let variants = schema::formula_variants(self.schemas.get("arena_preview_formula"), formula);
        let value = self
            .call_variants("arena_preview_formula", variants)
            .await?;
        let outcome = parse_preview(&value);
        if outcome.is_usable() {
            self.hits += 1;
        }
        tracing::debug!(
            formula,
            hit = outcome.hit,
            blocked = outcome.blocked,
            detail = outcome.detail.as_deref().unwrap_or(""),
            "preview"
        );
        Ok(outcome)
    }

    /// Submits a shot as the final action of the turn.
    pub async fn submit_shot(&mut self, formula: &str) -> Result<Value> {
        let variants = schema::shoot_variants(self.schemas.get("arena_submit_turn"), formula);
        let value = self.call_variants("arena_submit_turn", variants).await?;
        tracing::info!(formula, response = %trim(&value, 200), "выстрел отправлен");
        Ok(value)
    }

    /// Moves the character to `point` (`arena_move_to`).
    pub async fn move_to(&mut self, point: Point) -> Result<Value> {
        let variants =
            schema::move_to_variants(self.schemas.get("arena_move_to"), point.x, point.y);
        let value = self.call_variants("arena_move_to", variants).await?;
        tracing::info!(to = %point, response = %trim(&value, 200), "перемещение");
        Ok(value)
    }

    /// Submits a move as the final action of the turn.
    pub async fn submit_move(&mut self, point: Point) -> Result<Value> {
        let variants =
            schema::submit_move_variants(self.schemas.get("arena_submit_turn"), point.x, point.y);
        let value = self.call_variants("arena_submit_turn", variants).await?;
        tracing::info!(to = %point, response = %trim(&value, 200), "перемещение отправлено");
        Ok(value)
    }

    /// Asks the server to respawn a knocked-out bot (`arena_respawn`).
    pub async fn respawn(&mut self) -> Result<Value> {
        let value = self
            .client
            .call_tool_payload("arena_respawn", json!({}))
            .await?;
        tracing::info!(response = %trim(&value, 200), "arena_respawn выполнен");
        Ok(value)
    }

    /// Fetches the leaderboard (advertisement of the bot's existence in logs).
    pub async fn leaderboard(&mut self) -> Result<Value> {
        self.client
            .call_tool_payload("arena_leaderboard", json!({}))
            .await
    }

    /// Calls `tool` with the first argument variant the server accepts.
    ///
    /// Variants are ordered "most likely first" (schema-derived ones before the
    /// hard-coded fallbacks); the accepted index is remembered so later turns go
    /// straight to it.
    async fn call_variants(&mut self, tool: &str, variants: Vec<Value>) -> Result<Value> {
        if variants.is_empty() {
            return Err(anyhow!("{tool}: нет ни одного варианта аргументов"));
        }
        let remembered = self.preferred.get(tool).copied().unwrap_or(0);
        let start = remembered.min(variants.len() - 1);
        let mut last_error = None;
        for offset in 0..variants.len() {
            let index = (start + offset) % variants.len();
            let arguments = variants[index].clone();
            match self.client.call_tool_payload(tool, arguments.clone()).await {
                Ok(value) => {
                    if index != remembered {
                        tracing::info!(
                            tool,
                            arguments = %trim(&arguments, 200),
                            "сервер принял этот вариант аргументов"
                        );
                    }
                    self.preferred.insert(tool.to_string(), index);
                    return Ok(value);
                }
                Err(err) => {
                    if !looks_like_argument_error(&err) {
                        return Err(err).with_context(|| tool.to_string());
                    }
                    tracing::warn!(
                        tool,
                        arguments = %trim(&arguments, 200),
                        error = %format!("{err:#}"),
                        "аргументы не приняты, пробую следующий вариант"
                    );
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("{tool}: не удалось подобрать аргументы")))
    }
}

/// Reads a flag that may also be encoded as a non-empty array or object
/// (`"hit": {"id": "ai:…"}` or `"hits": ["ai:…"]`).
fn truthy(root: &Value, keys: &[&str]) -> Option<bool> {
    let value = payload::lookup(root, keys)?;
    match value {
        Value::Null => Some(false),
        Value::Array(items) => Some(!items.is_empty()),
        Value::Object(map) => Some(!map.is_empty()),
        other => payload::boolean(other),
    }
}

/// Normalises a preview payload.
pub fn parse_preview(value: &Value) -> PreviewOutcome {
    let payload = Payload::from_tool_result(value);
    let root = payload.value();

    let hit_keys = [
        "hit",
        "hits",
        "is_hit",
        "hit_target",
        "hits_target",
        "target_hit",
        "will_hit",
        "would_hit",
        "on_target",
        "intersects_target",
        "reachable",
        "valid",
    ];
    let blocked_keys = [
        "blocked",
        "collision",
        "collides",
        "obstacle_hit",
        "hit_obstacle",
        "wall_hit",
        "intersects_obstacle",
        "stopped",
    ];

    let blocked = truthy(root, &blocked_keys).unwrap_or(false)
        || truthy(root, &["obstacle", "obstacles_hit"]).unwrap_or(false);
    let hit = match truthy(root, &hit_keys) {
        Some(flag) => flag,
        None => {
            // Last resort: the server answered with free text only.
            let text = root.to_string().to_ascii_lowercase();
            let positive = ["on target", "hit target", "will hit", "попал", "hit: true"]
                .iter()
                .any(|word| text.contains(word));
            positive && !text.contains("miss")
        }
    };
    let distance = payload::number_in(
        root,
        &[
            "distance",
            "distance_to_target",
            "miss_distance",
            "deviation",
            "error",
        ],
    );
    let detail = payload::string_in(
        root,
        &[
            "message",
            "reason",
            "status",
            "result",
            "text",
            "explanation",
        ],
    );

    tracing::debug!(
        hit,
        blocked,
        raw = %trim(root, 500),
        "ответ arena_preview_formula"
    );

    PreviewOutcome {
        hit: hit && !blocked,
        blocked,
        distance,
        detail: detail.or_else(|| Some(trim(root, 200))),
    }
}

/// Heuristic: does this error look like "wrong argument name / schema"?
pub fn looks_like_argument_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    [
        "argument",
        "param",
        "schema",
        "field",
        "property",
        "unknown",
        "missing",
        "required",
        "expected",
        "invalid",
        "validation",
        "additional propert",
        "-32602",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Shortens a JSON value for log output.
fn trim(value: &Value, limit: usize) -> String {
    crate::mcp::jsonrpc::truncate(&value.to_string(), limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_explicit_hits() {
        let outcome = parse_preview(&json!({"hit": true, "blocked": false, "distance": 0.2}));
        assert!(outcome.is_usable());
        assert_eq!(outcome.distance, Some(0.2));
    }

    #[test]
    fn parses_alternative_flag_names() {
        let outcome = parse_preview(&json!({"hits_target": "yes", "collision": "no"}));
        assert!(outcome.is_usable());

        let blocked = parse_preview(&json!({"hit": true, "obstacle_hit": true}));
        assert!(!blocked.is_usable());
        assert!(blocked.blocked);
    }

    #[test]
    fn parses_mcp_envelopes() {
        let raw = json!({
            "content": [{"type": "text", "text": "{\"hit\": true, \"status\": \"ok\"}"}]
        });
        let outcome = parse_preview(&raw);
        assert!(outcome.hit);
        assert_eq!(outcome.detail.as_deref(), Some("ok"));
        // a bare "success" only means the preview was computed, not that it hits
        let vague = json!({"content": [{"type": "text", "text": "{\"success\": true}"}]});
        assert!(!parse_preview(&vague).hit);
    }

    #[test]
    fn missing_flags_mean_no_hit() {
        let outcome = parse_preview(&json!({"trajectory": [[0, 0], [1, 1]]}));
        assert!(!outcome.hit);
        assert!(!outcome.blocked);
        assert!(outcome.detail.is_some());
    }

    #[test]
    fn argument_errors_are_recognised() {
        let err = anyhow!("tools/call: ошибка: missing required argument `formula`");
        assert!(looks_like_argument_error(&err));
        let network = anyhow!("сетевая ошибка при обращении к MCP-серверу");
        assert!(!looks_like_argument_error(&network));
        let timeout = anyhow!("истёк таймаут 30000 мс");
        assert!(!looks_like_argument_error(&timeout));
    }

    #[test]
    fn trimming_bounds_log_output() {
        let value = json!({"long": "x".repeat(1000)});
        assert!(trim(&value, 20).chars().count() <= 21);
    }
}
