import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { inspect } from "node:util";
import { chatGptConversationInfo } from "../extension/continuity-core.js";
import { conversationInfoFromSupportedUrl } from "../extension/binding-core.js";
import { createBaselineHarness } from "./fixtures/provider-registry-baseline-4b9ea707.mjs";

const backgroundSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");

function slice(startMarker, endMarker, what) {
  const start = backgroundSource.indexOf(startMarker);
  const end = backgroundSource.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable from extension/background.js`);
  return backgroundSource.slice(start, end);
}

function createCurrentHarness(options = {}) {
  const {
    cfg = {},
    hasHostPermission: customHasHostPermission = null,
    permissions = [],
    tabs = [],
    conversationInfoByTab = {},
    registerLocalBrowserEndpoint: customRegisterLocalBrowserEndpoint = null,
    scripting = null,
    reloadOpenTabsAfterDynamicRegistration: customReload = null,
    loadBindings = async () => ({}),
    saveBindings = async () => {},
    bindingsForPageInfo = () => [],
    migrateChatGptRootBindingState = async () => ({ migrated: false }),
    migrateZaiRootConversationState = async () => ({ migrated: false }),
    formatPlatformAccountDisplay = (_site, email) => email || null,
    observedAppKeywords = () => [],
    noteAutoBindWatch = async () => null,
    autoBindWatchedSession = async () => null,
    forgetAutoBindWatch = async () => {},
    adoptProjectConversationTarget = async () => {},
    isProjectScopedBinding = () => false,
    protectBoundTab = async () => null,
    ensurePushStream = () => {},
    bindingView = (b) => b,
    normalizeWorkspaceId = (b) => b?.workspace_id || null,
    normalizeAppKeyword = (k) => k || null,
    bindingKeyForConversationInfo = (p, c) => p?.convKey || c || null,
    replayHeldSourceTurn = async () => {},
  } = options;

  const registrySource = slice(
    "const UUID_RE =",
    "\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =",
    "PROVIDER_REGISTRY",
  );
  const retiredSource = slice(
    "const RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =",
    "\nconst PUSH_CONNECT_MS =",
    "RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS",
  );
  const tabUrlsSource = slice(
    "function experimentalSiteEnabled(",
    "\nfunction hostPermissionPatternForUrl(",
    "tab URL helpers",
  );
  const syncSource = slice(
    "async function syncProviderContentScriptsForTier(",
    "\nfunction conversationAutomationSiteForConversation(",
    "sync scripts",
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
  const observeSource = slice(
    "async function observeBrowserConversation(",
    "\nfunction validBrowserProfileSeed(",
    "observeBrowserConversation",
  );
  const recoverySource = slice(
    "async function recoverOpenChatGptBrowserRegistry()",
    "\n// ---- #632 browser endpoint runtime reconciliation",
    "recoverOpenChatGptBrowserRegistry",
  );
  const registerSource = slice(
    '  if (msg?.type === "h2w_register") {',
    '\n  if (msg?.type === "h2w_type_trusted_mention") {',
    "h2w_register",
  );

  const granted = new Set(permissions);
  const queryCalls = [];
  const reloadCalls = [];
  const chrome = {
    tabs: {
      async query(spec) {
        queryCalls.push(spec);
        return tabs;
      },
    },
    ...(scripting ? { scripting } : {}),
  };
  const CFG = {
    experimentalZAiEnabled: false,
    experimentalDeepSeekEnabled: false,
    experimentalGeminiEnabled: false,
    ...cfg,
  };
  const hasHostPermission = customHasHostPermission || (async (pattern) => granted.has(pattern));
  const conversationInfoForTab = async (tabId) => conversationInfoByTab[tabId] || null;
  const callLog = () => {};
  const registerLocalBrowserEndpoint = customRegisterLocalBrowserEndpoint || (async () => null);
  const reloadOpenTabsAfterDynamicRegistration = customReload || (async (site, matches) => {
    reloadCalls.push({ site, matches });
  });
  const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
  const browserProviderCapabilities = () => ({});
  const getBrowserObservationGeneration = async () => 1;
  const postBrowserRegistry = async () => ({});
  const browserEndpoint = null;
  const browserTabScopes = new Map();
  const browserSessionTargets = new Map();
  const configReady = Promise.resolve();

  const api = new Function(
    "chatGptConversationInfo",
    "conversationInfoFromSupportedUrl",
    "CFG",
    "hasHostPermission",
    "chrome",
    "conversationInfoForTab",
    "callLog",
    "registerLocalBrowserEndpoint",
    "reloadOpenTabsAfterDynamicRegistration",
    "getOrCreateBrowserProfileSeed",
    "browserProviderCapabilities",
    "getBrowserObservationGeneration",
    "postBrowserRegistry",
    "browserEndpoint",
    "browserTabScopes",
    "browserSessionTargets",
    "configReady",
    "loadBindings",
    "saveBindings",
    "bindingsForPageInfo",
    "migrateChatGptRootBindingState",
    "migrateZaiRootConversationState",
    "formatPlatformAccountDisplay",
    "observedAppKeywords",
    "noteAutoBindWatch",
    "autoBindWatchedSession",
    "forgetAutoBindWatch",
    "adoptProjectConversationTarget",
    "isProjectScopedBinding",
    "protectBoundTab",
    "ensurePushStream",
    "bindingView",
    "normalizeWorkspaceId",
    "normalizeAppKeyword",
    "bindingKeyForConversationInfo",
    "replayHeldSourceTurn",
    `
    ${registrySource}
    ${retiredSource}
    ${tabUrlsSource}
    ${syncSource}
    ${urlParsersSource}
    ${browserConvSource}
    ${observeSource}
    ${recoverySource}
    async function dispatchRegister(msg, sender = { tab: { id: 1 } }) {
      return await new Promise((sendResponse) => {
        ${registerSource}
      });
    }
    return {
      PROVIDER_REGISTRY,
      PROVIDER_ENTRIES,
      PROVIDER_BY_ORIGIN,
      supportedBrowserRegistryProviders,
      experimentalSiteEnabled,
      activeH2WTabUrls,
      activeH2WTabUrlsForProvider,
      syncExperimentalContentScripts,
      syncSupportedContentScripts,
      syncDynamicContentScripts,
      browserConversationInfoFromSupportedUrl,
      providerProjectPageKey,
      browserProjectPageInfoFromSupportedUrl,
      browserSiteHomeInfoFromSupportedUrl,
      browserPageContextInfoFromSupportedUrl,
      browserConversationInfo,
      observeBrowserConversation,
      recoverOpenChatGptBrowserRegistry,
      dispatchRegister,
    };
    `,
  )(
    chatGptConversationInfo,
    conversationInfoFromSupportedUrl,
    CFG,
    hasHostPermission,
    chrome,
    conversationInfoForTab,
    callLog,
    registerLocalBrowserEndpoint,
    reloadOpenTabsAfterDynamicRegistration,
    getOrCreateBrowserProfileSeed,
    browserProviderCapabilities,
    getBrowserObservationGeneration,
    postBrowserRegistry,
    browserEndpoint,
    browserTabScopes,
    browserSessionTargets,
    configReady,
    loadBindings,
    saveBindings,
    bindingsForPageInfo,
    migrateChatGptRootBindingState,
    migrateZaiRootConversationState,
    formatPlatformAccountDisplay,
    observedAppKeywords,
    noteAutoBindWatch,
    autoBindWatchedSession,
    forgetAutoBindWatch,
    adoptProjectConversationTarget,
    isProjectScopedBinding,
    protectBoundTab,
    ensurePushStream,
    bindingView,
    normalizeWorkspaceId,
    normalizeAppKeyword,
    bindingKeyForConversationInfo,
    replayHeldSourceTurn,
  );

  return { api, CFG, queryCalls, reloadCalls };
}

function invokeCaptured(fn) {
  try {
    return { ok: true, value: fn() };
  } catch (error) {
    return { ok: false, errorName: error?.name || "Error", errorMessage: error?.message || String(error) };
  }
}

async function invokeCapturedAsync(fn) {
  try {
    return { ok: true, value: await fn() };
  } catch (error) {
    return { ok: false, errorName: error?.name || "Error", errorMessage: error?.message || String(error) };
  }
}

function makeFakeScripting({
  registeredIds = [],
  includeUpdate = true,
  throwOnRegister = false,
  throwOnUpdate = false,
  throwOnGet = false,
} = {}) {
  const calls = [];
  const registered = new Set(registeredIds);
  const scripting = {
    async getRegisteredContentScripts({ ids }) {
      calls.push({ op: "getRegisteredContentScripts", ids });
      if (throwOnGet) throw new Error("get-failed");
      return ids.filter((id) => registered.has(id)).map((id) => ({ id }));
    },
    async registerContentScripts(specs) {
      calls.push({ op: "registerContentScripts", specs });
      if (throwOnRegister) throw new Error("register-failed");
      for (const spec of specs) registered.add(spec.id);
    },
    async unregisterContentScripts({ ids }) {
      calls.push({ op: "unregisterContentScripts", ids });
      for (const id of ids) registered.delete(id);
    },
  };
  if (includeUpdate) {
    scripting.updateContentScripts = async (specs) => {
      calls.push({ op: "updateContentScripts", specs });
      if (throwOnUpdate) throw new Error("update-failed");
    };
  }
  return { scripting, calls };
}

test(
  "user gets a complete unique provider registry | Given PROVIDER_REGISTRY in background.js | When entries and fields are inspected | Then every entry is valid, frozen, unique, and prototype-safe",
  () => {
    const { api } = createCurrentHarness();
    const requiredKeys = [
      "site",
      "tier",
      "origin",
      "tabPattern",
      "scriptSpec",
      "parseConversation",
      "isHome",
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

      assert.equal(origins.has(entry.origin), false, `duplicate origin ${entry.origin}`);
      assert.equal(tabPatterns.has(entry.tabPattern), false, `duplicate tabPattern ${entry.tabPattern}`);
      origins.add(entry.origin);
      tabPatterns.add(entry.tabPattern);

      if (entry.tier === "core") {
        assert.equal(entry.scriptSpec, null);
        assert.equal(entry.experimentalFlag, null);
      } else {
        assert.ok(entry.scriptSpec && typeof entry.scriptSpec === "object");
        assert.equal(Object.isFrozen(entry.scriptSpec), true);
        assert.ok(typeof entry.permPattern === "string" && entry.permPattern.startsWith("https://"));
        assert.equal(permPatterns.has(entry.permPattern), false, `duplicate permPattern ${entry.permPattern}`);
        permPatterns.add(entry.permPattern);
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
  "user gets identical active tab URLs and non-string coercion | Given all 16 flag/permission states and mid-flight Gemini toggles | When activeH2WTabUrls and activeH2WTabUrlsForProvider run | Then current matches baseline order, timing, coercion, and thrown errors",
  async () => {
    const providerQueries = [
      "chatgpt",
      "claude",
      "grok",
      "z.ai",
      "deepseek",
      "gemini",
      "unknown",
      "",
      null,
      undefined,
      123,
      false,
      ["chatgpt"],
      "__proto__",
      "constructor",
      "toString",
      "valueOf",
      "hasOwnProperty",
      "isPrototypeOf",
      "propertyIsEnumerable",
      "toLocaleString",
    ];

    for (const zai of [false, true]) {
      for (const deepseek of [false, true]) {
        for (const gemini of [false, true]) {
          for (const grokPerm of [false, true]) {
            const cfg = {
              experimentalZAiEnabled: zai,
              experimentalDeepSeekEnabled: deepseek,
              experimentalGeminiEnabled: gemini,
            };
            const permissions = grokPerm ? ["https://grok.com/*"] : [];
            const base = createBaselineHarness({ cfg, permissions });
            const curr = createCurrentHarness({ cfg, permissions });

            assert.deepEqual(
              await curr.api.activeH2WTabUrls(),
              await base.api.activeH2WTabUrls(),
              `activeH2WTabUrls mismatch for zai=${zai} deepseek=${deepseek} gemini=${gemini} grokPerm=${grokPerm}`,
            );

            for (const provider of providerQueries) {
              assert.deepEqual(
                await curr.api.activeH2WTabUrlsForProvider(provider),
                await base.api.activeH2WTabUrlsForProvider(provider),
                `activeH2WTabUrlsForProvider(${inspect(provider)}) mismatch for zai=${zai} deepseek=${deepseek} gemini=${gemini} grokPerm=${grokPerm}`,
              );
            }

            // Hostile Object.prototype names must return [] rather than all active patterns.
            for (const protoKey of ["__proto__", "constructor", "toString", "hasOwnProperty"]) {
              assert.deepEqual(await curr.api.activeH2WTabUrlsForProvider(protoKey), []);
            }

            // Non-string providers must behave exactly as the baseline plain-object
            // property reads did: a matching conversion selects that provider, a miss
            // returns every active pattern, an object that cannot be primitivized still
            // throws TypeError, a boxed symbol converts to its symbol, and an object is
            // converted once per table read. Each side builds its own instance so a
            // stateful conversion counts its own lookups.
            for (const [name, make] of [
              ["array gemini", () => ["gemini"]],
              ["array grok", () => ["grok"]],
              ["array __proto__", () => ["__proto__"]],
              ["array chatgpt", () => ["chatgpt"]],
              ["array claude", () => ["claude"]],
              ["null toString", () => ({ toString: null })],
              ["null prototype", () => Object.create(null)],
              ["toString gemini", () => ({ toString() { return "gemini"; } })],
              ["stateful toString", () => {
                let reads = 0;
                return { toString() { reads += 1; return reads === 1 ? "unknown" : "grok"; } };
              }],
              ["number", () => 1],
              ["null", () => null],
              ["undefined", () => undefined],
              ["boolean", () => true],
              ["symbol", () => Symbol("x")],
              ["boxed symbol", () => Object(Symbol("x"))],
            ]) {
              assert.deepEqual(
                await invokeCapturedAsync(() => curr.api.activeH2WTabUrlsForProvider(make())),
                await invokeCapturedAsync(() => base.api.activeH2WTabUrlsForProvider(make())),
                `activeH2WTabUrlsForProvider(${name}) non-string coercion mismatch for zai=${zai} deepseek=${deepseek} gemini=${gemini} grokPerm=${grokPerm}`,
              );
            }
          }
        }
      }
    }

    // Gemini flag read timing relative to Grok permission await: false -> true excludes Gemini; true -> false includes Gemini.
    for (const [initialGemini, mutatedGemini] of [[false, true], [true, false]]) {
      let releaseBase;
      let releaseCurr;
      const basePending = new Promise((r) => { releaseBase = r; });
      const currPending = new Promise((r) => { releaseCurr = r; });

      const base = createBaselineHarness({
        cfg: { experimentalGeminiEnabled: initialGemini },
        hasHostPermission: (pattern) => pattern === "https://grok.com/*" ? basePending : Promise.resolve(false),
      });
      const curr = createCurrentHarness({
        cfg: { experimentalGeminiEnabled: initialGemini },
        hasHostPermission: (pattern) => pattern === "https://grok.com/*" ? currPending : Promise.resolve(false),
      });

      const basePromise = base.api.activeH2WTabUrls();
      const currPromise = curr.api.activeH2WTabUrls();
      await Promise.resolve();
      base.CFG.experimentalGeminiEnabled = mutatedGemini;
      curr.CFG.experimentalGeminiEnabled = mutatedGemini;
      releaseBase(true);
      releaseCurr(true);

      const baseUrls = await basePromise;
      const currUrls = await currPromise;
      assert.deepEqual(currUrls, baseUrls);
      assert.equal(currUrls.includes("*://gemini.google.com/*"), initialGemini);
    }
  },
);

test(
  "user gets identical non-string and hostile input rejection | Given provider helpers in baseline and current | When non-strings and prototype strings are passed | Then experimentalSiteEnabled, browserConversationInfo, observeBrowserConversation, and providerProjectPageKey match baseline",
  async () => {
    const validUuid = "11111111-2222-3333-4444-555555555555";
    const sampleUrlsByKind = [
      "https://chatgpt.com/c/67890abc",
      `https://claude.ai/chat/${validUuid}`,
      `https://grok.com/c/${validUuid}`,
      "https://gemini.google.com/app/0123456789abcdef",
      "https://chat.z.ai/c/123",
    ];
    const hostileInputs = [
      "chatgpt",
      "claude",
      "grok",
      "z.ai",
      "deepseek",
      "gemini",
      "unknown",
      "",
      "__proto__",
      "constructor",
      "toString",
      "hasOwnProperty",
      "valueOf",
      ["gemini"],
      ["chatgpt"],
      ["claude"],
      ["grok"],
      ["z.ai"],
      ["deepseek"],
      { toString: null },
      { toString() { return "gemini"; } },
      Object.create(null),
      null,
      undefined,
      0,
      123,
      true,
      false,
      Symbol("gemini"),
    ];

    for (const flagsOn of [false, true]) {
      const cfg = {
        experimentalZAiEnabled: flagsOn,
        experimentalDeepSeekEnabled: flagsOn,
        experimentalGeminiEnabled: flagsOn,
      };
      const base = createBaselineHarness({ cfg });
      const curr = createCurrentHarness({ cfg });

      for (const input of hostileInputs) {
        assert.deepEqual(
          invokeCaptured(() => curr.api.experimentalSiteEnabled(input)),
          invokeCaptured(() => base.api.experimentalSiteEnabled(input)),
          `experimentalSiteEnabled mismatch for ${inspect(input)} (flagsOn=${flagsOn})`,
        );
        assert.deepEqual(
          invokeCaptured(() => curr.api.providerProjectPageKey(input, validUuid)),
          invokeCaptured(() => base.api.providerProjectPageKey(input, validUuid)),
          `providerProjectPageKey mismatch for ${inspect(input)}`,
        );
        for (const rawUrl of sampleUrlsByKind) {
          assert.deepEqual(
            invokeCaptured(() => curr.api.browserConversationInfo(input, rawUrl)),
            invokeCaptured(() => base.api.browserConversationInfo(input, rawUrl)),
            `browserConversationInfo(${inspect(input)}, ${rawUrl}) mismatch`,
          );
        }

        let baseEndpointCalls = 0;
        let currEndpointCalls = 0;
        const baseObs = createBaselineHarness({
          cfg,
          registerLocalBrowserEndpoint: async () => {
            baseEndpointCalls += 1;
            return null;
          },
        });
        const currObs = createCurrentHarness({
          cfg,
          registerLocalBrowserEndpoint: async () => {
            currEndpointCalls += 1;
            return null;
          },
        });
        const obsArgs = {
          provider: input,
          tabId: 1,
          convKey: "https://gemini.google.com/app/0123456789abcdef",
          pageInfo: { site: "gemini", convKey: "https://gemini.google.com/app/0123456789abcdef" },
          accountNativeIdentity: "acct-1",
        };
        const baseRes = await invokeCapturedAsync(() => baseObs.api.observeBrowserConversation(obsArgs));
        const currRes = await invokeCapturedAsync(() => currObs.api.observeBrowserConversation(obsArgs));
        assert.deepEqual(currRes, baseRes, `observeBrowserConversation mismatch for ${inspect(input)}`);
        assert.equal(currEndpointCalls, baseEndpointCalls, `observeBrowserConversation gate mismatch for ${inspect(input)}`);
      }
    }
  },
);

test(
  "user gets identical URL parsing across all providers | Given every provider URL shape and Gemini flag state | When URL parsers run | Then baseline and current produce identical outputs",
  () => {
    const claudeUuid = "11111111-2222-3333-4444-555555555555";
    const grokUuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const grokProjectUuid = "99999999-8888-7777-6666-555555555555";
    const id513 = "a".repeat(513);

    const urlTable = [
      // ChatGPT
      "https://chatgpt.com/",
      "https://www.chatgpt.com/",
      "https://chatgpt.com/c/67890abc",
      "https://www.chatgpt.com/c/67890abc/",
      "https://chatgpt.com/c/67890abc?foo=1#bar",
      "https://chatgpt.com/g/g-p-67890abc-demo",
      "https://chatgpt.com/g/g-p-67890abc-demo/project",
      "https://chatgpt.com/g/g-p-67890abc-demo/c/12345def",
      "https://chatgpt.com/share/12345",
      // Claude
      `https://claude.ai/chat/${claudeUuid}`,
      `https://claude.ai/chat/${claudeUuid.toUpperCase()}/?from=nav#frag`,
      `https://claude.ai/project/${claudeUuid}`,
      `https://claude.ai/project/${claudeUuid}/`,
      "https://claude.ai/chat/not-a-uuid",
      "http://claude.ai/chat/" + claudeUuid,
      "https://claude.ai/",
      "https://claude.ai/?q=1",
      "https://claude.ai/#h",
      // Grok
      `https://grok.com/c/${grokUuid}`,
      `https://grok.com/C/${grokUuid.toUpperCase()}/`,
      `https://grok.com/bot/${grokUuid}`,
      `https://grok.com/project/${grokProjectUuid}`,
      `https://grok.com/project/${grokProjectUuid}/`,
      `https://grok.com/project/${grokProjectUuid}?foo=1&chat=${grokUuid}`,
      `https://grok.com/project/${grokProjectUuid}?chat=${grokUuid}&chat=${claudeUuid}`,
      `https://grok.com/project/${grokProjectUuid}?chat=`,
      `https://grok.com/project/${grokProjectUuid}?chat=bad-uuid`,
      `https://grok.com/project/${grokProjectUuid}?CHAT=${grokUuid}`,
      "https://grok.com/",
      "https://grok.com/?x=1",
      // Gemini (shared baseline subset; strict /app/<hex16> & /u/<0..99>/app/<hex16> tested separately)
      "https://gemini.google.com/app/0123456789abcdef",
      "https://gemini.google.com/app/0123456789abcdef/?hl=en#top",
      "https://gemini.google.com/u/0/app/conv-1",
      "https://gemini.google.com/u/1/spark/chat/spark-1?pageId=none",
      "https://gemini.google.com/u/123/spark/chat/spark-2/",
      "https://gemini.google.com/u/1234/spark/chat/spark-3",
      "https://gemini.google.com/app/%E0%A4%A",
      "https://gemini.google.com/app/bad%00id",
      "https://gemini.google.com/app/bad%1fid",
      "https://gemini.google.com/app/bad%7fid",
      `https://gemini.google.com/app/${id513}`,
      "https://gemini.google.com/",
      // z.ai, DeepSeek, invalid/edge inputs
      "https://chat.z.ai/c/123",
      "https://chat.deepseek.com/a/chat/s/123",
      "not-a-url",
      "",
      null,
      undefined,
    ];

    const providers = ["chatgpt", "claude", "grok", "gemini", "z.ai", "deepseek", "unknown"];

    for (const geminiEnabled of [false, true]) {
      const cfg = { experimentalGeminiEnabled: geminiEnabled };
      const base = createBaselineHarness({ cfg });
      const curr = createCurrentHarness({ cfg });

      for (const rawUrl of urlTable) {
        assert.deepEqual(
          curr.api.browserConversationInfoFromSupportedUrl(rawUrl),
          base.api.browserConversationInfoFromSupportedUrl(rawUrl),
          `browserConversationInfoFromSupportedUrl(${String(rawUrl)}, gemini=${geminiEnabled})`,
        );
        assert.deepEqual(
          curr.api.browserProjectPageInfoFromSupportedUrl(rawUrl),
          base.api.browserProjectPageInfoFromSupportedUrl(rawUrl),
          `browserProjectPageInfoFromSupportedUrl(${String(rawUrl)}, gemini=${geminiEnabled})`,
        );
        assert.deepEqual(
          curr.api.browserSiteHomeInfoFromSupportedUrl(rawUrl),
          base.api.browserSiteHomeInfoFromSupportedUrl(rawUrl),
          `browserSiteHomeInfoFromSupportedUrl(${String(rawUrl)}, gemini=${geminiEnabled})`,
        );
        assert.deepEqual(
          curr.api.browserPageContextInfoFromSupportedUrl(rawUrl),
          base.api.browserPageContextInfoFromSupportedUrl(rawUrl),
          `browserPageContextInfoFromSupportedUrl(${String(rawUrl)}, gemini=${geminiEnabled})`,
        );
        for (const provider of providers) {
          assert.deepEqual(
            curr.api.browserConversationInfo(provider, rawUrl),
            base.api.browserConversationInfo(provider, rawUrl),
            `browserConversationInfo(${provider}, ${String(rawUrl)}, gemini=${geminiEnabled})`,
          );
        }
      }
    }
  },
);

test(
  "user gets identical dynamic content-script sync, array identity, and microtask timing | Given experimental and supported script specs | When syncDynamicContentScripts runs across permission/API states | Then calls, array references, and microtask ticks match baseline",
  async () => {
    const allIds = [
      "herdr-experimental-zai",
      "herdr-experimental-deepseek",
      "herdr-experimental-gemini",
      "herdr-supported-grok",
      "herdr-experimental-grok",
    ];
    const permCases = [
      [],
      ["https://grok.com/*"],
      ["https://chat.z.ai/*", "https://gemini.google.com/*", "https://grok.com/*"],
    ];

    for (const zai of [false, true]) {
      for (const gemini of [false, true]) {
        for (const permissions of permCases) {
          for (const preRegistered of [[], ["herdr-experimental-zai", "herdr-supported-grok", "herdr-experimental-grok"]]) {
            for (const includeUpdate of [true, false]) {
              const cfg = { experimentalZAiEnabled: zai, experimentalGeminiEnabled: gemini };
              const baseFake = makeFakeScripting({ registeredIds: preRegistered, includeUpdate });
              const currFake = makeFakeScripting({ registeredIds: preRegistered, includeUpdate });
              const base = createBaselineHarness({ cfg, permissions, scripting: baseFake.scripting });
              const curr = createCurrentHarness({ cfg, permissions, scripting: currFake.scripting });

              await base.api.syncDynamicContentScripts();
              await curr.api.syncDynamicContentScripts();

              assert.deepEqual(currFake.calls, baseFake.calls);
              assert.deepEqual(curr.reloadCalls, base.reloadCalls);
            }
          }
        }
      }
    }

    // Error paths: missing update, register failure, get failure.
    for (const failureMode of [
      { throwOnGet: true },
      { throwOnRegister: true },
      { registeredIds: allIds, throwOnUpdate: true },
    ]) {
      const cfg = { experimentalZAiEnabled: true, experimentalDeepSeekEnabled: true, experimentalGeminiEnabled: true };
      const permissions = [
        "https://chat.z.ai/*",
        "https://chat.deepseek.com/*",
        "https://gemini.google.com/*",
        "https://grok.com/*",
      ];
      const baseFake = makeFakeScripting(failureMode);
      const currFake = makeFakeScripting(failureMode);
      const base = createBaselineHarness({ cfg, permissions, scripting: baseFake.scripting });
      const curr = createCurrentHarness({ cfg, permissions, scripting: currFake.scripting });

      await base.api.syncDynamicContentScripts();
      await curr.api.syncDynamicContentScripts();

      assert.deepEqual(currFake.calls, baseFake.calls);
      assert.deepEqual(curr.reloadCalls, base.reloadCalls);
    }

    // Array identity across two consecutive updateContentScripts calls.
    const identityCfg = {
      experimentalZAiEnabled: true,
      experimentalDeepSeekEnabled: true,
      experimentalGeminiEnabled: true,
    };
    const identityPerms = [
      "https://chat.z.ai/*",
      "https://chat.deepseek.com/*",
      "https://gemini.google.com/*",
      "https://grok.com/*",
    ];
    for (const [label, createFn] of [["baseline", createBaselineHarness], ["current", createCurrentHarness]]) {
      const fake = makeFakeScripting({
        registeredIds: [
          "herdr-experimental-zai",
          "herdr-experimental-deepseek",
          "herdr-experimental-gemini",
          "herdr-supported-grok",
        ],
      });
      const h = createFn({ cfg: identityCfg, permissions: identityPerms, scripting: fake.scripting });
      await h.api.syncDynamicContentScripts();
      await h.api.syncDynamicContentScripts();
      const updates = fake.calls.filter((c) => c.op === "updateContentScripts").map((c) => c.specs[0]);
      assert.equal(updates.length, 8, `${label} should issue 8 updateContentScripts calls`);
      for (let idx = 0; idx < 4; idx += 1) {
        assert.equal(updates[idx].id, updates[idx + 4].id);
        assert.equal(updates[idx].matches, updates[idx + 4].matches, `${label} matches reference changed for ${updates[idx].id}`);
        assert.equal(updates[idx].js, updates[idx + 4].js, `${label} js reference changed for ${updates[idx].id}`);
      }
    }

    // Exact microtask timing when experimental sites are off and Grok has no permission.
    async function measureSyncTicks(createFn) {
      let tick = 0;
      let running = true;
      let grokPermTick = -1;
      let doneTick = -1;
      const ticker = (async () => {
        while (running) {
          await Promise.resolve();
          tick += 1;
        }
      })();
      const fake = makeFakeScripting();
      const h = createFn({
        scripting: fake.scripting,
        hasHostPermission: async (pattern) => {
          if (pattern === "https://grok.com/*") grokPermTick = tick;
          return false;
        },
      });
      await h.api.syncDynamicContentScripts();
      doneTick = tick;
      running = false;
      await ticker;
      return { grokPermTick, doneTick };
    }

    const baseTicks = await measureSyncTicks(createBaselineHarness);
    const currTicks = await measureSyncTicks(createCurrentHarness);
    assert.deepEqual(currTicks, baseTicks);
  },
);

test(
  "user gets identical h2w_register gating and z.ai root-binding migration | Given registration messages across sites, hostile keys, and malformed ChatGPT payloads | When h2w_register runs | Then baseline and current match on gating, migration calls, and response",
  async () => {
    const cases = [
      {
        name: "experimental gemini off",
        cfg: { experimentalGeminiEnabled: false },
        msg: { type: "h2w_register", site: "gemini", url: "https://gemini.google.com/app/0123456789abcdef" },
      },
      {
        name: "experimental gemini on",
        cfg: { experimentalGeminiEnabled: true },
        msg: { type: "h2w_register", site: "gemini", url: "https://gemini.google.com/app/0123456789abcdef" },
      },
      {
        name: "experimental z.ai off",
        cfg: { experimentalZAiEnabled: false },
        msg: { type: "h2w_register", site: "z.ai", url: "https://chat.z.ai/c/Ab", convKey: "https://chat.z.ai/c/Ab" },
      },
      {
        name: "experimental z.ai on unmatched triggers migration",
        cfg: { experimentalZAiEnabled: true },
        msg: { type: "h2w_register", site: "z.ai", url: "https://chat.z.ai/c/Ab", convKey: "https://chat.z.ai/c/Ab" },
      },
      {
        name: "experimental deepseek on unmatched triggers migration",
        cfg: { experimentalDeepSeekEnabled: true },
        msg: { type: "h2w_register", site: "deepseek", url: "https://chat.deepseek.com/c/1", convKey: "https://chat.deepseek.com/c/1" },
      },
      {
        name: "grok denied without host permission",
        permissions: [],
        msg: { type: "h2w_register", site: "grok", url: "https://grok.com/c/11111111-2222-3333-4444-555555555555" },
      },
      {
        name: "grok allowed with host permission and does not run z.ai migration",
        permissions: ["https://grok.com/*"],
        msg: { type: "h2w_register", site: "grok", url: "https://grok.com/c/11111111-2222-3333-4444-555555555555" },
      },
      {
        name: "claude.ai alias normalized and does not run z.ai migration",
        msg: { type: "h2w_register", site: "claude.ai", url: "https://claude.ai/chat/11111111-2222-3333-4444-555555555555" },
      },
      {
        name: "hostile __proto__ site string",
        msg: { type: "h2w_register", site: "__proto__", url: "https://chat.z.ai/c/Ab", convKey: "https://chat.z.ai/c/Ab" },
      },
      {
        name: "hostile constructor site string",
        msg: { type: "h2w_register", site: "constructor", url: "https://chat.z.ai/c/Ab", convKey: "https://chat.z.ai/c/Ab" },
      },
      {
        name: "hostile toString site string",
        msg: { type: "h2w_register", site: "toString", url: "https://chat.z.ai/c/Ab", convKey: "https://chat.z.ai/c/Ab" },
      },
      {
        name: "malformed chatgpt message with z.ai URL triggers z.ai root migration",
        msg: { type: "h2w_register", site: "chatgpt", url: "https://chat.z.ai/c/Ab", convKey: "https://chat.z.ai/c/Ab" },
        sender: { tab: { id: 7, url: "https://chat.z.ai/c/Ab" } },
        migrateZaiResult: { migrated: true },
        bindingsAfterMigrate: [{ storeKey: "k1", workspace_id: "ws-1", pane: "p1", status: "idle" }],
      },
    ];

    for (const c of cases) {
      const baseZaiCalls = [];
      const currZaiCalls = [];
      const baseGptCalls = [];
      const currGptCalls = [];
      const makeHooks = (zaiLog, gptLog) => {
        let migratedZai = false;
        return {
          cfg: c.cfg || {},
          permissions: c.permissions || [],
          bindingsForPageInfo: () => (migratedZai && c.bindingsAfterMigrate ? c.bindingsAfterMigrate : []),
          migrateChatGptRootBindingState: async (...args) => {
            gptLog.push(args);
            return { migrated: false };
          },
          migrateZaiRootConversationState: async (...args) => {
            zaiLog.push(args);
            migratedZai = Boolean(c.migrateZaiResult?.migrated);
            return c.migrateZaiResult || { migrated: false };
          },
        };
      };

      const base = createBaselineHarness(makeHooks(baseZaiCalls, baseGptCalls));
      const curr = createCurrentHarness(makeHooks(currZaiCalls, currGptCalls));
      const sender = c.sender || { tab: { id: 7, url: c.msg.url || null } };

      const baseResp = await base.api.dispatchRegister(c.msg, sender);
      const currResp = await curr.api.dispatchRegister(c.msg, sender);

      assert.deepEqual(currResp, baseResp, `${c.name}: response mismatch`);
      assert.deepEqual(currZaiCalls, baseZaiCalls, `${c.name}: z.ai migration calls mismatch`);
      assert.deepEqual(currGptCalls, baseGptCalls, `${c.name}: chatgpt migration calls mismatch`);
    }
  },
);

test(
  "user recovers only non-experimental supported registry tabs | Given open tabs across core, supported dynamic, and experimental providers | When recoverOpenChatGptBrowserRegistry runs | Then baseline and current query patterns and observed count match",
  async () => {
    const opts = {
      cfg: { experimentalGeminiEnabled: true },
      tabs: [{ id: 1 }, { id: 2 }, { id: 3 }, { id: 4 }],
      conversationInfoByTab: {
        1: { site: "chatgpt", convKey: "https://chatgpt.com/c/1" },
        2: { site: "claude", convKey: "https://claude.ai/chat/2" },
        3: { site: "grok", convKey: "https://grok.com/c/3" },
        4: { site: "gemini", convKey: "https://gemini.google.com/app/4" },
      },
    };
    const base = createBaselineHarness(opts);
    const curr = createCurrentHarness(opts);

    const baseResult = await base.api.recoverOpenChatGptBrowserRegistry();
    const currResult = await curr.api.recoverOpenChatGptBrowserRegistry();

    assert.deepEqual(curr.queryCalls, base.queryCalls);
    assert.deepEqual(currResult, baseResult);
    assert.deepEqual(currResult, { observed: 3 });
  },
);

test(
  "user gets strict Gemini app and multi-account URL parsing | Given Gemini /app/ and /u/<n>/app/ URLs | When PROVIDER_REGISTRY parses them | Then valid 16-hex routes canonicalize to /app/<id> and invalid shapes fail closed",
  () => {
    const valid = [
      ["https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
      ["https://gemini.google.com/app/0123456789abcdef/?hl=en#top", "0123456789abcdef"],
      ["https://gemini.google.com/u/0/app/0123456789abcdef", "0123456789abcdef"],
      ["https://gemini.google.com/u/99/app/fedcba9876543210/?pageId=none", "fedcba9876543210"],
    ];
    const invalid = [
      "https://gemini.google.com/app/conv-1",
      "https://gemini.google.com/app/abc%20def",
      `https://gemini.google.com/app/${"a".repeat(512)}`,
      "https://gemini.google.com/app/0123456789ABCDEF",
      "https://gemini.google.com/app/0123456789abcde",
      "https://gemini.google.com/app/0123456789abcdef0",
      "https://gemini.google.com/u/01/app/0123456789abcdef",
      "https://gemini.google.com/u/00/app/0123456789abcdef",
      "https://gemini.google.com/u/100/app/0123456789abcdef",
      "https://gemini.google.com/gem/abc/0123456789abcdef",
    ];

    const off = createCurrentHarness({ cfg: { experimentalGeminiEnabled: false } });
    const on = createCurrentHarness({ cfg: { experimentalGeminiEnabled: true } });

    for (const [rawUrl, id] of valid) {
      assert.equal(off.api.browserConversationInfoFromSupportedUrl(rawUrl), null, `flag off should hide ${rawUrl}`);
      assert.deepEqual(on.api.browserConversationInfoFromSupportedUrl(rawUrl), {
        site: "gemini",
        conversation_id: id,
        project_id: null,
        convKey: `https://gemini.google.com/app/${id}`,
      });
      assert.deepEqual(on.api.browserConversationInfo("gemini", rawUrl), {
        site: "gemini",
        conversation_id: id,
        project_id: null,
        convKey: `https://gemini.google.com/app/${id}`,
      });
    }

    for (const rawUrl of invalid) {
      assert.equal(on.api.browserConversationInfoFromSupportedUrl(rawUrl), null, rawUrl);
      assert.equal(on.api.browserConversationInfo("gemini", rawUrl), null, rawUrl);
    }
  },
);
