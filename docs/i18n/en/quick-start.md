# Quick Start

*Your first real task after installation and daily working habits.*

> **Scope:** This page starts after `herdr-mcp` is installed and connected, verifying the real workstation path and core daily habits. For installation protocols see [Agent install](agent-install.md) and [Manual install](install.md).

The first run requires neither a terminal runtime nor the browser extension. The goal is to confirm that Web AI reaches your workstation through public MCP and performs verifiable work inside `workspace_roots` or any optional terminal channel.

## 1. Start with a read-only check

In a new ChatGPT conversation, ask:

```text
Run a read-only check showing my current workstation status, configured project roots (or optional terminal channels), and whether any repository has uncommitted changes. Do not modify anything.
```

The healthy path is:

```text
herdr_inspect
  ↓
answer grounded in live local facts
```

In standalone `none` mode, `herdr_inspect` surfaces your validated `workspace_roots` topology; `herdr_call` with `herdr_mcp.terminal.list` lists built-in `pty` (macOS/Linux/Windows) plus any enabled `herdr-core`, `tui`, `tmux`, or `rex` channels (on the local machine, `hm ls` / `hm read` / `hm status` offer the same terminal surface). If you hit `workstation_offline`, 0 tools, an OAuth loop, or `terminal_runtime_not_configured`, check [Troubleshooting](troubleshooting.md) first.

## 2. Make a deterministic small edit

Pick a small, safe change (such as a doc typo or test fixture) and ask the Web planner to perform it directly:

```text
Read only the Git and file state needed for this small edit, apply the change, run the relevant check, and show the final diff. Do not dispatch a local agent.
```

Recommended flow:

```text
herdr_inspect → targeted read → herdr_fs_patch → herdr_exec + herdr_git diff
```

Reading files, checking `git status`, applying small patches, and running unit tests should stay direct—calling deterministic tools directly is faster and easier to verify than delegating every step to another agent.

## 3. Use optional terminal channels or local agents when needed

Only reach for optional terminal channels when a task needs live interactive panes, parallel investigation, or long-running background execution (see [Terminal channels & standalone mode](terminal-channels.md)):

- Use `herdr_mcp.terminal.read` / `search` across `core:`, `tui:`, `rex:`, `tmux:`, or `pty:`, or receipt-gated `run` / `send` where supported (noting honest grades `delivered` vs `accepted` and that `tmux` writes require `tmux_write_opt_in`);
- Use `herdr_prompt` to dispatch independent local coding agents when a `tui` or `herdr-core` backend is active, isolating parallel work in separate Git worktrees.

A worker's summary text is never the source of truth—the Web planner should always re-verify repository state via `herdr_git` and test results before accepting work.

## 4. Daily habits

- **Observe before editing**: confirm repo, branch, and workspace state at the start of a session;
- **Check live state before retrying mutations**: after a timeout or disconnect, inspect state before re-running any write;
- **Treat Git as truth**: rely on real diffs and test outputs rather than conversational summaries;
- **Add the browser extension when leaving the tab**: the extension adds Chrome Side Panel observation, queued turns, and cross-session handoff ([Browser extension](extension.md), [Browser Control Center](browser-control-center.md)), while routine MCP tasks work without it.

## 5. What counts as a successful first run

Your setup is ready when:

1. Web AI reports real local project state via `herdr_inspect`;
2. One small edit passes checks and shows a clean `git diff`;
3. If an optional terminal channel is enabled, `herdr_mcp.terminal.list` / `read` (or optional agent dispatch) returns accurate channel state;
4. If the browser extension is enabled, long tasks return cleanly to the right chat without replaying prior mutations.

See [Architecture](architecture.md) for the full system model and delegation rules.
