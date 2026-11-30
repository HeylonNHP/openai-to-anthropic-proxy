//! Anthropic structured outputs (`output_config.format`) on the Responses
//! API (`text.format`).
//!
//! The schema is sent exactly as the client wrote it. Unlike a tool call's
//! arguments, reply text gets no repair pass, so a rewrite that made an
//! optional property nullable would hand the client a `null` its schema does
//! not allow. `strict` is therefore asked for only when the schema already
//! meets the strict rules.

use serde_json::{Map, Value, json};

use crate::anthropic::CreateMessageRequest;
use crate::responses::TextConfig;

/// The name the Responses API requires on a JSON schema format.
const FORMAT_NAME: &str = "structured_output";

/// Keywords a strict schema may use here. Deliberately narrow: a keyword
/// the upstream's strict validator refuses would fail the whole request,
/// while leaving `strict` off only drops the upstream's enforcement.
const STRICT_KEYWORDS: &[&str] = &[
    "$defs",
    "$ref",
    "$schema",
    "additionalProperties",
    "anyOf",
    "const",
    "definitions",
    "description",
    "enum",
    "items",
    "properties",
    "required",
    "title",
    "type",
];

/// The `text` block for the format the client asked for, if any.
/// `output_config.format` wins over the deprecated `output_format`.
pub fn text_config(req: &CreateMessageRequest) -> Option<TextConfig> {
    let format = req
        .output_config
        .as_ref()
        .and_then(|config| config.format.as_ref())
        .or(req.output_format.as_ref())?;
    let kind = format.get("type").and_then(Value::as_str);
    let Some(schema) = format.get("schema").filter(|_| kind == Some("json_schema")) else {
        tracing::warn!(
            format_type = ?kind,
            "dropping the requested output format; only a json_schema with a schema is supported"
        );
        return None;
    };
    Some(TextConfig {
        format: Some(json!({
            "type": "json_schema",
            "name": FORMAT_NAME,
            "schema": schema,
            "strict": is_strict_root(schema),
        })),
        verbosity: None,
    })
}

/// A strict schema's root is an object, not a union.
fn is_strict_root(schema: &Value) -> bool {
    schema.get("type").and_then(Value::as_str) == Some("object")
        && schema.get("anyOf").is_none()
        && is_strict(schema)
}

fn is_strict(schema: &Value) -> bool {
    let Some(node) = schema.as_object() else {
        return false;
    };
    node.keys()
        .all(|key| STRICT_KEYWORDS.contains(&key.as_str()))
        // A node that says nothing about its value allows anything.
        && ["type", "$ref", "anyOf", "enum", "const"]
            .iter()
            .any(|key| node.contains_key(*key))
        && (!has_type(node, "object") && !node.contains_key("properties") || is_closed(node))
        && (!has_type(node, "array") || node.contains_key("items"))
        && node.get("items").is_none_or(is_strict)
        && node
            .get("anyOf")
            .is_none_or(|any| any.as_array().is_some_and(|all| all.iter().all(is_strict)))
        && ["properties", "$defs", "definitions"]
            .iter()
            .filter_map(|key| node.get(*key))
            .all(|map| {
                map.as_object()
                    .is_some_and(|map| map.values().all(is_strict))
            })
}

/// `type` is `kind`, or a list that includes it.
fn has_type(node: &Map<String, Value>, kind: &str) -> bool {
    match node.get("type") {
        Some(Value::String(one)) => one == kind,
        Some(Value::Array(many)) => many.iter().any(|one| one == kind),
        _ => false,
    }
}

/// An object that allows no extra properties and requires all it lists.
fn is_closed(node: &Map<String, Value>) -> bool {
    let required: Vec<&str> = node
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    node.get("additionalProperties") == Some(&Value::Bool(false))
        && node
            .get("properties")
            .and_then(Value::as_object)
            .is_none_or(|map| map.keys().all(|name| required.contains(&name.as_str())))
}

/// The message for a client whose requested format the upstream refused.
///
/// It opens with the words Anthropic uses, which Claude Code matches on a
/// 400 to resend without structured outputs for that model.
pub fn refusal_message(upstream: &str) -> String {
    format!("output_config.format: Extra inputs are not permitted (upstream: {upstream})")
}

#[cfg(test)]
mod tests;
