# CLI reference

*Local herdr-mcp management and operations.*

This page covers **herdr-mcp** commands only. For Herdr workspace, pane, agent and session commands, use the official [Herdr CLI reference](https://herdr.dev/tui/docs/cli-reference/).

## Daily runtime management

The normal user path is the native Rust CLI installed from a GitHub Release:

```bash
herdr-mcp install
herdr-mcp status
herdr-mcp doctor
herdr-mcp permissions status
herdr-mcp update
herdr-mcp update check
herdr-mcp update apply
herdr-mcp update apply --with-worker
herdr-mcp update major-apply
herdr-mcp update major-rollback
herdr-mcp update auto
herdr-mcp update status
herdr-mcp worker update
herdr-mcp profile check --file ./workstation-profile.json
herdr-mcp rollback
herdr-mcp reinstall
herdr-mcp uninstall
```

From v0.4.3 onward, `update` is the normal one-step user upgrade and is equivalent to `update apply`. An installed v0.4.2 binary still treats bare `herdr-mcp update` as the read-only check and reports `herdr-mcp update apply` as `next_action`, so use `herdr-mcp update apply` once when crossing from v0.4.2. Use `update check` only for an explicit read-only availability/provenance check.

For interactive `update` / `update apply`, the CLI keeps the final machine-readable result on stdout and writes human progress to stderr: release/provenance discovery, artifact attestation, bounded download percentage, candidate verification, installer state, and the final health-gated outcome. The downloaded candidate still performs activation in the detached update worker; the foreground CLI observes the durable update job for a bounded interval instead of making the lifecycle mutation itself. `update` / `update apply` is **runtime-only**: it never starts `worker update`, a wrangler invocation, a Cloudflare authorization or a browser on its own, so a detached or `nohup` run cannot block waiting for interactive approval. After a same-contract Runtime update has committed it only reads the user's configured Cloudflare Worker status; when its `edgeVersion` is behind the verified release the Runtime update still exits successfully and reports a non-fatal `worker_update_required` notice (`code: update_succeeded`, `worker_update_required: true`, `notices[]` with `code: worker_update_required`, `worker_update.update_required`, and `next_action: herdr-mcp worker update`) instead of chaining that step. Running `herdr-mcp update` again when the Runtime is already current re-verifies the release and reports the same notice; it never reconciles the Worker by itself. `herdr-mcp worker update` is the separate operator-run step that performs that in-place update while preserving Worker identity, Durable Objects, secrets, public OAuth origin, enrolled devices, Connectors and known optional artifact R2 binding; it never changes DNS. `update apply --with-worker` is the only way to chain it from an update, and only when both stdin and stdout are an interactive terminal; otherwise it refuses before any update work with `code: with_worker_requires_interactive_tty`. If installation legitimately outlives the bounded foreground interval, the command returns an `update_queued` result with `next_action: herdr-mcp update status`; `update status` reports Worker drift once the new Runtime is active. `update auto` remains non-interactive and never opens Cloudflare authorization, so it reports `herdr-mcp worker update` as the next action when Edge is stale. The immutable v0.4.2 binary predates this progress UI, so its one-time `update apply` can remain quiet while doing network work.

`herdr-mcp worker update` is the direct existing-fleet Edge reconciliation command. Normal user operation requires an enrolled default-instance PROD Runtime and temporary Cloudflare authorization. Fleet-management preflight may identify the exact frozen epoch-2 rollback contract so an already-enrolled legacy Worker can be updated in place, while Link/install data-plane admission remains current/N-1 and still fails closed until the Worker is upgraded. For an exact DEV/UAT candidate, the command is enabled only when `HERDR_MCP_EDGE_BUNDLE_PATH` explicitly points at the Edge bundle from that same qualified artifact. The update refuses Edge downgrade or unknown contract hashes and fails closed rather than dropping unknown/custom Worker bindings. It does not create a second Worker, rotate device/Connector credentials, change OAuth/DNS identity, or require the ChatGPT Connector to be deleted and re-added.

`update apply` intentionally refuses an incompatible durable-state schema. For an ordinary v0.4.8 (schema 5) user, the v1.0 (schema 15) transition is **one command: `herdr-mcp update`**. The immutable v0.4.8 updater first admits the schema-5 v0.4.9 migration bridge; that detached bridge attests the final schema-15 Runtime, invokes the final Runtime's `update major-apply`, and then reconciles the already-proven Worker in place. The bridge is never installed as the production service on the successful path. That chained Worker reconciliation belongs to the immutable historical v0.4.9 bridge; current runtimes keep `update apply` runtime-only and report `worker_update_required` instead.

`update major-apply` remains the authoritative operator/recovery primitive behind that user path. It first stops the running source service so the final snapshot includes writes committed during shutdown, then creates a private consistent schema-5 SQLite backup plus a private executable copy of the exact old runtime binary, hashes both rollback artifacts, and reuses the normal transactional service install to migrate and activate. A failed backup attempts to restart the source service and reports any restart failure, and preexisting rollback material is rejected before the stop so a retry cannot overwrite an earlier backup. `update major-rollback` verifies the rollback record and source binary, stops the active service, then verifies the database backup hash and restores that exact pre-upgrade database, and reinstalls the backed-up old runtime. The private binary copy keeps rollback independent of later runtime-generation garbage collection. Rollback accepts a migration interrupted at any schema between 5 and 15, then removes state created after the v1.0 migration. Both major lifecycle commands refuse execution inside managed `herdr_exec` sessions.

`profile check --file` is a read-only portability/drift gate. Profile JSON uses `schema_version: 1`, requires `secrets_policy: "reauthorize"`, and may declare project `{id, remote, path}` entries plus agent capability requirements such as `can_run_headless`, `supports_code_edit`, `supports_shell`, or `supports_vision`. It compares those declarations with the current filesystem/Git origin and the existing Capability Inventory; it never installs tools, copies files, or carries credentials. Unknown/unprobed agent traits remain drift rather than being guessed. Run `herdr-mcp scan --probe` when the report says the inventory is unavailable.

`update auto` is the scheduler entrypoint. On the default macOS production instance, `service install` reconciles the owned `dev.herdr-mcp.auto-update` LaunchAgent. It runs on load and then daily. Automatic installation is intentionally **PROD-runtime + Stable-release only**: a compiled DEV runtime, `[update] check = false`, named instances, or `preview` all skip before network access. When a strictly newer Stable Release exists, the command reuses the normal provenance-verified detached update transaction; it does not introduce a second downloader or bypass rollback gates. When the discovered Stable Release is older than the installed runtime — for example a v1.1.0 rc install whose Stable channel still resolves to v1.0.5 — the scheduled run is a successful no-op instead of a refused downgrade: it reports `auto_update_skipped` with `stable_older_than_current` and `network_checked`, exits 0 and performs no activation, while an explicit `update apply` still refuses that downgrade with an error. After a runtime generation switch, a successful `service install` (including the one an update performs) re-registers the LaunchAgent with `launchctl bootout` + `bootstrap` on a best-effort basis, so a stale launchd LWCR/BTM registration cannot leave the daily job failing with `EX_CONFIG` (78) before the binary spawns; a failure there is logged and never fails the update. The generated plist writes stdout/stderr to `auto-update.launchd.out.log` and `auto-update.launchd.err.log` in the herdr-mcp config directory. `service uninstall` first arms an owned durable update fence and removes the scheduler; detached workers re-check that fence before activation, so service removal cannot be undone by a queued silent update. An explicit successful install clears the fence.

On macOS, `reinstall` is the product repair/replacement path. On Linux, runtime repair uses `herdr-mcp install` and explicit service removal uses `herdr-mcp service uninstall`; the full ownership-checked product-uninstall transaction described below is a macOS lifecycle integration. It re-applies the managed Rust service lifecycle while preserving configuration and credentials; runtime generations continue to follow normal service GC and retain the active/rollback-safe set. `uninstall` performs complete cleanup of **strongly owned herdr-mcp runtime/config state**. The default instance covers its service, owned auto-update scheduler, Link/watchdogs, Native Messaging host, managed user CLI, and config root; a named instance is intentionally limited to its own service/watchdogs/config and never takes ownership of default scheduler/Link/Native Host/user-CLI state. The default product uninstall intentionally leaves one small update-fence tombstone in the user cache after config deletion so a previously detached updater cannot resurrect the service; only an explicit successful install/reinstall clears it. Both deliberately do **not** uninstall or mutate the independent `herdr` executable, Herdr service/socket/config, browser extension account state, Cloudflare resources, macOS Keychain entries, or TCC authorization. `service uninstall` remains the narrower advanced service primitive.

`service ...`, `link ...`, `native-host ...` and `candidate` are advanced/internal commands. `dev` is an advanced **source-development** surface described below. Do not use a repository checkout, Node.js, npm or `service install` as the normal runtime installation path.

## Semantic chat routing

`herdr-mcp semantic` exposes the Runtime's provider-neutral `openai-chat` semantic configuration and status as a normal CLI surface (legacy typed-decision protocols `decision` / `decision-vercel` and `decide|choose|score` are retired; existing `decision`/`decision-vercel` routes in `config.json` are preserved cleanly on disk and reported as `retired`).

```bash
herdr-mcp semantic status
herdr-mcp semantic setup --name chat --url https://api.openai.com/v1/chat/completions --model gpt-4.1-mini
herdr-mcp semantic remove <route-name>
```

`setup` requires `--name`, `--url`, and `--model` (with `--protocol openai-chat` as the only accepted protocol). API keys are never accepted on argv: an interactive terminal uses hidden input, while automation may provide one line on stdin. `status --json` is machine-readable and never returns the API key.

## Source-development runtime: DEV / PROD

Current runtimes have one explicit path for dogfooding herdr-mcp source without losing a stable recovery source:

```bash
herdr-mcp dev status
herdr-mcp dev sync --dry-run
herdr-mcp dev sync
herdr-mcp dev rollback
```

- `dev status` is read-only. It reports current runtime channel, active/dev/prod generations, source repo/branch/commit/dirty provenance, whether `runtime/current` matches recorded state, whether the pinned PROD snapshot validates, and `last_transaction` for the latest real `dev sync`. That durable record includes its transaction ID, phase, target source, expected/final generation, terminal error, and activation evidence when available, so callers can resolve the outcome after a self-restart without replaying the sync.
- `dev sync --dry-run` shows the intended transaction without building or switching runtime state.
- `dev sync` requires a clean source checkout by default, builds a DEV identity such as `<version>-dev`, pins the pre-existing PROD binary and SHA-256 evidence under `~/.config/herdr-mcp/runtime/channels/prod/`, and persists its transaction in the existing channel state before the potentially long build. It then reuses the normal transactional service install path. Server, Native Host and `dev.herdr-mcp.link-prod` must reconcile to the same managed generation before the transaction is recorded as `succeeded`.
- `dev sync --allow-dirty` is an explicit provenance override for deliberate local experiments. Do not make it the default.
- `dev rollback` verifies and reinstalls the pinned PROD binary. Repeated DEV syncs preserve that fixed PROD recovery source rather than treating the previous DEV generation as PROD.

DEV/PROD switching is local runtime lifecycle only. It does not deploy Cloudflare Edge, change DNS/OAuth, or create a third persistent test environment. Runtime DEV/PROD is independent from extension DEV/STANDALONE/STORE identity.

## macOS permissions

```bash
herdr-mcp permissions status
herdr-mcp permissions setup
herdr-mcp permissions verify
```

`status` is `granted`, `denied`, `needs_setup`, `unknown`, or `timeout`. `setup` opens the **Full Disk Access** pane when possible and does not claim to grant access; macOS still requires explicit user approval. `verify` checks a protected path through the stable broker. A fresh interactive `herdr-mcp install` prepares that broker before the service starts and opens the same Full Disk Access pane when authorization is still needed. If file/git tools return `macos_tcc_access_blocked`, grant Full Disk Access to `herdr-mcp-broker`, then verify again.

## Capability discovery: `scan`

`doctor` answers **“is this installation healthy?”**. Its default output is a concise human summary: local health, Edge reachability, skipped remote Connector authentication, and only the items that need attention. Use `herdr-mcp doctor --verbose` for the full layered engineering evidence, `herdr-mcp doctor --json` for machine-readable output, and `herdr-mcp doctor --local` for a one-hop local diagnostic snapshot: allow-listed processes (name, PID, start time), allow-listed loopback ports (listening or not) and allow-listed configuration files (exists + mtime). That snapshot is metadata only - it never returns file contents, environment values or credentials, `state.db` is not in its allow-list, and non-allow-listed processes, ports and files never appear; a metadata read failure is reported explicitly instead of as a missing entry. On macOS, the JSON `standalone_extension` object reports the managed STANDALONE extension state across the Chromium browsers on the machine (Google Chrome, Chrome Beta/Canary, Chromium, Brave, Edge, Arc, Helium, and ego lite); `state=loaded` means one of them loads `~/.config/herdr-mcp/extensions/standalone/current`, while `state=drift` means a browser is loading the same fixed standalone extension ID from a path other than that managed directory, and the object includes `expected_path`, the actual loaded path/profile with its `browser`, Chromium `location`, `browser_roots`, and `drift_count`. Because the browser extension is optional, this advisory does not turn otherwise healthy core MCP/service readiness into a failure. `scan` answers **“which local agent capabilities are actually evidenced on this workstation?”**.

```bash
herdr-mcp scan
herdr-mcp scan --json
herdr-mcp scan --probe
herdr-mcp scan --refresh --probe
```

The scan intentionally does **not** reimplement Herdr's live-agent detection. It combines three evidence sources owned by the installed Herdr/runtime stack:

- `agent.list` is authoritative for live agent instances, status, pane/workspace and cwd;
- `server.agent_manifests` is authoritative for the detection manifests loaded by Herdr;
- the installed `herdr agent start --help` declaration is used to discover the agent kinds that this Herdr build says it can start.

herdr-mcp takes the bounded union of those kinds, looks for the corresponding executable on `PATH`, and records `herdr_startable`, `executable_available`, and the derived `available_for_start`. A kind is considered available for a new delegation only when the installed Herdr declares it startable **and** the executable is present. This avoids copying a stale hard-coded Agent-kind list into herdr-mcp while still recording workstation-local availability.

The default scan records bounded `--version` evidence only for explicitly allowlisted self-description adapters that have passed side-effect smoke tests. `--probe` additionally runs bounded, non-interactive `--help` adapters for capabilities that can be proven from the agent's own CLI. A discovered binary with no trusted adapter remains installed-but-unprobed. `--refresh` explicitly reloads Herdr's agent manifests and bypasses cached probe evidence.

Probe subprocesses receive no stdin, have a three-second timeout and a bounded output capture, and start from a cleared environment with only non-secret runtime variables restored. API keys, bearer tokens and provider credentials are not inherited. Unsupported or ambiguous traits remain unknown; herdr-mcp does not infer provider, model, vision, reasoning quality or code-edit support from an agent name.

Static evidence is kept in a bounded capability inventory under the herdr-mcp config directory. Live status, cwd, project, pane, workspace and session state always come from Herdr/EventCache and are not replaced by the inventory. `herdr_inspect.capability_inventory.available_agents` exposes every locally available discovered kind by default; `HERDR_MCP_AGENT_ALLOW` is an explicit operator restriction when a narrower view is required. Availability does not assign a role or require delegation: the Web planner decides from task structure, live load, verified capabilities and resource state, while unknown quality/cost/latency traits remain unknown.

### Dynamic planning advice for the Web planner

The current workstation Runtime Execution Contract is epoch 6 / 18 tools and does not add a dedicated planning tool. The first-party public Edge contract is epoch 8 / 19 actions because `herdr_devices` is Edge-local. The progressive `herdr_skill` bootstrap advertises a read-only local method routed through the existing `herdr_call` tool:

```text
herdr_call(
  method="herdr_mcp.planning.advise",
  params={
    "project_root":"/path/to/project",
    "requires_code_edit":true,
    "requires_shell":true,
    "independent_units":2,
    "ownership_isolated":true
  }
)
```

The result separates evidence from the decision: live compatible/rejected workers, scan-proven startable-but-not-running Agent kinds, a direct deterministic option, a parallelism opportunity, and workspace/pane/worktree/utility-pane resource facts. The method never starts an Agent, creates a worktree, or auto-selects a worker. Explicit user targets are preserved; required capabilities fail closed when evidence is missing; optional quality/cost/latency traits remain unknown when unverified.

The Web planner can then choose direct execution, reuse an existing Agent, create one new lane, or parallelize only when work is genuinely independent and mutation ownership is isolated. Existing idle/done Agents, worktrees, and duplicate utility panes are exposed as reuse signals; cleanup remains planner-owned after completion rather than becoming a background cleanup daemon.

### Fresh GitHub PR / Auto-merge status

The runtime also exposes another read-only local method through the existing `herdr_call` tool without changing the 18-tool workstation contract:

```text
herdr_call(
  method="herdr_mcp.github.status",
  params={
    "project_root":"/path/to/project",
    "pr_number":284,
    "previous_fingerprint":"sha256:..."
  }
)
```

The method reads GitHub through the workstation's authenticated `gh` CLI on every call. It therefore provides an explicit `source=local_gh_api`, `fresh=true`, and `cache_policy=bypass_connector_cache` boundary for repository Auto-merge settings and PR/check state instead of relying on a Connector projection immediately after a settings mutation. The project root must be a live Herdr-managed Git root and its `origin` must be on `github.com`.

When `pr_number` is present, the result includes the PR state, merge state, Auto-merge request, required checks, and supplemental statuses such as external deployments. Every response has a deterministic state `fingerprint`. Pass that value back as `previous_fingerprint` while monitoring a PR; if nothing relevant changed, the next call returns only compact summary counts plus `changed=false` rather than replaying the complete status table. For active CI monitoring, add `wait_ms: 20000` together with `previous_fingerprint`: the workstation waits locally and then performs one fresh GitHub probe in the same call. A changed state is returned in full; an unchanged state returns compact `changed=false` with `wait_timeout=true`. The 20-second ceiling keeps the operation inside the normal Edge request deadline while replacing a separate planner sleep plus status round trip or `gh run watch`.

## Connector and Automation credentials

Interactive Connectors are approved/revoked from an enrolled-device/operator control channel. Approval grants ordinary MCP access; it does not make the Connector a fleet principal:

```bash
herdr-mcp connector approve <approval-request-id>
herdr-mcp connector list
herdr-mcp connector revoke <connector-id> --confirm
herdr-mcp connector label <connector-id> grokbot-user@example.com
herdr-mcp connector label <connector-id> --clear
herdr-mcp connector webchat-control allow-device <connector-id-or-platform-account> <device-id> --confirm
herdr-mcp connector webchat-control deny-device <connector-id-or-platform-account> <device-id> --confirm
```

The approval command reads the six-digit code interactively; do not put that code on argv or in shell history. Any enrolled device is an equivalent Worker administration channel; there is no owner/member device hierarchy.

`connector label`, `allow-device` and `deny-device` need an Edge that implements their routes; that Edge ships separately. Against an Edge without them the command fails with `connector_label_requires_edge_support` or `device_grant_requires_edge_support` and writes nothing.

Unattended callers such as GitLab CI use independently revocable Automation Clients:

```bash
herdr-mcp automation create --name "gitlab:group/project:prod" --device <device-id-or-unique-name>
herdr-mcp automation list
herdr-mcp automation rotate <svc_client_id> --confirm
herdr-mcp automation revoke <svc_client_id> --confirm
```

`create` requires an explicit target device and stores the resolved immutable `device_id`; it never silently chooses among the fleet. `create` and `rotate` display `client_secret` once. Store it directly in the CI secret manager. `list` never returns secrets and includes the bound device plus bounded issuance metadata. Automation Clients exchange `client_id` + `client_secret` for a short-lived access token with OAuth `client_credentials`; they have ordinary MCP authority only on the bound device, never fleet-admin authority.

Local static bearer credentials, public OAuth Connectors, and Automation Clients are separate boundaries. `HERDR_MCP_TOKEN` is only the local TCP runtime bearer and does not belong in ChatGPT or GitLab CI.

See [ChatGPT Connector](chatgpt-connector.md).

## Health and logs

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8772/
herdr-mcp status
```

Runtime logs are files under `~/.config/herdr-mcp/`, not a `herdr-mcp logs` subcommand:

```bash
tail -f ~/.config/herdr-mcp/server.log                  # runtime server
tail -f ~/.config/herdr-mcp/health-watchdog.log         # watchdog probes
tail -f ~/.config/herdr-mcp/link-prod.launchd.out.log   # production Link (macOS)
```

A local HTTP `200` or `401` proves that the runtime is listening. A connection error indicates a process/port problem.

`http://127.0.0.1:8772/mcp` is intentionally authenticated even though it is loopback. First-party local clients may obtain the runtime credential from protected local state so the user does not paste it manually; a raw curl/third-party TCP client must send the bearer explicitly. The official browser extension does **not** use this TCP credential: Chromium Native Messaging reaches the mode-`0600` `extension.sock` trusted IPC path, which is tokenless and strips browser-supplied `Authorization`.

## Watchdog

macOS also supports an opt-in periodic health watchdog: the `dev.herdr-mcp.health-watchdog` LaunchAgent. `service install` does not install it; it is managed only by the `bin/watchdog.sh` helper in a source checkout (release binaries ship no such script) and by `service status`/`service uninstall`, which report and clean it up. `install` copies the script into `~/.config/herdr-mcp/health-watchdog.sh` and points the LaunchAgent at that managed path, never at a checkout:

```bash
bin/watchdog.sh once        # run one /health probe now + update state file
bin/watchdog.sh status      # read the saved state file; no new probe
bin/watchdog.sh install     # install/reload the LaunchAgent
bin/watchdog.sh uninstall   # unload and remove the LaunchAgent
```

The watchdog protects herdr-mcp availability. It does not treat every transient Herdr TaskGroup/ExceptionGroup error as a reason to restart the Herdr daemon.

## UI language

```bash
herdr-mcp lang auto
herdr-mcp lang en
herdr-mcp lang zh
herdr-mcp lang ja
```

The browser extension also supports English, Simplified Chinese and Japanese.

## Browser Native Messaging host

```bash
herdr-mcp native-host install
herdr-mcp native-host use standalone
herdr-mcp native-host status
herdr-mcp native-host use standalone --user-data-dir /home/box/chrome-profile/Fork-2
herdr-mcp native-host install --user-data-dir /home/box/chrome-profile/Fork-2 --user-data-dir /home/box/chrome-profile/Fork-3
```

On macOS and Linux this registers the Chromium host `dev.herdr.mcp` for the selected STORE / STANDALONE / DEV origin. Linux writes user-level manifests under `~/.config/google-chrome/NativeMessagingHosts/` (always) and, when those browsers have already created a config directory, under `chromium`, `google-chrome-for-testing`, Chrome Beta/Dev, Brave, and Microsoft Edge. Chrome started with `--user-data-dir` reads hosts from `<user-data-dir>/NativeMessagingHosts/` instead. Repeat `--user-data-dir` on `native-host install` or `native-host use`; the directories are remembered, listed by `native-host status`, and restored by `native-host rollback`. The managed runtime must be restarted by `service install`, an update, or `dev sync` so it binds mode-`0600` `~/.config/herdr-mcp/extension.sock`. See [Browser extension](extension.md).

Primary path:

```text
Chrome extension
  ↓ Native Messaging
native host
  ↓ local Unix socket
herdr-mcp runtime
```

The browser does not need to store the Herdr bearer.

## Cloudflare Edge credentials

```bash
bin/herdr-cloudflare-token --zone example.com --dry-run
bin/herdr-cloudflare-token --zone example.com
bin/herdr-cloudflare-token --zone example.com --verify-only
bin/herdr-cloudflare-token --zone example.com --rotate
```

See [Cloudflare Edge credentials](cloudflare-edge-token.md) for least-privilege handling.

## Custom Domain operations

```bash
bin/herdr-cloudflare-domain preflight
bin/herdr-cloudflare-domain status
bin/herdr-cloudflare-domain attach
bin/herdr-cloudflare-domain watch
bin/herdr-cloudflare-domain detach
```

Legacy CNAME/Tunnel migration only:

```bash
bin/herdr-custom-domain-cutover preflight
bin/herdr-custom-domain-cutover run
```

New installations do not need the cutover path. See [Cloudflare Edge deployment](cloudflare-edge-deployment.md).

## Runtime A/B

```bash
bin/herdr-runtime-generation status

bin/herdr-runtime-generation register \
  --generation <id> \
  --endpoint http://127.0.0.1:8773/mcp \
  --runtime-version <version>

bin/herdr-runtime-generation activate --generation <id>
bin/herdr-runtime-generation rollback
bin/herdr-runtime-generation remove --generation <id>
```

Generation management is for implementation changes within the same public contract epoch: start candidate → verify health/contract → activate → drain old generation. See [Runtime A/B](runtime-self-upgrade.md).

## Self update

```bash
herdr-mcp update check
herdr-mcp update apply
```

The supervised updater in the Rust runtime reuses generation activation and must not be used to silently cross a public contract epoch.

## Workstation Link

Production Link is owned by the Rust runtime and is service-managed through the active installed runtime generation. The retired Node `bin/herdr-link` entrypoint is no longer shipped.

## Single-process host migration

```bash
herdr-mcp host migrate --dry-run
herdr-mcp host migrate --execute
herdr-mcp host migrate --execute --force
herdr-mcp host migrate --execute --app
herdr-mcp host migrate --restore-split
herdr-mcp service rollback --restore-split
```

On macOS, `herdr-mcp host migrate` transitions the legacy split LaunchAgents into one protected host process (`herdr-mcp host run`): `--dry-run` (or bare `host migrate`) prints the preflight inventory without changing services, `--execute` performs the journaled cutover (`--force` overrides the TCC gate pause; `--app` switches a split or bare single-host install to locally signed `~/Applications/Herdr MCP.app` / `single_host_app_v1`, pausing with `authorization_required` for a one-time Full Disk Access grant via `herdr-mcp permissions grant` so subsequent updates keep TCC, and cannot combine with `--dry-run`, `--force`, or `--restore-split`), and `--restore-split` explicitly reverses a committed single-host layout. On Linux, `host migrate` is unsupported and `herdr-mcp service rollback --restore-split` explicitly restores the split layout. Production migrations are owner-run from an independent terminal (refused inside `herdr_exec`); see [Runtime upgrades](runtime-self-upgrade.md).

## Core `config.json` fields (1.5 standalone & terminal channels)

`~/.config/herdr-mcp/config.json` controls standalone operation, project roots, and optional terminal channels (see [Terminal channels & standalone mode](terminal-channels.md)):

| Field | Description |
| --- | --- |
| `runtime.backend` | `none` (fresh-install default when `herdr` is absent; keeps built-in `pty` on macOS/Linux and registered `tmux`/`rex` endpoints) \| `herdr-core` \| `tui` (fresh-install default when `herdr` is found); zero silent fallback |
| `runtime.herdr_core_socket` | Optional explicit `herdr-core` socket path |
| `workspace_roots` | Array of existing canonical absolute directories for `none` mode (excludes `$HOME` root, secret paths, and macOS TCC folders) |
| `terminals.tmux` | `alias -> socket_path` map registering local `tmux` (`3.3`+) endpoints |
| `terminals.tmux_write_opt_in` | Array of registered `tmux` aliases allowed to accept writes (`run`/`send`/`keys`/`kill`); empty by default (`write_opt_in_required`) |
| `terminals.rex` | `alias -> socket_path` map registering local Superlogical `Rex` sockets |
| `terminals.remote_read_allowlist` | Allowlist for non-loopback / Edge read-only `herdr_mcp.terminal.{list,get,read,search}` (empty by default; fails closed with `local_loopback_required`) |

## Common environment variables

| Variable | Default | Purpose |
|---|---|---|
| `HERDR_MCP_PORT` | `8772` | local runtime HTTP port |
| `HERDR_MCP_TOKEN` | empty | local curl/Cursor bearer; not ChatGPT |
| `HERDR_MCP_BASE_URL` | empty | public OAuth/MCP origin, without `/mcp` |
| `HERDR_SOCKET_PATH` | `~/.config/herdr/herdr.sock` | Herdr Socket API |
| `HERDR_MCP_READONLY` | off | disable mutation |
| `HERDR_MCP_WRITE_ROOTS` | managed roots | restrict writable projects |
| `HERDR_MCP_AGENT_ALLOW` | all discovered agents | optionally restrict agent visibility in inspect/since |
| `HERDR_SKILL_NETWORK` | on | `0` uses bundled skill only |

## Quick command map

| Goal | Command |
|---|---|
| runtime status | `herdr-mcp status` |
| follow logs | `tail -f ~/.config/herdr-mcp/server.log` |
| dogfood current source as DEV runtime | `herdr-mcp dev sync` |
| inspect DEV/PROD provenance | `herdr-mcp dev status` |
| return from DEV to pinned PROD | `herdr-mcp dev rollback` |
| install browser bridge | `herdr-mcp native-host install` |
| preflight Cloudflare permissions | `bin/herdr-cloudflare-token ... --dry-run` |
| inspect A/B state | `bin/herdr-runtime-generation status` |
| rollback runtime | `bin/herdr-runtime-generation rollback` |
| inspect Custom Domain | `bin/herdr-cloudflare-domain status` |
