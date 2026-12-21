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

function normalizeVerbSupport(raw) {
  if (raw === "VerbSupport::Read") return "read";
  if (raw === "VerbSupport::Unsupported") return "unsupported";
  const writeMatch = raw.match(/^VerbSupport::Write\("([^"]+)"\)$/);
  assert.ok(writeMatch, `unexpected VerbSupport variant: ${raw}`);
  return `write: ${writeMatch[1]}`;
}

function parseTerminalVerbDescriptors(source) {
  const blockMatch = source.match(
    /const TERMINAL_VERB_DESCRIPTORS:\s*&\[TerminalVerbDescriptor\]\s*=\s*&\[([\s\S]*?)\n\];/,
  );
  assert.ok(blockMatch, "missing TERMINAL_VERB_DESCRIPTORS in terminal_router.rs");
  const entries = [];
  const entryRe = /TerminalVerbDescriptor\s*\{([\s\S]*?)\}/g;
  for (const match of blockMatch[1].matchAll(entryRe)) {
    const body = match[1];
    const verb = body.match(/verb:\s*"([^"]+)"/)?.[1];
    assert.ok(verb, `missing verb in descriptor: ${body}`);
    const row = { verb };
    for (const provider of ["core", "tui", "tmux", "rex", "pty"]) {
      const expr = body.match(new RegExp(`${provider}:\\s*(VerbSupport::[^,\\n]+)`))?.[1]?.trim();
      assert.ok(expr, `missing ${provider} support for verb ${verb}`);
      row[provider] = normalizeVerbSupport(expr);
    }
    entries.push(row);
  }
  assert.ok(entries.length > 0, "parsed zero entries from TERMINAL_VERB_DESCRIPTORS");
  return entries;
}

function parseDocCapabilityMatrix(markdown, expectedVerbs) {
  const rows = [];
  for (const line of markdown.split(/\r?\n/)) {
    if (!line.startsWith("| `")) continue;
    const cells = line
      .split("|")
      .slice(1, -1)
      .map((cell) => cell.trim());
    if (cells.length !== 6) continue;
    const verbMatch = cells[0].match(/^`([a-z_.]+)`$/);
    if (!verbMatch || !expectedVerbs.has(verbMatch[1])) continue;
    const values = cells.slice(1).map((cell) => {
      const code = cell.match(/^`([^`]+)`$/);
      assert.ok(code, `capability cell must be a backticked grade for ${verbMatch[1]}: ${cell}`);
      return code[1];
    });
    rows.push({
      verb: verbMatch[1],
      core: values[0],
      tui: values[1],
      tmux: values[2],
      rex: values[3],
      pty: values[4],
    });
  }
  return rows;
}

test("user checks the terminal provider capability matrix | Given TERMINAL_VERB_DESCRIPTORS in terminal_router.rs | When every locale's terminal-channels and upgrade docs are read | Then every provider x verb cell matches Rust and key 1.5 boundaries are present", () => {
  const descriptors = parseTerminalVerbDescriptors(read("crates/herdr-mcp/src/terminal_router.rs"));
  const expectedVerbs = new Set(descriptors.map((entry) => entry.verb));

  for (const locale of LOCALES) {
    const channels = read(`docs/i18n/${locale}/terminal-channels.md`);
    const rows = parseDocCapabilityMatrix(channels, expectedVerbs);
    assert.deepEqual(rows, descriptors, `${locale}/terminal-channels.md capability matrix drifted from TERMINAL_VERB_DESCRIPTORS`);
    for (const token of [
      "tmux_write_opt_in",
      "write_opt_in_required",
      "pty_unsupported_platform",
      "workspace_id",
      "toc1.",
    ]) {
      assert.ok(channels.includes(token), `${locale}/terminal-channels.md must document ${token}`);
    }

    const upgrade = read(`docs/i18n/${locale}/runtime-self-upgrade.md`);
    for (const token of [
      "tmux_write_opt_in",
      "host migrate --dry-run",
      "host migrate --execute",
      "host migrate --restore-split",
      "service rollback --restore-split",
    ]) {
      assert.ok(upgrade.includes(token), `${locale}/runtime-self-upgrade.md must document ${token}`);
    }
  }
});

test("user follows built-in Skill and multilingual CLI guidance | Given the herdr-mcp Skill assets and trilingual docs | When command, version, and safety facts are checked | Then hm CLI, loopback_open, required-app, pipe refs, write_refused, Windows proxy/PTY, and 1.7.0 facts stay aligned", () => {
  const resources = read("assets/local-agent-skill/herdr-mcp/references/resources.md");
  assert.doesNotMatch(resources, /~\/\.agents\/skills\/herdr\/SKILL\.md/);
  assert.match(resources, /references\/herdr-runtime\.md/);

  const runtimeRef = read("assets/local-agent-skill/herdr-mcp/references/herdr-runtime.md");
  const webchatRef = read("assets/local-agent-skill/herdr-mcp/references/webchat-control.md");
  const browserRef = read("assets/local-agent-skill/herdr-mcp/references/browser-control.md");
  for (const [name, content] of [
    ["herdr-runtime.md", runtimeRef],
    ["webchat-control.md", webchatRef],
    ["browser-control.md", browserRef],
  ]) {
    assert.doesNotMatch(content, /#1111|#617|2026-10-11/, `${name} must not expose internal issue numbers or timestamps`);
  }

  for (const badPrefix of ["core_ref_v1:", "tui_ref_v1:", "tmux_ref_v1:", "rex_ref_v1:"]) {
    assert.equal(runtimeRef.includes(badPrefix), false, `herdr-runtime.md must use pipe separator instead of ${badPrefix}`);
  }
  for (const token of ["core_ref_v1|*", "pty_ref_v1|*", "hm ls", "herdr-mcp mcp-stdio", "Windows"]) {
    assert.ok(runtimeRef.includes(token), `herdr-runtime.md must document ${token}`);
  }

  assert.doesNotMatch(webchatRef, /webchat create`? or `?webchat send/);
  assert.match(webchatRef, /webchat create[^\n]*--required-app|--required-app[^\n]*webchat create/);
  assert.match(webchatRef, /dispatch_submit|dispatch\.submit|webchat send/);

  for (const locale of LOCALES) {
    const webchatDoc = read(`docs/i18n/${locale}/local-agent-webchat-control.md`);
    assert.doesNotMatch(webchatDoc, /browser_session\.create[^\n]*no required apps/);
    assert.match(webchatDoc, /required_apps/);

    const cliDoc = read(`docs/i18n/${locale}/cli-reference.md`);
    for (const token of ["hm ", "loopback_open", "host migrate --restore-bare", "mcp-stdio", "self-claim", "--direct-only", "epoch 7 / 18 tools", "epoch 9 / 19 actions"]) {
      assert.ok(cliDoc.includes(token), `${locale}/cli-reference.md must document ${token}`);
    }
    assert.doesNotMatch(cliDoc, /\(1\.5 [^)]*\)/);
    assert.doesNotMatch(cliDoc, /epoch 6 \/ 18 tools/);
    assert.doesNotMatch(cliDoc, /epoch 8 \/ 19 actions/);

    const triage = read(`docs/i18n/${locale}/troubleshooting.md`);
    assert.doesNotMatch(triage, /wait`?\/`?events`?\/`?label/);
    assert.doesNotMatch(triage, /epoch 6 \/ 18 tools/);
    assert.doesNotMatch(triage, /epoch 8 \/ 19 actions/);
    assert.match(triage, /epoch 7 \/ 18 tools/);
    assert.match(triage, /epoch 9 \/ 19 actions/);
    assert.match(triage, /Windows/);

    for (const slug of ["architecture", "runtime-self-upgrade"]) {
      const doc = read(`docs/i18n/${locale}/${slug}.md`);
      assert.doesNotMatch(doc, /epoch 6 \/ 18 tools/);
      assert.doesNotMatch(doc, /epoch 8 \/ 19 actions/);
      assert.match(doc, /epoch 7 \/ 18 tools/);
      assert.match(doc, /epoch 9 \/ 19 actions/);
    }

    for (const slug of ["terminal-channels", "overview", "platform-support-matrix"]) {
      const doc = read(`docs/i18n/${locale}/${slug}.md`);
      assert.doesNotMatch(doc, /1\.4\.1|upcoming 1\.5|heading toward 1\.5|即将发布的 1\.5|公開予定の 1\.5/);
      assert.doesNotMatch(doc, /`1\.6\.0`|herdr-mcp 1\.6\.0/);
      assert.match(doc, /1\.7\.0/);
    }
  }
});

test("user does not pass --required-app to webchat send | Given trilingual local-agent-webchat-control docs | When Workflow B create and Workflow C send examples are inspected | Then webchat create documents --required-app and webchat send never includes --required-app", () => {
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/local-agent-webchat-control.md`);
    const createBlock = doc.match(/herdr-mcp webchat create \\[\s\S]*?(?=\n```)/);
    assert.ok(createBlock, `${locale}/local-agent-webchat-control.md missing webchat create code block`);
    assert.match(createBlock[0], /--required-app/, `${locale}/local-agent-webchat-control.md webchat create must document --required-app`);

    const sendBlock = doc.match(/herdr-mcp webchat send \\[\s\S]*?(?=\nherdr-mcp webchat dispatch-status|\n```)/);
    assert.ok(sendBlock, `${locale}/local-agent-webchat-control.md missing webchat send code block`);
    assert.doesNotMatch(sendBlock[0], /--required-app/, `${locale}/local-agent-webchat-control.md webchat send must not include --required-app`);
  }
});
