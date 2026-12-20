import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function findBuiltBinary() {
  return [
    path.join(ROOT, "target", "debug", "herdr-mcp"),
    path.join(ROOT, "target", "release", "herdr-mcp"),
  ].find((candidate) => existsSync(candidate));
}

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
  const binary = findBuiltBinary();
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

test("user checks subcommand help | Given a cargo-built herdr-mcp | When top-level subcommands run with --help | Then every command exits 0 and prints help", () => {
  const binary = findBuiltBinary();
  if (!binary) return;
  for (const cmd of ["status", "doctor", "permissions", "agent", "service", "link", "update", "network", "mcp-stdio"]) {
    const result = spawnSync(binary, [cmd, "--help"], { encoding: "utf8" });
    assert.equal(result.status, 0, `${cmd} --help failed: ${result.stderr}`);
    assert.ok(`${result.stdout}${result.stderr}`.trim().length > 0, `${cmd} --help produced empty output`);
  }
});

test("user runs hm version and help | Given a cargo-built herdr-mcp invoked via hm dispatch | When --version, help run, and invalid help subcommand run | Then version prints cleanly, structured help lists options and examples, and invalid subcommand exits 2", () => {
  const binary = findBuiltBinary();
  if (!binary) return;

  const ver = spawnSync(binary, ["--__herdr_hm_cmd", "--version"], { encoding: "utf8" });
  assert.equal(ver.status, 0, ver.stderr || ver.stdout);
  assert.match(ver.stdout, /herdr-mcp/);

  const helpRun = spawnSync(binary, ["--__herdr_hm_cmd", "--text", "help", "run"], { encoding: "utf8" });
  assert.equal(helpRun.status, 0, helpRun.stderr || helpRun.stdout);
  assert.match(helpRun.stdout, /Options:/);
  assert.match(helpRun.stdout, /Examples:/);

  const badSub = spawnSync(binary, ["--__herdr_hm_cmd", "help", "file", "nonexistent"], { encoding: "utf8" });
  assert.equal(badSub.status, 2, badSub.stderr || badSub.stdout);
});

test("user runs hm attach on pty target | Given a cargo-built herdr-mcp invoked via hm dispatch | When attach targets pty:p1 or pty_ref_v1 | Then it fails closed with unsupported exit 3 without dialing Core", () => {
  const binary = findBuiltBinary();
  if (!binary) return;
  for (const target of ["pty:p1", "pty_ref_v1|pty|ep|gen|p1|p1"]) {
    const res = spawnSync(binary, ["--__herdr_hm_cmd", "attach", target], { encoding: "utf8" });
    assert.equal(res.status, 3, `expected exit 3 for ${target}: ${res.stdout}${res.stderr}`);
    const parsed = JSON.parse(res.stdout);
    assert.equal(parsed.code, "unsupported");
    assert.equal(parsed.delivery_state, "not_delivered");
  }
});

test("user checks concise doctor output | Given a cargo-built herdr-mcp with an isolated empty config | When doctor runs without --verbose | Then the top verdict leads and WebChat grants stay one line without LAYER or #713", () => {
  const binary = findBuiltBinary();
  if (!binary) return;
  const cfgDir = mkdtempSync(path.join(tmpdir(), "herdr-mcp-cli-surface-doctor-"));
  try {
    const env = { ...process.env, HERDR_MCP_CONFIG_DIR: cfgDir, HERDR_MCP_LANG: "en" };
    delete env.HERDR_MCP_INSTANCE;
    const res = spawnSync(binary, ["doctor"], { encoding: "utf8", env });
    assert.ok(res.status === 0 || res.status === 2, `unexpected exit ${res.status}: ${res.stderr}`);
    const lines = res.stdout.trim().split(/\r?\n/);
    assert.match(lines[0] || "", /^Herdr MCP doctor — (PASS|FAIL)/);
    assert.match(res.stdout, /WebChat grants: state=unknown/);
    assert.equal(res.stdout.includes("LAYER webchat-"), false);
    assert.equal(res.stdout.includes("#713"), false);
  } finally {
    rmSync(cfgDir, { recursive: true, force: true });
  }
});
