import test from "node:test";
import assert from "node:assert/strict";
import { access, readFile, stat, readdir } from "node:fs/promises";
import { constants } from "node:fs";
import { join } from "node:path";

const ROOT = new URL("../", import.meta.url).pathname;
const pkg = JSON.parse(await readFile(join(ROOT, "package.json"), "utf8"));
const lock = JSON.parse(await readFile(join(ROOT, "package-lock.json"), "utf8"));

// The live published CLI surface. `bin/herdr-mcp`, `bin/lib/i18n.sh` and
// `bin/herdr-self-update` were retired in 1.3.
const EXPECTED_BINS = {
  "herdr-cloudflare-token": "bin/herdr-cloudflare-token",
  "herdr-cloudflare-dns-token": "bin/herdr-cloudflare-dns-token",
  "herdr-cloudflare-domain": "bin/herdr-cloudflare-domain",
  "herdr-custom-domain-cutover": "bin/herdr-custom-domain-cutover",
  "herdr-extension-host": "bin/herdr-extension-host",
  "herdr-runtime-generation": "bin/herdr-runtime-generation",
};

// The published surface is exactly the live entrypoints: the retired
// `bin/herdr-mcp`, `bin/lib/i18n.sh` and `bin/herdr-self-update` must not be
// declared here, because their files no longer exist.
test("user inspects the published CLI surface | Given package.json and package-lock.json | When the bin entries are read | Then the declared surface is exactly the live entrypoints", () => {
  assert.deepEqual(pkg.bin, EXPECTED_BINS, "package.json must declare exactly the live bin entries");
  assert.deepEqual(lock.packages?.[""]?.bin, EXPECTED_BINS, "package-lock.json must declare exactly the live bin entries");
  assert.equal(pkg.version, lock.packages?.[""]?.version);
  assert.equal(pkg.private, true, "the package is never published to npm");
  assert.deepEqual(
    pkg.devDependencies !== undefined && Object.keys(pkg.devDependencies).sort(),
    ["@cloudflare/workers-types", "marked", "typescript"],
    "retired root TypeScript tooling must not be a devDependency",
  );
  assert.deepEqual(
    lock.packages?.[""]?.devDependencies,
    pkg.devDependencies,
    "package-lock.json must match package.json devDependencies",
  );
});

test("user runs the Node test suite | Given the retired root TypeScript build | When the default test scripts run | Then no script requires the legacy root build", () => {
  assert.equal(pkg.scripts?.test, "npm run test:built", "npm test must not chain the retired root build");
  assert.equal(pkg.scripts?.build, undefined, "the root tsc build script is retired");
  assert.equal(pkg.scripts?.["self:update"], undefined, "bin/herdr-self-update is retired");
  assert.doesNotMatch(JSON.stringify(pkg.scripts ?? {}), /(^|[^:])npm run build(?!:)/, "no script may call the retired root build");
  assert.match(pkg.scripts?.["test:built"] ?? "", /node --test/);
  assert.doesNotMatch(pkg.scripts?.["test:built"] ?? "", /npm run build/);
  assert.equal(pkg.scripts?.["test:edge"], "npm run test:edge:built");
  assert.match(pkg.scripts?.["test:edge:built"] ?? "", /tsc -p edge\/cloudflare\/tsconfig\.json/);
  assert.match(pkg.scripts?.["build:site"] ?? "", /node scripts\/build-site\.mjs/);
});

test("user invokes a published CLI script | Given the live bin entries | When the files are inspected | Then each published script is executable", async () => {
  for (const [name, rel] of Object.entries(EXPECTED_BINS)) {
    const path = join(ROOT, rel);
    await access(path, constants.X_OK);
    const mode = (await stat(path)).mode;
    assert.notEqual(mode & 0o111, 0, `${name} must be executable`);
  }
});

test("user upgrades from the Bash bridge | Given the retired repository entrypoints | When the tree is inspected | Then the Bash wrapper, self-update script, root src and tsconfig are gone", async () => {
  for (const rel of ["bin/herdr-mcp", "bin/lib/i18n.sh", "bin/herdr-self-update", "src/herdr.ts", "tsconfig.json"]) {
    await assert.rejects(
      () => access(join(ROOT, rel), constants.F_OK),
      `${rel} must stay retired`,
    );
  }
});

test("user reads the release tree | Given the CI, gate and publishing entrypoints | When the tree is inspected | Then every required script and asset is present", async () => {
  for (const rel of [
    ".github/workflows/ci.yml",
    ".github/workflows/windows-candidate.yml",
    ".github/workflows/pages.yml",
    ".github/workflows/cloudflare-edge.yml",
    "scripts/edge-deploy-scope.mjs",
    "scripts/release-gate.sh",
    "scripts/ci-node-gate.sh",
    "scripts/select-ci-tests.mjs",
    "scripts/sign-macos-release.sh",
    "scripts/sign-macos-tcc-broker.sh",
    "scripts/macos-signed-launchd-uat.sh",
    "scripts/build-site.mjs",
    "assets/herdr-mcp-SKILL.md",
    "site/index.html",
  ]) {
    await access(join(ROOT, rel), constants.R_OK);
  }
  assert.equal(pkg.scripts?.["build:site"], "node scripts/build-site.mjs");
});

test("user deploys through CI | Given the shared gate and workflows | When the workflows are inspected | Then each lane calls the shared gate and Edge deploys only the gated Worker plane", async () => {
  const ci = await readFile(join(ROOT, ".github/workflows/ci.yml"), "utf8");
  const gate = await readFile(join(ROOT, "scripts/release-gate.sh"), "utf8");
  const pages = await readFile(join(ROOT, ".github/workflows/pages.yml"), "utf8");
  const edge = await readFile(join(ROOT, ".github/workflows/cloudflare-edge.yml"), "utf8");
  const selectiveGate = await readFile(join(ROOT, "scripts/ci-node-gate.sh"), "utf8");
  const testSelector = await readFile(join(ROOT, "scripts/select-ci-tests.mjs"), "utf8");

  assert.match(ci, /scripts\/release-gate\.sh rust/);
  assert.match(ci, /scripts\/ci-node-gate\.sh/);
  assert.match(ci, /scripts\/select-ci-tests\.mjs/);
  assert.match(selectiveGate, /exec scripts\/release-gate\.sh node/);
  assert.match(selectiveGate, /scripts\/select-ci-tests\.mjs --list-extension-tests/);
  for (const requiredExtensionContract of [
    "browser-extension-store-listing.test.mjs",
    "continuity-journal.test.mjs",
    "extension-local-auth.test.mjs",
    "extension-native-host.test.mjs",
    "extension-recovery.test.mjs",
    "pack-extension.test.mjs",
  ]) {
    assert.ok(
      testSelector.includes(requiredExtensionContract),
      `extension-focused CI must retain ${requiredExtensionContract}`,
    );
  }
  assert.match(gate, /npm run build:site/);
  assert.match(gate, /extension_smoke\.mjs/);
  assert.match(pages, /npm run build:site/);
  assert.match(pages, /scripts\/site-i18n\.mjs/);
  assert.match(pages, /path: site-dist/);
  assert.match(pages, /actions\/deploy-pages@v4/);
  assert.match(edge, /cloudflare\/wrangler-action@v4/);
  assert.match(edge, /environment: production/);
  assert.match(edge, /wrangler\.prod\.toml/);
  const wranglerProd = await readFile(join(ROOT, "edge/cloudflare/wrangler.prod.toml"), "utf8");
  const prodEdgeVersion = wranglerProd.match(/^EDGE_VERSION\s*=\s*"([^"]+)"$/m)?.[1];
  assert.equal(prodEdgeVersion, pkg.version, "wrangler.prod.toml EDGE_VERSION must match package.json version");
  assert.match(edge, /!edge\/cloudflare\/\*\*\/\*\.md/);
  assert.doesNotMatch(edge, /cloudflared|DNS Write|Tunnel/);
});

test("user tags a Rust release | Given the release workflow and shared gate | When verification runs | Then the gate owns the isolated runtime lifecycle and cleans up on failure", async () => {
  const release = await readFile(join(ROOT, ".github/workflows/rust-release.yml"), "utf8");
  const gate = await readFile(join(ROOT, "scripts/release-gate.sh"), "utf8");
  assert.match(release, /scripts\/release-gate\.sh full/);
  assert.match(release, /rust-toolchain\.toml/);
  assert.doesNotMatch(release, /1\.97\.1/, "release builds must read the channel from rust-toolchain.toml");
  assert.match(
    release,
    /verify:[\s\S]*?fetch-depth:\s*0[\s\S]*?scripts\/release-gate\.sh full/,
    "release verification needs full Git history for pinned history regressions",
  );
  const start = gate.indexOf("scripts/ci-herdr-runtime.sh start");
  const rootTests = gate.indexOf("npm run test:built");
  const stop = gate.lastIndexOf("scripts/ci-herdr-runtime.sh stop");
  assert.ok(start >= 0, "shared gate must start the pinned Herdr runtime");
  assert.ok(rootTests > start, "runtime must be ready before root transport tests");
  assert.ok(stop > rootTests, "runtime cleanup must run after root transport tests");
  assert.match(gate, /trap cleanup EXIT/, "shared gate must clean the isolated runtime on failure");
});

test("user deploys the Cloudflare Edge | Given a completed CI run on main | When the production workflow is inspected | Then the Worker deploys only after a green CI conclusion inside the Edge scope", async () => {
  const workflow = await readFile(join(ROOT, ".github/workflows/cloudflare-edge.yml"), "utf8");
  const ci = await readFile(join(ROOT, ".github/workflows/ci.yml"), "utf8");
  // D13A: production waits for the shared gate instead of re-running it.
  assert.match(ci, /^name: CI$/m, "the deployment trigger must name the CI workflow");
  assert.match(workflow, /workflows: \["CI"\]/);
  assert.match(workflow, /types: \[completed\]/);
  assert.match(workflow, /github\.event\.workflow_run\.event == 'push'/);
  assert.match(workflow, /github\.event\.workflow_run\.head_branch == 'main'/);
  assert.match(workflow, /github\.event\.workflow_run\.conclusion == 'success'/);
  assert.match(workflow, /^  workflow_dispatch:$/m, "manual dispatch must stay available");
  assert.doesNotMatch(workflow, /^\s+push:$/m, "a push must not deploy without CI");
  assert.doesNotMatch(workflow, /npm run test:edge\b/, "the frozen Edge gate is owned by CI");
  assert.doesNotMatch(workflow, /npm run test:built/, "the root regression gate is owned by CI");
  const nodeGate = await readFile(join(ROOT, "scripts/ci-node-gate.sh"), "utf8");
  assert.match(
    nodeGate,
    /npm run test:edge:built/,
    "the CI Node lane must still own the frozen Edge gate that production relies on",
  );
  assert.doesNotMatch(
    workflow,
    /ci-herdr-runtime\.sh/,
    "test transport bootstrap must scope and gate nothing in the deploy workflow",
  );
  assert.match(workflow, /scripts\/edge-deploy-scope\.mjs/);
  // R1/R2: the scope is the cumulative range since the last commit this workflow
  // actually *deployed*, so an Edge change behind a later unrelated tip commit
  // cannot be skipped silently.
  assert.match(workflow, /actions: read/, "the baseline query needs the Actions API");
  assert.match(
    workflow,
    /actions\/workflows\/cloudflare-edge\.yml\/runs\?branch=main&status=success&per_page=10/,
    "the baseline examines a batch of recent green runs on main",
  );
  assert.match(
    workflow,
    /actions\/runs\/\$\{run_id\}\/jobs/,
    "a green run is only deployed when its deploy job succeeded",
  );
  assert.match(
    workflow,
    /--deployed-baseline/,
    "baseline selection must live in the tested script, not in YAML",
  );
  assert.match(workflow, /job history is unreadable; deploying/);
  assert.match(workflow, /no deployed run in the recent history; deploying/);
  assert.match(workflow, /is already deployed/, "re-running on a deployed commit must not redeploy");
  assert.match(workflow, /compare\/\$\{last_deployed\}\.\.\.\$\{HEAD_SHA\}/);
  assert.match(
    workflow,
    /unreadable, empty or truncated/,
    "an unknown or truncated range must fail open and deploy",
  );
  assert.equal(
    [...workflow.matchAll(/compare\/\$\{last_deployed\}/g)].length,
    1,
    "one compare request answers status, count and the file list",
  );
});

test("user traces a released binary | Given the Rust release workflow | When the build runs | Then the immutable source commit is embedded and the build is locked", async () => {
  const release = await readFile(join(ROOT, ".github/workflows/rust-release.yml"), "utf8");
  assert.match(release, /HERDR_MCP_BUILD_COMMIT:\s*\$\{\{ github\.sha \}\}/);
  assert.match(release, /cargo build --locked --release -p herdr-mcp/);
});

test("user runs the shared gate locally | Given production environment overrides | When the gate starts its Herdr runtime | Then every override is scrubbed and the runtime is isolated", async () => {
  const gate = await readFile(join(ROOT, "scripts/release-gate.sh"), "utf8");
  for (const name of [
    "HERDR_MCP_PORT",
    "HERDR_MCP_CONFIG_DIR",
    "HERDR_MCP_INSTANCE",
    "HERDR_EXTENSION_PATH",
    "HERDR_EXTENSION_ORIGIN",
    "HERDR_MCP_ROOT",
    "HERDR_BIN",
  ]) {
    assert.match(gate, new RegExp(`\\b${name}\\b`));
  }
  assert.match(gate, /mktemp -d \/tmp\/herdr-gate/);
  assert.match(gate, /XDG_CONFIG_HOME=/);
  assert.match(gate, /HERDR_STATE_DIR=/);
  assert.match(gate, /HERDR_SOCKET_PATH=/);
  assert.match(gate, /HERDR_INSTALL_DIR=/);
});

test("user stops the CI Herdr runtime | Given the pinned bootstrap script | When cleanup runs | Then only the exact isolated server PID is terminated", async () => {
  const bootstrap = await readFile(join(ROOT, "scripts/ci-herdr-runtime.sh"), "utf8");
  for (const target of ["herdr-linux-x86_64", "herdr-linux-aarch64", "herdr-macos-aarch64", "herdr-macos-x86_64"]) {
    assert.match(bootstrap, new RegExp(target));
  }
  assert.match(bootstrap, /server_pid_identity_ok/);
  assert.match(bootstrap, /terminate_exact_server_pid/);
  assert.doesNotMatch(
    bootstrap,
    /HERDR_BIN.*server stop/,
    "isolated cleanup must never invoke generic Herdr server stop",
  );
  const gate = await readFile(join(ROOT, "scripts/release-gate.sh"), "utf8");
  const ownership = gate.indexOf("RUNTIME_STARTED=1");
  const start = gate.indexOf("scripts/ci-herdr-runtime.sh start");
  assert.ok(ownership >= 0 && start > ownership, "cleanup ownership must be marked before start can fail");
});

test("user updates or repairs the Herdr dependency | Given the CLI, supervisor and updater | When lifecycle ownership is inspected | Then recovery stays internal and activation stays behind the service lifecycle", async () => {
  const cli = await readFile(join(ROOT, "crates/herdr-mcp/src/cli.rs"), "utf8");
  const supervisor = await readFile(join(ROOT, "crates/herdr-mcp/src/herdr_supervisor.rs"), "utf8");
  const main = await readFile(join(ROOT, "crates/herdr-mcp/src/main.rs"), "utf8");
  const updater = await readFile(join(ROOT, "crates/herdr-mcp/src/updater.rs"), "utf8");

  assert.match(cli, /herdr-mcp herdr-supervisor/);
  assert.match(supervisor, /desired_running/);
  assert.match(supervisor, /KeepAlive/);
  assert.doesNotMatch(supervisor, /"StartInterval"/);
  assert.match(main, /service_lifecycle/);
  assert.match(main, /Command::Service/);
  assert.match(updater, /service_lifecycle/);
  assert.match(updater, /ServiceCommand::Install/);
  assert.doesNotMatch(updater, /herdr_supervisor::ensure_installed_for_service/);
});

test("user audits child process ownership | Given the child registry and boot reaper | When the persisted evidence is inspected | Then ownership evidence is wired and request arguments are never recorded", async () => {
  const children = await readFile(join(ROOT, "crates/herdr-mcp/src/child_process.rs"), "utf8");
  const main = await readFile(join(ROOT, "crates/herdr-mcp/src/main.rs"), "utf8");
  assert.match(main, /reap_confirmed_orphans_on_boot/);
  assert.match(children, /child-process-reap-last\.json/);
  assert.doesNotMatch(children, /get_args\(/, "persistent child ownership must not record request arguments");
});

test("user runs CI | Given every workflow | When action refs are inspected | Then checkout and setup-node are pinned to the reviewed commits", async () => {
  const checkout = "3d3c42e5aac5ba805825da76410c181273ba90b1";
  const setupNode = "820762786026740c76f36085b0efc47a31fe5020";
  for (const rel of [
    ".github/workflows/ci.yml",
    ".github/workflows/windows-candidate.yml",
    ".github/workflows/pages.yml",
    ".github/workflows/cloudflare-edge.yml",
    ".github/workflows/rust-release.yml",
    ".github/workflows/rust-release-recover.yml",
  ]) {
    const workflow = await readFile(join(ROOT, rel), "utf8");
    for (const match of workflow.matchAll(/actions\/checkout@([^\s]+)/g)) {
      assert.equal(match[1], checkout, `${rel} checkout ref must be pinned`);
    }
    for (const match of workflow.matchAll(/actions\/setup-node@([^\s]+)/g)) {
      assert.equal(match[1], setupNode, `${rel} setup-node ref must be pinned`);
    }
  }
});

test("user Linux CI stays schedulable | Given the CI workflow | When Linux jobs are selected | Then rust matches the release verify runner and test stays on GitHub-hosted ubuntu-latest", async () => {
  const ci = await readFile(join(ROOT, ".github/workflows/ci.yml"), "utf8");
  const release = await readFile(join(ROOT, ".github/workflows/rust-release.yml"), "utf8");
  const windows = await readFile(join(ROOT, ".github/workflows/windows-candidate.yml"), "utf8");
  // A job key may carry a trailing YAML comment (`  rust: # Rust gate`), and the
  // block ends at the next job key or at end of file.
  const jobKeyTail = String.raw`(?:[ \t]*(?:#.*)?)?`;
  const jobBlock = (workflow, name, workflowLabel) => {
    const match = workflow.match(
      new RegExp(
        `^  ${name}:${jobKeyTail}\\n([\\s\\S]*?)(?=^  [A-Za-z0-9_-]+:${jobKeyTail}\\n|(?![\\s\\S]))`,
        "m",
      ),
    );
    assert.ok(match, `${workflowLabel} must declare a ${name} job`);
    return match[1];
  };
  // Extract only this job's own `runs-on`, anchored to the whole line so a scalar
  // that merely starts with the expected image (`ubuntu-24.04#custom`, or
  // `ubuntu-24.04 custom` where `#` is not a YAML comment) can never pass.
  const runsOn = (block, label) => {
    const match = block.match(/^[ ]{4}runs-on:[ \t]*(\S+)(?:[ \t]+#.*)?[ \t]*$/m);
    assert.ok(match, `${label} must pin a runs-on label`);
    return match[1];
  };

  const releaseVerifyRunner = runsOn(
    jobBlock(release, "verify", "rust-release.yml"),
    "rust-release.yml verify",
  );
  assert.equal(
    releaseVerifyRunner,
    "ubuntu-24.04",
    "the Rust release verify runner is the pinned Linux image the PR gate must mirror",
  );
  // `rust-release.yml` `verify` runs on Ubuntu 24.04 (tmux 3.4). Keeping PR CI on a
  // newer image let a tmux-only format regression reach the release gate instead of
  // failing review CI, so the two runners stay aligned.
  assert.equal(
    runsOn(jobBlock(ci, "rust", "ci.yml"), "ci.yml rust job"),
    releaseVerifyRunner,
    "CI rust must run on the same image as the Rust release verify job",
  );
  assert.equal(
    runsOn(jobBlock(ci, "test", "ci.yml"), "ci.yml test job"),
    "ubuntu-latest",
    "CI test must stay on GitHub-hosted ubuntu-latest",
  );
  assert.doesNotMatch(ci, /self-hosted|herdr-box/);
  assert.match(ci, /rust-toolchain\.toml/);
  assert.match(ci, /rustup toolchain install "\$toolchain" --profile minimal --component clippy,rustfmt/);
  assert.doesNotMatch(ci, /1\.97\.1/, "the Rust channel must come from rust-toolchain.toml, not a literal");
  assert.match(ci, /node-version:\s*22/);
  assert.match(ci, /deno-version:\s*v2\.x/);
  assert.match(ci, /mozilla-actions\/sccache-action@fc920bf0ec8de6ee65d409111f7ec508035751ba/);
  assert.match(windows, /runs-on:\s*windows-2025/);
  assert.doesNotMatch(windows, /ubuntu-latest|herdr-box/);
  assert.match(windows, /rust-toolchain\.toml/);
  assert.doesNotMatch(windows, /1\.97\.1/, "the Windows candidate must read the channel from rust-toolchain.toml");
});

test("user gets a trusted-main-only shared compiler cache | Given the CI rust job | When the cache configuration is read | Then sccache and rust-cache only write from trusted main pushes", async () => {
  const ci = await readFile(join(ROOT, ".github/workflows/ci.yml"), "utf8");
  assert.match(ci, /CARGO_INCREMENTAL:\s*["']0["']/);
  assert.match(ci, /RUSTC_WRAPPER:\s*sccache/);
  assert.match(ci, /SCCACHE_GHA_ENABLED:\s*["']true["']/);
  assert.match(
    ci,
    /SCCACHE_GHA_RW_MODE:\s*\$\{\{ github\.event_name == 'push' && github\.ref == 'refs\/heads\/main' && 'READ_WRITE' \|\| 'READ_ONLY' \}\}/,
  );
  assert.match(
    ci,
    /mozilla-actions\/sccache-action@fc920bf0ec8de6ee65d409111f7ec508035751ba/,
    "sccache action must stay pinned to the reviewed commit",
  );
  // The registry/git cache is complementary to sccache: it must not cache
  // target/, and it must only be written from trusted main pushes.
  assert.match(
    ci,
    /Swatinem\/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\.9\.3/,
    "rust-cache must stay pinned to the reviewed v2.9.3 commit",
  );
  assert.match(ci, /cache-targets:\s*["']false["']/);
  assert.match(
    ci,
    /save-if:\s*\$\{\{ github\.event_name == 'push' && github\.ref == 'refs\/heads\/main' \}\}/,
    "rust-cache saves must mirror the trusted-main-only sccache policy",
  );
});

test("user changes unrelated code | Given the Windows candidate workflow | When CI selects jobs | Then every PR reports Windows and main pushes stay path filtered", async () => {
  const ci = await readFile(join(ROOT, ".github/workflows/ci.yml"), "utf8");
  const windows = await readFile(join(ROOT, ".github/workflows/windows-candidate.yml"), "utf8");
  assert.doesNotMatch(ci, /^\s{2}windows:\s*$/m, "ordinary CI must not unconditionally schedule Windows");
  for (const path of [
    "crates/**",
    "contracts/**",
    "assets/**",
    "Cargo.lock",
    "Cargo.toml",
    "rust-toolchain.toml",
    "edge/cloudflare/**",
    "package-lock.json",
    "package.json",
  ]) {
    assert.ok(windows.includes(path), "missing Windows impact path: " + path);
  }
  assert.match(windows, /pull_request:\n  push:\n    branches: \[main\]\n    paths:/);
  assert.equal(windows.includes("extension/**"), false);
  assert.equal(windows.includes("docs/**"), false);
  assert.match(windows, /RUSTC_WRAPPER:\s*sccache/);
  assert.match(windows, /SCCACHE_GHA_ENABLED:\s*["']true["']/);
});

test("user downloads a Rust release | Given the authoritative target contract | When the release matrix is built | Then every published target matches the checked-in contract", async () => {
  const release = await readFile(join(ROOT, ".github/workflows/rust-release.yml"), "utf8");
  const targetContract = JSON.parse(await readFile(join(ROOT, ".github/rust-release-targets.json"), "utf8"));
  assert.deepEqual(targetContract, {
    schema_version: 1,
    targets: [
      { runner: "macos-15", target: "aarch64-apple-darwin" },
      { runner: "ubuntu-24.04", target: "x86_64-unknown-linux-musl" },
      { runner: "ubuntu-24.04-arm", target: "aarch64-unknown-linux-musl" },
      { runner: "windows-2025", target: "x86_64-pc-windows-msvc" },
      { runner: "windows-11-arm", target: "aarch64-pc-windows-msvc" },
    ],
  });
  assert.match(release, /\.github\/rust-release-targets\.json/);
  assert.match(release, /needs: \[verify, targets\]/);
  assert.match(release, /matrix: \$\{\{ fromJSON\(needs\.targets\.outputs\.matrix\) \}\}/);
  assert.doesNotMatch(release, /x86_64-apple-darwin/);
  assert.match(release, /CC_aarch64_unknown_linux_musl=musl-gcc/);
  assert.match(release, /CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc/);
});

test("user publishes a tag | Given the optional macOS signer and the launchd UAT script | When the release workflow runs | Then no paid Apple identity is required and both keep the stable identifier", async () => {
  const release = await readFile(join(ROOT, ".github/workflows/rust-release.yml"), "utf8");
  const signer = await readFile(join(ROOT, "scripts/sign-macos-release.sh"), "utf8");
  for (const forbidden of [
    /HERDR_MACOS_CERT_P12_BASE64/,
    /HERDR_MACOS_CERT_PASSWORD/,
    /HERDR_MACOS_SIGNING_IDENTITY/,
    /HERDR_MACOS_TEAM_ID/,
    /scripts\/sign-macos-release\.sh/,
  ]) {
    assert.doesNotMatch(release, forbidden);
  }
  // Keep the optional signer available for downstream/private distributions.
  assert.match(signer, /STABLE_IDENTIFIER="\$\{HERDR_MACOS_SIGNING_IDENTIFIER:-dev\.herdr\.mcp\}"/);
  assert.match(signer, /--options runtime/);
  assert.match(signer, /--timestamp/);
  assert.match(signer, /--identifier "\$STABLE_IDENTIFIER"/);
  assert.match(signer, /TeamIdentifier is missing/);
  assert.match(signer, /designated requirement is still cdhash-bound/);
  const brokerSigner = await readFile(join(ROOT, "scripts/sign-macos-tcc-broker.sh"), "utf8");
  assert.match(brokerSigner, /cc\.agentforme\.herdr\.tcc-broker/);
  assert.match(brokerSigner, /designated requirement is cdhash-bound/);

  // The launchd UAT script must assert the same stable identifier the signer
  // produces; `dev.herdr.mcp.runtime` never existed in the release plane.
  const uat = await readFile(join(ROOT, "scripts/macos-signed-launchd-uat.sh"), "utf8");
  assert.match(uat, /identifier "dev\.herdr\.mcp"/);
  assert.doesNotMatch(uat, /dev\.herdr\.mcp\.runtime/);
});

test("user publishes a GitHub Release | Given the attestation, qualification and publish jobs | When the release runs | Then provenance is attested, qualification stays manual and publish fails closed", async () => {
  const release = await readFile(join(ROOT, ".github/workflows/rust-release.yml"), "utf8");
  const attestJob = release.indexOf("\n  attest:\n");
  const qualificationJob = release.indexOf("\n  qualification:\n");
  const publishJob = release.indexOf("\n  publish:\n");
  assert.ok(attestJob >= 0, "release workflow must have a dedicated attestation job");
  assert.ok(qualificationJob > attestJob, "manual qualification must consume the attested bundle");
  assert.ok(publishJob > qualificationJob, "GitHub Release publishing must remain a separate final job");
  const attest = release.slice(attestJob, qualificationJob);
  const qualification = release.slice(qualificationJob, publishJob);
  const publish = release.slice(publishJob);

  assert.match(attest, /needs: manifest/);
  assert.match(attest, /contents: read/);
  assert.match(attest, /id-token: write/);
  assert.match(attest, /attestations: write/);
  assert.match(
    attest,
    /uses: actions\/attest@1e69f48acb82d1966a394da916b4c1698aa569d6 # v4\.2\.2/,
    "release provenance action must be pinned to the reviewed v4.2.2 commit",
  );
  assert.match(attest, /release-assets\/herdr-mcp-\*/);
  assert.match(attest, /release-assets\/\*manifest\.json/);

  assert.match(publish, /needs: attest/, "publishing must fail closed when attestation fails");
  assert.match(publish, /if: github\.event_name == 'push' && startsWith\(github\.ref, 'refs\/tags\/v'\)/);
  assert.match(publish, /manifest source_commit does not match tag commit/);
  assert.match(publish, /refusing publish overwrite/, "publish must fail closed when a release already exists");
  assert.doesNotMatch(publish, /--clobber/, "tag publish must not clobber existing release assets");
  assert.doesNotMatch(publish, /--generate-notes/);
  assert.match(publish, /release_flags\+=\(--prerelease\)/, "semver prereleases must be marked as GitHub prereleases");
  assert.match(
    publish,
    /GH_REPO: \$\{\{ github\.repository \}\}/,
    "publish must name the GitHub repository explicitly because the job does not checkout git metadata",
  );

  assert.match(release, /node scripts\/validate-release-notes\.mjs "\$release_tag"/);
  assert.match(qualification, /needs: attest/);
  assert.match(qualification, /if: github\.event_name == 'workflow_dispatch'/);
  assert.match(qualification, /qualification source_commit does not match dispatched commit/);
  assert.match(qualification, /qualification mode refuses a tag ref/);
  assert.doesNotMatch(qualification, /gh release create/);
});

test("user recovers a failed release | Given a previously attested workflow run | When recovery republishes | Then attestations and the contract fallback order are verified first", async () => {
  const recovery = await readFile(join(ROOT, ".github/workflows/rust-release-recover.yml"), "utf8");
  assert.match(recovery, /workflow_dispatch:/);
  assert.match(recovery, /source_run_id:/);
  assert.match(recovery, /actions: read/);
  assert.match(recovery, /contents: write/);
  assert.match(recovery, /attestations: read/);
  assert.match(recovery, /resolve-rust-release-recovery-targets\.mjs/);
  assert.match(recovery, /gh attestation verify/);
  assert.match(recovery, /--signer-workflow/);
  assert.match(recovery, /--source-digest/);
  assert.match(recovery, /--deny-self-hosted-runners/);
  assert.match(recovery, /gh release create/);
  assert.match(recovery, /--verify-tag/);
  assert.match(recovery, /validate-release-notes/);
  assert.doesNotMatch(recovery, /--generate-notes/);

  // Source-contract fallback order: current v7, rollback baselines v6/v5/v4, then
  // the frozen epoch2 base. A v5-only source must recover its real identity.
  const contractFallback = recovery.slice(
    recovery.indexOf('if git cat-file -e "${source_digest}:contracts/runtime-exec-v7.json"'),
    recovery.indexOf("source_contract_epoch="),
  );
  for (const [newer, older] of [
    ["runtime-exec-v7.json", "runtime-exec-v6.json"],
    ["runtime-exec-v6.json", "runtime-exec-v5.json"],
    ["runtime-exec-v5.json", "runtime-exec-v4.json"],
    ["runtime-exec-v4.json", "epoch2.json"],
  ]) {
    assert.ok(
      contractFallback.indexOf(newer) >= 0 && contractFallback.indexOf(newer) < contractFallback.indexOf(older),
      `${newer} must be selected before ${older}`,
    );
  }
});

test("user builds the site or Edge locally | Given the local build state | When the package surface is inspected | Then wrangler and site-dist output are excluded", async () => {
  const rootIgnore = await readFile(join(ROOT, ".gitignore"), "utf8");
  const edgeIgnore = await readFile(join(ROOT, "edge/cloudflare/.gitignore"), "utf8");
  assert.match(rootIgnore, /edge\/cloudflare\/\.wrangler\//);
  assert.match(rootIgnore, /site-dist\//);
  assert.match(edgeIgnore, /^\.wrangler\/$/m);
});

// Safety guard: tracked markdown must never leak personal workstation identity.
test("user keeps personal workstation identifiers out of public docs and skills | Given tracked markdown under docs/, assets/, and the top-level READMEs | When release-surface hygiene scans the content | Then personal machine names, home paths, and email literals are absent", async () => {
  async function collectMarkdown(dir, acc = []) {
    const entries = await readdir(join(ROOT, dir), { withFileTypes: true });
    for (const entry of entries) {
      const rel = join(dir, entry.name);
      if (entry.isDirectory()) await collectMarkdown(rel, acc);
      else if (entry.isFile() && entry.name.endsWith(".md")) acc.push(rel);
    }
    return acc;
  }
  const mdFiles = [...(await collectMarkdown("docs")), ...(await collectMarkdown("assets")), "README.md", "README.en.md", "README.ja.md", "CHANGELOG.md"];
  const forbiddenTokens = [
    ["yitai", "diannao"].join(""),
    ["qingxian", "-macbook"].join(""),
    ["super", "grokbot"].join(""),
    ["grokbot", "-edu"].join(""),
    ["grokbot", "-asu"].join(""),
    ["agentforme", ".cc.cd"].join(""),
    ["/Users/", "qingxian"].join(""),
    ["whshang", "@gmail.com"].join(""),
  ];
  for (const rel of mdFiles) {
    const text = await readFile(join(ROOT, rel), "utf8");
    for (const token of forbiddenTokens) {
      assert.equal(text.includes(token), false, `${rel} must not expose personal identifier ${token}`);
    }
    assert.doesNotMatch(text, /\br5c\b/, `${rel} must not expose personal node alias`);
  }
});

function ciNodeGateBranch(script, mode) {
  const match = script.match(new RegExp(`\\n  ${mode}\\)\\n([\\s\\S]*?)\\n    ;;`));
  assert.ok(match, `ci-node-gate.sh must define the ${mode} mode`);
  return match[1];
}

test("user gets narrow extension and Edge CI without the legacy root build | Given the selective Node gate | When the extension or Edge mode runs | Then only that component's own inputs are built and every listed test exists", async () => {
  const gate = await readFile(join(ROOT, "scripts/ci-node-gate.sh"), "utf8");
  const extension = ciNodeGateBranch(gate, "extension");
  const edge = ciNodeGateBranch(gate, "edge");
  assert.doesNotMatch(extension, /npm run build\b(?!:)/);
  assert.doesNotMatch(edge, /npm run build\b(?!:)/);
  assert.match(edge, /npm run test:edge:built/);
  for (const rel of extension.match(/tests\/[\w./-]+\.mjs/g) ?? []) {
    await access(join(ROOT, rel), constants.R_OK);
  }
});

test("user gets Rust-only CI that still runs Rust-reading Node and Edge contracts | Given the selective node gate rust mode | When the lane runs | Then it skips the legacy root build and runs the Rust-reading Node and Edge contracts", async () => {
  const gate = await readFile(join(ROOT, "scripts/ci-node-gate.sh"), "utf8");
  const rust = ciNodeGateBranch(gate, "rust");
  assert.doesNotMatch(rust, /npm run build\b(?!:)/);
  assert.match(rust, /select-ci-tests\.mjs --list-rust-node-tests/);
  assert.match(rust, /node --test "\$\{rust_node_tests\[@\]\}"/);
  assert.match(rust, /npm run test:edge:built/);
});
