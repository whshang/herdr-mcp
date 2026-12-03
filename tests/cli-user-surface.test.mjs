import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

const HELP_USER_COMMANDS = [
  "herdr-mcp install",
  "herdr-mcp status",
  "herdr-mcp doctor",
  "herdr-mcp update",
  "herdr-mcp worker update",
  "herdr-mcp rollback",
  "herdr-mcp reinstall",
  "herdr-mcp uninstall",
];

test("user sees the supported commands in help | Given a cargo-built herdr-mcp | When --help runs | Then the user path is listed ahead of the advanced service surface", () => {
  // Only the worktree build artifact reflects this tree. Never query runtime/current:
  // that is the installed generation, not this candidate.
  const binary = [
    path.join(ROOT, "target", "debug", "herdr-mcp"),
    path.join(ROOT, "target", "release", "herdr-mcp"),
  ].find((candidate) => existsSync(candidate));
  if (!binary) {
    // Source-tree CI may not have a built binary; the Rust CLI tests still cover this.
    return;
  }

  const result = spawnSync(binary, ["--help"], { encoding: "utf8" });
  assert.equal(result.status, 0, result.stderr || result.stdout);
  const text = `${result.stdout}${result.stderr}`;
  for (const command of HELP_USER_COMMANDS) {
    assert.ok(
      text.includes(command),
      `--help must document ${command}`,
    );
  }
  assert.match(text, /User path:/);
  assert.match(text, /Advanced \/ internal:/);
  // Both markers must actually be present: `indexOf` returns -1 for a missing
  // command, which would otherwise satisfy a bare `<` comparison.
  const install = text.indexOf("herdr-mcp install");
  const service = text.indexOf("herdr-mcp service");
  assert.ok(install >= 0 && service > install, "user-path install must precede the advanced service surface");
});

test("user connects a Worker | Given the documented worker result fields | When the public result contract is inspected | Then service_ready and link_ready stay present", () => {
  // Rust unit tests own activation internals. This pins only the user-visible
  // result fields so internal function names can evolve.
  const worker = readFileSync(path.join(ROOT, "crates/herdr-mcp/src/worker.rs"), "utf8");
  assert.match(worker, /"service_ready": true/);
  assert.match(worker, /"link_ready": true/);
});
