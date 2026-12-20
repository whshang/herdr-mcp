# WebChat / ChatGPT browser control

Use this when the task involves a **web conversation**: create a new ChatGPT/WebChat chat, continue in another conversation, dispatch to a Web AI, resume a browser conversation, hand off the current task, or check whether a session is still alive.

Web AI is not the only caller of Herdr's browser control plane. A local coding agent uses the same plane through the `herdr-mcp` CLI. Never replace it with Playwright, Selenium, AppleScript, DOM injection, or a second browser automation stack: those paths cannot preserve identity, idempotency, or delivery evidence.

Full manual: `docs/i18n/en/local-agent-webchat-control.md` (zh-CN and ja variants beside it).

## Capability discovery first

```sh
herdr-mcp webchat endpoints --limit 5
herdr-mcp webchat resources [--endpoint-ref REF] [--provider chatgpt] [--kind account|space|session] [--parent-ref REF] [--limit N]
herdr-mcp webchat inspect RESOURCE_REF
```

- Registered endpoints report `consent.webchat_control: true`; there is no local WebChat Control toggle. Actual mutation availability still intersects the exact caller grant, account binding, provider capability, and current observation generation.
- Hierarchy is account → `space` (ChatGPT Project) → `session` (conversation); `parent_ref` gives the edge.
- `resource_ref`, `endpoint_ref`, and `observation_generation` are the only valid identities. Never synthesize, transform, or guess a ref, and never reuse one from another machine or Project.
- Pass the observed generation as `--expected-generation`.
- `herdr-mcp webchat resources` reports `actuation_evaluated: false` / `actuation_reason: not_evaluated_by_list`; a list result is not a consent or health signal. The `actuation_available` value from `inspect` describes that inspect call, not a mutation preflight.

## Workflows

Find an existing session:

```sh
herdr-mcp webchat resources --kind space
herdr-mcp webchat resources --kind session --parent-ref SPACE_REF
herdr-mcp webchat inspect SESSION_REF
```

Create a conversation inside an existing Project:

```sh
herdr-mcp webchat create \
  --endpoint-ref ENDPOINT_REF --provider chatgpt --account-ref ACCOUNT_REF \
  --space-ref SPACE_REF --display-label LABEL --message MESSAGE \
  --expected-generation N --idempotency-key KEY [--work-chain-id WORK_CHAIN_ID]
```

To make a WebChat child actually eligible to use the **provider-owned** Herdr App,
pass `--required-app herdr` to `herdr-mcp webchat create` (`webchat send` / `browser_dispatch.submit` does **not** support `--required-app` and rejects non-empty `required_apps` with `code: "unsupported"`).
The value is a provider App keyword, not Markdown text or a fabricated App pill.
The Extension resolves candidates only inside the popup its own composer owns
(`aria-controls` / `aria-owns`), requires an exact provider `data-keyword`
identity, and stops delivery when that popup or a unique candidate is missing.
The Runtime must not classify a required-App message as `applied` unless
`required_apps_readback` matches exactly, and that readback now comes from the
**accepted provider user message itself** (the same message as
`accepted_user_message_ref` and its text digest), not from the pre-submit
composer. A plain-text `@herdr` is never an App identity: only a provider-owned
inline mention with a non-empty `app-mention-path` counts, and late create
acceptance re-checks that identity from the same provider message. Expect `uncertain`
when the accepted message cannot prove the requested App. This is **App identity
evidence only**: confirm a real tool call and result inside the child before
claiming execution.
With `uncertain`, read back first; never resend with a new idempotency key.

ChatGPT submission is **single-shot per wake**: one dispatch primitive is
attempted, and an unconfirmed acknowledgement stays `uncertain` for every path
(handoff, queue, recovery, generic wake, and the MCP `dispatch.submit` /
`session.create` actuation). It is never re-sent, because a second Send click or
Enter can create a duplicate provider user message.

Dispatch and observe:

```sh
herdr-mcp webchat send --session-ref SESSION_REF --message MESSAGE \
  --expected-generation N --idempotency-key KEY [--work-chain-id WORK_CHAIN_ID]
herdr-mcp webchat dispatch-status DISPATCH_ID
herdr-mcp webchat dispatch-status --work-chain-id WORK_CHAIN_ID
herdr-mcp webchat stop DISPATCH_ID [--expected-generation N] [--idempotency-key KEY]
```

- When `dispatch-status` observes a settled dispatch within caller scope, `dispatch.result.answer` returns `{text, truncated, bytes, assistant_message_ref, evidence_id}`, where `bytes` is the full original assistant text byte length and `text` is the bounded UTF-8 prefix (64 KiB projection cap from a Work Memory turn stored up to 256 KiB). Non-local callers require a matching provider-scope grant and matching caller authorization when `authorization_principal_ref` is recorded (missing caller authorization is denied); the trusted local loopback/IPC CLI path is allowed and resolves the session grant locally. When no answer can be projected, `dispatch.result.answer_unavailable` reports a reason in two groups — fixable: `caller_grant_missing`; not fixable: `scope_unavailable`, `no_turn`, `store_error`. Unsettled or `uncertain` dispatches never return partial text or `answer`.
- `webchat stop` wraps `herdr_mcp.browser_dispatch.stop` and reports `stop_outcome` (`stopped`, `stop_requested`, `already_settled`, `not_stopped`) from real extension stop evidence (`generation_stopped` / `rejected`), except `already_settled`, which comes from the dispatch's durable settled state. Already-settled dispatches keep their terminal settled state untouched.

Open an existing session without submitting a message:

```sh
herdr-mcp webchat open --session-ref SESSION_REF --expected-generation N --idempotency-key KEY
```

Archive a session this task created:

```sh
herdr-mcp webchat archive --session-ref SESSION_REF --expected-generation N --idempotency-key KEY
```

Reconcile provider archive state without clicking Archive:

```sh
herdr-mcp webchat archive-status --session-ref SESSION_REF --expected-generation N
```

`archive-status` is read-only provider readback and returns `archive_state=archived|active|unknown`. After an `archive` result of `uncertain`, never replay the archive mutation blindly. Reopen the exact registered session if needed, run `archive-status`, and act only on that evidence. If it reports `archived`, a later `archive` convergence call is safe for view cleanup because the browser adapter first rechecks provider state and returns applied without a second Archive click. If it reports `active`, the previous uncertain attempt did not leave the provider archived; a new archive mutation is then a new evidence-backed attempt. If it reports `unknown`, stop and keep the outcome unresolved.

Continuation / handoff contract:

```sh
herdr-mcp webchat handoff --continuity-id HC --source-url URL \
  [--objective TEXT] [--work-chain-id ID] [--handoff-id ID] \
  [--idempotency-key KEY] [--prepare-only]
```

`webchat handoff` is the canonical continuation path for local agents: it requests the canonical packet from the existing `herdr_mcp.browser_handoff.prepare`, then hands that packet's own `automatic_delivery.params` to the source-anchored `browser_session.create` unchanged.

```text
continuity_id
  -> herdr_mcp.browser_handoff.prepare { continuity_id, source_url }   (read-only private method)
     -> automatic_delivery.params == { source_url, message, work_chain_id }
     -> manual_delivery.copy_prompt == the same message, byte-for-byte
  -> herdr_mcp.browser_session.create (params passed unchanged, CLI-added idempotency key)
  -> the target conversation's first step is continuity.resume <continuity_id>
```

- Output is the canonical packet plus `automatic_delivery{attempted, completed, delivery_state, reason, replayed, session_ref, dispatch_id, result}` and an `instruction`.
- `--source-url` is the audit anchor and the only route input: the runtime resolves endpoint/account/Project from the registered conversation. Pass the exact conversation URL.
- Reuse the existing `continuity_id`; never create a second continuity chain and never treat the page as task-state authority.
- Automatic delivery and Copy Prompt must stay byte-identical; never compose your own continuation prompt and call it canonical.
- Without `--idempotency-key` the CLI reuses the canonical `handoff_id`, so re-running the same command is the same logical handoff. Never pass a new key to retry.
- `automatic_delivery.completed=false` means automatic delivery is not confirmed complete; interpret `delivery_state` rather than collapsing states. `not_applied`, `browser_offline`, `resource_unavailable`, or a missing source route may use the prepared manual path only when the returned evidence proves no delivery occurred. `uncertain` requires `webchat dispatch-status` / resource re-observation and must not expose or submit the Copy Prompt until reconciliation proves the first delivery did not apply.

## Mutation safety

| State | Action |
| --- | --- |
| `applied` | Durable; continue with the dispatch/evidence identity |
| `not_applied` | Nothing delivered; a retry is a deliberate decision, not a loop |
| `uncertain` | Re-observe (`inspect`, `dispatch-status`) first; never blind-retry |
| `browser_offline` / `resource_unavailable` | Wait and re-observe; never rotate the idempotency key to probe liveness |
| `rejected` | Host refused it; do not rewrite the payload to work around it |
| `stopped` | Deliberate outcome, not a failure |

- One intended mutation = one idempotency key. A replay returns the recorded dispatch (`replayed: true`) instead of acting twice.
- If automatic delivery returns no Herdr execution or result fields, no workstation execution can be inferred from that outcome; use the prepared Copy Prompt or re-observe the exact dispatch when one exists. If Herdr reports uncertain delivery, reconcile it before any later mutation.
- Report the exact `session_ref` and `delivery_state`; never present "no error" or scrollback as delivery evidence.

## Current boundaries (do not document or emulate past these)

- Not supported today (runtime returns `code: "unsupported"`): `browser_space.create`, `browser_space.open`, `browser_message.append`, `browser_composer.set_reasoning`, `browser_composer.set_apps`, and `dispatch.submit` with `reasoning_effort` or `required_apps`.
- Supported private methods with **no CLI wrapper**: `browser_endpoint.inspect`, `browser_space.inspect`, and the trusted-local read-only source resolver used internally by the CLI. `browser_dispatch.stop` is available through `herdr-mcp webchat stop`; `browser_session.open` is available through `herdr-mcp webchat open`; `browser_handoff.prepare` is reached through `herdr-mcp webchat handoff`. `webchat create --source-url URL` is available for exact source-window affinity and requires only the canonical source URL plus the normal message/idempotency inputs; the trusted local CLI resolves the exact endpoint/account route and attaches that grant internally, while Runtime resolves and validates the same canonical route again before mutation. An exact canonical URL observed by more than one browser session is ambiguous and fails closed as `browser_canonical_url_ambiguous`, so source-anchored create and handoff never retarget another profile/account's session.
- `code: "caller_grant_missing"` has one of two causes. You may be off the trusted local path (for example a raw TCP MCP client; grants cannot be asserted over TCP — use the CLI), or the caller is a remote connector whose Page Assist grant is missing or stale (see the grant-binding note below).
- `ego-browser` is development/UAT infrastructure, never a user dependency.

Always re-check the installed runtime before relying on a capability.

## Remote connector WebChat control grants (provider-scoped)

Remote MCP connectors (Edge OAuth) need an owner-issued WebChat control grant before
`webchat send` / `dispatch-status` / `browser_dispatch.stop` work through them. Local CLI
callers get a synthetic grant automatically. Grants are **provider-scoped**: exact device +
endpoint + provider; they cover every account of that provider on that endpoint.

```sh
herdr-mcp connector webchat-control allow CONNECTOR_ID DEVICE_ID ENDPOINT_REF PROVIDER --confirm
herdr-mcp connector webchat-control deny  CONNECTOR_ID DEVICE_ID ENDPOINT_REF PROVIDER --confirm
```

A trailing `ACCOUNT_REF` before `--confirm` is still accepted (legacy form) but no longer
narrows the match; `deny` removes every grant for that endpoint + provider. Caller grant,
exact device/endpoint, tab ownership, origin and sensitive-field checks are unchanged.

`connector list` may show `platform_account` (`<platform>-<email>`, for example
`grokbot-user@example.com`) beside `connector_id`. Grant commands accept that label only
when it matches one active connector. `client_name` such as `Cursor` is not the account,
and a label is not a shared grant. Set it with `herdr-mcp connector label <connector-id> <platform-account>`.

**Label and device-wide availability.** `connector label`, `allow-device` and `deny-device`
need an Edge that implements the matching routes; that Edge ships separately from this
runtime. Against an Edge without them the command fails with a fixed code and changes
nothing: `connector_label_requires_edge_support` or `device_grant_requires_edge_support`.
A 401/403 still reports the real authorization failure. Never read the failure as "the
grant was written".

```sh
herdr-mcp connector webchat-control allow-device CONNECTOR_OR_PLATFORM_ACCOUNT DEVICE_ID --confirm
herdr-mcp connector webchat-control deny-device CONNECTOR_OR_PLATFORM_ACCOUNT DEVICE_ID --confirm
```

**A wildcard endpoint is never device-wide authority on this runtime.** Authorization is
provider-scoped and needs an exact `endpoint_ref` + `provider` match. A forwarded grant whose
`endpoint_ref` is `*` — including the `{ "*", "*", "*" }` tuple an older Edge derives from a
wildcard Page Assist row — is dropped at the trusted ingress and covers no endpoint. The
`allow-device` marker that would make it authoritative, and the Edge-side target checks
(`connector_owner_device_required`, `connector_owner_device_mismatch`,
`connector_target_device_unresolved`, suspend/revoke deny-only cleanup and the
`requesterDeviceId` / `targetDeviceId` audit fields), arrive with that Edge. Do not plan a
device-wide grant before it does.

Even after that Edge lands, this runtime stores and audits a device-wide grant without
honoring it: `webchat_control_grant_covers` needs an exact endpoint, so a `*` endpoint
still authorizes nothing until a later runtime change verifies the Edge's owner marker.

**Page Assist is per-endpoint only.** `connector page-assist allow|deny` refuses `endpoint_ref`
`*` locally, because an older Edge would store that row and derive full device-wide WebChat
control from it at forward time.

**Provider wildcard and Page Assist implication.** A grant may use
provider `*` (exact endpoint, any provider). Edge derives a `*` WebChat control grant at
forward time from every Page Assist endpoint grant for the routed device, so
`connector page-assist allow` also authorizes WebChat send/status/stop for all providers on
that endpoint, existing Page Assist grants work without migration, and `page-assist deny`
removes the derived grant. Explicit per-provider grants remain until denied.

**Page Assist grant binding.** A Page Assist grant is not a label; it binds
`{connector_id, grant_generation, device_id, endpoint_ref}`. Re-authorizing ChatGPT issues a
new `connector_id`, and a changed extension identity registers a new `endpoint_ref`; in either
case the previous grant silently stops matching and connector callers get
`caller_grant_missing` (fail-closed, `retryable=false`). Do not widen permissions in response.
Re-allow the exact current combination as the workstation owner, in order:

```sh
herdr-mcp connector list                                        # current connector_id
herdr-mcp webchat endpoints                                     # browser_endpoint.list: pick an
                                                                # online endpoint (status "live")
                                                                # with the newest version
herdr-mcp connector page-assist allow CONNECTOR_ID DEVICE_ID ENDPOINT_REF --confirm
```
