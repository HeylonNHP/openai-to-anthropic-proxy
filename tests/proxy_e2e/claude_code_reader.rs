//! Does a client that reads the stream the way Claude Code does see the
//! search results?
//!
//! Claude Code's `WebSearch` tool makes a hidden, streamed request with the
//! `web_search_20250305` server tool, assembles the reply's content blocks,
//! and counts them (read from the shipped 2.1.332 binary):
//!
//! - `server_tool_use` blocks → one count; `web_search_tool_result` blocks →
//!   another; the CLI's "Did N searches" is the larger of the two. The
//!   `usage.server_tool_use.web_search_requests` counter is never read.
//! - A result's `content` is an array of hits, of which only `title` and `url`
//!   are read, or a single object with an `error_code`.
//! - With neither block in the reply, the CLI prints "Did no searches".
//!
//! [`ClaudeCodeView`] repeats that reading over the SSE the proxy sends.

use crate::harness::*;
use serde_json::Value;

/// What Claude Code derives from one nested search reply.
#[derive(Debug)]
struct ClaudeCodeView {
    /// `max(server_tool_use blocks, web_search_tool_result blocks)`.
    search_count: usize,
    /// The hits `(title, url)` of every array-shaped result.
    hits: Vec<(String, String)>,
    /// The `error_code` of every error-shaped result.
    errors: Vec<String>,
    /// The streamed query, rebuilt from `input_json_delta`s or the block.
    queries: Vec<String>,
}

/// Parse `text` as SSE: `(event name, data)` per frame.
fn frames(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter(|f| !f.trim().is_empty())
        .map(|f| {
            let mut name = String::new();
            let mut data = String::new();
            for line in f.lines() {
                if let Some(v) = line.strip_prefix("event: ") {
                    name = v.to_owned();
                } else if let Some(v) = line.strip_prefix("data: ") {
                    data.push_str(v);
                }
            }
            (name, serde_json::from_str(&data).expect("SSE data is JSON"))
        })
        .collect()
}

/// Rebuild the assistant message's content blocks from the frames, checking
/// the stream is well-formed on the way: `message_start` first,
/// `message_stop` last, block indexes sequential, one block open at a time.
fn assemble(frames: &[(String, Value)]) -> Vec<Value> {
    assert_eq!(frames.first().expect("frames").0, "message_start");
    assert_eq!(
        frames.last().expect("frames").0,
        "message_stop",
        "the stream must end with message_stop: {frames:#?}"
    );
    let mut blocks: Vec<Value> = Vec::new();
    let mut partial = String::new();
    let mut open: Option<usize> = None;
    for (name, data) in frames {
        match name.as_str() {
            "content_block_start" => {
                assert!(open.is_none(), "a block starts while another is open");
                let index = data["index"].as_u64().expect("index") as usize;
                assert_eq!(index, blocks.len(), "block indexes are sequential");
                let mut block = data["content_block"].clone();
                // Claude Code stores a `server_tool_use` with `input: ""` and
                // builds the input only from `input_json_delta`s, so whatever
                // input the start event carries is lost.
                if block["type"] == "server_tool_use" {
                    block["input"] = Value::Null;
                }
                blocks.push(block);
                partial.clear();
                open = Some(index);
            }
            "content_block_delta" => {
                let index = data["index"].as_u64().expect("index") as usize;
                assert_eq!(open, Some(index), "a delta for a block that is not open");
                let delta = &data["delta"];
                match delta["type"].as_str() {
                    Some("input_json_delta") => {
                        partial.push_str(delta["partial_json"].as_str().unwrap_or_default());
                    }
                    Some("text_delta") => {
                        let block = &mut blocks[index];
                        let mut text = block["text"].as_str().unwrap_or_default().to_owned();
                        text.push_str(delta["text"].as_str().unwrap_or_default());
                        block["text"] = Value::String(text);
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = open.take().expect("a stop with no open block");
                assert_eq!(data["index"].as_u64().map(|i| i as usize), Some(index));
                if !partial.is_empty() {
                    blocks[index]["input"] = serde_json::from_str(&partial).expect("input JSON");
                }
                // Nothing delivered: the input stays empty, as in Claude Code.
            }
            _ => {}
        }
    }
    assert!(open.is_none(), "a block was left open");
    blocks
}

/// Claude Code's `tn`.
fn claude_code_view(blocks: &[Value]) -> ClaudeCodeView {
    let (mut uses, mut results) = (0, 0);
    let mut hits = Vec::new();
    let mut errors = Vec::new();
    let mut queries = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("server_tool_use") => {
                uses += 1;
                if let Some(q) = block["input"]["query"].as_str() {
                    queries.push(q.to_owned());
                }
            }
            Some("web_search_tool_result") => {
                results += 1;
                match block["content"].as_array() {
                    Some(items) => hits.extend(items.iter().map(|h| {
                        (
                            h["title"].as_str().expect("hit title").to_owned(),
                            h["url"].as_str().expect("hit url").to_owned(),
                        )
                    })),
                    None => errors.push(
                        block["content"]["error_code"]
                            .as_str()
                            .expect("error_code")
                            .to_owned(),
                    ),
                }
            }
            _ => {}
        }
    }
    ClaudeCodeView {
        search_count: uses.max(results),
        hits,
        errors,
        queries,
    }
}

async fn stream_view(proxy: SocketAddr) -> (ClaudeCodeView, Vec<Value>, String) {
    let res = post_messages(proxy, web_search_request(true)).await;
    assert_eq!(res.status(), StatusCode::OK);
    let text = res.text().await.unwrap();
    let blocks = assemble(&frames(&text));
    (claude_code_view(&blocks), blocks, text)
}

fn script_search(upstream: &FakeUpstream, queries: &[&str], answer_body: String) {
    let ok = |body: String| FakeResponse {
        status: StatusCode::OK,
        body: Some(body),
    };
    script(
        upstream,
        vec![ok(web_search_call_response(queries)), ok(answer_body)],
    );
}

/// The normal case: two queries, both answered.
#[tokio::test]
async fn claude_code_counts_every_search_and_reads_every_hit() {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    script_search(
        &upstream,
        &["rust lints", "cargo deny"],
        completed_response_with_id("r2", "the answer"),
    );
    let (engine, _) = start_fake_search_engine(FAKE_RESULTS_HTML).await;
    let proxy_addr = start_proxy(web_search_config(upstream_addr, engine)).await;

    let (view, blocks, text) = stream_view(proxy_addr).await;

    assert_eq!(view.search_count, 2, "{view:?}\n{text}");
    assert_eq!(view.hits.len(), 4, "two hits for each of two queries");
    assert_eq!(view.hits[0].0, "First hit");
    assert!(view.hits[0].1.starts_with("http://"));
    assert!(view.errors.is_empty());
    assert_eq!(view.queries, ["rust lints", "cargo deny"]);
    // Every result names the search it answers.
    let ids: Vec<&str> = blocks
        .iter()
        .filter(|b| b["type"] == "server_tool_use")
        .map(|b| b["id"].as_str().unwrap())
        .collect();
    let result_ids: Vec<&str> = blocks
        .iter()
        .filter(|b| b["type"] == "web_search_tool_result")
        .map(|b| b["tool_use_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, result_ids);
    assert!(ids.iter().all(|id| id.starts_with("srvtoolu_")), "{ids:?}");
    assert!(text.contains("the answer"));
}

/// A search that fails is an error-shaped result, and still one search.
#[tokio::test]
async fn claude_code_reads_a_failed_search_as_an_error_result() {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    script_search(
        &upstream,
        &["blocked"],
        completed_response_with_id("r2", "I could not search."),
    );
    let (engine, _) = start_fake_search_engine(r#"<form id="challenge-form"></form>"#).await;
    let proxy_addr = start_proxy(web_search_config(upstream_addr, engine)).await;

    let (view, _, text) = stream_view(proxy_addr).await;

    assert_eq!(view.search_count, 1, "{view:?}\n{text}");
    assert!(view.hits.is_empty());
    assert_eq!(view.errors, ["unavailable"]);
}

/// The path from the field report: the first model run is slower than the
/// early-start window, so the stream opens with a placeholder `message_start`
/// and pings. The search blocks must still arrive and count.
#[tokio::test]
async fn claude_code_still_sees_the_search_after_an_early_start() {
    let (upstream_addr, upstream) = start_fake_upstream().await;
    script_search(
        &upstream,
        &["rust lints"],
        completed_response_with_id("r2", "late answer"),
    );
    // Past `START_AFTER` (10s) on the first run only.
    *upstream.delay_per_attempt.lock().await =
        VecDeque::from([Duration::from_secs(12), Duration::ZERO]);
    let (engine, _) = start_fake_search_engine(FAKE_RESULTS_HTML).await;
    // The default test timeout (10s) would cut the slow run off.
    let mut config = (*web_search_config(upstream_addr, engine)).clone();
    config.request_timeout = Duration::from_secs(30);
    let proxy_addr = start_proxy(Arc::new(config)).await;

    let started = std::time::Instant::now();
    let mut res = post_messages(proxy_addr, web_search_request(true)).await;
    assert_eq!(res.status(), StatusCode::OK);
    let first = res.chunk().await.unwrap().expect("a first chunk");
    assert!(
        started.elapsed() < Duration::from_secs(11),
        "the placeholder should open the stream at ~10s, not after the run: {:?}",
        started.elapsed()
    );
    let mut text = String::from_utf8_lossy(&first).into_owned();
    assert!(text.contains("event: message_start"), "{text}");
    while let Some(chunk) = res.chunk().await.unwrap() {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }

    let blocks = assemble(&frames(&text));
    let view = claude_code_view(&blocks);
    assert_eq!(text.matches("event: message_start").count(), 1);
    assert_eq!(
        view.search_count, 1,
        "{view:?}
{text}"
    );
    assert_eq!(view.hits.len(), 2);
    assert!(text.contains("late answer"));
}

/// A client that leaves while the tool is still searching stops the search: the
/// proxy does not keep querying the engine, and fetching pages, for nobody.
#[tokio::test]
async fn a_client_that_leaves_during_a_search_stops_the_search() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A slow search engine that counts the searches it is asked for.
    let asked: Arc<AtomicUsize> = Arc::default();
    let counter = asked.clone();
    let app = Router::new().route(
        "/html/",
        post(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(1500)).await;
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/html")
                    .body(Body::from(FAKE_RESULTS_HTML))
                    .unwrap()
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let (upstream_addr, upstream) = start_fake_upstream().await;
    script_search(
        &upstream,
        &["one", "two", "three"],
        completed_response_with_id("r2", "never wanted"),
    );
    let proxy_addr = start_proxy(web_search_config(upstream_addr, engine)).await;

    let mut res = post_messages(proxy_addr, web_search_request(true)).await;
    assert_eq!(res.status(), StatusCode::OK);
    // The stream is open; the first search is under way.
    let _ = res.chunk().await.unwrap();
    while asked.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(res);

    // Searches run one at a time, so a turn left running would ask for the
    // other two as well.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1, "the search went on");
    assert_eq!(
        upstream.received_all.lock().await.len(),
        1,
        "no second executor run for a client that left"
    );
}
