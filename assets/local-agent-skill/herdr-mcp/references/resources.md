# Collaboration and resource ownership

Herdr workspaces, tabs, panes, agents, worktrees, WebChat sessions, and browser tasks are live resources. Treat them as execution surfaces, not durable task history.

- Read project `AGENTS.md`/`CLAUDE.md`/`README.md` before substantive work.
- Prefer current project/workspace state and deterministic file/Git/command work before creating another agent or worktree.
- Start every child agent in that agent's own yolo/auto-approve mode so permission prompts do not block it; the per-kind flags and the limits of that mode are in `references/herdr-runtime.md` ("Native discovery & child-agent launch rules").
- Do not let two writers edit the same checkout concurrently. Use an isolated worktree only for a genuinely independent mutation lane.
- Address Herdr resources by returned IDs/names. Do not infer IDs from labels or sidebar order.
- A historical checkpoint is not evidence that current Git/runtime/resources are unchanged.

## Completion cleanup

When the current task created a resource and its result is captured and verified:

1. stop/release the task-owned agent or command if it is still running;
2. close task-owned temporary panes/tabs/WebChat sessions that are no longer needed;
3. remove a task-owned worktree only after the checkout is clean/safely preserved and its branch is merged/reachable or explicitly abandoned;
4. re-list/re-inspect the relevant resource class and verify the resource is gone.

Never close or archive pre-existing user resources or another task's resources based only on idle appearance. Preserve dirty, unmerged, working, blocked, unknown, or ownership-unclear resources and report them instead.

For runtime detection (`HC_TERMINAL_ID` vs `HERDR_ENV=1`) and native pane/terminal reading, read `references/herdr-runtime.md` and defer to the installed binaries (`hc --skill` and `herdr-app --skill` for Herdr app / `herdr-core`; `herdr --help` for legacy Herdr TUI). This Herdr-MCP Skill does not duplicate either native control manual.
