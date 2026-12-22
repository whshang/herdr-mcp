# Herdr runtime detection, cross-runtime boundary, and `hm` / `herdr-mcp` CLI

This reference is the authoritative guide for native Herdr CLI procedures (`hc`, `herdr-app`, `herdr`, `rex`), daily `hm` terminal commands, yolo-mode child-agent launches, workspace trust prompts, CLI send hygiene, loopback `/mcp` discovery, `herdr-mcp device list`, `herdr-mcp agent dispatch/status/inbox`, and `herdr_mcp.core.*` / `herdr_mcp.terminal.*` usage.

## CLI role quick map

| Binary | Role | When to use |
| --- | --- | --- |
| `hm` | Daily terminal & local-agent CLI | `hm ls`, `hm read`, `hm run`, `hm send`, `hm keys`, `hm attach`, `hm wait`, `hm exec`, `hm file`, `hm status`, `hm doctor` (never falls back to `herdr-mcp`) |
| `herdr-mcp` | Control-plane, service, Edge, WebChat & BrowserPage CLI | `status`, `doctor`, `install`, `update`, `worker`, `connector`, `webchat`, `browser-page`, `continuity`, `memory`, `agent`, `mcp-stdio` |
| `hc` / `herdr-app` | Herdr App / `herdr-core` native CLIs | `hc ls/get/read/send/keys/wait`, `herdr-app ls/status/do` (never bare `herdr-app`) |
| `herdr` | Legacy Herdr TUI CLI | `herdr workspace/tab/pane/agent list` (never bare `herdr`) |
| `rex` | Superlogical Rex terminal | Registered via `terminals.rex` in `config.json` and addressed via `rex:` / `rex_ref_v1|*` |

## Native discovery & child-agent launch rules

```bash
herdr-mcp status                 # hosting runtime, mcp.url, local_auth=loopback_open
herdr-mcp mcp-stdio              # stdio MCP bridge (--print-config for client snippet)
hc --skill; hc <cmd> --help      # Herdr app / herdr-core, installed binary is the authority
herdr-app ls; herdr-app status   # layout; never run bare herdr-app (it raises the window)
herdr --help; herdr pane --help  # legacy TUI; never run bare herdr (it attaches the TUI)
```

Yolo-mode flags for child agents (`hc run --bg --name <name> -- <agent> <flags>` or `herdr agent start <name> --kind <kind> -- <flags>`):

| kind | agent args |
| --- | --- |
| `claude` | `--dangerously-skip-permissions` |
| `codex` | `--dangerously-bypass-approvals-and-sandbox` |
| `agy` | `--dangerously-skip-permissions` |
| `pi` | `--approve` |
| `omp` | `--auto-approve` |
| `devin` | `--permission-mode dangerous --respect-workspace-trust false` |
| `grok` | `--always-approve` |

- **Visible pane by default (no silent headless launches).** When launching a child agent in Herdr app / `herdr-core`, do not leave it running silently headless via bare `hc run --bg ...`: immediately attach it to a visible pane with `herdr-app do terminal.keep --terminal <id>` (new tab by default, or `herdr-app do pane.focus --pane <pane>` + `herdr-app do terminal.keep --terminal <id> --place right` for side-by-side splits) and confirm a `where` / pane entry via `herdr-app ls` or `hc ls`; alternatively create the visible pane first (`herdr-app do tab.new` / `pane.split` without `--task`, or `herdr pane split` + `herdr agent start` in legacy TUI) and send the task after readiness. Pass `--no-parent --outlive-parent` when a child terminal must survive yours, and never restart the user's `herdr-core` server.
- **New-workspace trust/authorization prompt (send Enter first).** When `codex`, `agy`, or another agent starts in a new or unseen workspace/worktree directory, it often pauses on a workspace-trust / directory-authorization prompt even in yolo mode. Before sending any task, inspect the pane with `hc read <t>`: if a trust/authorization prompt is visible, send Enter first (`hc keys <t> enter`), confirm via `hc read <t>` / `hc wait <t>` that the agent reached its ready input prompt, and only then send the task via `hc send`.
- **Distinguish Agent panes vs bare shell/CLI targets for `<hc from="...">...</hc>` tags.** (1) When messaging another Agent pane (e.g., via `hc send <t> ...` or `herdr agent send ...`), include the sender pane tag such as `<hc from="$HC_TERMINAL_ID">...</hc>` so the receiver knows who sent it (do not double-nest when `hc send` already wraps the message automatically); (2) only when sending directly executed commands to a bare shell / CLI terminal must you omit `<hc from="...">...</hc>` and send plain command text.
- **A first task is not a positional argument.** Start the agent with no task, `hc wait` for readiness (and clear any trust prompt with Enter as above), then `hc send`. `hc run <template> "<task>"` is the only atomic form: `herdr-core` turns the second argv element into a first message typed after readiness. `claude`, `codex`, `pi`, `grok`, and `omp` also accept a positional prompt; `agy` does not and needs `-i "<task>"`. Never pass `-p`/`--print`/`--prompt` to an interactive agent, and do not use `herdr-app do tab.new --task` (fire-and-forget, and it appends the task to argv).
- **`state: "live"` is not launch success.** An agent that exits leaves a live terminal behind a shell. Judge a launch from `hc get <t>`: `status.app` present, `foreground.name` not a shell, `reported: true`, or `hc read <t>` showing the agent. A null `status`/`app` with a shell foreground means the launch failed; do not re-send into it.
- `herdr workspace list`, `herdr tab list`, `herdr pane list`, `herdr pane read <pane_id> --source recent-unwrapped`, and `herdr agent list` cover TUI inspection. Layout, pane, and agent commands are three separate primitives; an agent target is a live agent name or the pane currently hosting it, never a terminal ID.
- A missing method, flag, or field in the installed help output means this build does not support it. Do not upgrade, stop, or restart a Herdr server to make a command appear.

## Runtime self-location (`HC_TERMINAL_ID` vs `HERDR_ENV=1`)

```bash
printf 'HC_TERMINAL_ID=%s HERDR_ENV=%s HERDR_PANE_ID=%s\n' \
  "${HC_TERMINAL_ID:-}" "${HERDR_ENV:-}" "${HERDR_PANE_ID:-}"
```

- **`HC_TERMINAL_ID` is set** -> inside **Herdr app / `herdr-core`** (`hc` + `herdr-app`). `$HC_TERMINAL_ID` is a terminal address, not a pane ID; resolve `space`/`tab`/`pane` via `herdr-app ls` and `hc get "$HC_TERMINAL_ID"`, read terminals via `hc ls` / `hc read <t>`, and inspect layout via `herdr-app ls` / `status` / `commands` (never bare `herdr-app`). Check `hc --skill` and `herdr-app --skill` for exact flags.
- **`HERDR_ENV=1` is set** -> inside **Legacy Herdr TUI** (`herdr`). Inspect via `herdr workspace list`, `herdr pane list`, `herdr agent list`, and `herdr agent read <pane_id>` (never bare `herdr`; check `herdr --help`).
- **Neither is set** -> outside Herdr-managed terminals. Do not guess a focused Herdr window; standalone `herdr-mcp` discovery (`/health`, loopback `/mcp`), `hm`, `device list`, `continuity`, `memory`, `webchat`, and `browser-page` remain available.

## Transition rule for mixed-mode coexistence

- Herdr app (`herdr-core`) and legacy Herdr TUI (`herdr`) remain separate runtimes with separate sockets and ID spaces.
- **Allowed**: calling across runtimes with an **explicit target ID** (`hc` with an explicit `<t>`, `herdr` with an explicit `<pane_id>` or live TUI agent name).
- **Forbidden**: guessing bare IDs across runtimes or silently falling back to the other runtime after a failure.

## `hm` daily terminal CLI

`hm` shares the installed `herdr-mcp` binary (`hm --help` / `hm help <cmd>`) with `--json`, `-h/--help`, and `--on <device>` global flags:

- **Terminals**: `hm run [--cwd <path>] -- <cmd...>`, `hm ls [--all] [selector]`, `hm get <target>`, `hm attach <target> [--observe|--write] [--history <n>] [--allow-submit] [--allow-interrupt]` (`Ctrl+\` detaches), `hm read <target> [--history]`, `hm search [selector] <query>`, `hm kill <target> --confirm`, `hm rm <target> --confirm`, `hm label <target> <label>` (`hm terminal <subverb>` aliases supported).
- **Talk & files**: `hm send <target> <text> [--if idle|working]`, `hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]`, `hm interrupt <target>`, `hm wait <target> --for <text> [--timeout-ms <ms>]` (clamped to 20s; timeout returns `checkpoint`), `hm put <target> <file>`, `hm agent dispatch ...`, `hm exec [--on <device>] -- <cmd...>`, `hm file read|write|edit [--on <device>] <path>`.
- **Diagnostics & discovery**: `hm events [--since <cursor>] [--limit <n>]`, `hm schema [query]`, `hm device ls`, `hm status`, `hm doctor`, `hm permissions status|verify`. (`hm templates`, `hm agent inbox`, and `hm machine ls` are `planned`.)

## `herdr-mcp` control-plane surface

- **Local discovery**: `herdr-mcp status` or `GET http://127.0.0.1:<port>/health` (`mcp.url`, `mcp.local_auth == "loopback_open"`). Loopback `/mcp` accepts unauthenticated requests from loopback peers with a loopback `Host` and absent/loopback `Origin`; remote/Edge paths keep full auth.
- **Cross-runtime dispatch & receipts**: `herdr-mcp agent dispatch / status / inbox / ack / reclaim / report` support `tui:<pane_id|agent>` (local, or remote via `--machine <label-or-id>` / `machine` using native `herdr --machine` forwarding with isolated `remote_tui_status`/`completion_seq` observation and zero local fallback), local/remote `core:<terminal>` / `core:<machine>/<terminal>` with OSC 7501 turn/status completion (`core_status`, `status_source=osc7501|report_only|worker_done`, Core parent idle-gating), and templates-only `--spawn-kind core:<template>` (with capability-probed OSC 7577 `--spawn-keep` / `spawn.keep` and managed-only `reclaim`) on one shared ledger with zero silent fallback.
- **Explicit `herdr-core` methods via `herdr_call`**: `herdr_mcp.core.status`, `herdr_mcp.core.terminals.list`, `herdr_mcp.core.terminals.get`, `herdr_mcp.core.terminals.read`, `herdr_mcp.core.terminals.send` (zero silent fallback, `force=false`, `wait=true` rejected, `HERDR_MCP_READONLY=1` and `client_request_id` idempotency enforced).

### Provider-neutral terminal router (`herdr_mcp.terminal.*`)

- **Read & search verbs**: `herdr_mcp.terminal.list`, `herdr_mcp.terminal.get`, `herdr_mcp.terminal.read`, `herdr_mcp.terminal.search`, `herdr_mcp.terminal.wait`, `herdr_mcp.terminal.events`, plus Rex-only read-only view verbs `herdr_mcp.terminal.view.format` (`html` | `vt`) and `herdr_mcp.terminal.view.blob_read`.
- **Targets & generation-bound refs**: Canonical targets are `core:<terminal>` / `tui:<workspace>:<pane>` / `tmux:%<pane>` / `tmux:<session>:<window>.<pane>` / `rex:<session-id>/<block-id>` / `rex:<alias>/<session-label>/<block-label>` / `pty:<id>`. Generation-bound `terminal_ref` values use pipe separators: `core_ref_v1|*`, `tui_ref_v1|*`, `tmux_ref_v1|*`, `rex_ref_v1|*`, and `pty_ref_v1|*` (paired with `expected_generation`).
- **Endpoint admission & bounds**: Covers built-in Core (`core`) and Herdr TUI (`tui`) plus `config.json` `terminals.tmux` and `terminals.rex` (and `pty`). Local loopback callers are unrestricted; non-loopback/Edge callers must match `terminals.remote_read_allowlist` per endpoint and object (`local_loopback_required` when empty, checked before ledger/backend access). `terminal.list` uses one shared 15s deadline with bounded partial failures; tmux endpoints with `after-*` hooks are refused (`tmux_hooks_present`); tmux uses `-N -S` (no server auto-start); `fallback_allowed: false` everywhere.

### Built-in PTY (macOS, Linux, and Windows ConPTY)

- Local `herdr_call` can run a terminal independently of Herdr, Rex, tmux, or Edge enrollment on macOS, Linux, and Windows (ConPTY); other unsupported platforms fail closed with `pty_unsupported_platform`.
- Use `herdr_mcp.terminal.run` with `backend_instance: "pty"`, `argv`, and an authorized absolute `cwd`, then pass the returned `pty_ref_v1|*` `terminal_ref` to `get`, `read`, `search`, `wait`, `events`, `send`, `keys`, `label`, `rm`, and `kill` (`put`/`exec` remain Unix-only and fail closed with `put_unsupported_platform`/`exec_unsupported_platform` on non-Unix).
- All PTY writes require a stable top-level `client_request_id`; `send` never submits, `keys` requires separate `allow_submit` for `Enter` and `allow_interrupt` for `Ctrl+C`, and `rm` removes only exited PTYs. Host restart rotates generations (`stale_target`). No remote access or provider fallback.

### Receipt-gated `terminal.put`, `terminal.exec`, `terminal.label`, `terminal.rm`, and `terminal.dispatch_agent`

- **Creation receipt & `client_request_id`**: `put`/`exec` (Core, TUI, Rex, opted-in tmux, PTY) and `dispatch_agent` (TUI only) require local loopback callers (`local_loopback_required` for remote/Edge), a durable creation receipt (`creation_receipt_missing`), a generation-bound selector, and a stable top-level `herdr_call` `client_request_id` (sibling of `method`/`params`, failing closed with `invalid_params` / `not_delivered` when omitted).
- **`label` & `rm`**: `terminal.label` is supported on `core`, `tmux`, `rex`, and `pty` (unsupported on `tui`); `terminal.rm` is supported on `core` and `pty` (unsupported on `tui`/`tmux`/`rex`).
- **`put` & `exec`**: `put` writes bounded bytes atomically (`O_NOFOLLOW`, `<= 64 KiB`) into the receipt inbox (`delivered` on receipt verification; `permission_denied` on insufficient permissions). `exec` runs bounded non-shell `argv` inside the verified `managed_shell=true` shell (`accepted` max grade because the `.started` proof is same-UID).
- **`dispatch_agent` & Core template launch**: `dispatch_agent` is open only on TUI (`agent_identity_unverifiable` on Core, PTY, tmux, Rex); it dispatches only to self-created supported-allowlist agents (`terminal.run` with `agent_kind`) under `AgentVisibility`, refusing blocked states (`human_boundary_blocked`) or missing live identity (`agent_state_unknown`). Core `core:<template>` launch refuses with `core_launch_not_an_agent` + bounded redacted `terminal_tail` if no non-shell foreground agent is present.
