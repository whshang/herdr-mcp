# CLI reference

*Local herdr-mcp management, `hm` terminal operations, and control-plane commands.*

| Binary | Role | Entry / Boundary |
| --- | --- | --- |
| `hm` | Daily terminal & local-agent CLI | 26 terminal/file/exec commands (`hm --help`); never silently falls back to `herdr-mcp` |
| `herdr-mcp` | Control-plane, service, Edge, WebChat & BrowserPage CLI | Lifecycle, `worker`, `connector`, `webchat`, `browser-page`, `continuity`, `memory`, `agent`, `mcp-stdio` |
| `hc` / `herdr-app` | Herdr App / `herdr-core` native CLIs | `hc ls/get/read/send/keys/wait`, `herdr-app ls/status/do` (never bare `herdr-app`) |
| `herdr` | Legacy Herdr TUI CLI | `herdr workspace/tab/pane/agent list` (never bare `herdr`) |
| `rex` | Superlogical Rex terminal | Registered via `terminals.rex` in `config.json`, addressed as `rex:` / `rex_ref_v1|*` |

## Daily terminal CLI: `hm`

`hm` shares the installed `herdr-mcp` binary (`~/.local/bin/hm` on Unix, `hm.cmd` on Windows). Global flags: `--json`, `-h` / `--help`, and `--on <device>`.

```bash
hm status
hm doctor
hm ls [--all] [selector]
hm run [--cwd <path>] -- <cmd...>
hm get <target>
hm read <target> [--history]
hm search [selector] <query>
hm attach <target> [--observe | --write] [--history <n>] [--allow-submit] [--allow-interrupt]
hm send <target> <text> [--if idle|working]
hm keys <target> <keys...> [--allow-submit] [--allow-interrupt]
hm interrupt <target>
hm wait <target> --for <text> [--timeout-ms <ms>]
hm put <target> <file>
hm label <target> <label>
hm kill <target> --confirm
hm rm <target> --confirm
hm agent dispatch ...
hm exec [--on <device>] -- <cmd...>
hm file read|write|edit [--on <device>] <path>
hm events [--since <cursor>] [--limit <n>]
hm schema [query]
hm device ls
hm permissions status|verify
hm help [command]
```

- **Target prefixes & refs**: `core:<addr>`, `tui:<w:p>`, `tmux:%<pane>` / `tmux:<session>:<window>.<pane>`, `rex:<session>/<block>`, `pty:<id>`, and generation-bound `core_ref_v1|*`, `tui_ref_v1|*`, `tmux_ref_v1|*`, `rex_ref_v1|*`, `pty_ref_v1|*` (`hm terminal <subverb>` aliases are also supported).
- **Safety gates**: `attach` defaults to `--observe` (`--write` requires a creation receipt; `Ctrl+\` detaches); `kill` and `rm` require `--confirm`; `keys` requires `--allow-submit` for `Enter` and `--allow-interrupt` for `Ctrl+C`; `wait` is clamped to 20s and returns `checkpoint` on timeout.
- **Planned verbs**: `hm templates`, `hm agent inbox`, and `hm machine ls` are currently `planned` (`hm permissions grant/setup` remain on `herdr-mcp`).

## Daily runtime management (`herdr-mcp`)

The normal user path is the native Rust CLI installed from a GitHub Release (global flags: `--instance NAME` / `-i NAME`, `--lang auto|en|zh|ja`):

```bash
herdr-mcp --version
herdr-mcp install
herdr-mcp status [--verbose]
herdr-mcp doctor [--verbose|--json|--local]
herdr-mcp network repair
herdr-mcp mcp-stdio [--print-config]
herdr-mcp permissions <status [--json]|grant|setup [--upgrade-broker]|verify>
herdr-mcp update [check|apply [--with-worker|--force]|major-apply|major-rollback|cleanup-major-backup [--confirm]|repair|auto|status]
herdr-mcp worker <bootstrap|pair|self-claim|enroll|credential-repair|connect|update>
herdr-mcp profile check --file ./workstation-profile.json
herdr-mcp instance list
herdr-mcp instance reap <name> --confirm
herdr-mcp qualification <lock|unlock|status>
herdr-mcp rollback
herdr-mcp reinstall
herdr-mcp uninstall
```

- **`update` / `update apply`**: Runtime-only, provenance-verified upgrade. Prints progress to stderr and JSON to stdout. When the configured Worker's `edgeVersion` lags, it exits 0 with `worker_update_required` and `next_action: herdr-mcp worker update` (only `update apply --with-worker` in an interactive TTY chains Worker update). `update apply --force` overrides idempotency/channel guards explicitly; `update cleanup-major-backup [--confirm]` archives a major-upgrade backup; `update repair` archives an incompatible newer update store.
- **`update major-apply` / `major-rollback`**: Explicit schema-transition primitives with private binary + SQLite backups (refused inside managed `herdr_exec` sessions).
- **`update auto`**: Scheduled daily auto-update on the default macOS PROD + Stable instance (`dev.herdr-mcp.auto-update`). Skips downgrades cleanly with `auto_update_skipped`.
- **`worker update` / `enroll` / `self-claim`**: Reconciles an existing fleet Worker in place without changing public OAuth origin, DNS, or Connectors. `worker enroll --on <machine>` probes remote support and delivers pairing credentials over `hc` stdin. `worker self-claim` binds an Ed25519 keypair to the current enrolled device without re-pairing, and `--direct-only` on `worker pair` / `enroll` / `connect` enforces a 10-minute direct-only Ed25519 pairing window (mutually exclusive with `--pairing-via-relay`).
- **`profile check --file`**: Read-only portability/drift check (`schema_version: 1`, `secrets_policy: "reauthorize"`); run `herdr-mcp scan --probe` if capability inventory is missing.
- **`reinstall` / `uninstall`**: On macOS, `reinstall` repairs the managed service while keeping config/credentials, and `uninstall` removes owned runtime/config state (arming an update-fence tombstone) while preserving `herdr`, extension state, Cloudflare resources, Keychain, and TCC. On Linux, repair uses `herdr-mcp install` and removal uses `herdr-mcp service uninstall`.
- **`mcp-stdio` / `network repair`**: `mcp-stdio` exposes a local stdio MCP shim (`--print-config` outputs client config); `network repair` diagnoses and repairs local network/DNS routing state.

## Agents, Continuity, Work Memory & Browser Control

Local coding agents and operators use the following `herdr-mcp` control-plane commands:

```bash
herdr-mcp agent-skill <status|sync>
herdr-mcp continuity <search|resume> ...
herdr-mcp memory <resume|search> ...
herdr-mcp agent dispatch (<target> | --target <target>) <text> --parent <target> --idempotency-key <key> [--machine <label-or-id>] [--wait] [--timeout-ms N]
herdr-mcp agent dispatch --spawn-kind KIND [--spawn-keep] [--spawn-cwd P] <text> --idempotency-key <key>
herdr-mcp agent <status|ack|reclaim> <task_id>
herdr-mcp agent inbox [--workspace ID] [--parent TARGET] [--all] [--limit N]
herdr-mcp agent report --task-id ID --dispatch-id ID --kind heartbeat|worker_done [--turn-id ID] [--summary TEXT]
herdr-mcp agent gate <create|status|cancel|resolve> ...
herdr-mcp webchat <endpoints|resources|inspect|create|send|dispatch-status|stop|open|archive|archive-status|handoff> ...
herdr-mcp browser-page <lifecycle|action> --params-json JSON
herdr-mcp browser-page unknown <list|reconcile|archive> ...
```

- `webchat create` accepts `--required-app APP_KEYWORD` (ChatGPT only); `webchat send` does not support `--required-app`. `webchat dispatch-status` also accepts `--work-chain-id <id>`.
- `browser-page unknown` lists, reconciles (`--verdict applied|not_applied --evidence TEXT --confirm`), or archives unresolved BrowserPage mutations.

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

- `dev status` is read-only. It reports current runtime channel, active/dev/prod generations, source repo/branch/commit/dirty provenance, whether `runtime/current` matches recorded state, whether the pinned PROD snapshot validates, and `last_transaction` for the latest real `dev sync`.
- `dev sync --dry-run` shows the intended transaction without building or switching runtime state.
- `dev sync` requires a clean source checkout by default (`--allow-dirty` overrides explicitly), builds a DEV identity `<version>-dev`, pins the pre-existing PROD binary and SHA-256 evidence under `~/.config/herdr-mcp/runtime/channels/prod/`, and reconciles Server, Native Host, and `dev.herdr-mcp.link-prod`.
- `dev rollback` verifies and reinstalls the pinned PROD binary.

DEV/PROD switching is local runtime lifecycle only. It does not deploy Cloudflare Edge, change DNS/OAuth, or create a third persistent test environment.

## macOS permissions

```bash
herdr-mcp permissions status
herdr-mcp permissions grant
herdr-mcp permissions setup
herdr-mcp permissions verify
```

`status` (`--json` supported) is `granted`, `denied`, `needs_setup`, `unknown`, or `timeout`. `grant` / `setup` (`--upgrade-broker` for explicit broker migration) opens the **Full Disk Access** pane when possible and does not claim to grant access; macOS still requires explicit user approval. `verify` checks a protected path through the stable broker (`herdr-mcp-broker`).

## Capability discovery: `scan`

`doctor` answers **“is this installation healthy?”**. Its default output is a concise human summary: local health, Edge reachability, skipped remote Connector authentication, and only the items that need attention. Use `herdr-mcp doctor --verbose` for layered engineering evidence, `herdr-mcp doctor --json` for machine-readable output, and `herdr-mcp doctor --local` for a one-hop local diagnostic snapshot (allow-listed processes, loopback ports, and config mtimes; metadata only, never `state.db` or secrets). `scan` answers **“which local agent capabilities are actually evidenced on this workstation?”**.

```bash
herdr-mcp scan
herdr-mcp scan --json
herdr-mcp scan --probe
herdr-mcp scan --refresh --probe
```

The scan combines `agent.list`, `server.agent_manifests`, and `herdr agent start --help` with `PATH` discovery and bounded `--version` / `--probe` (`--help`) checks under a cleared environment. `herdr_inspect.capability_inventory.available_agents` exposes discovered kinds by default (`HERDR_MCP_AGENT_ALLOW` restricts visibility when set).

### Dynamic planning advice for the Web planner

The current workstation Runtime Execution Contract is epoch 7 / 18 tools and the public Edge contract is epoch 8 / 19 actions. The progressive `herdr_skill` bootstrap advertises a read-only local method routed through `herdr_call`:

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

The result separates evidence from the decision: live compatible/rejected workers, scan-proven startable Agent kinds, a direct deterministic option, parallelism opportunities, and workspace/pane/worktree resource facts.

### Fresh GitHub PR / Auto-merge status

The runtime also exposes a read-only local method via `herdr_call` (`source=local_gh_api`, `fresh=true`, `cache_policy=bypass_connector_cache`):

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

Reads GitHub via the workstation's authenticated `gh` CLI (project root must be a live Herdr-managed Git root with `github.com` `origin`), returning deterministic `fingerprint` and optional `wait_ms: 20000` active monitoring.

## Connector and Automation credentials

Interactive Connectors are approved/revoked from any enrolled device:

```bash
herdr-mcp connector approve <approval-request-id>
herdr-mcp connector list
herdr-mcp connector inspect <connector-id|approval-request-id> [--json]
herdr-mcp connector revoke <connector-id> --confirm
herdr-mcp connector client create --name NAME --redirect-uri HTTPS_URL [--token-auth client_secret_post|client_secret_basic] [--json]
herdr-mcp connector client <list [--all]|inspect <client-id>|rotate <client-id> --confirm|revoke <client-id> --confirm> [--json]
herdr-mcp connector planner-control list | <approve|revoke> <request-id> --confirm
herdr-mcp connector label <connector-id> <platform-account>
herdr-mcp connector label <connector-id> --clear
herdr-mcp connector webchat-control <allow|deny> <connector-id> <device-id> <endpoint-ref> <provider> --confirm
herdr-mcp connector webchat-control allow-device <connector-id-or-platform-account> <device-id> --confirm
herdr-mcp connector webchat-control deny-device <connector-id-or-platform-account> <device-id> --confirm
herdr-mcp connector page-assist <allow|deny> <connector-id> <device-id> <endpoint-ref> --confirm
herdr-mcp connector page-assist orphans [list] [--device-id <device-id>]
herdr-mcp connector page-assist migrate --from <connector-id> --to <connector-id> [--idempotency-key <key>] [--plan-digest <digest>] [--confirm]
```

Unattended callers such as GitLab CI use independently revocable Automation Clients (`client_id` + `client_secret`, OAuth `client_credentials`):

```bash
herdr-mcp automation create --name "gitlab:group/project:prod" --device <device-id-or-unique-name>
herdr-mcp automation list
herdr-mcp automation rotate <svc_client_id> --confirm
herdr-mcp automation revoke <svc_client_id> --confirm
```

`HERDR_MCP_TOKEN` is only the local TCP runtime bearer and does not belong in ChatGPT or GitLab CI. See [ChatGPT Connector](chatgpt-connector.md).

## Health and logs

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8772/
herdr-mcp status
```

Runtime logs live under `~/.config/herdr-mcp/`:

```bash
tail -f ~/.config/herdr-mcp/server.log                  # runtime server
tail -f ~/.config/herdr-mcp/health-watchdog.log         # watchdog probes
tail -f ~/.config/herdr-mcp/link-prod.launchd.out.log   # production Link (macOS)
```

On loopback, `/mcp` uses `local_auth=loopback_open`: requests from loopback peers with a loopback `Host` and absent/loopback `Origin` are admitted without a bearer token; non-loopback or Edge paths require full auth, and `HERDR_MCP_TOKEN` remains available when explicit static-bearer authentication is configured. The official browser extension uses Chromium Native Messaging to reach the mode-`0600` `extension.sock` trusted IPC path, which strips browser-supplied `Authorization`.

## Watchdog

macOS supports an opt-in periodic health watchdog (`dev.herdr-mcp.health-watchdog`) managed by `bin/watchdog.sh` in a source checkout:

```bash
bin/watchdog.sh once        # run one /health probe now + update state file
bin/watchdog.sh status      # read the saved state file; no new probe
bin/watchdog.sh install     # install/reload the LaunchAgent
bin/watchdog.sh uninstall   # unload and remove the LaunchAgent
```

## UI language

```bash
herdr-mcp lang auto
herdr-mcp lang en
herdr-mcp lang zh
herdr-mcp lang ja
```

Pass `--lang en|zh|ja` on any `herdr-mcp` invocation for a one-shot override. The browser extension also supports English, Simplified Chinese and Japanese.

## Browser Native Messaging host & Extension

```bash
herdr-mcp native-host install
herdr-mcp native-host use standalone
herdr-mcp native-host status
herdr-mcp native-host use standalone --user-data-dir /home/box/chrome-profile/Fork-2
herdr-mcp native-host install --user-data-dir /home/box/chrome-profile/Fork-2 --user-data-dir /home/box/chrome-profile/Fork-3
herdr-mcp extension standalone <install [--ref REF] [--path PATH]|status>
```

On macOS and Linux this registers the Chromium host `dev.herdr.mcp` for STORE / STANDALONE / DEV (`extension standalone` manages the standalone unpacked bundle). See [Browser extension](extension.md).

```text
Chrome extension
  ↓ Native Messaging
native host
  ↓ local Unix socket
herdr-mcp runtime
```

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

See [Cloudflare Edge deployment](cloudflare-edge-deployment.md).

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

See [Runtime A/B](runtime-self-upgrade.md).

## Self update & Config

```bash
herdr-mcp update check
herdr-mcp update apply
herdr-mcp config [path|show|init [--edge-origin https://host]|set-edge-origin https://host]
herdr-mcp artifact import --url HTTPS_URL --path PROJECT_PATH [--sha256 HEX] [--capability-env NAME | --signed-url] [--overwrite] [--confirm-dirty] [--confirm-busy]
```

## Workstation Link & Advanced Daemons

Production Link is owned by the Rust runtime (`herdr-mcp link <status|run|install|uninstall|cutover|seal|migrate-runtime-control>`). The retired Node `bin/herdr-link` entrypoint is no longer shipped. Advanced daemon surfaces: `herdr-mcp service <install|status|start|stop|restart|rollback|uninstall>`, `herdr-mcp tcc-broker <install [--force]|status|uninstall>`, `herdr-mcp herdr-supervisor <install|status|enable|disable|start|stop|uninstall>`, `herdr-mcp host run [--port 8873]`.

## Single-process host migration

```bash
herdr-mcp host migrate --dry-run
herdr-mcp host migrate --execute
herdr-mcp host migrate --execute --force
herdr-mcp host migrate --execute --app
herdr-mcp host migrate --restore-bare
herdr-mcp host migrate --restore-split
herdr-mcp service rollback --restore-split
```

On macOS, `herdr-mcp host migrate` transitions split LaunchAgents into one protected host process (`herdr-mcp host run`): `--dry-run` inspects preflight state, `--execute` cuts over (`--force` bypasses TCC pause; `--app` switches to signed `~/Applications/Herdr MCP.app` / `single_host_app_v1`), `--restore-bare` restores the saved pre-app bare `single_host_v1` generation, and `--restore-split` reverses back to split LaunchAgents. On Linux and Windows, `host migrate` is unsupported and `herdr-mcp service rollback --restore-split` explicitly restores the split layout (Windows also provides `herdr-mcp service rollback` backed by `state.db`). See [Runtime upgrades](runtime-self-upgrade.md).

## Core `config.json` fields (standalone & terminal channels)

`~/.config/herdr-mcp/config.json` controls standalone operation, project roots, and optional terminal channels (see [Terminal channels & standalone mode](terminal-channels.md)):

| Field | Description |
| --- | --- |
| `runtime.backend` | `none` (fresh-install default when `herdr` is absent; keeps built-in `pty` on macOS/Linux/Windows and registered `tmux`/`rex` endpoints) \| `herdr-core` \| `tui` (fresh-install default when `herdr` is found); zero silent fallback |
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
| daily terminal operations | `hm ls` / `hm read` / `hm run` / `hm send` |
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
