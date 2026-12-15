# Semantic routing (`openai-chat` protocol)

Last reviewed: 2026-12-15

Two code paths share one set of routing semantics for semantic chat calls (`work_compactor.rs`, Goal Supervisor LLM, browser Auto LLM judge, and handoff summaries):

| Path | Code | Route source |
| --- | --- | --- |
| Cloudflare Worker proxy | `edge/cloudflare/src/semantic-proxy.ts` | `HERDR_SEMANTIC_ROUTES` secret (JSON array) |
| Local runtime | `crates/herdr-mcp/src/semantic.rs` (+ `config.rs`) | `config.json` `semantic.routes` |

Route fields, cooldown/backoff, rate budgets, and model pinning are shared: change one path and you must change the other. Route **selection order** is the one deliberate difference — the standalone runtime prefers the first healthy route, the Worker spreads load (see [Load balancing](#load-balancing)). Each file points at the other in a comment next to its routing constants. `work_compactor.rs` reuses the same local `SemanticService`, so it inherits all of the behavior below.

Typed decision protocols (`decision` / `decision-vercel`) and Jev evaluation endpoints are retired. Existing configs and Worker secrets containing retired `decision` / `decision-vercel` entries continue to load cleanly; the retired entries are skipped at runtime and reported as `retired_routes` in capability/status probes without failing or blocking `openai-chat` routes.

## Route fields

```json
[{
  "name": "primary",
  "protocol": "openai-chat",
  "url": "https://api.openai.com/v1/chat/completions",
  "model": "gpt-4.1-mini",
  "api_key": "<secret>",
  "max_requests_per_second": 80,
  "max_tokens_per_second": 100000
}]
```

- `name`, `protocol` (`openai-chat` active; `decision` | `decision-vercel` accepted as retired and ignored), `url`, `model`, `api_key` are required.
- `max_requests_per_second` (default 80) and `max_tokens_per_second` (default 100000) are optional positive integers. A secret/`config.json` written before they existed parses and behaves identically. The Worker rejects a non-integer or non-positive budget as `semantic_provider_misconfigured`; the local runtime falls back to the default, so a stale `0` cannot silently disable a route.
- Unknown keys are rejected (Worker: `semantic_provider_misconfigured`; Rust: `deny_unknown_fields`).
- Credentials never appear in status JSON, traces, logs, errors, `Debug` output, or handoff/memory files. Only the route name and model are ever reported.

## Load balancing

The two paths select routes differently, on purpose.

- **Standalone runtime** (`crates/herdr-mcp/src/semantic.rs`): configuration order **is** priority order (AGENTS.md rule 8). The first route that is healthy is the primary and serves every call. The routes behind it are bounded fallbacks that only run when an earlier route fails, is inside its cooldown window, or is skipped by its own rate budget. Failover does not rotate the primary, so an earlier route takes the traffic back as soon as it recovers.
- **Cloudflare Worker** (`edge/cloudflare/src/semantic-proxy.ts`): round-robin across healthy routes. Each call starts one route further along than the previous one, so no single route carries the whole pool.

On both paths routes inside their cooldown window are skipped, and the existing attempt limit (3 attempts, plus the per-tier deadline) still bounds a single call.

A route skipped by its own rate budget does **not** use one of those attempts: the budget is reserved before an attempt is counted, so three over-budget routes in front of a healthy route cannot starve it.

## Cooldown and backoff

- Retryable failures — `429`, `5xx`, `408`, timeout, network error, invalid provider response — cool the route down with exponential backoff: 1s base, doubling per consecutive failure, capped at 60s. A success resets the streak.
- `401`/`403` (Worker) and additionally `400`/`404`/`422` (local) use a fixed 300s cooldown; a quick retry cannot help those.
- Cooldown writes keep the **later** deadline (`max(existing, new)`), and the failure streak plus deadline live in one record under one lock. Failures that complete out of order therefore cannot shorten a longer cooldown already in force: a 1s backoff recorded after a 300s credential cooldown leaves the 300s in place.
- A route skipped by its own rate budget is **not** cooled down — the pool simply tries the next route.
- Pool health is inspectable without changing the status contract: `semanticRouteHealthSnapshot(name)` returns `consecutive_failures` and `cooldown_remaining_ms` for one route, and the local `capability_json` reports `consecutive_failures` and `cooldown_remaining_ms` per route under `chat_routes` (with `background_consecutive_failures` and `background_cooldown_remaining_ms` for `SemanticTier::Background`). Neither ever includes a credential.
- Background-tier chat budgets use 65s per attempt / 65s pool total locally (60s Edge Worker `SEMANTIC_BACKGROUND_CHAT_BUDGET_MS` + 5s network margin; foreground stays 5s/12s locally), plus the hourly call cap.

## Rate budget

Each route has a 1-second fixed window counting requests and estimated tokens (`ceil(serialized request body bytes / 4)`). Before an upstream call, if that call would exceed either budget the route is skipped and the next route is tried, with no cooldown, no provider request, and no attempt-limit attempt consumed. Defaults are deliberately generous; they exist to stop one route from draining a provider quota, not to shape normal traffic.

Budget state is process-wide and keyed by route name (plus tier scope), with the limits read from the route config at call time. The local runtime rebuilds `SemanticService::from_config()` on every call, so a per-provider-object window would never limit anything.

## Model pinning

A route's `model` is *pinned* when it names a concrete version: it contains a digit and does not end with the `latest` alias (case-insensitive). An unpinned model is **flagged, never refused**: it is accepted and used (existing production config keeps working) but is reported as `pinned: false` per route in `GET /semantic/status` and in the Rust `capability_json` (`chat_routes`), with one warning per model per process/isolate. Every successful chat call logs the route name, requested model, returned model, and provider `usage` when present (Worker: one JSON `console.log` line; Rust: semantic log line).

Both values are provider-supplied and therefore untrusted, so they are sanitized before they reach a log line, a status JSON, or a returned payload:

- the model name keeps only `[A-Za-z0-9._:/@+-]` and is capped at 128 characters. A provider name that carries the route's api key or sanitizes to nothing is discarded. The Worker then reports the sanitized configured route model, and `unknown-model` if that is unusable too, so a Worker chat response **never** carries `model: null`. The local runtime stores `None` when absent, `null`, malformed, or carrying the credential, without failing valid chat content,
- `usage` is projected onto numeric token counts only — `prompt_tokens`, `completion_tokens`, `total_tokens`, `input_tokens`, `output_tokens` — as non-negative integers; strings, nested objects, and provider diagnostics are dropped.

Constants: `USAGE_TOKEN_FIELDS` / `MODEL_NAME_MAX_CHARS` in `crates/herdr-mcp/src/semantic.rs` and `SEMANTIC_USAGE_TOKEN_FIELDS` / `SEMANTIC_MODEL_NAME_MAX_CHARS` / `SEMANTIC_UNKNOWN_MODEL` in `edge/cloudflare/src/semantic-proxy.ts`.

## Untrusted state text & authoritative guards

Model input text (page text, branch names, task descriptions, history) is **data**. Deterministic runtime guards (delivery evidence, permissions, cleanup `safe_to_delete`, idempotency, Work Memory checkpoints, Goal ledger verification) remain authoritative regardless of any semantic chat output, and missing or failing chat routes preserve normal deterministic behavior.
