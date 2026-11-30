# `server_loop` — the loop behind every proxy-served server tool

Anthropic's server-side tools (`web_search`, `web_fetch`, `advisor`) run
**inside the API**: the model calls one, the server satisfies the call, and the
model carries on, all in one request. The upstream this proxy talks to has no
such tools, so the proxy stands in for the server. This module is that
stand-in, written **once** for all of them.

A request may declare any mix of the tools, and the model can use all of them
in one turn.

## Contents

- [How a turn runs](#how-a-turn-runs)
- [What the client receives](#what-the-client-receives)
- [What the operator sees](#what-the-operator-sees)
- [The round limit](#the-round-limit)
- [Streaming](#streaming)
- [Failure handling](#failure-handling)
- [Adding or removing a tool](#adding-or-removing-a-tool)
- [Known limitations](#known-limitations)
- [Module map](#module-map)

## How a turn runs

```text
build_outbound   every tool that is enabled AND declared adds its internal
                 function tool; the request is forced to stream: false
                 (the loop turns streaming back on for a streaming client)
      │
      ▼
 ┌─▶ run the executor (the upstream model)         Attempt::execute
 │        │
 │        ├─ no call to any server tool ──────────▶ done
 │        │
 │        └─ calls, in the order the model made them
 │               ├─ each tool serves its own call   ServerTool::serve
 │               ├─ the client gets the result blocks
 │               ├─ its words, calls and outputs → its input
 │               └─ round complete
 └──────────────────────────────────────────────────┘
```

* **Internal tool names.** The model calls `proxy_web_search`, `web_fetch` and
  `advisor`. The names cannot collide, so all of them can be offered at once.
  (`web_search` is deliberately not called `web_search`: the translator treats
  that name as the upstream's built-in search.) The client never sees these
  calls; it sees `server_tool_use` and result blocks.
* **Every call in a response is served**, in order, not just the first.
* **Calls to different tools are independent.** A tool that has hit its own
  limit (the advisor's `max_uses`) stops being served, and the others carry on.

## What the client receives

One assistant message containing, in the order they happened: the model's
intermediate text, each tool's `server_tool_use` / result pair, any client
`tool_use` the model asked for, and the final answer.

* `stop_reason` is `end_turn`, or `tool_use` if a *client* tool is pending.
  A `refusal` or `max_tokens` from the last run outranks a pending tool, since
  the client must not run it. Both are read from the run as it happens, so a
  refusal or cut-short call counts even when the rendered output no longer
  shows it: a round served before a pause or a failed re-run, or one a
  streamed run's events showed and its terminal `output` omits. `pause_turn` is only sent
  when [enabled](#the-round-limit).
* `usage` is the SUM of every executor run in the turn (each run is billed
  upstream), plus what each tool adds:
  `server_tool_use.web_search_requests` / `web_fetch_requests` and, for the
  advisor, `iterations[]`.

## What the operator sees

Every served call becomes one row in the TUI's RECENT REQUESTS pane. The
client never sees the call itself — it sees a `server_tool_use` block — so
this is the only place it shows up:

```text
↳  web_fetch  |  https://example.com/docs  |  ok  |  1.24s  |  18.43k chars
```

| column | what it holds |
|---|---|
| tool | the client-facing tool name (`web_fetch`, `web_search`, `advisor`) |
| subject | what the call acted on: a URL, a query, a model |
| outcome | `ok`, `error`, `refused` or `partial` |
| elapsed | how long the call took |
| detail | the error code, or the size of what came back |

Every served call has one: a tool that has nothing much to say still says
what it did, so no call can go unseen.

## The round limit

A **round** is one executor run whose calls were served. Every round costs an
upstream call, so a request runs at most `server_tools.max_rounds` of them
(**10** by default, like Anthropic's own loop). `0` means no limit, as it does
for every other limit in `proxy.json` — and it is needed to make an unlimited
`advisor.max_uses` or `web_fetch` truly unlimited.

At the limit, one of two things happens, chosen by `server_tools.pause_turn`:

| `pause_turn` | at the limit |
|---|---|
| `false` (default) | The model's next call is **refused** and it is told the limit was reached. It gets one last run to answer with what it has. The client sees an ordinary finished turn. |
| `true` | The response is returned **as it stands** with `stop_reason: "pause_turn"` and no further upstream call is made, exactly as Anthropic's API does. The client resends the conversation to carry on. |

**Why `pause_turn` is off by default.** The Anthropic SDKs resume a paused
turn; **Claude Code does not**. (Checked by searching its binary: nothing in
its own turn loop reacts to `pause_turn`, so a paused turn would simply end,
with no answer.) Turn it on for clients that resume.

A pending client tool wins over the pause: the stop reason is `tool_use`,
since the client must run the tool, and sending its result resumes the turn.
The exceptions: a refused paused round gives `refusal`, and when a tool is
pending, a round cut off at `max_tokens` (or `completed` with a cut-short
client call) gives `max_tokens`. With none pending, a cut-off round still
pauses.

A resumed conversation (the paused assistant message as the last message) is
accepted; the earlier results are put back in front of the model.

## Streaming

A streaming client is sent each executor run **as it is generated**, so text
and reasoning appear token by token instead of after the whole turn:

```text
upstream answers ─▶ message_start (placeholder: model, empty, zero usage)
each run         ─▶ the run's events, translated live (text, thinking, client tool_use)
each served call ─▶ server_tool_use + result blocks
(quiet)          ─▶ ping every 10 s
last run done    ─▶ message_delta (the turn's usage), message_stop
```

* Every executor run is requested with `stream: true` and read through a
  *continuation* `StreamTranslator` ([`live`](live.rs)): no `message_start`, content
  indices that continue from the previous run, and calls to the loop's own tools
  dropped, so the client never sees `proxy_web_search` and friends as `tool_use`.
  The same events are collected into the run's response, which the loop
  inspects for calls to serve and replays into the next run. The terminal
  event's `output` is used when it has one, plus any call announced by
  `output_item.added` that it leaves out; otherwise the items are rebuilt from
  `output_item.added` / deltas / `output_item.done`.
* The loop is the single owner of the content numbering. The response mirrors
  it: every [`LoopEvent::Live`](run.rs) carries the index that follows its
  events.
* The stream starts as soon as the upstream has answered the first run with a
  success status, so an HTTP error there is still an ordinary error with its
  real status, which clients retry on. A failure after that is an SSE `error`
  event (or, on a later run, the work so far is returned, as before).
* However a run ends (a `response.failed`, a dropped connection, no terminal
  event, a client that went away), every block it opened is closed first.
  What was already streamed stays.
* An upstream that ignores `stream: true` and answers with JSON is still
  served: the whole response is sent when it arrives, as a buffered client's
  would be.
* A buffered client (`stream: false`) is unchanged: every run is fetched whole,
  and a reply streamed anyway is collected first.
* While a tool serves a call the loop also watches the client: blocks the tool
  sends early go out at once, and a client that has gone away cancels the call
  (a log line says so) instead of letting it run to the end for nobody.

The loop logs each step at `info`: `→ executor run` / `← executor run`
(per round), `→ serving server-tool call` / `← served server-tool call`
(with elapsed time and sizes), the early send, and a client disconnect. The
debug log also holds every SSE chunk sent to the client
(`server-tool stream: sent to client`), cut at 4,000 bytes. A turn that stops
between a tool finishing and the next `→ executor run` shows where.

## Failure handling

A tool never fails the client request. It turns its own failure into an error
result block for the client and error text for the model, and the turn goes on.

Only the executor can fail the request:

* **The first run fails:** an ordinary upstream error (HTTP status and body),
  after each tool has had a chance to scrub it (the advisor removes its beta
  and tool names, which would otherwise make Claude Code switch the feature
  off for the whole process).
* **A later run fails:** the work already done is returned, not an error. Each
  tool may add to it (`on_rerun_failure`); the advisor appends an
  `unavailable` pair if a consultation was pending.

## Adding or removing a tool

A tool is a struct implementing [`handler::ServerTool`](handler.rs):

| method | purpose |
|---|---|
| `executor_name` | the internal function name the model calls |
| `serve` | serve one call: the client's blocks and the model's output text |
| `serve_early` | *(optional)* serve a call for a streaming client, sending blocks that are final before the call is (`EarlyBlocks`); they must not be repeated in `Served::blocks`. Defaults to `serve` |
| `on_executor_response` | *(optional)* see every executor response (the advisor's `iterations[]`) |
| `exhausted` | *(optional)* it has refused a call: stop serving it, so a model that ignores the refusal cannot keep the turn alive |
| `on_rerun_failure` | *(optional)* close any half-finished pair when a later run fails |
| `contribute_usage` | *(optional)* add to the response's `usage` |
| `scrub_error` | *(optional)* clean a first-run error before the client sees it |

What `serve` returns also carries a one-line `summary` of the call (see
[What the operator sees](#what-the-operator-sees)). A new tool says what it
did in it; the loop writes the row and times the call.

To **add** one: write the module (a `prepare` that adds its function tool, an
`active` predicate, and the `ServerTool`), call its `prepare` in
`proxy::build_outbound`, and add an `if its::active(..)` line in
[`handlers`](mod.rs). Nothing else in the loop changes.

To **remove** one: delete its module and those two lines.

## Known limitations

* **No hidden validation retry for a streamed run.** A buffered run whose client
  tool call still violates the client's schema after repair gets one corrective
  re-send. A streamed run's bytes are already with the client, so it cannot.
  (Arguments are still repaired.)
* **Usage is the sum over every executor run**, not the last run's (the
  advisor's tokens are also broken out in `iterations[]`; compaction tokens
  are not recorded).
* **Internal calls use the model's own function-calling**, not Anthropic's
  server tools, so the model's behaviour (when it chooses to search, how it
  writes queries) is the upstream model's, not Claude's.

## Module map

| file | role |
|---|---|
| `mod.rs` | `handlers`: which tools serve this request |
| `handler.rs` | the `ServerTool` interface |
| `run.rs` | the loop, the round limit, the streaming sink |
| `live.rs` | one streamed executor run: forward its events, collect its response |
| `render.rs` | assembling the final message (`assemble`) and the streaming tail |
| `stream.rs` | the streaming response: task, channel, pings, SSE events |
| `summary.rs` | what the operator sees of one served call |
| `*/tests.rs` | unit tests, one file per module (enforced by `tests/project_layout.rs`) |
