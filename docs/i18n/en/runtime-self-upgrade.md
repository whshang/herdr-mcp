# Runtime upgrades

*A/B upgrade the local runtime without breaking remote development.*

herdr-mcp separates the public connection plane from the local runtime plane.

For ChatGPT, the Edge origin, OAuth identity and MCP URL should remain stable. On the workstation, the herdr-mcp runtime can be upgraded, validated, switched and rolled back without reconnecting the Connector.

```text
ChatGPT
  │ stable MCP/OAuth origin
  ▼
Cloudflare Edge
  │ persistent workstation WSS
  ▼
herdr-link
  │ active generation pointer
  ├───────────────┐
  ▼               ▼
runtime A       runtime B
127.0.0.1:8772 127.0.0.1:8773
```

## The problem it solves

Without separation, a local upgrade can affect the public path, OAuth identity, in-flight tool calls and ChatGPT sessions at the same time.

A/B deployment separates:

- building a candidate runtime;
- validating that runtime;
- sending new traffic to it;
- draining the previous runtime.

## What is a runtime generation

A generation is one independently addressable local herdr-mcp runtime:

```text
generation A
  current stable runtime

generation B
  candidate runtime
```

`herdr-link` owns the active-generation pointer. Edge does not need to know local port changes.

Therefore:

```text
runtime switch != Connector switch
```

## DEV / PROD is a provenance plane over generations

Current runtimes expose an explicit source-development plane on top of the same generation machinery. It does not create a third permanent runtime environment:

```text
PROD
  published / verified installed binary
  pinned recovery source

DEV
  repo/worktree build with source provenance
  activated as a managed generation
```

For normal source dogfooding, use:

```bash
herdr-mcp dev status
herdr-mcp dev sync
herdr-mcp dev rollback
```

`dev sync` pins the current PROD binary/checksum before activating a repo-built DEV generation, and the switch is accepted only after server/Link generation reconciliation. `dev rollback` returns to that pinned PROD source instead of rebuilding source or guessing which previous generation was stable. The lower-level `bin/herdr-runtime-generation ...` commands remain useful for implementation/UAT work, but they are not the normal maintainer entry for source dogfooding.

Runtime DEV/PROD is unrelated to the browser extension's DEV/STANDALONE/STORE identities.

## A/B is not a process manager

The generation manager does not start arbitrary commands. The recommended flow is:

1. build candidate;
2. start candidate on a new loopback endpoint;
3. register generation;
4. run health and contract checks;
5. activate;
6. observe;
7. remove old generation later.

Process creation and traffic activation stay separate.

## CLI

```bash
bin/herdr-runtime-generation status

bin/herdr-runtime-generation register \
  --generation candidate-<id> \
  --endpoint http://127.0.0.1:8773/mcp \
  --runtime-version <version>

bin/herdr-runtime-generation activate --generation candidate-<id>

bin/herdr-runtime-generation rollback

bin/herdr-runtime-generation remove --generation candidate-<id>
```

Start with `status` before any upgrade or rollback. Do not infer the active runtime from an old deployment log.

Lifecycle mutations must never use `launchctl submit`. An inferred launchd job may replay after the command exits, so a destructive rollback/update can run more than once. Use the managed lifecycle command directly from an independent process, or an explicit one-shot plist with `RunAtLoad=true` and `KeepAlive=false`.

## Activation gate

A candidate becomes active only after validation:

1. endpoint reachable;
2. health/discovery works;
3. real `tools/list` succeeds;
4. public tool contract matches the current contract epoch;
5. optional runtime version checks pass;
6. observation checks remain healthy when required.

The current first-party DEV/PROD public Edge contract is **epoch 8 / 19 actions**, while the workstation Runtime Execution Contract is **epoch 7 / 18 tools**. The immediately previous frozen epoch-6, epoch-5, and epoch-4 contracts and the frozen epoch-2 catalog remain only as bounded rollback/compatibility baselines; epoch 3 is historical only, and the public Edge epoch-3 identity remains a bounded non-DEV/PROD baseline. Exact build hashes are release evidence, not long-lived documentation facts. Activation follows the current frozen contract definitions.

## Runtime upgrade and contract migration are different

Runtime A/B means:

> replace implementation while keeping the public contract.

Examples:

- fix filesystem behavior;
- improve snapshot fallback;
- improve execution reliability;
- change internal relay behavior without changing tools.

A tool surface change is different:

```text
runtime implementation upgrade
    !=
public MCP contract migration
```

Contract migrations affect ChatGPT tool snapshots, Edge compatibility and Link expectations. They require an explicit epoch migration process.

### Crossing one epoch (N → N+1)

Selecting a release has two independent steps: discovery and admission.

**Discovery** answers “which release should this workstation install next”. It reads the GitHub releases index and the attested manifests on the configured channel, using each manifest's `contract`, `state_schema`, `contract_migration`, and `state_schema_migration`. It selects the highest release this runtime can admit. When that release is not admissible, it selects the first attested hop that still leads to the highest release and prints the remaining hops as exact `herdr-mcp update apply --manifest <url>` commands. One command installs only that hop. When no attested hop leads to the highest release, discovery refuses and names the local contract epoch, local state schema, and target release.

**Admission** then validates that selected manifest before anything is downloaded. Every released updater implements admission as exact equality: the manifest `contract` identity `{epoch, hash, tool_count}` must equal the running Runtime's contract identity, otherwise the update fails closed with `release manifest contract identity mismatch`. No released v1.0.x (epoch 4) can therefore update directly to an epoch-5 release on any channel, and the result is a refusal, not a fallback to another release.

Accepting exactly one epoch forward is **planned**, not implemented in any released updater. It would be declared inside `runtime-manifest.json`:

```json
"contract": { "epoch": 5, "hash": "sha256:<epoch-5>", "tool_count": 18 },
"contract_migration": {
  "from": { "epoch": 4, "hash": "sha256:<epoch-4>", "tool_count": 18 },
  "state_schema_from": 15
}
```

The declaration would be part of the manifest bytes already covered by the existing GitHub artifact attestation of the manifest digest.

Planned admission rule, with `L` the local contract identity and `M` the manifest `contract`:

1. `M == L` — ordinary same-contract update, unchanged.
2. `M != L` — accept only when all of the following hold: `M.epoch == L.epoch + 1`; `contract_migration` is present and well formed; `contract_migration.from` equals `L` exactly (epoch, hash, tool_count); `contract_migration.state_schema_from` equals the local state schema; and `manifest.state_schema` equals the local state schema.
3. Everything else is refused before anything is installed, with an error naming the local and target epochs: an epoch skip greater than one, a lower epoch, a mismatched `from` hash or tool count, a missing or malformed declaration, or unknown extra fields inside `contract_migration`.

All other gates are unchanged and still run: manifest attestation, tag/source_ref identity, asset sha256, candidate probe, health-gated activation, update fence and channel rules. On a cross-epoch update the downloaded candidate would be probed against the target contract `M`, not `L`.

`update auto` runs the same discovery and the same admission check as the interactive command, so it may cross one planned epoch under exactly that rule and remains PROD + Stable only. This protocol does not permit a state-schema migration; schema changes still need the explicit major-migration path.

### The v1.0.4 bridge is planned and unpublished

The ordinary v1.0.x → v1.1 path is two steps: `herdr-mcp update` to the v1.0.4 epoch-4 bridge (identical contract identity, so it is an ordinary same-contract update), then `herdr-mcp update` to the first v1.1 release whose manifest declares `contract_migration` from epoch 4 (planned v1.1.0-rc.2).

v1.0.4 is a **planned, unreleased** bridge. Until it is published there is no installable bridge, and v1.1.0-rc.1 is not reachable from v1.0.x.

Once v1.0.4 is published, released v1.0.0–v1.0.3 update to it normally. Its `version` output also prints a legacy compatibility line containing `contract epoch 2 / 18 tools`, so the candidate probe those released updaters already run accepts the bridge. Both the foreground `herdr-mcp update` and the macOS background stable scheduler (`update auto`) install it. No manual install is required.

The second step still depends on the planned `contract_migration` admission rule, which no released updater implements. v1.1.0-rc.1 does not declare `contract_migration`, so only the first v1.1 release that does (planned v1.1.0-rc.2) can be admitted from the v1.0.4 bridge.

### Rollback after an epoch crossing

`herdr-mcp rollback` re-activates the previously installed generation (for example 1.1 → v1.0.4). It is a service rollback, so the platform boundary matters:

- on macOS, a successful install/activation records a ready service rollback (the previous service definition and the previous generation) and `herdr-mcp rollback` revalidates and re-activates it;
- on Windows, public `herdr-mcp service rollback` uses `state.db` (`runtime_generations` and `service_rollbacks`) as the single source of truth; Linux writes no post-success service rollback record (`herdr-mcp service rollback --restore-split` handles explicit Linux/Windows topology reversal).

Both sides use state schema 15, so no database restore is needed, and durable state written after the update is not rewound. Inspect the real service/state before relying on it.

- `browser_dispatches.message_canonical_digest` is a nullable additive column, not a numbered migration. A schema-15 epoch-4 binary opens the same database and ignores the column; rows written before it stay `NULL` and reconcile raw-only, which is fail-closed rather than a fabricated canonical match.
- Once [PR #605](https://github.com/whshang/herdr-mcp/pull/605) lands, releases containing that fix will preserve an explicit webchat-control deny during 1.1 re-registration, so rollback to epoch 4 will not widen permissions.

## Switching traffic

Activation changes the local routing pointer:

```text
before
new requests → A

activate B

after
new requests → B
existing requests → A drains
```

The desired result:

- persistent WSS remains connected;
- Edge URL remains unchanged;
- OAuth identity remains unchanged;
- already delivered work is not executed twice.

## Rollback

Rollback returns new requests to a previous known-good generation:

```bash
bin/herdr-runtime-generation status
bin/herdr-runtime-generation rollback
```

Runtime rollback is not business rollback. It does not undo Git changes, files, remote services or Agent side effects already performed by a previous runtime.

## Local control state

Generation state stores:

- generation specifications;
- desired active generation;
- observed active generation;
- previous/last-good generation;
- activation observations.

It is workstation control state, not repository source, and does not store bearer credentials.

## Heartbeats and Edge state

The workstation link reports active runtime identity through heartbeat data.

Edge can therefore observe:

```text
workstation online
active generation changed
runtime version changed
```

A short delay while heartbeat state converges does not necessarily mean activation failed. Verify local generation state and subsequent heartbeat updates.

## Recommended upgrade flow

```text
Inspect current state
  ↓
Build candidate
  ↓
Start candidate
  ↓
Register generation
  ↓
Validate health + contract
  ↓
Activate
  ↓
Observe real usage
  ↓
Remove old generation later
```

If a step fails:

- before activation: fix candidate;
- after activation: evaluate rollback;
- uncertain mutation delivery: inspect first, never blindly repeat.

## Upgrading an existing v0.4.8 installation to 1.0

For an ordinary enrolled user, the supported path is intentionally one command:

```bash
herdr-mcp update
```

The user does **not** download a 1.0 binary manually, run `update major-apply`, recreate the Worker, re-pair devices, or re-add the ChatGPT Connector. The immutable v0.4.8 updater first discovers the schema-5 v0.4.9 migration bridge. That bridge runs only as the original update job's detached worker; it is not installed as the production service. It downloads and attests the compatible schema-15 / Runtime Contract epoch-4 Runtime, invokes that Runtime's qualified major migration while the exact v0.4.8 service is still the source, and then asks the new Runtime to reconcile the already-proven Cloudflare Worker in place.

The Worker identity and public origin remain stable. Durable Objects, secrets, known optional bindings, enrolled devices, OAuth issuer and Connector records are retained. Cloudflare authorization may open in the browser during the same update job. If more than one accessible Cloudflare account contains the same Worker name, the update fails closed unless the non-secret `CLOUDFLARE_ACCOUNT_ID` disambiguator is supplied. If the foreground v0.4.8 updater reaches its bounded watch timeout while authorization is still pending, the detached migration continues; a second update command is not required.

The bridge keeps the exact v0.4.8 binary and schema-5 database snapshot as N-1 rollback material before migration. `herdr-mcp update major-rollback` remains the explicit recovery command if the migrated Runtime must be reverted. `update major-apply` remains an operator-level primitive used by the bridge and recovery/UAT workflows, not the normal v0.4.8 user instruction.

This one-command contract covers the schema-5 v0.4.8 → 1.0 boundary only. The planned v1.0.4 epoch-4 bridge is a different boundary: once that unpublished release exists, released v1.0.0–v1.0.3 install it with ordinary foreground `herdr-mcp update` and the macOS background stable scheduler (`update auto`). See [the v1.0.4 bridge section](#the-v104-bridge-is-planned-and-unpublished).

## `herdr-mcp update`

`herdr-mcp update` uses the generation mechanism.

It is suitable for:

- same contract epoch updates;
- candidate validation and controlled switching.

It is not a shortcut for:

- public contract changes;
- Edge/OAuth migration;
- Domain/DNS changes;
- unrelated Herdr daemon upgrades.

Those are separate release planes.

## Release planes

```text
Public Edge plane
Worker / Durable Object / OAuth / public MCP relay

Local runtime plane
herdr-link / runtime generation
```

Keeping them separate reduces the blast radius of releases.

## Security rules

- candidates must stay on loopback endpoints;
- contract mismatches cannot become active;
- delivered mutations are never duplicated because of a switch;
- old generations drain before removal;
- credentials stay outside generation state;
- inspect real Git/Agent/service state before and after rollback;
- contract migration and domain mutation are not normal self-update operations.

## After the upgrade: macOS prompt and legacy Worker messages

Two things operators meet on the first update to 1.1, and after every update.

**The one-time macOS Documents prompt.** Every runtime update installs a new
generation binary under `runtime/generations/rust-<sha256>/`. An unsigned binary
is a new macOS privacy (TCC) identity, so the first `~/Documents`, `~/Desktop` or
`~/Downloads` access made on behalf of the new generation asks for permission
once:

```text
"herdr-mcp" would like to access files in your Documents folder.
```

Click **Allow**. Nothing else is needed, and the grant holds for that generation.
Implicit runtime paths no longer touch those folders at all: classifying a path
is a pure lexical comparison (case-insensitive, because APFS is), project
discovery and work-tailer scopes skip a protected folder instead of probing it,
and protected reads, writes, Git metadata and commands go through the stable
broker (`HERDR_MCP_TCC_BROKER=1`) or through the Herdr pane that already owns the
folder. The only resolution that can still reach the prompt is the symlink
fallback, which is bounded, so it degrades one answer instead of parking the
control path. A pending prompt therefore no longer stalls unrelated control
requests; an access that must really read that protected folder still waits
until the prompt is answered, and `herdr-mcp doctor` reports the resulting state.
The update result also carries a `macos_documents_tcc_prompt` notice, so an
unattended update is not mistaken for a control-plane failure.

**`ok: false` from an updater at or before `v1.1.0-rc.8`.** That updater chained
the separate fleet Worker release into the runtime result, so a Worker
credential or reconciliation problem ended the upgrade with `ok: false` and
`update_succeeded_worker_update_required` — even though the runtime update
committed and its health gate passed. That is expected and it is not a failed
upgrade. A pre-`v1.1.0-rc.9` updater can still attempt that Worker step even
when it is only updating the Runtime (for example `update apply --manifest
<newer manifest>` from an older installed Runtime, on the stable or preview
channel); the attempt is non-fatal for the Runtime, which is already updated,
and only the separate Worker release below is left. Confirm the runtime first:

```bash
herdr-mcp --version
herdr-mcp update status
herdr-mcp doctor
```

`update status` classifies the recorded runtime job as `runtime_outcome`, so a
succeeded runtime is reported as a success even when the recorded detail still
carries the legacy Worker text. Updating the fleet Worker is a separate,
explicit operator step:

```bash
herdr-mcp worker update
```

From `v1.1.0-rc.9` onward `update apply` is runtime-only: Worker drift is a
non-fatal `worker_update_required` notice with `next_action:
herdr-mcp worker update`, and the top-level result reports `ok: true`.

## Upgrade Notes: tmux Write Opt-In & Single-Process Service Migration

### Behavior change: tmux writes are off by default

Starting in 1.5+, `herdr_mcp.terminal.{run,send,keys,kill}` against registered `terminals.tmux` endpoints are **disabled by default**. Any write without an explicit opt-in fails closed with `write_opt_in_required`, and capability summaries report write verbs as `unavailable` (`write_opt_in: false`).

If your existing `config.json` already configures `terminals.tmux` and you intend to permit managed pane writes, add those aliases to `terminals.tmux_write_opt_in`:

```json
{
  "terminals": {
    "tmux": {
      "default": "/tmp/tmux-501/default"
    },
    "tmux_write_opt_in": [
      "default"
    ]
  }
}
```

### Single-process service migration (macOS, Linux & Windows)

`herdr-mcp` provides an explicit single-host layout (`herdr-mcp host run`) that consolidates the legacy split background processes (server, Link, Herdr supervisor, and watchdog) into one protected host process while retaining the macOS TCC broker (`broker_retirement_state`: `retained_compatibility`).

**Production migration is owner-run** from an independent local terminal—never from inside a managed `herdr_exec` session (`HERDR_MCP_EXEC_ID` is rejected) and never triggered automatically by CI or an unattended agent.

macOS migration commands (`crates/herdr-mcp/src/service_manager/macos/migrate.rs`):

```bash
herdr-mcp host migrate --dry-run
herdr-mcp host migrate --execute
herdr-mcp host migrate --execute --force
herdr-mcp host migrate --execute --app
herdr-mcp host migrate --restore-bare
herdr-mcp host migrate --restore-split
```

Linux & Windows explicit rollback (`crates/herdr-mcp/src/linux_service_manager/migration.rs`, `crates/herdr-mcp/src/windows_rollback.rs`):

```bash
herdr-mcp service rollback
herdr-mcp service rollback --restore-split
```

Command behavior:

- `herdr-mcp host migrate` / `herdr-mcp host migrate --dry-run`: read-only preflight inventory (`preflight_ok`, `preflight_issues`), LaunchAgent/TCC check, and migration journal summary; makes no service changes.
- `herdr-mcp host migrate --execute`: journaled split-to-single-host cutover. Stages the target generation and single-host plist, backs up the split plists and forward archive, checks TCC authorization (pausing with `tcc_authorization_required` unless granted or overridden with `--force`), stops the old Link/server/supervisor with exit proof before starting the single host, and verifies health and single Link before committing. Any pre-commit failure automatically aborts and restores the split topology; once `cutover_committed=true`, it never auto-restores split.
- `herdr-mcp host migrate --execute --app`: explicit opt-in switch on macOS (from `split_candidate_v1` or bare `single_host_v1`) to locally signed `~/Applications/Herdr MCP.app` (`single_host_app_v1`; requires `--execute` and cannot combine with `--dry-run`, `--force`, or `--restore-split`). Pauses on the first switch with `authorization_required` (exit code 2) for a one-time Full Disk Access grant via `herdr-mcp permissions grant`; re-running `herdr-mcp host migrate --execute --app` commits the switch, and subsequent updates keep the same local signing identity and TCC authorization.
- `herdr-mcp host migrate --restore-bare`: explicit macOS recovery from `single_host_app_v1` back to the saved pre-app bare `single_host_v1` generation (cannot combine with `--dry-run`, `--execute`, `--force`, `--app`, or `--restore-split`).
- `herdr-mcp host migrate --restore-split`: explicit post-commit reverse migration (cannot combine with `--dry-run`, `--execute`, or `--force`). Uses an independent reverse journal, the forward archive, and a single-host recovery backup to stop the single host, restore split plists, verify plist hashes, MCP, TCC, and single Link, and write non-secret evidence with a production drill checklist; a mid-way failure restores the exact single-host state. Crossing a TCC boundary may require re-authorizing protected-folder access. On Linux and Windows, `host migrate` is unsupported; `herdr-mcp service rollback --restore-split` performs the explicit topology reversal, and Windows also exposes `herdr-mcp service rollback` backed by `state.db` (`runtime_generations` + `service_rollbacks`).
- Windows physical-machine migration constraint: commands invoked via `hc exec` / `hc run` run inside a Job Object that terminates descendant processes spawned by `install` when the command exits; live Windows `install` runs must detach from that job via `Win32_Process::Create` (for example `Invoke-CimMethod Win32_Process Create`).

## Acceptance criteria

A successful A/B upgrade proves:

- candidate healthy;
- contract gate passed;
- active generation changed;
- Edge heartbeat converged;
- new requests use the candidate;
- Connector/OAuth identity remained stable;
- a real MCP call succeeded;
- rollback target remained available during observation.

Related:

- [Cloudflare Edge deployment](cloudflare-edge-deployment.md)
- [CLI reference](cli-reference.md)
- [Troubleshooting](troubleshooting.md)
- [Architecture](architecture.md)
