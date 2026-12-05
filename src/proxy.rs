//! axum router and request handlers.
//!
//! Wires together: read Anthropic request → translate to Responses →
//! forward to upstream → translate response (or stream) back → ship to
//! Claude Code.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use eventsource_stream::{EventStream, Eventsource};
use futures_util::{Stream, StreamExt};
use std::time::Duration;
use tracing::Instrument;

use crate::anthropic::{
    AnthropicModelInfo, AnthropicModelsList, CreateMessageRequest, StreamEvent,
};
use crate::capabilities::{self, CapabilityStore};
use crate::config::Config;
use crate::error::AppError;
use crate::model_rejection;
use crate::responses;
use crate::stream::StreamTranslator;
use crate::translate;
use crate::tui::MappingsStore;
use crate::upstream_gate::GatedResponse;

use eventsource_stream::Event as SseEvent;
use eventsource_stream::EventStreamError;

/// The HTTP client for every call to the upstream model.
///
/// It bounds only SILENCE: `request_timeout` without a byte, both before the
/// reply starts and between its parts. A total limit would cut off a healthy
/// streamed reply that is simply long. Every request that is not streamed sets
/// its own total with `.timeout()`.
pub fn upstream_client(request_timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .read_timeout(request_timeout)
        .build()
}

/// What limits one upstream request, on top of the client's silence bound.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Limit {
    /// A streamed reply: no limit on how long it takes in all.
    Stream,
    /// A reply read whole: it must be complete within this.
    Total(Duration),
}

/// Shared state passed to every handler.
///
/// `config` holds the static, startup-only settings (listen address,
/// upstream URL, API key, ...). `mappings` is the runtime, hot-editable
/// alias store; handlers take a snapshot from it at the start of each
/// request so an in-flight request finishes with the mapping it began
/// with. `output` is the per-process log sink that routes request
/// lines into the TUI log pane or, with `--no-tui`, to stdout.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub mappings: Arc<MappingsStore>,
    pub client: reqwest::Client,
    pub output: crate::tui::OutputSink,
    /// Process-lifetime token totals shared with the TUI.
    pub stats: Arc<crate::tui::SessionStatsStore>,
    /// Process-lifetime record of parameter support learned from
    /// upstream rejections (see [`crate::capabilities`]). Shared across
    /// every request so a fact learned once is applied everywhere.
    pub capabilities: Arc<CapabilityStore>,
    /// Inbound model names seen that are **not** in the alias map, so
    /// the operator can be told about them once each.
    ///
    /// A model that is not in `model_aliases.map` is passed through to the
    /// upstream unchanged. That is sometimes right (the upstream may serve
    /// the name itself) and sometimes the reason a request 404s — and it
    /// used to happen *silently*, which is how eleven upstream 404s went
    /// unremarked. This set makes the passthrough visible without
    /// flooding the log with one line per request.
    pub unmapped_models: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Set once the upstream has said it has no token-counting endpoint
    /// (see [`crate::count_tokens`]), so later counts go straight to the
    /// local estimate instead of costing a wasted request each.
    pub count_endpoint_unsupported: Arc<std::sync::atomic::AtomicBool>,
    /// Every upstream request goes through this: it queues requests past
    /// `max_concurrent_requests` and retries a `429` (see
    /// [`crate::upstream_gate`]).
    pub gate: crate::upstream_gate::UpstreamGate,
}

/// Make a client-controlled string safe to put in a log line.
///
/// Model names come from the client, so they can carry newlines, ANSI
/// escapes, or anything else that would forge a log record or repaint
/// the operator's terminal. Control characters are dropped and the
/// length is capped.
fn log_safe(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{7f}')
        .take(120)
        .collect();
    if cleaned.is_empty() {
        "<empty>".to_owned()
    } else {
        cleaned
    }
}

/// How many distinct unmapped inbound model names we remember before
/// stopping tracking new ones. A client could otherwise send an unbounded
/// number of them.
const MAX_TRACKED_UNMAPPED_MODELS: usize = 256;

/// Build the axum router.
pub fn router(
    config: Arc<Config>,
    mappings: Arc<MappingsStore>,
    client: reqwest::Client,
    output: crate::tui::OutputSink,
) -> Router {
    router_with_stats(
        config,
        mappings,
        client,
        output,
        Arc::new(crate::tui::SessionStatsStore::new()),
    )
}

/// Build a router using the process-lifetime stats store shared by the TUI.
pub fn router_with_stats(
    config: Arc<Config>,
    mappings: Arc<MappingsStore>,
    client: reqwest::Client,
    output: crate::tui::OutputSink,
    stats: Arc<crate::tui::SessionStatsStore>,
) -> Router {
    router_with_stores(
        config,
        mappings,
        client,
        output,
        stats,
        Arc::new(CapabilityStore::new()),
    )
}

/// Build a router with every long-lived store supplied by the caller.
///
/// `capabilities` is the process-lifetime record of parameter support
/// learned from upstream rejections. `main.rs` creates one and shares
/// it across the server paths so the knowledge survives for the whole
/// process rather than for a single connection.
pub fn router_with_stores(
    config: Arc<Config>,
    mappings: Arc<MappingsStore>,
    client: reqwest::Client,
    output: crate::tui::OutputSink,
    stats: Arc<crate::tui::SessionStatsStore>,
    capabilities: Arc<CapabilityStore>,
) -> Router {
    // Save the route-local body limit before moving `config` into state.
    let max_request_body_bytes = config.max_request_body_bytes;
    let gate = crate::upstream_gate::UpstreamGate::new(
        config.max_concurrent_requests,
        config.rate_limit_retries,
        config.max_retry_wait,
    );
    let state = AppState {
        gate,
        config,
        mappings,
        client,
        unmapped_models: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        count_endpoint_unsupported: Arc::default(),
        output,
        stats,
        capabilities,
    };
    // The shared-secret check is a route middleware, NOT a line in the
    // handler: axum runs the handler's `Bytes` extractor first, so a check
    // inside the handler only happens after the whole body (up to
    // `max_request_body_bytes`) has been buffered. As middleware it runs
    // before the body is touched, so an unauthenticated client cannot make
    // the proxy hold a large body in memory.
    let auth_state = state.clone();
    let limit_state = state.clone();
    // Both message routes take the same body, so they share one guard stack:
    // a configurable route-local cap keeps large tool-result screenshots
    // possible while rejecting oversized bodies before translation.
    let guarded = |route: axum::routing::MethodRouter<AppState>| {
        route
            .layer(axum::extract::DefaultBodyLimit::max(max_request_body_bytes))
            .route_layer(axum::middleware::from_fn_with_state(
                auth_state.clone(),
                require_proxy_key,
            ))
            .route_layer(axum::middleware::map_response_with_state(
                limit_state.clone(),
                explain_body_limit_rejection,
            ))
    };
    Router::new()
        .route("/v1/messages", guarded(post(handle_messages)))
        .route(
            "/v1/messages/count_tokens",
            guarded(post(crate::count_tokens::handle_count_tokens)),
        )
        .route("/healthz", get(handle_health))
        .route(
            "/v1/models",
            get(handle_models).route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                require_proxy_key,
            )),
        )
        .route(
            "/v1/models/{model_id}",
            get(handle_model).route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                require_proxy_key,
            )),
        )
        .with_state(state)
}

/// axum rejects an over-limit body with a bare `413` and a plain-text
/// message. Anthropic clients expect their JSON error envelope, and the
/// operator needs to be told which setting to raise, so rewrite that one
/// rejection. Responses that are already JSON (an upstream 413 passed
/// through as an [`AppError`]) are left alone.
async fn explain_body_limit_rejection(
    State(state): State<AppState>,
    response: Response,
) -> Response {
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if response.status() != StatusCode::PAYLOAD_TOO_LARGE || is_json {
        return response;
    }
    let limit = state.config.max_request_body_bytes;
    AppError::PayloadTooLarge(format!(
        "request body exceeds the proxy's limit of {limit} bytes; raise \
         `max_request_body_bytes` (or MAX_REQUEST_BODY_BYTES) to accept larger requests"
    ))
    .into_response()
}

/// Reject a request whose `X-Proxy-Key` is missing or wrong, before the
/// body is read. A no-op when no `proxy_key` is configured.
async fn require_proxy_key(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<Response, AppError> {
    check_proxy_key(&state.config, request.headers())?;
    Ok(next.run(request).await)
}

// ─── Handlers ─────────────────────────────────────────────────────────────

async fn handle_health() -> &'static str {
    "ok"
}

#[derive(Debug, serde::Deserialize, Default)]
struct ModelsQuery {
    /// Exclusive cursor: rows strictly after this id.
    after_id: Option<String>,
    /// Exclusive cursor: rows strictly before this id.
    before_id: Option<String>,
    /// Page size (Anthropic: default 20, 1..=1000). Claude Code always
    /// sends 1000, which returns the whole list.
    limit: Option<u32>,
}

#[derive(Debug, serde::Deserialize, Default)]
struct OpenAIModelsResponse {
    #[serde(default)]
    #[allow(dead_code)]
    object: String,
    #[serde(default)]
    data: Vec<OpenAIModel>,
}

#[derive(Debug, serde::Deserialize)]
struct OpenAIModel {
    id: String,
    #[serde(default)]
    #[allow(dead_code)]
    object: String,
    #[serde(default)]
    created: i64,
    #[serde(default)]
    #[allow(dead_code)]
    _owned_by: String,
}

/// Fold one `model_info` entry (see [`crate::config::ModelInfoEntry`])
/// onto a model row. Fields the operator did not configure leave the row
/// alone; `created_at` overrides whatever date the row already carries.
fn apply_model_info(row: &mut AnthropicModelInfo, info: Option<&crate::config::ModelInfoEntry>) {
    let Some(info) = info else { return };
    if let Some(v) = info.max_input_tokens {
        row.max_input_tokens = Some(v);
    }
    if let Some(v) = info.max_tokens {
        row.max_tokens = Some(v);
    }
    if let Some(v) = &info.capabilities {
        row.capabilities = Some(v.clone());
    }
    if let Some(v) = &info.description {
        row.description = Some(v.clone());
    }
    if let Some(v) = &info.created_at {
        row.created_at = v.clone();
    }
}

/// A row for a name the proxy synthesises — an alias key or the fallback
/// model — where `id` and `display_name` are that name. `inherited` is
/// the release date of the upstream model it maps to, when the upstream's
/// list carried one; with none, the date is the epoch, Anthropic's
/// documented "unknown" value.
fn alias_model_row(name: &str, inherited: Option<i64>) -> AnthropicModelInfo {
    let created = inherited.filter(|secs| *secs > 0).unwrap_or(0);
    AnthropicModelInfo {
        r#type: "model",
        id: name.to_owned(),
        display_name: name.to_owned(),
        created_at: epoch_to_rfc3339(created as u64),
        description: None,
        max_input_tokens: None,
        max_tokens: None,
        capabilities: None,
    }
}

/// Anthropic's `GET /v1/models` paging (this sorts first): `after_id` /
/// `before_id` are exclusive cursors over the id order, `limit` caps the
/// page (default 20, 1..=1000 — anything else is a 400). `first_id` /
/// `last_id` are the boundaries of the page just returned, ready to feed
/// back as the opposite cursor, and explicit `null` on an empty page as
/// Anthropic sends. `has_more` says the cursor window still holds rows
/// past this page.
fn page_models(
    mut data: Vec<AnthropicModelInfo>,
    after_id: Option<&str>,
    before_id: Option<&str>,
    limit: Option<u32>,
) -> Result<AnthropicModelsList, AppError> {
    let limit = limit.unwrap_or(20);
    if !(1..=1000).contains(&limit) {
        return Err(AppError::BadRequest(format!(
            "limit must be between 1 and 1000, got {limit}"
        )));
    }
    data.sort_by(|a, b| a.id.cmp(&b.id));
    let start = after_id.map_or(0, |a| data.partition_point(|m| m.id.as_str() <= a));
    let end = before_id.map_or(data.len(), |b| data.partition_point(|m| m.id.as_str() < b));
    let end = end.clamp(start, data.len());
    let stop = (start + limit as usize).min(end);
    let has_more = stop < end;
    let page: Vec<AnthropicModelInfo> = data.drain(start..stop).collect();
    let first_id = page.first().map(|m| m.id.clone());
    let last_id = page.last().map(|m| m.id.clone());
    Ok(AnthropicModelsList {
        data: page,
        has_more,
        first_id,
        last_id,
    })
}

async fn handle_models(
    State(state): State<AppState>,
    Query(q): Query<ModelsQuery>,
    headers: HeaderMap,
) -> Result<Json<AnthropicModelsList>, AppError> {
    let data = collect_model_rows(&state, &headers).await?;
    page_models(data, q.after_id.as_deref(), q.before_id.as_deref(), q.limit).map(Json)
}

/// `GET /v1/models/{model_id}` — one model as Anthropic's bare Model
/// object, no envelope.
///
/// The SDK reads `id` / `max_input_tokens` / `max_tokens` off the top
/// level, and without a JSON content type the body would arrive as a
/// string and every field would read as undefined. The id may be a
/// client-facing alias key or an upstream name — "model identifier or
/// alias", as the docs put it. Unknown query parameters (`?beta=true`
/// from older SDK routes) are ignored: there is no `Query` extractor.
async fn handle_model(
    State(state): State<AppState>,
    Path(model_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<AnthropicModelInfo>, AppError> {
    let rows = collect_model_rows(&state, &headers).await?;
    find_model_row(&rows, &model_id)
        .cloned()
        .map(Json)
        .ok_or_else(|| AppError::NotFound(format!("model with id {model_id:?} not found")))
}

/// The row for `requested`: an exact id match first — alias keys are
/// rows of their own — then the raw upstream id that
/// `prefix_models_for_discovery` may have hidden behind a `claude-`
/// prefix (`display_name` keeps the raw name).
fn find_model_row<'a>(
    rows: &'a [AnthropicModelInfo],
    requested: &str,
) -> Option<&'a AnthropicModelInfo> {
    rows.iter()
        .find(|row| row.id == requested)
        .or_else(|| rows.iter().find(|row| row.display_name == requested))
}

/// Every row that `GET /v1/models` and `GET /v1/models/{id}` serve.
///
/// The upstream's own `/v1/models` mirrored into Anthropic shape (or,
/// when the upstream has none, just the configured aliases), plus the
/// alias and default-model entries, each enriched from `model_info`.
async fn collect_model_rows(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Vec<AnthropicModelInfo>, AppError> {
    let url = format!(
        "{}/v1/models",
        state.config.upstream_base_url.trim_end_matches('/')
    );
    let mut req = state.client.get(&url).timeout(state.config.request_timeout);
    let api_key = state.config.upstream_api_key.clone();
    let key = if api_key.is_empty() {
        None
    } else {
        Some(api_key.as_str())
    };
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    // Forward anthropic-version if present (harmless upstream).
    if let Some(v) = headers
        .get("anthropic-version")
        .and_then(|v| v.to_str().ok())
    {
        req = req.header("anthropic-version", v);
    }
    let resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        // Fall back to rows derived solely from configured aliases +
        // default_model when the upstream does not expose /v1/models
        // (common for some gateways).
        if status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED {
            return Ok(build_models_list_from_aliases(state));
        }
        return Err(map_upstream_error(status, &body));
    }
    let upstream: OpenAIModelsResponse = match resp.json().await {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!("upstream /v1/models returned non-JSON body: {e}");
            return Ok(build_models_list_from_aliases(state));
        }
    };

    let mut data: Vec<AnthropicModelInfo> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // The upstream's release dates, so alias rows can inherit them.
    let mut upstream_created: std::collections::BTreeMap<String, i64> =
        std::collections::BTreeMap::new();
    for m in upstream.data {
        upstream_created.insert(m.id.clone(), m.created);
        if !seen.insert(m.id.clone()) {
            continue;
        }
        let id = if state.config.prefix_models_for_discovery
            && !(m.id.starts_with("claude") || m.id.starts_with("anthropic"))
        {
            format!("claude-{}", m.id)
        } else {
            m.id.clone()
        };
        let mut row = AnthropicModelInfo {
            r#type: "model",
            id: id.clone(),
            display_name: m.id.clone(),
            created_at: epoch_to_rfc3339(m.created as u64),
            description: None,
            max_input_tokens: None,
            max_tokens: None,
            capabilities: None,
        };
        // Config keys either the id the client sees or the raw one.
        let info = state
            .config
            .model_info
            .get(&id)
            .or_else(|| state.config.model_info.get(&m.id));
        apply_model_info(&mut row, info);
        data.push(row);
    }

    // Merge in configured alias keys (the inbound names like claude-sonnet-5)
    // so they show up in the /model picker and resolve through the alias map.
    let (alias_map, default_model) = load_live_mappings(state);
    for inbound in alias_map.keys() {
        if !seen.insert(inbound.clone()) {
            continue;
        }
        // An alias row carries the release date of the upstream model it
        // maps to, when the upstream's list had one.
        let inherited = alias_map
            .get(inbound)
            .and_then(|target| upstream_created.get(target))
            .copied();
        let mut row = alias_model_row(inbound, inherited);
        apply_model_info(&mut row, state.config.model_info.get(inbound));
        data.push(row);
    }
    if let Some(fb) = default_model
        && seen.insert(fb.clone())
    {
        let inherited = upstream_created.get(&fb).copied();
        let mut row = alias_model_row(&fb, inherited);
        apply_model_info(&mut row, state.config.model_info.get(&fb));
        data.push(row);
    }

    Ok(data)
}

/// The rows for a list built only from configured aliases — the upstream
/// has no `/v1/models` to mirror. With no upstream list there is nothing
/// to inherit a release date from; `model_info` may still supply one.
/// [`page_models`] sorts and pages the result at the call site.
fn build_models_list_from_aliases(state: &AppState) -> Vec<AnthropicModelInfo> {
    let mut data: Vec<AnthropicModelInfo> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let (alias_map, default_model) = load_live_mappings(state);
    for inbound in alias_map.keys() {
        if seen.insert(inbound.clone()) {
            let mut row = alias_model_row(inbound, None);
            apply_model_info(&mut row, state.config.model_info.get(inbound));
            data.push(row);
        }
    }
    if let Some(fb) = default_model
        && seen.insert(fb.clone())
    {
        let mut row = alias_model_row(&fb, None);
        apply_model_info(&mut row, state.config.model_info.get(&fb));
        data.push(row);
    }
    data
}

// Map* hold the configured alias keys in their canonical form.
fn load_live_mappings(
    state: &AppState,
) -> (std::collections::BTreeMap<String, String>, Option<String>) {
    let rt = state.mappings.load_live();
    (rt.map.clone(), rt.default_model.clone())
}

/// Convert a Unix timestamp (seconds) into an RFC3339 string in UTC.
// (Howard Hinnant civil-from-days algorithm, no external deps.)
pub(crate) fn epoch_to_rfc3339(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    // civil from days
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = mp + if mp < 10 { 3 } else { -9 };
    let year = if mp >= 10 { y + 1 } else { y };
    let mon = mo;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, mon, d, h, m, s
    )
}

/// Resolve the inbound model name to the upstream model name BEFORE
/// building the request — so the reasoning-effort lookup uses the
/// *resolved* name (e.g. an aliased `claude-sonnet-5` request picks
/// up the reasoning entry for `gpt-5.4-mini`, not the entry for
/// `claude-sonnet-5`). The snapshot is what makes TUI edits take
/// effect: the static `Config::model_aliases` is the startup-only
/// seed, while `mappings` is what the operator sees when they hit `e`
/// in the TUI.
///
/// Shared by `/v1/messages` and `/v1/messages/count_tokens`, so a count
/// is always made against the model the real request would use.
pub(crate) fn resolve_upstream_model(
    state: &AppState,
    mappings: &crate::tui::RuntimeMappings,
    inbound: &str,
) -> String {
    let upstream_model = {
        let resolved = mappings.resolve(inbound);
        if resolved == inbound
            && state.config.prefix_models_for_discovery
            && (inbound.starts_with("claude-") || inbound.starts_with("anthropic-"))
        {
            inbound
                .strip_prefix("claude-")
                .or_else(|| inbound.strip_prefix("anthropic-"))
                .unwrap_or(inbound)
                .to_owned()
        } else {
            resolved
        }
    };
    // An inbound name that is not in the alias map is passed through
    // unchanged. That is legitimate when the upstream serves the name
    // itself, but it is also exactly how a request ends up 404ing — and
    // it used to happen silently. Say so, once per distinct name.
    if !mappings.map.contains_key(inbound) {
        let first_time = state
            .unmapped_models
            .lock()
            .map(|mut seen| {
                // Bounded: a client could otherwise send an unbounded
                // number of distinct model names.
                if seen.len() >= MAX_TRACKED_UNMAPPED_MODELS {
                    return false;
                }
                seen.insert(inbound.to_owned())
            })
            .unwrap_or(false);
        if first_time {
            tracing::warn!(
                inbound_model = %log_safe(inbound),
                upstream_model = %log_safe(&upstream_model),
                "inbound model is not in the alias map; passing it through unchanged"
            );
            state.output.emit(crate::tui::LogLine {
                kind: crate::tui::LogKind::Warning,
                text: format!(
                    "  \u{26a0} {} is not in the alias map — add it to model_aliases.map \
                     (sent to the upstream as {})",
                    log_safe(inbound),
                    log_safe(&upstream_model)
                ),
            });
        }
    }
    upstream_model
}

/// Process-wide request counter. Every line logged while a `/v1/messages`
/// request is handled carries its number (the `req{id=N}` span), so one
/// request can be followed through retries, fallbacks and tool rounds even
/// when several run at once.
static REQUEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// The `/v1/messages` handler: runs the request inside a `req{id=N}` span and
/// logs one closing line with the outcome and the time taken.
///
/// For a streamed reply the line marks the point the response *starts*, not
/// when the stream ends: a failure part-way through the stream is reported by
/// the stream itself.
async fn handle_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AppError> {
    let span = tracing::info_span!("req", id = REQUEST_SEQ.fetch_add(1, Ordering::Relaxed));
    async move {
        let start = Instant::now();
        let result = handle_messages_inner(state, headers, body).await;
        let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        match &result {
            Ok(response) => tracing::info!(
                status = response.status().as_u16(),
                elapsed_ms,
                "← request finished"
            ),
            Err(err) => tracing::warn!(error = %err, elapsed_ms, "← request failed"),
        }
        result
    }
    .instrument(span)
    .await
}

async fn handle_messages_inner(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AppError> {
    // Authentication (`X-Proxy-Key`) is enforced by the `require_proxy_key`
    // route middleware, which runs before this extractor buffers the body.

    let req: CreateMessageRequest = serde_json::from_slice(&body)
        .map_err(|e| AppError::BadRequest(format!("invalid request body: {e}")))?;

    // `max_tokens: 0` is Anthropic's cache pre-warm, and it is a buffered
    // call: Anthropic refuses it together with `stream: true` — the live
    // prompt-caching docs say a `max_tokens: 0` request "is rejected with
    // an `invalid_request_error`" when `stream: true` is set — so do we.
    if req.max_tokens == 0 && req.stream == Some(true) {
        return Err(AppError::BadRequest(
            "max_tokens: 0 (a cache pre-warm) cannot be combined with stream: true".to_owned(),
        ));
    }

    // Snapshot the runtime mappings at handler entry. A change
    // applied mid-request never tears the snapshot — the request
    // finishes with the mappings it started with. This matches the
    // design contract on `MappingsStore` (see `tui/runtime.rs`):
    // readers vastly outnumber writers, so we take a cheap atomic
    // refcount bump and release the snapshot when the handler ends.
    let mappings_snapshot = state.mappings.load_live().clone();

    let upstream_model = resolve_upstream_model(&state, &mappings_snapshot, &req.model);
    // Resolve the reasoning intent from the client's explicit signals
    // (output_config.effort, thinking.type = "disabled") against the
    // configured effort/thinking-disabled maps, falling back to the
    // fixed per-model config when the client sent neither. Owned here so
    // `req` can move into `Attempt` without a self-referential borrow.
    let requested_effort = req.output_config.as_ref().and_then(|oc| oc.effort.clone());
    let thinking_disabled = req
        .thinking
        .as_ref()
        .is_some_and(|t| t.r#type.eq_ignore_ascii_case("disabled"));
    // Both the first attempt and the `default_model` fallback go through
    // `build_outbound`, so their policies cannot drift apart.
    // `ReasoningReplay` holds a `Cell` (!Sync): read its counter in the
    // log below and let it drop before `Attempt::run` reaches an await.
    let (outbound, registry) = {
        let (outbound, registry, reasoning_replay) = build_outbound(
            &req,
            state.config.as_ref(),
            &upstream_model,
            requested_effort.as_deref(),
            thinking_disabled,
        )?;

        // Serialize once, log a short summary, and stash the full body for
        // the error path. The body is the single most useful artifact when
        tracing::info!(
            inbound_model = %log_safe(&req.model),
            upstream_model = %log_safe(&outbound.model),
            stream = outbound.stream,
            tools = outbound.tools.as_ref().map_or(0, Vec::len),
            inbound_thinking = ?req.thinking.as_ref().map(|t| t.r#type.as_str()),
            inbound_effort = ?requested_effort,
            reasoning_effort = ?outbound.reasoning.as_ref().map(|r| r.effort.clone()),
            // How many characters of prior reasoning were replayed upstream in
            // this request. Reads 0 on every request once the upstream stops
            // producing a reasoning summary — at that point the replay has
            // silently become a no-op. This is the first attempt's count; a
            // `default_model` fallback re-translates into its own counter.
            replayed_chars = reasoning_replay.replayed_chars.get(),
            // Size of what is being sent, so a failing request can be set
            // beside one that worked without reading the full body.
            body_bytes = serde_json::to_vec(&outbound).map_or(0, |b| b.len()),
            input_items = match &outbound.input {
                responses::Input::Items(items) => items.len(),
                responses::Input::Text(_) => 1,
            },
            "→ upstream"
        );
        (outbound, registry)
    };

    let start = Instant::now();

    // Print a user-readable request summary to the terminal.
    let tool_count = outbound.tools.as_ref().map_or(0, Vec::len);
    let msg_count = req.messages.len();
    let stream_label = if outbound.stream { "  |  stream" } else { "" };
    let reasoning = outbound
        .reasoning
        .as_ref()
        .map(|r| format!("  |  reasoning: {}", r.effort))
        .unwrap_or_default();
    state.output.emit(crate::tui::LogLine {
        kind: crate::tui::LogKind::Inbound,
        text: format!(
            "  → {} → {}  |  {} tools  |  {} messages{}{}",
            log_safe(&req.model),
            log_safe(&outbound.model),
            tool_count,
            msg_count,
            stream_label,
            reasoning
        ),
    });

    // The number of input items produced by the ORIGINAL translation.
    // Anything appended after that (advisor advice injection, corrective
    // retry input) must survive a `default_model` re-translation.
    let baseline_input_len = match &outbound.input {
        responses::Input::Items(items) => items.len(),
        responses::Input::Text(_) => 0,
    };

    Attempt {
        state,
        headers,
        req,
        outbound,
        registry,
        start,
        mappings_snapshot,
        baseline_input_len,
        fallback_used: false,
        param_retries: 0,
        attempt: 1,
        requested_effort,
        thinking_disabled,
    }
    .run()
    .await
}

/// One POST to the upstream with the shared headers. Extracted from the
/// retry loop so the hidden validation-retry path can reuse it.
///
/// `limit` must match the body: [`Limit::Stream`] only for a request that
/// asks for a stream. A buffered call passes its total, normally
/// `request_timeout`; the advisor and web search compaction may pass less, to
/// keep a hung side call from stalling the whole turn.
pub(crate) async fn send_upstream_once<B: serde::Serialize + Sync + ?Sized>(
    state: &AppState,
    url: &str,
    headers: &HeaderMap,
    outbound: &B,
    limit: Limit,
) -> Result<GatedResponse, AppError> {
    let mut upstream_req = state
        .client
        .post(url)
        .header(header::CONTENT_TYPE, "application/json")
        .bearer_auth(&state.config.upstream_api_key)
        .json(outbound);
    if let Limit::Total(timeout) = limit {
        upstream_req = upstream_req.timeout(timeout);
    }

    // Forward a few select headers if the client set them (e.g. tracing
    // identifiers). We don't blindly forward — that risks leaking
    // credentials or breaking the upstream contract.
    for key in ["x-request-id", "anthropic-version"] {
        if let Some(v) = headers.get(key) {
            upstream_req = upstream_req.header(key, v.clone());
        }
    }

    state.gate.send(upstream_req).await.map_err(AppError::from)
}

/// Whether the upstream says its reply is a stream: `None` when its
/// `Content-Type` is neither SSE nor JSON, and the request is trusted.
fn declares_stream(resp: &GatedResponse) -> Option<bool> {
    let value = resp.headers().get(header::CONTENT_TYPE)?.to_str().ok()?;
    let value = value.to_ascii_lowercase();
    if value.contains("text/event-stream") {
        Some(true)
    } else {
        value.contains("application/json").then_some(false)
    }
}

/// Whether a body that has been read is a stream. The body decides, since
/// upstreams mislabel it both ways; `declared` settles one that shows neither.
fn is_stream_body(body: &[u8], declared: Option<bool>) -> bool {
    let body = body.trim_ascii_start();
    if body.starts_with(b"{") {
        return false;
    }
    // `:` opens an SSE comment, which some gateways send first.
    let opens_sse = [&b"event:"[..], b"data:", b"id:", b":"]
        .iter()
        .any(|start| body.starts_with(start));
    opens_sse || declared == Some(true)
}

/// Read and parse a non-streaming upstream body. Extracted so the
/// hidden validation-retry loop can re-read a fresh response.
pub(crate) async fn parse_upstream_body(
    resp: GatedResponse,
) -> Result<responses::ResponsesResponse, AppError> {
    parse_body(&resp.bytes().await?)
}

fn parse_body(bytes: &[u8]) -> Result<responses::ResponsesResponse, AppError> {
    tracing::debug!(
        raw_body = %String::from_utf8_lossy(bytes),
        "raw upstream response (non-streaming)"
    );
    serde_json::from_slice(bytes).map_err(|e| {
        AppError::upstream(
            StatusCode::BAD_GATEWAY,
            format!("upstream returned non-JSON body: {e}"),
        )
    })
}

/// One reusable request-execution unit: everything the request handler
/// used to own as locals. Keeping the policy in one struct means a future
/// caller can re-run the whole pipe without duplicating the preamble.
pub(crate) struct Attempt {
    pub(crate) state: AppState,
    pub(crate) headers: HeaderMap,
    pub(crate) req: CreateMessageRequest,
    pub(crate) outbound: responses::ResponsesRequest,
    // Original (client-supplied) tool schemas captured at request
    // translation; threaded to both response paths so tool-call
    // arguments can be repaired before shipping. Rebuilt by the
    // fallback-model path so its repaired-input path stays bound to
    // that attempt's tools.
    pub(crate) registry: crate::repair::ToolSchemaRegistry,
    start: Instant,
    // Snapshot of the runtime mappings taken at handler entry. Used
    // for the `default_model` fallback so an edit made mid-request
    // doesn't tear the response — the same contract the alias
    // resolution above honours.
    mappings_snapshot: Arc<crate::tui::RuntimeMappings>,
    // Retry-loop state. `param_retries` is bounded by
    // `RequestParam::ALL.len()`, `attempt` gates the one-shot
    // `default_model` fallback, and `fallback_used` drives stats
    // attribution and the streaming `Drop` hook.
    fallback_used: bool,
    param_retries: usize,
    attempt: u8,
    // Policy inputs, resolved once from the client's explicit signals.
    requested_effort: Option<String>,
    /// The client asked for no thinking (`thinking: {type: "disabled"}`).
    /// It decides the upstream request, and it decides the response too:
    /// Anthropic returns no `thinking` block for such a request, so none
    /// may reach the client.
    pub(crate) thinking_disabled: bool,
    /// Input-item count of the original translation. Used by the
    /// `default_model` fallback to carry over items the advisor session (or
    /// a corrective retry) appended to `outbound.input` since then.
    baseline_input_len: usize,
}

/// The successful upstream response. `Streaming` is a stream that was asked
/// for and arrived: it owns the RAW upstream response so the caller can still
/// consume `.bytes_stream()`. `Buffered` is a whole reply: one asked for, or
/// one the upstream sent although a stream was asked for.
pub(crate) enum Outcome {
    Streaming(GatedResponse),
    Buffered(responses::ResponsesResponse),
}

/// Translate one inbound request for one upstream model. Both the first
/// attempt and the `default_model` fallback call this, so reasoning,
/// prompt-caching, reasoning-replay and the cache key are recomputed from
/// the same policy rather than being hand-applied twice.
pub(crate) fn build_outbound(
    req: &CreateMessageRequest,
    config: &Config,
    model: &str,
    requested_effort: Option<&str>,
    thinking_disabled: bool,
) -> Result<
    (
        responses::ResponsesRequest,
        crate::repair::ToolSchemaRegistry,
        crate::config::ReasoningReplay,
    ),
    AppError,
> {
    let reasoning_decision =
        config.reasoning_for_request(model, requested_effort, thinking_disabled);
    let prompt_caching = config.prompt_caching_for_model(model);
    let reasoning_replay = config.reasoning_replay_for_model(model);
    // A request Anthropic itself would reject (a search/fetch tool with both
    // domain lists) is refused here, before any upstream call.
    if let Some(tools) = req.tools.as_deref() {
        crate::anthropic::validate_server_tool_options(tools).map_err(AppError::BadRequest)?;
    }
    let (mut outbound, registry) = translate::anthropic_to_responses_with(
        req,
        Some(reasoning_decision),
        &prompt_caching,
        &reasoning_replay,
        config.tool_result_images,
        config.forward_documents,
        config.system_message_placement,
    )
    .map_err(|e| AppError::BadRequest(format!("translation error: {e}")))?;
    // The translator copies the inbound model name verbatim; rewrite
    // it here so the upstream sees the alias-resolved name.
    outbound.model = model.to_owned();

    // Floor the output cap. OpenAI-style upstreams reportedly refuse a
    // `max_output_tokens` below 16, but Claude Code probes with `max_tokens: 1`
    // and Anthropic accepts 0 (a cache pre-warm). Done here, after the model
    // is final, so every attempt gets it. `min_output_tokens = 0` disables it.
    let floor = config.min_output_tokens;
    if floor > 0
        && let Some(cap) = outbound.max_output_tokens
        && cap < floor
    {
        tracing::debug!(
            requested = cap,
            sent = floor,
            "raised max_output_tokens to the configured floor"
        );
        outbound.max_output_tokens = Some(floor);
    }

    // Ask for a reasoning summary: an OpenAI-style upstream returns reasoning
    // text only when it is requested, and that text becomes the `thinking`
    // block. Done here, after the model is final, so a `default_model` retry
    // picks the summary setting of the model it actually calls.
    if let Some(reasoning) = outbound.reasoning.as_mut() {
        reasoning.summary = config.reasoning_summary_for(model, &reasoning.effort);
    }

    // B9: the translator's NAME-ONLY check preserves the `# Advisor Tool`
    // section whenever an inbound tool is named `advisor`, but the
    // schema-less declaration is DROPPED on translation. With the shipped
    // default (`advisor.enabled = false`) that left the executor told to
    // call a tool it does not have. Re-apply ONE single-section strip here
    // ONLY when the translator skipped it (`has_inbound_advisor_tool`) and
    // the advisor pipeline is inactive. The ordinary no-declaration path
    // already stripped once during translation; stripping again would eat a
    // SECOND unrelated section and break byte identity with 17f8329.
    // When the pipeline is active, the synthesized tool is usable so both
    // sections are deliberately preserved.
    if crate::tools::advisor::has_inbound_advisor_tool(req)
        && !crate::tools::advisor::active(config, req)
    {
        if let Some(instructions) = outbound.instructions.as_mut() {
            translate::strip_advisor_tool_instructions(instructions);
        }
        // The same section can sit in a system message kept in the
        // conversation (`system_message_placement = "inline"`).
        if let responses::Input::Items(items) = &mut outbound.input {
            translate::strip_advisor_from_system_items(items);
        }
    }

    // If the operator configured a prompt-cache key, forward it. This
    // is done after translation so the key is independent of the
    // alias-resolved model name.
    if !prompt_caching.models.is_empty() {
        outbound.prompt_cache_key = prompt_caching.cache_key;
    }

    // The advisor's three-field declaration has no input_schema, so the
    // translator's filter_map drops it. Synthesize an ordinary zero-argument
    // Responses function tool here instead of special-casing translate.rs.
    // Both the first attempt AND a default_model fallback re-translation go
    // through this function, so neither can lose the tool or accidentally
    // re-enable upstream streaming.
    // Every server tool the client declared (and the operator enabled) is
    // offered to the executor at once, so the model can use any mix of them
    // in one turn. Each `prepare` is a no-op unless its tool is declared and
    // enabled, and each adds its own internal function tool (named so they
    // cannot collide), then forces the outbound request to be buffered: the
    // executor must be re-run with the tool outputs before the turn can end.
    //
    // * `web_search` also removes the upstream's built-in search tool (the
    //   translator added it), so the model never has two search tools.
    // * `web_fetch` and the advisor are declared without an `input_schema`,
    //   so the translator drops them; these synthesize the function tools.
    crate::tools::web_search::prepare(req, &mut outbound, &config.web_search);
    crate::tools::advisor::prepare(req, &mut outbound, &config.advisor);
    crate::tools::web_fetch::prepare(req, &mut outbound, &config.web_fetch);
    Ok((outbound, registry, reasoning_replay))
}

/// The response headers worth keeping in the log: the provider's request ids
/// (what support asks for), the edge trace id, and `Retry-After`. A fixed list
/// on purpose: never log headers wholesale, as some carry credentials.
const UPSTREAM_TRACE_HEADERS: [&str; 5] = [
    "x-request-id",
    "openai-request-id",
    "request-id",
    "cf-ray",
    "retry-after",
];

/// `name=value` pairs for [`UPSTREAM_TRACE_HEADERS`] present in `headers`,
/// space-separated; `-` when none is. Values are cleaned by [`log_safe`].
fn upstream_trace_headers(headers: &HeaderMap) -> String {
    let pairs: Vec<String> = UPSTREAM_TRACE_HEADERS
        .iter()
        .filter_map(|name| {
            let value = headers.get(*name)?.to_str().ok()?;
            Some(format!("{name}={}", log_safe(value)))
        })
        .collect();
    if pairs.is_empty() {
        "-".to_owned()
    } else {
        pairs.join(" ")
    }
}

/// The upstream Responses endpoint: the base URL plus `upstream_path`.
pub(crate) fn upstream_url(config: &Config) -> String {
    format!(
        "{}{}",
        config.upstream_base_url.trim_end_matches('/'),
        config.upstream_path
    )
}

impl Attempt {
    pub(crate) fn url(&self) -> String {
        upstream_url(&self.state.config)
    }

    /// Send `outbound` once, limited as its `stream` flag calls for.
    async fn send_once(&self, url: &str) -> Result<GatedResponse, AppError> {
        let limit = if self.outbound.stream {
            Limit::Stream
        } else {
            Limit::Total(self.state.config.request_timeout)
        };
        send_upstream_once(&self.state, url, &self.headers, &self.outbound, limit).await
    }

    /// The whole reply in `resp`. An upstream that streams one anyway has
    /// its events collected into the response they describe.
    async fn read_whole(
        &self,
        resp: GatedResponse,
    ) -> Result<responses::ResponsesResponse, AppError> {
        let declared = declares_stream(&resp);
        // Read to the end first, so a broken or overdue body fails as it
        // would for any other buffered reply.
        let bytes = resp.bytes().await?;
        if !is_stream_body(&bytes, declared) {
            return parse_body(&bytes);
        }
        tracing::warn!("the upstream streamed a reply that is being read whole");
        crate::tools::server_loop::live::collect(
            bytes,
            self.outbound.model.clone(),
            self.registry.clone(),
        )
        .await
    }

    /// Send repeatedly until the upstream answers with a success status.
    /// Owns the `capabilities.apply_known` before the first send and after
    /// a fallback re-translation, the parameter-strip retry (bounded by
    /// `RequestParam::ALL.len()`), the one-shot `attempt == 1`
    /// `default_model` fallback and `map_upstream_error`. Returns the raw
    /// response so the streaming branch can still take `.bytes_stream()`.
    async fn send_success(&mut self, url: &str) -> Result<GatedResponse, AppError> {
        // Apply anything already learned about this model before the first
        // send, so a fact cached on an earlier request (or by a concurrent
        // one) is honoured immediately instead of re-triggering the 400.
        let already_dropped = self.state.capabilities.apply_known(&mut self.outbound);
        if !already_dropped.is_empty() {
            tracing::debug!(
                model = %self.outbound.model,
                params = ?already_dropped,
                "omitting parameters previously rejected by this model"
            );
        }
        loop {
            let resp = self.send_once(url).await?;
            let status = resp.status();
            let trace = upstream_trace_headers(resp.headers());
            let elapsed_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
            if status.is_success() {
                tracing::info!(
                    %status,
                    elapsed_ms,
                    upstream_headers = %trace,
                    model = %log_safe(&self.outbound.model),
                    "← upstream ok"
                );
                break Ok(resp);
            }
            // Read before the body consumes the response.
            let retry_after = crate::error::parse_retry_after(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            // The body of the request that actually failed. Serialised from
            // `outbound` right here, so it reflects *this* attempt — including
            // a `default_model` fallback and any parameter the capability
            // store stripped. (The old code read a task-local captured before
            // the loop, which meant the log showed the pre-fallback body.)
            let sent = serde_json::to_string(&self.outbound).unwrap_or_default();
            tracing::warn!(
                %status,
                body = %body,
                elapsed_ms,
                // Which try this is, so repeated failures are countable.
                model_attempt = self.attempt,
                param_retries = self.param_retries,
                fallback_used = self.fallback_used,
                // The provider's own request id (and similar): what to quote
                // when asking them why a call failed.
                upstream_headers = %trace,
                "← upstream error"
            );
            tracing::warn!(
                target: "upstream_payload",
                %status,
                sent_bytes = sent.len(),
                sent_body = %sent,
                "← upstream error (full payload)"
            );

            // Retry without a parameter the upstream says it does not
            // support (e.g. `temperature` on an always-reasoning model).
            // Two guard rails keep this conservative: the error must name a
            // parameter we actually sent, and the body must say it is
            // *unsupported* rather than merely invalid (see
            // `capabilities::unsupported_parameter`). Each fact is recorded
            // for the rest of the process, so the retry costs at most one
            // wasted request per (model, parameter) per process lifetime.
            // An overflow is never a parameter or model problem; retrying
            // would only hide it (and a fallback model may have a smaller
            // window), so keep both retries away from it.
            let overflow = crate::context_overflow::detect(status.as_u16(), &body).is_some();
            if !overflow
                && self.param_retries < capabilities::RequestParam::ALL.len()
                && let Some(param) = capabilities::unsupported_parameter(status, &body)
                && param.is_set(&self.outbound)
            {
                let newly_learned = self
                    .state
                    .capabilities
                    .record_unsupported(&self.outbound.model, param);
                tracing::warn!(
                    model = %self.outbound.model,
                    param = %param.as_str(),
                    newly_learned,
                    "upstream rejected request parameter; retrying without it"
                );
                // Surface the discovery in the operator's log pane (and on
                // stdout with --no-tui). Only on first sight of the fact:
                // a model that rejects both temperature and top_p produces
                // one line each, and repeats would just be noise.
                if newly_learned {
                    self.state.output.emit(crate::tui::LogLine {
                        kind: crate::tui::LogKind::Warning,
                        text: format!(
                            "  \u{26a0} learned: {} does not support {}  (dropping it from now on; press c to re-probe)",
                            self.outbound.model,
                            param.as_str()
                        ),
                    });
                }
                param.clear_from(&mut self.outbound);
                self.param_retries += 1;
                continue;
            }

            // An upstream without structured outputs: say so in the words the
            // client acts on. Not retried here, since the caller relies on
            // the format, and not a reason to change model.
            if !overflow
                && self
                    .outbound
                    .text
                    .as_ref()
                    .is_some_and(|t| t.format.is_some())
                && let Some(message) = capabilities::rejected_output_format(status, &body)
            {
                return Err(AppError::upstream(
                    StatusCode::BAD_REQUEST,
                    crate::structured_output::refusal_message(&message),
                )
                .with_retry_after(retry_after));
            }
            // Decide whether to retry with the default model. The retry
            // happens before any response bytes are written to the client
            // (streaming or not), so it is safe for both paths. Only one
            // retry; the loop ends after attempt 2 regardless. The
            // fallback name comes from the runtime snapshot, so an edit
            // made via the TUI is honoured just like an alias edit is.
            //
            // `outbound.model` is the *alias-resolved* upstream name — the
            // same name the fallback would carry — so comparing the two is
            // exactly right.
            let rejection = if overflow {
                None
            } else {
                model_rejection::detect_model_rejection(status.as_u16(), &body)
            };
            // `default_model` may be written as an inbound name or as an
            // upstream name; resolving it through the alias map makes both
            // work, and makes the comparison below like-for-like (both sides
            // are then alias-resolved upstream names).
            let fallback = self
                .mappings_snapshot
                .default_model()
                .map(|fb| self.mappings_snapshot.resolve(fb));
            let should_retry = self.attempt == 1
                && rejection.is_some()
                && fallback
                    .as_deref()
                    .is_some_and(|fb| fb != self.outbound.model);

            if should_retry {
                let fallback = fallback.unwrap_or_default();
                tracing::warn!(
                    // The model the *client* asked for.
                    inbound_model = %log_safe(&self.req.model),
                    // The upstream name that was rejected.
                    rejected_model = %log_safe(&self.outbound.model),
                    fallback_model = %log_safe(&fallback),
                    // The name the upstream itself used, when it named one.
                    upstream_named_model = ?rejection.as_ref().and_then(|r| r.rejected.as_deref()),
                    // What the upstream said it would serve instead. Telemetry
                    // only — we do NOT route to it (it is untrusted input and
                    // it bypasses the operator's model policy), but it is the
                    // most actionable thing in the log: it tells the operator
                    // exactly which alias to add.
                    suggested_model = ?rejection.as_ref().and_then(|r| r.suggested.as_deref()),
                    "upstream rejected model; falling back to default_model"
                );

                // Rebuild the translated request for the fallback model. Prompt
                // cache breakpoints are embedded in `input`, so patching only the
                // model and reasoning fields would leak the first model's cache
                // policy into the retry. The registry is also rebuilt so its
                // repaired-input path stays bound to this attempt's tools.
                // The fallback's replay counter is intentionally never
                // reported today — only the first attempt logs `replayed_chars`.
                //
                // The advisor session ACCUMULATES input items (the injected
                // `function_call`/`function_call_output` pairs) on
                // `self.outbound` between executor re-runs. Rebuilding from
                // the original `req` would silently drop them. Capture the
                // items appended after the ORIGINAL translation and append
                // them to the freshly rebuilt input, preserving the
                // advisor's advice across a default_model fallback.
                let baseline_len = self.baseline_input_len;
                let appended_input = match &self.outbound.input {
                    responses::Input::Items(items) if items.len() > baseline_len => {
                        Some(items[baseline_len..].to_vec())
                    }
                    _ => None,
                };
                let (mut fb_outbound, fb_registry, _) = build_outbound(
                    &self.req,
                    self.state.config.as_ref(),
                    &fallback,
                    self.requested_effort.as_deref(),
                    self.thinking_disabled,
                )?;
                if let (Some(extra), responses::Input::Items(items)) =
                    (appended_input, &mut fb_outbound.input)
                {
                    items.extend(extra);
                }
                self.outbound = fb_outbound;
                self.registry = fb_registry;
                // The rebuilt request carries the client's full parameter
                // set again, so apply anything already learned about the
                // fallback model before it goes on the wire.
                self.state.capabilities.apply_known(&mut self.outbound);
                self.fallback_used = true;
                self.attempt = 2;
                continue;
            }

            // The fallback itself was refused: say so, otherwise the client
            // reads the fallback's error as if it were about the model it
            // asked for (the 2026-11-19 log: a retired `default_model`
            // answered 410 to every request whose own model was unknown).
            if self.fallback_used && default_model_unavailable(status, rejection.is_some()) {
                return Err(fallback_unavailable_error(
                    &self.outbound.model,
                    map_upstream_error(status, &body).with_retry_after(retry_after),
                ));
            }

            return Err(map_upstream_error(status, &body).with_retry_after(retry_after));
        }
    }

    /// Send and classify. The hidden validation retry is non-streaming
    /// only: streaming bytes are already flowing at that point.
    /// `pub(crate)` so the advisor session can re-run the WHOLE pipe
    /// (including capabilities / fallback / corrective retry) without
    /// duplicating any of it. See `src/tools/server_loop/run.rs` for why this is
    /// architecture choice (a) rather than a second loop in `proxy.rs`.
    pub(crate) async fn execute(&mut self, url: &str) -> Result<Outcome, AppError> {
        let upstream_resp = self.send_success(url).await?;
        let status = upstream_resp.status();
        debug_assert!(status.is_success(), "loop above only breaks on success");

        if self.outbound.stream {
            if declares_stream(&upstream_resp) != Some(false) {
                return Ok(Outcome::Streaming(upstream_resp));
            }
            tracing::warn!("the upstream answered a streamed request with a whole reply");
        }

        let mut upstream_resp_body = self.read_whole(upstream_resp).await?;

        // A `200` whose body says `status: "failed"` is a failure, not a
        // message. Anthropic would have answered with an error status that its
        // clients retry or compact on, so return one here, before anything
        // renders the body. In the server-tool loop this lands in the same arm
        // as an HTTP error: a failed first run is the client's error, a failed
        // later run returns the work already done.
        if let Some(err) = AppError::from_failed_response(&upstream_resp_body) {
            tracing::warn!(error = %err, "the upstream reported a failed response");
            return Err(err);
        }

        // Hidden validation retry: if the repaired tool input still
        // violates the client's *original* schema (e.g. a genuinely
        // required parameter the model botched), give the model one
        // corrective round-trip instead of shipping a call the client
        // will reject with "Invalid tool parameters". Bounded to a
        // single extra attempt; the streaming path can't do this at
        // all (bytes are already flowing).
        let mut validation_retries = 0u8;
        while validation_retries < 1 {
            let violations =
                crate::repair::tool_input_violations(&upstream_resp_body, &self.registry);
            if violations.is_empty() {
                break;
            }
            // The output cap cut the call short, not the model: re-asking
            // with the same cap truncates the same way, so don't retry.
            // The client gets `stop_reason: max_tokens`.
            if crate::repair::has_truncated_call(&upstream_resp_body) {
                tracing::warn!(
                    "the reply was cut short by the output cap; not spending a corrective retry"
                );
                break;
            }
            tracing::warn!(
                violations = ?violations,
                "tool input violates the original schema after repair; issuing corrective retry"
            );
            crate::repair::append_corrective_input(
                &mut self.outbound.input,
                &upstream_resp_body,
                &violations,
            );
            let resp = self.send_once(url).await?;
            if !resp.status().is_success() {
                // Upstream error on the retry: keep the original
                // (already-successful) response body for error mapping.
                break;
            }
            let retried = self.read_whole(resp).await?;
            if retried.status == "failed" {
                // Same rule as an HTTP error on the retry: keep the original
                // (already-successful) response body.
                tracing::warn!("the corrective retry failed; keeping the original response");
                break;
            }
            upstream_resp_body = retried;
            validation_retries += 1;
        }

        Ok(Outcome::Buffered(upstream_resp_body))
    }

    async fn run(mut self) -> Result<Response, AppError> {
        let url = self.url();
        // Server tools the proxy serves itself (`web_search`, `web_fetch` and
        // the advisor). Each is off by default and detection-triggered, so
        // with none active `handlers` is empty and the request is untouched.
        // A `max_tokens: 0` pre-warm does none of that: its output is thrown
        // away, so there is nothing for a tool to serve.
        let tools = if self.req.max_tokens == 0 {
            Vec::new()
        } else {
            crate::tools::server_loop::handlers(&self)?
        };
        if !tools.is_empty() && self.req.stream == Some(true) {
            // A streaming client is sent each round as it finishes.
            return match crate::tools::server_loop::stream::respond(self, tools).await? {
                crate::tools::server_loop::stream::Streamed::Response(response) => Ok(response),
                crate::tools::server_loop::stream::Streamed::Fallback(attempt, raw) => {
                    render_streaming(*attempt, raw, false)
                }
            };
        }
        if !tools.is_empty() {
            return match crate::tools::server_loop::run::run(&mut self, tools).await {
                Ok(crate::tools::server_loop::run::SessionOutcome::UnexpectedStreaming(resp)) => {
                    render_streaming(self, resp, false)
                }
                Ok(crate::tools::server_loop::run::SessionOutcome::Complete(result)) => {
                    crate::tools::server_loop::render::render(&self, *result)
                }
                Err(err) => Err(err),
            };
        }
        // A streaming request goes through the early start: the upstream
        // work runs in its own task, and a reply that takes longer than
        // `early_start::START_AFTER` no longer holds the client's
        // connection in silence.
        if self.outbound.stream {
            return self.run_streaming().await;
        }
        // Retries are issued here -- before any response bytes are
        // written: once per sampling parameter the upstream says it does
        // not support, and once with the configured `default_model` if the
        // upstream rejects the requested model entirely. (For streaming,
        // the same retries run inside `run_streaming`'s upstream task.)
        match self.execute(&url).await? {
            Outcome::Streaming(resp) => render_streaming(self, resp, false),
            Outcome::Buffered(body) => render_json(&self, body),
        }
    }

    /// Send a streaming request under the early-start rule: the upstream
    /// work (gate queue, 429 backoff, retries — all of it) runs in its
    /// own task; if it finishes within [`crate::early_start::START_AFTER`]
    /// the response is built exactly as the ordinary path builds it — a
    /// failure still carries its HTTP status, which clients retry with
    /// backoff. If it does not, the response starts anyway with the
    /// placeholder `message_start` and `ping`s until the real reply splices
    /// in behind it.
    async fn run_streaming(mut self) -> Result<Response, AppError> {
        let url = self.url();
        let placeholder = crate::early_start::placeholder_message(&self.req.model);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamTaskResult>();
        // The guard cancels the upstream call if the client goes away while
        // it is in flight: before the deadline this future is dropped (and
        // the guard with it); after it, `splice_source` holds the guard.
        let guard = crate::early_start::AbortOnDrop::spawn(
            async move {
                let result = match self.execute(&url).await {
                    Ok(outcome) => Ok((self, outcome)),
                    Err(err) => Err(err),
                };
                // The receiver is gone when the client disconnected: nothing
                // to tell.
                let _ = tx.send(result);
            }
            // A spawned task does not inherit the span: keep the request id.
            .instrument(tracing::Span::current()),
        );

        match tokio::time::timeout(crate::early_start::START_AFTER, rx.recv()).await {
            // The upstream answered inside the deadline: the ordinary
            // paths, statuses and all.
            Ok(Some(Ok((attempt, Outcome::Streaming(resp))))) => {
                render_streaming(attempt, resp, false)
            }
            Ok(Some(Ok((attempt, Outcome::Buffered(body))))) => {
                render_whole_as_stream(&attempt, &body)
            }
            Ok(Some(Err(err))) => Err(err),
            Ok(None) => Err(AppError::Internal(
                "the upstream task ended without a result".to_owned(),
            )),
            // Past the deadline the status line goes out as the
            // placeholder; from here a failure can only be an in-stream
            // `error` event.
            Err(_elapsed) => {
                let first = crate::early_start::placeholder_frame(&placeholder);
                Ok(crate::early_start::keep_alive_response(
                    first,
                    splice_source(rx, guard),
                ))
            }
        }
    }
}

/// Render the raw upstream SSE response into an Anthropic-shaped stream.
/// `TranslatorStream` takes ownership of the registry and clones the sink /
/// stats; its `Drop` hook prints the response line and records usage.
/// `placeholder_sent` marks a splice behind an early-start placeholder:
/// the translator then suppresses its own `message_start` and leaves the
/// keep-alive to the wrapping body.
fn render_streaming(
    attempt: Attempt,
    upstream_resp: GatedResponse,
    placeholder_sent: bool,
) -> Result<Response, AppError> {
    let translator_stream = build_translator(attempt, upstream_resp, placeholder_sent);
    sse_response(Body::from_stream(translator_stream))
}

/// A `200` carrying `body` as the client's event stream.
fn sse_response(body: Body) -> Result<Response, AppError> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .map_err(|e| AppError::Internal(format!("build streaming response: {e}")))
}

/// The translator over the raw upstream SSE stream. Extracted from
/// `render_streaming` so the early-start splice can consume the stream
/// directly instead of round-tripping through a `Response`.
fn build_translator(
    attempt: Attempt,
    upstream_resp: GatedResponse,
    placeholder_sent: bool,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    let byte_stream = upstream_resp.bytes_stream();
    let sse: EventStream<_> = byte_stream.eventsource();

    let msg_id = synthetic_message_id(&attempt.req);
    // The client's own model name, not the upstream's: see
    // `StreamTranslator::capture_response_metadata`.
    let model = attempt.req.model.clone();
    TranslatorStream::new(
        sse,
        TranslatorStreamConfig {
            msg_id,
            model,
            registry: attempt.registry,
            thinking_disabled: attempt.thinking_disabled,
            start: attempt.start,
            sink: attempt.state.output.clone(),
            session_stats: attempt.state.stats.clone(),
            stats_model: stats_model(
                &attempt.req.model,
                &attempt.outbound.model,
                attempt.fallback_used,
            ),
            fallback_used: attempt.fallback_used,
            placeholder_sent,
        },
    )
}

/// What the early-start upstream task hands back: the attempt (still
/// needed to build the response) plus the outcome, or the failure.
type StreamTaskResult = Result<(Attempt, Outcome), AppError>;

/// The remainder of a committed stream: the upstream task's answer,
/// spliced in behind the placeholder. A success becomes the translator's
/// bytes with its own `message_start` suppressed — the placeholder was
/// it; a failure (only reachable once the status line is gone) becomes an
/// in-stream `error` frame: the shape the wire still allows.
fn splice_source(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<StreamTaskResult>,
    guard: crate::early_start::AbortOnDrop,
) -> impl Stream<Item = Bytes> + Send {
    futures_util::stream::once(async move {
        // Held while waiting: a client that leaves drops this future, and
        // the guard cancels the upstream call. Once a result has arrived the
        // task is done, so the guard has nothing left to cancel.
        let _guard = guard;
        match rx.recv().await {
            Some(Ok((attempt, Outcome::Streaming(resp)))) => {
                let translator = build_translator(attempt, resp, true);
                // A body error ends the stream rather than shipping an
                // empty chunk mid-message.
                Box::pin(
                    translator
                        .take_while(|chunk| std::future::ready(chunk.is_ok()))
                        .map(|chunk| chunk.unwrap_or_default()),
                ) as Pin<Box<dyn Stream<Item = Bytes> + Send>>
            }
            Some(Ok((attempt, Outcome::Buffered(body)))) => {
                // The placeholder was this message's `message_start`.
                let events = whole_reply_events(&attempt, &body).split_off(1);
                Box::pin(futures_util::stream::iter([encode_sse_events(&events)]))
            }
            Some(Err(err)) => error_frame_stream(&err),
            None => error_frame_stream(&AppError::Internal(
                "the upstream task ended without a result".to_owned(),
            )),
        }
    })
    .flatten()
}

/// An in-stream failure frame: `event: error`, then the terminal
/// `message_stop` — the order the transport's error paths pin.
fn error_frame_stream(err: &AppError) -> Pin<Box<dyn Stream<Item = Bytes> + Send>> {
    let frame = encode_sse_events(&[
        StreamEvent::Error {
            error: err.to_api_error_body(),
        },
        StreamEvent::MessageStop {},
    ]);
    Box::pin(futures_util::stream::iter(vec![frame]))
}

/// Translate a buffered upstream response, record stats once, emit the
/// operator-visible `←` line, and return the Anthropic JSON response.
fn render_json(
    attempt: &Attempt,
    upstream_resp_body: responses::ResponsesResponse,
) -> Result<Response, AppError> {
    Ok(Json(whole_message(attempt, &upstream_resp_body)).into_response())
}

/// A whole upstream reply for a client that asked for a stream: the same
/// message as `render_json`'s, sent as its events.
fn render_whole_as_stream(
    attempt: &Attempt,
    upstream_resp_body: &responses::ResponsesResponse,
) -> Result<Response, AppError> {
    let events = whole_reply_events(attempt, upstream_resp_body);
    sse_response(Body::from(encode_sse_events(&events)))
}

/// The events of a whole reply, `message_start` first.
fn whole_reply_events(
    attempt: &Attempt,
    upstream_resp_body: &responses::ResponsesResponse,
) -> Vec<StreamEvent> {
    crate::tools::advisor::sse::message_to_events(whole_message(attempt, upstream_resp_body))
}

/// The Anthropic message for a whole upstream reply. Records its stats, so it
/// is built once per reply.
fn whole_message(
    attempt: &Attempt,
    upstream_resp_body: &responses::ResponsesResponse,
) -> crate::anthropic::Message {
    let mut anth = translate::responses_to_anthropic(
        upstream_resp_body,
        &attempt.registry,
        attempt.thinking_disabled,
    );
    // Echo the model the client asked for (see `StreamTranslator`).
    anth.model.clone_from(&attempt.req.model);
    if attempt.req.max_tokens == 0 {
        into_prewarm_reply(&mut anth);
    }
    record_json_stats(attempt, upstream_resp_body);
    anth
}

/// Turn a normal reply into Anthropic's answer to `max_tokens: 0`: no content,
/// `stop_reason: "max_tokens"`, and usage that bills no output.
///
/// The upstream was asked for a few tokens (see `min_output_tokens`) so its
/// prompt cache is primed; they are discarded here. The operator's stats still
/// count what the upstream really generated, because they read its own body.
fn into_prewarm_reply(message: &mut crate::anthropic::Message) {
    message.content.clear();
    message.stop_reason = Some(crate::anthropic::StopReason::MaxTokens);
    message.stop_sequence = None;
    message.usage.output_tokens = 0;
    message.usage.thinking_tokens = 0;
}

/// Stats + operator log line for a buffered response. Extracted verbatim
/// from `render_json` so the advisor path cannot drift from the ordinary
/// path. Reads the RESPONSES body's usage (not `anth.usage`), so mutating
/// `usage.iterations` above is invisible here by design.
pub(crate) fn record_json_stats(
    attempt: &Attempt,
    upstream_resp_body: &responses::ResponsesResponse,
) {
    if is_countable_response_status(&upstream_resp_body.status)
        && let Some(usage) = upstream_resp_body.usage.as_ref()
    {
        let usage = token_usage(usage);
        if attempt.fallback_used {
            attempt
                .state
                .stats
                .record_actual(attempt.outbound.model.clone(), usage);
        } else {
            attempt.state.stats.record(attempt.req.model.clone(), usage);
        }
    }
    let elapsed = attempt.start.elapsed();
    let usage = &upstream_resp_body.usage;
    let in_tokens = usage.as_ref().map_or(0, |u| u.input_tokens);
    let out_tokens = usage.as_ref().map_or(0, |u| u.output_tokens);
    let thinking = usage
        .as_ref()
        .and_then(|u| u.output_tokens_details.as_ref())
        .map_or(0, |d| d.reasoning_tokens);
    let cache_read = usage
        .as_ref()
        .and_then(|u| u.input_tokens_details.as_ref())
        .map_or(0, |d| d.cached_tokens);
    let cache_write = usage
        .as_ref()
        .and_then(|u| u.input_tokens_details.as_ref())
        .map_or(0, |d| d.cache_write_tokens);
    let thinking_str = if thinking > 0 {
        format!("  |  {} thinking", thinking)
    } else {
        String::new()
    };
    let line = format!(
        "  ← {}  |  {:.2}s  |  {} in  |  {} out{}  |  cache: {}r {}w",
        upstream_resp_body.status,
        elapsed.as_secs_f64(),
        in_tokens,
        out_tokens,
        thinking_str,
        cache_read,
        cache_write,
    );
    attempt.state.output.emit(crate::tui::LogLine {
        kind: crate::tui::LogKind::Response,
        text: line,
    });
}

/// Print a response stats line from a `StreamStats` (used by the streaming path).
pub(crate) fn token_usage(usage: &responses::ResponsesUsage) -> crate::tui::TokenUsage {
    crate::tui::TokenUsage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_input_tokens: usage
            .input_tokens_details
            .as_ref()
            .map_or(0, |d| d.cached_tokens),
        cache_creation_input_tokens: usage
            .input_tokens_details
            .as_ref()
            .map_or(0, |d| d.cache_write_tokens),
        reasoning_tokens: usage
            .output_tokens_details
            .as_ref()
            .map_or(0, |d| d.reasoning_tokens),
    }
}

/// Use the inbound name for ordinary requests, but attribute a retry to the
/// fallback model that actually produced the successful response.
fn is_countable_response_status(status: &str) -> bool {
    // `incomplete` is a terminal upstream response with authoritative usage,
    // unlike a stream interrupted before it emitted a terminal event.
    matches!(status, "completed" | "incomplete")
}

fn stats_model(inbound: &str, actual_model: &str, fallback_used: bool) -> String {
    if fallback_used {
        actual_model.to_owned()
    } else {
        inbound.to_owned()
    }
}

fn print_stream_stats(
    stats: &crate::stream::StreamStats,
    elapsed: std::time::Duration,
    sink: &crate::tui::OutputSink,
) {
    let usage = &stats.usage;
    let in_tokens = usage.as_ref().map_or(0, |u| u.input_tokens);
    let out_tokens = usage.as_ref().map_or(0, |u| u.output_tokens);
    let thinking = usage.as_ref().map_or(0, |u| u.thinking_tokens);
    let cache_read = stats.cache_read_input_tokens;
    let cache_write = stats.cache_creation_input_tokens;
    let stop_reason = stats.stop_reason.as_ref().map_or("completed", |s| match s {
        crate::anthropic::StopReason::EndTurn => "completed",
        crate::anthropic::StopReason::MaxTokens => "max_tokens",
        crate::anthropic::StopReason::StopSequence => "stop_sequence",
        crate::anthropic::StopReason::ToolUse => "tool_use",
        crate::anthropic::StopReason::Refusal => "refusal",
        crate::anthropic::StopReason::PauseTurn => "paused",
    });
    let thinking_str = if thinking > 0 {
        format!("  |  {} thinking", thinking)
    } else {
        String::new()
    };
    let line = format!(
        "  ← {}  |  {:.2}s  |  {} in  |  {} out{}  |  cache: {}r {}w",
        stop_reason,
        elapsed.as_secs_f64(),
        in_tokens,
        out_tokens,
        thinking_str,
        cache_read,
        cache_write,
    );
    sink.emit(crate::tui::LogLine {
        kind: crate::tui::LogKind::Response,
        text: line,
    });
}

// ─── Streaming bridge ─────────────────────────────────────────────────────

/// How long the client may hear nothing before a `ping` is sent.
///
/// Anthropic's own API keeps a connection alive with `ping` events while
/// the model is thinking, and Claude Code's streaming watchdogs count the
/// bytes of a `ping` as activity: without them a quiet reasoning model
/// aborts the turn with "Stream idle timeout" and the request is retried
/// from the start. Ten seconds is the cadence the server-tool path has
/// always used, and the one Claude Code's event-level watchdog expects
/// ("about five minutes when bytes arrive at least every 10 seconds").
pub(crate) const PING_INTERVAL: Duration = Duration::from_secs(10);

/// Bridges the upstream SSE event stream with our `StreamTranslator` and
/// yields Anthropic-formatted SSE bytes ready to write to the client.
///
/// This is its own struct (not a closure chain) because the translator
/// carries state across events — the closure-in-`filter_map` shape
/// can't share that state cleanly.
struct TranslatorStream<S>
where
    S: Stream<Item = Result<SseEvent, EventStreamError<reqwest::Error>>> + Unpin,
{
    inner: S,
    translator: Option<StreamTranslator>,
    /// When the request started, for computing elapsed time.
    start: Instant,
    /// Captured stats after the translator is consumed, so `Drop` can print them.
    stats: Option<crate::stream::StreamStats>,
    /// Shared process-lifetime token totals.
    session_stats: Arc<crate::tui::SessionStatsStore>,
    /// Inbound or actual model bucket for this request.
    stats_model: String,
    /// Whether this response was produced by a fallback retry.
    fallback_used: bool,
    /// Output sink for the response log line. Cloned cheaply (Arc inside).
    sink: crate::tui::OutputSink,
    /// Keep-alive timer: it fires when the client has heard nothing for
    /// [`PING_INTERVAL`]. A `ping` goes out then, or, if nothing at all
    /// has been sent, the `message_start`. It is created on the first
    /// pass, so building the stream needs no runtime, and polled on every
    /// pass, so its waker is always registered and the timer can be
    /// restarted safely.
    ping_timer: Option<Pin<Box<tokio::time::Sleep>>>,
    /// Whether `message_start` has gone out. A `ping` before it would
    /// break the event order, so the keep-alive waits for it.
    message_started: bool,
    /// Whether anything has gone out. Content sent without a
    /// `message_start` leaves it too late to open the message.
    sent_any: bool,
    /// True when the early-start placeholder already went out: the
    /// response body is then wrapped in `early_start::keep_alive_stream`,
    /// which owns the pings, so this translator must never start its own
    /// timer — exactly one pinger per response.
    external_keepalive: bool,
}

/// Configuration for creating a `TranslatorStream`.
struct TranslatorStreamConfig {
    msg_id: String,
    model: String,
    registry: crate::repair::ToolSchemaRegistry,
    /// The client asked for no thinking: no `thinking` block may reach it.
    thinking_disabled: bool,
    start: Instant,
    sink: crate::tui::OutputSink,
    session_stats: Arc<crate::tui::SessionStatsStore>,
    stats_model: String,
    fallback_used: bool,
    /// The early-start placeholder `message_start` has already been sent:
    /// the translator suppresses its own and the body pings externally.
    placeholder_sent: bool,
}

impl<S> TranslatorStream<S>
where
    S: Stream<Item = Result<SseEvent, EventStreamError<reqwest::Error>>> + Unpin,
{
    fn new(inner: S, config: TranslatorStreamConfig) -> Self {
        let mut translator = StreamTranslator::new(
            config.msg_id,
            config.model,
            config.registry,
            config.thinking_disabled,
        );
        if config.placeholder_sent {
            translator.mark_message_start_sent();
        }
        Self {
            inner,
            translator: Some(translator),
            start: config.start,
            stats: None,
            session_stats: config.session_stats,
            stats_model: config.stats_model,
            fallback_used: config.fallback_used,
            sink: config.sink,
            ping_timer: None,
            message_started: false,
            sent_any: false,
            external_keepalive: config.placeholder_sent,
        }
    }

    /// Take the translator, capture its stats, and return the events.
    fn take_and_report(&mut self) -> Option<Vec<StreamEvent>> {
        let t = self.translator.take()?;
        self.stats = Some(t.stats());
        let events = t.finish();
        if events.is_empty() {
            None
        } else {
            Some(events)
        }
    }

    /// Take the translator for an error path, capture stats, return events.
    fn take_and_report_error(
        &mut self,
        kind: impl Into<String>,
        message: impl Into<String>,
    ) -> Vec<StreamEvent> {
        let t = self.translator.take().expect("translator already taken");
        self.stats = Some(t.stats());
        t.emit_error(kind, message)
    }

    /// Restart the keep-alive: the client has just heard something, so
    /// the next `ping` is due [`PING_INTERVAL`] from now.
    ///
    /// An existing timer is polled on every pass of the stream before it
    /// is restarted here, so it is registered with the runtime and the
    /// reset takes effect. The first one is created here instead, with
    /// the deadline it needs.
    fn restart_ping(&mut self) {
        let deadline = tokio::time::Instant::now() + PING_INTERVAL;
        match self.ping_timer.as_mut() {
            Some(timer) => timer.as_mut().reset(deadline),
            None => self.ping_timer = Some(Box::pin(tokio::time::sleep_until(deadline))),
        }
    }

    /// Record that `events` went to the client.
    ///
    /// The keep-alive restarts on every byte the client hears. When the
    /// body already pings externally (early-start placeholder), no timer
    /// is ever created here.
    fn note_sent(&mut self, events: &[StreamEvent]) {
        self.sent_any = true;
        if events
            .iter()
            .any(|event| matches!(event, StreamEvent::MessageStart { .. }))
        {
            self.message_started = true;
        }
        // The message is over once the translator is gone: there is
        // nothing left to keep alive.
        if self.translator.is_some() && !self.external_keepalive {
            self.restart_ping();
        }
    }
}

impl<S> Drop for TranslatorStream<S>
where
    S: Stream<Item = Result<SseEvent, EventStreamError<reqwest::Error>>> + Unpin,
{
    fn drop(&mut self) {
        if let Some(stats) = self.stats.as_ref() {
            let elapsed = self.start.elapsed();
            print_stream_stats(stats, elapsed, &self.sink);
            if stats.completed && stats.usage.is_some() {
                let usage = crate::tui::TokenUsage {
                    input_tokens: stats.input_tokens,
                    output_tokens: stats.usage.as_ref().map_or(0, |u| u.output_tokens),
                    cache_read_input_tokens: stats.cache_read_input_tokens,
                    cache_creation_input_tokens: stats.cache_creation_input_tokens,
                    reasoning_tokens: stats.usage.as_ref().map_or(0, |u| u.thinking_tokens),
                };
                if self.fallback_used {
                    self.session_stats
                        .record_actual(self.stats_model.clone(), usage);
                } else {
                    self.session_stats.record(self.stats_model.clone(), usage);
                }
            }
        }
    }
}

impl<S> Stream for TranslatorStream<S>
where
    S: Stream<Item = Result<SseEvent, EventStreamError<reqwest::Error>>> + Unpin,
{
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // SAFETY: we never move the inner stream out of `self`.
        let this = self.get_mut();
        loop {
            // The translator is `None` after a clean close (terminal
            // event, error event, or a truncated stream). Any further
            // event from the inner stream is a stray — drop it and end
            // the outer stream.
            if this.translator.is_none() {
                match this.inner.poll_next_unpin(cx) {
                    Poll::Ready(Some(_)) => continue,
                    _ => return Poll::Ready(None),
                }
            }
            // The silence before the first event counts too.
            if this.ping_timer.is_none() && !this.external_keepalive {
                this.restart_ping();
            }
            // Poll the keep-alive on every pass. That registers its
            // waker, so the task wakes when the timer expires, and it
            // makes restarting the timer afterwards safe.
            let ping_due = this
                .ping_timer
                .as_mut()
                .is_some_and(|timer| timer.as_mut().poll(cx).is_ready());
            match this.inner.poll_next_unpin(cx) {
                Poll::Ready(Some(Ok(msg))) => {
                    if msg.data.trim() == "[DONE]" {
                        // The Responses API does not use a `[DONE]`
                        // sentinel; its terminal event is
                        // `response.completed` / `incomplete` / `failed`,
                        // which the translator handles directly. If we
                        // see `[DONE]` here, it's a stray from a
                        // non-Responses upstream — flush the translator
                        // and end the stream.
                        let events = this.take_and_report().unwrap_or_default();
                        if events.is_empty() {
                            return Poll::Ready(None);
                        }
                        return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                    }
                    if msg.data.is_empty() {
                        continue;
                    }
                    let event: responses::ResponsesStreamEvent =
                        match serde_json::from_str(&msg.data) {
                            Ok(e) => e,
                            Err(e) => {
                                tracing::warn!(
                                    error = %e,
                                    event_kind = %msg.event,
                                    "dropping malformed upstream SSE event"
                                );
                                continue;
                            }
                        };
                    // Detect `response.failed` and route to
                    // `emit_error` so the bridge surfaces a clean
                    // error event rather than a half-streamed message.
                    if matches!(event, responses::ResponsesStreamEvent::Failed { .. }) {
                        // Best-effort message extraction; the
                        // translator will read it from the response
                        // envelope.
                        let (kind, message) = match &event {
                            responses::ResponsesStreamEvent::Failed { response } => {
                                response.error.as_ref().map_or_else(
                                    || {
                                        (
                                            "api_error".to_owned(),
                                            "upstream response failed".to_owned(),
                                        )
                                    },
                                    |e| {
                                        crate::context_overflow::stream_error(
                                            &crate::responses::code_text(e.code.as_ref()),
                                            &e.message,
                                        )
                                    },
                                )
                            }
                            _ => unreachable!(),
                        };
                        let events = this.take_and_report_error(kind, message);
                        return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                    }
                    if let responses::ResponsesStreamEvent::Error { message, code, .. } = &event {
                        let (kind, message) = crate::context_overflow::stream_error(
                            code.as_deref().unwrap_or_default(),
                            message,
                        );
                        let events = this.take_and_report_error(kind, message);
                        return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                    }
                    let terminal = matches!(
                        event,
                        responses::ResponsesStreamEvent::Completed { .. }
                            | responses::ResponsesStreamEvent::Incomplete { .. }
                    );
                    let events = if terminal {
                        let mut translator =
                            this.translator.take().expect("translator already taken");
                        let mut events = translator.feed_event(&event);
                        // Capture terminal usage before yielding its events. If
                        // the downstream disconnects immediately after receiving
                        // the terminal event, Drop still has enough information
                        // to count this completed response exactly once.
                        this.stats = Some(translator.stats());
                        events.extend(translator.finish());
                        events
                    } else {
                        let Some(translator) = this.translator.as_mut() else {
                            return Poll::Ready(None);
                        };
                        translator.feed_event(&event)
                    };
                    if events.is_empty() {
                        continue;
                    }
                    this.note_sent(&events);
                    return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                }
                Poll::Ready(Some(Err(e))) => {
                    // Surface a clean close: emit an error event and end.
                    tracing::warn!(error = %e, "upstream SSE error; closing stream");
                    let events =
                        this.take_and_report_error("api_error", format!("upstream SSE error: {e}"));
                    return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                }
                Poll::Ready(None) => {
                    let completed = this
                        .translator
                        .as_ref()
                        .is_some_and(|translator| translator.stats().completed);
                    if completed {
                        if let Some(events) = this.take_and_report() {
                            return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                        }
                    } else if this.translator.is_some() {
                        let events = this.take_and_report_error(
                            "api_error",
                            "upstream stream ended before a terminal response event",
                        );
                        return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    // The upstream is quiet. If the keep-alive has
                    // expired, send something so the client knows the
                    // connection is alive: a `ping` in an open message,
                    // else the `message_start` that opens one.
                    if !ping_due {
                        return Poll::Pending;
                    }
                    let event = if this.message_started {
                        Some(StreamEvent::Ping {})
                    } else if this.sent_any {
                        None
                    } else {
                        this.translator
                            .as_mut()
                            .and_then(StreamTranslator::start_message)
                    };
                    let Some(event) = event else {
                        return Poll::Pending;
                    };
                    let events = [event];
                    this.note_sent(&events);
                    return Poll::Ready(Some(Ok(encode_sse_events(&events))));
                }
            }
        }
    }
}

pub(crate) fn encode_sse_events(events: &[StreamEvent]) -> Bytes {
    let mut out = Vec::new();
    for event in events {
        let kind = event_kind(event);
        let data = match serde_json::to_string(event) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "failed to serialize stream event");
                continue;
            }
        };
        out.extend_from_slice(format!("event: {kind}\ndata: {data}\n\n").as_bytes());
    }
    Bytes::from(out)
}

fn event_kind(event: &StreamEvent) -> &'static str {
    match event {
        StreamEvent::MessageStart { .. } => "message_start",
        StreamEvent::ContentBlockStart { .. } => "content_block_start",
        StreamEvent::ContentBlockDelta { .. } => "content_block_delta",
        StreamEvent::ContentBlockStop { .. } => "content_block_stop",
        StreamEvent::MessageDelta { .. } => "message_delta",
        StreamEvent::MessageStop {} => "message_stop",
        StreamEvent::Ping {} => "ping",
        StreamEvent::Error { .. } => "error",
    }
}

// ─── Upstream error mapping ───────────────────────────────────────────────

/// Whether an error from the `default_model` fallback means the fallback
/// model itself is unusable: a model rejection, or 410 Gone (how the
/// upstream reports a retired model, which `detect_model_rejection` does not
/// treat as a rejection because it only covers 400/404).
fn default_model_unavailable(status: StatusCode, rejected: bool) -> bool {
    rejected || status == StatusCode::GONE
}

/// Re-word the fallback's error so it names `default_model` as the problem.
fn fallback_unavailable_error(fallback: &str, error: AppError) -> AppError {
    match error {
        AppError::Upstream {
            status,
            body,
            retry_after,
        } => AppError::Upstream {
            status,
            retry_after,
            body: format!(
                "the requested model was not available and the proxy's default_model \
                 `{}` is not available either; update default_model in the proxy \
                 config ({body})",
                log_safe(fallback)
            ),
        },
        other => other,
    }
}

pub(crate) fn map_upstream_error(status: StatusCode, body: &str) -> AppError {
    // A prompt that does not fit the context window is reported in
    // Anthropic's own words so Claude Code can compact and retry.
    if let Some(overflow) = crate::context_overflow::detect(status.as_u16(), body) {
        return AppError::ContextOverflow(overflow.anthropic_message());
    }
    // Upstreams use two envelopes: the flat Responses shape
    // (`{"message": "...", "type": "..."}`) and the nested one
    // (`{"error": {"message": "...", "type": "..."}}`) that the gateway in
    // production actually sends. Parsing only the flat one meant the
    // client received the raw JSON blob as its error message.
    let env = model_rejection::parse_error_envelope(body);
    if env.message.is_empty() {
        // Nothing extractable — hand the body over verbatim so the client
        // never loses the upstream's text.
        return AppError::upstream(status, body.to_string());
    }
    let kind = if env.kind.is_empty() {
        "upstream_error"
    } else {
        env.kind.as_str()
    };
    AppError::upstream(
        status,
        crate::error::describe_upstream_error(kind, &env.code, &env.message),
    )
}

// ─── Helpers ─────────────────────────────────────────────────────────────

/// Synthesize an Anthropic-shaped message id for streaming responses.
/// Uses nanoseconds since the UNIX epoch, hex-encoded, plus a sanitized
/// model fragment. Not a UUID, but unique enough for our purposes.
/// The translator replaces this with the real `resp_...` id once
/// `response.created` arrives.
fn synthetic_message_id(req: &CreateMessageRequest) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("msg_{:x}_{}", nanos, sanitize_model(&req.model))
}

fn sanitize_model(model: &str) -> String {
    model
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Name of the HTTP header clients must set when `proxy_key` is
/// configured. Case-insensitive (HTTP headers are).
const PROXY_KEY_HEADER: &str = "x-proxy-key";

/// Constant-time string equality. Avoids leaking the key's length or
/// position-of-first-mismatch through response timing. Marked
/// `#[inline(never)]` so the compiler can't partially inline it
/// back into a per-byte branchy form.
#[inline(never)]
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        acc |= x ^ y;
    }
    acc == 0
}

/// Check the inbound `X-Proxy-Key` header against the configured
/// `proxy_key`. Returns `Ok(())` if auth is disabled (no key
/// configured) or the header matches; `Err(401)` otherwise. The
/// comparison is constant-time over the equal-length case.
fn check_proxy_key(config: &Config, headers: &HeaderMap) -> Result<(), AppError> {
    let Some(expected) = config.proxy_key.as_deref() else {
        return Ok(());
    };
    let provided = headers
        .get(PROXY_KEY_HEADER)
        .map(|v| v.as_bytes())
        .unwrap_or(&[]);
    if ct_eq(provided, expected.as_bytes()) {
        Ok(())
    } else {
        Err(AppError::Unauthorized)
    }
}

#[cfg(test)]
mod tests;
