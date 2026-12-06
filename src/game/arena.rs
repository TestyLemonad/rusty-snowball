//! Typed wrapper around the six arena tools of the MCP server.
//!
//! The important part here is *adaptivity*: the argument names of
//! `arena_preview_formula` / `arena_submit_turn` are not pinned down by the
//! specification, so every call tries a list of plausible spellings
//! (`formula`, `expression`, `equation`, …) and remembers the one the server
//! accepted. Rotating to the next spelling only happens when the error looks
//! like an argument/schema problem, so a network hiccup is not mistaken for a
//! protocol mismatch.

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use crate::config::Config;
use crate::game::geo::Point;
use crate::game::state::ArenaState;
use crate::mcp::payload::{self, Payload};
use crate::mcp::{McpClient, ToolInfo};

/// Possible argument names for a formula.
const FORMULA_KEYS: &[&str] = &["formula", "expression", "equation", "function"];
/// Possible argument names for the action selector.
const ACTION_KEYS: &[&str] = &["action", "type", "kind", "turn_action"];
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
    formula_key: usize,
    action_key: usize,
    name_key: usize,
    move_key: usize,
    aims: u64,
    hits: u64,
}

impl ArenaApi {
    /// Creates the client from the configuration.
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            client: McpClient::new(config)?,
            bot_name: config.bot_name.clone(),
            formula_key: 0,
            action_key: 0,
            name_key: 0,
            move_key: 0,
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
        let value = self
            .call_with_keys(
                "arena_preview_formula",
                FORMULA_KEYS,
                |key| json!({ key: formula }),
                Token::Formula,
            )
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
        let formula_key = FORMULA_KEYS[self.formula_key];
        let value = self
            .call_with_keys(
                "arena_submit_turn",
                ACTION_KEYS,
                |key| {
                    let mut arguments = json!({ key: "shoot" });
                    arguments[formula_key] = json!(formula);
                    arguments
                },
                Token::Action,
            )
            .await?;
        tracing::info!(formula, response = %trim(&value, 200), "выстрел отправлен");
        Ok(value)
    }

    /// Moves the character to `point` (`arena_move_to`).
    pub async fn move_to(&mut self, point: Point) -> Result<Value> {
        let alternatives = [
            json!({ "x": point.x, "y": point.y }),
            json!({ "pos_x": point.x, "pos_y": point.y }),
            json!({ "target": { "x": point.x, "y": point.y } }),
        ];
        let mut last_error = None;
        for offset in 0..alternatives.len() {
            let index = (self.move_key + offset) % alternatives.len();
            match self
                .client
                .call_tool_payload("arena_move_to", alternatives[index].clone())
                .await
            {
                Ok(value) => {
                    self.move_key = index;
                    tracing::info!(to = %point, response = %trim(&value, 200), "перемещение");
                    return Ok(value);
                }
                Err(err) => {
                    if !looks_like_argument_error(&err) {
                        return Err(err);
                    }
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("arena_move_to: не удалось подобрать аргументы")))
    }

    /// Submits a move as the final action of the turn.
    pub async fn submit_move(&mut self, point: Point) -> Result<Value> {
        let value = self
            .call_with_keys(
                "arena_submit_turn",
                ACTION_KEYS,
                |key| json!({ key: "move", "x": point.x, "y": point.y }),
                Token::Action,
            )
            .await?;
        tracing::info!(to = %point, response = %trim(&value, 200), "перемещение отправлено");
        Ok(value)
    }

    /// Fetches the leaderboard (advertisement of the bot's existence in logs).
    pub async fn leaderboard(&mut self) -> Result<Value> {
        self.client
            .call_tool_payload("arena_leaderboard", json!({}))
            .await
    }

    async fn call_with_keys<F>(
        &mut self,
        tool: &str,
        keys: &'static [&'static str],
        build: F,
        token: Token,
    ) -> Result<Value>
    where
        F: Fn(&'static str) -> Value,
    {
        let current = match token {
            Token::Formula => self.formula_key,
            Token::Action => self.action_key,
        };
        let mut last_error = None;
        for offset in 0..keys.len() {
            let index = (current + offset) % keys.len();
            let arguments = build(keys[index]);
            match self.client.call_tool_payload(tool, arguments.clone()).await {
                Ok(value) => {
                    if index != current {
                        tracing::info!(
                            tool,
                            argument = keys[index],
                            "сервер принял другой вариант имени аргумента"
                        );
                    }
                    match token {
                        Token::Formula => self.formula_key = index,
                        Token::Action => self.action_key = index,
                    }
                    return Ok(value);
                }
                Err(err) => {
                    if !looks_like_argument_error(&err) {
                        return Err(err).with_context(|| tool.to_string());
                    }
                    tracing::debug!(
                        tool,
                        argument = keys[index],
                        error = %format!("{err:#}"),
                        "аргумент не принят, пробую следующий вариант"
                    );
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow!("{tool}: не удалось подобрать имена аргументов")))
    }
}

/// Which remembered argument name a call should use.
#[derive(Clone, Copy)]
enum Token {
    Formula,
    Action,
}

/// Normalises a preview payload.
pub fn parse_preview(value: &Value) -> PreviewOutcome {
    let payload = Payload::from_tool_result(value);
    let root = payload.value();

    let hit = payload::bool_in(
        root,
        &[
            "hit",
            "hits",
            "is_hit",
            "hit_target",
            "hits_target",
            "target_hit",
            "success",
            "valid",
            "intersects_target",
            "would_hit",
        ],
    );
    let blocked = payload::bool_in(
        root,
        &[
            "blocked",
            "collision",
            "collides",
            "obstacle_hit",
            "hit_obstacle",
            "wall_hit",
            "intersects_obstacle",
            "stopped",
        ],
    );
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

    // Some servers only report whether an obstacle was in the way.
    let blocked = blocked
        .or_else(|| payload::bool_in(root, &["obstacle", "obstacles_hit"]))
        .unwrap_or(false);

    PreviewOutcome {
        hit: hit.unwrap_or(false) && !blocked,
        blocked,
        distance,
        detail: detail.or_else(|| Some(trim(root, 200))),
    }
}

/// Heuristic: does this error look like "wrong argument name / schema"?
pub fn looks_like_argument_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_ascii_lowercase();
    [
        "argument", "param", "schema", "field", "property", "unknown", "missing", "required",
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
            "content": [{"type": "text", "text": "{\"success\": true, \"status\": \"ok\"}"}]
        });
        let outcome = parse_preview(&raw);
        assert!(outcome.hit);
        assert_eq!(outcome.detail.as_deref(), Some("ok"));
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
