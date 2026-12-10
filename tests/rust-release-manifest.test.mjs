import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { mkdtemp, mkdir, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  DEFAULT_LEGACY_BRIDGE_PROFILE,
  DEFAULT_LEGACY_BRIDGE_TARGET,
  LEGACY_BRIDGE_SOURCE_SHA256,
  buildLegacyPairQualification,
  isLegacyBridgeTargetVersion,
} from "../scripts/build-legacy-pair-qualification.mjs";
import {
  LEGACY_BRIDGE_PROFILES,
  LEGACY_BRIDGE_QUALIFIED_PLATFORMS,
  LEGACY_QUALIFICATION_MAX_BYTES,
  PREVIOUS_FROZEN_RUNTIME_SCHEMA,
  RUST_RELEASE_MATRIX,
  RUST_RELEASE_PROVENANCE,
  RUST_RELEASE_TARGETS,
  buildRustReleaseManifest,
  edgeReleaseAssetName,
  legacyQualificationAssetName,
  parseCargoPackageVersion,
  parseRustStateSchema,
  releaseAssetName,
} from "../scripts/build-rust-release-manifest.mjs";

test("user receives a complete trusted manifest | Given all release assets | When building the manifest | Then assets and identity are pinned", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-rust-release-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.2.3-alpha.4"\n');
  await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), 'pub const SCHEMA_VERSION: i64 = 4;\n');
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify({
    contract_epoch: 3,
    contract_hash: "sha256:test",
    tool_count: 18,
  }));
  for (const target of RUST_RELEASE_TARGETS) {
    await writeFile(join(assetsDir, releaseAssetName("1.2.3-alpha.4", target)), `binary-${target}`);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.2.3-alpha.4")), "export default { fetch() {} };\n");
  try {
    const manifest = await buildRustReleaseManifest({
      root,
      assetsDir,
      repo: "whshang/herdr-mcp",
      tag: "v1.2.3-alpha.4",
      repositoryId: "1340180695",
      sourceCommit: "a".repeat(40),
      sourceRef: "refs/tags/v1.2.3-alpha.4",
    });
    assert.equal(manifest.schema_version, 2);
    assert.equal(manifest.version, "1.2.3-alpha.4");
    assert.equal(manifest.state_schema, 4);
    assert.deepEqual(manifest.release_identity, {
      tag: "v1.2.3-alpha.4",
      source_commit: "a".repeat(40),
      source_ref: "refs/tags/v1.2.3-alpha.4",
    });
    assert.deepEqual(manifest.repository_identity, {
      repository: "whshang/herdr-mcp",
      repository_id: 1340180695,
    });
    assert.deepEqual(manifest.provenance, {
      predicate_type: RUST_RELEASE_PROVENANCE.predicateType,
      attestation: RUST_RELEASE_PROVENANCE.attestation,
      bundle_media_type: RUST_RELEASE_PROVENANCE.bundleMediaType,
      workflow: RUST_RELEASE_PROVENANCE.workflow,
      workflow_name: RUST_RELEASE_PROVENANCE.workflowName,
      issuer: RUST_RELEASE_PROVENANCE.issuer,
      runner_environment: RUST_RELEASE_PROVENANCE.runnerEnvironment,
    });
    assert.deepEqual(manifest.contract, { epoch: 3, hash: "sha256:test", tool_count: 18 });
    assert.equal(Object.hasOwn(manifest, "contract_migration"), false);
    assert.deepEqual(RUST_RELEASE_MATRIX, [
      { runner: "macos-15", target: "aarch64-apple-darwin" },
      { runner: "ubuntu-24.04", target: "x86_64-unknown-linux-musl" },
      { runner: "ubuntu-24.04-arm", target: "aarch64-unknown-linux-musl" },
      { runner: "windows-2025", target: "x86_64-pc-windows-msvc" },
      { runner: "windows-11-arm", target: "aarch64-pc-windows-msvc" },
    ]);
    assert.deepEqual(RUST_RELEASE_TARGETS, [
      "aarch64-apple-darwin",
      "x86_64-unknown-linux-musl",
      "aarch64-unknown-linux-musl",
      "x86_64-pc-windows-msvc",
      "aarch64-pc-windows-msvc",
    ]);
    assert.equal(manifest.assets.length, 5);
    assert.deepEqual(manifest.assets.map((asset) => asset.target), RUST_RELEASE_TARGETS);
    assert.ok(manifest.assets.every((asset) => /^[a-f0-9]{64}$/.test(asset.sha256)));
    assert.ok(manifest.assets.every((asset) => asset.size > 0));
    assert.ok(manifest.assets.every((asset) => asset.url.includes("/releases/download/v1.2.3-alpha.4/")));
    assert.equal(manifest.edge.name, "herdr-edge-1.2.3-alpha.4.mjs");
    assert.ok(/^[a-f0-9]{64}$/.test(manifest.edge.sha256));
    assert.ok(manifest.edge.size > 0);
    assert.ok(manifest.edge.url.endsWith("/releases/download/v1.2.3-alpha.4/herdr-edge-1.2.3-alpha.4.mjs"));

    const rehearsal = await buildRustReleaseManifest({
      root,
      assetsDir,
      repo: "whshang/herdr-mcp",
      tag: "v1.2.3-alpha.4",
      repositoryId: "1340180695",
      sourceCommit: "b".repeat(40),
      sourceRef: "refs/heads/main",
    });
    assert.equal(rehearsal.release_identity.source_ref, "refs/heads/main");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user can cross one runtime epoch | Given the frozen rollback baseline | When building an epoch-6 manifest | Then it declares the frozen schema and one forward migration", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-rust-release-migration-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir);
  const previous = JSON.parse(await readFile(new URL("../contracts/runtime-exec-v5.json", import.meta.url), "utf8"));
  assert.equal(PREVIOUS_FROZEN_RUNTIME_SCHEMA, 16);
  assert.deepEqual(
    {
      epoch: previous.contract_epoch,
      hash: previous.contract_hash,
      tool_count: previous.tool_count,
      state_schema: previous.state_schema,
    },
    {
      epoch: 5,
      hash: "sha256:fb1925844e873f12b609232890788c6297474433ac4bc7f003d73b1a3a60f030",
      tool_count: 18,
      state_schema: 16,
    },
  );
  const current = await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), current);
  await writeFile(join(root, "contracts", "runtime-exec-v5.json"), JSON.stringify(previous));
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nversion = "1.1.0-rc.1"\n');
  const schemaPath = join(root, "crates", "herdr-mcp", "src", "state_store.rs");
  await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");
  for (const target of RUST_RELEASE_TARGETS) {
    await writeFile(join(assetsDir, releaseAssetName("1.1.0-rc.1", target)), `binary-${target}`);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.1.0-rc.1")), "export default {};\n");
  const options = {
    root, assetsDir, repo: "whshang/herdr-mcp", tag: "v1.1.0-rc.1",
    repositoryId: "1340180695", sourceCommit: "a".repeat(40), sourceRef: "refs/tags/v1.1.0-rc.1",
  };
  try {
    const manifest = await buildRustReleaseManifest(options);
    assert.equal(manifest.schema_version, 2);
    assert.equal(manifest.state_schema, 16);
    assert.deepEqual(manifest.contract_migration, {
      from: { epoch: 5, hash: previous.contract_hash, tool_count: 18 },
      state_schema_from: 16,
    });
    assert.equal(Object.hasOwn(manifest, "state_schema_migration"), false);
    assert.deepEqual(manifest.contract, {
      epoch: 6, hash: JSON.parse(current).contract_hash, tool_count: 18,
    });
    assert.equal(manifest.release_identity.source_ref, options.sourceRef);
    assert.equal(manifest.assets.length, RUST_RELEASE_TARGETS.length);
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 17;\n");
    const nextMigrated = await buildRustReleaseManifest(options);
    assert.equal(nextMigrated.state_schema, 17);
    assert.deepEqual(nextMigrated.state_schema_migration, { from: 16, to: 17, reversible: false });
    assert.deepEqual(nextMigrated.contract_migration, {
      from: { epoch: 5, hash: previous.contract_hash, tool_count: 18 },
      state_schema_from: 16,
    });
    for (const schema of [15, 18]) {
      await writeFile(schemaPath, `pub const SCHEMA_VERSION: i64 = ${schema};\n`);
      await assert.rejects(
        buildRustReleaseManifest(options),
        /previous frozen runtime requires state schema 16 or 17/,
      );
    }
    await writeFile(join(root, "contracts", "runtime-exec-v5.json"), JSON.stringify({ ...previous, state_schema: 15 }));
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");
    const migrated = await buildRustReleaseManifest(options);
    assert.equal(migrated.state_schema, 16);
    assert.deepEqual(migrated.state_schema_migration, { from: 15, to: 16, reversible: false });
    assert.deepEqual(migrated.contract_migration, {
      from: { epoch: 5, hash: previous.contract_hash, tool_count: 18 },
      state_schema_from: 15,
    });
    for (const schema of [14, 17]) {
      await writeFile(schemaPath, `pub const SCHEMA_VERSION: i64 = ${schema};\n`);
      await assert.rejects(
        buildRustReleaseManifest(options),
        /previous frozen runtime requires state schema 15 or 16/,
      );
    }
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");
    await writeFile(join(root, "contracts", "runtime-exec-v5.json"), JSON.stringify({ ...previous, contract_epoch: 4 }));
    await assert.rejects(buildRustReleaseManifest(options), /invalid previous frozen runtime contract/);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("Rust release manifest refuses incomplete assets and tag/version drift", async () => {
  assert.equal(parseCargoPackageVersion('[package]\nversion = "0.4.0-alpha.1"\n'), "0.4.0-alpha.1");
  assert.equal(parseRustStateSchema('pub const SCHEMA_VERSION: i64 = 4;'), 4);
  assert.throws(() => releaseAssetName("1.0.0", "mips-unknown-linux-gnu"), /unsupported/);
  const root = await mkdtemp(join(tmpdir(), "herdr-rust-release-missing-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nversion = "1.0.0"\n');
  await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), 'pub const SCHEMA_VERSION: i64 = 4;\n');
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify({ contract_epoch: 3, contract_hash: "h", tool_count: 18 }));
  try {
    await assert.rejects(
      buildRustReleaseManifest({
        root,
        assetsDir,
        repo: "o/r",
        tag: "v2.0.0",
        repositoryId: "123",
        sourceCommit: "a".repeat(40),
        sourceRef: "refs/tags/v2.0.0",
      }),
      /does not match Cargo version/,
    );
    await assert.rejects(
      buildRustReleaseManifest({
        root,
        assetsDir,
        repo: "o/r",
        tag: "v1.0.0",
        repositoryId: "123",
        sourceCommit: "a".repeat(40),
        sourceRef: "refs/tags/v1.0.0",
      }),
      /missing Rust release asset/,
    );
    for (const target of RUST_RELEASE_TARGETS) {
      await writeFile(join(assetsDir, releaseAssetName("1.0.0", target)), `binary-${target}`);
    }
    await assert.rejects(
      buildRustReleaseManifest({
        root,
        assetsDir,
        repo: "o/r",
        tag: "v1.0.0",
        repositoryId: "123",
        sourceCommit: "a".repeat(40),
        sourceRef: "refs/tags/v1.0.0",
      }),
      /missing Edge release asset/,
    );
    await assert.rejects(
      buildRustReleaseManifest({
        root,
        assetsDir,
        repo: "o/r",
        tag: "v1.0.0",
        repositoryId: "123",
        sourceCommit: "not-a-sha",
        sourceRef: "refs/tags/v1.0.0",
      }),
      /source commit/,
    );
    await assert.rejects(
      buildRustReleaseManifest({
        root,
        assetsDir,
        repo: "o/r",
        tag: "v1.0.0",
        repositoryId: "123",
        sourceCommit: "a".repeat(40),
        sourceRef: "refs/tags/v9.9.9",
      }),
      /source tag ref/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user receives a manifest-bound legacy pair qualification digest | Given a qualified ARM64 evidence asset | When building the manifest | Then legacy_compatible_pairs binds its asset name and sha256", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-rust-release-qual-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  const contractHash = `sha256:${"c".repeat(64)}`;
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');
  await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), "pub const SCHEMA_VERSION: i64 = 16;\n");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify({
    contract_epoch: 6,
    contract_hash: contractHash,
    tool_count: 18,
  }));
  await writeFile(join(root, "contracts", "runtime-exec-v5.json"), JSON.stringify({
    contract_epoch: 5,
    contract_hash: `sha256:${"5".repeat(64)}`,
    tool_count: 18,
    state_schema: 16,
  }));
  for (const target of RUST_RELEASE_TARGETS) {
    await writeFile(join(assetsDir, releaseAssetName("1.5.0", target)), `binary-${target}`);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.5.0")), "export default {};\n");
  const options = {
    root,
    assetsDir,
    repo: "whshang/herdr-mcp",
    tag: "v1.5.0",
    repositoryId: "1340180695",
    sourceCommit: "b".repeat(40),
    sourceRef: "refs/tags/v1.5.0",
  };
  try {
    const withoutQual = await buildRustReleaseManifest(options);
    assert.equal(Object.hasOwn(withoutQual, "legacy_compatible_pairs"), false);

    assert.deepEqual(LEGACY_BRIDGE_QUALIFIED_PLATFORMS, ["aarch64-apple-darwin"]);
    const armTarget = withoutQual.assets.find((asset) => asset.target === "aarch64-apple-darwin");
    const sourceSha = "1".repeat(64);
    const qualName = legacyQualificationAssetName("1.5.0", "aarch64-apple-darwin");
    assert.equal(qualName, "legacy-pair-qualification-1.5.0-aarch64-apple-darwin.json");
    const profile = LEGACY_BRIDGE_PROFILES["stock-1.4.1-split-v1"];
    const qualPayload = Buffer.from(JSON.stringify({
      profile: "stock-1.4.1-split-v1",
      platform: "aarch64-apple-darwin",
      source_sha256: sourceSha,
      target_sha256: armTarget.sha256,
      state_schema: 16,
      control_hash: contractHash,
      data: profile.data,
      auth: profile.auth,
      layout: profile.layout,
      link: profile.link,
    }));
    const qualSha = createHash("sha256").update(qualPayload).digest("hex");
    await writeFile(join(assetsDir, qualName), qualPayload);

    const withQual = await buildRustReleaseManifest(options);
    assert.deepEqual(withQual.legacy_compatible_pairs, [{
      platform: "aarch64-apple-darwin",
      source_commit: profile.sourceCommit,
      source_sha256: sourceSha,
      target_sha256: armTarget.sha256,
      qualification_asset: qualName,
      qualification_sha256: qualSha,
    }]);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user manifest build rejects unqualified or tampered legacy qualification assets | Given invalid qualification files | When building the manifest | Then each invalid case fails closed", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-rust-release-qual-fail-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  const contractHash = `sha256:${"c".repeat(64)}`;
  const schemaPath = join(root, "crates", "herdr-mcp", "src", "state_store.rs");
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');
  await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify({
    contract_epoch: 6,
    contract_hash: contractHash,
    tool_count: 18,
  }));
  await writeFile(join(root, "contracts", "runtime-exec-v5.json"), JSON.stringify({
    contract_epoch: 5,
    contract_hash: `sha256:${"5".repeat(64)}`,
    tool_count: 18,
    state_schema: 16,
  }));
  for (const target of RUST_RELEASE_TARGETS) {
    await writeFile(join(assetsDir, releaseAssetName("1.5.0", target)), `binary-${target}`);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.5.0")), "export default {};\n");
  const armTargetSha = createHash("sha256").update("binary-aarch64-apple-darwin").digest("hex");
  const profile = LEGACY_BRIDGE_PROFILES["stock-1.4.1-split-v1"];
  const validPayload = {
    profile: "stock-1.4.1-split-v1",
    platform: "aarch64-apple-darwin",
    source_sha256: "2".repeat(64),
    target_sha256: armTargetSha,
    state_schema: 16,
    control_hash: contractHash,
    data: profile.data,
    auth: profile.auth,
    layout: profile.layout,
    link: profile.link,
  };
  const armQualName = legacyQualificationAssetName("1.5.0", "aarch64-apple-darwin");
  const options = {
    root,
    assetsDir,
    repo: "whshang/herdr-mcp",
    tag: "v1.5.0",
    repositoryId: "1340180695",
    sourceCommit: "b".repeat(40),
    sourceRef: "refs/tags/v1.5.0",
  };
  try {
    // 1. Unqualified platform (Intel) must be refused.
    const intelQualPath = join(assetsDir, "legacy-pair-qualification-1.5.0-x86_64-apple-darwin.json");
    await writeFile(intelQualPath, JSON.stringify({ ...validPayload, platform: "x86_64-apple-darwin" }));
    await assert.rejects(buildRustReleaseManifest(options), /unqualified or mismatched legacy qualification asset/);
    await rm(intelQualPath);

    // 2. Mismatched target_sha256 must be refused.
    const armQualPath = join(assetsDir, armQualName);
    await writeFile(armQualPath, JSON.stringify({ ...validPayload, target_sha256: "9".repeat(64) }));
    await assert.rejects(buildRustReleaseManifest(options), /target_sha256 mismatch/);

    // 3. Unknown extra field must be refused.
    await writeFile(armQualPath, JSON.stringify({ ...validPayload, extra: "unexpected" }));
    await assert.rejects(buildRustReleaseManifest(options), /missing or unexpected fields/);

    // 4. Schema migration conflict must be refused.
    await writeFile(armQualPath, JSON.stringify({ ...validPayload, state_schema: 17 }));
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 17;\n");
    await assert.rejects(buildRustReleaseManifest(options), /refuses state schema migrations/);
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");

    // 5. Oversized qualification file (>128 KiB) must be refused.
    await writeFile(armQualPath, " ".repeat(LEGACY_QUALIFICATION_MAX_BYTES + 1));
    await assert.rejects(buildRustReleaseManifest(options), /invalid legacy qualification asset size/);

    // 6. A one-element array holding an otherwise valid source digest must be refused on type.
    await writeFile(armQualPath, JSON.stringify({ ...validPayload, source_sha256: [validPayload.source_sha256] }));
    await assert.rejects(buildRustReleaseManifest(options), /legacy qualification source_sha256 must be a JSON string/);

    // 7. A one-element array holding the otherwise valid profile name must be refused on type.
    await writeFile(armQualPath, JSON.stringify({ ...validPayload, profile: [validPayload.profile] }));
    await assert.rejects(buildRustReleaseManifest(options), /legacy qualification profile must be a JSON string/);

    // 8. A float literal for the i64 state_schema must be refused (Rust refuses `16.0`).
    await writeFile(armQualPath, JSON.stringify(validPayload).replace('"state_schema":16', '"state_schema":16.0'));
    await assert.rejects(buildRustReleaseManifest(options), /legacy qualification state_schema must be a JSON integer/);

    // 8b. An exponent literal, a negative zero and an out-of-i64-range literal are folded by
    // JSON.parse into an integer, but Rust `i64` refuses them; the raw literal must be checked so
    // the result is the same on every Node version, including those whose reviver has no
    // `context.source`.
    for (const literal of ["1.6e1", "16e0", "-0", "9223372036854775808"]) {
      await writeFile(armQualPath, JSON.stringify(validPayload).replace('"state_schema":16', `"state_schema":${literal}`));
      await assert.rejects(
        buildRustReleaseManifest(options),
        /legacy qualification state_schema must be a JSON integer/,
        `${literal} must be refused as a Rust i64 literal`,
      );
    }

    // 9. A duplicated top-level member must be refused before the fold. A boolean `profile` in
    // front of the valid one is folded away by JSON.parse (last wins), but Rust rejects duplicate
    // fields and refuses the wrong first type; the digest still covers the raw bytes.
    const duplicatedProfile = `{"profile": false, ${JSON.stringify(validPayload).slice(1)}`;
    assert.deepEqual(JSON.parse(duplicatedProfile), validPayload, "JSON.parse folds the duplicate away");
    await writeFile(armQualPath, duplicatedProfile);
    await assert.rejects(buildRustReleaseManifest(options), /invalid legacy qualification JSON .*duplicate object key "profile"/);

    // 10. A duplicated member nested anywhere in the document must also be refused.
    const duplicatedNested = `{"profile": {"inner": 1, "inner": 2}, ${JSON.stringify(validPayload).slice(1)}`;
    await writeFile(armQualPath, duplicatedNested);
    await assert.rejects(buildRustReleaseManifest(options), /invalid legacy qualification JSON .*duplicate object key "inner"/);

    // 11. An escaped spelling of a second key is the same member for Rust, so it must be refused.
    const escapedDuplicate = `{"\\u0070rofile": false, ${JSON.stringify(validPayload).slice(1)}`;
    assert.deepEqual(JSON.parse(escapedDuplicate), validPayload, "JSON.parse decodes the escaped key");
    await writeFile(armQualPath, escapedDuplicate);
    await assert.rejects(buildRustReleaseManifest(options), /invalid legacy qualification JSON .*duplicate object key "profile"/);

    // 12. A duplicated member whose both values are already correct still folds into a fully valid
    // document for JSON.parse. Rust refuses it as `duplicate field`, so the generator must too.
    const duplicatedSameValue = `{"data": ${JSON.stringify(validPayload.data)}, ${JSON.stringify(validPayload).slice(1)}`;
    assert.deepEqual(JSON.parse(duplicatedSameValue), validPayload, "JSON.parse folds the duplicate away");
    await writeFile(armQualPath, duplicatedSameValue);
    await assert.rejects(buildRustReleaseManifest(options), /invalid legacy qualification JSON .*duplicate object key "data"/);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user receives a deterministic legacy pair qualification asset | Given a 1.5.x release tree and release binaries | When the qualification generator runs | Then only aarch64-apple-darwin is produced, matches the Rust fixture, passes manifest generation, and --if-1.5 skips non-1.5 versions", async () => {
  assert.equal(isLegacyBridgeTargetVersion("1.5.0"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.5.0-rc.1"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.5.2"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.4.1"), false);
  assert.equal(isLegacyBridgeTargetVersion("1.6.0"), false);

  const root = await mkdtemp(join(tmpdir(), "herdr-legacy-qual-gen-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  const currentContract = await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8");
  const prevContract = await readFile(new URL("../contracts/runtime-exec-v5.json", import.meta.url), "utf8");
  const currentStateStore = await readFile(new URL("../crates/herdr-mcp/src/state_store.rs", import.meta.url), "utf8");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), currentContract);
  await writeFile(join(root, "contracts", "runtime-exec-v5.json"), prevContract);
  await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), currentStateStore);
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');

  for (const target of RUST_RELEASE_TARGETS) {
    const content = target === "aarch64-apple-darwin" ? "isolated new artifact" : `binary-${target}`;
    await writeFile(join(assetsDir, releaseAssetName("1.5.0", target)), content);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.5.0")), "export default {};\n");

  try {
    const generatorCli = new URL("../scripts/build-legacy-pair-qualification.mjs", import.meta.url).pathname;
    const cliOut = execFileSync(
      process.execPath,
      [generatorCli, "--root", root, "--assets-dir", assetsDir, "--if-1.5"],
      { encoding: "utf8" },
    );
    assert.match(cliOut, /^legacy-pair-qualification-1\.5\.0-aarch64-apple-darwin\.json [a-f0-9]{64}\n$/);

    const qualFiles = (await readdir(assetsDir)).filter((name) => name.startsWith("legacy-pair-qualification-"));
    assert.deepEqual(qualFiles, ["legacy-pair-qualification-1.5.0-aarch64-apple-darwin.json"]);

    const generatedBytes = await readFile(join(assetsDir, qualFiles[0]), "utf8");
    const checkedInFixture = await readFile(
      new URL("../crates/herdr-mcp/testdata/legacy-pair-qualification-1.5.0-aarch64-apple-darwin.json", import.meta.url),
      "utf8",
    );
    assert.equal(generatedBytes, checkedInFixture);

    const again = await buildLegacyPairQualification({ root, assetsDir });
    assert.equal(again.json, generatedBytes);
    assert.equal(again.qualification.profile, DEFAULT_LEGACY_BRIDGE_PROFILE);
    assert.equal(again.qualification.platform, DEFAULT_LEGACY_BRIDGE_TARGET);
    assert.equal(
      again.qualification.source_sha256,
      LEGACY_BRIDGE_SOURCE_SHA256[DEFAULT_LEGACY_BRIDGE_PROFILE][DEFAULT_LEGACY_BRIDGE_TARGET],
    );

    const manifest = await buildRustReleaseManifest({
      root,
      assetsDir,
      repo: "whshang/herdr-mcp",
      tag: "v1.5.0",
      repositoryId: "1340180695",
      sourceCommit: "b".repeat(40),
      sourceRef: "refs/tags/v1.5.0",
    });
    assert.deepEqual(manifest.legacy_compatible_pairs, [{
      platform: "aarch64-apple-darwin",
      source_commit: LEGACY_BRIDGE_PROFILES[DEFAULT_LEGACY_BRIDGE_PROFILE].sourceCommit,
      source_sha256: LEGACY_BRIDGE_SOURCE_SHA256[DEFAULT_LEGACY_BRIDGE_PROFILE][DEFAULT_LEGACY_BRIDGE_TARGET],
      target_sha256: createHash("sha256").update("isolated new artifact").digest("hex"),
      qualification_asset: "legacy-pair-qualification-1.5.0-aarch64-apple-darwin.json",
      qualification_sha256: again.sha256,
    }]);

    // Non-1.5 versions are skipped cleanly by --if-1.5 without writing any qualification file.
    for (const version of ["1.4.1", "1.6.0"]) {
      const skipAssetsDir = join(root, `assets-${version}`);
      await mkdir(skipAssetsDir, { recursive: true });
      await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), `[package]\nname = "herdr-mcp"\nversion = "${version}"\n`);
      const skipOut = execFileSync(
        process.execPath,
        [generatorCli, "--root", root, "--assets-dir", skipAssetsDir, "--if-1.5"],
        { encoding: "utf8" },
      );
      assert.equal(skipOut, `skipped legacy-pair-qualification for version ${version}\n`);
      assert.deepEqual(await readdir(skipAssetsDir), []);
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user qualification generator refuses unqualified targets, schema migrations, and tampered assets | Given invalid generator inputs or tampered generated qualification JSON | When generating or building the manifest | Then each invalid case fails closed", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-legacy-qual-fail-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8"));
  await writeFile(join(root, "contracts", "runtime-exec-v5.json"), await readFile(new URL("../contracts/runtime-exec-v5.json", import.meta.url), "utf8"));
  const schemaPath = join(root, "crates", "herdr-mcp", "src", "state_store.rs");
  await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.1"\n');

  for (const target of RUST_RELEASE_TARGETS) {
    await writeFile(join(assetsDir, releaseAssetName("1.5.1", target)), `binary-151-${target}`);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.5.1")), "export default {};\n");

  const manifestOptions = {
    root,
    assetsDir,
    repo: "whshang/herdr-mcp",
    tag: "v1.5.1",
    repositoryId: "1340180695",
    sourceCommit: "c".repeat(40),
    sourceRef: "refs/tags/v1.5.1",
  };

  try {
    for (const unqualifiedTarget of [
      "x86_64-apple-darwin",
      "x86_64-unknown-linux-musl",
      "aarch64-unknown-linux-musl",
      "x86_64-pc-windows-msvc",
      "aarch64-pc-windows-msvc",
    ]) {
      await assert.rejects(
        buildLegacyPairQualification({ root, assetsDir, target: unqualifiedTarget }),
        /unqualified legacy bridge target/,
      );
    }

    await assert.rejects(
      buildLegacyPairQualification({
        root,
        assetsDir,
        sourceSha256: createHash("sha256").update("binary-151-aarch64-apple-darwin").digest("hex"),
      }),
      /target_sha256 must differ from source_sha256/,
    );

    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 17;\n");
    await assert.rejects(
      buildLegacyPairQualification({ root, assetsDir }),
      /refuses state schema migrations/,
    );
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");

    const generated = await buildLegacyPairQualification({ root, assetsDir });
    const qualPath = join(assetsDir, generated.fileName);

    // Tampered target digest, wrong platform, and extra field must all be refused by manifest build.
    await writeFile(qualPath, JSON.stringify({ ...generated.qualification, target_sha256: "0".repeat(64) }));
    await assert.rejects(buildRustReleaseManifest(manifestOptions), /target_sha256 mismatch/);

    await writeFile(qualPath, JSON.stringify({ ...generated.qualification, platform: "x86_64-unknown-linux-musl" }));
    await assert.rejects(buildRustReleaseManifest(manifestOptions), /platform mismatch/);

    await writeFile(qualPath, JSON.stringify({ ...generated.qualification, unexpected: 1 }));
    await assert.rejects(buildRustReleaseManifest(manifestOptions), /missing or unexpected fields/);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user release and recovery workflows bind legacy pair qualification | Given rust-release.yml and rust-release-recover.yml | When inspecting manifest, attest, publish, and recovery steps | Then qualification generation, attestation, and deterministic recovery verification are wired for 1.5.x", async () => {
  const release = await readFile(new URL("../.github/workflows/rust-release.yml", import.meta.url), "utf8");
  const recover = await readFile(new URL("../.github/workflows/rust-release-recover.yml", import.meta.url), "utf8");

  const manifestDownloadIdx = release.indexOf("name: edge-release");
  const qualGenIdx = release.indexOf("scripts/build-legacy-pair-qualification.mjs");
  const manifestBuildIdx = release.indexOf("node scripts/build-rust-release-manifest.mjs");
  assert.ok(manifestDownloadIdx > 0 && qualGenIdx > manifestDownloadIdx && manifestBuildIdx > qualGenIdx);
  assert.match(release, /--if-1\.5/);
  assert.match(release, /release-assets\/legacy-pair-qualification-\*\.json/);
  assert.match(release, /legacy_compatible_pairs/);

  assert.match(recover, /legacy_compatible_pairs/);
  assert.match(recover, /platform != "aarch64-apple-darwin"/);
  assert.match(recover, /scripts\/build-legacy-pair-qualification\.mjs/);
  assert.match(recover, /cmp -s "release-assets\/\$\{qual_name\}" "\$regen_out"/);
});
