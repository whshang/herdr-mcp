import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const read = (p) => readFileSync(path.join(ROOT, p), "utf8");

const LOCALES = ["en", "zh-CN", "ja"];
const READMES = ["README.md", "README.en.md", "README.ja.md"];

function numericConstant(rel, name) {
  const line = read(rel)
    .split("\n")
    .find((candidate) => candidate.includes(name));
  assert.ok(line, `missing numeric constant ${name} in ${rel}`);
  const rhs = line.split("=").slice(1).join("=");
  const match = rhs.match(/\b[\d_]+\b/);
  assert.ok(match, `missing numeric value for ${name} in ${rel}`);
  return Number(match[0].replaceAll("_", ""));
}

function numericArrayConstant(rel, name) {
  const source = read(rel);
  const line = source.split("\n").find((candidate) => candidate.includes(name));
  assert.ok(line, `missing numeric array constant ${name} in ${rel}`);
  const open = line.indexOf("[");
  const close = line.indexOf("]", open + 1);
  assert.ok(open >= 0 && close > open, `missing numeric array value for ${name} in ${rel}`);
  return [...line.slice(open + 1, close).matchAll(/\b([\d_]+)\b/g)].map((entry) => Number(entry[1].replaceAll("_", "")));
}

// Behaviour contract: the user-facing entrypoint is the published native
// binary. A guide must never send the user back to `npm ci`, `node dist/...`
// or `herdr-mcp service install` for the primary install.
test("user installs the native runtime | Given the top-level READMEs | When the primary install path is read | Then it hands over the published binary protocol instead of a Node build or service install", () => {
  for (const rel of READMES) {
    const doc = read(rel);
    assert.match(doc, /raw\.githubusercontent\.com\/whshang\/herdr-mcp\/main\/docs\/i18n\//);
    assert.match(doc, /GitHub Release/i);
    assert.doesNotMatch(doc, /^\s*npm (ci|install)\b/m, `${rel} primary install must not require npm`);
    assert.doesNotMatch(doc, /^\s*node dist\/server\.js\b/m, `${rel} primary install must not run node dist/server.js`);
    assert.doesNotMatch(doc, /^\s*herdr-mcp service install\b/m, `${rel} must not use service install`);
    assert.doesNotMatch(doc, /## (?:Local runtime CLI|本机 runtime CLI)/);
  }
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/install.md`);
    assert.match(doc, /github\.com\/whshang\/herdr-mcp\/releases/i);
    assert.match(doc, /herdr-mcp doctor/);
    assert.match(doc, /herdr-mcp status/);
    assert.doesNotMatch(doc, /^\s*npm (ci|install)\b/m);
    assert.doesNotMatch(doc, /^\s*node dist\/server\.js\b/m);
  }
});

test("user starts from quick-start after installing | Given every locale's quick-start page | When the first task is read | Then it links the install guides instead of repeating the runbook", () => {
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/quick-start.md`);
    assert.match(doc, /agent-install\.md/);
    assert.match(doc, /install\.md/);
    assert.doesNotMatch(doc, /herdr-mcp dev sync|wrangler deploy/);
  }
});

test("user reads the release planes | Given the release model document | When publication ownership is described | Then workflow dispatch, STORE, STANDALONE and DEV planes are named", () => {
  const model = read("docs/release-model.md");
  assert.match(model, /workflow_dispatch/);
  assert.match(model, /STORE/);
  assert.match(model, /STANDALONE/);
  assert.match(model, /DEV/);
});

test("user diagnoses a standalone extension path drift | Given every locale's extension and troubleshooting pages | When the drift path is documented | Then the doctor command, drift state and chrome extensions URL are named", () => {
  for (const locale of LOCALES) {
    const extension = read(`docs/i18n/${locale}/extension.md`);
    assert.match(extension, /herdr-mcp doctor/);
    assert.match(extension, /standalone-extension-load state=drift/);
    assert.match(extension, /chrome:\/\/extensions/);
  }
});

test("user diagnoses a workstation offline error | Given the live Edge grace, Link recycle and retry backoff constants | When every locale's troubleshooting page is read | Then the documented budgets and not_delivered state match the code", () => {
  const edgeGraceMs = numericConstant("edge/cloudflare/src/limits.ts", "DEFAULT_LINK_RECONNECT_GRACE_MS");
  const localRecycleMs = numericConstant("crates/herdr-mcp/src/link/io_loop.rs", "LINK_DEFAULT_OFFLINE_RECYCLE_MS");
  const retryBackoffMs = numericArrayConstant("edge/cloudflare/src/errors.ts", "WORKSTATION_OFFLINE_RETRY_BACKOFF_MS");
  assert.equal(edgeGraceMs % 1000, 0);
  assert.equal(localRecycleMs % 1000, 0);
  assert.ok(retryBackoffMs.length > 0);
  const retryAfter = `retry_after_ms=${retryBackoffMs[0]}`;
  const edgeGraceSeconds = `${edgeGraceMs / 1000}`;
  const localRecycleSeconds = `${localRecycleMs / 1000}`;

  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/troubleshooting.md`);
    assert.ok(doc.includes(edgeGraceSeconds), `${locale} must document the live Edge reconnect grace`);
    assert.ok(doc.includes(localRecycleSeconds), `${locale} must document the live local Link recycle budget`);
    assert.match(doc, /not_delivered/, `${locale} must document confirmed non-delivery`);
    assert.ok(doc.includes(retryAfter), `${locale} must document machine-readable retry timing`);
  }
});

test("user continues a browser task by hand | Given every locale's browser continuity guide | When manual continuation is described | Then continuity_id is named and the READMEs link the guide", () => {
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/browser-continuity.md`);
    assert.match(doc, /continuity_id/);
  }
  for (const rel of READMES) {
    assert.match(read(rel), /browser-continuity\.md/);
  }
});
