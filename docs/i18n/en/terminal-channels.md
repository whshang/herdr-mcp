# Terminal Channels & Standalone Mode

*herdr-mcp 1.5 is not bound to any single terminal: it installs and runs standalone, and connects to Herdr App (`herdr-core`), Herdr TUI, Rex, or tmux on demand.*

> **Version note:** The current Cargo package version is `1.4.1`, and `1.5` is the upcoming release on `main`. Every technical behavior on this page is verified against the current `main` source code.

## Standalone General Service: `runtime.backend` & `workspace_roots`

`herdr-mcp` installs and runs by itself with zero terminal software required. In `~/.config/herdr-mcp/config.json`, `runtime.backend` accepts three explicit values and never falls back silently between them:

| `runtime.backend` value | Role | When to use |
| --- | --- | --- |
| `none` | **Standalone mode** | No terminal runtime installed, or only registered read-only `tmux` / `rex` endpoints |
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

Validation rules:

- `workspace_roots` entries must be non-empty, absolute, `..`-free, existing canonical directories;
- `HOME` itself and its ancestors, secret paths, and macOS TCC-protected folders (`Documents`, `Desktop`, `Downloads`) are rejected;
- **15 of 18 public tools run locally without any terminal**: `herdr_methods`, `herdr_inspect`, `herdr_call`, `herdr_fs_read`, `herdr_fs_list`, `herdr_fs_grep`, `herdr_fs_image`, `herdr_fs_write`, `herdr_fs_edit`, `herdr_fs_patch`, `herdr_git`, `herdr_exec`, `herdr_exec_start`, `herdr_exec_read`, and `herdr_exec_kill`;
- Only the 3 legacy pane/agent lifecycle tools (`herdr_prompt`, `herdr_since`, `herdr_skill`) return `terminal_runtime_not_configured`;
- Even in `none` mode, if `terminals.tmux` or `terminals.rex` registers local endpoints, `herdr_call` still serves read-only `herdr_mcp.terminal.list`, `herdr_mcp.terminal.get`, `herdr_mcp.terminal.read`, and `herdr_mcp.terminal.search`.

## Provider-Neutral Entry: `herdr_mcp.terminal.*`

All terminal channels share one router under the `herdr_mcp.terminal.*` namespace with explicit target prefixes:

- **Read-only verbs**: `herdr_mcp.terminal.list`, `herdr_mcp.terminal.get`, `herdr_mcp.terminal.read`, `herdr_mcp.terminal.search` (fan-out aggregation shares a `15`-second deadline; single-endpoint failure degrades to a partial result, while single-target calls fail closed; `terminal.get` returns one target's metadata and generations without reading bodies);
- **Receipt-gated write verbs**: `herdr_mcp.terminal.run`, `herdr_mcp.terminal.send`, `herdr_mcp.terminal.keys`, `herdr_mcp.terminal.kill`;
- **Explicit target prefixes**: `core:<address>`, `tui:<w:p>`, `rex:<session>/<block>`, `tmux:%<pane>` or `tmux:<session>:<window>.<pane>`;
- **Generation-bound references**: `core_ref_v1|*`, `tui_ref_v1|*`, `rex_ref_v1|*`, `tmux_ref_v1|*` pin endpoint identity and generation before writes so restarted or replaced panes are never targeted by mistake;
- **Zero silent fallback**: error responses keep `fallback_allowed: false` and never switch providers automatically;
- **Single-machine scope**: non-empty `machine` parameters on `herdr_mcp.terminal.*` are rejected (`cross_machine_unsupported`). Multi-machine routing lives at the Cloudflare Edge layer via `device_id` (see [Multi-device fleet control](existing-worker-connect.md)).

## Four-Provider Capability Matrix

Supported verbs reflect each provider's actual protocol and receipt guarantees. Any write verb without proven receipts fails closed with `write_refused`:

| Terminal channel | Target prefix / registration | `list` / `get` / `read` / `search` | `run` | `send` | `keys` | `kill` |
| --- | --- | --- | --- | --- | --- | --- |
| **Herdr App / `herdr-core` (`hc`)** | `core:<address>` (built-in Core socket discovery) | Supported | Supported (explicit `argv` & `cwd`, writes creation receipt) | Supported (only terminals created by this runtime via `terminal.run` with creation receipt, else `creation_receipt_missing`; requires `if` condition) | Supported (only receipt-owned terminals; submit keys require `allow_submit: true`, interrupt keys require `allow_interrupt: true`) | Supported (only receipt-owned terminals; local loopback only, requires `client_request_id`) |
| **Herdr TUI** | `tui:<w:p>` (built-in `herdr.sock`) | Supported | `write_refused` | `write_refused` | `write_refused` | `write_refused` |
| **Superlogical Rex** | `rex:<session>/<block>` (registered in `terminals.rex`) | Supported | Supported (shell flavor spawn, writes creation receipt) | Supported (only blocks created by this runtime via `terminal.run` with creation receipt, else `creation_receipt_missing`; no `if` primitive, requires explicit `backend_instance`) | `write_refused` | `write_refused` |
| **tmux (`3.3` or newer)** | `tmux:%<pane>` (registered in `terminals.tmux`) | Supported | Supported (managed creation with creation receipt, `-N -S <socket>`) | Supported (only panes created by this runtime via `terminal.run` with creation receipt, else `creation_receipt_missing`) | Supported (only panes created by this runtime via `terminal.run` with creation receipt; submit keys require `allow_submit: true`, interrupt keys require `allow_interrupt: true`) | Supported (only panes created by this runtime via `terminal.run` with creation receipt, else `creation_receipt_missing`) |

Additional notes:

- **Legacy Herdr TUI workflow**: When `runtime.backend` is `tui`, `herdr_prompt`, `herdr_since`, and `herdr_skill` continue operating on the TUI workspace/pane model; inside the new `herdr_mcp.terminal.*` router, TUI exposes read-only verbs only.
- **Superlogical Rex protocol & receipt boundary**: Connects via `rex.control.v1` WebSocket at `/api/control` over the registered Unix socket (API revisions `12`–`24`). `terminal.send` enforces the same creation-receipt gate as tmux: only blocks created by this runtime via `terminal.run` with a durable creation receipt can be written, while pre-existing user blocks or labeled blocks fail closed with `creation_receipt_missing` before connecting (labels never authorize writes). Because Rex has no conditional `if` send primitive, `terminal.send` also requires an explicit `backend_instance`.
- **tmux safety boundary**: Only registered local sockets are touched; `-N -S <socket>` prevents auto-starting an absent server; four-scope `after-*` hook inspection runs before access and refuses endpoints with `tmux_hooks_present` when forbidden hooks exist.

## Registering External Terminals & Remote Admission

`tmux` and `Rex` sockets are never scanned globally; register them explicitly in `~/.config/herdr-mcp/config.json`:

```json
{
  "runtime": {
    "port": 8772,
    "backend": "herdr-core"
  },
  "terminals": {
    "tmux": {
      "work": "/tmp/tmux-1000/default"
    },
    "rex": {
      "main": "/path/to/rex/server.sock"
    },
    "remote_read_allowlist": {
      "work": {
        "objects": ["*"]
      }
    }
  }
}
```

Remote and Edge caller admission rules:

- **Local loopback callers**: Admitted for all supported `herdr_mcp.terminal.*` verbs;
- **Non-loopback / Edge-relayed read calls** (`terminal.list`, `terminal.get`, `terminal.read`, `terminal.search`): Require a matching entry in `terminals.remote_read_allowlist`; empty by default, failing closed with `local_loopback_required`;
- **Edge-relayed write calls**: Receipt-gated `terminal.run`, `terminal.send`, and `terminal.keys` are admitted from Edge/relay callers; `terminal.kill` remains local-loopback-only (`local_loopback_required`);
- **Explicit Core observation reads**: `herdr_mcp.core.status`, `herdr_mcp.core.terminals.list`, `herdr_mcp.core.terminals.get`, and `herdr_mcp.core.terminals.read` are admitted for Edge callers without `remote_read_allowlist`;
- **`none` mode and writes**: Under `runtime.backend` = `none`, `terminal.run`, `terminal.send`, `terminal.keys`, and `terminal.kill` return `terminal_runtime_not_configured`, while read-only queries against registered `tmux` / `rex` endpoints still work.

## Next Steps

- Standalone setup and backend switching: [Manual install](install.md)
- Full config schema and commands: [CLI reference](cli-reference.md)
- Protocols and OS boundaries: [Platform support matrix](platform-support-matrix.md)
- Diagnose `terminal_runtime_not_configured` or `write_refused`: [Troubleshooting](troubleshooting.md)
