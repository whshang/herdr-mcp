# `hm attach` contract inventory (H1-A0)

Status: contract inventory, documentation only. No code, no service mutation.

Scope: pin down **what the live local contract actually says** about attaching to a
Herdr Core terminal, so that the later `hm attach` slices build on verified fields
instead of invented ones. Every field in §3–§7 is traceable to a `hc schema` excerpt
quoted below it. Anything the schema does not state is written as
**not available**, never as a plausible guess.

Companion artifacts (not committed; kept with the task evidence):

- `hc schema` raw output — 74,508 bytes, `hc` 0.1.23.
- `hc attach --help` raw output.
- `hc connect` `hello` replies, plain and framed.

## 1. How this inventory was taken

```bash
hc --version                 # hc 0.1.23
hc schema       > schema.json
hc attach --help
printf '{"jsonrpc":"2.0","id":1,"method":"hello","params":{"generation":1}}\n' | hc connect
printf '{"jsonrpc":"2.0","id":1,"method":"hello","params":{"generation":1,"framed":true}}\n' | hc connect
```

The schema document declares itself as OpenRPC 1.3.2 for `herdr-core` 0.1.23 and
states the wire form in its own `info.description`:

> Terminal runtime for coding agents. JSON-RPC 2.0, one message per line on the hc
> socket (or framed after `hello`). Protocol generation 1. Errors carry a stable
> `data.kind`.

Three kinds of statement appear in this document and they are never mixed:

| Marker | Meaning |
| --- | --- |
| **Schema** | Quoted from `hc schema`. Authoritative for the Core contract. |
| **Code** | Cited from this repository with `file:line`, for herdr-mcp-side facts the Core schema cannot know. |
| **Proposal** | A design choice for `hm`. Not a Core field, never to be described as one. |

## 2. Core protocol generation and the framed negotiation

**Schema** — `info.description` pins the generation; `hello`'s result carries it:

> Protocol generation 1.

`hello` parameter (optional, default `false`):

> Switch this connection to framed mode after the reply. — `hello.params.framed`

`HelloResult` required fields: `generation` (`uint32`, minimum 0), `version`
(string), `core` (`CoreInfo`), `framed` (boolean), `methods` (string array),
`features` (string array).

`hello` declares exactly one error, and it is a generation error:

> `code: -32000`, `data.kind: "unsupported_generation"`

**Code** — this repository pins the same number rather than negotiating it
dynamically, `crates/herdr-mcp/src/runtime_adapter.rs:27`:

```rust
pub const HERDR_CORE_PROTOCOL_GENERATION: u32 = 1;
```

**Code** — the existing Core client in this repository always negotiates
`framed: false` and *refuses* a framed peer instead of parsing framed bytes as
lines (`crates/herdr-mcp/src/runtime_adapter.rs:1031-1042`, error
`herdr_core_framed_unsupported` / `framed_unsupported`). An attach implementation
must therefore open its own framed connection; it cannot reuse the current
line-delimited adapter session.

Consequence for `hm`: `terminal.attach` is only meaningful on a connection whose
`hello` was sent with `framed: true`, because the method itself requires it (a
plain connection is refused with `needs_framed`, §7).

## 3. `terminal.attach` — request contract

**Schema** — full method description:

> Open a raw stream to a live terminal on this framed connection (see `hello` with
> `framed`). Loss ends the stream even when kept; reattach after the restarted event.

**Schema** — `paramStructure: "by-name"`. Parameters, in schema order:

| Param | Required | Schema type | Description (verbatim) |
| --- | --- | --- | --- |
| `caller` | no | `string \| null`, default `null` | Who is calling (`HC_TERMINAL_ID` inside a terminal): never itself. |
| `cols` | **yes** | `integer`, `uint16`, 0…65535 | The viewer's size in cells. |
| `display` | no | `Display`, default `{bg: null, cell: null, cursor: null, fg: null}` | The viewer's own colors and cell size, used to answer display queries. |
| `history` | no | `integer`, `uint`, min 0, default `0` | Scrollback lines to show first (main screen only). |
| `observe` | no | `boolean`, default `false` | Watch only: never type or resize. |
| `resize_notifications` | no | `boolean`, default `false` | Observer understands core-to-viewer RESIZE before replacement paints. |
| `resumed` | no | `boolean`, default `false` | Back after a dropped line: sets the size only once active again. |
| `rows` | **yes** | `integer`, `uint16`, 0…65535 | *(no description in schema)* |
| `terminal` | **yes** | `string` | The terminal: `t7`, a name, or `machine/t7`. |

Two of these deserve emphasis because later slices depend on their exact wording:

- `observe` is the only documented observer switch, and it forecloses **both**
  typing and resizing: “never type or resize”.
- `resumed` is explicitly a **size** statement (“sets the size only once active
  again”), not a byte-position statement. The schema has no output cursor and no
  resume token. See §8.

`Display` (`components.schemas.Display`, all four properties optional and nullable):

| Field | Type | Description (verbatim) |
| --- | --- | --- |
| `bg` | `string \| null` | Default background as `#rrggbb`. |
| `cell` | `[uint32, uint32] \| null` (exactly 2 items) | Cell size in pixels: `[width, height]`. |
| `cursor` | `string \| null` | Cursor color as `#rrggbb`. |
| `fg` | `string \| null` | Default foreground as `#rrggbb`. |

## 4. `AttachResult` — response contract

**Schema** — `components.schemas.AttachResult`, `type: object`, required
`["channel", "terminal", "resize_notifications", "automatic_input"]`:

| Field | Type | Required | Description (verbatim) |
| --- | --- | --- | --- |
| `channel` | `integer`, `uint32`, min 0 | **yes** | Stream channel: first paint, then live bytes. Send keys as DATA on it; RESIZE, FOCUS, FACTS, CREDIT and CLOSE frames control it. |
| `terminal` | `Terminal` | **yes** | *(no description on the field; the ref carries the full terminal facts, §5)* |
| `resize_notifications` | `boolean` | **yes** | True only when the entire path sends RESIZE before replacement paints. False or absent means the observer must track size changes separately. |
| `automatic_input` | `boolean` | **yes** | The entire attach path accepts AUTOMATIC_INPUT (kind 6). Absent means use DATA. |

Note the asymmetry the schema itself draws: `channel` is a **stream channel
number**, and the first bytes on it are a paint, not a reply. There is no
per-frame schema object to validate against — see §6.

## 5. `Terminal` facts relevant to an attach session

**Schema** — `Terminal` required fields: `address`, `labels`, `argv`, `cwd`,
`state`, `created_ms`, `screen`, `cols`, `rows`. Fields an attach client must read
before and after connecting:

| Field | Type | Description (verbatim) |
| --- | --- | --- |
| `address` | `string` | `` `t7`: this terminal forever on this core. `` |
| `created_ms` | `integer`, `uint64` | *(no description)* — the object-generation component used by this repository, §7 |
| `state` | `string` | "live" or "finished". |
| `screen` | `string` | "exact", or "inexact" after a core crash (older history may be missing). |
| `cols` / `rows` | `integer`, `uint16`, 0…65535 | *(no description)* — the **server's** current size, not the viewer's request |
| `foreground` | `Foreground \| null` | What runs in it right now and where (null once it has finished). |
| `exit_code` | `integer \| null` (int32) | *(no description)* |
| `reason` | `string \| null` | Why its program ended or is pending (`spawn_pending`…): exited, killed, server_stop, host_shutdown, signaled, holder_lost, stopped_by_restart. |

`screen: "inexact"` is the only place the schema admits that a paint can be lossy;
it is a property of the terminal, not of the attach request.

## 6. Frame kinds — exactly what the schema names

The Core schema names frame **kinds** only inside two `AttachResult` descriptions.
It does not publish a frame header, a kind enum with numbers, a payload encoding,
or a per-kind schema.

**Schema** — kinds named, with the sentence that names them:

| Kind | What the schema says it does | Direction |
| --- | --- | --- |
| `DATA` | “Send keys as DATA on it”; `automatic_input`: “Absent means use DATA.” | client → Core |
| `RESIZE` | “RESIZE, FOCUS, FACTS, CREDIT and CLOSE frames control it”; `resize_notifications`: “sends RESIZE before replacement paints”; param `resize_notifications`: “core-to-viewer RESIZE” | both directions (the one direction the schema states explicitly is core → viewer) |
| `FOCUS` | “RESIZE, FOCUS, FACTS, CREDIT and CLOSE frames control it.” | not stated |
| `FACTS` | same sentence | not stated (name suggests terminal facts) |
| `CREDIT` | same sentence | not stated |
| `CLOSE` | same sentence | not stated |
| `AUTOMATIC_INPUT` | “The entire attach path accepts AUTOMATIC_INPUT (kind 6).” | client → Core (“accepts” is the path's word) |

**Not available** in the schema, and therefore not to be assumed:

- Frame kind numbers other than `AUTOMATIC_INPUT = kind 6`.
- The framing header layout (length prefix, kind byte position, flags, checksum).
- `DATA` payload semantics: whether bytes are raw keys, bracketed paste, or
  mode-encoded key sequences. `hc attach --help` says only “Put this terminal on a
  core terminal”, and `terminal.keys` (§9) is a *different* method with a *named
  key vocabulary*, so the two are not interchangeable.
- Whether `FACTS` payload is a full `Terminal`, a delta, or something else. The
  schema does not even state which direction each control kind travels (the only
  direction it names is “core-to-viewer RESIZE”).
- Credit units, initial credit, and whether credit is per-frame or per-byte.
- `CLOSE` payload: whether it carries a reason, and the reason vocabulary (the
  `restarted` event is mentioned in the method description, but the event schema
  and its payload are not part of this method's contract).
- Maximum frame size, maximum `history`, and any input rate limit. The schema
  constrains only `history ≥ 0` and `rows`/`cols ≤ 65535.

`hc attach --help` (verbatim), which adds only CLI defaults:

```
Put this terminal on a core terminal (detach: ctrl+\)

Usage: hc attach [OPTIONS] [TERMINAL]

Arguments:
  [TERMINAL]  The terminal: `t7`, a name, or `machine/t7`

Options:
      --json               JSON output even in a terminal
      --observe            Watch only: never type or resize
      --history <HISTORY>  Scrollback lines to show first (main screen only) [default: 0]
  -h, --help               Print help
```

So the CLI exposes two of the nine request params (`observe`, `history`) plus the
target; `display`, `resumed`, `resize_notifications`, `rows`, `cols` and `caller`
are decided by the client, not by flags.

## 7. Error kinds on `terminal.attach`

**Schema** — the method declares exactly five errors, all `code: -32000`:

| `data.kind` | Message | Raised when (per description context) |
| --- | --- | --- |
| `not_found` | `not_found` | target unresolvable |
| `machine_unknown` | `machine_unknown` | `machine/t7` names a machine this Core does not know |
| `finished` | `finished` | terminal is no longer live (`state != "live"`) |
| `unavailable` | `unavailable` | terminal cannot be streamed right now |
| `needs_framed` | `needs_framed` | connection is not in framed mode |

`needs_framed` is not attach-specific: the same kind is declared by
`terminal.put_begin`, `terminal.put_chunk`, `terminal.put_finish` and
`terminal.put_abort`. It is the generic “this connection cannot carry a channel”
refusal.

Every kind is a *refusal*, never a partial success. In particular `unavailable`
and `finished` mean the stream was not opened, so no input was delivered.

**Proposal (hm-side only, not Core kinds)** — the design draft wants
`attach_writer_busy` (second writer) and `resume_unavailable` (expired cursor).
Neither exists in the Core schema. If `hm` returns them, they are `hm`-generated
verdicts about *its own* lease/state, and the document that introduces them must
label them as such. A Core refusal must keep its Core `kind` and must not be
rewritten into a new name.

**Code** — the existing `CoreError` type already carries a delivery verdict
alongside a code, `crates/herdr-mcp/src/core_terminal.rs:108-146`, and the
precedent for “Core does not advertise this method” is
`crates/herdr-mcp/src/core_terminal.rs:1839-1850`:

```rust
Err(CoreError::new(
    "runtime_capability_unsupported",
    format!("herdr-core hello did not advertise '{method}'"),
))
```

## 8. Observation without attach, and why `events.seq` is not a cursor

Three read-only paths exist in the same schema and are **not** substitutes for a
stream, but are what a degraded `hm` must fall back to:

- `terminal.read` — “The screen plus `lines` of history as text, live or finished.”
  Returns `ReadResult` with required `text`, `complete`, `how`
  (`"screen"`, `"history"`, or `"stitched"`), optional `why`
  (`"working"`, `"blocked"`, `"error"`). `complete: false` means “part of what was
  asked for may be missing” — the only explicit lossiness flag in the read path.
- `terminal.get` — “One terminal's facts, live or finished.” → `Terminal`.
- `events.subscribe` — “Snapshot of matching terminals, then every matching fact
  change in order (created, lost, restarted, keep, finished, removed, status, turn,
  title, labels, size, doc) as `event` notifications, `heartbeat` every 15 s, and
  `missed` + fresh snapshot for a subscriber that fell behind.”

`SubscribeResult` has a `seq` (`uint64`) and a `channel` (`uint32 | null`):

> `seq`: Events after this sequence follow. After a `missed` snapshot, ignore
> events whose seq is not above the snapshot's.

> `channel`: Framed mode: the channel events arrive on (JSON lines, with credit).
> Plain mode: none; this connection now carries only notifications.

**This `seq` is an event-sequence, not a terminal output cursor.** It counts fact
changes (status/title/size/…), not PTY bytes, and it says nothing about screen
paint continuity. Using it to dedupe terminal output would be a whole invented
mechanism. The attach contract in the schema has **no** output sequence number,
**no** resume token, and **no** retention window; therefore `hm` recovery is
replacement paint plus an honest gap notice (§10.4), never byte-exact resumption.

## 9. What the runtime exposes today

**Code** — the repository's Core client lists `terminal.*` capabilities produced
from live `hello.methods`; `terminal.attach` is present in the live `hello` reply
(observed: `methods` contains `terminal.attach`, and `features` contains
`framed`, `attach`, `resize_notifications`, `automatic_input`), but **no code
path calls it**. `crates/herdr-mcp/src/core_terminal.rs` handles
`terminal.run/get/list/read/send/keys` only; a repository-wide grep for
`terminal.attach` under `crates/` matches only the two refusal tests below and an
unrelated Rex mock verb string (`crates/herdr-mcp/src/rex_terminal/mock.rs:762`).

**Code** — the runtime's terminal namespace refuses attach outright today,
`crates/herdr-mcp/src/terminal_router.rs:1104-1125` (`terminal_write_refusal`)
returns `code: "write_refused"`, `delivery_state: "not_delivered"`,
`retryable: false`, with the message naming “input, resize, attach-mutation, data
channels, CLI capture” as out of contract. The refusal set includes
`herdr_mcp.terminal.attach` and `herdr_mcp.terminal.resize` explicitly
(`crates/herdr-mcp/src/terminal_router.rs:4763-4778`,
`crates/herdr-mcp/src/mcp.rs:30977-30995`).

**Code** — write verbs that *are* open require a durable creation receipt
matching `(core_id, address, created_ms)`; labels are never consulted
(`crates/herdr-mcp/src/core_terminal.rs:1506-1529`). Identity layers above them
(`crates/herdr-mcp/src/core_terminal.rs:31-41`):
`endpoint_identity = core.id`; `endpoint_generation = unix:<pid>:<dev>:<ino>:<core_id>`
(a listener fingerprint — **not** the hello `generation`, which is the protocol
generation); `object_generation = <core_id>:<address>:<created_ms>`; `terminal_ref`
= `core_ref_v1|core|<core_id>|<endpoint_generation>|<address>|<created_ms>`.

So: `hm attach` has to be built, not wired to an existing method, and the only
existing attach-shaped symbol in the runtime is a refusal.

**One trap to keep separate:** the `terminal` parameter accepts `machine/t7`, so
Core-level attach to another Core is expressible. In `hc` that path travels over
`hc machine` (SSH, `hc machine add|ls|login|…` in `hc --help`), i.e. it is a
Core-to-Core connection that Herdr Core already authenticated — **not** the
herdr-mcp Edge or tailnet route. Accepting the address form in `hm` must not be
read as evidence that an `hm`-side Edge/tailnet attach transport exists; §11 is
that open work.

## 10. The `hm`-side contract this inventory pins

Everything in this section is a **decision already taken** (owner + main-agent
gates, 2026-12-06) mapped onto the verified Core fields of §3–§8. Where a rule
needs a field the Core schema does not have, it says so.

### 10.1 Single writer, many observers

- Non-`observe` attach takes **one** writer lease per live terminal. Every other
  concurrent attach must be `observe: true`. This is an `hm` coordination rule;
  the Core schema has no writer concept — `observe` is per-connection and the
  schema does not say what happens when two non-observer connections attach.
- An observer never sends `DATA`, `RESIZE`, or `FOCUS`. `observe: true` already
  means “never type or resize” (schema), so an observer frame attempt is an `hm`
  bug, caught locally before any socket write.
- Lease binding fields available from the schema: caller-supplied stream id,
  `Terminal.address`, `Terminal.created_ms`, plus `hm`'s own start/idle clock.
  No lease, no writer. The stream id and the clock are **hm-local** — the Core
  schema has no stream id, no lease, and no idle deadline to bind them to.
- A `resize_notifications: true` client must handle core-to-viewer `RESIZE`
  arriving **before** a replacement paint; a `false`/absent value means “the
  observer must track size changes separately” (schema). `hm` requests `true` and
  falls back to polling `Terminal.cols/rows` via `terminal.get` if the returned
  `AttachResult.resize_notifications` is `false`.

### 10.2 Receipt-only write

Interactive input is a mutation. The gate order is fixed and must run before any
`DATA` byte is written:

1. Resolve exactly one device + terminal (no fallback, no re-route).
2. Re-fetch `terminal.get`: `state == "live"`, plus current `created_ms` and
   endpoint generation (`terminal_ref`, §9).
3. Backend admission and caller permission.
4. **Durable creation receipt** matching `(core_id, address, created_ms)`.
   Labels, workspace labels, hostname, a readable screen, or a bare `w1:p1` never
   authorize writing.
5. Existing write gates (busy agent, readonly, protected path, capability).
6. Writer lease.
7. `terminal.attach` admission on a framed connection.

A terminal the runtime did not create is **observe-only** in phase one. Because
the Core schema gives `terminal.attach` no “why refused” detail beyond five kinds
(§7), `hm` must produce its own pre-flight refusal *before* opening the stream and
mark it `not_delivered` — the same shape as today's `write_refused`
(`delivery_state: "not_delivered"`, `retryable: false`).

### 10.3 Detach is not interrupt

- `ctrl+\` sends a client `CLOSE` and ends the local stream. It must not call
  `terminal.interrupt` (`“Press the stop key (esc if it reports status, else
  ctrl+c), then report what was observed. Never escalates.”`) nor
  `terminal.kill` (`“End the program: hangup, then terminate, then kill.”`). Both
  exist in the schema and both are strictly separate user actions.
- `hm attach` exit status reports the *stream* outcome only. `Terminal.exit_code`
  and `Terminal.reason` describe the remote program and must never be presented as
  the local CLI's exit code.
- EOF, terminal window close, remote `CLOSE`, `finished`, `unavailable`,
  `machine_unknown`, and transport error all run the same cleanup: stop stdin,
  release the writer lease, close the channel, keep the remote terminal.

### 10.4 Resume = replacement paint + gap notice; no keystroke replay

- On reconnect: re-`terminal.get`, confirm same `core_id` + `address` +
  `created_ms` and `state == "live"`, re-attach with `resumed: true` and a bounded
  `history`, then send the current local size. Per the schema, `resumed` only
  defers the size application (“sets the size only once active again”) — it
  guarantees **no** output continuity.
- The CLI must therefore print an explicit continuity line such as
  `output continuity: not guaranteed` and must not claim a lossless resume.
  `Terminal.screen: "inexact"` (possible loss after a Core crash) must be surfaced
  too, not hidden.
- Input already written but unacknowledged is `delivery unknown`. **No replay, no
  merge, no `terminal.send`/`terminal.keys` re-issue** — especially for `Enter`,
  `Ctrl-C`, `Ctrl-D`, `Ctrl-\`, or bytes that may contain secrets.
- A true output cursor would require new Core contract surface (server output
  sequence, resume token, retention window). That is a **separate decision gate**;
  §8 records why `events.seq` and local stdout offsets cannot stand in for it.

### 10.5 Cross-device: tailnet direct lifetime and credit

Phase-one transport is verified tailnet direct **and** Edge with a new versioned
stream capability (§11). The tailnet numbers an attach stream must own, cited from
code because the Core schema has no transport notion:

| Constant | Value | Where | Applies to attach? |
| --- | --- | --- | --- |
| `TAILNET_HEADER_TIMEOUT` | 2 s | `crates/herdr-mcp/src/mcp_http/tailnet.rs:53` | handshake only |
| `TAILNET_MAX_CONN_LIFETIME` | 60 s | `…/tailnet.rs:54` | **no** — an interactive PTY needs its own idle/max lifetime |
| `TAILNET_WHOIS_REVERIFY_AGE_MS` | 30 000 ms | `…/tailnet.rs:55` | reuse the recheck *policy*, but keep rechecking for the whole stream |
| `TAILNET_WAIT_CLAMP_MS` | 20 000 ms | `…/tailnet.rs:56` | **no** — a request wait clamp is not an output timeout |
| `MAX_TAILNET_CONCURRENT_CONNS` | 32 | `…/tailnet.rs:51` | shared budget, must be re-checked |
| `MAX_TAILNET_INFLIGHT_REQUESTS` | 16 | `…/tailnet.rs:52` | request-shaped, not applicable |

The listing above documents why the ordinary MCP limits cannot be handed to a PTY
stream; the attach-specific idle timeout, maximum lifetime, credit window, frame
caps and input rate limits are **proposals** to be fixed in the transport slice
(H1-A3/A4) and must not be written here as if measured.

Same admission, identity/generation fence, uncertain-delivery and cleanup rules
apply on direct and on Edge. Direct does not lower them, and Edge does not skip
them because the Link is already authenticated.

### 10.6 Audit without payloads

Record per event: start, lease acquire/release, resize accepted/refused, input
frame accepted/refused, disconnect, resume attempt, close. Fields: caller,
device, transport, `terminal_ref`, object generation, endpoint generation, stream
id, frame counts, bytes, reason, delivery state. Never: keyboard payload, screen
content, or secrets. `Display` colors (`#rrggbb`) are view metadata and are not
needed in audit.

## 11. Edge `attach_stream_v1` — TBD (open questions only)

The Link wire is today request/response: `LINK_SUBPROTOCOL = "herdr-link.v1"`
(`crates/herdr-mcp/src/link/request_core.rs:15`) with relay capabilities
`relay.request`, `relay.cancel`, `relay.heartbeat`, `relay.status`
(`…/request_core.rs:26-32`). It carries no byte stream, no credit, and no resize.

Decision taken: Edge attach is **in phase one**, as a **new versioned stream
capability**; bytes are never packed into Relay v1 tool requests. No field of
`attach_stream_v1` is specified yet, and this document deliberately invents none.

Open questions that must be answered before any code:

1. **Frame envelope.** What are the version field, stream id, monotonic sequence,
   direction, frame kind, payload length, object generation, endpoint generation
   and checksum? Which of these mirror the Core channel (§6) and which are
   transport-local?
2. **Credit and backpressure.** Does Edge credit compose with Core `CREDIT` (§6)
   as one end-to-end window, or as two windows? Which side pauses the PTY read?
3. **Session ownership.** Does Edge identify the stream by device + `terminal_ref`
   + object generation, or by a Link-side stream handle? How is a second writer
   refused — Edge-side, runtime-side, or both?
4. **Lifetime.** Idle timeout, maximum lifetime, and continuous identity/revocation
   recheck inside a long-lived WSS; what happens when the Durable Object is
   evicted mid-stream?
5. **Revocation.** What is the maximum time between a device revoke and an open
   attach stream being closed, and who enforces it?
6. **Cloudflare limits.** Which plan limits (message size, duration, CPU) bound a
   long-lived bidirectional stream, and what is the documented behaviour at the
   limit?
7. **Audit.** Which fields does Edge store, where, for how long, and how is the
   never-store-payload rule (§10.6) verified rather than asserted?
8. **Refusal contract.** Until the capability is projected, attach must return
   `runtime_capability_unsupported` — confirm that name against the existing
   capability-refusal precedent (§7) rather than inventing a new code.
9. **Rollback.** How is the capability withdrawn without breaking peers that
   already negotiated it?

Until these are answered and implemented, cross-device `hm attach` must report the
Edge route as unavailable. It must not fall back to `terminal.send` loops, another
device, a TUI attach, tmux, or Rex.

## 12. Explicit "not available" list

Kept as a checklist so no later slice quietly assumes these exist:

- Output sequence number / output cursor / resume token / retention window.
- Any guarantee of lossless reattach (`resumed` is a size statement only).
- Frame kind numbers except `AUTOMATIC_INPUT = 6`.
- Frame header layout, checksums, per-kind payload schemas, maximum frame size.
- `DATA` encoding (raw keys vs mode-encoded sequences vs bracketed paste).
- Credit units, initial credit, credit replenishment rule.
- `CLOSE` reason vocabulary.
- Core-side writer-lease concept, observer limits, or `attach_writer_busy`.
- Core-side attach audit fields.
- Any Edge `attach_stream_v1` field (§11).
- Any runtime tool that performs attach today — the namespace refuses it (§9).
