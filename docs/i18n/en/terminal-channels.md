# Terminal Channels & Standalone Mode

*herdr-mcp 1.7.0 is a general service across modern terminal channels—no longer tied to Herdr TUI: it installs standalone and drives built-in `pty`, Herdr App (`herdr-core`), Herdr TUI, Rex, and tmux with honest result grades.*

> **Version note:** Cargo package version `1.7.0`. Every technical behavior on this page is verified against the current `main` source code (`TERMINAL_VERB_DESCRIPTORS` in `crates/herdr-mcp/src/terminal_router.rs`, `crates/herdr-mcp/src/pty_terminal.rs`, `crates/herdr-mcp/src/config.rs`, and `crates/herdr-mcp/src/runtime_adapter.rs`).

## Standalone General Service: `runtime.backend` & `workspace_roots`

`herdr-mcp` installs and runs by itself with zero external terminal software required. In `~/.config/herdr-mcp/config.json`, `runtime.backend` accepts three explicit values and never falls back silently between them:

| `runtime.backend` value | Role | When to use |
| --- | --- | --- |
| `none` | **Standalone mode (no legacy primary terminal)** | No `tui` or `herdr-core` primary runtime; uses `workspace_roots`, local built-in `pty` (macOS/Linux/Windows), and explicitly registered `tmux` / `rex` endpoints |
| `herdr-core` | **Herdr App (`hc`) mode** | Uses the `herdr-core` socket as the primary backend |
| `tui` | **Herdr TUI mode** | Uses legacy `herdr` CLI and `herdr server` persistent workspaces |

On a fresh install, `herdr-mcp` selects `tui` only when a local `herdr` executable is found on `PATH`; otherwise it writes `none`.

In `none` mode, declare allowed project directories under `workspace_roots` in `config.json`:

```json
{
  "runtime": {
    "port": 8772,
    "backend": "none"
  },
  "workspace_roots": [
    "/path/to/your-project"
  ]
}
```

What works in `none` mode:

- `workspace_roots` entries must be non-empty, absolute, `..`-free, existing canonical directories (`HOME` root and its ancestors, secret paths, and macOS TCC-protected folders `Documents`, `Desktop`, `Downloads` are rejected);
- **15 of 18 public tools run locally without any terminal**: `herdr_methods`, `herdr_inspect`, `herdr_call`, `herdr_fs_read`, `herdr_fs_list`, `herdr_fs_grep`, `herdr_fs_image`, `herdr_fs_write`, `herdr_fs_edit`, `herdr_fs_patch`, `herdr_git`, `herdr_exec`, `herdr_exec_start`, `herdr_exec_read`, and `herdr_exec_kill`;
- Only the `3` legacy pane/agent lifecycle tools (`herdr_prompt`, `herdr_since`, `herdr_skill`) return `terminal_runtime_not_configured`;
- **Built-in `pty` (macOS/Linux/Windows)**: works locally under `none` and is included in bare local `herdr_mcp.terminal.list` (other unsupported platforms report `pty_unsupported_platform`);
- **Registered `tmux` / `rex` endpoints (`RexNone`)**: under `none`, explicitly registered `terminals.rex` and `terminals.tmux` endpoints keep the read and write verbs declared for each provider in the matrix below; `tmux` writes still require `terminals.tmux_write_opt_in`. Bare `terminal.list` and `terminal.search` fan out only to registered `tmux`/`rex` endpoints (plus `pty` on macOS/Linux/Windows for `list`), with built-in Core/TUI disabled.

**Tightening note (`none_terminal_endpoint_admission`)**: `none` means no legacy primary terminal, never an open backdoor to Core or TUI:

- Reserved built-in selectors (`backend_instance` equal to `core` or `tui`, `target` starting with `core:` or `tui:`, `terminal_ref` starting with `core_ref_v1|` or `tui_ref_v1|`) are always rejected with `terminal_runtime_not_configured` under `none`—even if an external alias collides with `core` or `tui`;
- Bare/unselected `read`, `get`, `run`, `send`, `keys`, or `kill` calls, unregistered aliases, and calls against empty registered inventories return `terminal_runtime_not_configured` (unselected writes fail before reading config);
- `herdr_methods` uses the same admission function, so method discovery matches request routing.

## Provider-Neutral Entry: `herdr_mcp.terminal.*`

All five terminal providers share one router under `herdr_mcp.terminal.*` (also exposed locally via the `hm` daily terminal CLI, e.g. `hm ls`, `hm read`, `hm run`, `hm send`, `hm keys`, `hm attach`, `hm wait`):

- **Read verbs**: `list`, `get`, `read`, `search`, `wait`, and `events` (fan-out aggregation shares a `15`-second deadline; single-endpoint failure degrades to a partial result, while single-target calls fail closed; `terminal.get` returns one target's metadata and generations without reading bodies);
- **Write verbs**: `run`, `send`, `keys`, `kill`, `label` (supported by `herdr-core`, `tmux`, `rex`, and `pty`), `rm` (`herdr-core` and `pty`), `put`, `exec` (all five providers), and `dispatch_agent` (`tui` only). Whenever `put`, `exec`, or `dispatch_agent` supplies a target selector (`target`, `terminal_ref`, `backend_instance`, or `expected_generation`), the call requires a stable top-level `herdr_call` `client_request_id` (sibling of `method` and `params`, not nested inside `params`), failing closed with `invalid_params` / `not_delivered` when omitted;
- **Explicit target prefixes**: `core:<address>`, `tui:<w:p>`, `tmux:%<pane>` (or `tmux:<session>:<window>.<pane>`), `rex:<session>/<block>`, and `pty:<id>`;
- **Generation-bound references**: `core_ref_v1|*`, `tui_ref_v1|*`, `tmux_ref_v1|*`, `rex_ref_v1|*`, and `pty_ref_v1|*` pin endpoint identity and generation before mutations so restarted or replaced panes are never targeted by mistake;
- **Honest result grades**: router settlement (`settle_write_outcome`) distinguishes `delivered` (`ok: true`, confirmed execution/receipt) from `accepted` (`ok: false`, `code: "delivery_accepted"`, `delivery_state: "accepted"`, `retryable: false`, `fallback_allowed: false`—the backend accepted the RPC but cannot prove completion) and `unknown` / `not_delivered` (`ok: false`, never auto-retried). Callers receiving `accepted` or `unknown` must inspect live state instead of assuming success or blindly repeating writes;
- **Zero silent fallback & single-machine scope**: error responses keep `fallback_allowed: false`, and non-empty `machine` parameters are rejected (`cross_machine_unsupported`). Multi-machine routing lives at the Cloudflare Edge layer via `device_id` (see [Multi-device fleet control](existing-worker-connect.md)).

## Provider × Verb Capability Matrix

This matrix reflects `TERMINAL_VERB_DESCRIPTORS` in `crates/herdr-mcp/src/terminal_router.rs` (shared by `terminal.list`, `herdr_methods`, and `herdr_inspect`):

| Verb | `herdr-core` (`core:`) | `tui` (`tui:`) | `tmux` (`tmux:`) | `rex` (`rex:`) | `pty` (`pty:`) |
| --- | --- | --- | --- | --- | --- |
| `list` | `read` | `read` | `read` | `read` | `read` |
| `read` | `read` | `read` | `read` | `read` | `read` |
| `search` | `read` | `read` | `read` | `read` | `read` |
| `run` | `write: delivered` | `write: accepted` | `write: delivered` | `write: delivered` | `write: delivered` |
| `send` | `write: delivered` | `write: accepted` | `write: delivered` | `write: delivered` | `write: delivered` |
| `keys` | `write: delivered` | `write: accepted` | `write: delivered` | `write: accepted` | `write: delivered` |
| `kill` | `write: delivered` | `write: accepted` | `write: delivered` | `write: accepted` | `write: delivered` |
| `wait` | `read` | `read` | `read` | `read` | `read` |
| `events` | `read` | `read` | `read` | `read` | `read` |
| `label` | `write: delivered` | `unsupported` | `write: delivered` | `write: delivered` | `write: delivered` |
| `rm` | `write: delivered` | `unsupported` | `unsupported` | `unsupported` | `write: delivered` |
| `get` | `read` | `read` | `read` | `read` | `read` |
| `put` | `write: delivered` | `write: delivered` | `write: delivered` | `write: delivered` | `write: delivered` |
| `exec` | `write: accepted` | `write: accepted` | `write: accepted` | `write: accepted` | `write: accepted` |
| `dispatch_agent` | `unsupported` | `write: delivered` | `unsupported` | `unsupported` | `unsupported` |
| `view.format` | `unsupported` | `unsupported` | `unsupported` | `read` | `unsupported` |
| `view.blob_read` | `unsupported` | `unsupported` | `unsupported` | `read` | `unsupported` |

In `terminal.list`, `herdr_methods`, and `herdr_inspect`, `delivery_state_max` reports the protocol upper bound for a write verb, not current endpoint availability—check `capabilities` for live availability (for example, unopted `tmux` write verbs report `unavailable`).

### Provider details & safety boundaries

- **Built-in PTY (`pty`, macOS / Linux Unix PTY & Windows ConPTY)**:
  - Supported on macOS, Linux, and Windows (`pty_terminal::SUPPORTED`); **other unsupported platforms refuse PTY calls with `pty_unsupported_platform`**. Local loopback only (`local_loopback_required` for remote/Edge callers). (`put`/`exec` remain Unix-only and fail closed with `put_unsupported_platform`/`exec_unsupported_platform` on non-Unix.)
  - Bounded in-process host: max `32` concurrent terminals, `2000` history lines / `256 KiB` buffer per terminal, stopped cleanly on host shutdown; host restart rotates `ptygen_*` so old `pty_ref_v1|*` references fail with `stale_target`.
  - `run` requires `backend_instance: "pty"`, `argv` (`1`–`64` non-NUL strings, up to `32 KiB` total; omitted when `managed_shell: true`), and an authorized `cwd`, writing a `pty_creation_receipt`. Writes (`send`, `keys`, `kill`, `label`, `rm`, `put`, `exec`) require a generation-bound `terminal_ref`; `keys` requires `allow_submit: true` for `Enter` (`submit_key_authorization_required`) and `allow_interrupt: true` for `C-c` / `Ctrl+C` (`interrupt_key_authorization_required`). `put` delivers bounded bytes atomically to a per-receipt inbox (`O_NOFOLLOW`), `exec` runs bounded `argv` in a verified `managed_shell=true` shell (`shell_busy`/`shell_state_unknown` fail closed before input), and `dispatch_agent` is unsupported (`agent_identity_unverifiable`): a PTY child is arbitrary caller-controlled code, so no OS fact proves it is the declared supported agent).
  - `wait`: waits on `text` (`1`–`512` bytes without NUL) and/or `state: "exited"` up to `timeout_ms` (`0`–`15000`, default `1000`); serialized one wait at a time; supports request cancellation (`request_cancelled`); returns `wait.outcome` (`matched`, `state_reached`, `exited`, or `checkpoint`) and sets `observation_gap: true` when snapshots are truncated/incomplete (never falsely reports `matched` on truncated history).
  - `events`: incremental observation using the shared `toc1.<base64url>` cursor (`schema_version: 1`, max `2048` bytes, `limit` `1`–`100`, default `50`), emitting `baseline`, `state_changed`, `output_changed`, `label_changed`, `removed`, and `observation_gap`; rejects foreign cursors (`invalid_cursor`) and mismatched generations (`stale_cursor`).
  - `label`: sets or clears (`null` or `1`–`128` byte non-control string) a durable label gated by creation receipt (`creation_receipt_missing`), projected on `list`, `get`, `wait`, and `events`.
  - `rm`: removes an **exited** PTY entry and bounded history after checking the creation receipt and draining the reader (`2`s bound); refuses live PTYs with `terminal_not_finished` and never implicitly kills.
- **tmux (`3.3` or newer, write off by default)**:
  - Writes (`run`, `send`, `keys`, `kill`) are **disabled by default** in 1.5. Without explicit opt-in, every write fails closed with `write_opt_in_required` (regardless of `target`, `backend_instance`, or `terminal_ref`), and provider capabilities report write verbs as `unavailable` (`write_opt_in: false`).
  - Opt in per registered alias using `terminals.tmux_write_opt_in` in `config.json` (see example below; also called out in [Runtime upgrades](runtime-self-upgrade.md)).
  - Still enforces `-N -S <socket>`, four-scope `after-*` hook checks (`tmux_hooks_present`), creation-receipt gating on `send`/`keys`/`kill` (`creation_receipt_missing`), and `allow_submit: true` / `allow_interrupt: true` on `keys`.
- **Herdr TUI (`tui`)**:
  - `run` requires `backend_instance: "tui"`, an explicit non-empty `workspace_id`, and non-empty string `argv[]` (`invalid_params` otherwise), creates a tab (`focus: false`), persists `terminal_tui_creation_receipt`, and sends the command text.
  - **Best grade is `accepted`**: every TUI write settles with `ok: false`, `code: "delivery_accepted"`, `delivery_state: "accepted"`, `retryable: false`, `fallback_allowed: false` (plus `creation_receipt_op_id`), because TUI RPCs do not confirm execution completion.
  - **Replaced-pane fencing**: `send`, `keys`, and `kill` match the active creation receipt across all five identity fields (`pane_id`, hashed `socket`, `endpoint_generation`, `object_generation`, and `terminal_id`). If TUI restarts or replaces the pane (even reusing the same `pane_id`), writes fail closed with `creation_receipt_missing` (`delivery_state: "not_delivered"`) and send zero RPCs to the replacement pane.
  - When `runtime.backend` is `tui`, legacy `herdr_prompt`, `herdr_since`, and `herdr_skill` continue operating on the TUI workspace/pane model.
- **Herdr App / `herdr-core` (`hc`)**:
  - Supports `list`/`get`/`read`/`search` plus `delivered`-graded `run`, `send` (requires `if` condition), `keys` (`allow_submit: true` / `allow_interrupt: true`), `kill` (local loopback only, requires `client_request_id`), and `rm` on receipt-owned terminals; `dispatch_agent` is unsupported (`agent_identity_unverifiable`) because `herdr-core` provides no authoritative live agent identity.
- **Superlogical Rex (`rex`)**:
  - Connects via `rex.control.v1` WebSocket at `/api/control` over the registered Unix socket (API revisions `12`–`24`). `run` and `send` settle as `delivered`; `keys` and `kill` settle as `accepted` (`delivery_accepted`). `send`, `keys`, and `kill` require both a durable creation receipt (`creation_receipt_missing` on pre-existing or merely labeled blocks) and an explicit `backend_instance`. Read-only styled snapshots (`view.format` with `format: "html" | "vt"`, `plain_text: false`) and truncated pagination (`view.blob_read`) bind the same `rex_ref_v1` and `object_generation` without altering plain-text `terminal.read`.

## Registering External Terminals & Remote Admission

`tmux` and `Rex` sockets are never scanned globally; register them explicitly in `~/.config/herdr-mcp/config.json` (add writable tmux aliases to `tmux_write_opt_in` only when you intend to allow writes):

```json
{
  "runtime": {
    "port": 8772,
    "backend": "herdr-core"
  },
  "terminals": {
    "tmux": {
      "default": "/tmp/tmux-501/default"
    },
    "tmux_write_opt_in": [
      "default"
    ],
    "rex": {
      "main": "/path/to/rex/server.sock"
    },
    "remote_read_allowlist": {
      "default": {
        "objects": ["*"]
      }
    }
  }
}
```

Remote and Edge caller admission rules:

- **Local loopback callers**: Admitted for all supported `herdr_mcp.terminal.*` verbs (including `pty`);
- **Non-loopback / Edge-relayed read calls** (`terminal.list`, `terminal.get`, `terminal.read`, `terminal.search`): Require a matching entry in `terminals.remote_read_allowlist`; empty by default, failing closed with `local_loopback_required`;
- **Edge-relayed write calls**: Receipt-gated `terminal.run`, `terminal.send`, and `terminal.keys` are admitted for Core/TUI/Rex/opted-in tmux; `terminal.kill`, `terminal.rm`, `terminal.put`, `terminal.exec`, `terminal.dispatch_agent`, and all `pty` operations stay local-loopback-only (`local_loopback_required`);
- **Explicit Core observation reads**: `herdr_mcp.core.status`, `herdr_mcp.core.terminals.list`, `herdr_mcp.core.terminals.get`, and `herdr_mcp.core.terminals.read` are admitted for Edge callers without `remote_read_allowlist`;
- **`none` mode admission**: Under `runtime.backend` = `none`, built-in `pty` (macOS/Linux/Windows) and explicitly registered `tmux` / `rex` endpoints retain their supported capabilities (`tmux` writes still require `tmux_write_opt_in`), while `core:` / `tui:` selectors and bare/unregistered calls return `terminal_runtime_not_configured`.

## Next Steps

- Standalone setup and backend switching: [Manual install](install.md)
- Single-process service migration & 1.5 upgrade notes: [Runtime upgrades](runtime-self-upgrade.md)
- Full config schema and commands: [CLI reference](cli-reference.md)
- Protocols and OS boundaries: [Platform support matrix](platform-support-matrix.md)
- Diagnose `terminal_runtime_not_configured`, `write_opt_in_required`, or `delivery_accepted`: [Troubleshooting](troubleshooting.md)
