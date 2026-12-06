//! Minimal JSON-RPC 2.0 envelope helpers used by the MCP client.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

/// Protocol version string always present in a JSON-RPC 2.0 envelope.
pub const JSONRPC_VERSION: &str = "2.0";

/// Builds a JSON-RPC request object.
pub fn request(id: u64, method: &str, params: Option<Value>) -> Value {
    let mut object = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "method": method,
    });
    if let Some(params) = params {
        object["params"] = params;
    }
    object
}

/// Builds a JSON-RPC notification (a request without an `id`).
pub fn notification(method: &str, params: Option<Value>) -> Value {
    let mut object = json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": method,
    });
    if let Some(params) = params {
        object["params"] = params;
    }
    object
}

/// Extracts the `result` member of a JSON-RPC response.
///
/// Servers in the wild sometimes answer with the bare result object instead of
/// a full envelope; both shapes are accepted.
pub fn result_of(response: &Value) -> Result<Value> {
    if let Some(error) = response.get("error") {
        if !error.is_null() {
            bail!("JSON-RPC error: {}", describe_error(error));
        }
    }
    match response.get("result") {
        Some(result) => Ok(result.clone()),
        None => {
            if response.is_object() && response.get("jsonrpc").is_none() {
                // tolerate a non-enveloped answer
                Ok(response.clone())
            } else {
                Err(anyhow!(
                    "в ответе нет поля `result`: {}",
                    truncate(&response.to_string(), 400)
                ))
            }
        }
    }
}

/// Human readable description of a JSON-RPC `error` member.
pub fn describe_error(error: &Value) -> String {
    let code = error
        .get("code")
        .map(|code| code.to_string())
        .unwrap_or_else(|| "?".to_string());
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("без описания");
    let data = error
        .get("data")
        .filter(|data| !data.is_null())
        .map(|data| format!(", data: {}", truncate(&data.to_string(), 300)))
        .unwrap_or_default();
    format!("код {code}: {message}{data}")
}

/// Returns `true` when the envelope carries a JSON-RPC `id`.
pub fn has_id(value: &Value) -> bool {
    value.get("id").map(|id| !id.is_null()).unwrap_or(false)
}

/// Returns the `id` member as a `u64` when it is a plain number.
pub fn numeric_id(value: &Value) -> Option<u64> {
    value.get("id").and_then(Value::as_u64)
}

/// Shortens long strings for log output.
pub fn truncate(text: &str, limit: usize) -> String {
    let mut chars = text.char_indices();
    match chars.nth(limit) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_requests_and_notifications() {
        let req = request(7, "tools/list", Some(json!({})));
        assert_eq!(req["jsonrpc"], "2.0");
        assert_eq!(req["id"], 7);
        assert_eq!(req["method"], "tools/list");
        assert_eq!(req["params"], json!({}));

        let note = notification("notifications/initialized", None);
        assert_eq!(note["jsonrpc"], "2.0");
        assert!(note.get("id").is_none());
        assert!(note.get("params").is_none());
    }

    #[test]
    fn unwraps_result_and_errors() {
        let ok = json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": []}});
        assert_eq!(result_of(&ok).expect("result"), json!({"tools": []}));

        let err = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "Method not found"}});
        let message = format!("{:#}", result_of(&err).expect_err("error"));
        assert!(message.contains("-32601"), "{message}");
        assert!(message.contains("Method not found"), "{message}");
    }

    #[test]
    fn tolerates_bare_results_and_reports_missing_ones() {
        let bare = json!({"x": 1, "y": 2});
        assert_eq!(result_of(&bare).expect("bare"), bare);

        let empty = json!({"jsonrpc": "2.0", "id": 3});
        assert!(result_of(&empty).is_err());
    }

    #[test]
    fn ids_and_truncation() {
        assert!(has_id(&json!({"id": 0})));
        assert!(!has_id(&json!({"id": null})));
        assert!(!has_id(&json!({})));
        assert_eq!(numeric_id(&json!({"id": 12})), Some(12));
        assert_eq!(numeric_id(&json!({"id": "12"})), None);
        assert_eq!(truncate("abcdef", 3), "abc…");
        assert_eq!(truncate("abc", 10), "abc");
    }
}
