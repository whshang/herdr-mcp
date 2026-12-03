import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { test } from "node:test";

import { decidesEdgeDeploy, isEdgeDeployPath, selectDeployedBaseline } from "../scripts/edge-deploy-scope.mjs";

const ROOT = new URL("..", import.meta.url);

function runScope(changedFiles) {
  return execFileSync(process.execPath, [new URL("scripts/edge-deploy-scope.mjs", ROOT).pathname], {
    input: changedFiles.join("\n"),
    encoding: "utf8",
  }).trim();
}

function runBaseline(candidateLines) {
  return execFileSync(
    process.execPath,
    [new URL("scripts/edge-deploy-scope.mjs", ROOT).pathname, "--deployed-baseline"],
    { input: candidateLines.join("\n"), encoding: "utf8" },
  ).trim();
}

test("user changes Edge code | Given a commit touching the Worker tree | When the deploy scope runs | Then the production Worker deploys", () => {
  assert.equal(decidesEdgeDeploy(["edge/cloudflare/src/index.ts"]), true);
  assert.equal(decidesEdgeDeploy(["edge/cloudflare/wrangler.prod.toml"]), true);
  assert.equal(decidesEdgeDeploy(["edge/cloudflare/src/index.ts", "crates/herdr-mcp/src/main.rs"]), true);
});

test("user changes the root contract inputs | Given package.json, the lockfile or the deploy workflow | When the deploy scope runs | Then the production Worker deploys", () => {
  for (const path of [
    "package.json",
    "package-lock.json",
    ".github/workflows/cloudflare-edge.yml",
  ]) {
    assert.equal(isEdgeDeployPath(path), true, path);
  }
});

test("user edits Edge documentation | Given a markdown-only change under edge/cloudflare | When the deploy scope runs | Then production is left alone", () => {
  assert.equal(decidesEdgeDeploy(["edge/cloudflare/README.md"]), false);
  assert.equal(decidesEdgeDeploy(["edge/cloudflare/docs/deployment.md"]), false);
  assert.equal(decidesEdgeDeploy(["edge/cloudflare/src/index.ts", "edge/cloudflare/README.md"]), true);
});

test("user touches the test transport bootstrap | Given scripts/ci-herdr-runtime.sh | When the deploy scope runs | Then production is left alone", () => {
  assert.equal(decidesEdgeDeploy(["scripts/ci-herdr-runtime.sh"]), false);
  assert.equal(decidesEdgeDeploy(["scripts/ci-herdr-runtime.sh", "crates/herdr-mcp/src/main.rs"]), false);
});

test("user leaves an Edge change behind a later unrelated commit | Given the cumulative change set since the last deployed commit | When the deploy scope runs | Then the pending Edge change still deploys", () => {
  // The commit that introduced the Edge change may no longer be the tip, so the
  // scope is fed the range since the last deployed commit, not one diff.
  assert.equal(
    decidesEdgeDeploy([
      "edge/cloudflare/src/index.ts",
      "docs/i18n/en/automation.md",
      "crates/herdr-mcp/src/main.rs",
    ]),
    true,
  );
});

test("user changes an unrelated surface | Given docs, Rust or extension files | When the deploy scope runs | Then production is left alone", () => {
  assert.equal(decidesEdgeDeploy(["docs/i18n/en/automation.md"]), false);
  assert.equal(decidesEdgeDeploy(["crates/herdr-mcp/src/runtime_adapter.rs"]), false);
  assert.equal(decidesEdgeDeploy(["extension/background.js"]), false);
  assert.equal(decidesEdgeDeploy(["edge/other/worker.ts"]), false);
});

test("user replays a commit | Given no readable change set | When the deploy scope runs | Then the verified commit still deploys", () => {
  // Unknown is not evidence of an unrelated change: skipping would leave
  // production behind the tree CI just verified.
  assert.equal(decidesEdgeDeploy([]), true);
  assert.equal(decidesEdgeDeploy(["", "  "]), true);
  assert.equal(decidesEdgeDeploy(Array.from({ length: 300 }, (_, i) => `docs/page-${i}.md`)), true);
});

test("user reads the workflow decision | Given the same changed files as CLI input | When the script runs | Then it prints the same decision", () => {
  assert.equal(runScope(["edge/cloudflare/src/index.ts"]), "true");
  assert.equal(runScope(["scripts/ci-herdr-runtime.sh"]), "false");
  assert.equal(runScope([]), "true");
});

test("user checks what production runs | Given the recent green runs of this workflow | When the baseline is selected | Then only a run whose deploy job succeeded counts", () => {
  // A superseded run and an out-of-scope run both finish `success` with the
  // deploy job skipped; treating either as "deployed" would start the next
  // cumulative range at a commit that never reached production.
  assert.equal(
    selectDeployedBaseline([
      { run_id: "3", head_sha: "superseded", deploy_succeeded: false },
      { run_id: "2", head_sha: "out-of-scope", deploy_succeeded: false },
      { run_id: "1", head_sha: "base", deploy_succeeded: true },
    ]),
    "base",
  );
  assert.equal(
    selectDeployedBaseline([{ run_id: "1", head_sha: "only", deploy_succeeded: true }]),
    "only",
  );
  assert.equal(
    selectDeployedBaseline([{ run_id: "1", head_sha: "skipped", deploy_succeeded: false }]),
    "",
    "no deployed run must stay empty so the workflow fails open and deploys",
  );
  assert.equal(selectDeployedBaseline([]), "");
});

test("user changes Edge and a later commit supersedes it | Given the superseded run never deployed | When the next green run resolves its baseline | Then the cumulative range still contains the Edge change", () => {
  const baseline = selectDeployedBaseline([
    { run_id: "3", head_sha: "superseded-edge-commit", deploy_succeeded: false },
    { run_id: "1", head_sha: "base", deploy_succeeded: true },
  ]);
  assert.equal(baseline, "base");
  // `compare base...head` therefore carries the superseded Edge change.
  assert.equal(
    decidesEdgeDeploy(["edge/cloudflare/src/index.ts", "docs/i18n/en/automation.md"]),
    true,
  );
});

test("user asks the CLI for the deployed baseline | Given run history lines | When the script runs | Then it prints the newest actually deployed sha", () => {
  assert.equal(runBaseline(["30 abc000 0", "20 def111 0", "10 aaa999 1"]), "aaa999");
  assert.equal(runBaseline(["10 aaa999 1"]), "aaa999");
  assert.equal(runBaseline(["10 aaa999 0"]), "");
  assert.equal(runBaseline([]), "");
  assert.equal(runBaseline(["malformed"]), "");
});
