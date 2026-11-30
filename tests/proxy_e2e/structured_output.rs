//! `output_config.format` becomes the upstream's `text.format`, and an
//! upstream that refuses it is reported in words Claude Code acts on.

use crate::harness::*;

/// Claude Code's own test for "this model has no structured outputs"; on a
/// 400 saying it, the client resends without the field.
const CLIENT_PHRASE: &str = "output_config.format: extra inputs are not permitted";

const REJECTION: &str = r#"{"error":{"message":"Unsupported parameter: 'text.format' is not supported with this model.","type":"invalid_request_error","param":"text.format","code":"unsupported_parameter"}}"#;

const TITLE: &str = r#"{"type":"json_schema","schema":{"type":"object","properties":{"title":{"type":"string"}},"required":["title"],"additionalProperties":false}}"#;

/// Claude Code's prompt-hook schema: `reason` aside, `impossible` is optional.
const HOOK: &str = r#"{"type":"json_schema","schema":{"type":"object","properties":{"ok":{"type":"boolean"},"reason":{"type":"string"},"impossible":{"type":"boolean"}},"required":["ok","reason"],"additionalProperties":false}}"#;

fn request(extra: &str) -> String {
    format!(
        r#"{{"model":"gpt-4o","max_tokens":64,"messages":[{{"role":"user","content":"a"}}],{extra}}}"#
    )
}

/// The `text.format` the upstream received for a request carrying `extra`.
async fn sent_format(extra: &str) -> serde_json::Value {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    script(
        &upstream,
        vec![ok_response(completed_response_with_id("r1", "{}"))],
    );
    let proxy = start_proxy(make_proxy_config(upstream_addr)).await;
    let res = post_messages(proxy, request(extra)).await;
    assert_eq!(res.status(), StatusCode::OK);
    let sent = upstream.received.lock().await.clone().unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&sent).unwrap();
    sent["text"]["format"].clone()
}

#[tokio::test]
async fn a_schema_that_meets_strict_rules_is_sent_strict_and_unchanged() {
    let format = sent_format(&format!(r#""output_config":{{"format":{TITLE}}}"#)).await;
    let asked: serde_json::Value = serde_json::from_str(TITLE).unwrap();
    assert_eq!(format["type"], "json_schema", "{format}");
    assert_eq!(format["name"], "structured_output", "{format}");
    assert_eq!(format["strict"], true, "{format}");
    assert_eq!(format["schema"], asked["schema"], "{format}");
}

#[tokio::test]
async fn a_schema_with_an_optional_property_is_sent_non_strict_and_unchanged() {
    let format = sent_format(&format!(r#""output_config":{{"format":{HOOK}}}"#)).await;
    let asked: serde_json::Value = serde_json::from_str(HOOK).unwrap();
    assert_eq!(format["strict"], false, "{format}");
    assert_eq!(format["schema"], asked["schema"], "{format}");
}

#[tokio::test]
async fn the_deprecated_output_format_field_is_honoured() {
    let format = sent_format(&format!(r#""output_format":{TITLE}"#)).await;
    assert_eq!(format["type"], "json_schema", "{format}");
}

#[tokio::test]
async fn no_requested_format_sends_no_text_block() {
    let format = sent_format(r#""output_config":{"effort":"low"}"#).await;
    assert!(format.is_null(), "{format}");
}

/// The proxy's reply, and the number of upstream sends, when the upstream
/// answers `status` with `body`. A `default_model` is configured, so a
/// rejection mistaken for a model one would be retried.
async fn refused(status: StatusCode, body: &str, request: String) -> (StatusCode, String, usize) {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    *upstream.canned_error.lock().await = Some((status, body.to_owned()));
    let config = make_config_with_default_model(upstream_addr, BTreeMap::new(), Some("other-1"));
    let proxy = start_proxy(config).await;
    let res = post_messages(proxy, request).await;
    let status = res.status();
    let text = res.text().await.unwrap();
    let sends = *upstream.request_count.lock().await;
    (status, text, sends)
}

#[tokio::test]
async fn a_refused_format_is_a_400_the_client_recognises() {
    for upstream_status in [StatusCode::BAD_REQUEST, StatusCode::UNPROCESSABLE_ENTITY] {
        let (status, body, sends) = refused(
            upstream_status,
            REJECTION,
            request(&format!(r#""output_config":{{"format":{TITLE}}}"#)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.to_lowercase().contains(CLIENT_PHRASE), "{body}");
        assert!(body.contains("not supported with this model"), "{body}");
        assert_eq!(sends, 1);
    }
}

#[tokio::test]
async fn the_same_refusal_without_a_requested_format_is_passed_on_as_it_is() {
    let (_, body, _) = refused(
        StatusCode::BAD_REQUEST,
        REJECTION,
        request(r#""output_config":{"effort":"low"}"#),
    )
    .await;
    assert!(!body.to_lowercase().contains(CLIENT_PHRASE), "{body}");
}

/// The client latches off a 400, not an in-stream error, and prompt hooks
/// ask for a stream.
#[tokio::test]
async fn a_streamed_request_gets_the_format_and_a_refusal_as_an_http_400() {
    let extra = format!(r#""stream":true,"output_config":{{"format":{HOOK}}}"#);
    let (upstream_addr, upstream) = start_fake_upstream().await;
    *upstream.canned_error.lock().await = Some((StatusCode::BAD_REQUEST, REJECTION.to_owned()));
    let proxy = start_proxy(make_proxy_config(upstream_addr)).await;
    let res = post_messages(proxy, request(&extra)).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = res.text().await.unwrap();
    assert!(body.to_lowercase().contains(CLIENT_PHRASE), "{body}");
    assert_eq!(*upstream.request_count.lock().await, 1);
    let sent = upstream.received.lock().await.clone().unwrap();
    let sent: serde_json::Value = serde_json::from_slice(&sent).unwrap();
    assert_eq!(sent["stream"], true, "{sent}");
    assert_eq!(sent["text"]["format"]["type"], "json_schema", "{sent}");
}
