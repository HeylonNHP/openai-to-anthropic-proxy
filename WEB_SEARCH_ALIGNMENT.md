# Aligning the proxy's `web_search` with Anthropic's server web search tool

**Status:** research and phasing. No implementation has started.

**Branch:** `feature/align-web-search-with-anthropic-server-tool` (cut from `dev`).

This file records what Anthropic's server-side web search tool actually does,
what Claude Code does with it, what this proxy does today, the concrete gaps
between them, and the phases that close them.

Three findings changed the shape of the plan after the first draft:

- **Claude Code drives web search with two requests**, not one — a main
  conversation using the client-side `WebSearch` tool, and a *sub-request*
  that declares the server tool. The proxy answers the sub-request. See
  [§2.3](#23-how-claude-code-actually-drives-a-search).
- **Claude Code reads the search blocks itself**, and that reader is now
  confirmed against the installed binary: it takes only `title` and `url`
  from a result, counts blocks, and never consults
  `usage.server_tool_use.web_search_requests`. See
  [§3.2](#g32-the-reader-confirmed-against-the-installed-binary).
- **Citations are gated behind a flag**, so the citation work is a
  wire-fidelity item rather than a "look native" one. See
  [§3.1](#g31-claude-code-neither-renders-citations-nor-renders-the-search-results).

The Claude Code behaviour below is a **static reading of the installed
2.1.334 binary** — a `strings` dump of its embedded JavaScript, not a live
capture. The method and its limits are in [Part 6](#part-6--sources).

Line numbers drift, so code is referred to by file and function name.

---

## Part 1 — How Anthropic's server web search works

Sources (retrieved 2026-12-02):

- [Web search tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool)
- [Server tools](https://platform.claude.com/docs/en/agents-and-tools/tool-use/server-tools)
- [Messages API reference](https://platform.claude.com/docs/en/api/messages)

### 1.1 It is a *server* tool, and that changes everything

Anthropic's web search runs **inside the API**. The client declares the tool;
Anthropic runs the search, the page fetches and the re-prompting, all within
one request. The client never executes anything and never sends a
`tool_result` for it.

The docs describe three steps:

1. Claude decides when to search.
2. "The API runs the searches and provides Claude with the results." This can
   repeat several times in one request.
3. Claude answers with cited sources.

Against a *client* tool (Bash, `WebSearch`), the difference is who does the
work: the client is handed a `tool_use` block and must answer with a
`tool_result`; a server tool's result arrives in the same response.

### 1.2 Three tool versions

| version | adds |
|---|---|
| `web_search_20250305` | basic web search |
| `web_search_20260209` | dynamic filtering |
| `web_search_20260318` | `response_inclusion` control |

All versions accept `allowed_callers`. On `_20260209` and later it defaults to
`["code_execution_20260120"]`; on `_20250305` it defaults to `["direct"]`.

### 1.3 Dynamic filtering — the closest analogue to this proxy's compaction

With the basic tool, the docs are blunt: "every search result is loaded into
Claude's context window, and much of that content can be irrelevant to the
request."

From `_20260209`, Claude instead **writes and runs code that filters the
results first**, so "only relevant content reaches the context window." The
search runs inside the code-execution sandbox, which the API provisions
automatically — the caller does not add a `code_execution` tool.

This is **selection, not summarisation**. The model keeps the original text it
judged relevant. It is the same model doing the filtering, via code it writes,
rather than a separate model producing prose.

Consequences documented:

- It "reduces token use on search-heavy requests."
- It is **not** eligible for Zero Data Retention or HIPAA, because code
  execution is involved. `allowed_callers: ["direct"]` restores ZDR
  eligibility by disabling the filtering path.
- `response_inclusion: "excluded"` (`_20260318`) drops the nested result
  blocks from the response. "Token usage is unaffected, because Claude reads
  the code's output rather than these blocks."
- Dynamic filtering needs Claude 4.6+ / Mythos Preview.

### 1.4 The wire shape (from the Messages API reference)

```ts
// the call
{ type: "server_tool_use"; id: string /* ^srvtoolu_[a-zA-Z0-9_]+$/ */
  name: "web_search"; input: Record<string, unknown> }

// the result
{ type: "web_search_tool_result"; tool_use_id: string /* same id */
  content: WebSearchResultBlockParam[] | WebSearchToolRequestErrorObject }

{ type: "web_search_result"; encrypted_content: string /* required */
  title: string /* required */; url: string /* required */
  page_age?: string | null }

{ type: "web_search_tool_result_error"
  error_code: "invalid_tool_input" | "unavailable" | "max_uses_exceeded"
            | "too_many_requests" | "query_too_long" | "request_too_large" }

// a citation, on a text block
{ type: "web_search_result_location"; cited_text: string; encrypted_index: string
  title: string | null; url: string }
```

`server_tool_use.id` and `web_search_tool_result.tool_use_id` must match and
must match `^srvtoolu_[a-zA-Z0-9_]+$`.

### 1.5 `encrypted_content` — the state-carrying trick

The client does not get readable page text in the result block. Instead:

- Anthropic's servers hold the results and decrypt them into Claude's context.
- On later turns the client sends the assistant blocks back **exactly as
  received**, including `encrypted_content`.
- The API decrypts it again and restores the search results into Claude's
  context for that turn.
- "If `encrypted_content` is missing or modified, the request fails with a 400
  validation error."

So it is a server-side state token carried in the transcript: opaque to the
client, but it makes the results survive across turns.

#### What the blob contains — undocumented by Anthropic

Anthropic does not publish what the plaintext of `encrypted_content` holds.
The field is treated as an opaque server-side state token: the client is
explicitly instructed to preserve and echo it unchanged, not to decode it, and
the docs assign decryption to the API only. Examples quoted in third-party
write-ups are truncated placeholders (they end in `...`), not the real
payload. Concretely:

- The encryption scheme, key, and payload format are not public.
- No client-side decoding step is documented; the client must round-trip the
  value byte-for-byte.
- If `encrypted_content` is missing or modified, the request fails with a 400
  validation error.

This means the proxy cannot reconstruct Anthropic's blob contents, and does
not need to: its own Path B format (`oap1:` + base64) is self-contained and
fully under the proxy's control. See §2.2 (Path B replay) for the proxy's own format.

### 1.6 Citations

"Citations are always enabled for web search" — there is no way to turn them
off. Each carries `url`, `title`, `encrypted_index` (the multi-turn pointer)
and `cited_text`: **up to 150 characters** of the cited passage.

One cost detail: `cited_text`, `title` and `url` do not count toward input or
output token usage. `encrypted_index` is not covered by that statement.

### 1.7 Controls

- **`max_uses`** caps searches per turn. Failed searches count against it. A
  turn can span several requests, and searches from earlier requests in that
  turn still count.
- **`allowed_domains` / `blocked_domains`** — one or the other, never both
  (both is a 400). Subdomains are automatically included under a parent
  domain. A specific subdomain restricts to just that subdomain. Paths are
  supported for search (`example.com/blog` matches `example.com/blog/post-1`)
  but ignored by web fetch. Wildcards are allowed only in the path
  (`example.com/*`), never in the domain (`*.example.com` is rejected).
  Request-level allow lists must be a subset of the organisation's allow list.
  The docs warn that Unicode homographs (`аmazon.com` with a Cyrillic `а`)
  can bypass filters; use ASCII-only entries.
- **`user_location`** takes city, region, country and timezone.

### 1.8 Errors arrive inside a 200

If a search fails — rate limit, bad query, over quota — the API still returns
**HTTP 200**. The failure is a `web_search_tool_result` whose `content` is a
single error object rather than a list. A search that succeeds but matches
nothing returns an **empty list**, not an error.

### 1.9 Mixing server and client tools

If Claude calls web search and a client tool in the same batch, the API
returns `stop_reason: "tool_use"` with the `server_tool_use` block present but
**no result block**. The caller runs the client tool, sends back only the
`tool_result` blocks, and the API runs the deferred search on that next
request. There is no marker for this state — it is detected by finding a
`server_tool_use` block with no matching result.

### 1.10 `pause_turn`

A long turn can be paused: `stop_reason: "pause_turn"`, and the caller
re-sends the paused assistant message unchanged, with the same `tools` array.
It can pause repeatedly.

### 1.11 Cost

$10 per 1,000 searches plus normal token costs. Each search is one use
regardless of how many results it returns. Failed searches are not billed.
Results count as input tokens, both while Claude is still searching within a
turn and in later turns when they are replayed.

### 1.12 What the docs do not say

- How many results a search returns, and any per-result size cap.
- Whether page content is trimmed before it reaches the model.
- What the encrypted blob contains.
- What the filtering code keeps or discards.
- Whether `encrypted_index` counts toward tokens.

---

## Part 2 — What this proxy does today

The proxy has two paths for a client's `web_search` declaration.

### 2.1 Path A — the upstream's built-in search (`web_search.enabled = false`, the default)

`translate::native_web_search_tool` maps the client's Anthropic declaration
onto OpenAI's built-in `web_search` tool, carrying `allowed_domains` across as
`filters.allowed_domains` and `user_location` across verbatim. It fixes
`search_context_size` to `"medium"`.

Two options are **silently lost**, and the code logs that it loses them:

- `blocked_domains` — "a real loss (the model may be shown a site the client
  blocked)".
- `max_uses` — "no upstream equivalent".

### 2.2 Path B — the proxy's own search (`web_search.enabled = true`)

`src/tools/web_search/` scrapes DuckDuckGo, fetches each result page and
hands the text to the executor model.

| stage | file |
|---|---|
| activation + inbound rewrite | `mod.rs` |
| serving the executor's calls | `tool.rs` |
| orchestration (no I/O) | `run.rs` |
| summarisation / truncation | `compact.rs` |
| the text the executor reads | `format.rs` |
| later-turn replay | `history.rs` |
| client-facing wire blocks | `protocol.rs` |

Flow: the inbound request's server-tool declaration is removed and replaced
with a **function tool** named `proxy_web_search`, taking `queries: string[]`.
`prepare` forces `stream: false` because the executor must be re-run with the
results. The executor runs; if it calls `proxy_web_search`, the shared
`server_loop` runs the queries, feeds the formatted results back and re-runs
the executor, repeating until the executor answers without searching.

Content handling: a page longer than `compaction_threshold_chars` (default
**5,000**) is shortened.

- With `compaction_model` set: up to 3 summarisation passes, each a side call
  to the upstream through the shared gate, each with a 300 s timeout.
- Without one, or on failure: the text is **truncated** at a paragraph
  boundary, and the page carries a note saying it was *not* summarised.

The client's `max_uses` counts **queries**. Each query that runs is one use;
queries over the limit are refused with a `max_uses_exceeded` result and the
model is told.

Replay: results are carried into later turns in `encrypted_content`.

##### The proxy's own blob format

`encrypted_content = "oap1:" + base64(<text the model read for this one result>)`

It is **not encrypted**: the client is the user, so there is nothing to hide
from them. The `oap1:` magic prefix merely marks a blob this module wrote, so
`decode()` can distinguish it from foreign blobs it cannot read (Path A's
upstream-native results, or another server's).

The exact plaintext is produced by `format::replay_text(entry)`
(`src/tools/web_search/format.rs`). For each result it emits a key/value
record, bounded by the compaction threshold (default 5,000 chars) and then by
`MAX_REPLAY_CHARS` (12,000 chars) when encoded:

```
title: <DuckDuckGo hit title>
url: <hit URL>
[final_url: <fetched page's final URL>]     — only if the page redirected
[snippet: <hit snippet>]                    — only if non-empty
text:
<fetched page text>
[<page note, e.g. a compaction truncation note>]
```

or, when the page could not be fetched / had no text:

```
text: (no extractable text)
text: (failed to fetch page: <reason>)
```

For results streamed before the page was fetched (`search_result_from_hits`),
the blob contains only title, URL, and optional snippet.

##### Bounds

- Each result is capped at **12,000 characters** when encoded, with
  `
[content truncated]` appended if cut. The cap counts characters and never
  splits a UTF-8 character.
- A foreign blob (no `oap1:` prefix, invalid base64, or invalid UTF-8)
  decodes to `None`; on replay such a result falls back to
  `- <title> — <url>` and the blob itself is never shown.
- Failed or empty searches add nothing to replay.

##### Round trip

`encode()` base64-encodes the capped text after the `oap1:` prefix;
`decode()` strips the prefix, base64-decodes, and re-interprets as UTF-8,
returning `None` on any failure. On a later turn,
`history::replay_text()` decodes every result's blob and reassembles them into
a delimited block:

```

[Web search results retrieved earlier for the query "...":
<title text...>
...
]
```

This block is re-injected into the model's context so search results survive
across turns.

**Not Anthropic's format.** The proxy's `oap1:` blobs will not decrypt against
the real Anthropic API, and Anthropic's blobs cannot be decoded by the proxy.
That is a known, documented limitation of conversation portability; it does
not affect the proxy's own operation.

#### Why we do not need to know Anthropic's blob contents

Anthropic treats its `encrypted_content` as an opaque state token and
documents no client-side decoding step ([§1.5](#15-encrypted_content--the-state-carrying-trick));
its plaintext is not public. Because the proxy writes and reads its own
blobs on both ends, it does not need to match Anthropic's format. The only
schema requirement is that `encrypted_content` be present on every
`web_search_result` — Path A currently ships an empty string (gap **G8**,
§3), which must be populated with something the proxy can decode. Note that
the 2.1.334 binary shows the CLI *validating* that field (**G14**), so
"something the proxy can decode" is not quite the whole requirement.

### 2.3 How Claude Code actually drives a search

This matters a great deal and is not obvious from the Anthropic docs, because
Claude Code does **not** declare the server tool in its main conversation.
It uses **two requests**.

**Request 1 — the main conversation.** Declares only the **client-side**
`WebSearch` tool, with an input schema. Verified against the types shipped in
the installed CLI (v2.1.334), `sdk-tools.d.ts`:

```ts
export interface WebSearchInput {
  query: string;
  allowed_domains?: string[];
  blocked_domains?: string[];
}
```

**Request 2 — the search sub-request.** When the model calls `WebSearch`,
Claude Code POSTs a *separate* request to the same base URL whose `tools`
array declares the **server tool**. Captured in
[issue #113001](https://github.com/anthropics/claude-code/issues/113001)
(v2.1.332):

```json
"tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 8}],
"tool_choice": {"type": "auto"}
```

with system text *"You run a web search for another Claude model, which is
waiting on the result and can search again. Search once, then reply with a
brief summary of the results."*

**The response's text becomes the result of the outer `WebSearch` tool call.**

> **Corrected against the installed 2.1.334 binary.** The declaration is
> built in the CLI's `WebSearchTool` (registry tool id `877a390e-…`) as:
>
> ```js
> it = { type: "web_search_20250305", name: "web_search",
>        allowed_domains: r.allowed_domains,
>        blocked_domains: r.blocked_domains,
>        max_uses: 8,                       // $Ts
>        ...G && { search_profile: G } }   // G = "fast" on the quick path
> ```
>
> Three things follow, and two of them change the plan:
>
> 1. **The domain lists are forwarded.** The model's per-call
>    `allowed_domains` / `blocked_domains` go onto the server declaration
>    itself. This settles open question 6 in the affirmative, and sharpens
>    **G7** — see [Phase 5](#phase-5--option-fidelity-on-path-a-code).
> 2. **The tool choice is forced, not `auto`.** The request options carry
>    `toolChoice: { type: "tool", name: "web_search" }`, with
>    `thinkingConfig: { type: "disabled" }` and `tools: []` (the tool
>    arrives through `extraToolSchemas`). #113001's captured
>    `"tool_choice": {"type": "auto"}` is therefore **out of date**. That
>    produces a new gap — see **G12**.
> 3. **`max_uses: 8` is confirmed**, matching both the capture and the
>    docs' "up to eight backend searches per call".

The CLI's own `validateInput` rejects a call with *both* domain lists
("Error: Cannot specify both allowed_domains and blocked_domains in the same
request"), and a call with no query, before any request is made. So the
mutual-exclusion rule Anthropic documents is enforced client-side here.

This resolves a contradiction in this repository's own records:
`src/tools/web_search/README.md` says the server-tool shape is "what Claude
Code and the Anthropic API send" — true of the **sub-request**; and
`ANTHROPIC_GAPS.md` G8 says Claude Code never declares the server tool —
true of the **main conversation**. Both requests exist.

**The actionable consequence.** The same issue records that if the endpoint
answering the sub-request returns a plain function-calling `tool_use` for
`web_search` instead of executing the search, "the search silently produces
nothing." The endpoint must return **text, or proper `server_tool_use` /
`web_search_tool_result` blocks**.

The proxy satisfies this on both paths: Path A turns the upstream's
`web_search_call` into a `server_tool_use` / `web_search_tool_result` pair,
and Path B serves `proxy_web_search` and emits the same pair. Worth a
regression test, though, because the failure is silent.

Also note: the domain lists are the **model's** choice, per call — not
settings, and not a `/config` option. The CLI's `coerceInput` sanitises them
before they go out (an empty list is dropped, duplicates removed), which
matches the 2.1.332 changelog entry "Fixed web searches failing with an API
error when Claude's list of allowed or blocked domains was empty or had
duplicates".

---

## Part 3 — The gaps

Each gap below was verified against the code and against Anthropic's schemas.

The gaps that are also tracked in the repository's canonical record —
`ANTHROPIC_GAPS.md` — are cross-referenced from there: G12–G14 are **K1–K3**
in its new section K, and G7, G8, G9, G10 and I15 have their entries
updated alongside. `ANTHROPIC_GAPS.md` is where a fix would be tracked; this
document holds the research and the phasing.

### G1. The error code `invalid_input` is not one of Anthropic's

`protocol.rs` defines `ERROR_INVALID_INPUT = "invalid_input"`. Anthropic's
schema allows exactly six codes, and `invalid_input` is not among them:

```
invalid_tool_input | unavailable | max_uses_exceeded
too_many_requests | query_too_long | request_too_large
```

The proxy's `unavailable` and `max_uses_exceeded` are correct. The other four
(`too_many_requests`, `query_too_long`, `request_too_large`, and the correct
spelling of the invalid-input code) are never emitted.

**Impact:** `invalid_input` is not a value Anthropic's documented enum allows,
so the block differs from the documented shape. Whether a given client
validates `error_code` strictly enough to reject it is not established here —
that is a question for Phase 1's testing.

> **Corrected against the installed 2.1.334 binary.** The correct spelling
> `invalid_tool_input` **does not appear anywhere** in the binary, and no
> enum validation of `error_code` was found on the search path: `qr` reads
> `E.content.error_code` and interpolates it into a message ("Web search
> error: …") without checking it against a list. The other codes the binary
> does know about are `max_uses_exceeded`, `too_many_requests`,
> `request_too_large` and `unavailable`.
>
> So the mismatch is **wire fidelity, not a client rejection**. The proxy's
> `invalid_input` would be displayed verbatim rather than rejected. G1 is
> still worth fixing — it costs one constant — but it is not the
> highest-value item in Phase 1, and the "a strict client will reject it"
> framing in the earlier draft of this document is **not supported**.

### G2. `page_age` is hardcoded `null`

Both `protocol::search_result` and `protocol::search_result_from_hits` write
`"page_age": null`. Anthropic populates it with the date the site was last
updated (`"April 30, 2025"`). The field is optional in the schema, so `null`
is legal — but it is a permanent visible difference, and the data is
available: the proxy already fetches each page and knows its HTTP headers.

> **Deprioritised against the installed 2.1.334 binary.** The string
> `page_age` **does not appear anywhere** in the binary, and `qr` reads
> only `title` and `url` from a result. Claude Code does not look at
> `page_age` at all, so populating it buys nothing for the client that
> matters. It remains wire fidelity — and it is not cheap: `PageText` and
> `web_fetch::fetch::FetchedPage` carry `final_url`, `title` and `text` but
> **no HTTP headers**, so `Last-Modified` would have to be plumbed through the
> fetcher, the backend trait and the page struct first.

### G3. The proxy emits no citations at all

Anthropic's server search attaches `citations` to the assistant's **text
blocks**, each a `web_search_result_location` carrying `cited_text` (up to
150 characters of the cited passage), `encrypted_index`, `title` and `url`.

The proxy's own search path emits **no citation blocks of any kind**:

- `ResponseContentBlock::Text` has a single `text` field — there is no
  `citations` field on it at all, so the proxy is presently *unable* to
  express a citation.
- `protocol::search_result` produces `web_search_result` blocks with
  `url`, `title`, `page_age` and `encrypted_content` only.
- The proxy's citations come solely from Path A, via
  `translate::extract_web_search_citations`, which reads OpenAI's
  `url_citation` annotations and yields `(url, title)` pairs — **no
  `cited_text`, and not attached to any text block**.

So under Path B a client sees the search happened, with titles and URLs, but
never sees *what was cited*. Under Path A the client sees URL/title pairs
only.

> **Priority revised.** See §3.1: Claude Code does not render these citations,
> and emitting them can actively degrade its display. G3 is a **wire-fidelity**
> item, not a "looks native in Claude Code" item.

### G3.1. Claude Code neither renders citations nor renders the search results

This is the finding that most changes the phasing, and it is behavioural
evidence from the Claude Code issue tracker rather than inference.

**Per-result rendering: absent.** In
[issue #78261](https://github.com/anthropics/claude-code/issues/78261)
(v2.1.206–211, July 2026) a gateway relayed a byte-identical Anthropic
stream containing `server_tool_use` → `web_search_tool_result` with ten
`web_search_result` entries each carrying `encrypted_content` → text blocks
with `citations_delta`. The rendered output showed **no "⏺ Web Search"
indicator at all** — "the search is invisible to the user." Closed as
stale/not-planned in September 2026 with no maintainer response.

**Citations: not rendered by default.** In the same capture the text blocks
*did* carry `citations_delta` / `web_search_result_location`, and the
rendered output showed only fragmented text bullets — one `●` per content
block — with **no citation markers, no source URLs, no chips**. The
reporter's requested fix was "merge consecutive text blocks of one assistant
message", not citation rendering.

> **Qualified against the installed 2.1.334 binary.** There *is* a citations
> path, but it is **off by default** and gated behind an environment
> variable, `CLAUDE_CODE_WEBSEARCH_CITATIONS`. With it on and the results
> carrying snippets, the CLI's `mapToolResultToToolResultBlockParam` returns
> a `tool_result` whose content is a list of `search_result` blocks:
>
> ```js
> { type: "search_result", source: b.url, title: b.title || b.url,
>   content: [{ type: "text", text: b.snippet || b.title || b.url }],
>   citations: { enabled: true } }
> ```
>
> Two things follow. First, **`search_result` is a content-block type the
> fetched Messages API reference does not document** — the reference lists
> `search_result_location` as a *citation* type, but the CLI also models
> `search_result` as a request content block ("text, image, document,
> search_result, tool_use, tool_result and thinking blocks are modelled").
> Second, **the CLI joins adjacent text blocks** in this mode: the
> `message_start` documentation states that "each run of adjacent text blocks
> of that response gets one assistant message with one text block, which
> holds the joined text", and that each citation except a
> `web_search_result_location` then carries `span_start` / `span_end` into the
> joined text.
>
> So the fragmentation seen in #78261 is *not* what Anthropic-shaped
> citations have to look like — Anthropic's own client joins the blocks and
> re-anchors the citations with spans. That is a third shape the proxy
> cannot currently produce, because its `Text` block has no `citations`
> field at all (see **G3**).

**Consequences for this project:**

1. Emitting `citations` on text blocks will **not** make Claude Code's TUI
   look native. They are invisible there unless `CLAUDE_CODE_WEBSEARCH_CITATIONS`
   is set, and the flag is not a proxy-side setting.
2. The `search_result` block shape the CLI builds is a **client-side
   tool-result** shape. It is what the CLI sends *up* to the API as the
   result of its own `WebSearch` call — not something the proxy emits
   downstream. The proxy's job is to answer the *sub-request*; the outer
   `search_result` assembly happens entirely inside the CLI.
3. What *does* look native in the sub-request flow is a **text summary
   response** — which is what the sub-request's system prompt asks for
   ("reply with a brief summary of the results"), and what Claude Code then
   uses as the outer tool's result.

**Therefore:** the citation work in Phase 1 should be scoped as wire
fidelity — so that a conversation replayed against the real Anthropic API, or
consumed by another API client, has the documented shape — and should *not*
be justified as improving Claude Code's display. It is the lowest-risk but
also lowest-payoff item in Phase 1.

**The anti-segmentation instruction needs rewriting.** The earlier draft of
this document said to emit citations *without* segmenting the text, on the
grounds that Anthropic segments text into multiple content blocks. The
2.1.334 binary shows the opposite: the CLI expects to **join** adjacent text
blocks and re-anchor citations with `span_start` / `span_end`. So the
proxy's instruction should be: emit the citations **and** the text in the
shape Anthropic's own API produces — adjacent blocks that a client can join
— rather than inventing a third shape. Phase 1 item 3 is rewritten
accordingly.

### G3.2. The reader, confirmed against the installed binary

The earlier draft of this document recorded an **unresolved tension** between
two pieces of evidence about how Claude Code reads a search reply:

- `ANTHROPIC_GAPS.md` item I15, read from v2.1.332's embedded JS, says
  "Claude Code's renderer maps result entries directly, so later searches
  show 0 results" — i.e. some code path *does* map `content[]` entries.
- Issue #78261's behavioural evidence (v2.1.206–211) shows nothing
  rendered.

**The tension is resolved in favour of I15.** A `strings` dump of the
installed 2.1.334 binary shows the reader function `qr`, which turns the
sub-request's reply into the tool's result:

```js
function qr(e, r, n) {          // e = the reply's content blocks
  let h = [], g = "", _ = 0, b = 0;
  for (let E of e) {
    if (E.type === "server_tool_use") { if (_++, g.trim().length > 0) h.push(g.trim()); g = ""; continue }
    if (E.type === "web_search_tool_result") {
      if (b++, !Array.isArray(E.content)) {
        let O = `Web search error: ${E.content.error_code}`; t(O, { level: "error" }); h.push(O); continue
      }
      let v = E.content.map((O) => ({ title: O.title, url: O.url }));
      h.push({ tool_use_id: E.tool_use_id, content: v })
    }
    if (E.type === "text") g += E.text
  }
  if (g.trim().length > 0) h.push(g.trim());
  return { query: r, results: h, durationSeconds: n, searchCount: Math.max(_, b) }
}
```

Every claim in this repository's own
`tests/proxy_e2e/claude_code_reader.rs` is confirmed against 2.1.334:

| claim | 2.1.334 evidence |
|---|---|
| reads `content[]` `title` and `url` only | `E.content.map((O) => ({ title: O.title, url: O.url }))` — **`encrypted_content` is never read** |
| an error-shaped result yields `error_code` | `!Array.isArray(E.content)` → `Web search error: ${E.content.error_code}` |
| the count is `max(server_tool_use, web_search_tool_result)` | `searchCount: Math.max(_, b)` |
| `usage.server_tool_use.web_search_requests` is never read | the count comes from `qr`'s return value; the usage field appears only in a `webSearchRequests` **field-name list** at line 375187 of the dump, never in the counting path |

The "Did N searches" line is built by `$w`:

```js
function $w(d) { let a = d.searchCount ?? H0(d.results ?? []);
  return … ["Did ", a > 0 ? a : "no", " ", P(a, "search", "searches"), …] }
```

so it is `searchCount`, falling back to counting the non-string results —
never the usage counter.

**This devalues several items for Claude Code specifically:**

- **G2 (`page_age`) is not read at all.** The string `page_age` does not
  appear anywhere in the 2.1.334 dump. It is wire fidelity only.
- **G4 (`encrypted_index`) is not read.** It appears twice, both in
  validation-message text ("invalid encrypted_index in text block"), never
  in a reader.
- **Phase 2 item 3** (populating `content[]` more richly) buys nothing:
  the reader takes only `title` and `url`, which the proxy already sends.
- **`cited_text` is read only as part of a citation** the CLI builds for its
  own outer tool result, not from the proxy's reply.

The version-tagged caveat from the earlier draft still stands: #78261 is
behavioural evidence at 2.1.206–211, I15 is a static reading at 2.1.332, and
this is a static reading at 2.1.334. What is now settled is that #78261's
observation is about *rendering in the TUI*, not about what the CLI reads —
the two are not in conflict.

### G4. `encrypted_index` does not exist

Native citations carry `encrypted_index`, "a reference that must be passed
back for multi-turn conversations". The proxy has no equivalent — it has
`encrypted_content` on results, which is a different thing.

Whether Claude Code replays a `citations` array (and `encrypted_index`) on
assistant text blocks in later requests was not determined. Worth a capture
test if Phase 1 proceeds.

### G5. Content fidelity: truncation and summarisation instead of selection

This is the substantive behavioural difference, and it is the one the research
in Part 1 was really about.

| | Anthropic basic | Anthropic dynamic filtering | this proxy |
|---|---|---|---|
| what reaches the model | every result, in full | the parts the model selected | a summary, or the first 5,000 chars |
| who filters | nobody | the model, in code | a *separate* model, in prose |
| lossy? | no | no (selection, not paraphrase) | yes |

Two distinct losses:

1. **The default path truncates.** With `compaction_model` unset — the
   default — a page over 5,000 characters is cut at a paragraph boundary,
   keeping the **first** 5,000 characters, with a note saying the rest is
   missing. For a news article the lede is usually the answer; for a
   documentation page it is usually the introduction, not the answer.

2. **Summarisation loses more than selection.** Where a `compaction_model`
   *is* configured, the proxy asks a different model to write prose about the
   page, then hands that prose to the executor. Two lossy hops where
   Anthropic has one, and prose drops facts that a selection would keep.

### G6. Query semantics differ

Anthropic's `server_tool_use.input` for web search is a **single**
`{"query": "..."}`. The proxy's executor tool takes `queries: string[]` and
one call can carry up to `max_queries` (default 3) queries.

This has knock-on effects:

- `usage.server_tool_use.web_search_requests` counts *queries* in the proxy
  and *searches* in Anthropic. They coincide only when one query runs per
  call.
- Anthropic's `max_uses` "limits the number of searches in a single turn".
  The proxy's counts queries. The observable refusal semantics are close but
  not identical.

### G7. `blocked_domains` and `max_uses` are lost on Path A

Under Path A (the default), the client's `blocked_domains` never reaches the
upstream and `max_uses` is not enforced at all. The code logs both losses.
Anthropic's own API honours both.

> **Sharpened against the installed 2.1.334 binary.** The CLI *does* put the
> model's per-call domain lists onto the server declaration
> (`allowed_domains: r.allowed_domains, blocked_domains: r.blocked_domains` —
> see §2.3). So under Path A the proxy receives a `blocked_domains` list and
> then **silently discards it**, with only a `warn` log line. The model asked
> for those domains to be excluded; the client asked for them to be excluded;
> the upstream is told nothing. This is no longer a hypothetical loss of an
> option the client never sends — it is a live one, on every search where the
> model scopes its query.

### G8. Path A's `encrypted_content` is empty

`translate::build_content_blocks` builds the upstream-native result blocks
with `encrypted_content: String::new()`. The field is required by Anthropic's
schema, so an empty string is structurally present but carries nothing.

### G9. `search_result` content is populated for the first search only

Also in `translate::build_content_blocks`: the first injected
`web_search_tool_result` gets the collected citations; every later one gets
an empty content array. A single client turn that triggers two searches
therefore shows only the first one's results.

> **Sharpened against the installed 2.1.334 binary.** `qr` reads the hits out
> of **every** `web_search_tool_result` it sees, so the later, empty-content
> blocks contribute nothing — confirming this gap from the reader's side.
> The count is still right (`Math.max` over the two block counts), so Claude
> Code would report two searches and show the hits of one.

### G10. Streaming shape — already aligned

The proxy streams opaque blocks (`server_tool_use`, `web_search_tool_result`)
whole in `content_block_start` with no delta, and streams a `server_tool_use`
with an **empty** input followed by the input in between — which matches
Anthropic's documented streaming behaviour. No change needed.

> **Confirmed against the installed 2.1.334 binary.** `qr`'s caller consumes
> the reply as a stream of `content_block_start` / `content_block_delta`
> events, and rebuilds the query from `input_json_delta` partials with the
> regex `"query"\s*:\s*"((?:[^"\\]|\\.)*)"` — matching the proxy's behaviour
> of streaming the `server_tool_use` input in `input_json_delta` events. The
> proxy's existing e2e model in `tests/proxy_e2e/claude_code_reader.rs`
> already reproduces this reading.

### G11. `pause_turn` — confirmed, and the default is right

The proxy implements `pause_turn` with Anthropic's semantics, but defaults it
off because Claude Code does not resume a paused turn. **This is now
independently confirmed**, not just asserted by the repo's own README:

[Issue #110623](https://github.com/anthropics/claude-code/issues/110623)
(opened 17 November 2026, v2.1.326, still open, labelled `bug` / `has repro`)
shows that when the API stops with `stop_reason: "pause_turn"` — in that
report after about ten consecutive advisor server-tool calls — Claude Code
does **not** resume. It ends the turn with
`{"subtype": "error_during_execution", "is_error": true, "stop_reason":
"pause_turn", …}` and exits 1, in `-p`, `--output-format json` and
stream-json modes. The expected behaviour (resume and finish) is
unimplemented.

Corroborating: the Agent SDK's agent-loop docs list `stop_reason` values as
only `end_turn`, `max_tokens`, `refusal` (plus `null` on crash).
`pause_turn` appears nowhere in Claude Code's docs or changelog, and no
issue shows Claude Code resuming one.

*Caveat:* #110623 tested **headless** modes only. Interactive-mode behaviour
— the turn simply ending with the partial text, matching the repo README's
"a paused turn would simply end, with no answer" — is inference, not
observation.

**Conclusion:** keeping `server_tools.pause_turn` at `false` for Claude Code
clients remains correct. A `pause_turn` response is at best an unresumed
stall and at worst an `error_during_execution` exit. No phase below changes
this.

### G12. The forced tool choice is downgraded to `"auto"` on Path A

**New gap, found in the 2.1.334 binary.** Tracked as **K1** in
`ANTHROPIC_GAPS.md`.

The CLI's search sub-request now asks for the search **forced**:
`toolChoice: { type: "tool", name: "web_search" }` (§2.3). The point of the
sub-request is that a search *must* happen — the outer `WebSearch` call
cannot be answered without one.

The proxy cannot pass that through on Path A. `translate::map_tool_choice`
maps `ToolChoice::Tool { name: "web_search" }` to `ResponsesToolChoice::Simple("auto")`
whenever the outbound tools carry the built-in search, because the Responses
API distinguishes function tools (`{type: "function", name: …}`) from
built-ins (`{type: "web_search"}`, no name) and rejects a function-shaped
choice that names a built-in.

**Effect:** on Path A the sub-request's *forced* search becomes an *optional*
one. The upstream model may answer without searching at all, and the outer
`WebSearch` tool call then returns nothing — the same silent failure #113001
warns about, reached by a different route.

**Not a fix-by-rename.** The upstream is OpenAI-compatible, and the
Responses API has no way to force a *built-in* tool by name. So the honest
options are to force the nearest thing available, or to record that the
forced choice cannot be honoured on Path A and say so. This is a **decision
for the operator**, and it belongs in Phase 5.

### G13. The `oap1:` prefix defeats Claude Code's snippet detection

**New gap, found in the 2.1.334 binary.** Tracked as **K2** in
`ANTHROPIC_GAPS.md`.

The CLI decides whether a result's `encrypted_content` is a readable snippet
or an opaque blob with a regular expression:

```js
Wa = /^[\w+/=-]*$/
…
snippet: Wa.test(he.encrypted_content) ? "" : he.encrypted_content
```

`\w` is `[A-Za-z0-9_]`; the class adds `+`, `/`, `=` and `-`. Anthropic's
own blob is base64-shaped, so it matches and the snippet is dropped. The
proxy's own blob is **`"oap1:" + base64(...)`** — and the `:` is **not** in
the class, so the test **fails** and the whole blob is taken as the snippet.

**Effect:** in the branch that reads snippets (`webSearchResultsOnly`), the
model would be handed the proxy's base64 blob — `"oap1:EqgfCioI…"` — as if
it were the page text. That is noise at best and a prompt-injection channel
at worst, since the blob is not under the model's scrutiny the way prose is.

**Scoped and unconfirmed.** This applies to the results-only branch, whose
flag (`webSearchResultsOnly`) was not traced to its origin, and it depends on
the proxy's Path B being active. It was **not** observed end to end — it is a
reading of the code path. Confirm it before fixing, and fix it by changing
the blob's shape (a base64-safe marker) or by not overloading
`encrypted_content` with the page text at all.

### G14. The proxy's blob is not an Anthropic blob, and the CLI says so

**New gap, found in the 2.1.334 binary.** Tracked as **K3** in
`ANTHROPIC_GAPS.md`.

The CLI knows the API's blob formats and validates them. The strings dump
carries three validation messages:

- `invalid encrypted_content in search_result block%`
- `invalid encrypted_index in text block`
- `failed to decrypt web search result content`

So the CLI *expects* `encrypted_content` to be an Anthropic blob it can
decrypt, and reports a specific failure when it is not. The proxy's `oap1:`
blob is not one.

This sharpens **G10** in `ANTHROPIC_GAPS.md` ("The proxy-native search's
`encrypted_content` is not an Anthropic blob") from "conversation portability"
to something with a **client-visible failure mode**. Whether the CLI's
validation runs on the sub-request's reply (where the proxy's blocks arrive)
or only on blocks it receives from the API proper was not traced. Flagged for
confirmation; the fix is likely the same as G13's.

---

## Part 4 — What to change, and in what order

### Principles

- Each phase is independently shippable and gated by `cargo fmt --all -- --check`,
  `cargo clippy --all-targets` and `cargo test` (see `CLAUDE.md`).
- Config-only changes are called out as such. They need no code and no review
  of new logic.
- **Context-window risk is the governing constraint.** Anthropic can afford to
  load every result into context because Claude's window is 200k+ tokens, and
  dynamic filtering exists precisely to keep that in budget. This proxy fronts
  arbitrary OpenAI-compatible upstreams, including small and local models.
  Dropping compaction wholesale can turn a quality problem into a hard
  context-overflow failure. Any change that increases content volume must
  carry a bound.
- Do not copy "load every result into context" verbatim. The safe equivalent
  of Anthropic's dynamic filtering is **selection**, not volume.

---

### Phase 1 — Wire-shape correctness (config: none; code: small)

Fix the parts that are wrong or missing against Anthropic's schemas. Small,
low-risk, and independent of the content-fidelity work.

1. **G1** — rename `ERROR_INVALID_INPUT` to `invalid_tool_input`, matching
   Anthropic's enum exactly. Add the missing codes (`too_many_requests`,
   `query_too_long`, `request_too_large`) as constants, and use them where
   they genuinely apply — a blocked/over-quota search maps to
   `too_many_requests`; an over-long query to `query_too_long`.

   **Scope this as wire fidelity, not as a bug fix.** Per the correction in
   §3.1's neighbourhood: `invalid_tool_input` appears nowhere in the 2.1.334
   binary, and no enum validation of `error_code` was found on the search
   path. The proxy's `invalid_input` would be *displayed*, not rejected. The
   rename is still right — the documented shape is the contract — but it is
   cosmetic in effect, and it is the **cheapest** item in Phase 1, not the
   most valuable.

2. **G2** — populate `page_age` from the fetched response (Last-Modified, or
   the HTTP date), falling back to `null` when the server does not say.

   **But not in this phase.** `page_age` is read by nobody in the 2.1.334
   binary, and the headers are not currently carried: `PageText` and
   `web_fetch::fetch::FetchedPage` have `final_url`, `title` and `text` and
   no headers. Plumbing them is its own piece of work. Either drop G2 from
   the plan, or give it its own phase (Phase 7 below) and do it properly.

3. **G3 / G4** — give `ResponseContentBlock::Text` a `citations` field, and
   emit `web_search_result_location` citation blocks on the text blocks that
   follow a search. `cited_text` is capped at 150 characters, matching
   Anthropic. `encrypted_index` needs a stable per-result pointer — the
   proxy's existing `encrypted_content` blob is the natural candidate, or a
   fresh opaque id.

   **Scope this as wire fidelity, not as display.** Per §3.1, Claude Code
   does not render these citations unless `CLAUDE_CODE_WEBSEARCH_CITATIONS`
   is set — a client-side flag the proxy cannot influence — and it reads
   neither `encrypted_index` nor `cited_text` from the proxy's reply. The
   benefit is that a conversation replayed against the real Anthropic API,
   or read by another API client, has the documented shape.

   **Follow Anthropic's shape, including its segmentation.** The earlier
   draft of this document said to emit citations *without* splitting the
   text, on the grounds that Anthropic splits it. The 2.1.334 binary shows
   the opposite: the CLI **joins** adjacent text blocks and re-anchors the
   citations with `span_start` / `span_end` (§3.1). So the proxy should emit
   what Anthropic's API emits — adjacent blocks a client can join — rather
   than inventing a third shape. Do **not** copy Anthropic's segmentation
   blindly, but do not invent a different one either.

   This is the largest single piece of Phase 1 and the least likely to be
   noticed in Claude Code. If time is short, it is the item to defer.

**Gate:** the three CI commands, plus the e2e suite asserting the new block
shapes.

### Phase 2 — The sub-request contract (code)

The highest-value phase, because it addresses the failure mode that is
**silent**.

Claude Code's sub-request is answered by this proxy, and the sub-request's
own instructions are "reply with a brief summary of the results" — its
**text** is what Claude Code uses as the outer `WebSearch` tool's result.
Per #113001, an endpoint that answers with a plain function-calling
`tool_use` for `web_search` instead of executing the search produces
"no search" with no error.

1. **Add a regression test** that a sub-request-style request (a server-tool
   declaration, `tool_choice` naming `web_search`) produces both a
   `server_tool_use` / `web_search_tool_result` pair *and* text — never a
   bare function call named `web_search`, never an empty response.

   **Most of this exists already.** `tests/proxy_e2e/claude_code_reader.rs`
   reproduces Claude Code's reader — from the shipped 2.1.332 binary — and
   asserts exactly this contract: the block pair, the ids pairing up, the
   `srvtoolu_` prefix, the hits being readable, the errors being readable,
   and the answer text being present. What is missing is the **forced tool
   choice** (see item 3) and the **domain lists** (see item 4). Update that
   module's reader model to match 2.1.334 first — §3.2 records what
   changed.
2. **Make sure the summary text is good.** This is the text Claude Code
   surfaces. The proxy's Path B executor is prompted by the sub-request's own
   system prompt, so its answer is already the summary — but confirm it
   carries the result titles and URLs, since §3.1 shows Claude Code renders
   *neither* the per-result entries nor citations.
3. **Handle the forced tool choice.** The sub-request now forces
   `web_search` (§2.3, **G12**). On Path B the proxy's own search is offered
   as the `proxy_web_search` function tool, so the forced name has to be
   re-pointed at it. On Path A the forced choice cannot be honoured by the
   Responses API. Decide and implement both, rather than leaving the
   downgrade to `"auto"` silent.
4. **Carry the domain lists through.** The CLI forwards the model's
   per-call `allowed_domains` / `blocked_domains` onto the declaration
   (§2.3). Path B already applies them via `DomainRules`; **Path A drops
   `blocked_domains` entirely** (**G7**). Phase 2 should at least *log* it
   when Path A is active, loudly; Phase 5 is where it gets fixed properly.

**Gate:** the three CI commands; an e2e test that runs a Claude Code-shaped
sub-request end to end, with the 2.1.334 tool declaration.

### Phase 3 — Content fidelity (config + code)

Close G5. Two independent parts, shippable separately.

3a. **Make the lossless path the default.** `compaction_threshold_chars`
    currently defaults to 5,000, which silently truncates most real pages.
    Raising the default substantially, or making truncation louder, costs
    nothing and removes the worst fidelity loss. Decide the default
    deliberately rather than leaving it at 5,000 by accident.

3b. **Replace summarisation with selection (G5).** Anthropic's dynamic
    filtering keeps the *original text* the model judges relevant. The proxy
    can approximate this **without** upstream code execution: extract
    candidate chunks from the page and rank them against the query locally,
    with no model call.

    This is strictly better than the current summarisation on both axes:
    faster (no side call, no upstream gate contention) and less lossy
    (selection preserves the original wording and the facts). It also
    sidesteps the context-window risk, because it *reduces* volume rather
    than increasing it.

    The summarisation path can remain as an explicit opt-in for operators who
    want it, but it should no longer be the only way to shrink a page.

**Gate:** the three CI commands; unit tests for the ranking and the
selection; a note in `proxy.json-guide.md` on the change of default.

### Phase 4 — Query and usage semantics (code)

Close G6.

- Decide whether the executor tool keeps `queries: string[]` or moves to a
  single `query` per call to match Anthropic's `server_tool_use.input`.
  Batching is a real capability, so this should be a deliberate choice, not a
  default inherited from Locopilot's design.
- Align the `usage.server_tool_use.web_search_requests` count with
  Anthropic's "one search = one use" so the number means the same thing to
  the client.

  **But note what the count is for.** Claude Code does not read it: the
  "Did N searches" line comes from `qr`'s own `searchCount`
  (`Math.max` over the two block counts) and never from the usage field
  (§3.2). So this is wire fidelity for other clients, not a fix to what the
  user sees. The proxy's own TUI, which does read the count, is the other
  consumer worth keeping right.
- Align `max_uses` accounting with Anthropic's "searches in a turn", including
  the cross-request behaviour, where searches from earlier requests in the
  same turn count.

**Gate:** the three CI commands; e2e coverage of `max_uses` and the usage
count.

### Phase 5 — Option fidelity on Path A (code)

Close G7, G8 and G12.

- **G7** — `blocked_domains` and `max_uses` are dropped when the proxy
  defers to the upstream's built-in search. If the upstream's native search
  cannot honour them, the proxy must either enforce them itself or refuse the
  declaration rather than silently ignoring a client's domain block. Silently
  showing a client a site it blocked is a correctness problem, not a
  limitation.

  **This is now a live loss, not a hypothetical one.** The 2.1.334 binary
  shows the CLI forwarding the model's per-call `allowed_domains` /
  `blocked_domains` onto the server declaration (§2.3, **G7**). So under
  Path A the proxy receives a block list and discards it, logging only a
  `warn`. Enforce it — the proxy can filter the upstream's results itself,
  which is what Path B's `DomainRules` already does — or refuse the
  declaration.

- **G8** — populate `encrypted_content` on the upstream-native result blocks
  instead of shipping an empty string. Note that this field is where the
  upstream's own blob would go; the proxy has no such blob, so it must use
  its own format (see **G13**/**G14** for what that format may and may not
  look like).

- **G12** — the forced tool choice. The sub-request forces
  `web_search`; Path A downgrades it to `"auto"` because the Responses API
  cannot force a built-in tool by name. This is an **operator decision**:
  force the nearest available thing, or document that Path A cannot honour a
  forced search. Either way, the current silent downgrade should go.

**Gate:** the three CI commands.

### Phase 6 — Multi-search and result-block fixes (code)

Close G9 — populate result content for every search in a turn, not just the
first. Small and independent; could move earlier if it turns out to be
trivial.

**Gate:** the three CI commands.

### Phase 7 — The blob format (code)

Close G13 and G14 — and this phase may be **prerequisite to Phase 2**, since
it changes what the proxy puts on the wire.

The proxy's own blob is `"oap1:" + base64(page text)`. Two findings from the
2.1.334 binary bear on it:

- **G13** — the `:` makes the blob fail Claude Code's snippet test
  (`/^[\w+/=-]*$/`), so in the results-only branch the whole blob would be
  read as the snippet and handed to the model as page text.
- **G14** — the CLI validates `encrypted_content` and reports "invalid
  encrypted_content in search_result block" or "failed to decrypt web search
  result content", so a non-Anthropic blob has a **client-visible failure
  mode**, not just a portability limitation.

Options, in rough order of preference:

1. **Stop overloading `encrypted_content`.** The Anthropic field means "an
   opaque server-side blob"; the proxy is putting model-readable text in it.
   Carrying the text in a field of the proxy's own, and leaving
   `encrypted_content` as a well-formed opaque value, would sidestep both
   findings. This changes the replay format, so it touches
   `history.rs`, `protocol.rs` and `format.rs`.
2. **Make the blob base64-shaped** — move the marker inside the encoded
   payload rather than in front of it. Cheap, and fixes G13. It does not fix
   G14: the blob still is not an Anthropic blob.
3. **Keep it and document it.** Acceptable only if the operator never moves
   the conversation to the real Anthropic API and never uses a client that
   validates the blob.

Confirm the actual behaviour first — G13 is a reading of the code path, not
an observation, and the `webSearchResultsOnly` flag's origin was not traced.

**Gate:** the three CI commands; a test that the proxy's blob does not match
the CLI's snippet regex; a note in `src/tools/web_search/README.md` about the
blob's status.

### Phase 8 — `page_age` (code; optional)

Close G2, properly.

Carrying the HTTP response's `Last-Modified` (or the HTTP date) through
`web_fetch::fetch::FetchedPage` → `backend::PageText` → `run::Page` →
`protocol::search_result`, and writing it instead of `null`.

Claude Code does not read the field (§3.2), so this is wire fidelity for
other clients. It is genuinely optional — but the plumbing is a natural
addition to the `web_fetch` fetcher, which already has the response.

**Gate:** the three CI commands.

### Phase 9 — Documentation and records

Per `CLAUDE.md`, each fact goes in the file that owns it:

- `src/tools/web_search/README.md` — the new content pipeline, the
  selection-vs-summarisation distinction, the new defaults, and the blob
  format's status (Phase 7).
- `proxy.json-guide.md` — the changed defaults and their meaning.
- `proxy.json.example` — kept in sync with the guide.
- `REFERENCE.md` — the translation overview, if the wire shape changed.
- `CONFIGURATION.md` — if any option is added, renamed or re-defaulted.
- `ANTHROPIC_GAPS.md` — the gaps this work closes (G7, G8, G9, G10, G12–G14
  and the `I15` item) should be marked, so the record stays accurate.

**Gate:** `cargo fmt --all -- --check`, `cargo clippy --all-targets`,
`cargo test` still pass; docs match the code.

---

## Part 5 — Open questions

**Questions 1 and 6 are answered** — see §3.1 and §2.3 respectively. The
citation work is scoped as wire fidelity, and the domain lists *are* forwarded
to the server declaration.

The rest still need answering during implementation, not before it.

1. ~~How does Claude Code render citations?~~ **Answered:** not by default
   (§3.1). There *is* a citations path, but it is gated behind
   `CLAUDE_CODE_WEBSEARCH_CITATIONS`, and the shape it builds
   (`search_result` blocks) is a **client-side tool-result** shape the proxy
   never emits.
2. **What is a sensible default `compaction_threshold_chars`?** It depends on
   the upstream's context window, which the proxy does not know. Options: a
   higher fixed default; a default derived from the model's context length if
   that is discoverable; or leaving truncation loud rather than silent.
3. **How should selection rank chunks?** Lexical overlap with the query is
   the obvious cheap baseline. Whether it beats a cheap summariser on answer
   quality is an empirical question that should be measured on a small set of
   real queries rather than assumed.
4. **Should `page_age` come from `Last-Modified` or from the search hit?**
   DuckDuckGo's HTML results may carry a date the page itself does not.
   Note that Claude Code reads neither (§3.2), so this is for other clients.
5. **Does the upstream's native search support anything else Anthropic's
   does?** The OpenAI tool has `search_context_size`, which the proxy fixes
   to `"medium"` — worth confirming whether the client can influence it.
6. ~~Does Claude Code forward the model's per-call
   `allowed_domains` / `blocked_domains` onto the sub-request's server
   declaration?~~ **Answered: yes** (§2.3). The declaration carries
   `allowed_domains` and `blocked_domains` directly. This makes **G7** a
   live loss on Path A.
7. **Does Claude Code replay a `citations` array and `encrypted_index` on
   assistant text blocks in later requests?** Not determined. It reads
   neither from the proxy's reply (§3.2), so this bears on whether G4 needs
   a real `encrypted_index` at all.
8. **What is Claude Code's `WebSearchOutput` shape, and does the proxy need
   to match it?** The shipped `sdk-tools.d.ts` types it as
   `{ query: string; results: Array<{ tool_use_id: string; content: Array<{
   title: string; url: string; … }> }> }`, with a note that page text
   reaches PostToolUse hooks but not `tool_use_result`. The 2.1.334 binary
   confirms the `qr` shape (§3.2): `title` and `url` only, an
   `error_code` for an error-shaped result, and the reply's **text**
   appended to the results. The proxy's `web_search_tool_result` blocks are
   indeed what Claude Code turns into it.
9. **Where does `webSearchResultsOnly` come from, and is it on in practice?**
   Not traced. It gates the branch in which **G13** bites. Until it is
   traced, G13's severity is unknown.
10. **Does the CLI's `encrypted_content` validation run on the proxy's
    reply?** The validation messages exist (**G14**), but whether they apply
    to the sub-request's blocks — which is where the proxy's blocks arrive —
    or only to blocks from the API proper, was not traced. This decides
    whether G14 is a warning or a hard failure.
11. **Can the Responses API force a built-in tool by name?** If it can, **G12**
    has a clean fix. If it cannot, the operator has to choose between forcing
    the nearest thing and documenting the gap.

---

## Part 6 — Sources

Anthropic documentation, retrieved 2026-12-02:

- <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
- <https://platform.claude.com/docs/en/agents-and-tools/tool-use/server-tools>
- <https://platform.claude.com/docs/en/api/messages>

Claude Code documentation:

- [Tools reference](https://code.claude.com/docs/en/tools-reference) — WebSearch tool behaviour
- [Agent loop](https://code.claude.com/docs/en/agent-sdk/agent-loop) — `stop_reason` values
- [Changelog](https://code.claude.com/docs/en/changelog) — the 2.1.332 domain-list fix
- <https://code.claude.com/docs/en/env-vars> — `CLAUDE_CODE_MAX_WEB_SEARCHES_PER_SESSION`

Claude Code behavioural evidence (issue tracker). Each is version-tagged
because the versions differ:

- [#113001](https://github.com/anthropics/claude-code/issues/113001) — v2.1.332; the sub-request capture: the server-tool declaration, `max_uses: 8`, the summary system prompt, and the "silently produces nothing" warning. **Its `"tool_choice": {"type": "auto"}` is superseded** — 2.1.334 forces the tool (§2.3, G12)
- [#78261](https://github.com/anthropics/claude-code/issues/78261) — v2.1.206–211; no per-result rendering, citations not rendered, text fragmented into per-block bullets
- [#110623](https://github.com/anthropics/claude-code/issues/110623) — v2.1.326; `pause_turn` is not resumed, headless modes exit 1
- [#104999](https://github.com/anthropics/claude-code/issues/104999) — the VS Code surface shows "Unsupported content type: server_tool_use"
- [#27831](https://github.com/anthropics/claude-code/issues/27831) — v2.1.50–2.1.112; the client-tool UX and the `input_schema` 422s

Claude Code shipped types, read from the installed package (v2.1.334) at
`C:\Users\hwhite\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\`:

- `sdk-tools.d.ts` — `WebSearchInput`, `WebSearchOutput`
- `package.json` — version

### The 2.1.334 binary dump

The §2.3, §3.1, §3.2 and G12–G14 findings come from a **static reading** of
the installed CLI's embedded JavaScript.

**Method.** The installed CLI ships as a native PE executable
(`bin/claude.exe`, 419 MB). The earlier note in this document that it
"could not be scanned" was a tooling limitation, not a property of the
file: **ripgrep** stops at the first NUL byte in a PE, so greps of the
binary return nothing regardless of pattern. **GNU `strings`** does not have
that limitation, and a `strings -n 8` dump of the executable yields about
711,000 lines (≈96 MB) of embedded JavaScript, which is then searched for
the markers of interest. The dump was taken with `strings` and grepped; the
relevant functions were then read in full to confirm the surrounding logic.

**Limits of the method.**

- It is a **static reading**, not a live capture. No request was made
  against a real endpoint, and nothing was observed end to end.
- A strings dump carries **bundled-library noise** alongside the CLI's own
  code, so a hit proves only that a string exists somewhere. Every claim
  above is anchored to a **code path** — a function body in the dump — not
  to a bare string occurrence.
- The dump is minified: function and variable names are mangled. Where a
  name is quoted (`qr`, `$w`, `Wa`, `lt`, `Br`), it is the name as it
  appears in the binary; it may not correspond to any name in a
  source-level build.
- Line numbers in the dump are positions in the `strings` output, not in
  any source file, and will not match a future dump.

**What it settled.** §3.2's tension (resolved in favour of this
repository's own reader model), the forwarded domain lists, the forced tool
choice, the `CLAUDE_CODE_WEBSEARCH_CITATIONS` gate, and the two blob-format
hazards. **What it did not settle:** questions 9 and 10 above, and the
reach of the `encrypted_content` validation.

This repository:

- `src/tools/web_search/README.md` — the proxy's own web search, as documented
- `src/tools/web_search/mod.rs` — activation, `prepare`, the executor tool
- `src/tools/web_search/tool.rs` — serving the executor's calls, `max_uses`
- `src/tools/web_search/run.rs` — search and fetch phases
- `src/tools/web_search/compact.rs` — summarisation and truncation
- `src/tools/web_search/format.rs` — the text the executor reads
- `src/tools/web_search/history.rs` — `encrypted_content` write and replay
- `src/tools/web_search/protocol.rs` — the client-facing wire blocks
- `src/tools/web_search/backend.rs` — the `Backend` trait and `PageText`
- `src/tools/web_fetch/fetch.rs` — `FetchedPage`, the page fetch
- `src/tools/domains.rs` — the domain rules (shared by `web_search` and
  `web_fetch`)
- `src/tools/server_loop/README.md` — the shared loop, `pause_turn`, streaming
- `src/translate.rs` — `native_web_search_tool`, `build_content_blocks`,
  `extract_web_search_citations`, `map_tool_choice`
- `src/anthropic.rs` — `ResponseContentBlock`, `WebSearchResult`,
  `ServerToolOptions`, `ToolChoice`
- `tests/proxy_e2e/claude_code_reader.rs` — the model of Claude Code's reader
  that this work keeps in step with the installed CLI
- `tests/proxy_e2e/web_search.rs` — the search path's e2e coverage
