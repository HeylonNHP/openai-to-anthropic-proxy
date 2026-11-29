//! What `request_timeout` bounds: the silence in a streamed reply, the whole
//! of a buffered one.

use crate::harness::*;

/// A run that sends an event every `GAP` and takes well over `TIMEOUT` in all.
const GAP: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_millis(600);

fn long_run() -> String {
    let events: Vec<_> = (0..4)
        .flat_map(|i| sse_text(i, &format!("part {i}. ")))
        .collect();
    sse_run("r1", &events, "completed")
}

const PLAIN_STREAM: &str = r#"{"model":"gpt-4o","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"a"}]}"#;

/// The reply to `request` from a proxy with `request_timeout`, the upstream
/// pausing `gap` between its events.
async fn paced_reply(
    request: String,
    server_tools: bool,
    request_timeout: Duration,
    gap: Duration,
) -> reqwest::Response {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    script(&upstream, vec![ok_response(long_run())]);
    *upstream.event_gap.lock().await = Some(gap);
    let mut config = if server_tools {
        let (engine, _) = start_fake_search_engine(FAKE_RESULTS_HTML).await;
        (*all_server_tools_config(upstream_addr, engine)).clone()
    } else {
        (*make_proxy_config(upstream_addr)).clone()
    };
    config.request_timeout = request_timeout;
    let proxy_addr = start_proxy(Arc::new(config)).await;
    post_messages(proxy_addr, request).await
}

/// `request_timeout` bounds the silence in a streamed reply, not its length.
#[tokio::test]
async fn a_stream_may_outlast_the_request_timeout() {
    for (request, server_tools) in [
        (PLAIN_STREAM.to_owned(), false),
        (server_tools_request(true, &[SEARCH_DECL]), true),
    ] {
        let res = paced_reply(request, server_tools, TIMEOUT, GAP).await;
        let text = res.text().await.unwrap();
        let events = anthropic_events(&text);
        assert!(!events.iter().any(|(k, _)| k == "error"), "{text}");
        assert!(text.contains("part 3. "), "{server_tools}: {text}");
        assert_eq!(events.last().unwrap().0, "message_stop", "{text}");
    }
}

#[tokio::test]
async fn a_stream_silent_for_the_request_timeout_is_given_up() {
    for (request, server_tools) in [
        (PLAIN_STREAM.to_owned(), false),
        (server_tools_request(true, &[SEARCH_DECL]), true),
    ] {
        let res = paced_reply(request, server_tools, TIMEOUT, TIMEOUT * 3).await;
        let text = res.text().await.unwrap();
        let events = anthropic_events(&text);
        assert!(
            events.iter().any(|(k, _)| k == "error"),
            "{server_tools}: {text}"
        );
        assert!(!text.contains("part 3. "), "{text}");
    }
}

/// A buffered request keeps `request_timeout` as the limit on the whole
/// reply, however steadily its bytes arrive.
#[tokio::test]
async fn a_buffered_reply_may_not_outlast_the_request_timeout() {
    let request = PLAIN_STREAM.replace(r#""stream":true,"#, "");
    let res = paced_reply(request, false, TIMEOUT, GAP).await;
    assert_eq!(res.status(), StatusCode::GATEWAY_TIMEOUT);
}
