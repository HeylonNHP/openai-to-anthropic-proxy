//! An upstream that does not do what the request's `stream` flag asked: the
//! client still gets the shape it asked for.

use crate::harness::*;

const STREAMED: &str = r#"{"model":"gpt-4o","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"a"}]}"#;
const BUFFERED: &str =
    r#"{"model":"gpt-4o","max_tokens":64,"messages":[{"role":"user","content":"a"}]}"#;

const FAILED_REPLY: &str = r#"{"id":"r1","object":"response","created_at":1,"status":"failed","model":"gpt-4o","output":[],"error":{"code":"server_error","message":"boom"}}"#;

/// The proxy's reply to `request` when the upstream answers with `upstream`
/// (JSON, or SSE if it starts `event: `), after `delay`.
async fn reply(request: &str, upstream_body: String, delay: Option<Duration>) -> reqwest::Response {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    script(&upstream, vec![ok_response(upstream_body)]);
    *upstream.delay.lock().await = delay;
    let mut config = (*make_proxy_config(upstream_addr)).clone();
    config.request_timeout = Duration::from_secs(60);
    let proxy_addr = start_proxy(Arc::new(config)).await;
    post_messages(proxy_addr, request.to_owned()).await
}

fn count(events: &[(String, serde_json::Value)], kind: &str) -> usize {
    events.iter().filter(|(k, _)| k == kind).count()
}

/// One well-formed streamed message saying `text`.
fn assert_streamed_message(body: &str, text: &str) {
    let events = anthropic_events(body);
    assert_eq!(count(&events, "error"), 0, "{body}");
    assert_eq!(count(&events, "message_start"), 1, "{body}");
    assert_eq!(count(&events, "message_stop"), 1, "{body}");
    assert_eq!(events.last().unwrap().0, "message_stop", "{body}");
    assert!(body.contains(text), "{body}");
    let delta = events.iter().find(|(k, _)| k == "message_delta").unwrap();
    assert_eq!(delta.1["delta"]["stop_reason"], "end_turn", "{body}");
    assert_eq!(delta.1["usage"]["output_tokens"], 3, "{body}");
}

#[tokio::test]
async fn a_json_answer_to_a_streamed_request_reaches_the_client_as_a_stream() {
    let res = reply(
        STREAMED,
        completed_response_with_id("r1", "plain json"),
        None,
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "text/event-stream");
    assert_streamed_message(&res.text().await.unwrap(), "plain json");
}

#[tokio::test(start_paused = true)]
async fn a_slow_json_answer_is_spliced_in_behind_the_placeholder() {
    let upstream = completed_response_with_id("r1", "slow json");
    let res = reply(STREAMED, upstream, Some(Duration::from_secs(30))).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_streamed_message(&res.text().await.unwrap(), "slow json");
}

#[tokio::test]
async fn a_failed_json_answer_to_a_streamed_request_is_an_http_error() {
    let res = reply(STREAMED, FAILED_REPLY.to_owned(), None).await;
    assert!(res.status().is_server_error(), "{}", res.status());
    assert!(res.text().await.unwrap().contains("boom"));
}

#[tokio::test]
async fn a_streamed_answer_to_a_buffered_request_reaches_the_client_as_json() {
    let res = reply(
        BUFFERED,
        sse_run("r1", &sse_text(0, "streamed anyway"), "completed"),
        None,
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "application/json");
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "streamed anyway", "{body}");
    assert_eq!(body["stop_reason"], "end_turn", "{body}");
    assert_eq!(body["usage"]["output_tokens"], 5, "{body}");
}

#[tokio::test]
async fn a_failed_stream_answering_a_buffered_request_is_an_http_error() {
    let res = reply(
        BUFFERED,
        sse_run("r1", &sse_text(0, "half"), "failed"),
        None,
    )
    .await;
    assert!(res.status().is_server_error(), "{}", res.status());
    assert!(
        res.text()
            .await
            .unwrap()
            .contains("upstream response failed")
    );
}

/// The server-tool loop reads a streamed reply to a buffered run the same
/// way, so its tools are still served.
#[tokio::test]
async fn a_buffered_server_tool_turn_is_served_from_streamed_replies() {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    let call = sse_call(
        0,
        "proxy_web_search",
        "call_s",
        &serde_json::json!({"queries": ["rust"]}),
    );
    script(
        &upstream,
        vec![
            ok_response(sse_run("r1", &call, "completed")),
            ok_response(sse_run("r2", &sse_text(0, "Final answer."), "completed")),
        ],
    );
    let (engine, _) = start_fake_search_engine(FAKE_RESULTS_HTML).await;
    let proxy_addr = start_proxy(web_search_config(upstream_addr, engine)).await;

    let res = post_messages(proxy_addr, web_search_request(false)).await;
    assert_eq!(res.status(), StatusCode::OK);
    let body: serde_json::Value = res.json().await.unwrap();
    let content = content_of(&body);
    assert_eq!(blocks_of_type(content, "web_search_tool_result").len(), 1);
    assert!(body.to_string().contains("Final answer."), "{body}");
}

/// A stream labelled as JSON still gets through, if all at once.
#[tokio::test]
async fn a_stream_labelled_as_json_is_still_read() {
    for request in [STREAMED, BUFFERED] {
        let (upstream_addr, upstream) = start_fake_upstream().await;
        // `canned` is served as `application/json`.
        *upstream.canned.lock().await =
            Some(sse_run("r1", &sse_text(0, "mislabelled"), "completed"));
        let proxy_addr = start_proxy(make_proxy_config(upstream_addr)).await;

        let res = post_messages(proxy_addr, request.to_owned()).await;
        assert_eq!(res.status(), StatusCode::OK, "{request}");
        let body = res.text().await.unwrap();
        assert!(body.contains("mislabelled"), "{body}");
    }
}

/// A whole reply labelled as a stream is still parsed as one.
#[tokio::test]
async fn json_labelled_as_a_stream_is_still_read() {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    // `canned_stream` is served as `text/event-stream`.
    *upstream.canned_stream.lock().await = Some(completed_response_with_id("r1", "json as sse"));
    let proxy_addr = start_proxy(make_proxy_config(upstream_addr)).await;

    let res = post_messages(proxy_addr, BUFFERED.to_owned()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "application/json");
    let body = res.text().await.unwrap();
    assert!(body.contains("json as sse"), "{body}");
}
