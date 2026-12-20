---
name: herdr-mcp
description: "Use when a local coding agent must choose and actually take a Herdr-MCP path: recover prior project work, search Work Memory, create/continue/hand off/observe supported WebChat or ChatGPT browser sessions, control a user-approved webpage through BrowserPage, dispatch to another agent, or inspect the Herdr runtime and neighboring panes. Covers task selection, capability discovery, evidence rules, and Skill installation selection (herdr-mcp or none)."
---

# Herdr-MCP local agent

This Skill is a task selector. Read the reference for the task at hand; do not
preload every reference. The installed `herdr-mcp` CLI is the supported boundary:
runtime state, browser credentials, Connector credentials, and extension IPC stay
behind it. Herdr browser work goes through the extension-backed path so identity,
idempotency, and delivery evidence remain available; Playwright, Selenium, and
ad-hoc browser automation are separate stacks and carry none of those guarantees.

## Pick the task first

| The task is | Read |
| --- | --- |
| Recover prior work, a decision, or a named work chain | `references/memory.md` |
| Inspect, click, fill, verify, or author a project-local Browser Adapter for a user-approved page | `references/browser-control.md` |
| Create/continue/resume/hand off/observe a ChatGPT or WebChat conversation | `references/webchat-control.md` |
| Install or inspect the extension bridge, or check the WebChat CLI surface | `references/webchat.md` |
| Detect the hosting Herdr runtime, locate your own pane/terminal, or use `hm` / neighboring panes | `references/herdr-runtime.md` |
| Coordinate agents, own and clean up Herdr resources | `references/resources.md` |

If no row matches, this Skill does not apply. Do not search history merely
because history exists, and do not start a Herdr browser session merely because
one is installed.

## Discover before acting

```bash
herdr-mcp status            # runtime, Edge/Link, extension bridge, Skill state
hm status                   # active terminal backend, session/Link health
hm ls                       # list terminals (metadata only; no screen body)
herdr-mcp --help            # authoritative command surface for this build
hm --help                   # daily terminal CLI surface (26 commands)
herdr-mcp agent-skill status
```

Treat the installed CLI help as the authority for syntax. A command, flag, or
field this build does not list is not available; do not infer it from another
version, a release note, or an older transcript.

WebChat and browser work start with discovery, then mutation:

```bash
herdr-mcp webchat endpoints
herdr-mcp webchat resources [--kind account|space|session]
herdr-mcp webchat inspect REF
```

## Evidence before claims

- Report what a command returned, not what it was meant to do. `ok: true` with
  `wait.outcome: checkpoint` means the timeout was reached, not that the work
  finished.
- A prepared handoff packet is not a delivered handoff. When
  `automatic_delivery.completed=false`, say so and give the user
  `manual_delivery.copy_prompt`; never re-run with a fresh `--idempotency-key`.
- A failed or timed-out mutation does not prove the mutation was not applied.
  Inspect live state before retrying, and never blindly replay a write.
- Keep historical read levels explicit: `continuity search` returns bounded
  candidates, `continuity resume` reads the selected authoritative journal, and
  `memory resume`/`memory search` read one exact Work Memory partition. Do not
  describe a search candidate as a resumed journal.
- After any historical resume, re-check current Git, files, and runtime state
  before mutating anything.

## Herdr runtime

`HC_TERMINAL_ID` (Herdr app / `herdr-core`) and `HERDR_ENV=1` (legacy Herdr TUI)
identify which native Herdr runtime hosts this session. For everyday terminal
operations (`hm run`, `hm ls`, `hm read`, `hm send`, `hm keys`, `hm attach`,
`hm wait`, `hm doctor`), prefer `hm` alongside `herdr-mcp`. Explicit-target
cross-runtime calls are allowed while both runtimes coexist; guessing bare IDs
across runtimes, or silently falling back after a failure, is not. Details,
native CLI discovery, `hm` command summary, yolo-mode launch flags, workspace
trust prompt handling, CLI send hygiene, loopback `/mcp`, `device list`,
`agent dispatch`, and the explicit `herdr_mcp.core.*` / `herdr_mcp.terminal.*`
methods are in `references/herdr-runtime.md`, which is installed with this Skill.

Never create, edit, or delete another agent's Skill directory.

Neither runtime variable disables the standalone `herdr-mcp continuity`,
`memory`, `webchat`, or `browser-page` surfaces; those stay available under their
own runtime and bridge requirements.

## Skill installation selection

`herdr-mcp agent-skill sync` installs this Skill into `~/.agents/skills/herdr-mcp`
and links it into the agent skills directories that already exist. Which bundles
it may own comes from `config.json` (`herdr-mcp config path`), section
`agent_skill.targets`:

| `agent_skill.targets` | Installed |
| --- | --- |
| absent, or `["herdr-mcp"]` | `herdr-mcp` installed (default) |
| `[]` | nothing — Skill installation disabled |

```json
{ "agent_skill": { "targets": ["herdr-mcp"] } }
```

The standalone `herdr` Skill has been consolidated into `herdr-mcp` and retired.
Any previously managed `~/.agents/skills/herdr` directory is automatically pruned
on `sync` while unmanaged or user-modified directories are preserved.

The selection is read-only during `status` and `sync`: the runtime never rewrites
`config.json`, and a corrupt or unsupported selection fails closed before
anything is fetched or changed. `agent_skill.targets` is independent of
`runtime.backend`; disabling Skill installation says nothing about the runtime
backend.

Ownership is strict. `herdr-mcp` only replaces or removes a Skill directory whose
own marker and installed manifest still verify every listed file, with no extra
file, directory, or symlink. A directory that is unmanaged, edited, or extended is
kept verbatim and reported (`preserved_unmanaged`, `preserved_modified`,
`skipped_unmanaged`, `skipped_modified`). An unmanaged or modified primary
`herdr-mcp` makes `sync` fail closed; any retired `herdr` directory that is
unmanaged or modified is preserved without failing the rest of the sync. Foreign links and real
directories at agent link paths are kept as they are; the runtime only creates a
link where nothing exists yet. Other agents' Skills and user files are never
touched.

Deselecting a bundle removes it only when that same proof holds, including the
links that resolve to it. Use `herdr-mcp agent-skill status` to see the current
selection, per-Skill state, and any preserved path; use
`herdr-mcp agent-skill sync` to apply a selection change. The installed Skill
follows the Herdr-MCP runtime source identity, so status also reports source and
version drift.
