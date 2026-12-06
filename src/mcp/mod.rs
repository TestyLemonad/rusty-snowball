//! MCP client: JSON-RPC 2.0 over the Streamable HTTP transport.
//!
//! The flow implemented here is the one described by the MCP specification:
//!
//! ```text
//! POST initialize                     -> Mcp-Session-Id (header)
//! POST notifications/initialized      -> 202, no body
//! POST tools/list                     -> tool catalogue
//! POST tools/call {name, arguments}   -> tool result
//! ```
//!
//! Both response encodings are supported: a single `application/json` body and
//! a `text/event-stream` stream, which is consumed until the JSON-RPC response
//! carrying our request id arrives (notifications sent by the server on the way
//! are logged and skipped).

pub mod jsonrpc;
pub mod payload;
pub mod sse;
pub mod transport;

use std::time::Duration;

use anyhow::{Context, Result};
use http_body_util::BodyExt;
use hyper::header::CONTENT_TYPE;
use hyper::Response;
use serde_json::{json, Value};

use crate::config::Config;
use crate::mcp::jsonrpc::truncate;
use crate::mcp::payload::Payload;
use crate::mcp::sse::{SseEvent, SseParser};
use crate::mcp::transport::{describe_status, HttpTransport};

/// Hard cap for a non-streaming response body (defensive, 8 MiB).
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Header carrying the MCP session identifier.
const SESSION_HEADER: &str = "mcp-session-id";
/// Header carrying the negotiated protocol revision.
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

/// Description of a tool advertised by `tools/list`.
#[derive(Debug, Clone)]
pub struct ToolInfo {
    /// Tool name (`arena_state`, …).
    pub name: String,
    /// Optional human description.
    pub description: Option<String>,
    /// JSON schema of the tool input.
    pub input_schema: Value,
}

/// MCP client with session handling.
#[derive(Debug, Clone)]
pub struct McpClient {
    transport: HttpTransport,
    token: String,
    protocol_version: String,
    session_id: Option<String>,
    next_id: u64,
    logged_tools: bool,
    logged_state: bool,
}

impl McpClient {
    /// Creates a client for the endpoint described by the configuration.
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            transport: HttpTransport::new(&config.endpoint, config.request_timeout)?,
            token: config.token.clone(),
            protocol_version: config.protocol_version.clone(),
            session_id: None,
            next_id: 1,
            logged_tools: false,
            logged_state: false,
        })
    }

    /// Session identifier returned by the server during `initialize`.
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// Performs the MCP handshake: `initialize` + `notifications/initialized`.
    pub async fn initialize(&mut self) -> Result<Value> {
        let params = json!({
            "protocolVersion": self.protocol_version,
            "capabilities": {},
            "clientInfo": {
                "name": env!("CARGO_PKG_NAME"),
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let result = self.rpc("initialize", Some(params)).await?;
        tracing::info!(
            session = self.session_id.as_deref().unwrap_or("<нет>"),
            server = result
                .get("serverInfo")
                .and_then(|info| info.get("name"))
                .and_then(|value| value.as_str())
                .unwrap_or("<неизвестно>"),
            protocol = result
                .get("protocolVersion")
                .and_then(|value| value.as_str())
                .unwrap_or("<не указан>"),
            "MCP-сессия установлена"
        );
        self.notify("notifications/initialized", None).await?;
        Ok(result)
    }

    /// Requests the tool catalogue.
    pub async fn list_tools(&mut self) -> Result<Vec<ToolInfo>> {
        let result = self.rpc("tools/list", None).await?;
        if !self.logged_tools {
            self.logged_tools = true;
            tracing::debug!(raw = %truncate(&result.to_string(), 4000), "tools/list (сырой ответ)");
        }

        let tools = result
            .get("tools")
            .and_then(|value| value.as_array())
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| {
                        let name = tool
                            .get("name")
                            .and_then(|value| value.as_str())?
                            .to_string();
                        Some(ToolInfo {
                            description: tool
                                .get("description")
                                .and_then(|value| value.as_str())
                                .map(str::to_string),
                            input_schema: tool
                                .get("inputSchema")
                                .cloned()
                                .unwrap_or_else(|| json!({})),
                            name,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        for tool in &tools {
            tracing::info!(
                tool = %tool.name,
                description = tool.description.as_deref().unwrap_or(""),
                "доступный инструмент"
            );
            tracing::debug!(tool = %tool.name, schema = %tool.input_schema, "схема инструмента");
        }
        Ok(tools)
    }

    /// Calls a tool and returns the raw `tools/call` result.
    ///
    /// Use [`Payload::from_tool_result`] to get a forgiving view of the data.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let params = json!({ "name": name, "arguments": arguments });
        let result = self.rpc("tools/call", Some(params)).await?;

        if result
            .get("isError")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
        {
            let text = payload::first_text_content(&result).unwrap_or("<пустой ответ>");
            anyhow::bail!("инструмент {name} вернул ошибку: {}", truncate(text, 300));
        }

        if name == "arena_state" && !self.logged_state {
            self.logged_state = true;
            tracing::debug!(raw = %truncate(&result.to_string(), 6000), "arena_state (сырой ответ)");
        }
        Ok(result)
    }

    /// Calls a tool and strips the MCP envelope immediately.
    pub async fn call_tool_payload(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let result = self.call_tool(name, arguments).await?;
        Ok(Payload::from_tool_result(&result).value().clone())
    }

    /// Sends a JSON-RPC notification (no response expected).
    pub async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let body = jsonrpc::notification(method, params);
        let response = self.post(&body).await?;
        let status = response.status();
        // Drain the (tiny) body so the connection can be reused.
        let _ = HttpTransport::read_body(response, 64 * 1024).await;
        if !transport::is_success(status) {
            anyhow::bail!(
                "уведомление {method} отклонено сервером: HTTP {}",
                status.as_u16()
            );
        }
        tracing::debug!(method, "уведомление отправлено");
        Ok(())
    }

    async fn rpc(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let body = jsonrpc::request(id, method, params);
        tracing::debug!(method, id, "→ JSON-RPC запрос");

        let started = std::time::Instant::now();
        let response = self.post(&body).await?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();

        if !transport::is_success(status) {
            let raw = HttpTransport::read_body(response, MAX_BODY_BYTES)
                .await
                .unwrap_or_default();
            anyhow::bail!("{method}: {}", describe_status(status, &raw));
        }

        let value = if content_type.contains("text/event-stream") {
            self.read_streamed_response(response, id).await?
        } else {
            let raw = HttpTransport::read_body(response, MAX_BODY_BYTES).await?;
            if raw.is_empty() {
                anyhow::bail!(
                    "{method}: сервер вернул пустой ответ (HTTP {})",
                    status.as_u16()
                );
            }
            let parsed: Value = serde_json::from_slice(&raw)
                .with_context(|| format!("{method}: ответ не является JSON"))?;
            pick_response(parsed, id)?
        };

        tracing::debug!(
            method,
            id,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "← JSON-RPC ответ получен"
        );
        Ok(value)
    }

    async fn read_streamed_response(
        &self,
        response: Response<hyper::body::Incoming>,
        id: u64,
    ) -> Result<Value> {
        let mut body = response.into_body();
        let mut parser = SseParser::new();
        let mut notifications = 0usize;

        loop {
            let frame = tokio::time::timeout(Duration::from_millis(60_000), body.frame())
                .await
                .context("истёк таймаут ожидания SSE-события")?;
            let Some(frame) = frame else { break };
            let frame = frame.context("ошибка чтения SSE-потока")?;
            let Some(chunk) = frame.data_ref() else {
                continue;
            };
            let text = String::from_utf8_lossy(chunk);
            for event in parser.push(&text) {
                if let Some(value) = handle_event(&event, id, &mut notifications)? {
                    return Ok(value);
                }
            }
        }

        for event in parser.finish() {
            if let Some(value) = handle_event(&event, id, &mut notifications)? {
                return Ok(value);
            }
        }

        anyhow::bail!(
            "SSE-поток завершился без ответа на запрос id={id} (уведомлений: {notifications})"
        )
    }

    async fn post(&mut self, body: &Value) -> Result<Response<hyper::body::Incoming>> {
        let payload =
            serde_json::to_vec(body).context("не удалось сериализовать JSON-RPC запрос")?;
        let mut headers: Vec<(&'static str, String)> = vec![
            ("authorization", format!("Bearer {}", self.token)),
            ("content-type", "application/json".to_string()),
            ("accept", "application/json, text/event-stream".to_string()),
            (
                "user-agent",
                format!("{}/{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
            ),
            (PROTOCOL_HEADER, self.protocol_version.clone()),
        ];
        if let Some(session) = &self.session_id {
            headers.push((SESSION_HEADER, session.clone()));
        }

        let response = self.transport.post(payload.into(), headers).await?;

        if let Some(session) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
        {
            if self.session_id.as_deref() != Some(session.as_str()) {
                tracing::debug!(session = %session, "получен Mcp-Session-Id");
                self.session_id = Some(session);
            }
        }
        Ok(response)
    }
}

/// Handles one SSE event, returning the JSON-RPC result when it is ours.
fn handle_event(event: &SseEvent, id: u64, notifications: &mut usize) -> Result<Option<Value>> {
    if event.data.trim().is_empty() {
        return Ok(None);
    }
    let parsed: Value = match serde_json::from_str(&event.data) {
        Ok(value) => value,
        Err(err) => {
            tracing::debug!(error = %err, data = %truncate(&event.data, 200), "пропущено не-JSON SSE-событие");
            return Ok(None);
        }
    };

    if response_matches(&parsed, id) {
        return pick_response(parsed, id).map(Some);
    }
    *notifications += 1;
    tracing::debug!(
        event = event.event.as_deref().unwrap_or("message"),
        method = parsed
            .get("method")
            .and_then(|value| value.as_str())
            .unwrap_or(""),
        "пропущено SSE-уведомление сервера"
    );
    Ok(None)
}

/// `true` when the envelope belongs to request `id` (result or error).
fn response_matches(value: &Value, id: u64) -> bool {
    match value.get("id").and_then(|value| value.as_u64()) {
        Some(other) => other == id,
        None => false,
    }
}

/// Extracts the JSON-RPC result from a single object or a batch array.
fn pick_response(value: Value, id: u64) -> Result<Value> {
    if let Value::Array(items) = value {
        for item in items {
            if response_matches(&item, id) {
                return jsonrpc::result_of(&item);
            }
        }
        anyhow::bail!("в пакетном ответе нет сообщения с id={id}");
    }
    jsonrpc::result_of(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_matching_response_from_a_batch() {
        let batch = json!([
            {"jsonrpc": "2.0", "method": "notifications/progress"},
            {"jsonrpc": "2.0", "id": 5, "result": {"ok": true}}
        ]);
        assert_eq!(pick_response(batch, 5).expect("found"), json!({"ok": true}));
    }

    #[test]
    fn reports_missing_batch_ids() {
        let batch = json!([{"jsonrpc": "2.0", "id": 1, "result": {}}]);
        assert!(pick_response(batch, 9).is_err());
    }

    #[test]
    fn handles_sse_events() {
        let mut notifications = 0;
        let event = SseEvent {
            event: Some("message".into()),
            data: json!({"jsonrpc": "2.0", "method": "notifications/message"}).to_string(),
            id: None,
        };
        assert!(handle_event(&event, 1, &mut notifications)
            .expect("skip")
            .is_none());
        assert_eq!(notifications, 1);

        let answer = SseEvent {
            event: Some("message".into()),
            data: json!({"jsonrpc": "2.0", "id": 1, "result": {"turn": 4}}).to_string(),
            id: None,
        };
        let value = handle_event(&answer, 1, &mut notifications)
            .expect("value")
            .expect("some");
        assert_eq!(value, json!({"turn": 4}));
    }

    #[test]
    fn ignores_non_json_events() {
        let mut notifications = 0;
        let event = SseEvent {
            event: None,
            data: "keep-alive".into(),
            id: None,
        };
        assert!(handle_event(&event, 1, &mut notifications)
            .expect("skip")
            .is_none());
    }

    #[test]
    fn surfaces_json_rpc_errors_from_events() {
        let mut notifications = 0;
        let event = SseEvent {
            event: None,
            data: json!({"jsonrpc": "2.0", "id": 2, "error": {"code": -1, "message": "nope"}})
                .to_string(),
            id: None,
        };
        let error = handle_event(&event, 2, &mut notifications).expect_err("error");
        assert!(format!("{error:#}").contains("nope"));
    }
}
