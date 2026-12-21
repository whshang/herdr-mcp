# Overview

herdr-mcp is a **standalone, general-purpose local execution service**: it connects **Web AI reasoning and planning** to your own computers so you can read/write project files, use Git, and run commands with zero terminal dependencies—or plug in multiple modern terminal channels on demand.

> **Version note:** The current Cargo package version is `1.7.0`.

## What It Is: Standalone Core + Pluggable Terminal Channels

The shortest mental model has three layers:

```text
ChatGPT / Claude / Grok / MCP Client
      │ MCP + OAuth (HTTPS)
      ▼
Cloudflare Edge
      │ authenticated outbound WSS link
      ▼
herdr-mcp (standalone local service)
      ├─ workspace_roots: files / Git / exec (zero terminal prerequisite)
      ├─ herdr_mcp.terminal.*: built-in pty (macOS/Linux/Windows) + herdr-core (hc) / TUI / Rex / tmux
      └─ optional browser extension: Control Center / Continuity / WebChat
```

Unlike earlier releases, **herdr-mcp is no longer tied to Herdr TUI**:

- **Standalone out of the box**: When no terminal runtime is installed, a fresh install selects `runtime.backend` = `none`; with `workspace_roots` configured in `config.json`, 15 of 18 public tools execute locally.
- **Terminal channels are user-chosen**: When you want live panes, interactive shells, or agent dispatch, use the built-in `pty` channel (macOS/Linux/Windows) or explicitly pick Herdr App (`herdr-core` / `hc`), legacy Herdr TUI, Superlogical Rex, or tmux (`3.3`+) with honest result grades and zero silent fallback between providers. Day-to-day local terminal operations also ship as the `hm` CLI beside `herdr-mcp` (see [CLI reference](cli-reference.md)).
- **Inbound-closed multi-machine fleet**: Each workstation opens an outbound encrypted WSS Link to your Cloudflare Worker—no open inbound ports—and routes explicitly by immutable `device_id`.

## Request Flow & Where Truth Lives

1. **Plan & invoke**: ChatGPT or a local MCP client issues a tool call (such as `herdr_inspect`, `herdr_fs_read`, `herdr_exec_start`, or `herdr_call`).
2. **Public entry & routing**: Cloudflare Worker verifies OAuth and forwards the call to the targeted workstation's active outbound Link by `device_id`.
3. **Local execution & safety gates**: `herdr-mcp` validates project roots (`workspace_roots` or verified workspace roots), `HERDR_MCP_READONLY`, macOS TCC broker access, and the durable request ledger before acting.
4. **Terminal routing (optional)**: Calls inside `herdr_mcp.terminal.*` dispatch by explicit prefix (`core:`, `tui:`, `rex:`, `tmux:`, `pty:`) and generation-bound reference to the exact chosen provider.

Truth stays cleanly separated across layers:

| Layer | Truth stored | Notes |
| --- | --- | --- |
| **Repository** | Files, diffs, branches, commits | Single source of truth for code |
| **herdr-mcp state dir** | Device identity, `config.json`, exec logs, request ledger, continuity chains | Lives under `~/.config/herdr-mcp` (plus OS credential store) |
| **Optional terminal channels** | Live pane output, PTYs, running processes | Present only for enabled terminal channels; independent of chat sessions |
| **Cloudflare Edge** | OAuth grants, device registry, active Link routing | Never stores your local repositories |

## Who Owns What

- **Web AI (planner)**: Understands goals, plans steps, invokes deterministic file/Git/exec tools directly, and delegates to local agents when independent reasoning helps.
- **herdr-mcp (local service)**: Serves the `18` public MCP tools and provider-neutral `herdr_mcp.terminal.*` router, enforces safety gates, maintains the outbound WSS Link, and handles attested self-upgrades.
- **Optional terminal channels (worksite layer)**: See [Terminal channels & standalone mode](terminal-channels.md).
- **Browser extension (optional return loop)**: Adds the Chrome Side Panel Control Center, ID-free cross-session handoff, and multi-provider WebChat orchestration; standard MCP works without it.

For deeper design rationale and delegation boundaries see [Architecture](architecture.md); for ecosystem positioning see [Ecosystem comparison](herdr-vs-ecosystem.md).

## Where to Start

- **Let a coding agent install it**: [Agent install](agent-install.md)
- **Manual setup & standalone config**: [Manual install](install.md)
- **First real task after setup**: [Quick start](quick-start.md)
- **Standalone mode & all five terminal channels**: [Terminal channels & standalone mode](terminal-channels.md)
- **Connect ChatGPT / multiple machines**: [ChatGPT Connector](chatgpt-connector.md) · [Multi-device fleet control](existing-worker-connect.md)
- **Add the browser extension**: [Browser extension](extension.md)
- **When something fails**: [Troubleshooting](troubleshooting.md)
