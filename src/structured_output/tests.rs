use super::*;

fn config(extra: Value) -> Option<Value> {
    let mut request = json!({
        "model": "m",
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "a"}],
    });
    for (key, value) in extra.as_object().unwrap() {
        request[key] = value.clone();
    }
    let request: CreateMessageRequest = serde_json::from_value(request).unwrap();
    text_config(&request).and_then(|text| text.format)
}

fn closed(properties: Value) -> Value {
    let required: Vec<String> = properties.as_object().unwrap().keys().cloned().collect();
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

#[test]
fn output_config_wins_over_the_deprecated_field() {
    let format = config(json!({
        "output_config": {"format": {"type": "json_schema", "schema": {"type": "string"}}},
        "output_format": {"type": "json_schema", "schema": {"type": "number"}},
    }))
    .unwrap();
    assert_eq!(format["schema"], json!({"type": "string"}));
}

#[test]
fn a_format_that_is_not_a_json_schema_is_dropped() {
    for format in [
        json!({"type": "regex", "schema": {}}),
        json!({"type": "json_schema"}),
        json!("json"),
    ] {
        assert_eq!(config(json!({"output_config": {"format": format}})), None);
    }
}

#[test]
fn nested_closed_schemas_are_strict() {
    let schema = closed(json!({
        "list": {"type": "array", "items": closed(json!({"a": {"enum": ["x", "y"]}}))},
        "either": {"anyOf": [{"type": "string"}, {"type": "null"}]},
        "maybe": {"type": ["string", "null"], "description": "d"},
        "linked": {"$ref": "#/$defs/leaf"},
    }));
    let mut schema = schema;
    schema["$defs"] = json!({"leaf": {"type": "integer"}});
    assert!(is_strict_root(&schema), "{schema}");
}

#[test]
fn schemas_the_strict_validator_would_refuse_are_not_strict() {
    let open = json!({"type": "object", "properties": {}, "required": []});
    for schema in [
        json!({"type": "string"}),
        open.clone(),
        closed(json!({"nested": open})),
        closed(json!({"anything": {}})),
        closed(json!({"when": {"type": "string", "format": "date-time"}})),
        closed(json!({"list": {"type": "array"}})),
        closed(json!({"either": {"anyOf": [{"type": "object"}]}})),
    ] {
        assert!(!is_strict_root(&schema), "{schema}");
    }
}
