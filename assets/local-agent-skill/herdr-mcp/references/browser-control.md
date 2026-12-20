# Generic web control through BrowserPage

Use this for user-approved ordinary webpages (including logged-in sites). Use the installed `herdr-mcp` CLI: it attaches the trusted-local, exact-endpoint browser authority. The browser extension performs all actual page access. Do not use Playwright, raw CDP, injected JavaScript, cookies, or a parallel browser executor.

This is a separate contract from `webchat create/send/handoff`. A WebChat session ref is not a BrowserPage ref.

## Discover and own the exact page

```sh
herdr-mcp webchat endpoints --limit 5
# claim an existing exact user page
herdr-mcp browser-page lifecycle --params-json '{"endpoint_ref":"ENDPOINT_REF","action":"claim","target_origin":"https://example.com","url":"https://example.com/","idempotency_key":"ONE_STABLE_CLAIM_KEY"}'
# open an agent-owned, inactive page
herdr-mcp browser-page lifecycle --params-json '{"endpoint_ref":"ENDPOINT_REF","action":"open","target_origin":"https://example.com","url":"https://example.com/","idempotency_key":"ONE_STABLE_OPEN_KEY"}'
```

`target_origin` is a **required** parameter for both `claim` and `open`: pass the exact HTTP/HTTPS origin that `url` belongs to (`https://example.com` for any `https://example.com/...` page). It is normalized to an origin and must equal `url`'s origin; omitting it, or passing one that does not match `url`, fails with `invalid_params`. Do not pass `target_origin` (or `url`) for `release` or `finalize`; those two actions take only `endpoint_ref`, `action`, `page_ref` and an optional `idempotency_key`, and reject `target_origin`/`url`.

Choose a returned `endpoint_ref` on the intended device/profile. Use `claim` only for an existing exact user page. Use `open` for an agent-owned, inactive page. Never guess an endpoint, page ref, origin, account, or tab identity. Do not silently move between endpoints if one is unavailable. Record the returned opaque `page_ref` and `ownership`.

## Observe, act, and verify

```sh
herdr-mcp browser-page action --params-json '{"endpoint_ref":"ENDPOINT_REF","page_ref":"PAGE_REF","action":"observe","max_chars":4000}'
herdr-mcp browser-page action --params-json '{"endpoint_ref":"ENDPOINT_REF","page_ref":"PAGE_REF","action":"click","generation":"GENERATION_FROM_OBSERVE","ref":"ELEMENT_REF_FROM_OBSERVE","idempotency_key":"ONE_STABLE_ACTION_KEY"}'
herdr-mcp browser-page action --params-json '{"endpoint_ref":"ENDPOINT_REF","page_ref":"PAGE_REF","action":"expect","condition":"text_present","value":"Expected result"}'
```

Use only refs from the latest observation. Read the installed CLI/runtime error if it rejects a parameter; never emulate unsupported selectors, raw scripts, or arbitrary network calls. Every mutating action expires the observation generation (`re-observe` before the next dependent action) and requires a stable `idempotency_key`; never retry an uncertain mutation with a fresh key.

### Observation & extraction

- **Paged `observe`**: Pass integer `element_offset` (`0..4096`, default `0`) on read-only `action=observe` to page eligible visible controls (up to 128 refs per response; non-null `next_element_offset` continues). Password, file, hidden, disabled, and sensitive fields never receive a ref. Every `observe` mints a fresh generation; never mix refs across pages.
- **Targeted `extract`**: Pass latest `generation`, observed `ref`, and optional `max_chars` (`1..8192`, default `4000`) for bounded visible text from one observed element (no input values, markup, attributes, or credentials).
- **Table `extract_table`**: Pass latest `generation`, an observed `table` `ref`, and optional `max_rows` (`1..100`, default `25`) to read `headers` and `rows` (each cell clipped to 200 chars, max 32 columns, `rows_truncated` indicates remaining rows).

### Form inputs, keys, hover, and scroll

- **`fill` (text, `<select>`, checkbox, radio)**: Requires current `generation`, nonsensitive observed `ref`, explicit `value`, and `idempotency_key`. For native single-choice `<select>`, supply an exact unique option value or displayed label (up to 24 visible options exposed by `observe`). For native checkboxes, pass `"true"` or `"false"`; for native radio buttons, pass `"true"` (already-matching state rejects with `control_already_in_state`; radio uncheck fails closed).
- **`press` (single key)**: Pass `key` from `Enter`, `Escape`, `Tab`, `Backspace`, `Delete`, `ArrowUp`, `ArrowDown`, `ArrowLeft`, `ArrowRight`, `Home`, `End`, `PageUp`, `PageDown`, `Space`, current `generation`, optional `ref`, and `idempotency_key`. `press` dispatches synthetic key events (`isTrusted=false`), so browser default actions such as native Enter form submission are not guaranteed — use an explicit `click` for native submission. Uncertain dispatch reports `press_delivery_unknown` and leaves the generation current (re-observe instead of replaying).
- **`hover`**: Pass current `generation`, observed `ref`, and `idempotency_key` (some refs are hover-only and not clickable).
- **`scroll` (viewport)**: Pass `direction=up|down`, optional `amount` (`1..1500` px, default `500`), current `generation`, and `idempotency_key`; returns `before_y`, `after_y`, `moved`, `at_boundary`.

### Assertions (`expect`) & navigation (`navigate`, `reload`, `back`, `forward`)

- **`expect`**: Supports text conditions, label-based `element_present` / `element_absent` (`timeout_ms <= 5000`; `element_scan_truncated` prevents assuming absence past 128 controls), and ref-scoped `input_value_equals`, `input_value_contains`, `element_checked`, `element_selected`, `element_class_contains`, `element_visible`, `element_enabled`.
- **Same-origin navigation (task-owned pages only)**: `navigate` (`page_generation`, same-origin `url`, `idempotency_key`), `reload` (`page_generation`, `idempotency_key`), and `back` / `forward` (`page_generation`, same-origin `expected_url`, `idempotency_key`) verify destination and advance `page_generation`. Mismatch or cross-origin landing reports `browser_page_navigation_mismatch` / `browser_page_navigation_out_of_scope` with `delivery_state=delivery_unknown` and invalidates the page handle.
- **Click `expected_url` & post-submit navigation**: Optional same-origin `expected_url` on `action=click` participates in the request hash (`idempotency_key_conflict` if changed under the same key). If a form submit navigates and returns `browser_page_stale`, never replay the submit; if the exact destination URL is known, `lifecycle claim` it with a new key, observe, and `release` it before finalizing the owned page.

### Unresolved mutation reconciliation

```sh
herdr-mcp browser-page unknown list [--limit 1..2048] [--json]
herdr-mcp browser-page unknown reconcile OP_ID --verdict applied|not_applied --evidence TEXT --confirm [--json]
herdr-mcp browser-page unknown archive OP_ID --verdict applied|not_applied --evidence TEXT --confirm [--json]
```

## Save reusable site work

After a successful live trial and readback, a stable site workflow can be recorded as a normal project Skill at `<project-root>/.agents/skills/herdr-browser-<slug>/SKILL.md`. Use the existing `browser-adapter-author` Skill and `skill.list/describe/load` path. Persist only stable origin, intent, user inputs, observable actions, verification, and drift notes; never persist refs, credentials, screenshots, page-private text, or a second execution state.

## Always return resources

```sh
herdr-mcp browser-page lifecycle --params-json '{"endpoint_ref":"ENDPOINT_REF","action":"release","page_ref":"PAGE_REF"}'
# For a page opened by this task, use "finalize" instead of "release".
```

After `release`, verify `released=true` and `tab_cleanup_verified=true` while the claimed user tab stays open. After `finalize`, verify `tab_cleanup_verified=true` and `tab_closed=true` for an owned page. If cleanup is uncertain, inspect ownership before further action; never close someone else's tab. BrowserPage control requires the exact caller grant; `caller_grant_missing` does not permit changing Connector permissions or bypassing the extension. For a remote connector caller it usually means the Page Assist grant is stale — a new `connector_id` after ChatGPT re-authorization or a new `endpoint_ref` after an extension identity change; the workstation owner re-allows the exact current endpoint (`herdr-mcp connector list` → `herdr-mcp webchat endpoints` → `herdr-mcp connector page-assist allow CONNECTOR_ID DEVICE_ID ENDPOINT_REF --confirm`) instead of widening anything.
