# Architecture & Design Principles

*Let a Web model drive a standalone local service safely and plug into modern terminal channels on demand.*

The goal of herdr-mcp is not "put a workstation shell on the public Internet." It separates **planning, deterministic local execution, optional terminal channels, and public routing** into explicit ownership boundaries:

- **Web AI (planner)**: Holds the full conversation context, owns goals and decisions, invokes deterministic tools directly, and delegates to local agents only when independent reasoning helps;
- **Cloudflare Edge (public entry)**: Provides a stable HTTPS OAuth / MCP endpoint and explicit `device_id` routing with zero open inbound workstation ports;
- **herdr-mcp (standalone local service)**: Runs under `runtime.backend` (`none` | `herdr-core` | `tui`); in `none` mode it serves files, Git, and native execution via `workspace_roots`, while `herdr_mcp.terminal.*` unifies pluggable terminal channels;
- **Browser extension (optional return loop)**: Adds the Chrome Side Panel Control Center, ID-free cross-session handoff, and multi-provider WebChat orchestration; standard MCP works without it.

```text
ChatGPT / Claude / Grok / MCP Client
      │ MCP + OAuth (HTTPS)
      ▼
Cloudflare Edge (OAuth · device_id routing)
      │ authenticated outbound WSS link
      ▼
herdr-mcp local service (18 public tools · safety gates · durable ledger)
      ├── workspace_roots: files / Git / native exec (works in none mode)
      ├── herdr_mcp.terminal.*: built-in pty: (macOS/Linux/Windows) + core: / tui: / rex: / tmux:
      └── Native Messaging (0600 socket) ──► optional browser extension
```

## Design Principles

1. **Keep planning in the Web AI**: The planner has the broadest context and decides what to read, what to run directly, and when to delegate.
2. **Keep deterministic work direct**: File reads, `git status`, small patches, and unit tests run directly via deterministic tools without waking another coding agent.
3. **Standalone core, pluggable channels**: Works with zero terminal runtimes installed; when channels are enabled, routing uses explicit prefixes with zero silent fallback.
4. **Truth lives in local state, not chat prose**: Code and diffs live in Git, exec logs and operation ledgers live under `~/.config/herdr-mcp`, and live panes belong to whichever terminal channel you selected.
5. **Inspect facts before retrying failures**: Network timeouts do not prove non-execution; re-read live state before retrying with the same idempotency key.
6. **Security from narrow boundaries**: `workspace_roots` / managed roots restrict filesystem scope, Native Messaging stays isolated from Edge OAuth, and uncertain writes never blindly replay.

## Why Outbound Edge Instead of Inbound Ports

Exposing a local MCP HTTP port directly pushes TLS, dynamic DNS, NAT traversal, and auth lifecycle onto every workstation. Instead, each machine opens an **outbound encrypted WSS Link** to your own Cloudflare Worker:

- The Connector URL and OAuth `iss` / `aud` stay stable across network changes;
- Public clients authenticate via Edge OAuth and never see local loopback bearers;
- Workstations expose zero inbound ports;
- One Edge Worker routes across multiple enrolled machines by immutable `device_id`;
- Local runtime upgrades keep the public Connector URL untouched.

## 18 Public Tools & the `herdr_call` Extension Plane

The workstation Runtime Execution Contract is **epoch 7 / 18 tools**, and the first-party DEV/PROD public Edge contract is **epoch 8 / 19 actions** (including Edge-local `herdr_devices`). Frozen epoch `6` / `5` / `4` / `2` remain bounded compatibility/rollback baselines, while epoch `3` stays historical / non-DEV-PROD baseline.

| Category | Public tools | Standalone `none` mode |
| --- | --- | --- |
| Inspection & discovery | `herdr_inspect`, `herdr_methods`, `herdr_call` | Fully available (`herdr_call` includes built-in `pty` on macOS/Linux/Windows and registered `tmux`/`rex` endpoints) |
| Files & search | `herdr_fs_read`, `herdr_fs_list`, `herdr_fs_grep`, `herdr_fs_image`, `herdr_fs_write`, `herdr_fs_edit`, `herdr_fs_patch` | Fully available over validated `workspace_roots` |
| Git & execution | `herdr_git`, `herdr_exec`, `herdr_exec_start`, `herdr_exec_read`, `herdr_exec_kill` | Fully available over validated `workspace_roots` + native `ExecRegistry` |
| Legacy terminal agent lifecycle | `herdr_prompt`, `herdr_since`, `herdr_skill` | Returns `terminal_runtime_not_configured` (requires `tui` or `herdr-core`) |

Long-tail methods and multi-terminal channels sit behind `herdr_methods` + `herdr_call` so the model's tool catalog stays small:

- **`herdr_mcp.terminal.*`**: Provider-neutral router across `core:`, `tui:`, `rex:`, `tmux:`, and `pty:` (see [Terminal channels & standalone mode](terminal-channels.md));
- **`herdr_mcp.skill.*`**: On-demand policy modules (workstation control, file search/mutation, Git, exec, agent dispatch, orchestration, self-verification).

## Direct Execution vs. Local Agent Delegation

When a dispatch-capable runtime (`tui` or `herdr-core`) is active, keep routine work direct and reserve local agents for real parallelism or deep investigation:

- **Run directly**: single-file reads, small deterministic patches, `git diff`, and targeted test runs;
- **Delegate to local agents**: multi-file root-cause investigation, parallel module work, or long iterative fixes;
- **Isolate parallel edits**: run concurrent coding workers in separate Git worktrees or isolated directories;
- **Verify against real facts**: never treat worker prose as proof; verify via `herdr_git` and test results, and inspect state before retrying timeouts.

## Filesystem & macOS TCC Boundaries

Remote tools never browse `$HOME` freely:

- **Standalone `none` mode**: Restricted to validated `workspace_roots` in `config.json` (absolute, `..`-free, existing canonical dirs excluding `HOME` root/ancestors, secret paths, and macOS TCC-protected folders); Git roots allow full read/write + `herdr_git`, while non-Git dirs stay read/exec only;
- **Git-backed managed root**: Adds `HERDR_MCP_READONLY`, `HERDR_MCP_WRITE_ROOTS`, dirty confirmation, and busy confirmation gates;
- **non-Git operational root**: Exact non-Git dirs outside `$HOME` permit read and exec (`herdr_fs_read/list/grep/image`, `herdr_exec*`), while file writes fail closed with `operational_root_mutation_unsupported`;
- **macOS TCC broker**: Protected-folder file/Git tools route through the stable `~/.config/herdr-mcp/tcc-broker/herdr-mcp-broker` allowlist; `herdr_exec` intentionally runs with workstation user permissions and **is not a sandbox**.

## Async Tasks, Idempotency & Graceful Degradation

Long-running tasks use an async lifecycle backed by the durable `operations` ledger instead of blocking one HTTP call:

- `herdr_prompt` / `herdr_mcp.agent.task.dispatch` supports `idempotency_key` and returns a stable `task_id` plus Runtime `turn_id` immediately;
- Writes surface structured failure phases and honest `delivery_state` grades (`delivered` / `accepted` / `not_delivered` / `unknown`) without blind replay;
- Read paths can degrade gracefully (narrower list APIs, direct Git, targeted file reads) so **reads stay available while writes never double-run**.

## Browser Security Boundary & Runtime A/B

- **Browser vs. local IPC**: The Chrome extension talks only through Native Messaging to the local host and the mode-`0600` Unix socket (`~/.config/herdr-mcp/extension.sock`); web page scripts never hold local bearers;
- **Runtime A/B decoupled from Edge**: The public Edge endpoint stays fixed while local binaries swap between immutable generations via `runtime/current` with Sigstore verification and schema-safe rollback (see [Runtime self-upgrade](runtime-self-upgrade.md)).

## Related Reading

- [Terminal channels & standalone mode](terminal-channels.md)
- [Quick start](quick-start.md)
- [ChatGPT Connector](chatgpt-connector.md)
- [Browser continuity](browser-continuity.md)
- [Platform support matrix](platform-support-matrix.md)
- [Ecosystem comparison](herdr-vs-ecosystem.md)
- [Troubleshooting](troubleshooting.md)
