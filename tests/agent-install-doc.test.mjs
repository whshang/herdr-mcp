import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const read = (p) => readFileSync(path.join(ROOT, p), "utf8");

const LOCALES = ["en", "zh-CN", "ja"];
const READMES = ["README.md", "README.en.md", "README.ja.md"];

// Behaviour contract: the agent-facing install path is the published native
// runtime plus the Rust worker bootstrap, never a repository checkout, an npm
// runtime build, or a raw wrangler deployment.
test("user follows the supported agent install path | Given every locale's install guide | When the primary path is read | Then it uses the published binary and the Rust worker bootstrap only", () => {
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/agent-install.md`);
    assert.match(doc, /herdr-mcp install/);
    assert.match(doc, /herdr-mcp worker bootstrap/);
    assert.match(doc, /GitHub Releases?/);
    assert.match(doc, /CLOUDFLARE_API_TOKEN/);
    assert.doesNotMatch(doc, /npx wrangler|wrangler deploy --config|wrangler secret put/);
    assert.doesNotMatch(doc, /git clone https:\/\/github\.com\/whshang\/herdr-mcp/);
    assert.doesNotMatch(doc, /scripts\/cloudflare-worker-name\.mjs/);
    assert.doesNotMatch(doc, /src\/\*\.ts|npm run build &&/);

    const install = read(`docs/i18n/${locale}/install.md`);
    assert.match(install, /herdr-mcp install/);
    assert.match(install, /herdr-mcp worker bootstrap/);
    assert.doesNotMatch(install, /npx wrangler/);
    assert.doesNotMatch(install, /scripts\/cloudflare-worker-name\.mjs/);
  }
  for (const rel of READMES) {
    const doc = read(rel);
    assert.match(doc, /raw\.githubusercontent\.com\/whshang\/herdr-mcp\/main\/docs\/i18n\//);
    assert.doesNotMatch(doc, /scripts\/cloudflare-worker-name\.mjs/);
  }
});

// Safety declaration: a failed first-device bootstrap is recovered by a
// same-machine rerun that fails closed; it never promises to restore deleted
// credentials and never asks the operator to delete the Worker or pair by hand.
test("user recovers a failed first-device bootstrap safely | Given the install and troubleshooting guides | When the recovery path is read | Then it reruns bootstrap on the same machine and forbids Worker deletion or manual pairing", () => {
  // Each locale keeps the same five safety declarations; they are the contract a
  // user relies on after a half-finished first-device bootstrap.
  const cases = [
    [
      "en",
      /rerun `worker bootstrap` on the same computer and OS account/,
      /revoked or deleted credentials cannot be restored/,
      /Keep the journal and credential/,
      /Never delete the Worker/,
      /create a pairing manually/,
    ],
    [
      "zh-CN",
      /同一台电脑、同一 OS 账号下重跑 `worker bootstrap`/,
      /已吊销或删除的凭据无法通过此路径恢复/,
      /保留 journal 与凭据/,
      /绝不删除 Worker/,
      /手动创建 pairing/,
    ],
    [
      "ja",
      /同じコンピュータと同じ OS アカウントで `worker bootstrap` を再実行/,
      /失効または削除された資格情報はこの経路では復元できない/,
      /journal と資格情報は保持/,
      /Worker を削除したり/,
      /pairing を手動で作成/,
    ],
  ];
  for (const [locale, rerun, noRestore, keepJournal, noDeleteWorker, noManualPairing] of cases) {
    const doc = read(`docs/i18n/${locale}/agent-install.md`);
    assert.match(doc, rerun, `${locale} install guide must keep the same-machine rerun contract`);
    assert.match(doc, noRestore, `${locale} must not promise restoring revoked or deleted credentials`);
    assert.match(doc, keepJournal, `${locale} must keep the journal and credential on recovery`);

    const troubleshooting = read(`docs/i18n/${locale}/troubleshooting.md`);
    assert.match(troubleshooting, /LAYER bootstrap-journal/, `${locale} must name the doctor layer`);
    assert.match(
      troubleshooting,
      /~\/\.config\/herdr-mcp\/bootstrap\/first-worker-v1\.json/,
      `${locale} must name the read-only journal path`,
    );
    assert.match(troubleshooting, /herdr-mcp worker bootstrap/, `${locale} must keep the rerun path`);
    assert.match(troubleshooting, noDeleteWorker, `${locale} must forbid Worker deletion`);
    assert.match(troubleshooting, noManualPairing, `${locale} must forbid manual pairing`);
  }
});

test("user keeps the bootstrap token ephemeral | Given the install guides | When credential handling is described | Then the token stays out of shell history and generic DNS Write is not required", () => {
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/agent-install.md`);
    assert.match(doc, /CLOUDFLARE_API_TOKEN/);
    assert.match(doc, /shell history/);
    assert.match(doc, /generic DNS Write|通用 DNS Write|汎用 DNS Write/, `${locale} must not require generic DNS Write`);
    assert.match(doc, /Cloudflare DNS/);
    assert.match(doc, /Google DNS/);
  }
});

test("user working from source reads the DEV path instead of a top-level runtime rebuild | Given the READMEs and CLI reference | When source development is described | Then DEV commands are documented and the retired npm rebuild path is absent", () => {
  for (const rel of READMES) {
    assert.doesNotMatch(read(rel), /herdr-mcp dev sync/, `${rel} keeps contributor DEV activation out of the top-level user path`);
  }
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/cli-reference.md`);
    assert.match(doc, /herdr-mcp dev status/);
    assert.match(doc, /herdr-mcp dev sync --dry-run/);
    assert.match(doc, /herdr-mcp dev rollback/);
    assert.doesNotMatch(doc, /npm run build && herdr-mcp restart/);
  }
});

test("user reviews the extension privacy policy | Given every locale's privacy page | When the Store-first data model is documented | Then local storage, native messaging, Limited Use and the debugger permission are described", () => {
  for (const locale of LOCALES) {
    const doc = read(`docs/i18n/${locale}/privacy.md`);
    assert.match(doc, /chrome\.storage\.local/);
    assert.match(doc, /Native Messaging|nativeMessaging/);
    assert.match(doc, /Limited Use/);
    assert.match(doc, /`debugger`/);
  }
});
