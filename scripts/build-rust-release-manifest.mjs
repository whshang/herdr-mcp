#!/usr/bin/env node
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { readFile, readdir, stat, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";

const targetContractPath = fileURLToPath(new URL("../.github/rust-release-targets.json", import.meta.url));
const targetContract = JSON.parse(readFileSync(targetContractPath, "utf8"));
if (targetContract.schema_version !== 1 || !Array.isArray(targetContract.targets) || targetContract.targets.length === 0) {
  throw new Error("invalid Rust release target contract");
}
if (targetContract.targets.some((entry) => !entry || typeof entry.runner !== "string" || !entry.runner || typeof entry.target !== "string" || !entry.target)) {
  throw new Error("invalid Rust release target entry");
}
const targetNames = targetContract.targets.map((entry) => entry.target);
if (new Set(targetNames).size !== targetNames.length) throw new Error("duplicate Rust release target");
export const RUST_RELEASE_MATRIX = Object.freeze(targetContract.targets.map((entry) => Object.freeze({ ...entry })));
export const RUST_RELEASE_TARGETS = Object.freeze(RUST_RELEASE_MATRIX.map((entry) => entry.target));

export const RUST_RELEASE_PROVENANCE = Object.freeze({
  predicateType: "https://slsa.dev/provenance/v1",
  attestation: "github-artifact-attestation",
  bundleMediaType: "application/vnd.dev.sigstore.bundle.v0.3+json",
  workflow: ".github/workflows/rust-release.yml",
  workflowName: "Rust Release",
  issuer: "https://token.actions.githubusercontent.com",
  runnerEnvironment: "github-hosted",
});

const previousContractPath = fileURLToPath(new URL("../contracts/runtime-exec-v5.json", import.meta.url));
const previousContract = JSON.parse(readFileSync(previousContractPath, "utf8"));
if (!Number.isSafeInteger(previousContract.state_schema) || previousContract.state_schema <= 0) {
  throw new Error("invalid previous frozen runtime state schema");
}
export const PREVIOUS_FROZEN_RUNTIME_SCHEMA = previousContract.state_schema;

export function parseCargoPackageVersion(text) {
  const packageBlock = String(text).match(/\[package\]([\s\S]*?)(?:\n\[|$)/)?.[1] || "";
  const version = packageBlock.match(/^version\s*=\s*"([^"]+)"\s*$/m)?.[1];
  if (!version) throw new Error("cannot read herdr-mcp package version");
  return version;
}

export function parseRustStateSchema(text) {
  const version = String(text).match(/pub const SCHEMA_VERSION:\s*i64\s*=\s*(\d+)\s*;/)?.[1];
  if (!version) throw new Error("cannot read Rust state schema version");
  const parsed = Number(version);
  if (!Number.isSafeInteger(parsed) || parsed <= 0) throw new Error("invalid Rust state schema version");
  return parsed;
}

export const LEGACY_QUALIFICATION_MAX_BYTES = 128 * 1024;
export const LEGACY_BRIDGE_QUALIFIED_PLATFORMS = Object.freeze(["aarch64-apple-darwin"]);
export const LEGACY_BRIDGE_PROFILES = Object.freeze({
  "stock-1.4.1-split-v1": Object.freeze({
    sourceCommit: "6c194d8fcc7acc1e76a4cfccc45f560386ebbc03",
    data: "bidirectional-same-store-no-rewind",
    auth: "existing-broker-identity-no-prompt",
    layout: "split-candidate-no-host-migration",
    link: "preserve-existing-owner-and-credentials",
  }),
});
// Mirrors the Rust `updater::legacy_pair::Qualification` struct: every field is a JSON string
// except the i64 `state_schema`. The exact JSON type is checked before any whitelist, format
// or equality check, because the Rust deserializer refuses anything else.
const LEGACY_QUALIFICATION_FIELD_TYPES = Object.freeze({
  profile: "string",
  platform: "string",
  source_sha256: "string",
  target_sha256: "string",
  state_schema: "integer",
  control_hash: "string",
  data: "string",
  auth: "string",
  layout: "string",
  link: "string",
});
const LEGACY_QUALIFICATION_KEYS = Object.freeze(Object.keys(LEGACY_QUALIFICATION_FIELD_TYPES));

function hasExactJsonType(value, expected) {
  if (expected === "integer") return typeof value === "number" && Number.isInteger(value);
  return typeof value === expected;
}

export function releaseAssetName(version, target) {
  if (!RUST_RELEASE_TARGETS.includes(target)) throw new Error(`unsupported Rust release target: ${target}`);
  const suffix = target.includes("windows") ? ".exe" : "";
  return `herdr-mcp-${version}-${target}${suffix}`;
}

export function legacyQualificationAssetName(version, target) {
  if (!RUST_RELEASE_TARGETS.includes(target)) throw new Error(`unsupported Rust release target: ${target}`);
  return `legacy-pair-qualification-${version}-${target}.json`;
}

export function edgeReleaseAssetName(version) {
  return `herdr-edge-${version}.mjs`;
}

async function sha256File(path) {
  const bytes = await readFile(path);
  return createHash("sha256").update(bytes).digest("hex");
}

export async function buildRustReleaseManifest({
  root,
  assetsDir,
  repo,
  tag,
  repositoryId,
  sourceCommit,
  sourceRef,
  workflowName = RUST_RELEASE_PROVENANCE.workflowName,
}) {
  if (!repo || !/^[^/]+\/[^/]+$/.test(repo)) throw new Error("repo must be owner/name");
  if (!tag) throw new Error("tag is required");
  const numericRepositoryId = Number(repositoryId);
  if (!Number.isSafeInteger(numericRepositoryId) || numericRepositoryId <= 0) {
    throw new Error("repository id must be a positive integer");
  }
  if (!/^[a-f0-9]{40}$/.test(String(sourceCommit || ""))) {
    throw new Error("source commit must be a lowercase 40-character git SHA");
  }
  if (!/^refs\/(?:heads|tags)\/[A-Za-z0-9._\/-]+$/.test(String(sourceRef || ""))) {
    throw new Error("source ref must be a normalized branch or tag ref");
  }
  if (sourceRef.startsWith("refs/tags/") && sourceRef !== `refs/tags/${tag}`) {
    throw new Error("source tag ref must match release tag");
  }
  if (workflowName !== RUST_RELEASE_PROVENANCE.workflowName) {
    throw new Error(`workflow name must be ${RUST_RELEASE_PROVENANCE.workflowName}`);
  }
  const cargo = await readFile(join(root, "crates", "herdr-mcp", "Cargo.toml"), "utf8");
  const stateStore = await readFile(join(root, "crates", "herdr-mcp", "src", "state_store.rs"), "utf8");
  const contract = JSON.parse(await readFile(join(root, "contracts", "runtime-exec-v6.json"), "utf8"));
  const version = parseCargoPackageVersion(cargo);
  const stateSchema = parseRustStateSchema(stateStore);
  let contractMigration;
  let previousStateSchema = PREVIOUS_FROZEN_RUNTIME_SCHEMA;
  if (contract.contract_epoch > 2) {
    const previousPath = join(root, "contracts", `runtime-exec-v${contract.contract_epoch - 1}.json`);
    try {
      const previous = JSON.parse(await readFile(previousPath, "utf8"));
      const resolvedPreviousSchema = previous.state_schema ?? PREVIOUS_FROZEN_RUNTIME_SCHEMA;
      if (previous.contract_epoch !== contract.contract_epoch - 1
        || !/^sha256:[a-f0-9]{64}$/.test(previous.contract_hash)
        || !Number.isSafeInteger(previous.tool_count) || previous.tool_count <= 0
        || !Number.isSafeInteger(resolvedPreviousSchema) || resolvedPreviousSchema <= 0) {
        throw new Error("invalid previous frozen runtime contract");
      }
      previousStateSchema = resolvedPreviousSchema;
      if (stateSchema !== previousStateSchema
        && stateSchema !== previousStateSchema + 1) {
        throw new Error(
          `previous frozen runtime requires state schema ${previousStateSchema} or ${previousStateSchema + 1}`,
        );
      }
      contractMigration = {
        from: { epoch: previous.contract_epoch, hash: previous.contract_hash, tool_count: previous.tool_count },
        state_schema_from: previousStateSchema,
      };
    } catch (error) {
      if (error.code !== "ENOENT") throw error;
    }
  }
  const tagVersion = tag.startsWith("v") ? tag.slice(1) : tag;
  if (tagVersion !== version) throw new Error(`tag ${tag} does not match Cargo version ${version}`);

  const names = new Set(await readdir(assetsDir));
  const assets = [];
  for (const target of RUST_RELEASE_TARGETS) {
    const name = releaseAssetName(version, target);
    if (!names.has(name)) throw new Error(`missing Rust release asset: ${name}`);
    const path = join(assetsDir, name);
    const info = await stat(path);
    if (!info.isFile() || info.size <= 0) throw new Error(`invalid Rust release asset: ${name}`);
    assets.push({
      target,
      name,
      size: info.size,
      sha256: await sha256File(path),
      url: `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(name)}`,
    });
  }

  const edgeName = edgeReleaseAssetName(version);
  if (!names.has(edgeName)) throw new Error(`missing Edge release asset: ${edgeName}`);
  const edgePath = join(assetsDir, edgeName);
  const edgeInfo = await stat(edgePath);
  if (!edgeInfo.isFile() || edgeInfo.size <= 0 || edgeInfo.size > 64 * 1024 * 1024) {
    throw new Error(`invalid Edge release asset: ${edgeName}`);
  }
  const edge = {
    name: edgeName,
    size: edgeInfo.size,
    sha256: await sha256File(edgePath),
    url: `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(edgeName)}`,
  };

  const stateSchemaMigration = stateSchema === previousStateSchema + 1
    ? {
      from: previousStateSchema,
      to: previousStateSchema + 1,
      reversible: false,
    }
    : undefined;

  const qualificationFiles = [...names]
    .filter((name) => /^legacy-pair-qualification-.*\.json$/.test(name))
    .sort();
  const legacyCompatiblePairs = [];
  if (qualificationFiles.length > 0 && stateSchemaMigration) {
    throw new Error("legacy bridge qualification refuses state schema migrations");
  }
  const assetsByTarget = new Map(assets.map((asset) => [asset.target, asset]));
  for (const fileName of qualificationFiles) {
    const target = LEGACY_BRIDGE_QUALIFIED_PLATFORMS.find(
      (candidate) => legacyQualificationAssetName(version, candidate) === fileName,
    );
    if (!target) {
      throw new Error(`unqualified or mismatched legacy qualification asset: ${fileName}`);
    }
    const targetAsset = assetsByTarget.get(target);
    if (!targetAsset) {
      throw new Error(`missing target release asset for legacy qualification: ${target}`);
    }
    const qualPath = join(assetsDir, fileName);
    const qualInfo = await stat(qualPath);
    if (!qualInfo.isFile() || qualInfo.size <= 0 || qualInfo.size > LEGACY_QUALIFICATION_MAX_BYTES) {
      throw new Error(`invalid legacy qualification asset size: ${fileName}`);
    }
    const qualBytes = await readFile(qualPath);
    const qualSha256 = createHash("sha256").update(qualBytes).digest("hex");
    let parsed;
    const rawNumberSources = new Map();
    try {
      parsed = JSON.parse(qualBytes.toString("utf8"), (key, value, context) => {
        if (typeof value === "number" && typeof context?.source === "string") {
          rawNumberSources.set(key, context.source);
        }
        return value;
      });
    } catch (error) {
      throw new Error(`invalid legacy qualification JSON (${fileName}): ${error.message}`);
    }
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error(`legacy qualification must be a JSON object: ${fileName}`);
    }
    const keys = Object.keys(parsed);
    if (
      keys.length !== LEGACY_QUALIFICATION_KEYS.length
      || LEGACY_QUALIFICATION_KEYS.some((key) => !Object.hasOwn(parsed, key))
    ) {
      throw new Error(`legacy qualification has missing or unexpected fields: ${fileName}`);
    }
    for (const key of LEGACY_QUALIFICATION_KEYS) {
      const expected = LEGACY_QUALIFICATION_FIELD_TYPES[key];
      const rawNumber = rawNumberSources.get(key);
      // Rust `i64` refuses float literals such as 16.0 that JSON.parse folds into 16.
      const integerLiteral = typeof rawNumber !== "string" || rawNumber === String(parsed[key]);
      if (!hasExactJsonType(parsed[key], expected) || (expected === "integer" && !integerLiteral)) {
        throw new Error(`legacy qualification ${key} must be a JSON ${expected}: ${fileName}`);
      }
    }
    if (!Object.hasOwn(LEGACY_BRIDGE_PROFILES, parsed.profile)) {
      throw new Error(`unsupported legacy qualification profile: ${parsed.profile}`);
    }
    const profile = LEGACY_BRIDGE_PROFILES[parsed.profile];
    if (parsed.platform !== target) {
      throw new Error(`legacy qualification platform mismatch: ${parsed.platform} !== ${target}`);
    }
    if (!/^[a-f0-9]{64}$/.test(parsed.source_sha256)) {
      throw new Error(`invalid legacy qualification source_sha256: ${fileName}`);
    }
    if (parsed.target_sha256 !== targetAsset.sha256 || parsed.source_sha256 === parsed.target_sha256) {
      throw new Error(`legacy qualification target_sha256 mismatch: ${fileName}`);
    }
    if (parsed.state_schema !== stateSchema) {
      throw new Error(`legacy qualification state_schema mismatch: ${fileName}`);
    }
    if (!/^sha256:[a-f0-9]{64}$/.test(parsed.control_hash) || parsed.control_hash !== contract.contract_hash) {
      throw new Error(`legacy qualification control_hash mismatch: ${fileName}`);
    }
    if (
      parsed.data !== profile.data
      || parsed.auth !== profile.auth
      || parsed.layout !== profile.layout
      || parsed.link !== profile.link
    ) {
      throw new Error(`legacy qualification contract constraints mismatch: ${fileName}`);
    }
    legacyCompatiblePairs.push({
      platform: target,
      source_commit: profile.sourceCommit,
      source_sha256: parsed.source_sha256,
      target_sha256: parsed.target_sha256,
      qualification_asset: fileName,
      qualification_sha256: qualSha256,
    });
  }

  return {
    schema_version: 2,
    product: "herdr-mcp",
    version,
    tag,
    state_schema: stateSchema,
    ...(stateSchemaMigration ? { state_schema_migration: stateSchemaMigration } : {}),
    release_identity: {
      tag,
      source_commit: sourceCommit,
      source_ref: sourceRef,
    },
    repository_identity: {
      repository: repo,
      repository_id: numericRepositoryId,
    },
    provenance: {
      predicate_type: RUST_RELEASE_PROVENANCE.predicateType,
      attestation: RUST_RELEASE_PROVENANCE.attestation,
      bundle_media_type: RUST_RELEASE_PROVENANCE.bundleMediaType,
      workflow: RUST_RELEASE_PROVENANCE.workflow,
      workflow_name: workflowName,
      issuer: RUST_RELEASE_PROVENANCE.issuer,
      runner_environment: RUST_RELEASE_PROVENANCE.runnerEnvironment,
    },
    contract: {
      epoch: contract.contract_epoch,
      hash: contract.contract_hash,
      tool_count: contract.tool_count,
    },
    ...(contractMigration ? { contract_migration: contractMigration } : {}),
    ...(legacyCompatiblePairs.length > 0 ? { legacy_compatible_pairs: legacyCompatiblePairs } : {}),
    edge,
    assets,
  };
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
  const repo = value("--repo") || process.env.GITHUB_REPOSITORY || "";
  const tag = value("--tag") || process.env.GITHUB_REF_NAME || "";
  const repositoryId = value("--repository-id") || process.env.GITHUB_REPOSITORY_ID || "";
  const sourceCommit = value("--source-commit") || process.env.GITHUB_SHA || "";
  const sourceRef = value("--source-ref") || process.env.GITHUB_REF || "";
  const workflowName = value("--workflow-name") || process.env.GITHUB_WORKFLOW || RUST_RELEASE_PROVENANCE.workflowName;
  if (!assetsDir || !output) throw new Error("--assets-dir and --output are required");
  const manifest = await buildRustReleaseManifest({
    root,
    assetsDir,
    repo,
    tag,
    repositoryId,
    sourceCommit,
    sourceRef,
    workflowName,
  });
  await writeFile(output, `${JSON.stringify(manifest, null, 2)}\n`, { mode: 0o600 });
  process.stdout.write(`${basename(output)} ${manifest.version} ${manifest.assets.length} assets\n`);
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  main().catch((error) => {
    console.error(error?.message || String(error));
    process.exitCode = 1;
  });
}
