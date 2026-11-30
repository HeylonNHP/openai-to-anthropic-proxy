//! OpenAI Responses API types — **outbound** to the upstream.
//!
//! Reference: <https://platform.openai.com/docs/api-reference/responses>
//!
//! This module models the *minimum* set the proxy needs:
//! - Non-streaming request + response (with `output[]` items).
//! - Streaming typed SSE events (response.created, response.output_item.added,
//!   response.output_text.delta, response.function_call_arguments.delta,
//!   response.completed, ...).
//! - Error envelope.
//!
//! The Responses API is a different shape than Chat Completions. Notable
//! differences:
//! - `input` is a typed list of items (messages, function_call,
//!   function_call_output) rather than a list of role-tagged messages.
//! - `tools` require `strict: true` + `additionalProperties: false` on the
//!   JSON Schema, else airia returns 400 `invalid_function_parameters`.
//! - `reasoning` is a nested object (`{ effort: "..." }`) instead of a
//!   top-level `reasoning_effort` string.
//! - The model returns `output[]` items that may include a `reasoning`
//!   item with `encrypted_content` (the model's chain-of-thought) — this
//!   is the field we surface to clients as a Thinking content block.

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ─── Request (outbound) ────────────────────────────────────────────────────

/// OpenAI Responses request body.
#[derive(Debug, Clone, Serialize)]
pub struct ResponsesRequest {
    pub model: String,
    pub input: Input,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// `reasoning: { effort: "..." }` — replaces the legacy top-level
    /// `reasoning_effort` field from Chat Completions. The Responses API
    /// also accepts `summary` and `context` keys, but the proxy only sends
    /// `effort` (which is what the airia gateway inspects).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    /// Token cap. Renamed from `max_tokens` to `max_output_tokens` in
    /// the Responses API.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// We always pass the full `input` array; `store` is left unset so
    /// the upstream doesn't try to maintain server-side state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    /// We don't use server-side state — always leave this unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    /// Anthropic `metadata.user_id` → OpenAI `user`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Always set explicitly by the translator.
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// Optional stable key for OpenAI prompt caching. Only serialized
    /// when configured. Endpoints that don't support it ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    /// Optional explicit/implicit prompt caching mode. Omitted by
    /// default so the upstream uses its own default behavior.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<PromptCacheOptions>,
}

/// `input` is either a single text string (single-turn shortcut) or a
/// typed list of items. We always emit `Items` because Claude Code's
/// requests are multi-turn.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Input {
    Text(String),
    Items(Vec<InputItem>),
}

/// One item in the `input` list. Internally tagged on `type`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputItem {
    /// A user / assistant / system message. `role` is one of
    /// `"user" | "assistant" | "system" | "developer"`.
    Message {
        role: String,
        content: Vec<InputContentPart>,
    },
    /// A function call emitted by the assistant in a prior turn.
    /// `arguments` is a JSON-encoded string (NOT a parsed object).
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    /// The result of a function call, fed back to the model.
    ///
    /// The Responses API accepts two shapes for `output`: a plain string,
    /// or an **array of content parts** (`input_text` / `input_image` /
    /// `input_file`) — this is how tools return images and files alongside
    /// text. The proxy keeps text-only results in the string form
    /// (byte-identical to earlier behaviour) and uses the array form only
    /// when the tool result actually carries an image.
    FunctionCallOutput {
        call_id: String,
        output: FunctionCallOutputBody,
    },
    /// A reasoning item replayed from a previous turn.
    ///
    /// The Responses API accepts `type: "reasoning"` items in `input`:
    /// OpenAI's canonical replay is to echo the previous response's `output`
    /// back, and DeepSeek's Responses API *requires* the reasoning item to be
    /// passed back whenever the request carries `tools`.
    ///
    /// `summary` and `content` both carry the reasoning text (OpenAI reads
    /// `summary`, DeepSeek reads `content`); `encrypted_content` is the
    /// upstream's encrypted chain-of-thought.
    ///
    /// `id` is a **synthetic** id derived from the reasoning content: the
    /// upstream's own `rs_…` item id is lost at the Anthropic wire boundary
    /// (the `thinking` block has no id field), but `id` is a required field
    /// of a reasoning item and some endpoints reject the item without it.
    /// The synthetic id is derived from the reasoning text and its
    /// signature, and is stable across turns, so the upstream's prompt cache
    /// is not churned.
    Reasoning {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        content: Vec<ReasoningTextPart>,
        // `summary` is NOT skipped when empty: it is a required field of a
        // reasoning item, and omitting it makes the whole item invalid.
        #[serde(default)]
        summary: Vec<ReasoningSummaryPart>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
    },
    /// Reference to a previously-stored response item. We don't generate
    /// these but we accept them on deserialization for round-tripping.
    ItemReference { id: String },
}

/// Wire representation of `function_call_output.output`.
///
/// The Responses API defines `output` as either a plain string or an
/// array of content parts (`input_text` / `input_image` / `input_file`).
/// OpenAI accepts the array form, and DeepSeek's Responses implementation
/// explicitly allows `input_image` inside it. Some third-party gateways
/// only accept the string form; those upstreams can either be told to
/// tolerate the array or the proxy can lift images into a following user
/// message (see `TOOL_RESULT_IMAGES` / `tool_result_images` in
/// `proxy.json-guide.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FunctionCallOutputBody {
    /// Text-only tool output, serialised as a JSON string. This is the
    /// shape the proxy has always emitted for text-only results, and the
    /// only shape older gateways are guaranteed to accept.
    Text(String),
    /// Multimodal tool output, serialised as a JSON array of parts.
    Parts(Vec<InputContentPart>),
}

impl From<String> for FunctionCallOutputBody {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

impl From<Vec<InputContentPart>> for FunctionCallOutputBody {
    fn from(parts: Vec<InputContentPart>) -> Self {
        Self::Parts(parts)
    }
}

impl FunctionCallOutputBody {
    /// The concatenated text of the parts, if any — used by the
    /// `drop` fallback to keep the textual payload when images are
    /// stripped, and by tests.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    InputContentPart::InputText { text, .. } => Some(text.as_str()),
                    InputContentPart::OutputText { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// Plain-text reasoning content part of a `reasoning` input item.
///
/// Serialises as `{"type":"reasoning_text","text":"…"}`. This is the shape
/// DeepSeek's Responses API reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReasoningTextPart {
    /// Always `"reasoning_text"`.
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

/// OpenAI-style summary part of a `reasoning` input item.
///
/// Serialises as `{"type":"summary_text","text":"…"}`. This is the shape
/// OpenAI's Responses API reads.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReasoningSummaryPart {
    /// Always `"summary_text"`.
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputContentPart {
    /// Used in `role: "user"` / `"system"` / `"developer"` messages.
    InputText {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    /// Used in `role: "assistant"` messages. The Responses API
    /// distinguishes assistant content from user content; sending
    /// `input_text` on an assistant message yields
    /// `Invalid value: 'input_text'. Supported values are: 'output_text' and 'refusal'`.
    OutputText { text: String },
    /// Image content part. The `url` is a data URI
    /// (`data:{media_type};base64,{data}`) or a public HTTP/HTTPS URL.
    /// `detail` is optional (`"low" | "high" | "auto"`).
    ///
    /// NOTE: In the Responses API, `image_url` is a **string** (the URL),
    /// and `detail` is a **sibling field** at the same level as `type`
    /// and `image_url` — NOT nested inside `image_url`.
    InputImage {
        image_url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt_cache_breakpoint: Option<PromptCacheBreakpoint>,
    },
    /// File content part (a PDF attachment). Exactly one of `file_data` (a
    /// `data:` URI, which needs a `filename`) or `file_url` is set.
    InputFile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_url: Option<String>,
    },
    /// Round-trip only; not generated by the proxy.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReasoningConfig {
    /// One of: `"none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"`.
    /// The proxy doesn't enforce the set — it forwards whatever the
    /// operator wrote. The Responses API accepts `"none"` natively.
    pub effort: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TextConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
}

/// OpenAI prompt-caching options. Only serialized when set.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PromptCacheOptions {
    /// `"implicit"` or `"explicit"`.
    pub mode: String,
    /// Currently only `"30m"` is supported by OpenAI; omit unless
    /// you know the upstream accepts another value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

/// Marks the end of a reusable prompt prefix for OpenAI prompt caching.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct PromptCacheBreakpoint {
    pub mode: String,
}

/// A tool definition in the outbound request. The Responses API supports
/// both custom function tools and built-in tools like `web_search`.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ToolDefinition {
    Function(ResponsesTool),
    WebSearch(WebSearchTool),
}

#[derive(Debug, Clone, Serialize)]
pub struct ResponsesTool {
    /// Always `"function"`.
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Strict mode is required for the airia gateway — without it,
    /// `gpt-5.6-luna` returns 400 `invalid_function_parameters`. The
    /// translator sets this to `true` for every tool unless the client
    /// explicitly sent `strict: false`, then clears it for the heaviest
    /// tools when a request's strict schemas exceed the
    /// upstream's compile budget (`STRICT_PROPERTY_BUDGET` in `translate`):
    /// beyond that budget the upstream answers with an empty `incomplete`
    /// response instead of an error. Live probing showed the gateway accepts
    /// non-strict tools.
    pub strict: bool,
    pub parameters: Value,
}

/// OpenAI's built-in web search tool. When present, the model can search
/// the web and ground its responses in real-time data with citations.
///
/// Reference: <https://developers.openai.com/api/docs/guides/tools-web-search>
#[derive(Debug, Clone, Serialize)]
pub struct WebSearchTool {
    /// Always `"web_search"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// How much search context to include: `"low"`, `"medium"`, or `"high"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_context_size: Option<String>,
    /// Approximate geographic location for localized results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_location: Option<Value>,
    /// Domain restrictions. OpenAI has an allow-list only: there is no
    /// block-list and no per-request use cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filters: Option<WebSearchFilters>,
}

/// `filters` of OpenAI's built-in web search tool.
#[derive(Debug, Clone, Serialize)]
pub struct WebSearchFilters {
    /// Restrict search to these domains.
    pub allowed_domains: Vec<String>,
}

/// `tool_choice`: a string (`"auto" | "required" | "none"`) or a
/// `{ type: "function", name: "..." }` object. Untagged so serde
/// disambiguates by shape.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ToolChoice {
    Simple(String), // "none" | "auto" | "required"
    Function {
        #[serde(rename = "type")]
        kind: String, // "function"
        name: String,
    },
}

// ─── Response (non-streaming) ──────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct ResponsesResponse {
    /// `id`, `object` and `created_at` are tolerated when missing or null, for
    /// the reason `model` is (below): a `response.failed` that a gateway sends
    /// without them must still reach the client with its real error, not be
    /// dropped and replaced by "stream ended before a terminal event", which
    /// would stop a context overflow from making Claude Code compact.
    #[serde(default, deserialize_with = "crate::anthropic::tolerant_text")]
    pub id: String,
    /// Always `"response"`.
    #[serde(default, deserialize_with = "crate::anthropic::tolerant_text")]
    pub object: String,
    #[serde(default, deserialize_with = "tolerant_created_at")]
    pub created_at: i64,
    /// `"completed" | "incomplete" | "failed" | "in_progress" | "queued" | "cancelled"`.
    ///
    /// Deliberately **not** defaulted: `status` decides the stop reason
    /// (`incomplete` → `max_tokens` / `refusal`), and an empty default
    /// would silently turn a truncated turn into `end_turn`. An upstream
    /// that omits it should fail visibly, not be guessed at.
    pub status: String,
    /// An upstream that omits or nulls these fields must not take the
    /// whole event down with it: a terminal event (`response.completed`,
    /// `response.created`, ...) dropped by serde leaves the stream looking
    /// like it never ended, and Claude Code sees a spurious `api_error`
    /// for a turn that actually succeeded. `tolerant_text` /
    /// `tolerant_output` cover both an absent key and an explicit
    /// `null` — `#[serde(default)]` alone would only cover absence.
    #[serde(default, deserialize_with = "crate::anthropic::tolerant_text")]
    pub model: String,
    #[serde(default, deserialize_with = "tolerant_output")]
    pub output: Vec<OutputItem>,
    #[serde(default)]
    pub usage: Option<ResponsesUsage>,
    #[serde(default)]
    pub error: Option<ResponsesError>,
    #[serde(default)]
    pub incomplete_details: Option<IncompleteDetails>,
}

/// Accept a `created_at` number, an explicit `null` or an absent key (0).
fn tolerant_created_at<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<i64>::deserialize(deserializer)?.unwrap_or_default())
}

/// Accept an `output` array, an explicit `null` (→ empty), or an absent
/// key (→ `#[serde(default)]` supplies `Vec::new()`). Mirrors
/// `tolerant_text`, for the same reason: a malformed-but-recoverable
/// upstream field must not drop the event that carries it.
fn tolerant_output<'de, D>(deserializer: D) -> Result<Vec<OutputItem>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let items = Option::<Vec<OutputItem>>::deserialize(deserializer)?;
    Ok(items.unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputItem {
    Message {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        status: Option<String>,
        /// Always `"assistant"`.
        role: String,
        content: Vec<OutputContentPart>,
    },
    FunctionCall {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        status: Option<String>,
        call_id: String,
        name: String,
        /// JSON-encoded string of the arguments.
        arguments: String,
    },
    Reasoning {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        summary: Vec<ReasoningSummaryText>,
        /// The model's encrypted chain-of-thought. We surface this
        /// as the `signature` field on the Anthropic Thinking block.
        #[serde(default)]
        encrypted_content: String,
    },
    /// A built-in `web_search` tool invocation. The upstream emits
    /// these as output items with `type: "web_search_call"` when the
    /// model uses OpenAI's native web search. We use this as the
    /// signal to inject `server_tool_use` + `web_search_tool_result`
    /// blocks into the Anthropic response so Claude Code's search
    /// counter works. The `id` and `status` fields are forwarded but
    /// not load-bearing for the proxy's translation.
    WebSearchCall {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        status: Option<String>,
    },
    /// Round-trip only; we don't currently generate this.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputContentPart {
    OutputText {
        text: String,
        #[serde(default)]
        annotations: Vec<Value>,
    },
    /// The upstream's tag is `refusal`, the sibling of `output_text` —
    /// `rename_all` would spell it `output_refusal`, which the upstream
    /// never sends.
    #[serde(rename = "refusal")]
    OutputRefusal {
        refusal: String,
    },
    SummaryText {
        text: String,
    },
    /// Round-trip only.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReasoningSummaryText {
    #[serde(default)]
    pub text: String,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResponsesUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub total_tokens: u32,
    #[serde(default)]
    pub input_tokens_details: Option<InputTokensDetails>,
    #[serde(default)]
    pub output_tokens_details: Option<OutputTokensDetails>,
}

impl ResponsesUsage {
    /// Input tokens in Anthropic's sense: the tokens that were neither read
    /// from nor written to the cache.
    ///
    /// OpenAI's `input_tokens` is the gross total and `cached_tokens` /
    /// `cache_write_tokens` are subsets of it, whereas Anthropic's
    /// `input_tokens` EXCLUDES both. Clients such as Claude Code add the
    /// three Anthropic fields to get the context size, so reporting the gross
    /// figure next to the cache fields counts cached tokens twice.
    /// Invariant: this + cached + written == `input_tokens` (saturating for an
    /// upstream whose cache counts are not a subset).
    #[must_use]
    pub fn net_input_tokens(&self) -> u32 {
        let d = self.input_tokens_details.as_ref();
        net_input_tokens(
            self.input_tokens,
            d.map_or(0, |d| d.cached_tokens),
            d.map_or(0, |d| d.cache_write_tokens),
        )
    }
}

/// See [`ResponsesUsage::net_input_tokens`].
#[must_use]
pub const fn net_input_tokens(input: u32, cached: u32, written: u32) -> u32 {
    input.saturating_sub(cached.saturating_add(written))
}

#[derive(Debug, Clone, Deserialize)]
pub struct InputTokensDetails {
    #[serde(default)]
    pub cached_tokens: u32,
    #[serde(default)]
    pub cache_write_tokens: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OutputTokensDetails {
    /// Reasoning tokens spent. The proxy surfaces this as
    /// `usage.thinking_tokens` on the Anthropic side.
    #[serde(default)]
    pub reasoning_tokens: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IncompleteDetails {
    /// `"max_output_tokens" | "content_filter"`.
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResponsesError {
    pub message: String,
    /// e.g. `invalid_request_error`, `server_error`, `rate_limit_error`.
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub code: Option<Value>,
    #[serde(default)]
    pub param: Option<Value>,
}

/// Body for the upstream's token-counting endpoint
/// (`POST /v1/responses/input_tokens`).
///
/// It takes the same payload as a Responses call, but only the fields that
/// make up the *input*. Generation settings (`stream`, `max_output_tokens`,
/// `store`, `user`, `prompt_cache_key`, ...) are left out because the
/// endpoint does not document them and a strict gateway may reject them.
/// `reasoning` is left out too: it adds no input tokens.
#[derive(Debug, Serialize)]
pub struct InputTokensRequest<'a> {
    pub model: &'a str,
    pub input: &'a Input,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<&'a [ToolDefinition]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<&'a ToolChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<&'a TextConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
}

impl<'a> From<&'a ResponsesRequest> for InputTokensRequest<'a> {
    fn from(req: &'a ResponsesRequest) -> Self {
        Self {
            model: &req.model,
            input: &req.input,
            instructions: req.instructions.as_deref(),
            tools: req.tools.as_deref(),
            tool_choice: req.tool_choice.as_ref(),
            text: req.text.as_ref(),
            parallel_tool_calls: req.parallel_tool_calls,
        }
    }
}

/// The token-counting endpoint's answer: `{"object":"response.input_tokens",
/// "input_tokens": N}`.
#[derive(Debug, Deserialize)]
pub struct InputTokensResponse {
    pub input_tokens: u64,
}

/// A `code` field as text: a string as is, a number (`"code": 400`) printed.
#[must_use]
pub fn code_text(code: Option<&Value>) -> String {
    match code {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

// ─── Streaming SSE events (response) ───────────────────────────────────────

/// Wire envelope for one Responses SSE event. The `type` field is the
/// `event:` line from the SSE; the `data` payload follows.
///
/// We model only the subset the proxy actually consumes. Unknown event
/// types are deserialized as `Unknown` and dropped.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponsesStreamEvent {
    #[serde(rename = "response.created")]
    Created { response: ResponsesResponse },
    #[serde(rename = "response.in_progress")]
    InProgress { response: ResponsesResponse },
    #[serde(rename = "response.output_item.added")]
    OutputItemAdded { output_index: u32, item: OutputItem },
    #[serde(rename = "response.output_item.done")]
    OutputItemDone { output_index: u32, item: OutputItem },
    #[serde(rename = "response.content_part.added")]
    ContentPartAdded {
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: OutputContentPart,
    },
    #[serde(rename = "response.content_part.done")]
    ContentPartDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        part: OutputContentPart,
    },
    #[serde(rename = "response.output_text.delta")]
    OutputTextDelta {
        item_id: String,
        output_index: u32,
        content_index: u32,
        delta: String,
    },
    #[serde(rename = "response.output_text.done")]
    OutputTextDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        text: String,
    },
    #[serde(rename = "response.function_call_arguments.delta")]
    FunctionCallArgumentsDelta {
        item_id: String,
        output_index: u32,
        delta: String,
    },
    #[serde(rename = "response.function_call_arguments.done")]
    FunctionCallArgumentsDone {
        item_id: String,
        output_index: u32,
        arguments: String,
    },
    #[serde(rename = "response.reasoning_summary_text.delta")]
    ReasoningSummaryTextDelta {
        item_id: String,
        output_index: u32,
        summary_index: u32,
        delta: String,
    },
    #[serde(rename = "response.reasoning_summary_text.done")]
    ReasoningSummaryTextDone {
        item_id: String,
        output_index: u32,
        summary_index: u32,
        text: String,
    },
    #[serde(rename = "response.refusal.delta")]
    RefusalDelta {
        item_id: String,
        output_index: u32,
        content_index: u32,
        delta: String,
    },
    #[serde(rename = "response.refusal.done")]
    RefusalDone {
        item_id: String,
        output_index: u32,
        content_index: u32,
        refusal: String,
    },
    #[serde(rename = "response.output_text.annotation.added")]
    OutputTextAnnotationAdded {
        item_id: String,
        output_index: u32,
        content_index: u32,
        annotation_index: u32,
        annotation: Value,
    },
    #[serde(rename = "response.completed")]
    Completed { response: ResponsesResponse },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: ResponsesResponse },
    #[serde(rename = "response.failed")]
    Failed { response: ResponsesResponse },
    /// Top-level `error` event (not nested in a response.failed).
    /// Some upstreams emit this when the request itself errors out.
    #[serde(rename = "error")]
    Error {
        #[serde(default)]
        code: Option<String>,
        message: String,
        #[serde(default)]
        param: Option<String>,
    },
    /// Anything else — round-trip only.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests;
