# Herdr runtime detection, cross-runtime boundary, and `herdr-mcp` pointer

Authoritative native CLI procedures (`hc`, `herdr-app`, `herdr`), loopback `/mcp` unauthenticated discovery, `herdr-mcp device list`, `herdr-mcp agent dispatch/status/inbox`, and `herdr_mcp.core.*` examples live in the companion managed **`herdr` skill** (`~/.agents/skills/herdr/SKILL.md`). This reference keeps only the runtime-boundary summary and pointers so facts are not duplicated.

## Runtime self-location (`HC_TERMINAL_ID` vs `HERDR_ENV=1`)

```bash
printf 'HC_TERMINAL_ID=%s HERDR_ENV=%s HERDR_PANE_ID=%s\n' \
  "${HC_TERMINAL_ID:-}" "${HERDR_ENV:-}" "${HERDR_PANE_ID:-}"
```

- **`HC_TERMINAL_ID` is set** -> inside **Herdr app / `herdr-core`** (`hc` + `herdr-app`). `$HC_TERMINAL_ID` is a terminal address, not a pane ID; resolve `space`/`tab`/`pane` via `herdr-app ls` and `hc get "$HC_TERMINAL_ID"`, read terminals via `hc ls` / `hc read <t>`, and inspect layout via `herdr-app ls` / `status` / `commands` (never bare `herdr-app`). Check `hc --skill` and `herdr-app --skill` for exact flags.
- **`HERDR_ENV=1` is set** -> inside **Legacy Herdr TUI** (`herdr`). Inspect via `herdr workspace list`, `herdr pane list`, `herdr agent list`, and `herdr agent read <pane_id>` (never bare `herdr`; check `herdr --help`).
- **Neither is set** -> outside Herdr-managed terminals. Do not guess a focused Herdr window; standalone `herdr-mcp` discovery (`/health`, loopback `/mcp`), `device list`, `continuity`, `memory`, `webchat`, and `browser-page` remain available.

## Transition rule for mixed-mode coexistence

- Herdr app (`herdr-core`) and legacy Herdr TUI (`herdr`) remain separate runtimes with separate sockets and ID spaces.
- **Allowed**: calling across runtimes with an **explicit target ID** (`hc` with an explicit `<t>`, `herdr` with an explicit `<pane_id>` or live TUI agent name).
- **Forbidden**: guessing bare IDs across runtimes or silently falling back to the other runtime after a failure.

## `herdr-mcp` control-plane surface

- **Local discovery**: `herdr-mcp status` or `GET http://127.0.0.1:<port>/health` (`mcp.url`, `mcp.local_auth == "loopback_open"`). Loopback `/mcp` accepts unauthenticated requests from loopback peers with a loopback `Host` and absent/loopback `Origin`; remote/Edge paths keep full auth.
- **Cross-runtime dispatch & receipts**: `herdr-mcp agent dispatch / status / inbox / ack / reclaim / report` support `tui:<pane_id|agent>` (local, or remote via `--machine <label-or-id>` / `machine` using native `herdr --machine` forwarding with isolated `remote_tui_status`/`completion_seq` observation and zero local fallback), local/remote `core:<terminal>` / `core:<machine>/<terminal>` with OSC 7501 turn/status completion (`core_status`, `status_source=osc7501|report_only|worker_done`, `#1111` Core parent idle-gating), and templates-only `--spawn-kind core:<template>` (with capability-probed OSC 7577 `--spawn-keep` / `spawn.keep` and managed-only `reclaim`) on one shared ledger with zero silent fallback.
- **Explicit `herdr-core` methods via `herdr_call`**: `herdr_mcp.core.status`, `herdr_mcp.core.terminals.list`, `herdr_mcp.core.terminals.get`, `herdr_mcp.core.terminals.read`, `herdr_mcp.core.terminals.send` (zero silent fallback, `force=false`, `wait=true` rejected, `HERDR_MCP_READONLY=1` and `client_request_id` idempotency enforced).
- **Explicit read-only terminal methods via `herdr_call`**: `herdr_mcp.terminal.list`, `herdr_mcp.terminal.read`, `herdr_mcp.terminal.search` over local Unix sockets explicitly registered in `config.json` (`terminals.tmux` and `terminals.rex`); visible to local loopback callers only (remote/Edge relay callers refused with `local_loopback_required` before any idempotency ledger). The unified router aggregates tmux panes and Rex terminal blocks under one shared 15s deadline with bounded partial failures; `backend_instance` selects one registered endpoint of either backend, canonical targets are `tmux:%<pane>` / `tmux:<session>:<window>.<pane>` / `rex:<session-id>/<block-id>` / `rex:<alias>/<session-label>/<block-label>`, and generation-bound `terminal_ref` (`tmux_ref_v1:*` / `rex_ref_v1:*`) plus `expected_generation` pin object identity. tmux endpoints with configured `after-*` hooks are refused (`tmux_hooks_present`); tmux uses `-N -S` (no server auto-start); Rex is contacted strictly read-only over its control socket (`list_sessions`/`session_view`/`list_blocks` reads only). Write/input verbs anywhere in the namespace (`herdr_mcp.terminal.write|send|input|run|exec|resize|close|...`) are explicitly refused with `write_refused` before any backend interaction; `nesting` is honest three-state defaulting to `unknown` (never upgraded from `REX_BLOCK` env, cwd, or process names); capabilities declare `list/read/search: supported`, everything else `unsupported`; `fallback_allowed: false` everywhere.
- For full command syntax and safety rules, read `~/.agents/skills/herdr/SKILL.md`.
