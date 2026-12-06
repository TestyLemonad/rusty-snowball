//! Argument construction driven by the `inputSchema` of `tools/list`.
//!
//! The arena tools do not document their argument names anywhere except in the
//! schema they publish during `tools/list`. Rather than guessing, the bot reads
//! that schema and builds the arguments the server actually declared, with a
//! list of fallbacks in case the schema is missing or unusually shaped.

use serde_json::{json, Value};

use crate::mcp::ToolInfo;

/// Name fragments that identify the formula argument.
const FORMULA_HINTS: &[&str] = &[
    "formula",
    "expression",
    "equation",
    "function",
    "trajectory",
];
/// Name fragments that identify the action selector.
const ACTION_HINTS: &[&str] = &["action", "intent", "command", "turn"];
/// Name fragments that identify a nested throw/shot object.
const THROW_HINTS: &[&str] = &["throw", "shot", "shoot", "snowball", "attack"];
/// Name fragments that identify a nested move object.
const MOVE_HINTS: &[&str] = &[
    "move",
    "route",
    "path",
    "walk",
    "destination",
    "target",
    "position",
    "goal",
];
/// Name fragments for the `x` coordinate.
const X_HINTS: &[&str] = &["x", "pos_x", "target_x", "to_x", "dest_x"];
/// Name fragments for the `y` coordinate.
const Y_HINTS: &[&str] = &["y", "pos_y", "target_y", "to_y", "dest_y"];

/// One property of a tool input schema.
#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    /// Property name exactly as declared.
    pub name: String,
    /// JSON type (`string`, `number`, `object`, …); empty when not declared.
    pub kind: String,
    /// Allowed values of an enum, when declared.
    pub enum_values: Vec<String>,
    /// Nested properties for `object`-typed arguments.
    pub properties: Vec<Property>,
}

impl Property {
    fn parse(name: &str, schema: &Value) -> Self {
        let kind = schema
            .get("type")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        let enum_values = schema
            .get("enum")
            .and_then(|value| value.as_array())
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let properties = schema
            .get("properties")
            .and_then(|value| value.as_object())
            .map(|map| {
                map.iter()
                    .map(|(key, value)| Property::parse(key, value))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            name: name.to_string(),
            kind,
            enum_values,
            properties,
        }
    }

    /// `true` when the property accepts a string.
    fn is_string(&self) -> bool {
        self.kind == "string" || self.kind.is_empty()
    }

    /// `true` when the property accepts a number.
    fn is_number(&self) -> bool {
        matches!(self.kind.as_str(), "number" | "integer")
    }

    /// `true` when the property accepts an object.
    fn is_object(&self) -> bool {
        self.kind == "object" || !self.properties.is_empty()
    }

    /// Case-insensitive comparison with any of `hints`.
    fn matches_any(&self, hints: &[&str]) -> bool {
        let name = self.name.to_ascii_lowercase();
        hints
            .iter()
            .any(|hint| name == *hint || name.contains(hint))
    }

    /// `true` when one of the enum values looks like any of `words`.
    fn enum_matching(&self, words: &[&str]) -> Option<String> {
        self.enum_values.iter().find_map(|value| {
            let value = value.to_ascii_lowercase();
            if words.iter().any(|word| value.contains(word)) {
                Some(value)
            } else {
                None
            }
        })
    }
}

/// A reduced view of a tool input schema.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolSchema {
    /// Tool name.
    pub name: String,
    /// Declared properties, in declaration order.
    pub properties: Vec<Property>,
    /// Required property names.
    pub required: Vec<String>,
}

impl ToolSchema {
    /// Builds the view from a `tools/list` entry.
    pub fn from_tool(tool: &ToolInfo) -> Self {
        let root = &tool.input_schema;
        let properties = root
            .get("properties")
            .and_then(|value| value.as_object())
            .map(|map| {
                map.iter()
                    .map(|(key, value)| Property::parse(key, value))
                    .collect()
            })
            .unwrap_or_default();
        let required = root
            .get("required")
            .and_then(|value| value.as_array())
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| value.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            name: tool.name.clone(),
            properties,
            required,
        }
    }

    fn string(&self, hints: &[&str]) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| property.is_string() && property.matches_any(hints))
    }

    fn number(&self, hints: &[&str]) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| property.is_number() && property.matches_any(hints))
    }

    fn object(&self, hints: &[&str]) -> Option<&Property> {
        self.properties
            .iter()
            .find(|property| property.is_object() && property.matches_any(hints))
    }

    fn action(&self) -> Option<&Property> {
        self.properties.iter().find(|property| {
            property.is_string() && property.matches_any(ACTION_HINTS) && !property.name.is_empty()
        })
    }

    /// `true` when the schema does not describe a usable object shape.
    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }
}

/// Argument variants for `arena_preview_formula`, best guess first.
pub fn formula_variants(schema: Option<&ToolSchema>, formula: &str) -> Vec<Value> {
    let mut variants = Vec::new();
    if let Some(schema) = schema {
        if let Some(property) = schema.string(FORMULA_HINTS) {
            variants.push(json!({ property.name.clone(): formula }));
        }
        if let Some(container) = schema.object(THROW_HINTS) {
            if let Some(inner) = container
                .properties
                .iter()
                .find(|property| property.is_string() && property.matches_any(FORMULA_HINTS))
            {
                variants.push(json!({ container.name.clone(): { inner.name.clone(): formula } }));
            }
        }
        if let Some(container) = schema.object(THROW_HINTS) {
            variants.push(json!({ container.name.clone(): formula }));
        }
    }
    for name in ["formula", "expression", "equation", "function"] {
        variants.push(json!({ name: formula }));
    }
    dedupe(variants)
}

/// Argument variants for a shooting `arena_submit_turn`.
pub fn shoot_variants(schema: Option<&ToolSchema>, formula: &str) -> Vec<Value> {
    let mut variants = Vec::new();
    let mut without_action = formula_variants(schema, formula);
    // with an action selector first: most turn-based servers expect one
    if let Some(schema) = schema {
        if let Some(action) = schema.action() {
            let value = action
                .enum_matching(&["throw", "shoot", "attack", "fire"])
                .or_else(|| action.enum_matching(&["hit"]))
                .unwrap_or_else(|| {
                    if action.enum_values.is_empty() {
                        "shoot".to_string()
                    } else if action.enum_values.iter().any(|v| v == "throw") {
                        "throw".to_string()
                    } else {
                        action.enum_values[0].clone()
                    }
                });
            for base in &without_action {
                let mut with_action = base.clone();
                if let Some(object) = with_action.as_object_mut() {
                    object.insert(action.name.clone(), json!(value));
                }
                variants.push(with_action);
            }
        }
    }
    variants.append(&mut without_action);
    dedupe(variants)
}

/// Argument variants for `arena_move_to`, best guess first.
pub fn move_to_variants(schema: Option<&ToolSchema>, x: f64, y: f64) -> Vec<Value> {
    let mut variants = Vec::new();
    if let Some(schema) = schema {
        if let (Some(xs), Some(ys)) = (schema.number(X_HINTS), schema.number(Y_HINTS)) {
            variants.push(json!({ xs.name.clone(): x, ys.name.clone(): y }));
        }
        if let Some(container) = schema.object(MOVE_HINTS) {
            let inner_x = container
                .properties
                .iter()
                .find(|property| property.is_number() && property.matches_any(X_HINTS))
                .map(|property| property.name.clone())
                .unwrap_or_else(|| "x".to_string());
            let inner_y = container
                .properties
                .iter()
                .find(|property| property.is_number() && property.matches_any(Y_HINTS))
                .map(|property| property.name.clone())
                .unwrap_or_else(|| "y".to_string());
            variants.push(json!({ container.name.clone(): { inner_x: x, inner_y: y } }));
        }
    }
    variants.push(json!({ "x": x, "y": y }));
    variants.push(json!({ "pos_x": x, "pos_y": y }));
    variants.push(json!({ "target": { "x": x, "y": y } }));
    variants.push(json!({ "destination": { "x": x, "y": y } }));
    dedupe(variants)
}

/// Argument variants for a moving `arena_submit_turn`, best guess first.
///
/// `arena_move_to` already queues the route, so an empty object ("just confirm
/// the queued action") is tried before explicit coordinates.
pub fn submit_move_variants(schema: Option<&ToolSchema>, x: f64, y: f64) -> Vec<Value> {
    let mut variants = vec![json!({})];
    if let Some(schema) = schema {
        if let Some(container) = schema.object(MOVE_HINTS) {
            let inner_x = container
                .properties
                .iter()
                .find(|property| property.is_number() && property.matches_any(X_HINTS))
                .map(|property| property.name.clone());
            let inner_y = container
                .properties
                .iter()
                .find(|property| property.is_number() && property.matches_any(Y_HINTS))
                .map(|property| property.name.clone());
            match (inner_x, inner_y) {
                (Some(inner_x), Some(inner_y)) => {
                    variants.push(json!({ container.name.clone(): { inner_x: x, inner_y: y } }));
                }
                _ => {
                    variants.push(json!({ container.name.clone(): [[x, y]] }));
                }
            }
        }
        if let Some(action) = schema.action() {
            let value = action
                .enum_matching(&["move", "walk", "go", "step"])
                .or_else(|| {
                    if action.enum_values.is_empty() {
                        Some("move".to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| action.enum_values[0].clone());
            variants.push(json!({ action.name.clone(): value, "x": x, "y": y }));
            variants.push(json!({ action.name.clone(): value, "move": { "x": x, "y": y } }));
        }
    }
    variants.push(json!({ "action": "move", "x": x, "y": y }));
    variants.push(json!({ "move": { "x": x, "y": y } }));
    variants.push(json!({ "route": [[x, y]] }));
    dedupe(variants)
}

/// Keeps the first occurrence of every distinct argument object.
fn dedupe(variants: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for variant in variants {
        if !out.contains(&variant) {
            out.push(variant);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(name: &str, body: Value) -> ToolSchema {
        ToolSchema::from_tool(&ToolInfo {
            name: name.to_string(),
            description: None,
            input_schema: body,
        })
    }

    #[test]
    fn uses_declared_formula_property() {
        let schema = schema(
            "arena_preview_formula",
            json!({
                "type": "object",
                "properties": {
                    "formula": {"type": "string"},
                    "verbose": {"type": "boolean"}
                },
                "required": ["formula"]
            }),
        );
        let variants = formula_variants(Some(&schema), "y = 2*x");
        assert_eq!(variants[0], json!({"formula": "y = 2*x"}));
    }

    #[test]
    fn builds_nested_throw_objects() {
        let schema = schema(
            "arena_submit_turn",
            json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["move", "throw", "wall"]},
                    "throw": {
                        "type": "object",
                        "properties": {"formula": {"type": "string"}}
                    }
                }
            }),
        );
        let variants = shoot_variants(Some(&schema), "y = x");
        assert_eq!(
            variants[0],
            json!({"throw": {"formula": "y = x"}, "action": "throw"})
        );
    }

    #[test]
    fn falls_back_without_a_schema() {
        let variants = formula_variants(None, "y = x");
        assert_eq!(variants[0], json!({"formula": "y = x"}));
        assert!(variants.contains(&json!({"expression": "y = x"})));
    }

    #[test]
    fn move_variants_start_with_queued_action() {
        let variants = submit_move_variants(None, 3.0, 4.0);
        assert_eq!(variants[0], json!({}));
        assert!(variants.contains(&json!({"action": "move", "x": 3.0, "y": 4.0})));
    }

    #[test]
    fn move_to_uses_declared_coordinates() {
        let schema = schema(
            "arena_move_to",
            json!({
                "type": "object",
                "properties": {
                    "target_x": {"type": "integer"},
                    "target_y": {"type": "integer"}
                }
            }),
        );
        let variants = move_to_variants(Some(&schema), 10.0, 20.0);
        assert_eq!(variants[0], json!({"target_x": 10.0, "target_y": 20.0}));
    }
}
