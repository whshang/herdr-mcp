# Herdr runtime detection and pane reading

Before running any local terminal, pane, workspace, or layout command, detect which Herdr runtime hosts the current session:

```bash
printf 'HC_TERMINAL_ID=%s HERDR_ENV=%s HERDR_PANE_ID=%s\n' \
  "${HC_TERMINAL_ID:-}" "${HERDR_ENV:-}" "${HERDR_PANE_ID:-}"
```

- **`HC_TERMINAL_ID` is set** -> **Herdr app / `herdr-core`** (`hc` + `herdr-app`). Never invoke the legacy `herdr` TUI CLI against this session.
- **`HERDR_ENV=1` is set** -> **Legacy Herdr TUI** (`herdr`). Never invoke `hc` or `herdr-app` to target TUI panes.
- **Neither is set** -> **Not inside a Herdr-managed terminal**. Do not guess or control a focused Herdr window from outside.

Herdr app (`herdr-core`) and legacy Herdr TUI are separate runtimes with separate sockets, terminals, agents, and configuration. Never silently fall back or cross-invoke between them.

## Herdr app / `herdr-core` (`HC_TERMINAL_ID` set)

Herdr app splits responsibilities across two CLIs:

- **`hc`** — persistent terminals, reading terminal output, running/waiting/messaging programs and agents.
- **`herdr-app`** — desktop window layout only (spaces, tabs, panes, focus, splits).

Self-location and read-only inspection rules:

1. `$HC_TERMINAL_ID` (for example `t16`) is a **terminal address**, not a pane ID.
2. Resolve your exact `space`, `tab`, and `pane` IDs via:
   ```bash
   herdr-app ls
   hc get "$HC_TERMINAL_ID"
   ```
   Match `terminal == "$HC_TERMINAL_ID"` in `herdr-app ls` instead of guessing from focus or sidebar order.
3. Read terminals and panes:
   ```bash
   hc ls
   hc read <t>
   ```
4. Read desktop window layout:
   ```bash
   herdr-app ls
   herdr-app status
   herdr-app commands
   ```
   Never run bare `herdr-app` for discovery (it opens or raises the app window).
5. The installed binaries are authoritative for exact flags and subcommands: run `hc --skill` and `herdr-app --skill` before mutating anything.

## Legacy Herdr TUI (`HERDR_ENV=1`)

Herdr TUI injects caller context into managed panes (`HERDR_WORKSPACE_ID`, `HERDR_TAB_ID`, `HERDR_PANE_ID`).

Self-location and read-only inspection:

```bash
herdr workspace list
herdr pane list --workspace "$HERDR_WORKSPACE_ID"
herdr agent list
herdr agent read <pane_id>
```

For raw pane output instead of recognized-agent output, use `herdr pane read <pane_id> --source recent-unwrapped --lines 120`. Never run bare `herdr` for discovery (it launches or attaches the TUI). Run `herdr --help` and `herdr <group>` for authoritative syntax.

## Boundary: native Herdr CLIs vs `herdr-mcp`

- **Local native control (`hc` + `herdr-app`, or `herdr`)**: direct same-machine terminal/pane/layout/agent inspection and control inside your active Herdr runtime.
- **`herdr-mcp` CLI and control plane**: durable `continuity` journals, `memory` partitions, consented `webchat` / `browser-page` automation, and remote/Edge workstation orchestration.

Neither `HC_TERMINAL_ID` nor `HERDR_ENV` disables standalone `herdr-mcp continuity`, `memory`, `webchat`, or `browser-page` commands when their own runtime/bridge requirements are satisfied.

### Explicit `herdr-core` observation & controlled messaging via `herdr_call`

From any `herdr-mcp` instance (both default TUI instances and `herdr-core` instances), callers can explicitly interact with the local `herdr-core` runtime through five namespaced methods via `herdr_call` (zero silent fallback to TUI; `runtime: "herdr-core"`, `terminal_ownership: "not_asserted"`):

- `herdr_mcp.core.status` — read-only negotiated `herdr-core` status, version, capabilities, and global terminal counts.
- `herdr_mcp.core.terminals.list` — read-only bounded terminal list (optional `all`, `labels`, `limit` up to 100).
- `herdr_mcp.core.terminals.get` — read-only single terminal metadata (`terminal` required).
- `herdr_mcp.core.terminals.read` — read-only bounded screen/history read (`terminal` required; `lines` default 120, max 2000; `max_bytes` default 32768, max 262144; honest truncation markers).
- `herdr_mcp.core.terminals.send` — controlled asynchronous message send (`terminal` and `text` required, max 64 KiB, NUL-free, `force` hard-locked `false`, `wait=true` rejected; optional `if` in `'idle'|'working'` and `expected_core_target` pre-handshake verification; `blocked` maps to `human_boundary_blocked`; honors `HERDR_MCP_READONLY=1` and `herdr_call` `client_request_id` durable write-intent idempotency).

No other `herdr-core` write operations (`terminal.kill`, `terminal.run`, file writes, or `machine.exec`) are exposed through this surface.
