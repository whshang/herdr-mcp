# Native Messaging control channel — reuse, capability handshake and delivery semantics

Contributor SSOT for the browser-extension ↔ `herdr-mcp extension-host` transport. It records
what the reused control port guarantees, how a new extension stays compatible with an old host
(and the other way round), and what a caller must do when a control request ends without a
result. Runtime/extension release boundaries live in [`../release-model.md`](../release-model.md).

## Topology

| Channel | Lifetime | Payload |
| --- | --- | --- |
| Control port (`chrome.runtime.connectNative`) | One port per service-worker lifetime, closed after 30 s idle | Ordinary local requests (`request`, `request_batch`, `artifact_capture`, `identity`) |
| Push stream (`/push/events`) | One long-lived port while the stream is open | Server-sent events, never shares a port with control requests |

One host process serves a whole control connection: it reads framed messages until the browser
closes the connection instead of exiting after the first message. Responses carry the request's
`request_id` envelope field, so concurrent replies may arrive out of order; the extension matches
them by id and never matches by arrival order unless the host is a legacy one-shot host and
exactly one request is in flight.

Bounds: at most 32 control requests in flight per host process (`native_host_busy` above that),
a 30 s idle timer before the extension closes the port, and per-request timeouts clamped to
1–60 s.

## Capability handshake

`artifact_capture` is the only control message with a strict top-level field allowlist (it rejects
unknown fields so a token, cookie or download URL cannot cross the boundary). A host that predates
the control channel therefore rejects a `request_id` envelope field on it with
`artifact_capture_unknown_field`.

A new extension asks once per service-worker lifetime, with `{"type": "native_host_capabilities"}`
and **no** `request_id`, and caches the answer:

| Probe answer | Meaning | Extension behavior |
| --- | --- | --- |
| `{"ok": true, "capabilities": {"artifact_capture_request_id": true, …}}` | New host | Artifact capture travels on the reused control port with a `request_id` |
| any error frame (`unsupported_message`) | Old host | Artifact capture uses the legacy `sendNativeMessage` call with no `request_id`, and the negative answer is cached |
| capabilities frame without `artifact_capture_request_id` | Host that has the type but not the field | Same as an old host |
| no answer within the bounded probe timeout, a disconnect, or a thrown `connectNative` | No answer, not a verdict | This call falls back to the legacy single-shot call, but **nothing is cached**: the next capture probes again, so a cold host that outlived one probe budget is not pinned to the slow path for the rest of the service-worker lifetime |

Compatibility is decided by the advertised capability, never by a version comparison, and the
probe carries no extension or user state.

| Extension | Host | Result |
| --- | --- | --- |
| new | new | Reuse + correlated `request_id` everywhere, including `artifact_capture` |
| new | old | One in-flight request at a time; `artifact_capture` falls back to the legacy single-shot call |
| old | new | `request_id` is optional for the host, so legacy messages keep working; the host still serializes one request per connection |

## Delivery semantics

A caller must be able to tell "the mutation definitely did not run" from "the host may have run
it". The extension classifies each control request by whether it can mutate state:
`artifact_capture`, `request_batch`, and `request` methods other than `GET`/`HEAD`.

| Situation | Error code | `delivery_state` | Retry |
| --- | --- | --- | --- |
| Control port disconnected or timed out while a **mutating** request was in flight | `native-host-delivery-unknown` | `unknown` | Not safe. Report uncertainty; inspect the target (state, spool, artifact cache) before re-issuing |
| The same for a **read** request | `native-host-empty-response` / `native-host-timeout` | — | Safe |
| Host saw the browser close before it started a mutating forward | `native_host_eof_before_forward` (best effort: the port is usually already gone by then) | `not_started` | Safe |
| Host refused before forwarding for any other pre-admission reason (`native_host_busy`, `extension_origin_not_allowed`, …) | that code | — | Safe unless the code says otherwise |

Host side: after stdin reaches EOF the host stops starting forwards for control requests that have
not begun yet (the refusal above), but a forward that has already started is allowed to finish so a
half-executed mutation is not abandoned in an unknown state. Its result is unreachable to the
browser, which is exactly why the browser reports that class as `native-host-delivery-unknown`
instead of a definite failure.

Caller rule: **never blind-retry `native-host-delivery-unknown`.** Re-read state first, or surface
the uncertainty to the user. Reads, `not_started` refusals and pre-admission refusals may be
retried with the same idempotency key they would use for any other transient transport failure.
