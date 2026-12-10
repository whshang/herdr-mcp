#!/usr/bin/env node
import { createHash } from "node:crypto";
import { readFile, stat, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";
import {
  LEGACY_BRIDGE_PROFILES,
  LEGACY_BRIDGE_QUALIFIED_PLATFORMS,
  PREVIOUS_FROZEN_RUNTIME_SCHEMA,
  legacyQualificationAssetName,
  parseCargoPackageVersion,
  parseRustStateSchema,
  releaseAssetName,
} from "./build-rust-release-manifest.mjs";

export const DEFAULT_LEGACY_BRIDGE_PROFILE = "stock-1.4.1-split-v1";
export const DEFAULT_LEGACY_BRIDGE_TARGET = "aarch64-apple-darwin";
export const LEGACY_BRIDGE_SOURCE_SHA256 = Object.freeze({
  "stock-1.4.1-split-v1": Object.freeze({
    // Official v1.4.1 aarch64-apple-darwin release asset SHA-256 (commit 6c194d8fcc7acc1e76a4cfccc45f560386ebbc03).
    "aarch64-apple-darwin": "da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c",
  }),
});

export function isLegacyBridgeTargetVersion(version) {
  return typeof version === "string" && /^1\.5\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/.test(version);
}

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
  const profileSpec = LEGACY_BRIDGE_PROFILES[profile];

  const cargo = await readFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), "utf8");
  const stateStore = await readFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), "utf8");
  const contract = JSON.parse(await readFile(join(root, "contracts", "runtime-exec-v6.json"), "utf8"));
  const version = parseCargoPackageVersion(cargo);
  if (expectedVersion && expectedVersion !== version) {
    throw new Error(`expected version ${expectedVersion} does not match Cargo version ${version}`);
  }
  const stateSchema = parseRustStateSchema(stateStore);
  if (!/^sha256:[a-f0-9]{64}$/.test(String(contract.contract_hash || ""))) {
    throw new Error("invalid runtime contract hash");
  }

  const previousStateSchema = await resolvePreviousStateSchema(root, contract);
  if (stateSchema !== previousStateSchema) {
    throw new Error("legacy bridge qualification refuses state schema migrations");
  }

  const resolvedSourceSha256 = sourceSha256 ?? LEGACY_BRIDGE_SOURCE_SHA256[profile]?.[target];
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
    state_schema: stateSchema,
    control_hash: contract.contract_hash,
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

async function main() {
  const args = process.argv.slice(2);
  const value = (name) => {
    const i = args.indexOf(name);
    return i >= 0 ? args[i + 1] : "";
  };
  const root = value("--root") || process.cwd();
  const assetsDir = value("--assets-dir");
  const output = value("--output");
  const target = value("--target") || DEFAULT_LEGACY_BRIDGE_TARGET;
  const profile = value("--profile") || DEFAULT_LEGACY_BRIDGE_PROFILE;
  const sourceSha256 = value("--source-sha256") || undefined;
  const expectedVersion = value("--version") || undefined;
  const if15 = args.includes("--if-1.5");

  if (!assetsDir) throw new Error("--assets-dir is required");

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

  const result = await buildLegacyPairQualification({
    root,
    assetsDir,
    target,
    profile,
    sourceSha256,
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
