//! End-to-end tests against a mock MCP server.
//!
//! The mock speaks the same protocol as the arena — JSON-RPC 2.0 over
//! Streamable HTTP — including the `Mcp-Session-Id` handshake, a
//! `text/event-stream` answer for `arena_state` and a server that only accepts
//! the `expression` spelling for formula arguments.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderValue, CONTENT_TYPE};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::TcpListener;

use rusty_snowball::bot::Bot;
use rusty_snowball::config::Config;

/// Everything the mock server saw, so the tests can assert on the dialogue.
#[derive(Default)]
struct Recorder {
    methods: Vec<String>,
    tools: Vec<String>,
    previews: Vec<Value>,
    submitted: Vec<Value>,
    sessions: Vec<Option<String>>,
    /// Answers "hit" only from this preview call onwards.
    blocked_previews: usize,
    /// Server rejects the `formula` spelling and only accepts `expression`.
    strict_expression: bool,
    /// Number of `arena_state` answers that report a dead bot.
    dead_states: usize,
    joins: usize,
    moves: usize,
}

type Shared = Arc<Mutex<Recorder>>;

#[tokio::test]
async fn plays_a_turn_and_speaks_the_mcp_session_protocol() {
    let recorder: Shared = Arc::new(Mutex::new(Recorder {
        blocked_previews: 1,
        strict_expression: true,
        ..Recorder::default()
    }));
    let address = spawn_server(Arc::clone(&recorder), "alive").await;

    let bot = Bot::new(config_for(address)).expect("bot");
    bot.run().await.expect("bot finishes its turn budget");

    let state = recorder.lock().expect("lock");
    // handshake order
    assert_eq!(
        state.methods.first().map(String::as_str),
        Some("initialize")
    );
    assert!(state
        .methods
        .iter()
        .any(|m| m == "notifications/initialized"));
    assert!(state.methods.iter().any(|m| m == "tools/list"));

    // `initialize` is sent without a session, every later request echoes the
    // `Mcp-Session-Id` the server returned with the initialize response
    let (first, rest) = state.sessions.split_first().expect("requests");
    assert_eq!(
        first.as_deref(),
        None,
        "initialize must not send a session id"
    );
    assert!(!rest.is_empty(), "no follow-up request was sent");
    assert!(
        rest.iter()
            .all(|session| session.as_deref() == Some("mock-session")),
        "session id was not preserved: {rest:?}"
    );

    // the blocked preview was retried until a hit was found
    assert!(state.previews.len() >= 2, "previews: {:?}", state.previews);
    // ... and the server-accepted spelling was used for the final submission
    let submitted = state.submitted.first().expect("submit_turn was called");
    let arguments = submitted.get("arguments").cloned().unwrap_or_default();
    assert!(
        arguments.get("expression").is_some(),
        "expected the `expression` spelling, got {arguments}"
    );
    assert!(arguments.get("formula").is_none());
    assert_eq!(arguments.get("action"), Some(&json!("shoot")));
    assert!(
        state.tools.iter().any(|tool| tool == "arena_join"),
        "{:?}",
        state.tools
    );
}

#[tokio::test]
async fn rejoins_the_arena_after_being_eliminated() {
    let recorder: Shared = Arc::new(Mutex::new(Recorder {
        dead_states: 1,
        ..Recorder::default()
    }));
    let address = spawn_server(Arc::clone(&recorder), "dying").await;

    let bot = Bot::new(config_for(address)).expect("bot");
    bot.run().await.expect("bot survives the elimination");

    let state = recorder.lock().expect("lock");
    // one join at start-up, one after the elimination
    assert_eq!(state.joins, 2, "methods: {:?}", state.methods);
    // the turn that follows the re-join is played normally
    assert_eq!(state.submitted.len(), 1, "methods: {:?}", state.methods);
    let positions = |tool: &str| -> Vec<usize> {
        state
            .tools
            .iter()
            .enumerate()
            .filter(|(_, name)| name.as_str() == tool)
            .map(|(index, _)| index)
            .collect()
    };
    let joins = positions("arena_join");
    let submits = positions("arena_submit_turn");
    assert_eq!(joins.len(), 2, "{:?}", state.tools);
    assert!(
        submits.first() > joins.last(),
        "the submitted turn must come after the re-join: {:?}",
        state.tools
    );
}

#[tokio::test]
async fn plays_a_turn_from_an_unfamiliar_state_schema() {
    // Regression: the bot used to print a state it could not parse and then
    // stand still. Any shape of `arena_state` must end in a real action.
    let recorder: Shared = Arc::new(Mutex::new(Recorder::default()));
    let address = spawn_server(Arc::clone(&recorder), "aliased").await;

    let bot = Bot::new(config_for(address)).expect("bot");
    bot.run().await.expect("bot finishes its turn budget");

    let state = recorder.lock().expect("lock");
    assert_eq!(
        state.submitted.len(),
        1,
        "the bot idled instead of shooting: {:?}",
        state.methods
    );
    assert!(!state.previews.is_empty(), "no preview was requested");
}

#[tokio::test]
async fn never_idles_when_the_state_is_empty() {
    // No own position and no targets at all: the bot still has to do
    // something instead of soaking damage.
    let recorder: Shared = Arc::new(Mutex::new(Recorder::default()));
    let address = spawn_server(Arc::clone(&recorder), "blind").await;

    let bot = Bot::new(config_for(address)).expect("bot");
    bot.run().await.expect("bot finishes its turn budget");

    let state = recorder.lock().expect("lock");
    assert!(
        !state.submitted.is_empty() || state.moves > 0,
        "the bot stood still on an empty state: {:?}",
        state.methods
    );
}

fn config_for(address: SocketAddr) -> Config {
    let values: HashMap<&str, &str> = HashMap::from([
        ("MCP_TOKEN", "test-token"),
        ("MCP_ENDPOINT", "http://127.0.0.1:0/mcp"),
        ("MAX_TURNS", "1"),
        ("POLL_INTERVAL_MS", "5"),
        ("REQUEST_TIMEOUT_SECS", "5"),
        ("RETRY_MAX_ATTEMPTS", "2"),
        ("RETRY_BASE_MS", "5"),
        ("MAX_PREVIEWS", "4"),
    ]);
    let mut config = Config::from_lookup(|key| values.get(key).map(|value| (*value).to_string()))
        .expect("config");
    config.endpoint = format!("http://{address}/mcp");
    config
}

async fn spawn_server(recorder: Shared, scenario: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let recorder = Arc::clone(&recorder);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let service =
                    service_fn(move |request| handle(request, Arc::clone(&recorder), scenario));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, service)
                    .await;
            });
        }
    });
    address
}

async fn handle(
    request: Request<Incoming>,
    recorder: Shared,
    scenario: &'static str,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let session = request
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = match request.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(_) => Bytes::new(),
    };
    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id = message.get("id").cloned().unwrap_or(Value::Null);

    {
        let mut state = recorder.lock().expect("lock");
        state.methods.push(method.clone());
        state.sessions.push(session);
    }

    let response = match method.as_str() {
        "initialize" => {
            let mut response = json_response(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "mock-arena", "version": "0.0.0"}
                }
            }));
            response
                .headers_mut()
                .insert("mcp-session-id", HeaderValue::from_static("mock-session"));
            response
        }
        "notifications/initialized" => empty(StatusCode::ACCEPTED),
        "tools/list" => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": [
                {"name": "arena_join", "description": "join", "inputSchema": {"type": "object"}},
                {"name": "arena_state", "description": "state", "inputSchema": {"type": "object"}},
                {
                    "name": "arena_preview_formula",
                    "description": "preview",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"formula": {"type": "string"}},
                        "required": ["formula"]
                    }
                },
                {
                    "name": "arena_move_to",
                    "description": "move",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"x": {"type": "integer"}, "y": {"type": "integer"}}
                    }
                },
                {
                    "name": "arena_submit_turn",
                    "description": "submit",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "action": {"type": "string", "enum": ["shoot", "move"]},
                            "formula": {"type": "string"},
                            "x": {"type": "integer"},
                            "y": {"type": "integer"}
                        }
                    }
                },
                {"name": "arena_leaderboard", "description": "board", "inputSchema": {"type": "object"}}
            ]}
        })),
        "tools/call" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let tool = params.get("name").and_then(Value::as_str).unwrap_or("");
            recorder.lock().expect("lock").tools.push(tool.to_string());
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            match tool {
                "arena_join" => {
                    recorder.lock().expect("lock").joins += 1;
                    json_response(rpc_result(id, json!({"joined": true})))
                }
                "arena_leaderboard" => json_response(rpc_result(
                    id,
                    json!({"rows": [{"name": "rusty-snowball"}]}),
                )),
                "arena_state" => sse_response(id, scenario, &recorder),
                "arena_preview_formula" => preview_response(id, &arguments, &recorder),
                "arena_submit_turn" => {
                    let strict = recorder.lock().expect("lock").strict_expression;
                    let is_shot =
                        arguments.get("formula").is_some() || arguments.get("expression").is_some();
                    if strict && is_shot && arguments.get("expression").is_none() {
                        return Ok(json_response(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32602,
                                "message": "unknown field, expected argument `expression`"
                            }
                        })));
                    }
                    recorder.lock().expect("lock").submitted.push(params);
                    json_response(rpc_result(id, json!({"accepted": true})))
                }
                "arena_move_to" => {
                    recorder.lock().expect("lock").moves += 1;
                    json_response(rpc_result(id, json!({"moved": true})))
                }
                other => json_response(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": format!("unknown tool {other}")}
                })),
            }
        }
        other => json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": format!("unknown method {other}")}
        })),
    };
    Ok(response)
}

fn preview_response(id: Value, arguments: &Value, recorder: &Shared) -> Response<Full<Bytes>> {
    let mut state = recorder.lock().expect("lock");
    let strict = state.strict_expression;
    state.previews.push(arguments.clone());
    if strict && arguments.get("expression").is_none() {
        return json_response(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": "unknown field, expected argument `expression`"
            }
        }));
    }
    let blocked = state.previews.len() <= state.blocked_previews;
    let payload = if blocked {
        json!({"hit": false, "blocked": true, "reason": "wall in the way"})
    } else {
        json!({"hit": true, "blocked": false, "distance": 0.1})
    };
    json_response(rpc_result(id, payload))
}

fn sse_response(id: Value, scenario: &'static str, recorder: &Shared) -> Response<Full<Bytes>> {
    let alive = {
        let mut state = recorder.lock().expect("lock");
        if scenario == "dying" && state.dead_states > 0 {
            state.dead_states -= 1;
            false
        } else {
            true
        }
    };
    let state = if alive && scenario == "aliased" {
        // shape reported by the live server (snowgeekbattle.ru)
        json!({
            "you": {
                "actor": {
                    "id": "ai:me",
                    "name": "rusty-snowball",
                    "kind": "player",
                    "x": 589,
                    "y": 550,
                    "hp": 100,
                    "max_hp": 100,
                    "facing": "R",
                    "alive": true
                }
            },
            "visible_actors": [{
                "id": "ai:foe",
                "name": "Frost",
                "kind": "player",
                "x": 600,
                "y": 550,
                "hp": 25,
                "max_hp": 100,
                "alive": true
            }],
            "obstacles": [{"x": 590, "y": 540, "w": 2, "h": 2, "kind": "burning_barrel"}],
            "pickups": [{"kind": "coffee", "x": 592, "y": 560}],
            "turn": {"number": 12, "seconds_left": 7.5, "phase": "combat"},
            "world": {"width": 1200, "height": 1200},
            "last_result": {"actors": [{"x": 1, "y": 2, "hp": 3}]}
        })
    } else if alive && scenario == "blind" {
        json!({
            "turn": 3,
            "phase": "battle",
            "timer": 4,
            "map": {"width": 40, "height": 40}
        })
    } else if alive {
        json!({
            "turn": 1,
            "phase": "aim",
            "timer": 10,
            "player": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [{"id": "e1", "x": 10, "y": 0, "hp": 40, "max_hp": 100}],
            "obstacles": [{"x1": 5, "y1": -2, "x2": 5, "y2": 2}],
            "map": {"width": 40, "height": 40}
        })
    } else {
        json!({
            "turn": 1,
            "phase": "aim",
            "player": {"id": "me", "x": 0, "y": 0, "hp": 0},
            "enemies": []
        })
    };

    // A notification first (must be skipped), then the actual response.
    let body = format!(
        "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
        json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}}),
        rpc_result(
            id,
            json!({"content": [{"type": "text", "text": "ok"}], "structuredContent": state})
        )
    );
    let mut response = Response::new(Full::new(Bytes::from(body)));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    response
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn json_response(value: Value) -> Response<Full<Bytes>> {
    let text = value.to_string();
    let mut response = Response::new(Full::new(Bytes::from(text)));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn empty(status: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = status;
    response
}
