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

const previousContractPath = fileURLToPath(new URL("../contracts/runtime-exec-v6.json", import.meta.url));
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

const LEGACY_BRIDGE_TARGET_VERSION_RE =
  /^1\.[56]\.(?:0|[1-9][0-9]*)(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;

export function isLegacyBridgeTargetVersion(version) {
  return typeof version === "string" && LEGACY_BRIDGE_TARGET_VERSION_RE.test(version);
}

// Rust compiles exactly one `SCHEMA_VERSION`. A second `i64` spelling (for example a commented-out
// declaration) could mask the compiled value, so the source must contain exactly one, at the start
// of a line, and that one is read. Text cannot see every cfg-gated or aliased declaration, so the
// release build also checks the value the binary actually compiled (verifyCompiledLegacyIdentity).
export function parseRustStateSchema(text) {
  const source = String(text);
  const declarations = source.match(/SCHEMA_VERSION\s*:\s*i64\s*=/g) || [];
  if (declarations.length !== 1) {
    throw new Error(`Rust state schema version must be declared exactly once, found ${declarations.length}`);
  }
  const version = source.match(/^pub const SCHEMA_VERSION:\s*i64\s*=\s*(\d+)\s*;/m)?.[1];
  if (!version) throw new Error("cannot read Rust state schema version");
  const parsed = Number(version);
  if (!Number.isSafeInteger(parsed) || parsed <= 0) throw new Error("invalid Rust state schema version");
  return parsed;
}

// Rust reads the runtime descriptor's numeric identity with `serde_json::Value::as_u64`, which
// refuses `18.0`, `1.8e1`, `-0` and strings that `JSON.parse` would fold or accept. The raw literal
// is therefore checked for every numeric identity member present in the descriptor.
const RUNTIME_DESCRIPTOR_U64_KEYS = Object.freeze(["contract_epoch", "tool_count", "state_schema"]);
const RUST_U64_MAX = 2n ** 64n - 1n;

export function parseRuntimeContractDescriptor(text) {
  const literals = scanStrictJsonText(text);
  const descriptor = JSON.parse(String(text));
  for (const key of RUNTIME_DESCRIPTOR_U64_KEYS) {
    if (!Object.hasOwn(descriptor, key)) continue;
    const literal = literals.get(key);
    if (typeof literal !== "string" || !/^(?:0|[1-9]\d*)$/.test(literal) || BigInt(literal) > RUST_U64_MAX) {
      throw new Error(`runtime contract ${key} must be a plain unsigned integer literal`);
    }
  }
  return descriptor;
}

export const LEGACY_QUALIFICATION_MAX_BYTES = 128 * 1024;
export const LEGACY_BRIDGE_QUALIFIED_PLATFORMS = Object.freeze(["aarch64-apple-darwin"]);
export const LEGACY_BRIDGE_PROFILES = Object.freeze({
  "stock-1.4.1-split-v1": Object.freeze({
    // Pinned stock v1.4.1 baseline (commit 6c194d8fcc7acc1e76a4cfccc45f560386ebbc03).
    sourceCommit: "6c194d8fcc7acc1e76a4cfccc45f560386ebbc03",
    sourceSha256ByPlatform: Object.freeze({
      "aarch64-apple-darwin": "da3fb5017a0fd69b83838b36bc0a784add7932d1445d2d924f98c217132a198c",
    }),
    stateSchema: 16,
    contract: Object.freeze({
      epoch: 6,
      hash: "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e",
      tool_count: 18,
    }),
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

const RUST_I64_MIN = -(2n ** 63n);
const RUST_I64_MAX = 2n ** 63n - 1n;

// Rust `i64` accepts only a plain, in-range integer literal. `JSON.parse` additionally accepts
// `16.0`, `1.6e1`, `-0`, `007` and values beyond the `i64` range and folds the first three into the
// integer 16, so the folded number cannot prove the literal was acceptable. The literal itself is
// therefore checked, from the raw text, on every Node version.
function isRustI64Literal(literal) {
  if (typeof literal !== "string" || !/^(?:0|-?[1-9]\d*)$/.test(literal)) return false;
  const value = BigInt(literal);
  return value >= RUST_I64_MIN && value <= RUST_I64_MAX;
}

// `JSON.parse` folds a duplicated member into its last value, so a reviver or `Object.keys` can no
// longer see the first occurrence. Rust `serde` refuses the whole document instead (`duplicate
// field`), and the release digest covers the raw bytes. The generator therefore walks the raw text
// itself and refuses any duplicated member at any object level before the document is folded.
// The same walk reports the raw spelling of every top-level numeric member. A reviver used to
// report it, but `context.source` only exists from Node 21, so on older Node the literal was
// silently unverifiable; reading the text keeps the result identical on every Node version.
const STRICT_JSON_MAX_DEPTH = 64;
const JSON_WHITESPACE = new Set(["\u0009", "\u000a", "\u000d", "\u0020"]);

function scanStrictJsonText(text) {
  const source = String(text);
  const numberLiterals = new Map();
  let rootMemberKey;
  let index = 0;
  const fail = (message, at = index) => {
    throw new Error(`${message} at offset ${at}`);
  };
  const skipWhitespace = () => {
    while (index < source.length && JSON_WHITESPACE.has(source[index])) index += 1;
  };
  // Returns the decoded member name exactly as `serde`/`JSON.parse` would see it, so an escaped
  // spelling such as "\u0070rofile" is recognised as the same key as "profile".
  const readString = () => {
    const start = index;
    index += 1;
    while (index < source.length) {
      const character = source[index];
      if (character === "\\") {
        index += 2;
        continue;
      }
      if (character === '"') {
        index += 1;
        try {
          return JSON.parse(source.slice(start, index));
        } catch (error) {
          fail(error.message, start);
        }
      }
      if (character.charCodeAt(0) < 0x20) fail("unescaped control character in string");
      index += 1;
    }
    return fail("unterminated string", start);
  };
  const readScalar = (depth) => {
    const match = source.slice(index).match(/^(?:-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?|true|false|null)/);
    if (!match) fail(`unexpected character ${JSON.stringify(source[index] ?? "<end of input>")}`);
    const literal = match[0];
    index += literal.length;
    // A top-level member's value sits one level below the root object; keep the exact spelling so
    // the caller can refuse a literal that Rust `i64` would not accept.
    if (depth === 1 && rootMemberKey !== undefined && /^-?\d/.test(literal)) {
      numberLiterals.set(rootMemberKey, literal);
    }
  };
  const parseValue = (depth) => {
    if (depth > STRICT_JSON_MAX_DEPTH) fail(`nesting deeper than ${STRICT_JSON_MAX_DEPTH} levels`);
    skipWhitespace();
    const character = source[index];
    if (character === "{") return parseObject(depth);
    if (character === "[") return parseArray(depth);
    if (character === '"') {
      readString();
      return undefined;
    }
    readScalar(depth);
    return undefined;
  };
  const parseArray = (depth) => {
    index += 1;
    skipWhitespace();
    if (source[index] === "]") {
      index += 1;
      return undefined;
    }
    for (;;) {
      parseValue(depth + 1);
      skipWhitespace();
      if (source[index] === ",") {
        index += 1;
        continue;
      }
      if (source[index] === "]") {
        index += 1;
        return undefined;
      }
      return fail("expected ',' or ']'");
    }
  };
  const parseObject = (depth) => {
    index += 1;
    const members = new Set();
    skipWhitespace();
    if (source[index] === "}") {
      index += 1;
      return undefined;
    }
    for (;;) {
      skipWhitespace();
      const keyOffset = index;
      if (source[index] !== '"') fail("expected a quoted object key");
      const key = readString();
      if (members.has(key)) fail(`duplicate object key ${JSON.stringify(key)}`, keyOffset);
      members.add(key);
      skipWhitespace();
      if (source[index] !== ":") fail("expected ':' after object key");
      index += 1;
      if (depth === 0) rootMemberKey = key;
      parseValue(depth + 1);
      skipWhitespace();
      if (source[index] === ",") {
        index += 1;
        continue;
      }
      if (source[index] === "}") {
        index += 1;
        return undefined;
      }
      return fail("expected ',' or '}'");
    }
  };
  parseValue(0);
  skipWhitespace();
  if (index !== source.length) fail("unexpected trailing content");
  return numberLiterals;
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
  const contract = parseRuntimeContractDescriptor(await readFile(join(root, "contracts", "runtime-exec-v7.json"), "utf8"));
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
  if (qualificationFiles.length > 0 && !isLegacyBridgeTargetVersion(version)) {
    throw new Error(`legacy bridge qualification refuses non-bridge version: ${version}`);
  }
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
    let rawNumberLiterals;
    const qualText = qualBytes.toString("utf8");
    try {
      rawNumberLiterals = scanStrictJsonText(qualText);
      parsed = JSON.parse(qualText);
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
      // Rust `i64` refuses `16.0` (and `1.6e1`, `-0`, out-of-range literals) that `JSON.parse`
      // folds into 16, so the raw literal is checked instead of the folded number.
      if (!hasExactJsonType(parsed[key], expected)
        || (expected === "integer" && !isRustI64Literal(rawNumberLiterals.get(key)))) {
        throw new Error(`legacy qualification ${key} must be a JSON ${expected}: ${fileName}`);
      }
    }
    if (!Object.hasOwn(LEGACY_BRIDGE_PROFILES, parsed.profile)) {
      throw new Error(`unsupported legacy qualification profile: ${parsed.profile}`);
    }
    const profile = LEGACY_BRIDGE_PROFILES[parsed.profile];
    const pinnedSourceSha256 = profile.sourceSha256ByPlatform?.[target];
    if (!pinnedSourceSha256) {
      throw new Error(`unqualified legacy qualification source baseline for ${parsed.profile}/${target}`);
    }
    if (parsed.platform !== target) {
      throw new Error(`legacy qualification platform mismatch: ${parsed.platform} !== ${target}`);
    }
    if (!/^[a-f0-9]{64}$/.test(parsed.source_sha256) || parsed.source_sha256 !== pinnedSourceSha256) {
      throw new Error(`legacy qualification source_sha256 mismatch: ${fileName}`);
    }
    if (parsed.target_sha256 !== targetAsset.sha256 || parsed.source_sha256 === parsed.target_sha256) {
      throw new Error(`legacy qualification target_sha256 mismatch: ${fileName}`);
    }
    if (
      stateSchema !== profile.stateSchema
      || (contract.state_schema !== undefined && contract.state_schema !== profile.stateSchema)
      || parsed.state_schema !== profile.stateSchema
    ) {
      throw new Error(`legacy qualification state_schema mismatch: ${fileName}`);
    }
    if (
      contract.contract_epoch !== profile.contract.epoch
      || contract.tool_count !== profile.contract.tool_count
      || contract.contract_hash !== profile.contract.hash
    ) {
      throw new Error(`legacy qualification runtime contract mismatch: ${fileName}`);
    }
    if (!/^sha256:[a-f0-9]{64}$/.test(parsed.control_hash) || parsed.control_hash !== profile.contract.hash) {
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
