---
name: herdr
description: "Control Herdr (Herdr app / herdr-core via hc + herdr-app, legacy Herdr TUI via herdr) and discover/use local herdr-mcp (loopback /mcp, device list, agent dispatch/inbox, and explicit core.* methods). Use when the user mentions Herdr or asks to inspect or control spaces, workspaces, tabs, panes, commands, devices, or another agent. Do not use merely because a task could benefit from a background terminal or parallel work."
---

# Herdr

Detect which Herdr runtime hosts this session before running any local terminal, pane, or window command:

```bash
printf 'HC_TERMINAL_ID=%s HERDR_ENV=%s HERDR_PANE_ID=%s\n' \
  "${HC_TERMINAL_ID:-}" "${HERDR_ENV:-}" "${HERDR_PANE_ID:-}"
```

- **Self-location**:
  - **`HC_TERMINAL_ID` is set**: you are inside **Herdr app / `herdr-core`** (`hc` + `herdr-app`).
  - **`HERDR_ENV=1` is set**: you are inside **Legacy Herdr TUI** (`herdr`).
  - **Neither is set**: you are **outside** Herdr-managed terminals. Do not guess or control the user's focused Herdr window; however, standalone `herdr-mcp` discovery, device inventory, dispatch, and explicit `herdr_mcp.core.*` calls remain available when `herdr-mcp` is running locally.
- **Cross-runtime coexistence rule (transition)**:
  - Herdr app (`herdr-core`) and Legacy Herdr TUI (`herdr`) are separate runtimes with separate sockets, terminals, agents, and configuration.
  - Calling across runtimes **with an explicit target ID** is allowed when needed for mixed-mode collaboration (for example `hc read <t>` / `hc send <t>` targeting a known Core terminal `<t>`, or `herdr agent list` / `herdr agent read <pane_id>` targeting a known TUI pane).
  - **Strictly forbidden**: guessing bare IDs across runtimes (never pass a Core `<t>` to `herdr` or a TUI `w1:p1` to `hc`), or silently falling back to the other runtime after a failure.

## Start child agents in yolo mode

When you start a child agent — `hc run --bg ...` in Herdr app, or `herdr agent start <name> --kind <kind> -- <agent-args...>` in the TUI — pass that agent's own auto-approve flag so ordinary permission prompts do not stall the pane:

| kind | agent args |
| --- | --- |
| `claude` | `--dangerously-skip-permissions` |
| `codex` | `--dangerously-bypass-approvals-and-sandbox` |
| `agy` | `--dangerously-skip-permissions` |
| `pi` | `--approve` |
| `omp` | `--auto-approve` |
| `devin` | `--permission-mode dangerous --respect-workspace-trust false` |
| `grok` | `--always-approve` |

Flags change between agent versions; confirm with `<agent> --help` when a start fails. `pi --approve` answers project trust only (Pi has no per-tool approval prompt). `agy` still asks folder trust for a directory it has not seen: add the working directory to `trustedWorkspaces` in its settings before starting it.

### How each agent takes its first task

Permission flags are orthogonal to how the task itself is delivered. Start the agent **without** a task, wait for readiness, then send it:

```bash
hc run --bg --name <name> <agent> <flags>   # no task in argv; returns terminal <id>
herdr-app do terminal.keep --terminal <id>  # required: give it a visible pane (no silent headless launch)
hc wait <name>                              # readiness handshake
hc send <name> "<task>"
```

- **Visible pane by default (never silent headless).** Every launched child agent must appear in an explicit visible pane/tab in Herdr. After `hc run --bg ...`, immediately call `herdr-app do terminal.keep --terminal <id>` (or `pane.focus` + `terminal.keep --terminal <id> --place right` to split beside a peer agent) and verify its `where` / pane entry in `herdr-app ls` or `hc ls`. If an agent was already started headless without a pane, attach it in place with `herdr-app do terminal.keep --terminal <id>` rather than restarting it.

This works for every agent and needs no per-agent argument knowledge.

- `hc run <template> "<task>"` (template mode) is the only form that delivers the task atomically with the launch: `herdr-core` turns the second argv element into a first message typed after readiness, so no positional argument reaches the agent.
- `claude`, `codex`, `pi`, `grok`, and `omp` accept a positional prompt, so `<agent> <flags> "<task>"` also works for them.
- `agy` accepts **no** positional prompt. Give its task as `-i "<task>"`; never `-p`, `--print`, or `--prompt`, which switch it to one-shot print mode and it exits.
- `herdr-app do tab.new --task ...` appends the task to the agent's argv, so it breaks `agy`, and it is fire-and-forget: it returns at tab creation and reports a failed launch only as a human toast. Create the tab, then send the task after `hc wait`.

Yolo mode removes only the agent's own permission prompts. It never relaxes the task brief or the project rules (no production service/update/install/release actions, pushes, or secrets access unless the brief explicitly allows them). A dialog that still appears is unexpected: inspect the blocked UI and ask the user before answering it.

## Herdr app + `hc` (`HC_TERMINAL_ID` set)

Herdr app splits responsibilities across two CLIs whose installed binaries are the authoritative manuals:

- **`hc`** — persistent terminals, running/reading/waiting/messaging/cleaning up agents and programs, templates (`hc templates`), and remote machines (`--on <machine>`). Run `hc --skill` and `hc <cmd> --help` before acting.
- **`herdr-app`** — window layout only (spaces, tabs, panes, focus, splits, mods, screenshots). Run `herdr-app --skill`, `herdr-app ls`, `herdr-app status`, and `herdr-app commands` before acting. Never run bare `herdr-app` for discovery (it opens/raises the window).

Key rules:
- `$HC_TERMINAL_ID` is your terminal address (e.g. `t16`), **not** a pane ID. Look up your exact `space`, `tab`, and `pane` IDs via `herdr-app ls` (matching `terminal == "$HC_TERMINAL_ID"`) or `hc get "$HC_TERMINAL_ID"`.
- Always pass `--bg` when starting interactive agents with `hc run` (never one-shot print modes like `pi -p`), **immediately attach a visible pane with `herdr-app do terminal.keep --terminal <id>`** (never leave child agents running silently headless), then either put the first task in `run` as a template that names the agent, or wait for readiness with `hc wait <name>` before `hc send`. `agy` takes the task only through `-i` (see above).
- A terminal reporting `state: "live"` is **not** launch success. An agent that exits leaves a live terminal behind a shell, so judge the launch by `hc get <t>`: `status.app` present, `foreground.name` not a shell (`zsh`, `-zsh`, `bash`, `fish`, `sh`), `reported: true`, or `hc read <t>` showing the agent. A null `status`/`app` with a shell foreground means the launch failed; do not re-send into it.
- Always pass explicit IDs (`--space`, `--pane`, `--terminal`) to `herdr-app do ...` instead of relying on implicit focus; pass `--focus false` when creating spaces/tabs the user did not ask to switch to immediately.
- To move another tab's terminal into the current tab as a split pane without killing it: `herdr-app do terminal.park --terminal <id>`, focus the destination tab/pane, then `herdr-app do terminal.keep --terminal <id> --place right` (or `down`).
- Child terminals started by `hc run` exit when your terminal exits unless started with `--no-parent --outlive-parent`. Never stop or restart the user's `herdr-core` server unless explicitly asked.

## Legacy Herdr TUI (`HERDR_ENV=1`)

Herdr TUI organizes terminals into workspaces, tabs, and panes, recognizes coding agents running inside panes, and exposes the current session through the `herdr` CLI.

When `HERDR_ENV=1`, the `herdr` binary in `PATH` talks to the current session. Use it to inspect neighboring work, create terminal layout, start agents and commands, read output, and wait for state changes.

### Learn the current CLI

The installed binary is the authority for command syntax. Start with:

```bash
herdr --help
```

Then print the relevant command group by running the group without a subcommand:

```bash
herdr agent
herdr pane
herdr workspace
herdr tab
herdr worktree
herdr terminal
herdr notification
herdr integration
herdr session
herdr machine
```

Do not run bare `herdr` for discovery; it launches or attaches the TUI. Do not probe a mutating nested command by omitting arguments. Commands such as `herdr workspace create` are valid with defaults and will execute.

Most control commands return JSON. Read identifiers and state from those responses instead of predicting them.

### Understand layout, panes, and agents

Choose the primitive that matches the job:

- Workspace, tab, and pane topology organize terminal locations.
- Pane commands control raw terminals, shells, tests, servers, input, and output.
- Agent commands control the recognized coding agent currently occupying a pane.

A pane exists whether or not it contains an agent. `agent start` requires an existing available shell pane and never creates, splits, or moves layout. Use pane commands for ordinary processes. Use agent commands when Herdr must validate agent identity or interpret `idle`, `working`, `blocked`, `done`, and `unknown` lifecycle states.

Agent commands accept either a unique live agent name or the pane ID currently hosting that agent. They do not accept terminal IDs or bare agent-kind labels. Names must match `[a-z][a-z0-9_-]{0,31}` and be unique among live agents. A name follows the current pane occupant and is cleared when that agent exits, is released, or is replaced. Suspending an agent with Ctrl+Z and running a non-agent command preserves its identity while the exact process remains alive. This does not preserve the original identity across another recognized agent taking over. A retained identity does not mean the agent is in the foreground; inspect the pane before sending input.

`idle` and `done` normally indicate the agent is ready for input; neither guarantees that an unfamiliar approval dialog was recognized or that a retained agent is in the foreground. The CLI/API uses the server's seen state to distinguish them; explicit focus commands mark the target seen, while reads do not. Each TUI client tracks viewed completions independently, so its Done badge can differ from the CLI or another client's badge. Antigravity and Grok can be idle while background tasks or subagents keep running, so a settled-state wait is not proof those jobs have finished. `blocked` means Herdr recognized an approval or question UI. `unknown` means an agent is present but Herdr cannot classify it confidently; it does not prove completion.

### Use IDs and caller context

Public IDs are opaque stable handles:

- workspace: `w1`
- tab: `w1:t1`
- pane: `w1:p1`

Closed tab and pane IDs are not reused. A pane moved into another workspace receives a new workspace-qualified pane ID. After `pane move`, continue with `.result.move_result.pane.pane_id` or the live agent name. The old value is reported as `.result.move_result.previous_pane_id`; only the moved process's inherited caller context keeps resolving that old ID, so do not use it as a general agent target.

Herdr injects the caller's context into each managed pane:

```bash
printf '%s\n' "$HERDR_WORKSPACE_ID" "$HERDR_TAB_ID" "$HERDR_PANE_ID"
```

Prefer `--current` when a pane command should target the calling pane. An omitted `pane split` target uses the calling pane when `HERDR_PANE_ID` is available, otherwise the focused pane. Other commands may use the UI-focused pane, which can belong to the user or another client.

Discover live state with:

```bash
herdr workspace list
herdr tab list --workspace "$HERDR_WORKSPACE_ID"
herdr pane current --current
herdr pane list --workspace "$HERDR_WORKSPACE_ID"
herdr agent list
```

Creation responses expose the IDs to use next. `workspace create` returns `.result.workspace`, `.result.tab`, and `.result.root_pane`. `tab create` returns `.result.tab` and `.result.root_pane`. `pane split` returns the new pane as `.result.pane`.

IDs and live agent names are scoped to one server. Two saved SSH machines can both have `w1:p1` or an agent named `reviewer`. Selecting a machine in the TUI does not retarget commands running in your pane: without `--machine`, they still use the inherited session and socket context.

To control a saved SSH machine, use the same global prefix for discovery and every later command:

```bash
herdr --machine <label-or-id> agent list
herdr --machine <label-or-id> pane list
herdr --machine <label-or-id> agent prompt <remote-agent-name> "Reply with your current status." --wait --timeout 120000
```

The selector must be an enabled saved profile ID or a unique, case-sensitive label, not an arbitrary SSH hostname. Commands use that profile's remote session without an open TUI. Do not combine `--machine` with `--session` or `--remote`. Discover IDs on that machine; inherited local IDs and `--current` do not identify remote panes.

Both installations must support machine API forwarding, and the remote server must already be running and API-compatible. Forwarding never installs, starts, or restarts a server and never falls back to Local. Local configuration, session management, installation commands, and interactive attachment are not forwarded. Remote worktree paths must be absolute, `~`, or start with `~/`; plugin link paths must be absolute. A connection failure does not prove a mutation was not applied: inspect remote state before retrying.

`herdr machine list` lists saved connection profiles, not a cross-machine pane inventory; add `--json` for scripts. Only add, remove, enable, or disable profiles when the user asks. Removing a profile disconnects the client but does not stop remote sessions. Interactive `machine add` discovers running remote sessions and may ask the user to pick one; non-interactive setup uses the remote default session unless `--remote-session` is explicitly supplied. Use `herdr machine status [<label-or-id>] --json` to diagnose a failing machine. `herdr machine reconnect` needs the user to complete SSH authentication in their terminal; do not run it for them. Setup asks before stopping an incompatible server and defaults to No; do not approve replacement without the user's consent. Experimental handoff is not part of `machine add`.

### Start and coordinate an agent

Default to a sibling pane in the current tab and the current working directory. Do not create a workspace, tab, worktree, or different cwd unless the user explicitly requests that topology or location.

Honor a direction requested by the user. Otherwise inspect the caller pane:

```bash
herdr pane layout --pane "$HERDR_PANE_ID"
```

Split a wide pane to the right and a narrow or tall pane down. Avoid repeated same-direction splits that create unusably narrow columns or short rows. Keep the user's focus in the calling pane and explicitly preserve the caller's working directory:

```bash
herdr pane split --current --direction right --cwd "$PWD" --no-focus
```

Replace `right` with `down` when appropriate. Read the new pane ID from `.result.pane.pane_id`.

An available shell pane must be at its interactive prompt, with the shell itself in the foreground and no foreground command, editor, or agent running. Start a supported agent in that pane with a useful unique name:

```bash
herdr agent start reviewer --kind codex --pane <returned-pane-id>
```

Use the kind requested by the user. Run `herdr agent` to inspect the installed kind list and options. Pass native agent arguments only after `--`:

```bash
herdr agent start reviewer --kind codex --pane <returned-pane-id> -- <agent-args...>
```

A successful `agent start` returns only after Herdr detects the expected agent in the same pane and considers it ready for interactive input. If the agent is blocked during startup, the command returns `agent_not_ready` immediately but keeps the name available for `agent read` and `agent send-keys`. Wait until the agent becomes idle before prompting it. Startup defaults to a 30-second timeout.

Submit work through the agent surface:

```bash
herdr agent prompt reviewer "Review the current diff and report only actionable findings." --wait --timeout 120000
```

`agent prompt` honors the pane's live bracketed-paste mode and sends text followed by encoded Enter as one ordered submission. It reports successful submission only after both have been written; that alone does not prove the agent started a turn. For Codex on Windows, Herdr sends a paste boundary before Enter so submission does not depend on prompt size. It rejects an agent already waiting at an approval or question dialog with `agent_blocked` before sending any input. An agent started in the yolo mode above should not raise a routine approval, so inspect the remaining blocked UI and ask the user before answering it. For normal agent work, `--wait` is enough: it waits for the first settled `idle`, `done`, or `blocked` state. Do not repeat those defaults with `--until`.

With `--wait`, a prompt sent from a non-working state must produce observed `working` or `blocked` activity. After submission, Herdr waits up to five seconds for that activity; unrelated `idle`, `done`, or session changes do not satisfy this gate. It returns `agent_prompt_stalled` if no activity is observed, or `timeout` if the caller's timeout expires first. The caller timeout includes submission time. Without a timeout, the settled-state wait is indefinite after activity is observed. This wait tracks lifecycle state, not an individual turn; if the agent is already working, completion of the active turn may satisfy it.

Use `--until` only for a state-specific workflow, such as waiting for an already-running agent to request input:

```bash
herdr agent wait reviewer --until blocked --timeout 120000
```

Without `--until`, standalone `agent wait` uses the same settled-state defaults as `agent prompt --wait`.

Use logical keys for interactive agent UI controls:

```bash
herdr agent send-keys reviewer esc
herdr agent send-keys reviewer ctrl+c
```

Herdr validates all keys before writing any bytes. Read the result through the resolved agent:

```bash
herdr agent get reviewer
herdr agent read reviewer --source recent-unwrapped --lines 120
```

If a wait fails or returns `blocked`, inspect `agent get` and `agent read` before deciding what input to send. A timeout or stalled response does not prove the prompt was never delivered; do not blindly submit it again. Use the pane surface only when raw terminal control is intentional.

### Run an ordinary command in another pane

Create a sibling pane with the same geometry rule, preserve the caller's working directory, and keep user focus unchanged:

```bash
herdr pane split --current --direction right --cwd "$PWD" --no-focus
```

Read the new pane ID from `.result.pane.pane_id`, then run and inspect the command:

```bash
herdr pane run <returned-pane-id> "just test"
herdr pane wait-output <returned-pane-id> --match "test result" --timeout 120000
herdr pane read <returned-pane-id> --source recent-unwrapped --lines 120
```

`pane run` queues command text and Enter together; success acknowledges admission, not command execution. On macOS, `pane run` and `agent start` reject a command that exceeds the terminal's current canonical line-input limit before queuing it. Wait for the interactive shell prompt before retrying. The check covers this submission, not an earlier incomplete line or a later terminal-mode change. `pane wait-output` searches the selected snapshot immediately, so output that already exists can match. Use `--match <text>` for a literal substring or `--regex <pattern>` for a Rust regular expression. Omitting `--timeout` allows an indefinite wait.

Use the read source that matches the task:

- `visible`: the currently rendered viewport.
- `recent`: recent rendered output, including soft wraps.
- `recent-unwrapped`: recent output with soft wraps joined; prefer it for logs and transcripts.
- `detection`: the plain-text bottom-buffer snapshot used for agent detection.

Use `--format ansi` when colors and terminal styling are evidence. Otherwise use text.

`--lines` asks Herdr for more rows from the pane's available screen and host scrollback. Alternate-screen rows do not enter ordinary host scrollback. For supported idle agents, Herdr can collect application-owned history and restore the viewport afterward, but not every application or response can be recovered this way.

If a larger recent read still does not reveal the completed response, ask the agent to write it as Markdown in a temporary directory and reply only with the file path, then read that file on the same machine. Use this only as a fallback; do not request file output in the initial prompt.

## Herdr-MCP discovery, devices, dispatch, and `core.*`

Any local coding agent (inside Herdr app, inside Herdr TUI, or outside Herdr) can discover and use the running local `herdr-mcp` instance without reading bearer tokens from config files.

### 1. Discover the running instance and loopback `/mcp`

```bash
herdr-mcp status
curl -sS http://127.0.0.1:8772/health
```

- `/health` exposes `"mcp": { "url": "http://127.0.0.1:<port>/mcp", "local_auth": "loopback_open" }` (and `herdr-mcp status` prints the same endpoint and `local_auth=loopback_open`).
- **Loopback unauthenticated `/mcp`**: direct local `POST http://127.0.0.1:<port>/mcp` (loopback peer address, loopback `Host` matching `<port>`, and either no `Origin` header or a loopback `Origin`) does **not** require a `Bearer` token. Non-loopback hosts, cross-site `Origin` headers, Edge/remote paths, and `HERDR_MCP_READONLY=1` keep full enforcement unchanged.
- Example direct JSON-RPC discovery over loopback:

```bash
curl -sS -X POST http://127.0.0.1:8772/mcp \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}'
```

### 2. List enrolled devices

```bash
herdr-mcp device list
```

Returns the non-secret enrolled-device inventory (`device_id`, label, online/runtime state). Keep Edge `device_id` namespaces separate from Herdr saved SSH `--machine` profiles and never infer equivalence from hostnames.

### 3. Dispatch work and check receipts (cross-runtime TUI & `herdr-core`)

```bash
herdr-mcp agent dispatch <target> "<task>" --parent <parent> --idempotency-key <key> [--machine <label-or-id>] [--inject-task-identity]
herdr-mcp agent dispatch --spawn-kind core:<template> --spawn-cwd <abs-cwd> [--spawn-keep] "<task>" --parent <parent> --idempotency-key <key> [--inject-task-identity]
herdr-mcp agent status <task-id>
herdr-mcp agent inbox [--parent <parent>]
herdr-mcp agent ack <task-id>
herdr-mcp agent reclaim <task-id>
herdr-mcp agent report --task-id <id> --dispatch-id <id> --kind worker_done --summary "<summary>"
```

- **Explicit cross-runtime addressing**:
  - `tui:<pane_id|agent>` (e.g. `tui:w1:p1`, `tui:reviewer`) — Herdr TUI target or parent. Legacy bare TUI pane IDs (`w1:p1`) and agent names remain supported for backwards compatibility.
  - **Remote TUI via `--machine <label-or-id>` (MCP `machine`)**: combine `tui:<pane_id|agent>` with independent `machine` (a saved machine label or id from `herdr machine list --json`) to read (`agent.list`, `agent.get`, `pane.read` via `herdr_call` with `machine`) or dispatch/observe (`agent dispatch --machine <m> tui:<pane>`) via native `herdr --machine <m> <cmd>`. Unknown/disabled/unreachable machines fail closed (`not_delivered`, `fallback_allowed: false`) and never fall back to local TUI or `herdr-core`; remote pane IDs never mix with local `EventCache`; completion is tracked via structured remote `agent_status` / `completion_seq` (`status_source=remote_tui_status`, never screen text).
  - `core:<terminal>` or remote `core:<machine>/<terminal>` (e.g. `core:t16`, `core:macbookair/t7`) — Herdr app / `herdr-core` target or parent (local or connected remote machine).
  - Unknown schemes (e.g. `app:t16`, `ssh:box`) and cross-runtime format mismatches (e.g. `core:w1:p1`, `core:/t1`, `tui:machine/t7`, bare `machine/t7`) are rejected fail-closed (`not_delivered`, `fallback_allowed: false`).
- **OSC 7501 status-driven observation & Core parent idle-gating**:
  - Dispatching to `core:<t>` or `core:<machine>/<t>` records baseline `turn` and `status` before sending; the bounded background sweep reconciles active Core tasks via `terminal.get` (never from screen text) and stops once terminal.
  - When `reported=true`: `turn > core_baseline_turn` with `status.state ∈ {idle, done}` completes the task (`status_source=osc7501`); `blocked` keeps the task running and surfaces `kind`/`msg`/`progress` in `core_status`; `error` or terminal `finished` fails the task with its reason. Explicit `herdr-mcp agent report --kind worker_done` always takes priority (`status_source=worker_done`).
  - When `reported=false` (program never emitted OSC 7501), completion falls back to explicit `agent report` only (`status_source=report_only`).
  - `agent status` includes the latest `core_status` snapshot (`state`, `kind`, `msg`, `progress`, `app`, `turn`, `status_ms`, `keep`).
  - Passing `--parent core:<t>` delivers completion and budget notifications only when the parent's 7501 state is `idle`/`done` or `reported=false`; while the parent is busy, notifications stay `pending` and are retried by the sweep exactly once when idle.
- **Controlled `core:<template>` spawn, OSC 7577 `keep`, & managed reclaim**:
  - `--spawn-kind core:<template>` (or MCP `spawn.kind: "core:<template>"`) is **templates-only**: it validates `<template>` via `templates.list`, enforces an absolute `--spawn-cwd` inside `HERDR_MCP_WRITE_ROOTS` (default: `$HOME`), enforces a live managed terminal cap (`HERDR_MCP_CORE_MAX_MANAGED_TERMINALS`, default 4), forbids arbitrary `argv`/`env`/`line`/`on`, hard-locks `wait=false`, sets `no_parent`/`outlive_parent` and `herdr_mcp_managed=true` + `herdr_mcp_task_id` labels, and delivers the first task atomically with `terminal.run` (if `first_message.sent=false`, records `not_delivered`/`unknown` and never re-sends; same `idempotency_key` never spawns a second terminal).
  - A sent first message alone does not prove an agent is running: when the `terminal.run` result shows no foreground process or a shell foreground (after one bounded reread), the spawn refuses with `core_launch_not_an_agent`, `spawned: true`, `delivery_state: not_delivered`, `retryable: false`, and a bounded redacted `terminal_tail`. Never re-send into that terminal; reclaim it.
  - Optional `--spawn-keep` / `spawn.keep: true` (OSC 7577 resume/keep) probes `herdr-core` `hello` / `rpc.discover` capability before spawning; unsupported servers fail closed with `runtime_capability_unsupported` instead of silently dropping `keep`. Supported spawns expose `keep` in both the dispatch result and `core_status.keep`.
  - `herdr-mcp agent reclaim <task-id>` (or `herdr_mcp.agent.task.reclaim`) reclaims ONLY terminal tasks whose `herdr-core` terminal was spawned by this runtime and still carries matching `herdr_mcp_managed=true` + `herdr_mcp_task_id` labels; unmanaged user terminals are unconditionally refused. Generic `terminal.kill` is not exposed.
- **Unified receipt chain**: `dispatch`, `status`, `inbox`, `ack`, and `report` share one durable ledger and state machine across both runtimes:
  - Dispatching to `core:<t>` delivers via `herdr_mcp.core.terminals.send` (`force=false`, optional `expected_core_target`, durable idempotency, zero fallback to TUI).
  - Workers running inside Herdr app can still claim and report explicitly with `herdr-mcp agent report --task-id <id> --dispatch-id <id> --kind worker_done` (or `--kind heartbeat`), including when task identity was injected via `--inject-task-identity`.

### 4. Explicit `herdr-core` observation & messaging via `herdr_call`

From the same local `herdr-mcp` instance (whether `runtime.backend` is `tui` or `herdr-core`), call these five explicit methods via `herdr_call` (zero silent fallback to TUI; `runtime: "herdr-core"`, `terminal_ownership: "not_asserted"`):

- `herdr_mcp.core.status` — read-only negotiated `herdr-core` status, version, capabilities, and terminal counts.
- `herdr_mcp.core.terminals.list` — bounded terminal inventory (optional `all`, `labels`, `limit` <= 100).
- `herdr_mcp.core.terminals.get` — single terminal metadata (`terminal` required).
- `herdr_mcp.core.terminals.read` — bounded screen/history read (`terminal` required; `lines` <= 2000, `max_bytes` <= 262144; honest truncation).
- `herdr_mcp.core.terminals.send` — controlled asynchronous message send (`terminal` and `text` required, max 64 KiB UTF-8, NUL-free, `force` hard-locked `false`, `wait=true` rejected; optional `if` in `'idle'|'working'` and `expected_core_target`; `blocked` maps to `human_boundary_blocked`; honors `HERDR_MCP_READONLY=1` and `client_request_id` durable write-intent idempotency).

### 5. Explicit read-only terminal observation via `herdr_call` (tmux + Rex)

From the same local `herdr-mcp` instance (whether `runtime.backend` is `tui` or `herdr-core`), register local terminal endpoints explicitly in `config.json` under `terminals.tmux` and/or `terminals.rex` (`"<alias>": "<absolute-unix-socket-path>"`; unregistered sockets are never enumerated, one alias must never appear in both backends) and call these three read-only methods via `herdr_call` (`fallback_allowed: false` everywhere):

- `herdr_mcp.terminal.list` — bounded inventory across all registered tmux sockets and Rex endpoints, aggregated under one shared 15s deadline with bounded partial failures (optional `backend_instance`, `limit` <= 200). tmux uses `tmux -N -S <socket>` with fixed strict `-F` parsing so absent sockets never auto-start a server and deduplicates linked windows per `%pane_id` while preserving all `locations`; Rex enumerates `com.superlogical.terminal` blocks per session strictly read-only. Entries carry `backend_kind`, hashed `endpoint_identity`, generation-bound `terminal_ref` (`tmux_ref_v1:*` / `rex_ref_v1:*`), endpoint capabilities, and honest `nesting` state (`unknown`; never upgraded from `REX_BLOCK` env, cwd, or process names).
- `herdr_mcp.terminal.read` — bounded plain-text snapshot of one object (`target` as `tmux:%<pane_id>` / exact `tmux:<session>:<window>.<pane>` / canonical `rex:<session-id>/<block-id>` / exact `rex:<alias>/<session-label>/<block-label>`, or `terminal_ref`; optional `backend_instance`, `expected_generation`, `lines` <= 2000, `max_bytes` <= 262144). tmux reads `capture-pane` (`source` `'visible'|'history'`) stripped of ANSI/OSC with `complete`/`truncated`/`unavailable` honesty markers and `degraded_reason` for alternate-screen history without switching screens; Rex reads the bounded block snapshot. Stale references after a server restart are rejected.
- `herdr_mcp.terminal.search` — literal substring search over bounded plain-text snapshots (`query` required; optional `backend_instance`, `target`/`terminal_ref`, `expected_generation`, `case_sensitive`, `lines`, `max_bytes`, `max_matches` <= 200, `max_panes` <= 50). Without a target it aggregates every registered endpoint of both backends under the shared deadline; single-target searches route strictly to the matching backend with zero cross-backend fallback.

The namespace is strictly read-only and local-loopback-only: registered endpoints are visible to local loopback callers (including unauthenticated loopback `/mcp` and local Unix IPC CLI), while remote and Edge/relay callers are refused (`local_loopback_required`) before any idempotency ledger lookup. Write/input/mutation verbs anywhere in the namespace (`herdr_mcp.terminal.write`, `.send`, `.input`, `.run`, `.exec`, `.resize`, `.close`, `.split`, `.kill`, and any other non-read verb) are explicitly refused with `write_refused` before any backend process or socket is touched. tmux endpoint probing checks four `show-hooks` layers (global, session, window, pane) and refuses endpoints with configured `after-*` hooks on read commands (`tmux_hooks_present`; unreadable or unparseable hook output is `tmux_hook_check_failed`).

### 6. Cross-runtime addressing and pointer to `herdr-mcp` skill

- Keep runtime targets explicit: use `core:<terminal>` (for `herdr-mcp agent dispatch/inbox/status/ack`) or `<t>` (for `hc` / `herdr_mcp.core.*`), and `tui:<pane_id|agent>` or `<pane_id>` (for `herdr` / TUI dispatch). Never guess bare IDs across runtimes or silently fall back.
- For **Continuity**, **Work Memory**, **WebChat / ChatGPT**, and **BrowserPage** workflows, load the companion `herdr-mcp` skill (`~/.agents/skills/herdr-mcp/SKILL.md`) instead of duplicating those procedures here.

## Safety and coordination rules

- Use `--no-focus` for background work unless the user asked to switch context.
- Use `--current`, an explicit pane ID, or a unique agent name. Do not rely on another client's focused pane.
- Parse IDs from JSON responses. Do not derive them from sidebar order or examples.
- Do not close workspaces, tabs, panes, or sessions you did not create unless the user explicitly asked. Ordinary CLI/API closes do not inherit the TUI's last-pane confirmation. `workspace close --group` closes the primary workspace and its linked worktree workspaces; never add it merely to bypass `workspace_group_close_required`.
- Use `--trust-repository` only after the user has verified the repository. It grants per-request Git trust; it is not a routine retry for a failed worktree command.
- Client and server versions can differ after an update. Check `herdr status` before relying on new server features. A missing method is not permission to stop or upgrade a server.
- Never run `herdr server stop` from an active session unless the user explicitly intends to stop the server and its pane processes.
- Never kill the main Herdr process. Use named test sessions for experiments that need an isolated server.
- CLI server errors are JSON on stderr with exit status 1. CLI syntax errors exit with status 2.
