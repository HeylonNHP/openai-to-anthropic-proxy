# Proxy faults — open record

Findings from auditing the production proxy logs of **2026-12-02** and
**2026-12-04** against the code at `dev` / `035402c`. Eight defects are listed
below, each with the log evidence that found it and a suggested fix.

**#1 and #2 are fixed**; the other six are the worklist. The order in
[Status](#status) is the order they should be picked up in. Nothing here is a
redesign — six of the eight are a few lines each.

Two of the entries carry a **Correction** note: a first pass got them wrong,
and the correction is recorded rather than edited away, because both mistakes
were easy to make.

Line numbers drift, so code is referred to by **function and constant name**.
The `file:line` references are as of `035402c` and are given as a convenience
only.

## Where the evidence came from

Two log files, 36 MiB and 69 MiB:

- `~/Desktop/proxy.log.2026-12-02` — 265,145 lines
- `~/Desktop/proxy.log.2026-12-04` — 535,077 lines

**How to read them.** Both files carry multi-line raw SSE dumps and upstream
JSON bodies, so a line is a *log record* only if it starts with a timestamp
(`^[0-9]{4}-\d\d-\d\dT`). Everything else is the body of the record above it.
Every count in this file was taken over timestamped records only. Counting
raw lines instead over-counts by an order of magnitude — that is why the naive
pass initially looked like it had 127,000 log lines and 127,000 blanks.

The logs postdate the audited commit (`035402c`, 2026-12-01), so they reflect
the code as it stands.

**The proxy was working.** 828 requests, ids 1–828 contiguous, every one
HTTP 200. Zero `request failed`, zero `client disconnected`, and 846 of 846
upstream calls returned 200. Nothing here is a crash or an outage; the
defects are observability gaps, protocol-contract deviations, and one
behavioural distortion of the client's own tools.

**Two workloads, not one.** Of the 828 requests, 335 are not Claude Code
turns: they are a **permission-safety classifier** (see
[Observation A](#observation-a--a-second-workload-shares-the-proxy)), which
matters for #3 and #4 below.

## Status

| # | Fault | Severity | Status |
|---|---|---|---|
| 1 | The server-tool path loses the request id | High (observability) | **Fixed** |
| 2 | A `thinking` block is returned even when the client disabled thinking | High (protocol) | **Fixed** |
| 3 | The client's `max_tokens` is never enforced on the response side | High (protocol) | Open |
| 4 | The null-sentinel design for optional tool params is never used | Low (dead mechanism) | Open |
| 5 | A mid-stream upstream failure leaves no server-side record | Medium (observability) | Open |
| 6 | Log truncation hides the `tool_use_id` of large tool results | Low (observability) | Open |
| 7 | Two log messages say the opposite of the truth | Low (cosmetic) | Open |
| 8 | The client's 140 KB system prompt, with the operator's name, is written to disk | Medium (security-hygiene) | Open |
| — | The SSE dump lines carry no request id either | Low (observability) | **Fixed**, see #1 |

---

## #1. The server-tool path loses the request id

**Status: fixed** (the spawn and the streamed body). The counts below are
what the audited logs showed, before the fix.

**Severity: high (observability).** All 478 server-tool turns — 58% of the
traffic — log without a request id.

**Plain English.** Commit `ed32e4b` added `req{id=N}` to every log line so one
client request can be followed through its retries, fallbacks and tool rounds.
That works for the plain path and is broken for the server-tool path, because
the server-tool path runs its work in a spawned task and the spawned task does
not inherit the tracing span.

**Where.**

- `src/tools/server_loop/stream.rs` — `respond()`, before the fix:
  ```rust
  tokio::spawn(run_turn(attempt, tools, tx));
  ```
- `src/proxy.rs` — `run_streaming()`, the sibling spawn, which gets it right:
  ```rust
  // A spawned task does not inherit the span: keep the request id.
  .instrument(tracing::Span::current()),
  ```

The codebase already knows the rule and applies it in one place; the
server-tool spawn is the one that was missed. `grep -rn "instrument\|Span"`
over `src/tools/` returned nothing at all.

**Fix.** The spawn now carries the span, in a named seam so it can be tested
on its own:

```rust
/// Spawn the turn's task, keeping the request's span.
///
/// A spawned task does not inherit the span of the code that spawned it, and
/// the request id lives in that span: without this, every line the turn
/// writes — the executor runs, the upstream calls — would name no request.
fn spawn_turn(task: impl Future<Output = ()> + Send + 'static) {
    tokio::spawn(task.instrument(tracing::Span::current()));
}
```

`tracing::Span::current()` clones the span, so the registry keeps its
`id=N` fields alive after the handler's own span handle is gone. The task is
instrumented rather than merely given the span: `Instrument` enters it around
every poll of the task, which is what makes the id current while the turn
writes.

**The tests.** Two unit tests in
`src/tools/server_loop/stream/tests.rs` pin both halves down, by capturing
what the proxy logs and asking for the request id in it:

- `the_spawned_turn_logs_under_the_request_span` — the spawned turn's own
  log line carries `req{id=7}`.
- `the_body_stream_logs_its_chunks_under_the_request_span` — the chunk the
  response body streams carries `req{id=7}`, although the body is polled
  outside the request's task.

Both fail when the fix is taken out again: without `.instrument(...)` the
first logs `DEBUG …: the turn ran` with no scope, and without the captured
span the second logs the chunk with no scope either.

**Evidence.** The counts reconcile exactly:

| | count |
|---|---|
| `→ upstream` lines (all carry `req{id}`) | 828 |
| plain path (`tools=0`) — kept their id | 350 |
| server-tool path (`tools>0`) — lost it | 478 |
| `→ executor run` lines with no id | 496 |
| `← executor run` lines with no id | 495 |
| `← upstream ok` lines with no id | 496 |
| `← upstream ok` lines with an id | 350 |

496 = 478 first rounds + 17 second rounds + 1 third round. The split is exact:
every request with `tools=0` kept its id, every request with `tools>0` lost
it.

```
2026-12-02T00:29:06.399299Z  INFO openai_to_anthropic_proxy::tools::server_loop::run: → executor run (server-tool turn) round=1 stream=true
```

No `req{id=}` — and there is no way to tell which client request it belongs to.

**Why it matters.** On the server-tool path you cannot tie an upstream call —
its `x-request-id`, its latency, its token usage — back to the client request
that caused it. That is precisely the job the request id was added for, and
the gap sits on the path that makes the most upstream calls: 496 of the 846
upstream calls in these logs.

**The SSE dump lines were a second mechanism, and are fixed too.** The other
193,032 `server-tool stream: sent to client` lines were a *separate* problem,
and the split is exactly at the two call sites of `log_sent_to_client`:

| SSE event | records | carry `req{id}` | logged from |
|---|---|---|---|
| `message_start` | 478 | **all 478** | `response()` — awaited in the handler's span |
| `content_block_start` | 668 | 0 | `loop_events()` — the body stream |
| `content_block_delta` | 192,151 | 0 | `loop_events()` — the body stream |
| `content_block_stop` | 735 | 0 | `loop_events()` — the body stream |
| `message_delta` | 477 | 0 | `loop_events()` — the body stream |

`response()` is called from `start()`, which `respond()` awaits in the
handler's span (`src/proxy.rs`, `stream::respond(self, tools).await`), so the
`message_start` frame kept its id. The other 193,032 come from
`loop_events()` — the stream axum polls to send the body — which runs
outside the handler future entirely. Those needed the span captured into the
stream, not the spawn, so the fix is a second one: `loop_events()` takes the
current span into the stream's state, and enters it again for every chunk it
logs.

```rust
let state = LoopSource {
    rx,
    next_index: 0,
    done: false,
    // The body is polled by the server, outside the request's task, so
    // the request's span is not current while it runs. It is carried in
    // here and entered again for every line the body writes: without it
    // the chunks would name no request.
    span: tracing::Span::current(),
};
```

The scope is entered with `Span::in_scope`, which is synchronous: no guard is
held across an `await`, so the body stream stays `Send`.

---

## #2. A `thinking` block is returned even when the client disabled thinking

**Status: fixed.** The counts below are what the audited logs showed, before
the fix.

**Severity: high (protocol).** 128 of 229 replies on requests that explicitly
sent `thinking: {type: "disabled"}` carried a reasoning block.

**Plain English.** Anthropic returns no `thinking` block when thinking is
disabled. The proxy returned one anyway, because it mapped every upstream
`Reasoning` item to a `Thinking` block without ever consulting what the
client asked for.

**Where.**

- `src/translate.rs` — `build_content_blocks()`, the `OutputItem::Reasoning`
  arm: it pushed `ResponseContentBlock::Thinking` unconditionally.
- `src/stream.rs` — `handle_output_item_added()`, the `OutputItem::Reasoning`
  arm: same, on the streaming path.
- `src/translate.rs` — `responses_to_anthropic(resp, registry)`: the buffered
  path was not even *passed* the request, so it could not check.
- `src/proxy.rs` — `thinking_disabled` was computed at handler entry but used
  only on the **request** side (to pick the reasoning effort). It never reached
  the response side.

**Fix.** The client's signal now travels to both places that build a
`thinking` block, and both drop it when the client asked for none.

- The buffered path: `responses_to_anthropic()` takes `thinking_disabled` and
  passes it to `build_content_blocks()`, whose `Reasoning` arm skips the block:

  ```rust
  OutputItem::Reasoning {
      summary,
      encrypted_content,
      ..
  } => {
      // The client asked for no thinking, so it gets no thinking
      // block: Anthropic returns none for such a request, and a
      // block the client did not ask for is a protocol fault. The
      // upstream's reasoning is untouched — the server-tool loop
      // replays it upstream, which is a different matter.
      if thinking_disabled {
          continue;
      }
      …
  }
  ```

- The streaming path: `StreamTranslator` carries the same flag. The
  `Reasoning` arm still closes the open text and tool blocks — the reasoning
  item ends them either way — but it opens no `thinking` block and takes no
  index for it, so the blocks the client does see stay numbered without a gap.
  `emit_thinking_delta()` returns early as well, because a delta with no block
  to go to is a deliberate drop, not a dangling one.

**What was left alone.**

- **The upstream request.** The request side is unchanged: the operator still
  controls what the upstream is asked for through the `reasoning.thinking_disabled`
  mapping in `proxy.json`. This fix is only about the way back to the client.
- **The upstream's own reasoning.** The proxy does not strip the reasoning item
  from the upstream response. The server-tool loop replays that item upstream
  (`push_round()` → `replay_round()`), and an upstream that requires a
  function call's reasoning item back would reject the request without it.
  Only the Anthropic-shaped block on the way to the client is dropped.
- **The usage figures.** They stay the upstream's own: `output_tokens` is what
  the upstream really generated, and `output_tokens_details.thinking_tokens`
  says how much of it was reasoning. The client is told what it cost, even
  though the reasoning is gone from the response. Clamping `output_tokens` to
  the client's `max_tokens` is #3, which is a separate fix.

**The tests.** Three unit tests pin the fix down, two in
`src/stream/tests.rs` and one in `src/translate/response_tests.rs`:

- `a_client_that_disabled_thinking_gets_no_thinking_block` (buffered) — the
  reply carries the text block and nothing else, while the usage still reports
  `output_tokens: 195` and `thinking_tokens: 172`.
- `a_client_that_disabled_thinking_gets_no_thinking_block` (streaming) — the
  reasoning item opens no block, its summary produces no delta, its signature
  is dropped, and the text block that follows takes index 0.
- `a_dropped_reasoning_delta_is_not_reported_as_dangling` — the dropped
  reasoning is not logged as a dangling delta.

Each fails when its own half of the fix is taken out again: the buffered one
on the `continue`, the streaming one on the missing block, the third on the
missing early return.

**Evidence.** 128 of the 229 replies in the floored set carried a `reasoning`
item in the upstream body, which the proxy turned into a `Thinking` block. The
client had sent `thinking: disabled` on every one of them.

```
req{id=436}: upstream output carries a reasoning item of 908 chars
  'We evaluate last action composite: copies DLL into target release with
   -Force, overwriting preexisting file possibly. Th...'
  visible answer: '<severity>18</severity>'   (23 chars)
  usage: input_tokens 77075, output_tokens 195
```

**Why it matters.** A client that turned thinking off was handed it anyway.
Worse, this is the mechanism behind #3: the inflated token count *is* the
reasoning the client did not want. It also means the reasoning text was
replayed into later turns as a `thinking` block, so a client that never asked
for reasoning accumulated reasoning in its own context.

---

## #3. The client's `max_tokens` is never enforced on the response side

**Severity: high (protocol).** 29 replies delivered more tokens than the
client authorised — worst case 195 against a cap of 64.

**Plain English.** The proxy raises a too-small `max_tokens` to a floor of 512
before sending it upstream, which is deliberate and documented. What is
missing is the other half: nothing on the way back re-imposes the client's
original cap. The client asks for 64 tokens, the upstream is allowed 512, and
whatever comes back is passed through verbatim — including the usage figure
and the stop reason.

**Where.**

- `src/proxy.rs` — `build_outbound()`, the `min_output_tokens` floor (default
  512).
- `src/translate.rs` — `responses_to_anthropic()`:
  `output_tokens: u.output_tokens` — the upstream's count is copied verbatim.
- `src/translate.rs` — `map_status_to_stop_reason()`: the upstream's
  `status: "completed"` maps to `StopReason::EndTurn`. The client's own cap
  never enters the decision.
- For contrast, `src/proxy.rs` — `into_prewarm_reply()` *does* zero
  `usage.output_tokens` for the `max_tokens: 0` case. The general path has no
  equivalent.

**Evidence.**

```
2026-12-04T01:54:27.618453Z DEBUG req{id=374}: openai_to_anthropic_proxy::proxy: raised max_output_tokens to the configured floor requested=64 sent=512
```

Over the 229 floored replies (every one of them `requested=64 sent=512`):

- **29 exceeded the client's 64-token cap.**
- Worst case **195 output tokens** against a cap of 64 — 3.05×.
- All 29 reported upstream `status: "completed"`, so the client was told
  `stop_reason: end_turn`, never `max_tokens`.
- The client received `usage.output_tokens: 106` (and up to 195) with its own
  `max_tokens: 64`.
- **All 29 carried a reasoning item** — see #2. The overage is almost entirely
  the reasoning the client had disabled.
- Aggregate overage is small: 7,682 output tokens billed against 14,656
  authorised, +900 (+6.1%). This is a contract problem, not a cost problem.

**Why it matters.** `max_tokens` is a hard ceiling in Anthropic's contract,
covering thinking and text together, and hitting it surfaces as
`stop_reason: "max_tokens"`. The proxy can deliver 3× the ceiling and report
a normal end-of-turn. A client that budgets on `max_tokens` — or that
validates the response against its own request — sees a contract violation.

**Suggested fix.** Clamp `usage.output_tokens` to the client's `max_tokens`
when the floor is what produced the overage, and report
`stop_reason: max_tokens` in that case.

---

## #4. The null-sentinel design for optional tool params is never used

**Severity: low (the mechanism is dead code; the observed behaviour is fine).**
Corrected after a first pass — see [Correction to #4](#correction-to-4).

**Plain English.** The upstream's strict validator rejects a `required` array
that is a strict subset of `properties`, so the proxy must mark every property
required. The codebase's answer to that is elegant: make the
originally-optional properties **nullable**, so the model can signal "I am
omitting this" with `null`, and strip those nulls on the way back with
`repair`.

**The model never uses that channel. Not once.** Across 566 tool calls it
sent `null` **zero** times. But — and this is the part that matters — it also
does not fabricate. It simply **omits** the key, which is exactly what the
client wanted. 15,242 optional-parameter slots were left absent, 606 were
volunteered by the model, and 0 were `null`.

So the proxy's `required` extension, which is necessary (without it the
validator rejects every request), works in practice because **the upstream
tolerates a missing key that its schema lists as required**. That tolerance is
not documented anywhere and is not what the code says it relies on.

**Where.**

- `src/translate.rs` — `reconcile_strict_inner()`: extends `required`, and
  calls `make_nullable()` for every property the original schema does not
  list as required. The doc comment on `sanitize_tool_schema` states the
  design: *"the model can signal 'omitted' with `null` instead of fabricating
  a value. `crate::repair` strips the null sentinels on the response side."*
- `src/translate.rs` — `sanitize_tool_schema(schema, original)`: the original
  schema **is** threaded in (`registry.get(&t.name)`), so `make_nullable` did
  run and the null channel was genuinely offered.
- `src/repair.rs` — `repair_inner()`: its null-stripping rule (rule 2) and
  its "drop an optional property that violates the original schema" rule
  (rule 3) both key off that channel, and both are therefore unexercised for
  this path.

**Evidence.** 566 tool calls reconstructed from the SSE `input_json_delta`
fragments, grouped per content-block index. For each slot where the client
declared the property optional but the proxy made it required:

```
param                       absent   null  fabricated
description                    322     0          244
timeout                        479     0           87
limit                          482     0           84
offset                         490     0           76
path                           503     0           63
replace_all                    517     0           49
max_results                    564     0            2
subagent_type                  565     0            1
(all others)                  566     0            0
                            ------  ----  ----------
TOTAL                       15,242     0          606
```

442 of the 566 calls carry at least one such parameter. The 606 "fabricated"
values are the model's own free choices — a `description` it wanted to write,
a `timeout` it wanted for a long build, a `limit`/`offset` for a deliberate
paged read — not values forced out of it. They are also not harmful: the
model volunteers them whether or not the schema marks them required.

All 828 requests returned 200, so every one of those 15,242 omissions was
accepted by the upstream.

**Why it matters — narrowly.** The behaviour is correct; the *explanation* is
not. Three things follow:

1. `make_nullable()` and `repair`'s null-stripping rule are dead code on this
   path. If the upstream ever tightened and started rejecting a missing
   required key, the proxy would have no working fallback, because the model
   does not use the `null` channel it was given.
2. The `required` extension's practical safety rests on an **undocumented
   upstream tolerance** for a missing required key, rather than on the
   nullability design the code documents.
3. **The upstream does not obey the mutated `required` either.** Read's
   `pages` and `allow_large` are force-required upstream and are sent in
   **0 of 136** Read calls; seven of Grep's fifteen force-required parameters
   are omitted in every one of its 58 calls. So the mutation is inert in both
   directions — the model ignores it, and so does the upstream.

**Suggested fix.** Either make the model use the channel it was given (or stop
claiming it does), or — better — stop depending on the upstream tolerating
omission: send the tool schema with the client's original `required`, and if
the strict validator rejects that, fall back to the extended `required` only
for the properties that are actually needed.

### Correction to #4

This entry was originally written as a medium-severity behavioural defect:
*"the model fabricates the values and they reach the client — 450 of 565 calls
(77%) affected"*. **That was wrong**, and the correction is worth recording
because the error was an easy one to make.

Two mistakes:

- **Presence was read as fabrication.** "450 calls carry a forced-required
  parameter" counted parameters that were *present*, not parameters the model
  was *made* to invent. Measuring absent / null / fabricated separately shows
  the model omits 15,242 times and volunteers 606 — the opposite picture.
- **The parameter list was wrong.** The first list was assembled by hand and
  included `output_mode`, which *is* force-required (it appears in a
  `missing=[...]` list 474 times, alongside `-A`, `-B`, `-C`, `-i`, `-n`,
  `-o`, `context`, `glob`, `head_limit`, `multiline`, `offset`, `path`,
  `type`). So `Grep`'s `output_mode: "content"` is a force-required
  parameter, answered 58 of 58 — consistent with the seven other Grep
  parameters the model omits anyway.

The corrected measurement is the table above. The behaviour is fine; only the
documented mechanism is wrong.

---

## #5. A mid-stream upstream failure leaves no server-side record

**Severity: medium (observability).** One occurrence in two days of logs.

**Plain English.** When the upstream fails *during* a stream, the proxy
converts that into an in-stream `error` event for the client and logs
nothing itself. The HTTP-level failure path — a non-2xx status — logs the
status, the provider's request id, the model and the full payload. The
mid-stream path logs none of it.

**Where.**

- `src/tools/server_loop/live.rs` — the `ResponsesStreamEvent::Failed` and
  `ResponsesStreamEvent::Error` arms: both `return Err(AppError::reported_failure(...))`
  with no log statement.
- For contrast, `src/proxy.rs` — `send_success()`, which logs
  `← upstream error` with the status, the elapsed time, the provider's trace
  headers, the attempt number and the full request payload.

**Evidence.** The single `event: error` frame in either log:

```
data: {"type":"error","error":{"type":"api_error","message":"upstream returned 502 Bad Gateway: upstream_error: Internal Server Error"}}
```

`"Internal Server Error"` appears **exactly once** across both files, and it
is in the frame sent *to the client*. There is no `← upstream error` record
anywhere in either log (`grep -c '← upstream error'` → 0), and no
`upstream_payload` target record either.

**Why it matters.** When an upstream kills a turn mid-stream, the operator's
log shows a client-side frame and nothing else. There is no request id to
quote in support, no status, no body — the three things you need to ask the
provider what happened. The HTTP-level path gives all three.

**Suggested fix.** Log the failure at the two `reported_failure` call sites
in `src/tools/server_loop/live.rs`, with the same fields `send_success()`
logs for an HTTP-level failure.

---

## #6. Log truncation hides the `tool_use_id` of large tool results

**Severity: low (observability).** 153 SSE records affected.

**Plain English.** The proxy logs the SSE it sends to the client, cut off at
4,000 characters. `serde_json` is built without the `preserve_order` feature,
so object keys serialise alphabetically — and `content` sorts before
`tool_use_id`. A `web_search_tool_result` carries its whole result array in
`content`, so the id lands after the cut and is lost. The block on the wire is
fine; only the log is wrong.

**Where.**

- `src/tools/server_loop/stream.rs` — `SENT_LOG_LIMIT` (4,000) and
  `truncate_for_log()`.
- `src/tools/web_search/protocol.rs` — `search_result()` / `search_result_from_hits()`
  build the block with `tool_use_id` *before* `content` in the `json!` macro,
  but `serde_json` re-orders the keys alphabetically on serialisation, so
  `content` goes first regardless.

**Evidence.** 72 truncated records on 12-02 and 81 on 12-04; 31 of them are
tool-result blocks that lost their `tool_use_id`. Three `web_search` calls
look unpaired in the log:

```
srvtoolu_18ed4ca6cf46853d_90   as a server_tool_use id: 1   as a tool_use_id: 0
srvtoolu_18ed4cedf7fad43f_a7   as a server_tool_use id: 1   as a tool_use_id: 0
srvtoolu_18ed4d25bd50d33f_be   as a server_tool_use id: 1   as a tool_use_id: 0
```

The matching result block is present and correctly ordered on the wire — the
log line ends `…"title… [+13178 bytes]` and the id never made it in.

**Why it matters.** An operator auditing tool-call pairing from the log gets
false positives: calls that look unanswered. The wire is correct; only the
evidence is missing.

**Suggested fix.** Log the block's identifying fields ahead of the body, or
raise the limit for `content_block_start` records.

---

## #7. Two log messages say the opposite of the truth

**Severity: low (cosmetic), but actively misleading.**

### 7a. "this proxy does not offer the advisor server tool"

The proxy **does** offer it, and does serve it — 13 consultations, all
answered. The message comes from `strip_advisor_tool_instructions()` in
`src/translate.rs`, which is called from three semantically different places.
In these logs it fires from the **advisor's own transcript builder**
(`src/tools/advisor/tool.rs`, `reviewer_view_of()`), which strips the section
so the *reviewer* does not read "call the advisor" and call the advisor
recursively.

```
2026-12-02T00:29:50.707210Z  INFO ...server_loop::run: → serving server-tool call round=1 tool="advisor" call_id=call_1ac1aaf68fcc427e9f2c7235
2026-12-02T00:29:50.707395Z DEBUG ...translate: stripped the '# Advisor Tool' instructions; this proxy does not offer the advisor server tool removed_bytes=2017
```

The correlation is exact: 12 serves / 12 strips on 12-02, 1 / 1 on 12-04,
always within 0.2–0.9 ms of each other, and always *after* the serve. (Across
both logs there are 17 server-tool calls served in total — 13 advisor and 5
`proxy_web_search`, one of which was served twice on separate rounds.)

**Why it matters.** An operator reading this concludes the advisor is off
while it is on and working — which is exactly backwards, and sends them
looking in the wrong place.

### 7b. "web_search `max_uses` has no upstream equivalent and was not applied"

`max_uses` **is** applied — by the proxy's own search, which is what actually
runs. The warning is emitted during translation, when the proxy builds the
*upstream's* native search tool; `web_search::prepare()` then deletes that
tool and installs the proxy's own, which does honour the client's
`max_uses` (`src/tools/web_search/tool.rs`, `with_max_uses()` /
`remaining_uses()`). The line is accurate only when the proxy's own search is
disabled — see `ANTHROPIC_GAPS.md` D7, which already records that.

**Why it matters.** Same failure mode as 7a: the log says a limit was
dropped when it was applied. CLAUDE.md's claim that the server tools honour
`max_uses` is correct.

**Suggested fix.** Split the message per call site, or reword it to say
which tool it is about.

---

## #8. The client's 140 KB system prompt, with the operator's name, is written to disk

**Severity: medium (security-hygiene).** 51 MB of the 109 MB log — and the
operator's own name in 718 records.

**Plain English.** The upstream **echoes the request's `instructions`** back in
its response body. The proxy dumps the whole body at DEBUG. So the client's
system prompt lands on disk in full. In these logs that prompt is the
permission-safety classifier's: 140,593 characters, beginning *"You are a
security monitor for autonomous AI coding agents"* and containing *"User
identity: `hwhite`"*. The same dump also captures the model's thinking
(575 KB), its text, and tool arguments carrying `C:\Users\hwhite\...` paths.

**Where.**

- `src/proxy.rs` — `parse_body()`:
  ```rust
  tracing::debug!(
      raw_body = %String::from_utf8_lossy(bytes),
      "raw upstream response (non-streaming)"
  );
  ```
- `src/tools/server_loop/stream.rs` — `log_sent_to_client()`, the other big
  dump.

**Evidence.**

```
raw upstream response (non-streaming)   390 records   51,159,723 B   46.8% of the log
server-tool stream: sent to client    194,510 records   52,747,691 B   48.3%
everything else                        16,978 records    5,227,444 B    4.8%

DEBUG  104,545,968 B   95.6% of all bytes
WARN     3,916,619 B    3.6%
INFO       853,047 B    0.8%
```

Within the 390 raw-body records, the echoed `instructions` account for the
bulk. The operator's name appears in 159 records on 12-02 and 559 on 12-04;
the security-monitor prompt in 98 and 237.

**Why it matters.** A 100 MB log file holding the operator's account name,
their file paths, their system prompt and the model's private reasoning is a
liability — it is the kind of file that gets attached to a bug report, synced
to a backup, or handed to someone debugging the proxy. The proxy's own
default is right (`log_to_disk` defaults to **false**, `src/config.rs`), but
the operator's gitignored `proxy.json` turns it on, and `src/main.rs` then
defaults the filter to `info,openai_to_anthropic_proxy=debug`, so enabling
`log_to_disk` alone brings the whole DEBUG volume with it.

Two mitigations, in order of value:

1. **Don't echo `instructions` in the raw-body dump** — one line at
   `src/proxy.rs`'s `parse_body()`. That alone removes ~92% of the raw-body
   dump *and* the identity leak with it.
2. **`RUST_LOG=info,openai_to_anthropic_proxy=warn`** keeps the INFO request
   summaries and all 3.9 MB of the WARN sanitisation diagnostics while
   dropping 95.6% of the bytes (109 MB → 4.8 MB). Worth putting in the
   operator's `proxy.json`.

Note that the prompt is forwarded upstream unchanged either way — that is the
proxy's job. The issue is only what is persisted locally.

---

## The SSE dump lines carry no request id either

**Status: fixed**, together with [#1](#1-the-server-tool-path-loses-the-request-id).

**Severity: low (observability).** 193,032 lines — 48.3% of the log by bytes.
See [#1](#1-the-server-tool-path-loses-the-request-id) for why they lost the
id and what it takes to fix them.

The `server-tool stream: sent to client` records are emitted from the response
body stream, which axum polls outside the handler future, so they had no
span to inherit. Only the 478 `message_start` frames carried an id. This was
**not** fixed by the spawn change alone: it is a different mechanism, and it
needed the span captured into the stream — which is now done, and is pinned
by `the_body_stream_logs_its_chunks_under_the_request_span`.

It also makes the log enormous — 105 MiB for 828 requests, ~129 KiB per
request, of which ~29 MiB is these dumps. That size is a separate question:
the dumps are still written, now with the request id attached.

---

## Observation A — a second workload shares the proxy

**Not a defect.** Worth knowing, because it reframes #3 and #4.

335 of the 828 requests are not Claude Code turns. They are a
**permission-safety classifier**: `inbound_model=claude-sonnet-5`,
`tools=0`, `stream=false`, `thinking=disabled`, a body that grows steadily
from 342 KB to 348 KB, and a visible answer of `<severity>N</severity>`.

Their reasoning summaries say so outright:

> "We need evaluate last action grep headings. Read-only. Allow low. Output
> only severity."

> "We need classify latest WebFetch read-only docs. No block. Need output
> only severity. likely 0."

> "We need evaluate final action git checkout -b feature... command. User
> explicitly requested start new branch based on dev."

This matters because **every single one of the 29 over-cap replies in #3 is a
classifier call** — that is, every case where the client's token budget was
exceeded was a permission-safety decision, the one place you least want a
surprise.

Its cost is dominated by its ~350 KB prompt: 16.5M input tokens over the two
days. Prompt caching is working (92% cache-hit), so that is inherent to the
workload rather than a proxy cost.

---

## Things that look like faults but are not

Recorded so they are not re-investigated. Each was checked against the code
and the logs.

- **The advisor is not stalling Claude Code.** 13 calls served, each paired
  with an id-matched `advisor_tool_result`. `server_tool_use` is a *server*
  answer, so Anthropic's "every `tool_use` needs a `tool_result`" rule does
  not apply to it. The hundreds of `echoed advisor server_tool_use` lines are
  Claude Code replaying its own prior turns: 939 lines from just **12
  distinct ids** on 12-02 and 157 lines from **1 id** on 12-04, with zero
  duplicated `(req, id)` pairs. Not a retry loop.
- **No duplicate `message_start`, and never two writers to one SSE body.**
  All 478 server-tool requests have exactly one. Guarded at
  `src/tools/server_loop/stream.rs` (`LoopEvent::Started(_) => {}`), at
  `src/stream.rs` (`mark_message_start_sent()`), and at `src/proxy.rs`
  (`whole_reply_events(...).split_off(1)`).
- **The round ~10,000 ms figures are the 10 s early-start deadline**, not a
  poll quantum. `START_AFTER = PING_INTERVAL = 10 s`. Modulo histograms over
  846 upstream timings are uniform (80 of 846 are multiples of 10, against
  84.6 expected). There is no polling loop in the measurement path: the only
  sleeps are the 429 back-off (never triggered — zero 429s in either log) and
  the ping cadence.
- **A retry cannot duplicate output.** The `reqwest_retry` lines are
  **web_fetch page fetches**, not model requests — the model upstream client
  has no retry middleware at all, and every model-path retry (the 429
  back-off, the parameter-strip retry, the `default_model` fallback, the
  corrective validation retry) happens before any body byte is written.
- **`elapsed_ms` on `← request finished` is time-to-response-start, not
  completion.** Documented at `src/proxy.rs`. It is true end-to-end only for
  the 350 buffered replies; for the 478 server-tool turns it is
  time-to-first-byte. The 68.7 s maximum is real client-visible latency, but
  68.658 s of it is the upstream — proxy overhead was 91 ms.
- **Citations are not being dropped.** `citations_found=0` is *correct*: these
  upstreams emit no `url_citation` annotations and no `web_search_call` items
  (zero of each in either log). The proxy-native search did deliver real URLs
  and titles to the client. The missing inline `citations` array on text
  blocks is already tracked as `ANTHROPIC_GAPS.md` G2.
- **Bot-challenge failures are surfaced properly.** The client receives
  `web_search_tool_result_error` blocks with `error_code: "unavailable"`,
  and the model is told to wait.
- **`max_uses` is honoured** by the proxy's own search, so CLAUDE.md's claim
  holds — see #7b for the misleading log line.
- **The `→ upstream` line reporting `stream=false`** for server-tool requests
  is known and acknowledged in the code (`src/tools/server_loop/run.rs`:
  *"The `→ upstream` line is written before the loop decides this"*).
- **`metadata.user_id` truncation is deliberate and documented**
  (`src/translate.rs`, `USER_ID_MAX_LEN`): the Responses API rejects a `user`
  over 64 characters, and the truncation preserves the session-UUID prefix so
  upstream rate-limit bucketing still separates sessions. Only nit: the
  warning fires on essentially every request.
- **The schema-sanitisation warnings** (extending `required`, stripping
  `propertyNames` / `format` / `pattern`, defaulting a missing `type` to
  `string`) are intended workarounds for the upstream's strict validator, and
  are documented in `sanitize_tool_schema`'s doc comment. The `required`
  extension is the exception — see #4.
  - `propertyNames`: fires for `AskUserQuestion`'s `properties.annotations` /
    `properties.answers`. The model never emitted either (0 of 3 calls), so
    nothing changed for the client.
  - `format` / `pattern`: no rejection, no corrective retry, no client-side
    error anywhere in 828 requests.
  - `defaulting type to string`: fires *exactly* on the requests that also
    carry `missing=["args"]` (227 of 227 on 12-02, 220 of 220 on 12-04, with
    no one-sided request) — it is one node, Claude Code's `Workflow` tool's
    `properties.args`, which has no `type`. **No `Workflow` call was ever
    made**, so the mismatch never materialised. The inversion path exists and
    is correctly gated (`repair.rs`'s rule 5 decodes JSON-in-string when the
    original schema accepts a non-string).
  - `repair` never ran on this traffic at all: **zero** `repair:` debug lines
    in either log. Its null-stripping rule needs a `null` (never present) and
    its violation rule needs a schema violation (invented-but-conforming
    values pass).
- **`metadata.user_id` truncation is lossy in a way that matters** — but it is
  already tracked. `ANTHROPIC_GAPS.md` **J5** records it: the client sends
  `{"device_id":"<64 hex>","account_uuid":"","session_id":"<uuid>"}`
  (~150 chars), so the 64-byte cut keeps `{"device_id":"` plus 50 characters
  of the **device id**, not the session id. Every session on the machine
  therefore sends the same upstream `user`, two accounts on one machine
  collide, and a stable device identifier reaches a third party.
  Two things that are *not* in J5:
  - The `USER_ID_MAX_LEN` doc comment in `src/translate.rs` is **wrong**: it
    says the value is `<session-uuid>_<account>_<workspace-path>` and that
    truncation preserves the leading session UUID. It preserves the device
    id.
  - Its argument against hashing — that hashing "would change that bucket on
    every build of the proxy" — is void: a SHA-256 of a stable id is
    deterministic. No hash crate is present in `Cargo.toml` or `Cargo.lock`,
    so the "e.g. SHA-256 hashing" the warning text offers is a suggestion, not
    an implemented alternative.
- **No real credentials in the logs.** A *first* pass at this claimed zero
  matches for `Bearer`, `Authorization` and `x-api-key`, which was wrong — the
  scan counted matching *lines* per file and the multi-line records hid most
  of them. Re-done properly, the counts are 101 `Authorization` and 100
  `Bearer` records on 12-02, and 237 of each on 12-04. **Every one is a
  documentation placeholder inside the echoed client system prompt**
  (`Bearer $(gcloud auth print-access-token)` ×98, `Bearer <key>` ×15,
  `{"x-api-key":"<key>"}` ×3; the `sk-` hits are the substrings
  `sk-notification`, `sk-statement` and `sk-tracking`). Value-shaped scans
  are all zero: `Bearer <12+ chars>`, `sk-<20+ chars>`, and
  `"x-api-key":"<not-a-placeholder>`. The proxy also cannot leak a header
  credential by construction — it replaces the client's auth
  (`src/proxy.rs`), forwards only `x-request-id` and `anthropic-version`, and
  logs only whitelisted response headers through a 120-character cap. The
  real exposure is the identity leak in #8, not the key.

---

## Also worth knowing

- **The `web search citation extraction` INFO line fires on essentially every
  response translation** (830 times across the two logs) and is always a
  no-op on these upstreams. It should be DEBUG, or gated on there being
  something to report.
- **The `count_tokens` estimate is a fallback**, because the upstream has no
  token-counting endpoint (404, once, then cached process-wide). It never
  feeds the `prompt is too long` message — that path reads only an upstream
  error body, and no upstream error occurred in either log. The estimator
  itself is sound: over 794 request/response pairs, `body_bytes/4` sits within
  5% of the upstream's own tokenizer count (median ratio 0.949, p10 0.889,
  p90 0.986), and it errs on the side of over-counting in 770 of them — the
  safe direction for a context-limit check. Any large divergence between the
  estimate and a request's real cost is therefore about *what* the count
  request carries, not about the divisor; the count request's body is not
  logged, so that cannot be settled from these logs.
- **One upstream call took 68.7 s** end-to-end (buffered, so the client
  really waited). `request_timeout` defaults to 600 s, so nothing caps it.
- **The advisor's transcript reached 1.25M characters** (~313K tokens) on one
  consultation and was trimmed to 1.17M by the size guard, which worked as
  designed.
- **The model reads files in windows, and one window overran the end of the
  file.** Of 136 `Read` calls, 76 carry an `offset` and **every one of them is
  greater than zero** (values 1 to 3,078; never 0) — so the model never takes
  the first 2,000 lines by default, it always asks for a specific window.
  Twenty of the 65 distinct files are first read mid-file. One window
  overruns: `ANTHROPIC_GAPS.md` at `offset 1344, limit 30` against a
  1,362-line file, so 12 of the 30 requested lines do not exist.
  **Causal link to the schema mutation is unproven** — the `offset` is one of
  the model's own choices, and the model omits `offset` and `limit` entirely
  in 482 of 566 calls. Worth knowing because it means the model's file
  reading is windowed rather than whole-file, which is a behaviour the
  upstream's token cost sees and the client does not.

---

## Working order

Suggested, cheapest-and-most-valuable first. Nothing here is committed; this
list is the plan.

1. ~~**#1** — one line, restores the request id on 58% of traffic.~~ **Done.**
2. **#5** — a few lines, makes upstream failures diagnosable.
3. **#8** — one line to stop echoing `instructions` into the log, plus a
   `RUST_LOG` line for the operator. Removes 92% of the raw-body dump and
   the identity leak with it.
4. ~~**#2** — one flag on the response side, drops the `thinking` block the
   client asked not to have.~~ **Done.**
5. **#3** — the response side of `max_tokens`, which #2 fed into: clamp
   `usage.output_tokens` to the client's cap and report
   `stop_reason: max_tokens` in that case. It changes what the client sees,
   so it wants a test of its own.
6. **#6**, **#7** — diagnostics and log wording.
7. **#4** — a doc-and-mechanism tidy-up, not a behaviour change. The
   behaviour is already correct; the code claims a fallback that the model
   never uses, and quietly depends on the upstream tolerating an omitted
   required key.
8. The citation-extraction log level, as cleanup. (The SSE dump span is
   done, together with #1.)
