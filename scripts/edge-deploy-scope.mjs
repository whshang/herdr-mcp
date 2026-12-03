#!/usr/bin/env node
/**
 * Production Edge deploy scope (D13A).
 *
 * The production Worker is deployed by a `workflow_run` follow-up of the shared
 * `CI` workflow instead of a second, independently gated `push` workflow, so a
 * deploy can no longer start before CI on `main` is green. `workflow_run` has no
 * `paths:` filter, so the scope the retired `push` trigger used to provide is
 * re-applied here to the change set between the commit this workflow last
 * deployed (its last successful run on `main`) and the commit the green `CI` run
 * verified — the cumulative range, not one commit's own diff, because an Edge
 * change can be introduced by a commit that a later non-Edge commit replaces at
 * the tip:
 *
 *   edge/cloudflare/**                        Edge Worker, scripts, tests, config
 *   !edge/cloudflare/**\/*.md                 Edge documentation only
 *   package.json                              root version/dependency source
 *   package-lock.json
 *   .github/workflows/cloudflare-edge.yml
 *
 * `scripts/ci-herdr-runtime.sh` is deliberately *not* part of the scope: it
 * bootstraps the pinned test transport and cannot change deployed Edge behavior,
 * so touching it must not redeploy production.
 *
 * Usage (one changed path per line on stdin):
 *   gh api repos/<owner>/<repo>/compare/<deployed>...<head> --jq '.files[]?.filename' \
 *     | node scripts/edge-deploy-scope.mjs
 *
 * Prints `true` when the change set must reach production and `false` when it
 * only touches unrelated paths. Exit code 0 unless stdin cannot be read.
 */
import { fileURLToPath } from "node:url";

const EDGE_ROOT = "edge/cloudflare/";

const EDGE_DEPLOY_EXACT_PATHS = new Set([
  "package.json",
  "package-lock.json",
  ".github/workflows/cloudflare-edge.yml",
]);

/**
 * The commit/compare API truncates its `files` list at this many entries, so a
 * change set of that size is only partially visible.
 */
const COMMIT_FILES_PAGE_LIMIT = 300;

function normalize(files) {
  return files.map((file) => String(file).trim()).filter(Boolean);
}

/** True when one changed path is part of what the production Worker deploys. */
export function isEdgeDeployPath(path) {
  if (EDGE_DEPLOY_EXACT_PATHS.has(path)) return true;
  // Markdown under the Edge tree documents the Worker, it is not deployed by it.
  return path.startsWith(EDGE_ROOT) && !path.endsWith(".md");
}

/**
 * Decide whether a verified `main` commit deploys the production Worker.
 *
 * An empty change set (or one truncated by the commit API limit) is *unknown*
 * rather than evidence of an unrelated change, so it deploys: shipping the
 * commit CI just verified is safe, silently skipping it would leave production
 * behind the tested tree.
 */
export function decidesEdgeDeploy(files) {
  const changed = normalize(files);
  if (changed.length === 0 || changed.length >= COMMIT_FILES_PAGE_LIMIT) return true;
  return changed.some(isEdgeDeployPath);
}

async function readsStdin() {
  const chunks = [];
  for await (const chunk of process.stdin) chunks.push(chunk);
  return Buffer.concat(chunks).toString("utf8");
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const changed = (await readsStdin()).split("\n");
  process.stdout.write(`${decidesEdgeDeploy(changed)}\n`);
}
