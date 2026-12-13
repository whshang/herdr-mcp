import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { chatGptConversationInfo } from "../extension/continuity-core.js";

const backgroundSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");

function slice(startMarker, endMarker, what) {
  const start = backgroundSource.indexOf(startMarker);
  const end = backgroundSource.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable from extension/background.js`);
  return backgroundSource.slice(start, end);
}

function createHarness({
  cfg = {},
  permissions = [],
  tabs = [],
  conversationInfoByTab = {},
} = {}) {
  const registrySource = slice(
    "const UUID_RE =",
    "\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =",
    "PROVIDER_REGISTRY",
  );
  const tabUrlsSource = slice(
    "function experimentalSiteEnabled(",
    "\nfunction hostPermissionPatternForUrl(",
    "tab URL helpers",
  );
  const urlParsersSource = slice(
    "function browserConversationInfoFromSupportedUrl(",
    "\nfunction enrichConversationInfoWithBrowserScope(",
    "supported URL parsers",
  );
  const browserConvSource = slice(
    "function browserConversationInfo(",
    "\nasync function getBrowserObservationGeneration(",
    "browserConversationInfo",
  );
  const recoverySource = slice(
    "async function recoverOpenChatGptBrowserRegistry()",
    "\n// ---- #632 browser endpoint runtime reconciliation",
    "recoverOpenChatGptBrowserRegistry",
  );

  const granted = new Set(permissions);
  const queryCalls = [];
  const chrome = {
    tabs: {
      async query(spec) {
        queryCalls.push(spec);
        return tabs;
      },
    },
  };
  const CFG = {
    experimentalZAiEnabled: false,
    experimentalDeepSeekEnabled: false,
    experimentalGeminiEnabled: false,
    ...cfg,
  };
  const hasHostPermission = async (pattern) => granted.has(pattern);
  const conversationInfoForTab = async (tabId) => conversationInfoByTab[tabId] || null;
  const callLog = () => {};

  const api = new Function(
    "chatGptConversationInfo",
    "CFG",
    "hasHostPermission",
    "chrome",
    "conversationInfoForTab",
    "callLog",
    `
    ${registrySource}
    ${tabUrlsSource}
    ${urlParsersSource}
    ${browserConvSource}
    ${recoverySource}
    return {
      PROVIDER_REGISTRY,
      PROVIDER_ENTRIES,
      PROVIDER_BY_ORIGIN,
      supportedBrowserRegistryProviders,
      experimentalSiteEnabled,
      activeH2WTabUrls,
      activeH2WTabUrlsForProvider,
      browserConversationInfoFromSupportedUrl,
      providerProjectPageKey,
      browserProjectPageInfoFromSupportedUrl,
      browserSiteHomeInfoFromSupportedUrl,
      browserPageContextInfoFromSupportedUrl,
      browserConversationInfo,
      recoverOpenChatGptBrowserRegistry,
    };
    `,
  )(chatGptConversationInfo, CFG, hasHostPermission, chrome, conversationInfoForTab, callLog);

  return { api, queryCalls };
}

test(
  "user gets a complete unique provider registry | Given PROVIDER_REGISTRY in background.js | When entries and fields are inspected | Then every entry is valid, frozen, unique, and prototype-safe",
  () => {
    const { api } = createHarness();
    const requiredKeys = [
      "site",
      "tier",
      "origin",
      "tabPattern",
      "permPattern",
      "scriptSpec",
      "parseConversation",
      "isHome",
      "label",
    ];
    const validTiers = new Set(["core", "supported_dynamic", "experimental"]);
    const origins = new Set();
    const tabPatterns = new Set();
    const permPatterns = new Set();
    const scriptIds = new Set();

    assert.equal(Object.isFrozen(api.PROVIDER_REGISTRY), true);
    assert.equal(Object.getPrototypeOf(api.PROVIDER_REGISTRY), null);
    assert.equal(api.PROVIDER_REGISTRY.toString, undefined);
    assert.equal(api.PROVIDER_REGISTRY.__proto__, undefined);
    assert.deepEqual(
      Object.keys(api.PROVIDER_REGISTRY),
      ["chatgpt", "claude", "grok", "z.ai", "deepseek", "gemini"],
    );

    for (const [key, entry] of Object.entries(api.PROVIDER_REGISTRY)) {
      assert.equal(Object.isFrozen(entry), true);
      assert.equal(entry.site, key);
      assert.ok(validTiers.has(entry.tier), `invalid tier for ${key}: ${entry.tier}`);
      for (const field of requiredKeys) {
        assert.ok(Object.hasOwn(entry, field), `${key} missing field ${field}`);
      }
      assert.ok(typeof entry.origin === "string" && entry.origin.startsWith("https://"));
      assert.ok(typeof entry.tabPattern === "string" && entry.tabPattern.startsWith("*://"));
      assert.ok(typeof entry.permPattern === "string" && entry.permPattern.startsWith("https://"));
      assert.ok(typeof entry.label === "string" && entry.label.length > 0);

      assert.equal(origins.has(entry.origin), false, `duplicate origin ${entry.origin}`);
      assert.equal(tabPatterns.has(entry.tabPattern), false, `duplicate tabPattern ${entry.tabPattern}`);
      assert.equal(permPatterns.has(entry.permPattern), false, `duplicate permPattern ${entry.permPattern}`);
      origins.add(entry.origin);
      tabPatterns.add(entry.tabPattern);
      permPatterns.add(entry.permPattern);

      if (entry.tier === "core") {
        assert.equal(entry.scriptSpec, null);
        assert.equal(entry.experimentalFlag, null);
      } else {
        assert.ok(entry.scriptSpec && typeof entry.scriptSpec === "object");
        assert.equal(Object.isFrozen(entry.scriptSpec), true);
        assert.equal(entry.scriptSpec.matches[0], entry.permPattern);
        assert.equal(scriptIds.has(entry.scriptSpec.id), false, `duplicate script id ${entry.scriptSpec.id}`);
        scriptIds.add(entry.scriptSpec.id);
      }

      if (entry.tier === "experimental") {
        assert.ok(typeof entry.experimentalFlag === "string" && entry.experimentalFlag.length > 0);
        assert.match(
          backgroundSource,
          new RegExp(`${entry.experimentalFlag}:\\s*false`),
          `${entry.experimentalFlag} must default to false in CFG`,
        );
      }
    }
  },
);

test(
  "user gets tier-gated active tab URLs | Given core, supported dynamic, and experimental providers | When permissions and flags vary | Then activeH2WTabUrls and activeH2WTabUrlsForProvider filter accurately",
  async () => {
    const baseline = createHarness();
    assert.deepEqual(await baseline.api.activeH2WTabUrls(), [
      "*://chatgpt.com/*",
      "*://claude.ai/*",
    ]);
    assert.deepEqual(await baseline.api.activeH2WTabUrlsForProvider("chatgpt"), ["*://chatgpt.com/*"]);
    assert.deepEqual(await baseline.api.activeH2WTabUrlsForProvider("claude"), ["*://claude.ai/*"]);
    assert.deepEqual(await baseline.api.activeH2WTabUrlsForProvider("grok"), []);
    assert.deepEqual(await baseline.api.activeH2WTabUrlsForProvider("gemini"), []);
    assert.deepEqual(await baseline.api.activeH2WTabUrlsForProvider("unknown"), [
      "*://chatgpt.com/*",
      "*://claude.ai/*",
    ]);

    const grokEnabled = createHarness({ permissions: ["https://grok.com/*"] });
    assert.deepEqual(await grokEnabled.api.activeH2WTabUrls(), [
      "*://chatgpt.com/*",
      "*://claude.ai/*",
      "*://grok.com/*",
    ]);
    assert.deepEqual(await grokEnabled.api.activeH2WTabUrlsForProvider("grok"), ["*://grok.com/*"]);

    const experimentalEnabled = createHarness({
      cfg: {
        experimentalZAiEnabled: true,
        experimentalDeepSeekEnabled: true,
        experimentalGeminiEnabled: true,
      },
      permissions: ["https://grok.com/*"],
    });
    assert.deepEqual(await experimentalEnabled.api.activeH2WTabUrls(), [
      "*://chatgpt.com/*",
      "*://claude.ai/*",
      "*://grok.com/*",
      "*://chat.z.ai/*",
      "*://chat.deepseek.com/*",
      "*://gemini.google.com/*",
    ]);
    assert.deepEqual(await experimentalEnabled.api.activeH2WTabUrlsForProvider("z.ai"), ["*://chat.z.ai/*"]);
    assert.deepEqual(await experimentalEnabled.api.activeH2WTabUrlsForProvider("deepseek"), ["*://chat.deepseek.com/*"]);
    assert.deepEqual(await experimentalEnabled.api.activeH2WTabUrlsForProvider("gemini"), ["*://gemini.google.com/*"]);
  },
);

test(
  "user gets equivalent conversation, project, and home parsing | Given supported and unsupported URLs across all providers | When registry parsers run | Then output matches pre-refactor provider rules",
  () => {
    const claudeUuid = "11111111-2222-3333-4444-555555555555";
    const grokUuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const grokProjectUuid = "99999999-8888-7777-6666-555555555555";
    const chatGptConv = "https://chatgpt.com/c/67890abc";

    const off = createHarness();
    assert.equal(off.api.browserConversationInfo("chatgpt", chatGptConv)?.site, "chatgpt");
    assert.deepEqual(
      off.api.browserConversationInfo("claude", `https://claude.ai/chat/${claudeUuid.toUpperCase()}?from=nav`),
      {
        site: "claude",
        conversation_id: claudeUuid,
        project_id: null,
        convKey: `https://claude.ai/chat/${claudeUuid}`,
      },
    );
    assert.deepEqual(
      off.api.browserConversationInfo("grok", `https://grok.com/bot/${grokUuid}`),
      {
        site: "grok",
        conversation_id: grokUuid,
        project_id: null,
        convKey: `https://grok.com/bot/${grokUuid}`,
      },
    );
    assert.deepEqual(
      off.api.browserConversationInfo("grok", `https://grok.com/project/${grokProjectUuid}?foo=1&chat=${grokUuid}`),
      {
        site: "grok",
        conversation_id: grokUuid,
        project_id: grokProjectUuid,
        pageKey: `https://grok.com/project/${grokProjectUuid}`,
        convKey: `https://grok.com/project/${grokProjectUuid}?chat=${grokUuid}`,
      },
    );

    assert.equal(off.api.browserConversationInfoFromSupportedUrl("https://gemini.google.com/app/conv-1"), null);
    assert.deepEqual(
      off.api.browserConversationInfo("gemini", "https://gemini.google.com/app/conv-1?hl=en"),
      {
        site: "gemini",
        conversation_id: "conv-1",
        project_id: null,
        convKey: "https://gemini.google.com/app/conv-1",
      },
    );
    assert.deepEqual(
      off.api.browserConversationInfo("gemini", "https://gemini.google.com/u/1/spark/chat/spark-1?pageId=none"),
      {
        site: "gemini",
        conversation_id: "spark-1",
        project_id: null,
        convKey: "https://gemini.google.com/u/1/spark/chat/spark-1",
      },
    );
    assert.equal(off.api.browserConversationInfo("gemini", "https://gemini.google.com/u/0/app/conv-1"), null);
    assert.equal(off.api.browserConversationInfo("z.ai", "https://chat.z.ai/c/123"), null);
    assert.equal(off.api.browserConversationInfo("deepseek", "https://chat.deepseek.com/c/123"), null);
    assert.equal(off.api.browserConversationInfo("unknown", chatGptConv), null);

    const on = createHarness({ cfg: { experimentalGeminiEnabled: true } });
    assert.equal(on.api.browserConversationInfoFromSupportedUrl("https://gemini.google.com/app/conv-1")?.site, "gemini");

    assert.deepEqual(
      off.api.browserSiteHomeInfoFromSupportedUrl("https://claude.ai/"),
      {
        site: "claude",
        project_id: null,
        conversation_id: null,
        convKey: null,
        pageKey: null,
        is_site_home: true,
      },
    );
    assert.equal(off.api.browserSiteHomeInfoFromSupportedUrl("https://grok.com/")?.site, "grok");
    assert.equal(off.api.browserSiteHomeInfoFromSupportedUrl("https://claude.ai/?q=1"), null);
    assert.equal(off.api.browserSiteHomeInfoFromSupportedUrl("https://chatgpt.com/"), null);
    assert.equal(on.api.browserSiteHomeInfoFromSupportedUrl("https://gemini.google.com/"), null);

    assert.deepEqual(
      off.api.browserProjectPageInfoFromSupportedUrl(`https://claude.ai/project/${grokProjectUuid}`),
      {
        site: "claude",
        project_id: grokProjectUuid,
        conversation_id: null,
        convKey: null,
        pageKey: `https://claude.ai/project/${grokProjectUuid}`,
      },
    );
    assert.equal(
      off.api.browserProjectPageInfoFromSupportedUrl(`https://grok.com/project/${grokProjectUuid}?chat=${grokUuid}`),
      null,
    );
  },
);

test(
  "user recovers only non-experimental supported registry tabs | Given open tabs across core, supported dynamic, and experimental providers | When recoverOpenChatGptBrowserRegistry runs | Then it queries core and supported dynamic patterns and excludes experimental sites",
  async () => {
    const h = createHarness({
      cfg: { experimentalGeminiEnabled: true },
      tabs: [{ id: 1 }, { id: 2 }, { id: 3 }, { id: 4 }],
      conversationInfoByTab: {
        1: { site: "chatgpt", convKey: "https://chatgpt.com/c/1" },
        2: { site: "claude", convKey: "https://claude.ai/chat/2" },
        3: { site: "grok", convKey: "https://grok.com/c/3" },
        4: { site: "gemini", convKey: "https://gemini.google.com/app/4" },
      },
    });

    const result = await h.api.recoverOpenChatGptBrowserRegistry();
    assert.deepEqual(h.queryCalls, [
      { url: ["*://chatgpt.com/*", "*://claude.ai/*", "*://grok.com/*"] },
    ]);
    assert.deepEqual(result, { observed: 3 });
  },
);
