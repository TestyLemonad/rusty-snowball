//! Adaptive layer for the JSON returned by MCP tools.
//!
//! Two things can differ between servers (and between protocol revisions):
//!
//! 1. the **envelope** — `tools/call` may answer with `structuredContent`, with
//!    `content: [{ "type": "text", "text": "{...}" }]`, or with the payload
//!    itself when the server is lenient;
//! 2. the **field names** — `x` vs `pos_x` vs `position.x`, `hp` vs `health`,
//!    `formula` vs `expression` …
//!
//! [`Payload`] normalises the envelope, and the lookup helpers below compare
//! keys in a normalised form (`pos_x`, `posX` and `POS-X` all match `posx`) so
//! the game logic can be written against a single, forgiving vocabulary.

use std::borrow::Cow;

use serde_json::Value;

use crate::game::geo::Point;

/// Wrapper objects that may contain the actual game state.
const WRAPPERS: &[&str] = &[
    "result",
    "state",
    "game_state",
    "game",
    "arena",
    "data",
    "payload",
    "snapshot",
    "board",
];

/// An MCP tool result with its envelope stripped.
#[derive(Debug, Clone)]
pub struct Payload<'a> {
    value: Cow<'a, Value>,
}

impl<'a> Payload<'a> {
    /// Wraps a raw `tools/call` result, unwrapping the MCP envelope.
    pub fn from_tool_result(raw: &'a Value) -> Self {
        if let Some(structured) = raw.get("structuredContent") {
            if !structured.is_null() {
                return Self {
                    value: Cow::Borrowed(structured),
                };
            }
        }
        if let Some(text) = first_text_content(raw) {
            let trimmed = text.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    return Self {
                        value: Cow::Owned(parsed),
                    };
                }
            }
        }
        Self {
            value: Cow::Borrowed(raw),
        }
    }

    /// Wraps an already-unwrapped value.
    pub fn from_value(value: &'a Value) -> Self {
        Self {
            value: Cow::Borrowed(value),
        }
    }

    /// Access to the underlying value.
    pub fn value(&self) -> &Value {
        &self.value
    }

    /// Shorthand for [`lookup`] on the payload root.
    pub fn get(&self, keys: &[&str]) -> Option<&Value> {
        lookup(&self.value, keys)
    }
}

/// Returns the text of the first `content` item of type `text`.
pub fn first_text_content(raw: &Value) -> Option<&str> {
    raw.get("content")?
        .as_array()?
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .next()
}

/// Normalised key form: lowercase alphanumerics only (`pos_x` -> `posx`).
pub fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Looks a key up on `value` and, failing that, inside the usual wrappers
/// (`result`, `state`, `data`, …) at any nesting depth.
pub fn lookup<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    if let Some(found) = get_in(value, keys) {
        return Some(found);
    }
    for wrapper in WRAPPERS {
        if let Some(inner) = get_in(value, &[wrapper]) {
            if let Some(found) = lookup(inner, keys) {
                return Some(found);
            }
        }
    }
    None
}

/// Case/underscore-insensitive lookup of the first matching key in an object.
pub fn get_in<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let object = value.as_object()?;
    let wanted: Vec<String> = keys.iter().map(|key| normalize_key(key)).collect();
    for (key, candidate) in object {
        let normalized = normalize_key(key);
        if wanted.contains(&normalized) {
            return Some(candidate);
        }
    }
    None
}

/// Reads a number, tolerating numeric strings.
pub fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Reads a number from the first matching key.
pub fn number_in(value: &Value, keys: &[&str]) -> Option<f64> {
    lookup(value, keys).and_then(number)
}

/// Reads a string from the first matching key.
pub fn string_in(value: &Value, keys: &[&str]) -> Option<String> {
    lookup(value, keys).and_then(as_string)
}

/// Converts a JSON value into a string the way a human would.
pub fn as_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Reads a boolean, tolerating `0/1`, `"true"/"false"`, `"yes"/"no"`.
pub fn boolean(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_f64().map(|n| n != 0.0),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => Some(true),
            "false" | "no" | "0" | "off" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Reads a boolean from the first matching key.
pub fn bool_in(value: &Value, keys: &[&str]) -> Option<bool> {
    lookup(value, keys).and_then(boolean)
}

/// Reads an array from the first matching key.
pub fn array_in<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Vec<Value>> {
    lookup(value, keys).and_then(Value::as_array)
}

/// Reads a collection from the first matching key.
///
/// Both encodings are common: a JSON array of entities and an *object map*
/// (`{"bot-1": {...}, "bot-2": {...}}`). A single entity object is returned as
/// a one-element list, so callers can treat every shape uniformly.
pub fn list_in<'a>(value: &'a Value, keys: &[&str]) -> Vec<&'a Value> {
    let Some(node) = lookup(value, keys) else {
        return Vec::new();
    };
    match node {
        Value::Array(items) => items.iter().collect(),
        Value::Object(map) => {
            let mut out: Vec<&Value> = Vec::with_capacity(map.len() + 1);
            // the node itself (a lone entity) plus every nested object/array
            out.push(node);
            out.extend(
                map.values()
                    .filter(|item| item.is_object() || item.is_array()),
            );
            out
        }
        _ => Vec::new(),
    }
}

/// Reads a point from an object (`x`/`y`, `pos_x`/`pos_y`, …) or from `[x, y]`.
pub fn point_in(value: &Value, x_keys: &[&str], y_keys: &[&str]) -> Option<Point> {
    if let Some(array) = value.as_array() {
        if array.len() >= 2 {
            let x = number(&array[0])?;
            let y = number(&array[1])?;
            return Some(Point::new(x, y));
        }
    }
    let nested = lookup(
        value,
        &[
            "position",
            "pos",
            "coords",
            "coordinates",
            "location",
            "point",
        ],
    );
    if let Some(nested) = nested {
        if let Some(point) = point_in(nested, x_keys, y_keys) {
            return Some(point);
        }
    }
    let x = number_in(value, x_keys)?;
    let y = number_in(value, y_keys)?;
    Some(Point::new(x, y))
}

/// Finds the first object that contains any of `keys`, searching nested objects
/// up to `depth` levels deep.
pub fn find_nested<'a>(value: &'a Value, keys: &[&str], depth: usize) -> Option<&'a Value> {
    if value.is_object() && get_in(value, keys).is_some() {
        return Some(value);
    }
    if depth == 0 {
        return None;
    }
    match value {
        Value::Object(object) => {
            for child in object.values() {
                if let Some(found) = find_nested(child, keys, depth - 1) {
                    return Some(found);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                if let Some(found) = find_nested(child, keys, depth - 1) {
                    return Some(found);
                }
            }
        }
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unwraps_structured_content() {
        let raw = json!({
            "content": [{"type": "text", "text": "ignored"}],
            "structuredContent": {"turn": 3}
        });
        let payload = Payload::from_tool_result(&raw);
        assert_eq!(payload.get(&["turn"]).and_then(number), Some(3.0));
    }

    #[test]
    fn unwraps_json_encoded_text_content() {
        let raw = json!({
            "content": [{"type": "text", "text": "{\"turn\": 5, \"hp\": 90}"}]
        });
        let payload = Payload::from_tool_result(&raw);
        assert_eq!(payload.get(&["turn"]).and_then(number), Some(5.0));
        assert_eq!(payload.get(&["HP"]).and_then(number), Some(90.0));
    }

    #[test]
    fn unwraps_plain_text_content_into_default_level() {
        let raw = json!({"content": [{"type": "text", "text": "joined"}]});
        let payload = Payload::from_tool_result(&raw);
        assert_eq!(first_text_content(payload.value()), Some("joined"));
    }

    #[test]
    fn falls_back_to_the_raw_value() {
        let raw = json!({"turn": 1});
        let payload = Payload::from_tool_result(&raw);
        assert_eq!(payload.get(&["turn"]).and_then(number), Some(1.0));
    }

    #[test]
    fn normalised_key_matching() {
        let value = json!({"Pos_X": 3, "posY": 4, "HEALTH": "42", "alive": "yes"});
        assert_eq!(number_in(&value, &["x", "pos_x", "px"]), Some(3.0));
        assert_eq!(number_in(&value, &["y", "pos_y", "py"]), Some(4.0));
        assert_eq!(number_in(&value, &["hp", "health"]), Some(42.0));
        assert_eq!(bool_in(&value, &["alive", "is_alive"]), Some(true));
    }

    #[test]
    fn looks_inside_wrappers() {
        let value = json!({"result": {"data": {"state": {"turn": 9}}}});
        assert!(number_in(&value, &["turn"]).is_some());
        assert_eq!(
            Payload::from_value(&value).get(&["turn"]).and_then(number),
            Some(9.0)
        );
    }

    #[test]
    fn reads_points_from_objects_and_arrays() {
        let object = json!({"x": 1.5, "y": -2.0});
        assert_eq!(
            point_in(&object, &["x"], &["y"]),
            Some(Point::new(1.5, -2.0))
        );

        let nested = json!({"position": {"pos_x": 7, "pos_y": 8}});
        assert_eq!(
            point_in(&nested, &["x", "pos_x"], &["y", "pos_y"]),
            Some(Point::new(7.0, 8.0))
        );

        let array = json!([3, 4]);
        assert_eq!(point_in(&array, &["x"], &["y"]), Some(Point::new(3.0, 4.0)));

        let broken = json!({"x": 1});
        assert_eq!(point_in(&broken, &["x"], &["y"]), None);
    }

    #[test]
    fn finds_nested_objects() {
        let value = json!({"players": [{"name": "a", "hp": 10}], "turn": 2});
        let me = find_nested(&value, &["hp"], 3).expect("object with hp");
        assert_eq!(me["name"], "a");
        assert!(find_nested(&value, &["nope"], 3).is_none());
    }

    #[test]
    fn booleans_and_numbers_accept_strings() {
        assert_eq!(boolean(&json!("no")), Some(false));
        assert_eq!(boolean(&json!(0)), Some(false));
        assert_eq!(boolean(&json!(1)), Some(true));
        assert_eq!(boolean(&json!("maybe")), None);
        assert_eq!(number(&json!("12.5")), Some(12.5));
        assert_eq!(number(&json!("x")), None);
    }
}
