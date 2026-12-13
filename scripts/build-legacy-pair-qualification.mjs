#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFile, readdir, stat, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  LEGACY_BRIDGE_PROFILES,
  LEGACY_BRIDGE_QUALIFIED_PLATFORMS,
  LEGACY_QUALIFICATION_MAX_BYTES,
  PREVIOUS_FROZEN_RUNTIME_SCHEMA,
  isLegacyBridgeTargetVersion,
  legacyQualificationAssetName,
  parseCargoPackageVersion,
  parseRuntimeContractDescriptor,
  parseRustStateSchema,
  releaseAssetName,
} from "./build-rust-release-manifest.mjs";

export const DEFAULT_LEGACY_BRIDGE_PROFILE = "stock-1.4.1-split-v1";
export const DEFAULT_LEGACY_BRIDGE_TARGET = "aarch64-apple-darwin";
export const LEGACY_BRIDGE_SOURCE_SHA256 = Object.freeze({
  [DEFAULT_LEGACY_BRIDGE_PROFILE]: LEGACY_BRIDGE_PROFILES[DEFAULT_LEGACY_BRIDGE_PROFILE].sourceSha256ByPlatform,
});

export { isLegacyBridgeTargetVersion };

async function resolvePreviousStateSchema(root, contract) {
  let previousStateSchema = PREVIOUS_FROZEN_RUNTIME_SCHEMA;
  if (contract.contract_epoch > 2) {
    const previousPath = join(root, "contracts", `runtime-exec-v${contract.contract_epoch - 1}.json`);
    try {
      const previous = JSON.parse(await readFile(previousPath, "utf8"));
      const resolvedPreviousSchema = previous.state_schema ?? PREVIOUS_FROZEN_RUNTIME_SCHEMA;
      if (
        previous.contract_epoch !== contract.contract_epoch - 1
        || !/^sha256:[a-f0-9]{64}$/.test(previous.contract_hash)
        || !Number.isSafeInteger(previous.tool_count)
        || previous.tool_count <= 0
        || !Number.isSafeInteger(resolvedPreviousSchema)
        || resolvedPreviousSchema <= 0
      ) {
        throw new Error("invalid previous frozen runtime contract");
      }
      previousStateSchema = resolvedPreviousSchema;
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
  }
  return previousStateSchema;
}

export async function buildLegacyPairQualification({
  root,
  assetsDir,
  target = DEFAULT_LEGACY_BRIDGE_TARGET,
  profile = DEFAULT_LEGACY_BRIDGE_PROFILE,
  sourceSha256,
  expectedVersion,
}) {
  if (!LEGACY_BRIDGE_QUALIFIED_PLATFORMS.includes(target)) {
    throw new Error(`unqualified legacy bridge target: ${target}`);
  }
  if (!Object.hasOwn(LEGACY_BRIDGE_PROFILES, profile)) {
    throw new Error(`unsupported legacy qualification profile: ${profile}`);
  }
  if (sourceSha256 !== undefined) {
    throw new Error("legacy qualification source_sha256 is pinned to the stock baseline and cannot be overridden");
  }
  const profileSpec = LEGACY_BRIDGE_PROFILES[profile];

  const cargo = await readFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), "utf8");
  const stateStore = await readFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), "utf8");
  const contract = parseRuntimeContractDescriptor(await readFile(join(root, "contracts", "runtime-exec-v6.json"), "utf8"));
  const version = parseCargoPackageVersion(cargo);
  if (expectedVersion && expectedVersion !== version) {
    throw new Error(`expected version ${expectedVersion} does not match Cargo version ${version}`);
  }
  if (!isLegacyBridgeTargetVersion(version)) {
    throw new Error(`unqualified legacy bridge target version: ${version}`);
  }
  const stateSchema = parseRustStateSchema(stateStore);
  if (!/^sha256:[a-f0-9]{64}$/.test(String(contract.contract_hash || ""))) {
    throw new Error("invalid runtime contract hash");
  }
  if (
    contract.contract_epoch !== profileSpec.contract.epoch
    || contract.tool_count !== profileSpec.contract.tool_count
    || contract.contract_hash !== profileSpec.contract.hash
  ) {
    throw new Error("target runtime contract does not match pinned stock contract");
  }
  if (contract.state_schema !== undefined && contract.state_schema !== profileSpec.stateSchema) {
    throw new Error("target runtime contract state_schema does not match pinned stock state_schema");
  }

  const previousStateSchema = await resolvePreviousStateSchema(root, contract);
  if (stateSchema !== previousStateSchema) {
    throw new Error("legacy bridge qualification refuses state schema migrations");
  }
  if (stateSchema !== profileSpec.stateSchema) {
    throw new Error("target state_schema does not match pinned stock state_schema");
  }

  const resolvedSourceSha256 = profileSpec.sourceSha256ByPlatform?.[target];
  if (!/^[a-f0-9]{64}$/.test(String(resolvedSourceSha256 || ""))) {
    throw new Error(`invalid or missing legacy qualification source_sha256 for ${profile}/${target}`);
  }

  const assetName = releaseAssetName(version, target);
  const assetPath = join(assetsDir, assetName);
  const info = await stat(assetPath);
  if (!info.isFile() || info.size <= 0) {
    throw new Error(`invalid Rust release asset: ${assetName}`);
  }
  const targetBytes = await readFile(assetPath);
  const targetSha256 = createHash("sha256").update(targetBytes).digest("hex");
  if (targetSha256 === resolvedSourceSha256) {
    throw new Error("legacy qualification target_sha256 must differ from source_sha256");
  }

  const qualification = {
    profile,
    platform: target,
    source_sha256: resolvedSourceSha256,
    target_sha256: targetSha256,
    state_schema: profileSpec.stateSchema,
    control_hash: profileSpec.contract.hash,
    data: profileSpec.data,
    auth: profileSpec.auth,
    layout: profileSpec.layout,
    link: profileSpec.link,
  };
  const json = `${JSON.stringify(qualification, null, 2)}\n`;
  const sha256 = createHash("sha256").update(json, "utf8").digest("hex");
  const fileName = legacyQualificationAssetName(version, target);
  return { fileName, json, sha256, qualification };
}

// Source text cannot prove what Rust compiled: a cfg-gated or aliased `SCHEMA_VERSION` can differ
// between the test build the gate runs and the release build users install. The release binary is
// the authority, so on the qualified platform's own runner the build job runs it and refuses a
// release whose compiled identity differs from the source the generator reads and the pinned stock.
const COMPILED_IDENTITY_LINES = Object.freeze([
  /^herdr-mcp (\S+)$/,
  /^contract epoch (0|[1-9]\d*) \/ (0|[1-9]\d*) tools$/,
  /^state schema (-?(?:0|[1-9]\d*))$/,
  /^contract hash (\S+)$/,
]);

export async function verifyCompiledLegacyIdentity({
  root,
  versionOutput,
  profile = DEFAULT_LEGACY_BRIDGE_PROFILE,
}) {
  if (!Object.hasOwn(LEGACY_BRIDGE_PROFILES, profile)) {
    throw new Error(`unsupported legacy qualification profile: ${profile}`);
  }
  const profileSpec = LEGACY_BRIDGE_PROFILES[profile];
  const lines = String(versionOutput).split("\n").map((line) => line.trimEnd()).filter(Boolean);
  const matches = lines.map((line, index) => COMPILED_IDENTITY_LINES[index]?.exec(line));
  if (lines.length !== COMPILED_IDENTITY_LINES.length || matches.some((match) => !match)) {
    throw new Error("release binary --version output does not report a compiled identity");
  }
  const [[, version], [, epoch, toolCount], [, schema], [, hash]] = matches;
  const cargo = await readFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), "utf8");
  const stateStore = await readFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), "utf8");
  const sourceVersion = parseCargoPackageVersion(cargo);
  if (version !== sourceVersion) {
    throw new Error(`compiled version ${version} does not match Cargo version ${sourceVersion}`);
  }
  if (!isLegacyBridgeTargetVersion(version)) {
    throw new Error(`unqualified legacy bridge target version: ${version}`);
  }
  const stateSchema = Number(schema);
  const sourceSchema = parseRustStateSchema(stateStore);
  if (stateSchema !== sourceSchema || stateSchema !== profileSpec.stateSchema) {
    throw new Error(
      `compiled state schema ${stateSchema} does not match source ${sourceSchema} and pinned stock ${profileSpec.stateSchema}`,
    );
  }
  if (
    Number(epoch) !== profileSpec.contract.epoch
    || Number(toolCount) !== profileSpec.contract.tool_count
    || hash !== profileSpec.contract.hash
  ) {
    throw new Error("compiled runtime contract does not match pinned stock contract");
  }
  return { version, stateSchema };
}

export async function verifyLegacyPairBundle({
  assetsDir,
  manifestPath = join(assetsDir, "runtime-manifest.json"),
}) {
  const manifest = JSON.parse(await readFile(manifestPath, "utf8"));
  const dirEntries = await readdir(assetsDir);
  const actualQualFiles = dirEntries
    .filter((name) => /^legacy-pair-qualification-.*\.json$/.test(name))
    .sort();
  const pairs = manifest.legacy_compatible_pairs;
  if (pairs === undefined) {
    if (actualQualFiles.length > 0) {
      throw new Error("unexpected legacy qualification asset when legacy_compatible_pairs is absent");
    }
    return { checkedPairs: 0 };
  }
  if (!Array.isArray(pairs) || pairs.length === 0) {
    throw new Error("legacy_compatible_pairs must be a non-empty list when present");
  }
  if (!isLegacyBridgeTargetVersion(manifest.version)) {
    throw new Error(`legacy_compatible_pairs is forbidden for non-bridge version: ${manifest.version}`);
  }
  if (manifest.state_schema_migration != null) {
    throw new Error("legacy_compatible_pairs is forbidden when state_schema_migration is present");
  }
  const expectedQualFiles = pairs.map((pair) => pair.qualification_asset).sort();
  if (
    actualQualFiles.length !== expectedQualFiles.length
    || actualQualFiles.some((name, index) => name !== expectedQualFiles[index])
  ) {
    throw new Error("release bundle legacy qualification assets do not match manifest");
  }

  const assetsByTarget = new Map((manifest.assets ?? []).map((asset) => [asset.target, asset]));
  const seenPlatforms = new Set();
  for (const pair of pairs) {
    if (!LEGACY_BRIDGE_QUALIFIED_PLATFORMS.includes(pair.platform)) {
      throw new Error(`unqualified legacy bridge target: ${pair.platform}`);
    }
    if (seenPlatforms.has(pair.platform)) {
      throw new Error(`duplicate legacy bridge platform: ${pair.platform}`);
    }
    seenPlatforms.add(pair.platform);

    const expectedQualName = legacyQualificationAssetName(manifest.version, pair.platform);
    if (pair.qualification_asset !== expectedQualName) {
      throw new Error(`legacy qualification asset name mismatch: ${pair.qualification_asset}`);
    }
    const targetAsset = assetsByTarget.get(pair.platform);
    if (!targetAsset) {
      throw new Error(`missing target release asset for legacy qualification: ${pair.platform}`);
    }
    if (pair.target_sha256 !== targetAsset.sha256 || pair.source_sha256 === pair.target_sha256) {
      throw new Error(`legacy qualification target_sha256 mismatch: ${pair.qualification_asset}`);
    }

    const qualPath = join(assetsDir, pair.qualification_asset);
    const qualInfo = await stat(qualPath);
    if (!qualInfo.isFile() || qualInfo.size <= 0 || qualInfo.size > LEGACY_QUALIFICATION_MAX_BYTES) {
      throw new Error(`invalid legacy qualification asset size: ${pair.qualification_asset}`);
    }
    const qualBytes = await readFile(qualPath);
    const qualSha256 = createHash("sha256").update(qualBytes).digest("hex");
    if (qualSha256 !== pair.qualification_sha256) {
      throw new Error(`legacy qualification_sha256 mismatch: ${pair.qualification_asset}`);
    }
    const qualObj = JSON.parse(qualBytes.toString("utf8"));
    if (!Object.hasOwn(LEGACY_BRIDGE_PROFILES, qualObj.profile)) {
      throw new Error(`unsupported legacy qualification profile: ${qualObj.profile}`);
    }
    const profileSpec = LEGACY_BRIDGE_PROFILES[qualObj.profile];
    const pinnedSourceSha256 = profileSpec.sourceSha256ByPlatform?.[pair.platform];
    if (pair.source_commit !== profileSpec.sourceCommit) {
      throw new Error(`legacy qualification source_commit mismatch: ${pair.qualification_asset}`);
    }
    if (
      pair.source_sha256 !== pinnedSourceSha256
      || qualObj.source_sha256 !== pair.source_sha256
      || qualObj.platform !== pair.platform
      || qualObj.target_sha256 !== pair.target_sha256
      || qualObj.state_schema !== profileSpec.stateSchema
      || manifest.state_schema !== profileSpec.stateSchema
      || qualObj.control_hash !== profileSpec.contract.hash
      || manifest.contract?.epoch !== profileSpec.contract.epoch
      || manifest.contract?.tool_count !== profileSpec.contract.tool_count
      || manifest.contract?.hash !== profileSpec.contract.hash
    ) {
      throw new Error(`legacy qualification content mismatch: ${pair.qualification_asset}`);
    }

    const targetPath = join(assetsDir, targetAsset.name);
    const targetInfo = await stat(targetPath);
    if (!targetInfo.isFile() || targetInfo.size <= 0 || targetInfo.size !== targetAsset.size) {
      throw new Error(`target binary size mismatch: ${targetAsset.name}`);
    }
    const targetBytes = await readFile(targetPath);
    const actualTargetSha256 = createHash("sha256").update(targetBytes).digest("hex");
    if (actualTargetSha256 !== pair.target_sha256) {
      throw new Error(`target binary sha256 mismatch: ${targetAsset.name}`);
    }
  }
  return { checkedPairs: pairs.length };
}

function parseCliArgs(argv) {
  const booleanFlags = new Set(["--if-1.5", "--verify-bundle"]);
  const valueFlags = new Set([
    "--root",
    "--assets-dir",
    "--output",
    "--target",
    "--profile",
    "--version",
    "--manifest",
    "--check-binary",
  ]);
  const options = new Map();
  const flags = new Set();
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (booleanFlags.has(arg)) {
      flags.add(arg);
      continue;
    }
    if (valueFlags.has(arg)) {
      const val = argv[i + 1];
      if (!val || val.startsWith("--")) {
        throw new Error(`missing value for CLI flag: ${arg}`);
      }
      options.set(arg, val);
      i += 1;
      continue;
    }
    throw new Error(`unsupported CLI argument: ${arg}`);
  }
  return { options, flags };
}

async function main() {
  const { options, flags } = parseCliArgs(process.argv.slice(2));
  const root = options.get("--root") || process.cwd();
  const assetsDir = options.get("--assets-dir") || "";
  const output = options.get("--output") || "";
  const target = options.get("--target") || DEFAULT_LEGACY_BRIDGE_TARGET;
  const profile = options.get("--profile") || DEFAULT_LEGACY_BRIDGE_PROFILE;
  const expectedVersion = options.get("--version") || undefined;
  const manifestPath = options.get("--manifest") || undefined;
  const if15 = flags.has("--if-1.5");
  const verifyBundle = flags.has("--verify-bundle");
  const checkBinary = options.get("--check-binary") || "";

  if (verifyBundle) {
    if (!assetsDir) throw new Error("--assets-dir is required");
    const verified = await verifyLegacyPairBundle({ assetsDir, manifestPath });
    process.stdout.write(`verified ${verified.checkedPairs} legacy pair(s)\n`);
    return;
  }

  if (if15) {
    const cargo = await readFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), "utf8");
    const version = parseCargoPackageVersion(cargo);
    if (expectedVersion && expectedVersion !== version) {
      throw new Error(`expected version ${expectedVersion} does not match Cargo version ${version}`);
    }
    if (!isLegacyBridgeTargetVersion(version)) {
      process.stdout.write(`skipped legacy-pair-qualification for version ${version}\n`);
      return;
    }
  }

  if (checkBinary) {
    if (!LEGACY_BRIDGE_QUALIFIED_PLATFORMS.includes(target)) {
      throw new Error(`unqualified legacy bridge target: ${target}`);
    }
    const versionOutput = execFileSync(checkBinary, ["--version"], { encoding: "utf8", timeout: 30_000 });
    const compiled = await verifyCompiledLegacyIdentity({ root, versionOutput, profile });
    process.stdout.write(`compiled identity ${compiled.version} state schema ${compiled.stateSchema} matches pinned stock\n`);
    return;
  }

  if (!assetsDir) throw new Error("--assets-dir is required");

  const result = await buildLegacyPairQualification({
    root,
    assetsDir,
    target,
    profile,
    expectedVersion,
  });
  const outPath = output || join(assetsDir, result.fileName);
  await writeFile(outPath, result.json, { mode: 0o600 });
  process.stdout.write(`${basename(outPath)} ${result.sha256}\n`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  main().catch((error) => {
    console.error(error?.message || String(error));
    process.exitCode = 1;
  });
}
