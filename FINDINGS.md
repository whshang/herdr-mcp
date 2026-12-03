# Findings

Lessons from daily commit reviews. Each entry uses the template below. When the
same lesson is recorded on 3 distinct review dates, move it to RULES.md
(see the maintenance rules in AGENTS.md). `Seen N×` counts distinct review dates.
Each entry keeps its one-line rule, the core reason, and the distinct review
dates; the full per-PR evidence lives in the Git history of this file.

Template:

**<one-line rule>**
- <core reason and consequence>
- Seen N× (YYYY-MM-DD, YYYY-MM-DD).

---

**A build that must not reach the stable channel needs a prerelease-suffixed version (`-rc.N`), not only the GitHub prerelease flag.**
- v1.0.4 was tagged from 0c840628 (#606) with version `1.0.4`; the release was then flagged prerelease on GitHub, but the stable updater selects by semver only.
- Seen 1× (2026-10-13).

**A newer runtime must never write a persisted value that an older runtime reads as a wider permission after rollback.**
- e44688a0 (on main) made registration insert `webchat_control_allowed = 1` and re-registration overwrite a stored `0`; epoch 4 reads `!= 0` as allowed, so rollback widened permissions.
- Seen 1× (2026-10-12).

**Never edit an applied migration; add a new migration or a code-path change.**
- 3e68870d edited the text of applied `MIGRATION_V7`, against the module's own rule; caught by audit before merge…
- Seen 1× (2026-10-12).

**Cross-layer action parameters must be verified from the real native-entry hop; per-layer unit passes do not prove the bridge forwards them.**
- #592 (7a913e2b / db142028) added `press` and `extract_table`, but `handleBrowserActuation` omitted `key` / `max_rows` on the background hop.
- Seen 1× (2026-10-13).

**Before lengthening one wait, recompute the full-chain budget and separate slow-load timeouts from registration self-cancellation.**
- #620: c72ea013 raised the create-scope handshake from 8s to 30s; that made the worst-case create path ~73s and exceeded the 53s Rust broker wait (074703c5 body: "Follow-up to c72ea013").
- Seen 1× (2026-10-13).

**When a Skill reference file changes, update its `manifest.json` digest in the same change.**
- #625: 47267e30 edited `references/browser-control.md` without updating the Skill manifest hash (AGENTS.md already requires same-change digest updates).
- Seen 1× (2026-10-13).

**A harness fake reply proves the relay contract only; do not name or treat it as live runtime enforcement.**
- #611: cb4d4256 initially framed the Edge no-grant stop case as the user seeing "the runtime fail-closed refusal" while the refusal was a fake device reply and an undefined trace could still satisfy a "no grants" assertion…
- Seen 1× (2026-10-13).

**Do not merge a change that still edits a published or tagged release note after a review asked for that edit to move.**
- #712 squash 80b3cc24 (2026-10-27) still added a current "Agent 编排与上下文控制" section and a current known-issue line to `docs/releases/v1.1.0.md`.
- Seen 1× (2026-10-27).

**When retiring a persisted locator, migrate or delete dependent evidence in the same transaction.**
- #743 / 46e4d1b5 (2026-10-29) retired the old-parent ChatGPT locator on reparent but left its `browser_source_turns` row behind.
- Seen 1× (2026-10-29).

**Source-turn binding verification must cover every live ChatGPT chip rendering of the same mention, not only the mention-prefix forms listed in the issue.**
- #760 / bd8866f3 (#759) stripped leading `@`/`$`/bare/fenced mentions and passed real SQLite tests for those forms; same-day #777 UAT still got `source_turn_not_found` when the model re-rendered the app chip (markdown link, display label, invisible controls).
- Seen 1× (2026-10-30).

**Do not treat missing local doctor evidence as an authoritative Edge WebChat grant absence.**
- #772 / da451e61 (merged #782 / e11ab407 on 2026-10-30) printed `WebChat grants: state=absent` and "extension consent gates browser control" whenever the local state DB had no connector-attributed dispatch evidence.
- Seen 1× (2026-11-01).

**A refused `browser_session.create` must project an allowlisted extension rejection code, not `reason: null`.**
- #706 / 92de55c3 (2026-10-27) sanitized first-attempt `session.create` error evidence and dropped the extension's `result.error`, so every refused create returned `code: rejected, reason: null`.
- Seen 1× (2026-11-01).

**An unattended `update apply` must not start an interactive Cloudflare or browser login.**
- 3561a7f5 (2026-09-16) chained a fleet Worker update after a successful runtime `update apply`.
- Seen 2× (2026-11-01, 2026-11-02).

**A runtime `update apply` must stage the matching standalone extension (and doctor must detect version/content drift), not only swap the runtime binary.**
- #833 / #838 (6ccd3ea4): MBP PROD ran runtime 1.1.0-rc.11 while `extensions/standalone/current` was still the copy staged on 2026-10-30 from 23a3421c.
- Seen 1× (2026-11-02).

**Do not merge or tag a prerelease whose authored notes fail validate-release-notes; a later commit on main does not repair the tagged tree.**
- #853 / 6b2a8886 (2026-11-03) merged `docs/releases/v1.1.0-rc.14.md` without a Compatibility section.
- Seen 1× (2026-11-03).

**The extension version guard must bind the newest release-shaped tag; a green SKIP, or a pass against an archive or older tag, is not a version check.**
- #852 CI run 41561697747 was green while the guard printed `SKIP · no v* release tag resolves locally or on origin`.
- Seen 1× (2026-11-03).

**Do not merge while tip-acceptance CHANGES_REQUESTED citation or contradiction blockers remain unfixed.**
- #878 squash a7899460982270d0c43e44d78fc2a170946dc719 (reviewed tip 4d2caff15c7348ab91285265f40b7f66fe536c6a) landed after grok comment 6738555309 and the droid tip-AC review on that tip both returned CHANGES_REQUESTED.
- Seen 1× (2026-11-09).

**Do not merge a release note that still calls a device generation current after the same commit has already recorded the newer generation.**
- #892 merge 9e932686bc6f (2026-11-10) included pre-merge fix 659c75608c2c for the four acceptance blockers, then review 5837308105 returned LGTM.
- Seen 1× (2026-11-10).

**A single-writer mutation lease must fail closed on path canonicalization and store-query errors, and cover every mutating tool, in the landing that introduces the lease—not in a same-day hardening follow-up.**
- #923 / 3759bb15b78e (2026-11-12 14:38) added durable `mutation_leases` with fencing tokens.
- Seen 1× (2026-11-12).

**A "rejected before forwarding" regression fixture must record every byte and RPC the peer receives, including the admission handshake, not only the RPC the claim names.**
- #944 / 83cc156fbc8c (2026-11-16) CHANGELOG says a mismatched `expected_core_target` returns `herdr_core_target_changed` / `not_delivered` "在 hello/server.status 读取转发前".
- Seen 1× (2026-11-16).

**A frozen runtime execution epoch must be registered in the Edge compatible window in the same landing that freezes it.**
- 366c6b9b (#951, merged 2026-11-17 02:02 +08) froze runtime-exec epoch 6 (`sha256:9221eb8c…ba6e`) and made `herdr_call.params` accept an object or a JSON string, but `edge/cloudflare/src/contracts/runtime.ts` still held epoch 5 in the current slot and had no epoch-6 entry, so a workstation advertising epoch 6 was outside `COMPATIBLE_RUNTIME_CONTRACTS` and the Edge `hello` gate refused it.
- Seen 1× (2026-11-18).

**A persistence regression test must wait for the durable evidence, not read the filesystem right after the status flip.**
- #1021 (75ba6b9f, 2026-11-18 18:14) moved session-end `.spool` persistence ahead of the SQLite settle and outside the state lock; its `completed_session_evidence_survives_restart_without_reexecution` still asserted the spool inode's mode immediately after `wait_until_closed` returned `running=false`, so `fs::metadata` could unwrap `NotFound` under load.
- Seen 1× (2026-11-18).

**A cache added to a hot path must land with invalidation on every mutation path, bounded waiter recovery and expiry, not a next-day hardening pass.**
- #1020 (7cda9464, 2026-11-18 20:35) cached `herdr_inspect` managed-root `git status`.
- Seen 1× (2026-11-19).

**A release-manifest field that gates cross-version admission must be derived from the frozen previous contract and admitted by a previous-host test, not carried as a literal from the last migration.**
- `scripts/build-rust-release-manifest.mjs` still hardcoded `15`, so v1.2.0's `runtime-manifest.json` wrote `contract_migration.state_schema_from = 15` and `state_schema_migration 15->16` while epoch 5 and epoch 6 both use `SCHEMA_VERSION` 16; a v1.1.1 host (epoch 5, schema 16) was rejected at the `release_plan` admission check, which is why v1.2.1 (#1098, 2026-11-20) exists two days after v1.2.0.
- Seen 1× (2026-11-19).

**A first-device bootstrap path must be exercised end to end before a release claims self-service enrollment.**
- Issue #1101 (opened 2026-11-24) reports a first Worker bootstrap on 1.2.1 that ends `pairing_admin_required` although no device is enrolled; per #1102's own reading of `index.ts` and `device-registry-do.ts`, Edge authenticates fleet-admin on `POST /devices/pairings` before it parses the body, so the very first pairing gets 401/403 before any mutation.
- Seen 1× (2026-12-01).
