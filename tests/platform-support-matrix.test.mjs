import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import { DOC_ORDER } from "../scripts/site-i18n.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const read = (rel) => readFileSync(join(ROOT, rel), "utf8");
const LOCALES = ["en", "zh-CN"];

function numberField(source, field) {
  const match = source.match(new RegExp(`["']?${field}["']?\\s*:\\s*(\\d+)`));
  assert.ok(match, `missing numeric ${field}`);
  return Number(match[1]);
}

function protocolVersions(handler) {
  const legacy = handler.match(/MCP_LEGACY_PROTOCOL\s*=\s*"([^"]+)"/);
  const block = handler.match(/MCP_SUPPORTED_PROTOCOLS\s*=\s*\[([\s\S]*?)\]\s*as const/);
  assert.ok(legacy, "missing MCP_LEGACY_PROTOCOL");
  assert.ok(block, "missing MCP_SUPPORTED_PROTOCOLS");
  const literals = [...block[1].matchAll(/"([0-9]{4}-[0-9]{2}-[0-9]{2})"/g)].map((match) => match[1]);
  return [legacy[1], ...literals];
}

// Cross-artifact contract: the published support matrix must not drift from the
// live protocol and contract identities the Edge actually negotiates.
test("user checks the published support matrix | Given the Edge negotiation code | When the matrix is read | Then every live protocol and contract identity is listed and the accepted runtime window is explicit", () => {
  const handler = read("edge/cloudflare/src/mcp-handler.ts");
  const epoch2 = read("edge/cloudflare/src/contracts/epoch2.ts");
  const epoch3 = read("edge/cloudflare/src/contracts/epoch3.ts");
  const runtime = read("edge/cloudflare/src/contracts/runtime.ts");
  const relay = read("edge/cloudflare/src/canonical-imports.ts");

  const versions = protocolVersions(handler);
  const probe = handler.match(/OPENAI_PROBE_PROTOCOL\s*=\s*"([^"]+)"/);
  assert.ok(probe, "missing OPENAI_PROBE_PROTOCOL");

  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/platform-support-matrix.md`);
    for (const version of versions) assert.ok(doc.includes(version), `${locale} must list protocol ${version}`);
    assert.ok(doc.includes(probe[1]), `${locale} must list the probe protocol`);
  }

  for (const source of [epoch2, epoch3]) {
    const epoch = numberField(source, "contract_epoch");
    const count = numberField(source, "tool_count");
    for (const locale of LOCALES) {
      const doc = read(`docs/i18n/${locale}/platform-support-matrix.md`);
      assert.ok(doc.includes(`epoch **${epoch}**`), `${locale} must list epoch ${epoch}`);
      assert.ok(doc.includes(`**${count}**`), `${locale} must list tool count ${count}`);
    }
  }

  // The accepted runtime window is epoch 7 plus epochs 6, 5, 4, and the
  // frozen epoch-2 identity; a new window must be an explicit, reviewed change.
  assert.match(
    runtime,
    /COMPATIBLE_RUNTIME_CONTRACTS\s*=\s*\[\s*RUNTIME_EXECUTION_CONTRACT,\s*PREVIOUS_RUNTIME_EXECUTION_CONTRACT,\s*EPOCH5_RUNTIME_EXECUTION_CONTRACT,\s*EPOCH4_RUNTIME_EXECUTION_CONTRACT,\s*EPOCH2_CONTRACT,\s*\]/,
  );
  assert.match(runtime, /contract_epoch: 7,/);
  assert.match(runtime, /contract_epoch: 6,/);
  assert.match(runtime, /contract_epoch: 5,/);
  assert.match(runtime, /contract_epoch: 4,/);
  assert.equal(numberField(epoch2, "contract_epoch"), 2);
  assert.equal(numberField(epoch2, "tool_count"), 18);
  assert.match(relay, /protocol_version = number 1/);
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/platform-support-matrix.md`);
    assert.match(doc, /protocol_version = 1/);
    assert.ok(doc.includes("epoch **7**"), `${locale} must list current runtime epoch 7`);
  }
});

test("user relies on the rollback policy | Given the updater and state store refusals | When a stale or newer durable state is found | Then the Rust safety messages stay fail-closed", () => {
  const releasePlan = read("crates/herdr-mcp/src/updater/release_plan.rs");
  const store = read("crates/herdr-mcp/src/state_store.rs");

  // Safety declarations live in the Rust refusal messages; a rollback past the
  // durable state schema must stay fail-closed.
  assert.match(releasePlan, /release state schema is not rollback-compatible with local schema/);
  assert.match(releasePlan, /release manifest contract identity mismatch/);
  assert.match(store, /higher[\s\S]*refused \(fail-closed, no silent downgrade\)/);
});

test("user checks platform support | Given every published matrix locale | When platform boundaries are read | Then each supported and unsupported platform row and its tracking issue are present", () => {
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/platform-support-matrix.md`);
    for (const platform of ["macOS", "Linux x86_64", "Linux ARM64", "WSL"]) {
      assert.ok(doc.includes(platform), `${locale} must keep the ${platform} boundary row`);
    }
    assert.match(doc, /pull\/364/);
    assert.match(doc, /issues\/394/);
  }
  assert.ok(DOC_ORDER.includes("platform-support-matrix"), "support matrix must be published in site navigation");
});
