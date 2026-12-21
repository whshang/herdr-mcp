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
  verifyCompiledLegacyIdentity,
  verifyLegacyPairBundle,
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
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), JSON.stringify({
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

test("user can cross one runtime epoch | Given the frozen rollback baseline | When building an epoch-7 manifest | Then it declares the frozen schema and one forward migration", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-rust-release-migration-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir);
  const previous = JSON.parse(await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8"));
  assert.equal(PREVIOUS_FROZEN_RUNTIME_SCHEMA, 16);
  assert.deepEqual(
    {
      epoch: previous.contract_epoch,
      hash: previous.contract_hash,
      tool_count: previous.tool_count,
      state_schema: previous.state_schema,
    },
    {
      epoch: 6,
      hash: "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e",
      tool_count: 18,
      state_schema: 16,
    },
  );
  const current = await readFile(new URL("../contracts/runtime-exec-v7.json", import.meta.url), "utf8");
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), current);
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify(previous));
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
      from: { epoch: 6, hash: previous.contract_hash, tool_count: 18 },
      state_schema_from: 16,
    });
    assert.equal(Object.hasOwn(manifest, "state_schema_migration"), false);
    assert.deepEqual(manifest.contract, {
      epoch: 7, hash: JSON.parse(current).contract_hash, tool_count: 18,
    });
    assert.equal(manifest.release_identity.source_ref, options.sourceRef);
    assert.equal(manifest.assets.length, RUST_RELEASE_TARGETS.length);
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 17;\n");
    const nextMigrated = await buildRustReleaseManifest(options);
    assert.equal(nextMigrated.state_schema, 17);
    assert.deepEqual(nextMigrated.state_schema_migration, { from: 16, to: 17, reversible: false });
    assert.deepEqual(nextMigrated.contract_migration, {
      from: { epoch: 6, hash: previous.contract_hash, tool_count: 18 },
      state_schema_from: 16,
    });
    for (const schema of [15, 18]) {
      await writeFile(schemaPath, `pub const SCHEMA_VERSION: i64 = ${schema};\n`);
      await assert.rejects(
        buildRustReleaseManifest(options),
        /previous frozen runtime requires state schema 16 or 17/,
      );
    }
    await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify({ ...previous, state_schema: 15 }));
    await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");
    const migrated = await buildRustReleaseManifest(options);
    assert.equal(migrated.state_schema, 16);
    assert.deepEqual(migrated.state_schema_migration, { from: 15, to: 16, reversible: false });
    assert.deepEqual(migrated.contract_migration, {
      from: { epoch: 6, hash: previous.contract_hash, tool_count: 18 },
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
    await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify({ ...previous, contract_epoch: 5 }));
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
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), JSON.stringify({ contract_epoch: 3, contract_hash: "h", tool_count: 18 }));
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
  const profile = LEGACY_BRIDGE_PROFILES["stock-1.4.1-split-v1"];
  const contractHash = profile.contract.hash;
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');
  await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), "pub const SCHEMA_VERSION: i64 = 16;\n");
  const syntheticStockContract = JSON.stringify({
    contract_epoch: 6,
    contract_hash: contractHash,
    tool_count: 18,
  });
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), syntheticStockContract);
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), syntheticStockContract);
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
    const sourceSha = profile.sourceSha256ByPlatform["aarch64-apple-darwin"];
    const qualName = legacyQualificationAssetName("1.5.0", "aarch64-apple-darwin");
    assert.equal(qualName, "legacy-pair-qualification-1.5.0-aarch64-apple-darwin.json");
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
  const profile = LEGACY_BRIDGE_PROFILES["stock-1.4.1-split-v1"];
  const contractHash = profile.contract.hash;
  const schemaPath = join(root, "crates", "herdr-mcp", "src", "state_store.rs");
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');
  await writeFile(schemaPath, "pub const SCHEMA_VERSION: i64 = 16;\n");
  const syntheticStockContract = JSON.stringify({
    contract_epoch: 6,
    contract_hash: contractHash,
    tool_count: 18,
  });
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), syntheticStockContract);
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), syntheticStockContract);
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
  const validPayload = {
    profile: "stock-1.4.1-split-v1",
    platform: "aarch64-apple-darwin",
    source_sha256: profile.sourceSha256ByPlatform["aarch64-apple-darwin"],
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

test("user receives a deterministic legacy pair qualification asset | Given a 1.5.x or 1.6.x release tree and release binaries | When the qualification generator runs | Then only aarch64-apple-darwin is produced, matches the Rust fixture, passes manifest generation, and --if-1.5 skips non-1.5/1.6 versions", async () => {
  assert.equal(isLegacyBridgeTargetVersion("1.5.0"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.5.0-rc.1"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.5.2"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.6.0"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.6.0-rc.1"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.6.2"), true);
  assert.equal(isLegacyBridgeTargetVersion("1.4.1"), false);
  assert.equal(isLegacyBridgeTargetVersion("1.7.0"), false);
  assert.equal(isLegacyBridgeTargetVersion("1.6"), false);
  assert.equal(isLegacyBridgeTargetVersion("1.56.0"), false);

  const root = await mkdtemp(join(tmpdir(), "herdr-legacy-qual-gen-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  const currentContract = await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8");
  const prevContract = await readFile(new URL("../contracts/runtime-exec-v5.json", import.meta.url), "utf8");
  const currentStateStore = await readFile(new URL("../crates/herdr-mcp/src/state_store.rs", import.meta.url), "utf8");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), currentContract);
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), currentContract);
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

    // 1.6.x is admitted by --if-1.5 and produces a manifest-bound qualification asset.
    {
      const assets160Dir = join(root, "assets-1.6.0");
      await mkdir(assets160Dir, { recursive: true });
      await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.6.0"\n');
      for (const target of RUST_RELEASE_TARGETS) {
        const content = target === "aarch64-apple-darwin" ? "isolated 1.6.0 artifact" : `binary-160-${target}`;
        await writeFile(join(assets160Dir, releaseAssetName("1.6.0", target)), content);
      }
      await writeFile(join(assets160Dir, edgeReleaseAssetName("1.6.0")), "export default {};\n");
      const out160 = execFileSync(
        process.execPath,
        [generatorCli, "--root", root, "--assets-dir", assets160Dir, "--if-1.5"],
        { encoding: "utf8" },
      );
      assert.match(out160, /^legacy-pair-qualification-1\.6\.0-aarch64-apple-darwin\.json [a-f0-9]{64}\n$/);
      const manifest160 = await buildRustReleaseManifest({
        root,
        assetsDir: assets160Dir,
        repo: "whshang/herdr-mcp",
        tag: "v1.6.0",
        repositoryId: "1340180695",
        sourceCommit: "d".repeat(40),
        sourceRef: "refs/tags/v1.6.0",
      });
      assert.equal(manifest160.legacy_compatible_pairs?.length, 1);
      assert.equal(
        manifest160.legacy_compatible_pairs[0].qualification_asset,
        "legacy-pair-qualification-1.6.0-aarch64-apple-darwin.json",
      );
    }

    // Non-bridge versions are skipped cleanly by --if-1.5 without writing any qualification file.
    for (const version of ["1.4.1", "1.7.0"]) {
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
  const stockV6Text = await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), stockV6Text);
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), stockV6Text);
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

test("user release and recovery workflows bind legacy pair qualification | Given rust-release.yml and rust-release-recover.yml | When inspecting manifest, attest, publish, and recovery steps | Then qualification generation, attestation, and deterministic recovery verification are wired for 1.5.x and 1.6.x", async () => {
  const release = await readFile(new URL("../.github/workflows/rust-release.yml", import.meta.url), "utf8");
  const recover = await readFile(new URL("../.github/workflows/rust-release-recover.yml", import.meta.url), "utf8");

  const manifestDownloadIdx = release.indexOf("name: edge-release");
  const qualGenIdx = release.indexOf("scripts/build-legacy-pair-qualification.mjs", manifestDownloadIdx);
  const manifestBuildIdx = release.indexOf("node scripts/build-rust-release-manifest.mjs");
  assert.ok(manifestDownloadIdx > 0 && qualGenIdx > manifestDownloadIdx && manifestBuildIdx > qualGenIdx);
  assert.match(release, /--if-1\.5/);
  assert.match(release, /release-assets\/legacy-pair-qualification-\*\.json/);
  assert.match(release, /legacy_compatible_pairs/);

  assert.match(recover, /legacy_compatible_pairs/);
  assert.match(recover, /platform != "aarch64-apple-darwin"/);
  assert.match(recover, /scripts\/build-legacy-pair-qualification\.mjs/);
  assert.match(recover, /cmp -s "release-assets\/\$\{qual_name\}" "\$regen_out"/);

  // The build job checks the compiled identity on the qualified platform's own runner, before upload.
  const buildJob = release.slice(release.indexOf("\n  build:\n"), release.indexOf("\n  edge:\n"));
  const checkBinaryIdx = buildJob.indexOf("--check-binary");
  assert.ok(checkBinaryIdx > 0 && buildJob.indexOf("actions/upload-artifact") > checkBinaryIdx);
  assert.deepEqual(LEGACY_BRIDGE_QUALIFIED_PLATFORMS, ["aarch64-apple-darwin"]);
  assert.match(buildJob, /if: matrix\.target == 'aarch64-apple-darwin'\n\s+shell: bash\n\s+run: \|\n\s+set -euo pipefail[\s\S]*--check-binary/);

  // Defect 2: publish job must verify bundle content digests before gh release create.
  const publishJob = release.slice(release.indexOf("\n  publish:\n"));
  const verifyBundleIdx = publishJob.indexOf("scripts/build-legacy-pair-qualification.mjs");
  const verifyFlagIdx = publishJob.indexOf("--verify-bundle", Math.max(0, verifyBundleIdx));
  const releaseCreateIdx = publishJob.indexOf("gh release create");
  assert.ok(
    verifyBundleIdx > 0 && verifyFlagIdx > verifyBundleIdx && releaseCreateIdx > verifyFlagIdx,
    "publish job must run qualification bundle digest verification before gh release create",
  );

  // Defect 3: recovery must extract and run the generator and its dependencies from SOURCE_DIGEST,
  // and Python validation must check pair source_sha256 against both stock digest and qualification file.
  assert.match(recover, /git archive "\$SOURCE_DIGEST"/);
  assert.match(recover, /node "\$regen_root\/scripts\/build-legacy-pair-qualification\.mjs"/);
  assert.doesNotMatch(recover, /node scripts\/build-legacy-pair-qualification\.mjs/);
  assert.match(recover, /da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c/);
  assert.match(recover, /qual_obj\.get\("source_sha256"\) != pair\["source_sha256"\]/);
  assert.match(recover, /1\\.\[56\]\\./);
  assert.match(recover, /LEGACY_BRIDGE_VERSION_RE=/);
});

test("user matches the pinned stock baseline | Given stock v1.4.1 commit 6c194d8fcc7acc1e76a4cfccc45f560386ebbc03 | When inspecting LEGACY_BRIDGE_PROFILES | Then sourceSha256ByPlatform, stateSchema, and contract match git history", (t) => {
  const stockCommit = "6c194d8fcc7acc1e76a4cfccc45f560386ebbc03";
  const repoRoot = new URL("../", import.meta.url).pathname;
  try {
    execFileSync("git", ["cat-file", "-e", `${stockCommit}^{commit}`], { cwd: repoRoot, stdio: "ignore" });
  } catch {
    t.skip(`commit ${stockCommit} is unavailable in this shallow checkout`);
    return;
  }
  const stockContract = JSON.parse(
    execFileSync("git", ["show", `${stockCommit}:contracts/runtime-exec-v6.json`], { cwd: repoRoot, encoding: "utf8" }),
  );
  const stockStateStore = execFileSync(
    "git",
    ["show", `${stockCommit}:crates/herdr-mcp/src/state_store.rs`],
    { cwd: repoRoot, encoding: "utf8" },
  );
  const stockSchema = parseRustStateSchema(stockStateStore);
  const profile = LEGACY_BRIDGE_PROFILES["stock-1.4.1-split-v1"];
  assert.equal(profile.sourceCommit, stockCommit);
  assert.equal(
    profile.sourceSha256ByPlatform?.["aarch64-apple-darwin"],
    "da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c",
  );
  assert.equal(profile.stateSchema, stockSchema);
  assert.equal(profile.stateSchema, stockContract.state_schema);
  assert.deepEqual(profile.contract, {
    epoch: stockContract.contract_epoch,
    hash: stockContract.contract_hash,
    tool_count: stockContract.tool_count,
  });
});

test("user cannot qualify a drifted contract or arbitrary source digest | Given a 1.5.0 tree with changed target contract or arbitrary source sha256 | When running qualification generation, CLI, or manifest build | Then each mismatched input is refused", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-legacy-qual-pin-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });

  const stockContract = JSON.parse(await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8"));
  const realV7ContractText = await readFile(new URL("../contracts/runtime-exec-v7.json", import.meta.url), "utf8");
  const prevContract = await readFile(new URL("../contracts/runtime-exec-v5.json", import.meta.url), "utf8");
  const currentStateStore = await readFile(new URL("../crates/herdr-mcp/src/state_store.rs", import.meta.url), "utf8");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify(stockContract));
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), JSON.stringify(stockContract));
  await writeFile(join(root, "contracts", "runtime-exec-v5.json"), prevContract);
  await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), currentStateStore);
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');

  for (const target of RUST_RELEASE_TARGETS) {
    await writeFile(join(assetsDir, releaseAssetName("1.5.0", target)), `binary-150-${target}`);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.5.0")), "export default {};\n");

  const manifestOptions = {
    root,
    assetsDir,
    repo: "whshang/herdr-mcp",
    tag: "v1.5.0",
    repositoryId: "1340180695",
    sourceCommit: "b".repeat(40),
    sourceRef: "refs/tags/v1.5.0",
  };
  const generatorCli = new URL("../scripts/build-legacy-pair-qualification.mjs", import.meta.url).pathname;

  try {
    // 1. Arbitrary source SHA override must be refused by API, CLI, and manifest builder.
    const arbitrarySource = "1".repeat(64);
    await assert.rejects(
      buildLegacyPairQualification({ root, assetsDir, sourceSha256: arbitrarySource }),
      /cannot be overridden|unsupported/,
    );
    assert.throws(
      () => execFileSync(
        process.execPath,
        [generatorCli, "--root", root, "--assets-dir", assetsDir, "--source-sha256", arbitrarySource],
        { encoding: "utf8", stdio: "pipe" },
      ),
    );

    const baselineQual = await buildLegacyPairQualification({ root, assetsDir });
    const qualPath = join(assetsDir, baselineQual.fileName);
    await writeFile(qualPath, JSON.stringify({ ...baselineQual.qualification, source_sha256: arbitrarySource }, null, 2));
    await assert.rejects(buildRustReleaseManifest(manifestOptions), /source_sha256 mismatch/);
    await rm(qualPath);

    // 2. Changed target contract hash / epoch / tool_count must be refused by generator and manifest builder.
    for (const [label, mutatedContract] of [
      ["contract_hash", { ...stockContract, contract_hash: `sha256:${"d".repeat(64)}` }],
      ["contract_epoch", { ...stockContract, contract_epoch: stockContract.contract_epoch + 1 }],
      ["tool_count", { ...stockContract, tool_count: stockContract.tool_count + 1 }],
    ]) {
      await writeFile(join(root, "contracts", "runtime-exec-v6.json"), JSON.stringify(mutatedContract));
      await writeFile(join(root, "contracts", "runtime-exec-v7.json"), JSON.stringify(mutatedContract));
      await assert.rejects(
        buildLegacyPairQualification({ root, assetsDir }),
        /contract/,
        `generator must refuse drifted ${label}`,
      );
      await writeFile(
        qualPath,
        JSON.stringify({ ...baselineQual.qualification, control_hash: mutatedContract.contract_hash }, null, 2),
      );
      await assert.rejects(
        buildRustReleaseManifest(manifestOptions),
        /contract|control_hash/,
        `manifest builder must refuse drifted ${label}`,
      );
      await rm(qualPath);
    }

    // 3. A descriptor spelling Rust `as_u64` refuses must be refused even though JSON.parse folds it.
    const stockText = JSON.stringify(stockContract);
    const toolCountLiteral = `"tool_count":${stockContract.tool_count}`;
    assert.ok(stockText.includes(toolCountLiteral));
    const mutatedToolCountText = stockText.replace(toolCountLiteral, `${toolCountLiteral}.0`);
    await writeFile(
      join(root, "contracts", "runtime-exec-v6.json"),
      mutatedToolCountText,
    );
    await writeFile(
      join(root, "contracts", "runtime-exec-v7.json"),
      mutatedToolCountText,
    );
    await assert.rejects(buildLegacyPairQualification({ root, assetsDir }), /tool_count/);
    await assert.rejects(buildRustReleaseManifest(manifestOptions), /tool_count/);
    await writeFile(join(root, "contracts", "runtime-exec-v6.json"), stockText);
    await writeFile(join(root, "contracts", "runtime-exec-v7.json"), stockText);

    // 3b. Real epoch-7 runtime-exec-v7.json must fail closed against stock-1.4.1-split-v1 qualification.
    await writeFile(join(root, "contracts", "runtime-exec-v7.json"), realV7ContractText);
    await writeFile(qualPath, baselineQual.json);
    await assert.rejects(
      buildRustReleaseManifest(manifestOptions),
      /legacy qualification runtime contract mismatch/,
    );
    await rm(qualPath);
    await writeFile(join(root, "contracts", "runtime-exec-v7.json"), stockText);

    // 4. A commented-out declaration must not mask the compiled schema version.
    const stateStorePath = join(root, "crates", "herdr-mcp", "src", "state_store.rs");
    const schemaLine = "pub const SCHEMA_VERSION: i64 = 16;";
    assert.ok(currentStateStore.includes(schemaLine));
    await writeFile(
      stateStorePath,
      currentStateStore.replace(
        schemaLine,
        `// Previous declaration: ${schemaLine}\npub const SCHEMA_VERSION: i64 = 17;`,
      ),
    );
    await assert.rejects(buildLegacyPairQualification({ root, assetsDir }), /schema/);
    await assert.rejects(buildRustReleaseManifest(manifestOptions), /schema/);
    await writeFile(stateStorePath, currentStateStore);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user cannot release a binary whose compiled identity differs from the pinned stock | Given a 1.5.0 tree and release binary --version output | When the build job checks the compiled identity | Then only the matching schema, contract and version pass and the CLI fails closed", async () => {
  const root = await mkdtemp(join(tmpdir(), "herdr-legacy-compiled-"));
  try {
    await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
    const stateStore = await readFile(new URL("../crates/herdr-mcp/src/state_store.rs", import.meta.url), "utf8");
    await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), stateStore);
    await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');
    const pinned = LEGACY_BRIDGE_PROFILES[DEFAULT_LEGACY_BRIDGE_PROFILE];
    const output = ({ version = "1.5.0", schema = pinned.stateSchema, hash = pinned.contract.hash } = {}) => [
      `herdr-mcp ${version}`,
      `contract epoch ${pinned.contract.epoch} / ${pinned.contract.tool_count} tools`,
      `state schema ${schema}`,
      `contract hash ${hash}`,
      "",
    ].join("\n");

    assert.deepEqual(
      await verifyCompiledLegacyIdentity({ root, versionOutput: output() }),
      { version: "1.5.0", stateSchema: pinned.stateSchema },
    );
    // A cfg-gated declaration can compile a different schema than the source text shows.
    await assert.rejects(verifyCompiledLegacyIdentity({ root, versionOutput: output({ schema: pinned.stateSchema + 1 }) }), /compiled state schema/);
    await assert.rejects(verifyCompiledLegacyIdentity({ root, versionOutput: output({ hash: `sha256:${"e".repeat(64)}` }) }), /compiled runtime contract/);
    await assert.rejects(verifyCompiledLegacyIdentity({ root, versionOutput: output({ version: "1.5.1" }) }), /compiled version/);
    await assert.rejects(verifyCompiledLegacyIdentity({ root, versionOutput: "herdr-mcp 1.5.0\n" }), /compiled identity/);

    const fakeBinary = join(root, "herdr-mcp");
    const generatorCli = new URL("../scripts/build-legacy-pair-qualification.mjs", import.meta.url).pathname;
    const runCheck = () => execFileSync(
      process.execPath,
      [generatorCli, "--if-1.5", "--root", root, "--check-binary", fakeBinary],
      { encoding: "utf8", stdio: "pipe" },
    );
    await writeFile(fakeBinary, `#!/bin/sh\ncat <<'OUT'\n${output()}OUT\n`, { mode: 0o755 });
    assert.match(runCheck(), /matches pinned stock/);
    await writeFile(fakeBinary, `#!/bin/sh\ncat <<'OUT'\n${output({ schema: pinned.stateSchema + 1 })}OUT\n`, { mode: 0o755 });
    assert.throws(runCheck, /compiled state schema/);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user cannot publish modified qualification or binary bytes | Given a release bundle whose qualification or bound binary file changed bytes while keeping filenames | When verifying the bundle before publish | Then content digest mismatch fails closed", async () => {
  assert.equal(typeof verifyLegacyPairBundle, "function", "verifyLegacyPairBundle must be exported");
  const root = await mkdtemp(join(tmpdir(), "herdr-legacy-bundle-verify-"));
  const assetsDir = join(root, "assets");
  await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
  await mkdir(join(root, "contracts"), { recursive: true });
  await mkdir(assetsDir, { recursive: true });
  const stockV6Text = await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8");
  await writeFile(join(root, "contracts", "runtime-exec-v6.json"), stockV6Text);
  await writeFile(join(root, "contracts", "runtime-exec-v7.json"), stockV6Text);
  await writeFile(join(root, "contracts", "runtime-exec-v5.json"), await readFile(new URL("../contracts/runtime-exec-v5.json", import.meta.url), "utf8"));
  await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), await readFile(new URL("../crates/herdr-mcp/src/state_store.rs", import.meta.url), "utf8"));
  await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), '[package]\nname = "herdr-mcp"\nversion = "1.5.0"\n');

  for (const target of RUST_RELEASE_TARGETS) {
    await writeFile(join(assetsDir, releaseAssetName("1.5.0", target)), `binary-verify-${target}`);
  }
  await writeFile(join(assetsDir, edgeReleaseAssetName("1.5.0")), "export default {};\n");

  const generatorCli = new URL("../scripts/build-legacy-pair-qualification.mjs", import.meta.url).pathname;
  try {
    const qual = await buildLegacyPairQualification({ root, assetsDir });
    const qualPath = join(assetsDir, qual.fileName);
    await writeFile(qualPath, qual.json);

    const manifest = await buildRustReleaseManifest({
      root,
      assetsDir,
      repo: "whshang/herdr-mcp",
      tag: "v1.5.0",
      repositoryId: "1340180695",
      sourceCommit: "b".repeat(40),
      sourceRef: "refs/tags/v1.5.0",
    });
    const manifestPath = join(assetsDir, "runtime-manifest.json");
    await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`);

    const verified = await verifyLegacyPairBundle({ assetsDir, manifestPath });
    assert.equal(verified.checkedPairs, 1);
    const cliOut = execFileSync(
      process.execPath,
      [generatorCli, "--verify-bundle", "--assets-dir", assetsDir, "--manifest", manifestPath],
      { encoding: "utf8" },
    );
    assert.match(cliOut, /verified 1 legacy pair/);

    // 1. Append a newline to the qualification file (filename unchanged, content changed).
    await writeFile(qualPath, `${qual.json}\n`);
    await assert.rejects(
      verifyLegacyPairBundle({ assetsDir, manifestPath }),
      /qualification_sha256 mismatch/,
    );
    assert.throws(() => execFileSync(
      process.execPath,
      [generatorCli, "--verify-bundle", "--assets-dir", assetsDir, "--manifest", manifestPath],
      { encoding: "utf8", stdio: "pipe" },
    ));
    await writeFile(qualPath, qual.json);

    // 2. Mutate the bound target binary bytes with identical byte length (filename and size unchanged, digest changed).
    const armPath = join(assetsDir, releaseAssetName("1.5.0", "aarch64-apple-darwin"));
    await writeFile(armPath, "binary-tamper-aarch64-apple-darwin");
    await assert.rejects(
      verifyLegacyPairBundle({ assetsDir, manifestPath }),
      /target binary sha256 mismatch/,
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("user cannot qualify malformed semver or non-1.5/1.6 release targets | Given strict 1.5.x/1.6.x semver rules and non-bridge release trees | When running qualification generator without --if-1.5, manifest build, bundle verify, or recover workflow checks | Then malformed versions and 1.4.1/1.7.0 targets fail closed", async () => {
  for (const accepted of [
    "1.5.0",
    "1.6.0",
    "1.6.0-0",
    "1.6.0-rc.0",
    "1.6.0-01a",
    "1.6.0+001",
    "1.6.1-rc.1+build.2",
  ]) {
    assert.equal(isLegacyBridgeTargetVersion(accepted), true, `expected ${accepted} to be accepted`);
  }
  for (const rejected of [
    "1.4.1",
    "1.7.0",
    "1.5.00",
    "1.6.00",
    "1.6.01",
    "1.6.0-01",
    "1.6.0-rc.01",
    "1.6.0-00",
    "1.6.0-rc..1",
    "1.6.0-.",
    "1.6.0-.rc",
    "1.6.0-rc.",
    "1.6.0+.",
    "1.6.0+a..b",
    "1.6.0+a.",
    "1.6.0+.a",
  ]) {
    assert.equal(isLegacyBridgeTargetVersion(rejected), false, `expected ${rejected} to be rejected`);
  }

  const root = await mkdtemp(join(tmpdir(), "herdr-legacy-qual-strict-"));
  const generatorCli = new URL("../scripts/build-legacy-pair-qualification.mjs", import.meta.url).pathname;
  const profile = LEGACY_BRIDGE_PROFILES[DEFAULT_LEGACY_BRIDGE_PROFILE];
  try {
    await mkdir(join(root, "crates", "herdr-mcp", "src"), { recursive: true });
    await mkdir(join(root, "contracts"), { recursive: true });
    const strictV6Text = await readFile(new URL("../contracts/runtime-exec-v6.json", import.meta.url), "utf8");
    await writeFile(join(root, "contracts", "runtime-exec-v6.json"), strictV6Text);
    await writeFile(join(root, "contracts", "runtime-exec-v7.json"), await readFile(new URL("../contracts/runtime-exec-v7.json", import.meta.url), "utf8"));
    await writeFile(join(root, "contracts", "runtime-exec-v5.json"), await readFile(new URL("../contracts/runtime-exec-v5.json", import.meta.url), "utf8"));
    await writeFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), await readFile(new URL("../crates/herdr-mcp/src/state_store.rs", import.meta.url), "utf8"));

    for (const badVersion of ["1.7.0", "1.4.1", "1.6.00", "1.6.0-rc..1", "1.6.0-."]) {
      const assetsDir = join(root, `assets-${badVersion.replace(/[^A-Za-z0-9._-]/g, "_")}`);
      await mkdir(assetsDir, { recursive: true });
      await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), `[package]\nname = "herdr-mcp"\nversion = "${badVersion}"\n`);
      for (const target of RUST_RELEASE_TARGETS) {
        await writeFile(join(assetsDir, releaseAssetName(badVersion, target)), `binary-${badVersion}-${target}`);
      }
      await writeFile(join(assetsDir, edgeReleaseAssetName(badVersion)), "export default {};\n");

      await assert.rejects(
        buildLegacyPairQualification({ root, assetsDir }),
        /unqualified legacy bridge target version/,
        `API must refuse ${badVersion}`,
      );
      assert.throws(
        () => execFileSync(
          process.execPath,
          [generatorCli, "--root", root, "--assets-dir", assetsDir],
          { encoding: "utf8", stdio: "pipe" },
        ),
        `CLI without --if-1.5 must refuse ${badVersion}`,
      );
      assert.deepEqual(
        (await readdir(assetsDir)).filter((name) => name.startsWith("legacy-pair-qualification-")),
        [],
      );
    }

    // Even if a qualification JSON file is hand-crafted for 1.7.0 or 1.4.1, manifest build and bundle verify refuse it.
    for (const nonBridgeVersion of ["1.7.0", "1.4.1"]) {
      const assetsDir = join(root, `handcrafted-${nonBridgeVersion}`);
      await mkdir(assetsDir, { recursive: true });
      await writeFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), `[package]\nname = "herdr-mcp"\nversion = "${nonBridgeVersion}"\n`);
      for (const target of RUST_RELEASE_TARGETS) {
        await writeFile(join(assetsDir, releaseAssetName(nonBridgeVersion, target)), `binary-${nonBridgeVersion}-${target}`);
      }
      await writeFile(join(assetsDir, edgeReleaseAssetName(nonBridgeVersion)), "export default {};\n");
      const armBytes = await readFile(join(assetsDir, releaseAssetName(nonBridgeVersion, "aarch64-apple-darwin")));
      const armSha = createHash("sha256").update(armBytes).digest("hex");
      const qualName = legacyQualificationAssetName(nonBridgeVersion, "aarch64-apple-darwin");
      const qualJson = `${JSON.stringify({
        profile: DEFAULT_LEGACY_BRIDGE_PROFILE,
        platform: "aarch64-apple-darwin",
        source_sha256: profile.sourceSha256ByPlatform["aarch64-apple-darwin"],
        target_sha256: armSha,
        state_schema: profile.stateSchema,
        control_hash: profile.contract.hash,
        data: profile.data,
        auth: profile.auth,
        layout: profile.layout,
        link: profile.link,
      }, null, 2)}\n`;
      const qualSha = createHash("sha256").update(qualJson, "utf8").digest("hex");
      await writeFile(join(assetsDir, qualName), qualJson);

      await assert.rejects(
        buildRustReleaseManifest({
          root,
          assetsDir,
          repo: "whshang/herdr-mcp",
          tag: `v${nonBridgeVersion}`,
          repositoryId: "1340180695",
          sourceCommit: "e".repeat(40),
          sourceRef: `refs/tags/v${nonBridgeVersion}`,
        }),
        /refuses non-bridge version/,
      );

      const badManifestPath = join(assetsDir, "runtime-manifest.json");
      await writeFile(badManifestPath, JSON.stringify({
        schema_version: 2,
        product: "herdr-mcp",
        version: nonBridgeVersion,
        tag: `v${nonBridgeVersion}`,
        state_schema: profile.stateSchema,
        assets: [{
          name: releaseAssetName(nonBridgeVersion, "aarch64-apple-darwin"),
          target: "aarch64-apple-darwin",
          size: armBytes.length,
          sha256: armSha,
          url: `https://github.com/whshang/herdr-mcp/releases/download/v${nonBridgeVersion}/${releaseAssetName(nonBridgeVersion, "aarch64-apple-darwin")}`,
        }],
        legacy_compatible_pairs: [{
          platform: "aarch64-apple-darwin",
          source_commit: profile.sourceCommit,
          source_sha256: profile.sourceSha256ByPlatform["aarch64-apple-darwin"],
          target_sha256: armSha,
          qualification_asset: qualName,
          qualification_sha256: qualSha,
        }],
      }, null, 2));
      await assert.rejects(
        verifyLegacyPairBundle({ assetsDir, manifestPath: badManifestPath }),
        /forbidden for non-bridge version/,
      );
      assert.throws(() => execFileSync(
        process.execPath,
        [generatorCli, "--verify-bundle", "--assets-dir", assetsDir, "--manifest", badManifestPath],
        { encoding: "utf8", stdio: "pipe" },
      ));
    }

    // Recover workflow Python and Bash checks must also enforce strict semver and reject non-bridge pairs.
    const recover = await readFile(new URL("../.github/workflows/rust-release-recover.yml", import.meta.url), "utf8");
    const pyBlockStart = recover.indexOf("assets_by_target = {asset[\"target\"]: asset for asset in assets}");
    const pyBlockEnd = recover.indexOf("actual = {p.name for p in root.iterdir()", pyBlockStart);
    assert.ok(pyBlockStart > 0 && pyBlockEnd > pyBlockStart);
    const pySnippet = recover
      .slice(pyBlockStart, pyBlockEnd)
      .split("\n")
      .map((line) => line.replace(/^ {10}/, ""))
      .join("\n");
    const pyHarness = [
      "import hashlib, json, pathlib, re, sys",
      "root = pathlib.Path(sys.argv[1])",
      "source_version = sys.argv[2]",
      "manifest = json.loads((root / 'runtime-manifest.json').read_text())",
      "assets = manifest['assets']",
      "expected = {'runtime-manifest.json', *(a['name'] for a in assets)}",
      pySnippet,
    ].join("\n");
    for (const ver of ["1.7.0", "1.4.1"]) {
      const assetsDir = join(root, `handcrafted-${ver}`);
      assert.throws(
        () => execFileSync("python3", ["-c", pyHarness, assetsDir, ver], { encoding: "utf8", stdio: "pipe" }),
        `recover workflow Python check must refuse ${ver}`,
      );
    }

    const bashRegexLine = recover
      .split("\n")
      .map((line) => line.trim())
      .find((line) => line.startsWith("LEGACY_BRIDGE_VERSION_RE="));
    assert.ok(bashRegexLine, "recover workflow must define bash LEGACY_BRIDGE_VERSION_RE");
    for (const accepted of ["1.5.2", "1.6.0", "1.6.0-0", "1.6.0-rc.1+build.2"]) {
      execFileSync(
        "bash",
        ["-c", `${bashRegexLine}\n[[ "$1" =~ $LEGACY_BRIDGE_VERSION_RE ]]`, "bash", accepted],
        { encoding: "utf8", stdio: "pipe" },
      );
    }
    for (const rejected of ["1.7.0", "1.4.1", "1.6.00", "1.6.0-rc..1", "1.6.0-."]) {
      assert.throws(
        () => execFileSync(
          "bash",
          ["-c", `${bashRegexLine}\n[[ "$1" =~ $LEGACY_BRIDGE_VERSION_RE ]]`, "bash", rejected],
          { encoding: "utf8", stdio: "pipe" },
        ),
        `recover workflow bash regex must reject ${rejected}`,
      );
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
