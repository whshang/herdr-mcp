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
    postBrowserRegistry: customPostBrowserRegistry = null,
    browserEndpoint: customBrowserEndpoint = null,
    browserTabScopes: customBrowserTabScopes = null,
    browserSessionTargets: customBrowserSessionTargets = null,
    configReady: customConfigReady = null,
    restoreTabDiscardabilityIfUnbound = async () => {},
    clearProgressTimer = () => {},
    forgetAutoBindWatchesForTab = () => {},
    tabVersions: customTabVersions = null,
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
  const ownershipStart = backgroundSource.indexOf("// ---- WebChat registration ownership and document generation (begin) ----");
  const ownershipEnd = ownershipStart >= 0
    ? backgroundSource.indexOf("// ---- WebChat registration ownership and document generation (end) ----", ownershipStart)
    : -1;
  const ownershipSource = ownershipStart >= 0 && ownershipEnd > ownershipStart
    ? backgroundSource.slice(ownershipStart, ownershipEnd)
    : "";
  const reclaimSource = slice(
    "function reclaimClosedTabState(",
    "\nfunction bindingConversationKeys(",
    "reclaimClosedTabState",
  );
  const clearScopeSource = slice(
    '  if (msg?.type === "h2w_clear_scope") {',
    '\n  if (msg?.type === "h2w_extension_owner_status") {',
    "h2w_clear_scope",
  );
  const helloSource = slice(
    '  if (msg?.type === "h2w_hello") {',
    '\n  if (msg?.type === "h2w_register") {',
    "h2w_hello",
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
  const postBrowserRegistry = customPostBrowserRegistry || (async () => ({}));
  const browserEndpoint = customBrowserEndpoint;
  const browserTabScopes = customBrowserTabScopes || new Map();
  const browserSessionTargets = customBrowserSessionTargets || new Map();
  const configReady = customConfigReady || Promise.resolve();
  const tabVersions = customTabVersions || new Map();
  const reloadedTabs = new Set();
  const tabRecoveryAttemptAt = new Map();
  const pageHealthForceReloadAt = new Map();
  const PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS = 180000;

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
    "restoreTabDiscardabilityIfUnbound",
    "clearProgressTimer",
    "forgetAutoBindWatchesForTab",
    "tabVersions",
    "reloadedTabs",
    "tabRecoveryAttemptAt",
    "pageHealthForceReloadAt",
    "PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS",
    `
    ${registrySource}
    ${retiredSource}
    ${tabUrlsSource}
    ${syncSource}
    ${urlParsersSource}
    ${browserConvSource}
    ${ownershipSource}
    ${reclaimSource}
    ${observeSource}
    ${recoverySource}
    function dispatchHello(msg, sender = { tab: { id: 1 } }) {
      ${helloSource}
    }
    async function dispatchClearScope(msg, sender = { tab: { id: 1 } }) {
      return await new Promise((sendResponse) => {
        const handled = (() => {
          ${clearScopeSource}
        })();
        if (handled === false) return;
      });
    }
    async function dispatchRegister(msg, sender = { tab: { id: 1 } }) {
      return await new Promise((sendResponse) => {
        const handled = (() => {
          ${registerSource}
        })();
        if (handled === false) return;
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
      dispatchHello,
      dispatchClearScope,
      dispatchRegister,
      reclaimClosedTabState,
      browserTabScopes,
      browserSessionTargets,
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
    restoreTabDiscardabilityIfUnbound,
    clearProgressTimer,
    forgetAutoBindWatchesForTab,
    tabVersions,
    reloadedTabs,
    tabRecoveryAttemptAt,
    pageHealthForceReloadAt,
    PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS,
  );

  return { api, CFG, queryCalls, reloadCalls, browserTabScopes, browserSessionTargets, tabVersions };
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
      // Gemini (shared baseline subset; strict /app/<hex16> and /u/<n>/app/<hex16> tested separately)
      "https://gemini.google.com/app/0123456789abcdef",
      "https://gemini.google.com/app/0123456789abcdef/?hl=en#top",
      "https://gemini.google.com/u/1/spark/chat/spark-1?pageId=none",
      "https://gemini.google.com/u/123/spark/chat/spark-2/",
      "https://gemini.google.com/u/1234/spark/chat/spark-3",
      "https://gemini.google.com/u/0/app/conv-1",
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

function createOwnershipHarness(options = {}) {
  const CONV_URL = options.convUrl || "https://chatgpt.com/c/11111111-1111-4111-8111-111111111111";
  let bindingsStore = structuredClone(options.initialBindings || {});
  const saves = [];
  const registryOps = [];
  const bindingKey = (b) => `${b.convKey}::${b.workspace_id}`;
  const isProject = (b) => Boolean(b?.binding_scope === "project" && b?.project_id);
  const forPageInfo = (bindings, info, fallback) => {
    const key = info?.convKey || fallback;
    return Object.entries(bindings || {})
      .filter(([, b]) => b?.convKey === key || (isProject(b) && b?.active_conv_key === info?.convKey))
      .map(([storeKey, b]) => ({ storeKey, ...b }));
  };
  const h = createCurrentHarness({
    browserEndpoint: { endpoint_ref: "bep_test" },
    configReady: options.configReady || Promise.resolve(),
    loadBindings: options.loadBindings || (async () => structuredClone(bindingsStore)),
    saveBindings: async (next) => {
      bindingsStore = structuredClone(next);
      saves.push(structuredClone(next));
    },
    bindingsForPageInfo: options.bindingsForPageInfo || forPageInfo,
    isProjectScopedBinding: isProject,
    protectBoundTab: options.protectBoundTab || (async (tabId) => ({ state: "foreground", tab_id: tabId })),
    postBrowserRegistry: options.postBrowserRegistry || (async (body) => {
      registryOps.push(body);
      if (body.operation === "resource.observe") {
        if (body.kind === "account") {
          return { resource: { resource_ref: `bra_${body.native_identity}` } };
        }
        if (body.kind === "space") {
          return { resource: { resource_ref: `brsp_${body.parent_ref}_${body.native_identity}` } };
        }
        if (body.kind === "session") {
          return { resource: { resource_ref: `brs_${body.parent_ref}_${body.native_identity}` } };
        }
      }
      return { ok: true };
    }),
    ...options,
  });
  return {
    ...h,
    CONV_URL,
    bindingKey,
    getBindings: () => bindingsStore,
    saves,
    registryOps,
  };
}

test(
  "user keeps normal same-account registration compatibility | Given an active main-frame ChatGPT tab bound to account A | When account A re-registers on the same conversation | Then scope, session target, and binding stay updated",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/11111111-1111-4111-8111-111111111111";
    const h = createOwnershipHarness({
      initialBindings: {
        [`${conv}::wA`]: {
          convKey: conv,
          workspace_id: "wA",
          persistence: "explicit",
          continuity_id: "hc:acct-a",
          browser_account_ref: "bra_acctA",
          browser_session_ref: "brs_old",
          tabId: 10,
          tabUrl: conv,
        },
      },
    });
    const res = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-a-1",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 10, url: conv }, frameId: 0, documentId: "doc-a", documentLifecycle: "active" });
    assert.equal(res?.bound, true);
    assert.equal(res?.browser_account_ref, "bra_acctA");
    assert.equal(h.getBindings()[`${conv}::wA`]?.continuity_id, "hc:acct-a");
    assert.equal(h.getBindings()[`${conv}::wA`]?.tabId, 10);
    assert.equal(h.browserTabScopes.get(10)?.accountRef, "bra_acctA");
    assert.equal(h.browserSessionTargets.get(res.browser_session_ref)?.tabId, 10);
  },
);

test(
  "user prevents account B and identity-missing registration from overwriting account A binding | Given account A explicitly bound to a conversation on tab 10 | When account B registers on tab 20 and then on tab 10, or identity-missing registers on tab 10 | Then account A keeps its explicit config and continuity_id while wrong delivery tabId is revoked",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/22222222-2222-4222-8222-222222222222";
    const storeKey = `${conv}::wA`;
    const h = createOwnershipHarness({
      initialBindings: {
        [storeKey]: {
          convKey: conv,
          workspace_id: "wA",
          workspace_label: "alpha (wA)",
          pane: "wA:p1",
          persistence: "explicit",
          continuity_id: "hc:owner-A",
          browser_account_ref: "bra_acctA",
          browser_session_ref: "brs_bra_acctA_2222",
          tabId: 10,
          tabUrl: conv,
        },
      },
    });

    // B on a separate tab 20 keeps its own legal browser registration without touching A's binding.
    const resBTab20 = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-b-20",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 20, url: conv }, frameId: 0, documentId: "doc-b20", documentLifecycle: "active" });
    assert.equal(resBTab20?.bound, false, "B must not inherit or overwrite A's binding");
    assert.equal(resBTab20?.browser_account_ref, "bra_acctB", "B's independent browser registration stays legal");
    assert.ok(resBTab20?.browser_session_ref, "B receives its own session ref");
    assert.equal(h.getBindings()[storeKey]?.browser_account_ref, "bra_acctA");
    assert.equal(h.getBindings()[storeKey]?.continuity_id, "hc:owner-A");
    assert.equal(h.getBindings()[storeKey]?.tabId, 10, "B on another tab must not overwrite A's tabId");

    // B on tab 10 (same-URL switch) keeps A's config/continuity_id and revokes wrong tabId 10.
    const resBTab10 = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-b-10",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 10, url: conv }, frameId: 0, documentId: "doc-b10", documentLifecycle: "active" });
    assert.equal(resBTab10?.bound, false, "B on tab 10 must not claim A's binding");
    assert.equal(resBTab10?.browser_account_ref, "bra_acctB");
    assert.equal(h.getBindings()[storeKey]?.browser_account_ref, "bra_acctA");
    assert.equal(h.getBindings()[storeKey]?.continuity_id, "hc:owner-A");
    assert.equal(h.getBindings()[storeKey]?.pane, "wA:p1");
    assert.equal(h.getBindings()[storeKey]?.tabId, null, "A's wrong delivery tabId on tab 10 must be revoked");

    // Re-attach A to tab 30, then verify identity-missing on tab 30 cannot overwrite or keep delivery on tab 30.
    await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-a-30",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 30, url: conv }, frameId: 0, documentId: "doc-a30", documentLifecycle: "active" });
    assert.equal(h.getBindings()[storeKey]?.tabId, 30);

    const resMissing = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      registrationInstanceId: "inst-anon-30",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 30, url: conv }, frameId: 0, documentId: "doc-anon30", documentLifecycle: "active" });
    assert.equal(resMissing?.bound, false, "identity-missing registration must not bind A");
    assert.equal(h.getBindings()[storeKey]?.browser_account_ref, "bra_acctA");
    assert.equal(h.getBindings()[storeKey]?.continuity_id, "hc:owner-A");
    assert.equal(h.getBindings()[storeKey]?.tabId, null, "identity-missing on A's tab must revoke wrong tabId");
  },
);

test(
  "user rejects stale document registration paused before loadBindings or protectBoundTab | Given an older document A paused at loadBindings and another paused at protectBoundTab while document B registers | When document A resumes and sends h2w_clear_scope | Then document B scope, target, and binding stay intact",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/33333333-3333-4333-8333-333333333333";
    const storeKey = `${conv}::wA`;
    let pauseNextLoad = true;
    let releaseDocALoad;
    let pauseNextProtect = false;
    let releaseDocAProtect;
    const store = {
      [storeKey]: {
        convKey: conv,
        workspace_id: "wA",
        persistence: "explicit",
        continuity_id: "hc:doc-owner",
        browser_account_ref: "bra_acctB",
        tabId: 11,
        tabUrl: conv,
      },
    };
    const h2 = createOwnershipHarness({
      initialBindings: store,
      loadBindings: async () => {
        if (pauseNextLoad) {
          pauseNextLoad = false;
          await new Promise((r) => { releaseDocALoad = r; });
        }
        return structuredClone(h2.getBindings());
      },
      protectBoundTab: async (tabId) => {
        if (pauseNextProtect) {
          pauseNextProtect = false;
          await new Promise((r) => { releaseDocAProtect = r; });
        }
        return { state: "foreground", tab_id: tabId };
      },
    });

    // Case 1: old document A pauses at loadBindings while newer document B completes.
    const docAPending = h2.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-old-1",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 11, url: conv }, frameId: 0, documentId: "doc-old-1", documentLifecycle: "active" });
    for (let i = 0; i < 30 && !releaseDocALoad; i += 1) await Promise.resolve();
    assert.ok(releaseDocALoad, "doc A must reach loadBindings");
    const docBRes = await h2.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-new-2",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 11, url: conv }, frameId: 0, documentId: "doc-new-2", documentLifecycle: "active" });
    assert.equal(docBRes?.bound, true);
    assert.equal(h2.browserTabScopes.get(11)?.accountRef, "bra_acctB");

    releaseDocALoad();
    const docARes = await docAPending;
    assert.equal(docARes?.stale, true, "old document paused at loadBindings must be rejected as stale");
    assert.equal(h2.browserTabScopes.get(11)?.accountRef, "bra_acctB", "old document must not overwrite B's scope");
    assert.equal(h2.browserSessionTargets.get(docBRes.browser_session_ref)?.accountRef, "bra_acctB");

    // Stale clear_scope from old document A must not clear B's scope or targets.
    const clearRes = await h2.api.dispatchClearScope({
      type: "h2w_clear_scope",
      registrationInstanceId: "inst-old-1",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 11, url: conv }, frameId: 0, documentId: "doc-old-1", documentLifecycle: "active" });
    assert.equal(clearRes?.cleared, false, "stale document must not clear newer document scope");
    assert.equal(h2.browserTabScopes.get(11)?.accountRef, "bra_acctB");

    // Case 2: old attempt paused at protectBoundTab while newer attempt finishes.
    pauseNextProtect = true;
    const attempt1 = h2.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-new-2",
      documentGeneration: 1,
      registrationAttempt: 2,
    }, { tab: { id: 11, url: conv }, frameId: 0, documentId: "doc-new-2", documentLifecycle: "active" });
    // Flush until protectBoundTab pauses.
    for (let i = 0; i < 30 && !releaseDocAProtect; i += 1) await Promise.resolve();
    assert.ok(releaseDocAProtect, "attempt 1 must reach protectBoundTab");

    const attempt2 = await h2.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-new-3",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 11, url: conv }, frameId: 0, documentId: "doc-new-3", documentLifecycle: "active" });
    assert.equal(attempt2?.browser_account_ref, "bra_acctA");
    assert.equal(h2.browserTabScopes.get(11)?.accountRef, "bra_acctA");

    releaseDocAProtect();
    const attempt1Res = await attempt1;
    assert.equal(attempt1Res?.stale, true, "superseded attempt paused at protectBoundTab must not commit");
    assert.equal(h2.browserTabScopes.get(11)?.accountRef, "bra_acctA");
  },
);

test(
  "user prevents BFCache stale documents from overwriting while allowing active BFCache restoration | Given document A registered then superseded by document B | When a frozen/stale document A tries to register vs active BFCache-restored document A reactivates via h2w_hello | Then stale A is rejected and active BFCache-restored A succeeds",
  { timeout: 10_000 },
  async () => {
    const convA = "https://chatgpt.com/c/44444444-4444-4444-8444-444444444444";
    const convB = "https://chatgpt.com/c/55555555-5555-4555-8555-555555555555";
    const h = createOwnershipHarness();

    const regA = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: convA,
      url: convA,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-a",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 12, url: convA }, frameId: 0, documentId: "doc-A", documentLifecycle: "active" });
    assert.equal(regA?.browser_account_ref, "bra_acctA");

    const regB = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: convB,
      url: convB,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-b",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 12, url: convB }, frameId: 0, documentId: "doc-B", documentLifecycle: "active" });
    assert.equal(regB?.browser_account_ref, "bra_acctA");

    // Non-active (prerender/bfcache-frozen) document A must be rejected.
    const frozenA = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: convA,
      url: convA,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-a",
      documentGeneration: 1,
      registrationAttempt: 2,
    }, { tab: { id: 12, url: convA }, frameId: 0, documentId: "doc-A", documentLifecycle: "cached" });
    assert.equal(frozenA?.ok, false, "cached/non-active BFCache document must be rejected");
    assert.equal(h.browserSessionTargets.get(regB.browser_session_ref)?.convKey, convB);

    // Active BFCache restoration (same documentId, bumped documentGeneration + hello) must succeed (no R2-4 false reject).
    h.api.dispatchHello({
      type: "h2w_hello",
      version: "0.1.258",
      registrationInstanceId: "inst-a",
      documentGeneration: 2,
      restoredFromBfcache: true,
    }, { tab: { id: 12, url: convA }, frameId: 0, documentId: "doc-A", documentLifecycle: "active" });

    const restoredA = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: convA,
      url: convA,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-a",
      documentGeneration: 2,
      registrationAttempt: 2,
      restoredFromBfcache: true,
    }, { tab: { id: 12, url: convA }, frameId: 0, documentId: "doc-A", documentLifecycle: "active" });
    assert.ok(restoredA?.browser_session_ref, "active BFCache-restored document must re-register cleanly");
    assert.equal(h.browserSessionTargets.get(restoredA.browser_session_ref)?.convKey, convA);
    assert.equal(h.browserSessionTargets.has(regB.browser_session_ref), false, "superseded doc-B target must be evicted on tab 12");
  },
);

test(
  "user clears only the closed tab entries and blocks cache resurrection from in-flight registration | Given two registered tabs 13 and 14 with an in-flight registration on tab 13 | When tab 13 closes while paused at provider.observe | Then tab 13 scope/targets are cleared, tab 14 remains intact, and tab 13 does not issue account.observe or resurrect cache",
  { timeout: 10_000 },
  async () => {
    const conv13 = "https://chatgpt.com/c/66666666-6666-4666-8666-666666666666";
    const conv14 = "https://chatgpt.com/c/77777777-7777-4777-8777-777777777777";
    let pauseTab13ProviderObserve = false;
    let releaseProviderObserve;
    const ops13 = [];
    const h = createOwnershipHarness({
      postBrowserRegistry: async (body) => {
        if (body.operation === "provider.observe" && pauseTab13ProviderObserve && !releaseProviderObserve) {
          ops13.push(body.operation);
          await new Promise((r) => { releaseProviderObserve = r; });
          return { ok: true };
        }
        ops13.push(`${body.operation}:${body.kind || ""}`);
        if (body.operation === "resource.observe") {
          if (body.kind === "account") return { resource: { resource_ref: `bra_${body.native_identity}` } };
          return { resource: { resource_ref: `brs_${body.parent_ref}_${body.native_identity}` } };
        }
        return { ok: true };
      },
    });

    // Tab 14 registers normally first.
    const reg14 = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv14,
      url: conv14,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-14",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 14, url: conv14 }, frameId: 0, documentId: "doc-14", documentLifecycle: "active" });
    assert.ok(reg14?.browser_session_ref);
    // Pre-seed a stale target for tab 13 so we verify onRemoved cleans tab 13 without touching tab 14.
    h.browserTabScopes.set(13, { provider: "chatgpt", accountRef: "bra_old" });
    h.browserSessionTargets.set("brs_stale_13", { provider: "chatgpt", tabId: 13, convKey: conv13, accountRef: "bra_old" });

    ops13.length = 0;
    pauseTab13ProviderObserve = true;
    const reg13Promise = h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv13,
      url: conv13,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-13",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 13, url: conv13 }, frameId: 0, documentId: "doc-13", documentLifecycle: "active" });
    for (let i = 0; i < 30 && !releaseProviderObserve; i += 1) await Promise.resolve();
    assert.ok(releaseProviderObserve, "tab 13 must pause at provider.observe");

    // Close tab 13 before provider.observe resolves.
    h.api.reclaimClosedTabState(13);
    assert.equal(h.browserTabScopes.has(13), false, "closed tab 13 scope must be deleted");
    assert.equal(h.browserSessionTargets.has("brs_stale_13"), false, "closed tab 13 target must be deleted");
    assert.equal(h.browserTabScopes.get(14)?.accountRef, "bra_acctA", "tab 14 scope must stay intact");
    assert.equal(h.browserSessionTargets.get(reg14.browser_session_ref)?.tabId, 14, "tab 14 target must stay intact");

    releaseProviderObserve();
    const reg13Res = await reg13Promise;
    assert.equal(reg13Res?.stale, true, "closed tab in-flight registration must be rejected as stale");
    assert.equal(ops13.some((op) => op === "resource.observe:account"), false, "closed tab must not call account.observe after closing");
    assert.equal(h.browserTabScopes.has(13), false, "closed tab scope must not resurrect");
    assert.equal([...h.browserSessionTargets.values()].some((t) => t.tabId === 13), false, "closed tab targets must not resurrect");
  },
);

test(
  "user drops late A->B->A registration reply in background by attempt generation | Given attempt 1 for A paused in account.observe while attempt 2 for B and attempt 3 for A run | When attempt 1 resolves last | Then attempt 3 stays authoritative in scope and session targets",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/88888888-8888-4888-8888-888888888888";
    let releaseAttempt1;
    let accountObserveCount = 0;
    const h = createOwnershipHarness({
      postBrowserRegistry: async (body) => {
        if (body.operation === "resource.observe" && body.kind === "account") {
          accountObserveCount += 1;
          if (accountObserveCount === 1) {
            await new Promise((r) => { releaseAttempt1 = r; });
          }
          return { resource: { resource_ref: `bra_${body.native_identity}_${accountObserveCount}` } };
        }
        if (body.operation === "resource.observe" && body.kind === "session") {
          return { resource: { resource_ref: `brs_${body.parent_ref}_${body.native_identity}` } };
        }
        return { ok: true };
      },
    });

    const p1 = h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-same-doc",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 15, url: conv }, frameId: 0, documentId: "doc-15", documentLifecycle: "active" });
    for (let i = 0; i < 30 && !releaseAttempt1; i += 1) await Promise.resolve();
    assert.ok(releaseAttempt1, "attempt 1 must pause in account.observe");

    const r2 = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-same-doc",
      documentGeneration: 1,
      registrationAttempt: 2,
    }, { tab: { id: 15, url: conv }, frameId: 0, documentId: "doc-15", documentLifecycle: "active" });
    assert.equal(r2?.browser_account_ref, "bra_acctB_2");

    const r3 = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-same-doc",
      documentGeneration: 1,
      registrationAttempt: 3,
    }, { tab: { id: 15, url: conv }, frameId: 0, documentId: "doc-15", documentLifecycle: "active" });
    assert.equal(r3?.browser_account_ref, "bra_acctA_3");

    releaseAttempt1();
    const r1 = await p1;
    assert.equal(r1?.stale, true, "late attempt 1 reply must be rejected as stale");
    assert.equal(h.browserTabScopes.get(15)?.accountRef, "bra_acctA_3");
    assert.equal(h.browserSessionTargets.get(r3.browser_session_ref)?.accountRef, "bra_acctA_3");
  },
);

function createFullIsolationHarness(options = {}) {
  const ownershipSource = slice(
    "// ---- WebChat registration ownership and document generation (begin) ----",
    "// ---- WebChat registration ownership and document generation (end) ----",
    "ownership and document generation",
  );
  const reclaimSource = slice(
    "function reclaimClosedTabState(",
    "\nfunction bindingConversationKeys(",
    "reclaimClosedTabState",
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
  const bindingCoreHelpersSource = slice(
    "function bindingStoreKey(",
    "\nfunction workspaceMetaForBinding(",
    "binding helpers",
  );
  const migrationAndAdoptSource = slice(
    "async function migrateZaiRootConversationState(",
    "\nfunction tabExecutionView(",
    "migration and project adoption",
  );
  const observeSource = slice(
    "async function observeBrowserConversation(",
    "\nfunction validBrowserProfileSeed(",
    "observeBrowserConversation",
  );
  const autoBindSource = slice(
    "async function autoBindWatchedSession(",
    "\n/**\n * Low-cost re-check of watched unbound conversations.",
    "autoBindWatchedSession",
  );
  const stateHandlerSource = slice(
    '  if (msg?.type === "h2w_state") {',
    '\n  if (msg?.type === "h2w_browser_webchat_control_set") {',
    "h2w_state",
  );
  const clearScopeSource = slice(
    '  if (msg?.type === "h2w_clear_scope") {',
    '\n  if (msg?.type === "h2w_extension_owner_status") {',
    "h2w_clear_scope",
  );
  const helloSource = slice(
    '  if (msg?.type === "h2w_hello") {',
    '\n  if (msg?.type === "h2w_register") {',
    "h2w_hello",
  );
  const registerSource = slice(
    '  if (msg?.type === "h2w_register") {',
    '\n  if (msg?.type === "h2w_type_trusted_mention") {',
    "h2w_register",
  );
  const bindSource = slice(
    '  if (msg?.type === "h2w_bind") {',
    '\n  if (msg?.type === "h2w_unbind") {',
    "h2w_bind",
  );
  const unbindSource = slice(
    '  if (msg?.type === "h2w_unbind") {',
    '\n  if (msg?.type === "h2w_manual_continue") {',
    "h2w_unbind",
  );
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

  let bindingsStore = structuredClone(options.initialBindings || {});
  const tabsState = new Map(Object.entries(options.tabs || {}).map(([id, tab]) => [Number(id), tab]));
  const tabMessageCalls = [];
  const onActivatedListeners = [];
  const saves = [];
  const browserTabScopes = options.browserTabScopes || new Map();
  const browserSessionTargets = options.browserSessionTargets || new Map();
  let continuitySeq = 0;

  const chrome = {
    tabs: {
      async get(tabId) {
        const t = tabsState.get(Number(tabId));
        if (!t) throw new Error("No tab with id");
        return t;
      },
      async update(tabId, patch) {
        const t = tabsState.get(Number(tabId));
        if (!t) throw new Error("No tab with id");
        Object.assign(t, patch);
        return t;
      },
      async sendMessage(tabId, message) {
        tabMessageCalls.push({ tabId, message });
        if (options.onTabMessage) return options.onTabMessage(tabId, message);
        return null;
      },
      onActivated: {
        addListener(fn) { onActivatedListeners.push(fn); },
      },
    },
    storage: { local: { async set() {} } },
  };

  const api = new Function(
    "chatGptConversationInfo",
    "conversationInfoFromSupportedUrl",
    "zAiConversationInfo",
    "chrome",
    "browserTabScopes",
    "browserSessionTargets",
    "customLoadBindings",
    "customSaveBindings",
    "customConversationInfoForTab",
    "customPostBrowserRegistry",
    "customProtectBoundTab",
    "customFetchAgentTaskInbox",
    "customFetchStateFresh",
    "nextContinuityId",
    `
    const CFG = { herdrMcpUrl: "http://127.0.0.1:8772", automationMode: "manual", progressTickSec: 120, progressFallbackSec: 600 };
    const AUTO_BINDING_PERSISTENCE = "auto";
    const CONVERSATION_AUTOMATION_STORAGE_KEY = "herdrConversationAutomation";
    const CONVERSATION_AUTOMATION = {};
    const browserEndpoint = { endpoint_ref: "bep_test", device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV" };
    const configReady = Promise.resolve();
    const tabVersions = new Map();
    const reloadedTabs = new Set();
    const tabRecoveryAttemptAt = new Map();
    const pageHealthForceReloadAt = new Map();
    const PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS = 180000;
    const autoBindWatches = new Map();
    let controlCenterLastState = { ok: true, workspaces: [] };
    let controlCenterSnapshotAt = Date.now();
    const callLog = () => {};
    const hasHostPermission = async () => true;
    const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
    const browserProviderCapabilities = () => ({});
    const getBrowserObservationGeneration = async () => 1;
    const registerLocalBrowserEndpoint = async () => browserEndpoint;
    const formatPlatformAccountDisplay = (_s, e) => e || null;
    const replayHeldSourceTurn = async () => {};
    const noteAutoBindWatch = async () => null;
    const forgetAutoBindWatch = async () => false;
    const autoBindSuppressedFor = () => false;
    const persistAutoBindState = async () => {};
    const noteAutoBindSuppression = () => {};
    const clearProgressTimer = () => {};
    const armProgressTimer = () => {};
    const automationEnabledForBinding = () => false;
    const reconcileProgressTimers = () => {};
    const ensurePushStream = () => {};
    const broadcastControlMessage = () => {};
    const restoreTabDiscardabilityIfUnbound = async () => {};
    const invalidateHandoffDurabilityCache = () => {};
    const clearIdleNudgeRetry = () => {};
    const lastIdleNudgeResult = new Map();
    const lastTurnEndedPayload = new Map();
    const clearActionBadge = () => {};
    const workingPaneMap = () => ({});
    const fetchState = async () => ({ ok: true, workspaces: [] });
    const reconcileBindingsWithLiveWorkspaces = async (b) => b;
    const ensureAlive = async () => {};
    const loadHandoffTransfers = async () => ({});
    const latestTransferForConversation = () => null;
    const handoffView = () => null;
    const automationScopeForConversation = () => ({ enabled: false, project_automation_available: false, project_automation_enabled: false });
    const runtimeSemanticCapabilities = async () => ({ chat_available: false });
    const normalizeAutomationMode = (v) => v || "manual";
    const browserEndpointView = (e) => e;
    const workspaceTitleWithId = ({ id, label }) => label ? label + " (" + id + ")" : id;
    const bindingRevision = () => "h2w:testrev";
    const newContinuityId = nextContinuityId;
    const loadBindings = customLoadBindings;
    const saveBindings = customSaveBindings;
    const conversationInfoForTab = customConversationInfoForTab;
    const postBrowserRegistry = customPostBrowserRegistry;
    const protectBoundTab = customProtectBoundTab;
    const fetchAgentTaskInbox = customFetchAgentTaskInbox;
    const fetchStateFresh = customFetchStateFresh;
    const terminalInboxTasks = (inbox) => (inbox?.tasks || []).filter((t) => t.terminal === true);
    ${registrySource}
    ${tabUrlsSource}
    ${urlParsersSource}
    ${browserConvSource}
    ${bindingCoreHelpersSource}
    ${ownershipSource}
    ${reclaimSource}
    ${migrationAndAdoptSource}
    ${observeSource}
    ${autoBindSource}
    function dispatchHello(msg, sender = { tab: { id: 1 } }) {
      ${helloSource}
    }
    async function dispatchClearScope(msg, sender = { tab: { id: 1 } }) {
      return await new Promise((sendResponse) => {
        const handled = (() => { ${clearScopeSource} })();
        if (handled === false) return;
      });
    }
    async function dispatchRegister(msg, sender = { tab: { id: 1 } }) {
      return await new Promise((sendResponse) => {
        const handled = (() => { ${registerSource} })();
        if (handled === false) return;
      });
    }
    async function dispatchState(msg, sender = {}) {
      return await new Promise((sendResponse) => {
        const handled = (() => { ${stateHandlerSource} })();
        if (handled === false) return;
      });
    }
    async function dispatchBind(msg, sender = {}) {
      return await new Promise((sendResponse) => {
        const handled = (() => { ${bindSource} })();
        if (handled === false) return;
      });
    }
    async function dispatchUnbind(msg, sender = {}) {
      return await new Promise((sendResponse) => {
        const handled = (() => { ${unbindSource} })();
        if (handled === false) return;
      });
    }
    return {
      dispatchHello,
      dispatchClearScope,
      dispatchRegister,
      dispatchState,
      dispatchBind,
      dispatchUnbind,
      reclaimClosedTabState,
      adoptProjectConversationTarget,
      autoBindWatchedSession,
      migrateChatGptRootBindingState,
      currentTabRegistrationEpoch: typeof currentTabRegistrationEpoch === "function" ? currentTabRegistrationEpoch : () => null,
      isTabRegistrationEpochCurrent: typeof isTabRegistrationEpochCurrent === "function" ? isTabRegistrationEpochCurrent : () => true,
    };
    `,
  )(
    chatGptConversationInfo,
    conversationInfoFromSupportedUrl,
    () => null,
    chrome,
    browserTabScopes,
    browserSessionTargets,
    options.loadBindings || (async () => structuredClone(bindingsStore)),
    async (next) => {
      bindingsStore = structuredClone(next);
      saves.push(structuredClone(next));
      if (options.onSave) await options.onSave(next);
    },
    options.conversationInfoForTab || (async (tabId, opts) => {
      if (options.onConversationInfo) return options.onConversationInfo(tabId, opts);
      return null;
    }),
    options.postBrowserRegistry || (async (body) => {
      if (body.operation === "resource.observe") {
        if (body.kind === "account") return { resource: { resource_ref: `bra_${body.native_identity}` } };
        if (body.kind === "space") return { resource: { resource_ref: `brsp_${body.parent_ref}_${body.native_identity}` } };
        if (body.kind === "session") return { resource: { resource_ref: `brs_${body.parent_ref}_${body.native_identity}` } };
      }
      return { ok: true };
    }),
    options.protectBoundTab || (async (tabId) => ({ state: "foreground", tab_id: tabId })),
    options.fetchAgentTaskInbox || (async () => ({ ok: true, tasks: [] })),
    options.fetchStateFresh || (async () => ({ ok: true, workspaces: [] })),
    () => `hc:test-${++continuitySeq}`,
  );
  return {
    api,
    tabsState,
    onActivatedListeners,
    tabMessageCalls,
    browserTabScopes,
    browserSessionTargets,
    saves,
    getBindings: () => bindingsStore,
    setBindings: (next) => { bindingsStore = structuredClone(next); },
  };
}

test(
  "user clears stale account scope immediately on same-document account switch before slow observation finishes | Given tab 10 registered under account A on the active document | When the same document sends h2w_register for account B and pauses inside observeBrowserConversation | Then browserTabScopes and browserSessionTargets for account A are cleared immediately instead of staying bra_A during observation",
  { timeout: 10_000 },
  async () => {
    const convA = "https://chatgpt.com/c/10101010-1010-4010-8010-101010101010";
    const convB = "https://chatgpt.com/c/20202020-2020-4020-8020-202020202020";
    let pauseNextAccountObserve = false;
    let releaseBObserve;
    const h = createOwnershipHarness({
      postBrowserRegistry: async (body) => {
        if (body.operation === "resource.observe" && body.kind === "account" && pauseNextAccountObserve) {
          pauseNextAccountObserve = false;
          await new Promise((r) => { releaseBObserve = r; });
        }
        if (body.operation === "resource.observe") {
          if (body.kind === "account") return { resource: { resource_ref: `bra_${body.native_identity}` } };
          return { resource: { resource_ref: `brs_${body.parent_ref}_${body.native_identity}` } };
        }
        return { ok: true };
      },
    });
    const resA = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: convA,
      url: convA,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-same-1",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 10, url: convA }, frameId: 0, documentId: "doc-same", documentLifecycle: "active" });
    assert.equal(h.browserTabScopes.get(10)?.accountRef, "bra_acctA");
    assert.ok(h.browserSessionTargets.has(resA.browser_session_ref));

    pauseNextAccountObserve = true;
    const pendingB = h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: convB,
      url: convB,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-same-1",
      documentGeneration: 1,
      registrationAttempt: 2,
    }, { tab: { id: 10, url: convB }, frameId: 0, documentId: "doc-same", documentLifecycle: "active" });
    for (let i = 0; i < 30 && !releaseBObserve; i += 1) await Promise.resolve();
    assert.ok(releaseBObserve, "B registration must reach slow account.observe");

    assert.equal(h.browserTabScopes.get(10)?.accountRef ?? null, null,
      "stale account A scope must be cleared immediately on same-document account switch");
    assert.equal(h.browserSessionTargets.has(resA.browser_session_ref), false,
      "stale account A session target must be cleared immediately");

    releaseBObserve();
    const resB = await pendingB;
    assert.equal(resB?.browser_account_ref, "bra_acctB");
  },
);

test(
  "user blocks unobserved bind and unbind on A's tab after SW restart while allowing live same-account Project switching and second manual bind | Given an empty in-memory browserTabScopes after SW restart and a persisted account A binding | When content script does not answer before bind/state/unbind vs when a live content script re-registers for A | Then unobserved bind/unbind fail with identity-unobserved and hide A's binding, while live refresh lets A bind a second workspace and switch Project tabs",
  { timeout: 10_000 },
  async () => {
    const projectId = "g-p-6a89c078669481918c8eb70fdfd3d911";
    const projectKey = `https://chatgpt.com/g/${projectId}`;
    const conv1 = `${projectKey}/c/11111111-1111-4111-8111-111111111111`;
    const conv2 = `${projectKey}/c/22222222-2222-4222-8222-222222222222`;
    let h;
    const liveRefreshTabs = new Set();
    const tabInfos = {
      720: { convKey: conv1, url: conv1, site: "chatgpt", project_id: projectId, project_key: projectKey, conversation_id: "11111111-1111-4111-8111-111111111111", browserSessionRef: "brs_a_1" },
      721: { convKey: conv2, url: conv2, site: "chatgpt", project_id: projectId, project_key: projectKey, conversation_id: "22222222-2222-4222-8222-222222222222", browserSessionRef: "brs_a_2" },
    };
    h = createFullIsolationHarness({
      initialBindings: {
        [`${projectKey}::w1`]: {
          convKey: projectKey,
          workspace_id: "w1",
          workspace_label: "ws1 (w1)",
          site: "chatgpt",
          binding_scope: "project",
          project_id: projectId,
          project_key: projectKey,
          browser_account_ref: "bra_acctA",
          browser_session_ref: "brs_a_1",
          active_conv_key: conv1,
          tabId: 720,
          tabUrl: conv1,
          continuity_id: "hc:persisted-A",
          persistence: "explicit",
        },
      },
      tabs: {
        720: { id: 720, url: conv1, active: true, status: "complete" },
        721: { id: 721, url: conv2, active: false, status: "complete" },
      },
      onConversationInfo: async (tabId, opts) => {
        if (opts?.refreshObservation && liveRefreshTabs.has(tabId)) {
          const info = tabInfos[tabId];
          await h.api.dispatchRegister({
            type: "h2w_register",
            site: "chatgpt",
            convKey: info.convKey,
            url: info.url,
            accountNativeIdentity: "acctA",
            registrationInstanceId: `inst-${tabId}`,
            documentGeneration: 1,
            registrationAttempt: 1,
          }, { tab: { id: tabId, url: info.url }, frameId: 0, documentId: `doc-${tabId}`, documentLifecycle: "active" });
        }
        return tabInfos[tabId];
      },
    });

    // Phase A (unobserved after SW restart, silent/failed content script on A's tab 720):
    // 1) Activating A's own tab 720 while unobserved preserves A's existing tabId/active_conv_key.
    const bindingsBefore = h.getBindings();
    const sessionBefore = [{ storeKey: `${projectKey}::w1`, ...bindingsBefore[`${projectKey}::w1`] }];
    await h.api.adoptProjectConversationTarget(bindingsBefore, sessionBefore, tabInfos[720], 720, conv1, true);
    assert.equal(h.getBindings()[`${projectKey}::w1`]?.tabId, 720,
      "activating A's own bound tab while unobserved after SW restart must not clear tabId");
    assert.equal(h.getBindings()[`${projectKey}::w1`]?.active_conv_key, conv1,
      "activating A's own bound tab while unobserved must not clear active_conv_key");

    // 2) Account B (or unverified actor) trying h2w_bind while tab 720 remains unobserved must be refused.
    const deniedUnobservedBind = await h.api.dispatchBind({
      type: "h2w_bind",
      tabId: 720,
      workspace_id: "wB",
      workspace_label: "wsB (wB)",
    }, { tab: { id: 720, url: conv1 } });
    assert.equal(deniedUnobservedBind?.ok, false,
      "unobserved bind on A's tab must be refused instead of inferring A from sibling binding");
    assert.equal(deniedUnobservedBind?.error, "identity-unobserved");
    assert.equal(h.getBindings()[`${projectKey}::wB`], undefined,
      "refused unobserved bind must not persist wB or inherit A's continuity_id");
    assert.equal(h.getBindings()[`${projectKey}::w1`]?.tabId, 720,
      "refused unobserved bind must leave A's existing binding intact");
    assert.equal(h.getBindings()[`${projectKey}::w1`]?.continuity_id, "hc:persisted-A");

    // 3) h2w_state and h2w_unbind while tab 720 remains unobserved must not expose or delete A's binding.
    const unobservedState = await h.api.dispatchState(
      { type: "h2w_state", tabId: 720 },
      { url: "chrome-extension://test/control-center.html" },
    );
    assert.equal(unobservedState?.binding, null,
      "h2w_state on unobserved tab must not expose A's owned binding");
    assert.equal(unobservedState?.sessionBindings?.length, 0,
      "h2w_state on unobserved tab must filter out A's owned sessionBindings");

    const deniedUnobservedUnbind = await h.api.dispatchUnbind({
      type: "h2w_unbind",
      tabId: 720,
      binding_key: projectKey,
      workspace_id: "w1",
    }, { url: "chrome-extension://test/control-center.html" });
    assert.equal(deniedUnobservedUnbind?.ok, false,
      "h2w_unbind on unobserved tab must refuse instead of deleting A's owned binding");
    assert.equal(deniedUnobservedUnbind?.error, "identity-unobserved");
    assert.ok(h.getBindings()[`${projectKey}::w1`],
      "refused unobserved unbind must preserve A's binding");

    // Phase B (live content script on A's tabs after SW restart):
    liveRefreshTabs.add(720);
    liveRefreshTabs.add(721);

    // 4) h2w_state refreshes live observation and exposes A's binding.
    const refreshedState = await h.api.dispatchState(
      { type: "h2w_state", tabId: 720 },
      { url: "chrome-extension://test/control-center.html" },
    );
    assert.equal(refreshedState?.binding?.workspace_id, "w1",
      "h2w_state with live content script must refresh observation and expose A's binding");

    // 5) Second manual bind w2 on A's live tab recovers via refreshObservation and reuses A's continuity_id.
    const bindW2 = await h.api.dispatchBind({
      type: "h2w_bind",
      tabId: 720,
      workspace_id: "w2",
      workspace_label: "ws2 (w2)",
    }, { tab: { id: 720, url: conv1 } });
    assert.equal(bindW2?.ok, true);
    assert.equal(h.getBindings()[`${projectKey}::w2`]?.continuity_id, "hc:persisted-A",
      "second manual bind on A's live tab after SW restart must reuse A's continuity_id");
    assert.equal(h.getBindings()[`${projectKey}::w2`]?.browser_account_ref, "bra_acctA",
      "second manual bind on A's live tab must stamp A's browser_account_ref");
    assert.equal(h.getBindings()[`${projectKey}::w1`]?.tabId, 720,
      "second manual bind on A's tab must not clear w1's tabId");

    // 6) Activating A's second tab 721 via onActivated refreshes observation and switches Project target.
    h.tabsState.get(720).active = false;
    h.tabsState.get(721).active = true;
    for (const fn of h.onActivatedListeners) fn({ tabId: 721, windowId: 1 });
    for (let i = 0; i < 40 && h.getBindings()[`${projectKey}::w1`]?.tabId !== 721; i += 1) {
      await new Promise((r) => setTimeout(r, 5));
    }
    assert.equal(h.getBindings()[`${projectKey}::w1`]?.tabId, 721,
      "onActivated after SW restart must refresh observation and switch Project target to A's tab 721");
    assert.equal(h.getBindings()[`${projectKey}::w1`]?.active_conv_key, conv2);
  },
);

test(
  "user isolates sidebar state and unbind by account and protects auto-bind against concurrent writes | Given account A bound on a shared Project and watched tab | When account B opens sidebar h2w_state or attempts h2w_unbind, or autoBindWatchedSession saves concurrently with h2w_bind | Then B sees no binding of A, B cannot delete A's binding, and auto-bind preserves concurrent binding writes",
  { timeout: 10_000 },
  async () => {
    const projectId = "g-p-6a89c078669481918c8eb70fdfd3d922";
    const projectKey = `https://chatgpt.com/g/${projectId}`;
    const convA = `${projectKey}/c/33333333-3333-4333-8333-333333333333`;
    const convB = `${projectKey}/c/44444444-4444-4444-8444-444444444444`;
    const autoConv = "https://chatgpt.com/c/55555555-5555-4555-8555-555555555555";
    let releaseBuild;
    let buildPaused = false;
    const h = createFullIsolationHarness({
      initialBindings: {
        [`${projectKey}::wA`]: {
          convKey: projectKey,
          workspace_id: "wA",
          site: "chatgpt",
          binding_scope: "project",
          project_id: projectId,
          project_key: projectKey,
          browser_account_ref: "bra_acctA",
          active_conv_key: convA,
          tabId: 801,
          continuity_id: "hc:ownerA",
          persistence: "explicit",
        },
      },
      tabs: {
        801: { id: 801, url: convA, active: false, status: "complete" },
        802: { id: 802, url: convB, active: true, status: "complete" },
        803: { id: 803, url: autoConv, active: true, status: "complete" },
      },
      onConversationInfo: async (tabId) => {
        if (tabId === 802) {
          return { convKey: convB, url: convB, site: "chatgpt", project_id: projectId, project_key: projectKey, conversation_id: "44444444-4444-4444-8444-444444444444" };
        }
        return null;
      },
      fetchAgentTaskInbox: async () => ({
        ok: true,
        tasks: [{ task_id: "t1", workspace_id: "wAuto", lifecycle: "completed", terminal: true }],
      }),
      fetchStateFresh: async () => ({
        ok: true,
        workspaces: [{ id: "wAuto", label: "auto", roots: ["/tmp/auto"] }],
      }),
      protectBoundTab: async (tabId) => {
        if (tabId === 803 && !buildPaused) {
          buildPaused = true;
          await new Promise((r) => { releaseBuild = r; });
        }
        return { state: "foreground", tab_id: tabId };
      },
    });

    // Register B on tab 802 and A on tab 803.
    await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: convB,
      url: convB,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-802",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 802, url: convB }, frameId: 0, documentId: "doc-802", documentLifecycle: "active" });

    // Note 2: h2w_state from B's tab 802 must NOT expose A's binding on the Project.
    const stateB = await h.api.dispatchState({ type: "h2w_state", tabId: 802 });
    assert.equal(stateB?.binding, null, "account B sidebar must not show account A's binding as active");
    assert.deepEqual(stateB?.sessionBindings, [], "account B sidebar sessionBindings must exclude account A");

    // Note 2: h2w_unbind from B's tab 802 must NOT delete A's binding.
    const unbindB = await h.api.dispatchUnbind({ type: "h2w_unbind", tabId: 802, binding_key: projectKey, workspace_id: "wA" });
    assert.equal(unbindB?.ok, false, "account B must not be able to unbind account A's binding");
    assert.ok(h.getBindings()[`${projectKey}::wA`], "account A's binding must remain persisted");

    // Note 3: autoBindWatchedSession must reload bindings before save so concurrent h2w_bind survives.
    await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: autoConv,
      url: autoConv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-803",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 803, url: autoConv }, frameId: 0, documentId: "doc-803", documentLifecycle: "active" });
    const autoBindP = h.api.autoBindWatchedSession({
      browser_session_ref: "brs_bra_acctA_55555555-5555-4555-8555-555555555555",
      convKey: autoConv,
      binding_key: autoConv,
      pageInfo: conversationInfoFromSupportedUrl(autoConv),
      tabId: 803,
      account_ref: "bra_acctA",
      generation: 1,
    });
    for (let i = 0; i < 40 && !releaseBuild; i += 1) await Promise.resolve();
    assert.ok(releaseBuild, "autoBindWatchedSession must pause during record construction");

    // Concurrent write lands in storage while autoBindWatchedSession is paused.
    const current = h.getBindings();
    current[`${autoConv}::wManual`] = { convKey: autoConv, workspace_id: "wManual", persistence: "explicit", browser_account_ref: "bra_acctA" };
    h.setBindings(current);

    releaseBuild();
    await autoBindP;
    assert.ok(h.getBindings()[`${autoConv}::wAuto`], "auto-bind record must be saved");
    assert.ok(h.getBindings()[`${autoConv}::wManual`], "concurrent manual binding must not be clobbered by stale auto-bind snapshot");
  },
);

test(
  "user prevents late h2w_clear_scope and retired documents from overriding a newer active document | Given old document A paused in h2w_clear_scope while new document B registers and binds tab 10, and retired document A sending delayed active-lifecycle hello or higher-attempt register | When delayed messages arrive | Then B's binding stays intact and retired A cannot reclaim the active document",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/66666666-6666-4666-8666-666666666666";
    let pauseNextLoad = false;
    let releaseClearLoad;
    const h = createFullIsolationHarness({
      tabs: { 10: { id: 10, url: conv, active: true, status: "complete" } },
      loadBindings: async () => {
        if (pauseNextLoad) {
          pauseNextLoad = false;
          await new Promise((r) => { releaseClearLoad = r; });
        }
        return structuredClone(h.getBindings());
      },
    });

    // Document A registers attempt 1, then triggers pagehide h2w_clear_scope that pauses at loadBindings.
    await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-doc-A",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 10, url: conv }, frameId: 0, documentId: "doc-A", documentLifecycle: "active" });

    pauseNextLoad = true;
    const lateClearP = h.api.dispatchClearScope({
      type: "h2w_clear_scope",
      registrationInstanceId: "inst-doc-A",
      documentGeneration: 1,
      registrationAttempt: 2,
    }, { tab: { id: 10, url: conv }, frameId: 0, documentId: "doc-A", documentLifecycle: "active" });
    for (let i = 0; i < 30 && !releaseClearLoad; i += 1) await Promise.resolve();
    assert.ok(releaseClearLoad, "h2w_clear_scope must pause at loadBindings");

    // Document B (account B) loads, registers, and holds a binding on tab 10.
    h.setBindings({
      [`${conv}::wB`]: {
        convKey: conv,
        workspace_id: "wB",
        site: "chatgpt",
        browser_account_ref: "bra_acctB",
        tabId: 10,
        continuity_id: "hc:docB",
        persistence: "explicit",
      },
    });
    const regB = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctB",
      registrationInstanceId: "inst-doc-B",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 10, url: conv }, frameId: 0, documentId: "doc-B", documentLifecycle: "active" });
    assert.equal(regB?.bound, true);
    assert.equal(h.getBindings()[`${conv}::wB`]?.tabId, 10);

    // Blocker 4A: Now old document A's h2w_clear_scope resumes — must NOT revoke B's tabId!
    releaseClearLoad();
    await lateClearP;
    assert.equal(h.getBindings()[`${conv}::wB`]?.tabId, 10,
      "late h2w_clear_scope from old doc A must not revoke doc B's binding tabId");

    // Blocker 4B: Retired doc A sends delayed h2w_hello (active) or h2w_register (same docGen=1, higher attempt=3, no BFCache).
    h.api.dispatchHello({
      type: "h2w_hello",
      version: "0.1.259",
      registrationInstanceId: "inst-doc-A",
      documentGeneration: 1,
    }, { tab: { id: 10, url: conv }, frameId: 0, documentId: "doc-A", documentLifecycle: "active" });
    assert.equal(h.browserTabScopes.get(10)?.accountRef, "bra_acctB",
      "retired doc A's delayed h2w_hello without BFCache/docGen bump must not clear doc B's scope");

    const reclaimA = await h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv,
      url: conv,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-doc-A",
      documentGeneration: 1,
      registrationAttempt: 3,
    }, { tab: { id: 10, url: conv }, frameId: 0, documentId: "doc-A", documentLifecycle: "active" });
    assert.equal(reclaimA?.stale, true,
      "retired doc A with same docGen and restoredFromBfcache=false must not reclaim active doc B");
    assert.equal(h.browserTabScopes.get(10)?.accountRef, "bra_acctB");
  },
);

test(
  "user blocks closed unregistered tab bind and prevents slow registration from resurrecting unbound binding | Given an unregistered tab 50 that closes during h2w_bind and a bound tab 51 whose sole binding is deleted by h2w_unbind while h2w_register is paused at protectBoundTab | When both resume | Then tab 50 does not persist a binding and tab 51 does not resurrect the deleted binding",
  { timeout: 10_000 },
  async () => {
    const conv50 = "https://chat.z.ai/c/77777777-7777-4777-8777-777777777777";
    const conv51 = "https://chatgpt.com/c/88888888-8888-4888-8888-888888888888";
    let releaseProtect50;
    let releaseProtect51;
    const h = createFullIsolationHarness({
      initialBindings: {
        [`${conv51}::w51`]: {
          convKey: conv51,
          workspace_id: "w51",
          site: "chatgpt",
          browser_account_ref: "bra_acctA",
          tabId: 51,
          continuity_id: "hc:51",
          persistence: "explicit",
        },
      },
      tabs: {
        50: { id: 50, url: conv50, active: true, status: "complete" },
        51: { id: 51, url: conv51, active: true, status: "complete" },
      },
      onConversationInfo: async (tabId) => (
        tabId === 50 ? { convKey: conv50, url: conv50, site: "z.ai", conversation_id: "77777777-7777-4777-8777-777777777777" } : null
      ),
      protectBoundTab: async (tabId) => {
        if (tabId === 50) await new Promise((r) => { releaseProtect50 = r; });
        if (tabId === 51) await new Promise((r) => { releaseProtect51 = r; });
        return { state: "foreground", tab_id: tabId };
      },
    });

    // Blocker 5A: tab 50 has NO prior registration in tabRegistrationStates; closes during protectBoundTab in h2w_bind.
    const bind50P = h.api.dispatchBind({
      type: "h2w_bind",
      tabId: 50,
      workspace_id: "w50",
      workspace_label: "ws50 (w50)",
    }, { tab: { id: 50, url: conv50 } });
    for (let i = 0; i < 30 && !releaseProtect50; i += 1) await Promise.resolve();
    assert.ok(releaseProtect50, "tab 50 h2w_bind must pause at protectBoundTab");

    h.api.reclaimClosedTabState(50);
    releaseProtect50({ state: "closed", tab_id: null });
    const bind50Res = await bind50P;
    assert.equal(bind50Res?.ok, false, "closed unregistered tab must not persist a binding");
    assert.equal(h.getBindings()[`${conv50}::w50`], undefined);

    // Blocker 5B: tab 51 starts slow h2w_register; while paused at protectBoundTab, h2w_unbind deletes sole binding.
    const reg51P = h.api.dispatchRegister({
      type: "h2w_register",
      site: "chatgpt",
      convKey: conv51,
      url: conv51,
      accountNativeIdentity: "acctA",
      registrationInstanceId: "inst-51",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 51, url: conv51 }, frameId: 0, documentId: "doc-51", documentLifecycle: "active" });
    for (let i = 0; i < 40 && !releaseProtect51; i += 1) await Promise.resolve();
    assert.ok(releaseProtect51, "tab 51 h2w_register must pause at protectBoundTab");

    const unbind51 = await h.api.dispatchUnbind({ type: "h2w_unbind", tabId: 51, binding_key: conv51, workspace_id: "w51" });
    assert.equal(unbind51?.ok, true);
    assert.equal(Object.keys(h.getBindings()).length, 0, "storage is now empty after unbind");

    releaseProtect51({ state: "foreground", tab_id: 51 });
    const reg51Res = await reg51P;
    assert.equal(reg51Res?.bound, false, "slow registration must not report bound=true after unbind");
    assert.equal(h.getBindings()[`${conv51}::w51`], undefined,
      "slow registration must not resurrect the sole binding deleted by unbind");
  },
);

test(
  "user blocks account B h2w_turn_ended and h2w_turn_started from updating account A continuity and blocks cross-account held source turn replay | Given tab 90 registered to account B on a conversation bound to account A plus a held source turn from account A | When h2w_turn_ended, h2w_turn_started, or replayHeldSourceTurn runs | Then zero continuity turns are posted for account A, account A binding continuity_id is untouched, and held source turn is not replayed under account B",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/99999999-9999-4999-8999-999999999999";
    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const sliceBg = (startMarker, endMarker, what) => {
      const start = bgSource.indexOf(startMarker);
      const end = bgSource.indexOf(endMarker, start);
      assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
      return bgSource.slice(start, end);
    };
    const ownershipSource = sliceBg(
      "// ---- WebChat registration ownership and document generation (begin) ----",
      "// ---- WebChat registration ownership and document generation (end) ----",
      "ownership",
    );
    const queuedActorSource = sliceBg(
      "function queuedInsertActorAccountRef(",
      "\nasync function queuedInsertStateForConversation(",
      "queuedInsertActorAccountRef",
    );
    const heldSource = sliceBg(
      "function heldSourceTurnKey(",
      "\n// Trusted local Extension IPC:",
      "held source turn",
    );
    const turnStartedSource = sliceBg(
      '  if (msg?.type === "h2w_turn_started") {',
      '\n  if (msg?.type === "h2w_continuity_backfill") {',
      "h2w_turn_started",
    );
    const turnEndedSource = sliceBg(
      '  if (msg?.type === "h2w_turn_ended") {',
      '\n  if (msg?.type === "h2w_handoff_start") {',
      "h2w_turn_ended",
    );

    let bindingsStore = {
      [`${conv}::wA`]: {
        convKey: conv,
        workspace_id: "wA",
        site: "chatgpt",
        browser_account_ref: "bra_acctA",
        tabId: 90,
        continuity_id: "hc:acctA",
        persistence: "explicit",
      },
    };
    const journalAppends = [];
    const sourceObserves = [];
    const browserTabScopes = new Map([[90, { provider: "chatgpt", accountRef: "bra_acctB", generation: 2 }]]);
    const browserSessionTargets = new Map([
      ["brs_acctB", { provider: "chatgpt", tabId: 90, convKey: conv, conversationId: "99999999-9999-4999-8999-999999999999", accountRef: "bra_acctB", generation: 2 }],
    ]);
    const tabRegistrationStates = new Map([[90, { identityStatus: "observed", activeAccountNativeIdentity: "acctB" }]]);

    const h = new Function(
      "bindingsBox",
      "journalAppends",
      "sourceObserves",
      "browserTabScopes",
      "browserSessionTargets",
      "tabRegistrationStates",
      `
      const CFG = { herdrMcpUrl: "http://127.0.0.1:8772" };
      const SOURCE_TURN_REGISTRATION_CODE = "browser_current_turn_registration_required";
      const SOURCE_TURN_HOLD_TTL_MS = 300000;
      const SOURCE_TURN_HOLD_MAX = 16;
      const heldSourceTurns = new Map();
      const browserEndpoint = { endpoint_ref: "bep_test" };
      const browserEndpointView = (e) => e;
      const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
      const validBrowserProfileSeed = () => true;
      const callLog = () => {};
      const warnLog = () => {};
      const configReady = Promise.resolve();
      const getProviderEntry = (site) => (site === "chatgpt" ? { site: "chatgpt", tier: "core" } : null);
      const experimentalSiteEnabled = () => true;
      const browserConversationInfoFromSupportedUrl = (url) => ({
        site: "chatgpt",
        convKey: url,
        conversation_id: "99999999-9999-4999-8999-999999999999",
        project_id: null,
      });
      const bindingsForConv = (b, convKey) => Object.entries(b)
        .filter(([, v]) => v && v.convKey === convKey)
        .map(([storeKey, v]) => ({ storeKey, ...v }));
      const normalizeWorkspaceId = (b) => b?.workspace_id || null;
      const loadBindings = async () => structuredClone(bindingsBox.value);
      const saveBindings = async (next) => { bindingsBox.value = structuredClone(next); };
      const postBrowserRegistry = async (payload) => { sourceObserves.push(payload); return { ok: true }; };
      const drainDurableSelfArchive = async () => {};
      const handleHandoffTurnEnded = async () => ({ handled: false });
      const resolveJournalContinuityId = async () => "hc:resolved";
      const journalAppendContinuityTurn = async (p) => { journalAppends.push(p); return { ok: true, durable: true }; };
      const journalAppendFinalizedTurn = async (p) => { journalAppends.push(p); return { ok: true, durable: true }; };
      const queuedInsertStateForConversationStrict = async () => ({ count: 0 });
      const maybeIdleNudge = async () => ({ nudged: false, reason: "unbound" });
      ${ownershipSource.replace("const tabRegistrationStates = new Map();", "// tabRegistrationStates injected")}
      ${queuedActorSource}
      ${heldSource}
      async function dispatchTurnStarted(msg, sender) {
        return await new Promise((sendResponse) => {
          ${turnStartedSource}
        });
      }
      async function dispatchTurnEnded(msg, sender) {
        return await new Promise((sendResponse) => {
          ${turnEndedSource}
        });
      }
      return {
        dispatchTurnStarted,
        dispatchTurnEnded,
        holdSourceTurnForLateSession,
        replayHeldSourceTurn,
        heldSourceTurns,
      };
      `,
    )(
      { get value() { return bindingsStore; }, set value(v) { bindingsStore = v; } },
      journalAppends,
      sourceObserves,
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
    );

    const senderB = { tab: { id: 90, url: conv }, frameId: 0, documentLifecycle: "active" };
    const endedRes = await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: conv,
      userText: "user prompt",
      assistantText: "account B answer",
      startedAt: 1000,
      endedAt: 2000,
    }, senderB);
    assert.equal(journalAppends.length, 0,
      "account B h2w_turn_ended must not journal into account A's continuity chain");
    assert.equal(bindingsStore[`${conv}::wA`]?.continuity_id, "hc:acctA");

    const startedRes = await h.dispatchTurnStarted({
      type: "h2w_turn_started",
      convKey: conv,
      userText: "account B prompt",
      startedAt: 2100,
    }, senderB);
    assert.equal(startedRes?.ok, false, "account B h2w_turn_started on account A binding must be refused");
    assert.equal(journalAppends.length, 0,
      "account B h2w_turn_started must not journal into account A's continuity chain");

    h.holdSourceTurnForLateSession({
      tabId: 89,
      convKey: conv,
      userText: "account A source turn",
      observedAt: 2200,
      accountRef: "bra_acctA",
    });
    const replayOtherTab = await h.replayHeldSourceTurn({ tabId: 90, convKey: conv, accountRef: "bra_acctB" });
    assert.equal(replayOtherTab, null,
      "account A held source turn on tab 89 must not replay onto tab 90 / account B");
    assert.equal(sourceObserves.filter((p) => p.user_text === "account A source turn").length, 0);
  },
);

test(
  "user isolates continuity resolve caches and authoritative Work Memory lookups by account | Given account A and account B sharing one conversation URL | When resolveJournalContinuityId, chatGptHandoffDurability, and resolveAuthoritativeWorkMemory run | Then caches are separated by account/session and requests carry verified scope",
  { timeout: 10_000 },
  async () => {
    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const conv = "https://chatgpt.com/c/12121212-1212-4121-8121-121212121212";
    const resolveCalls = [];
    const searchCalls = [];

    const durabilityStart = bgSource.indexOf("const HANDOFF_DURABILITY_TTL_MS =");
    const durabilityEnd = bgSource.indexOf("\nfunction latestTransferForConversation(", durabilityStart);
    assert.ok(durabilityStart >= 0 && durabilityEnd > durabilityStart, "durability helpers must remain extractable");
    const durabilitySource = bgSource.slice(durabilityStart, durabilityEnd);

    const authStart = bgSource.indexOf("async function resolveAuthoritativeWorkMemory(");
    const authEnd = bgSource.indexOf("\nasync function authoritativeGoalAndRevision(", authStart);
    assert.ok(authStart >= 0 && authEnd > authStart, "resolveAuthoritativeWorkMemory must remain extractable");
    const authSource = bgSource.slice(authStart, authEnd);

    const h = new Function(
      "resolveCalls",
      "searchCalls",
      `
      const CFG = { herdrMcpUrl: "http://127.0.0.1:8772" };
      const CONTINUITY_IPCC_TIMEOUT_MS = 12000;
      const continuityResolveUrl = () => "http://127.0.0.1:8772/extension/continuity/resolve";
      const browserConversationInfoFromSupportedUrl = () => ({
        site: "chatgpt",
        conversation_id: "12121212-1212-4121-8121-121212121212",
      });
      const localHerdrFetch = async (_url, init) => {
        const body = JSON.parse(init.body);
        resolveCalls.push(body);
        const chain = body.account_ref === "bra_acctB" || body.session_ref === "brs_B"
          ? "hc:chainB"
          : (body.account_ref === "bra_acctA" || body.session_ref === "brs_A" ? "hc:chainA" : "hc:bare");
        return {
          ok: true,
          status: 200,
          json: async () => ({ ok: true, continuity_id: chain }),
        };
      };
      const supervisorCallHerdr = async (method, params) => {
        searchCalls.push({ method, params });
        return {
          ok: true,
          resolution: "unique_exact",
          candidates: [{
            continuity_id: "hc:chainA",
            work_memory: {
              project_ref: "p1",
              repo_id: "r1",
              work_chain_id: "wc_11111111111111111111111111111111",
            },
          }],
        };
      };
      const resolveAuthoritativeWorkMemoryLocator = (c, expected) => ({
        ok: c.continuity_id === expected,
        locator: c.work_memory,
        continuity_id: c.continuity_id,
      });
      ${durabilitySource}
      ${authSource}
      return {
        resolveJournalContinuityId,
        chatGptHandoffDurability,
        resolveAuthoritativeWorkMemory,
      };
      `,
    )(resolveCalls, searchCalls);

    const cidA = await h.resolveJournalContinuityId(conv, {
      provider: "chatgpt",
      accountRef: "bra_acctA",
      sessionRef: "brs_A",
    });
    const cidB = await h.resolveJournalContinuityId(conv, {
      provider: "chatgpt",
      accountRef: "bra_acctB",
      sessionRef: "brs_B",
    });
    assert.equal(cidA, "hc:chainA");
    assert.equal(cidB, "hc:chainB",
      "resolveJournalContinuityId cache for account A must not bleed into account B");
    assert.equal(resolveCalls.some((b) => b.account_ref === "bra_acctB" && b.session_ref === "brs_B"), true);

    const durA = await h.chatGptHandoffDurability(
      { site: "chatgpt", conversation_id: "12121212-1212-4121-8121-121212121212" },
      [{ continuity_id: "hc:chainA" }],
      { provider: "chatgpt", accountRef: "bra_acctA", sessionRef: "brs_A" },
    );
    const durB = await h.chatGptHandoffDurability(
      { site: "chatgpt", conversation_id: "12121212-1212-4121-8121-121212121212" },
      [{ continuity_id: "hc:chainA" }],
      { provider: "chatgpt", accountRef: "bra_acctB", sessionRef: "brs_B" },
    );
    assert.equal(durA.continuity_id, "hc:chainA");
    assert.equal(durB.continuity_id, "hc:chainB",
      "handoffDurabilityCache must not return account A durability for account B");

    const wm = await h.resolveAuthoritativeWorkMemory(
      { continuity_id: "hc:chainA", browser_session_ref: "brs_A", browser_account_ref: "bra_acctA" },
      "12121212-1212-4121-8121-121212121212",
      null,
    );
    assert.equal(wm.ok, true);
    assert.equal(searchCalls[0]?.params?.session_ref, "brs_A",
      "resolveAuthoritativeWorkMemory must attach session_ref to continuity.search");
  },
);

test(
  "user blocks switched-tab snapshot reads and foreign continuity adoption | Given a registered tab that switches accounts before or during a snapshot plus bindings for accounts A and B | When requestOwnedTabSnapshot or adoptContinuityOwner runs | Then switched/mismatched snapshots are blocked and adoptContinuityOwner leaves account A bindings untouched",
  { timeout: 10_000 },
  async () => {
    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const conv = "https://chatgpt.com/c/34343434-3434-4343-8343-343434343434";
    const sliceBg = (startMarker, endMarker, what) => {
      const start = bgSource.indexOf(startMarker);
      const end = bgSource.indexOf(endMarker, start);
      assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
      return bgSource.slice(start, end);
    };
    const ownershipSource = sliceBg(
      "// ---- WebChat registration ownership and document generation (begin) ----",
      "// ---- WebChat registration ownership and document generation (end) ----",
      "ownership",
    );
    const adoptSource = sliceBg(
      "async function adoptContinuityOwner(",
      "\nasync function reconcileBindingsWithLiveWorkspaces(",
      "adoptContinuityOwner",
    );

    let bindingsStore = {
      [`${conv}::wA`]: { convKey: conv, workspace_id: "wA", site: "chatgpt", browser_account_ref: "bra_acctA", continuity_id: "hc:shared" },
      [`${conv}::wB`]: { convKey: conv, workspace_id: "wB", site: "chatgpt", browser_account_ref: "bra_acctB", continuity_id: "hc:shared" },
    };
    const browserTabScopes = new Map([[71, { provider: "chatgpt", accountRef: "bra_acctB", observationGeneration: 3 }]]);
    const browserSessionTargets = new Map([
      ["brs_acctA", { provider: "chatgpt", tabId: 70, convKey: conv, conversationId: "34343434-3434-4343-8343-343434343434", accountRef: "bra_acctA", generation: 1 }],
      ["brs_acctB", { provider: "chatgpt", tabId: 71, convKey: conv, conversationId: "34343434-3434-4343-8343-343434343434", accountRef: "bra_acctB", generation: 3 }],
    ]);
    const tabRegistrationStates = new Map([[71, { identityStatus: "observed", activeAccountNativeIdentity: "acctB" }]]);

    const h = new Function(
      "bindingsBox",
      "browserTabScopes",
      "browserSessionTargets",
      "tabRegistrationStates",
      `
      const browserEndpoint = { endpoint_ref: "bep_test" };
      const browserEndpointView = (e) => e;
      const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
      const validBrowserProfileSeed = () => true;
      const callLog = () => {};
      const getProviderEntry = (site) => (site === "chatgpt" ? { site: "chatgpt", tier: "core" } : null);
      const experimentalSiteEnabled = () => true;
      const browserConversationInfoFromSupportedUrl = () => ({ site: "chatgpt", conversation_id: "34343434-3434-4343-8343-343434343434" });
      const bindingsForConv = (b, convKey) => Object.entries(b)
        .filter(([, v]) => v && v.convKey === convKey)
        .map(([storeKey, v]) => ({ storeKey, ...v }));
      const loadBindings = async () => structuredClone(bindingsBox.value);
      const saveBindings = async (next) => { bindingsBox.value = structuredClone(next); };
      const broadcastControlMessage = () => {};
      ${ownershipSource.replace("const tabRegistrationStates = new Map();", "// tabRegistrationStates injected")}
      ${adoptSource}
      return { requestOwnedTabSnapshot, adoptContinuityOwner };
      `,
    )(
      { get value() { return bindingsStore; }, set value(v) { bindingsStore = v; } },
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
    );

    let sendCount = 0;
    const preMismatch = await h.requestOwnedTabSnapshot({
      tabId: 71,
      site: "chatgpt",
      convKey: conv,
      expectedAccountRef: "bra_acctA",
      expectedSessionRef: "brs_acctA",
      sendMessage: async () => { sendCount += 1; return { ok: true, assistantText: "wrong account" }; },
    });
    assert.equal(preMismatch.ok, false);
    assert.equal(preMismatch.blocked, true);
    assert.equal(preMismatch.assistantText, "");
    assert.equal(sendCount, 0, "mismatched tab must fail closed before sending h2w_snapshot_turn");

    const midFlightSwitch = await h.requestOwnedTabSnapshot({
      tabId: 71,
      site: "chatgpt",
      convKey: conv,
      expectedAccountRef: "bra_acctB",
      expectedSessionRef: "brs_acctB",
      sendMessage: async (payload) => {
        assert.equal(payload.expectedAccountRef, "bra_acctB");
        assert.equal(payload.expectedSessionRef, "brs_acctB");
        browserTabScopes.set(71, { provider: "chatgpt", accountRef: "bra_acctA", observationGeneration: 4 });
        return { ok: true, assistantText: "post-switch leak" };
      },
    });
    assert.equal(midFlightSwitch.ok, false);
    assert.equal(midFlightSwitch.blocked, true);
    assert.equal(midFlightSwitch.assistantText, "", "mid-flight account switch must discard snapshot text");

    const adopted = await h.adoptContinuityOwner(conv, "hc:shared", "hc:canonicalB", { accountRef: "bra_acctB" });
    assert.equal(adopted, true);
    assert.equal(bindingsStore[`${conv}::wA`].continuity_id, "hc:shared",
      "adoptContinuityOwner for account B must leave account A binding continuity_id untouched");
    assert.equal(bindingsStore[`${conv}::wB`].continuity_id, "hc:canonicalB");
  },
);

test(
  "user blocks forged msg.account and unobserved ChatGPT tabs in h2w_turn_ended while keeping z.ai functional | Given tab 91 registered to account B without session_ref and tab 92 unobserved without accountRef | When late h2w_turn_ended messages arrive forging account A or an explicit continuity_id while a z.ai tab reports a turn | Then forged and unobserved ChatGPT turns append nothing while z.ai still journals",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/56565656-5656-4565-8565-565656565656";
    const zaiConv = "https://chat.z.ai/c/zai-acc7b-check";
    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const sliceBg = (startMarker, endMarker, what) => {
      const start = bgSource.indexOf(startMarker);
      const end = bgSource.indexOf(endMarker, start);
      assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
      return bgSource.slice(start, end);
    };
    const ownershipSource = sliceBg(
      "// ---- WebChat registration ownership and document generation (begin) ----",
      "// ---- WebChat registration ownership and document generation (end) ----",
      "ownership",
    );
    const queuedActorSource = sliceBg(
      "function queuedInsertActorAccountRef(",
      "\nasync function queuedInsertStateForConversation(",
      "queuedInsertActorAccountRef",
    );
    const turnEndedSource = sliceBg(
      '  if (msg?.type === "h2w_turn_ended") {',
      '\n  if (msg?.type === "h2w_handoff_start") {',
      "h2w_turn_ended",
    );

    const bindingsStore = {
      [`${zaiConv}::wZ`]: {
        convKey: zaiConv,
        workspace_id: "wZ",
        site: "z.ai",
        tabId: 93,
        continuity_id: "hc:zai",
        persistence: "explicit",
      },
    };
    const journalAppends = [];
    const browserTabScopes = new Map([
      [91, { provider: "chatgpt", accountRef: "bra_acctB", observationGeneration: 2 }],
    ]);
    const browserSessionTargets = new Map();
    const tabRegistrationStates = new Map([
      [91, { identityStatus: "observed", activeAccountNativeIdentity: "acctB" }],
    ]);

    const h = new Function(
      "bindingsStore",
      "journalAppends",
      "browserTabScopes",
      "browserSessionTargets",
      "tabRegistrationStates",
      `
      const browserEndpoint = { endpoint_ref: "bep_test" };
      const browserEndpointView = (e) => e;
      const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
      const validBrowserProfileSeed = () => true;
      const callLog = () => {};
      const getProviderEntry = (site) => (site === "chatgpt" || site === "z.ai" ? { site, tier: "core" } : null);
      const experimentalSiteEnabled = () => true;
      const browserConversationInfoFromSupportedUrl = (url) => (
        String(url).includes("chat.z.ai")
          ? { site: "z.ai", convKey: url, conversation_id: "zai-acc7b-check", project_id: null }
          : { site: "chatgpt", convKey: url, conversation_id: "56565656-5656-4565-8565-565656565656", project_id: null }
      );
      const bindingsForConv = (b, convKey) => Object.entries(b)
        .filter(([, v]) => v && v.convKey === convKey)
        .map(([storeKey, v]) => ({ storeKey, ...v }));
      const normalizeWorkspaceId = (b) => b?.workspace_id || null;
      const loadBindings = async () => structuredClone(bindingsStore);
      const drainDurableSelfArchive = async () => {};
      const handleHandoffTurnEnded = async () => ({ handled: false });
      const resolveJournalContinuityId = async () => "hc:acctA";
      const journalAppendFinalizedTurn = async (p) => { journalAppends.push(p); return { ok: true, durable: true }; };
      const queuedInsertStateForConversationStrict = async () => ({ count: 0 });
      const maybeIdleNudge = async () => ({ nudged: false, reason: "unbound" });
      ${ownershipSource.replace("const tabRegistrationStates = new Map();", "// tabRegistrationStates injected")}
      ${queuedActorSource}
      async function dispatchTurnEnded(msg, sender) {
        return await new Promise((sendResponse) => {
          ${turnEndedSource}
        });
      }
      return { dispatchTurnEnded };
      `,
    )(
      bindingsStore,
      journalAppends,
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
    );

    const senderB = { tab: { id: 91, url: conv }, frameId: 0, documentLifecycle: "active" };
    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: conv,
      continuity_id: "hc:acctA",
      account: "bra_acctA",
      userText: "forged prompt",
      assistantText: "forged answer",
      startedAt: 1000,
      endedAt: 2000,
    }, senderB);
    assert.equal(journalAppends.length, 0,
      "late h2w_turn_ended from tab B with forged msg.account=bra_acctA must not journal onto account A continuity");

    const senderUnobserved = { tab: { id: 92, url: conv }, frameId: 0, documentLifecycle: "active" };
    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: conv,
      continuity_id: "hc:acctA",
      account: "bra_acctA",
      userText: "unobserved forged prompt",
      assistantText: "unobserved forged answer",
      startedAt: 2100,
      endedAt: 2200,
    }, senderUnobserved);
    assert.equal(journalAppends.length, 0,
      "unobserved ChatGPT tab with msg.account must not journal onto account A continuity");

    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: conv,
      continuity_id: "hc:acctA",
      userText: "unobserved prompt",
      assistantText: "unobserved answer",
      startedAt: 2300,
      endedAt: 2400,
    }, senderUnobserved);
    assert.equal(journalAppends.length, 0,
      "unobserved ChatGPT tab without observed account must not journal onto explicit continuity_id");

    const senderZai = { tab: { id: 93, url: zaiConv }, frameId: 0, documentLifecycle: "active" };
    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: zaiConv,
      userText: "zai prompt",
      assistantText: "zai answer",
      startedAt: 2500,
      endedAt: 2600,
    }, senderZai);
    assert.equal(journalAppends.length, 1, "z.ai tab without accountRef must continue journaling cleanly");
    assert.equal(journalAppends[0].continuityId, "hc:zai");
  },
);

test(
  "user blocks unobserved ChatGPT tabs without continuity_id or with accountless local bindings from resolving or writing while keeping observed ChatGPT and DeepSeek working | Given unobserved ChatGPT tabs without continuity_id or with a binding lacking browser_account_ref, an observed ChatGPT dispatch-bound tab, and a DeepSeek tab without accountRef | When h2w_turn_ended runs | Then unobserved ChatGPT tabs issue zero resolve and zero journal calls while observed ChatGPT and DeepSeek resolve and journal cleanly",
  { timeout: 10_000 },
  async () => {
    const convNoBinding = "https://chatgpt.com/c/78787878-7878-4787-8787-787878787878";
    const convLegacyBinding = "https://chatgpt.com/c/89898989-8989-4898-8898-898989898989";
    const convObservedDispatch = "https://chatgpt.com/c/90909090-9090-4909-8909-909090909090";
    const dsConv = "https://chat.deepseek.com/a/chat/s/ds-acc7c-check";

    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const sliceBg = (startMarker, endMarker, what) => {
      const start = bgSource.indexOf(startMarker);
      const end = bgSource.indexOf(endMarker, start);
      assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
      return bgSource.slice(start, end);
    };
    const ownershipSource = sliceBg(
      "// ---- WebChat registration ownership and document generation (begin) ----",
      "// ---- WebChat registration ownership and document generation (end) ----",
      "ownership",
    );
    const queuedActorSource = sliceBg(
      "function queuedInsertActorAccountRef(",
      "\nasync function queuedInsertStateForConversation(",
      "queuedInsertActorAccountRef",
    );
    const turnEndedSource = sliceBg(
      '  if (msg?.type === "h2w_turn_ended") {',
      '\n  if (msg?.type === "h2w_handoff_start") {',
      "h2w_turn_ended",
    );

    const bindingsStore = {
      [`${convLegacyBinding}::wLegacy`]: {
        convKey: convLegacyBinding,
        workspace_id: "wLegacy",
        site: "chatgpt",
        tabId: 102,
        continuity_id: "hc:legacy-unowned",
        persistence: "explicit",
      },
      [`${dsConv}::wDs`]: {
        convKey: dsConv,
        workspace_id: "wDs",
        site: "deepseek",
        tabId: 104,
        continuity_id: "hc:deepseek",
        persistence: "explicit",
      },
    };
    const resolveCalls = [];
    const journalAppends = [];
    const browserTabScopes = new Map([
      [103, { provider: "chatgpt", accountRef: "bra_acctA", observationGeneration: 3 }],
    ]);
    const browserSessionTargets = new Map([
      [
        "brs_acctA",
        {
          provider: "chatgpt",
          tabId: 103,
          convKey: convObservedDispatch,
          conversationId: "90909090-9090-4909-8909-909090909090",
          accountRef: "bra_acctA",
          generation: 3,
        },
      ],
    ]);
    const tabRegistrationStates = new Map([
      [103, { identityStatus: "observed", activeAccountNativeIdentity: "acctA" }],
    ]);

    const h = new Function(
      "bindingsStore",
      "resolveCalls",
      "journalAppends",
      "browserTabScopes",
      "browserSessionTargets",
      "tabRegistrationStates",
      `
      const browserEndpoint = { endpoint_ref: "bep_test" };
      const browserEndpointView = (e) => e;
      const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
      const validBrowserProfileSeed = () => true;
      const callLog = () => {};
      const getProviderEntry = (site) => (
        site === "chatgpt" || site === "deepseek" ? { site, tier: "core" } : null
      );
      const experimentalSiteEnabled = () => true;
      const browserConversationInfoFromSupportedUrl = (url) => {
        const raw = String(url || "");
        if (raw.includes("chat.deepseek.com")) {
          return { site: "deepseek", convKey: raw, conversation_id: "ds-acc7c-check", project_id: null };
        }
        return {
          site: "chatgpt",
          convKey: raw,
          conversation_id: raw.split("/c/")[1] || null,
          project_id: null,
        };
      };
      const bindingsForConv = (b, convKey) => Object.entries(b)
        .filter(([, v]) => v && v.convKey === convKey)
        .map(([storeKey, v]) => ({ storeKey, ...v }));
      const normalizeWorkspaceId = (b) => b?.workspace_id || null;
      const loadBindings = async () => structuredClone(bindingsStore);
      const drainDurableSelfArchive = async () => {};
      const handleHandoffTurnEnded = async () => ({ handled: false });
      const resolveJournalContinuityId = async (convKey, scope) => {
        resolveCalls.push({ convKey, scope });
        return scope?.accountRef ? "hc:dispatch-acctA" : "hc:acctA-leaked";
      };
      const journalAppendFinalizedTurn = async (p) => { journalAppends.push(p); return { ok: true, durable: true }; };
      const queuedInsertStateForConversationStrict = async () => ({ count: 0 });
      const maybeIdleNudge = async () => ({ nudged: false, reason: "unbound" });
      ${ownershipSource.replace("const tabRegistrationStates = new Map();", "// tabRegistrationStates injected")}
      ${queuedActorSource}
      async function dispatchTurnEnded(msg, sender) {
        return await new Promise((sendResponse) => {
          ${turnEndedSource}
        });
      }
      return { dispatchTurnEnded };
      `,
    )(
      bindingsStore,
      resolveCalls,
      journalAppends,
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
    );

    // 1. Unobserved ChatGPT tab without continuity_id or local binding must neither resolve nor append.
    const senderNoBinding = { tab: { id: 101, url: convNoBinding }, frameId: 0, documentLifecycle: "active" };
    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: convNoBinding,
      userText: "unobserved no cid prompt",
      assistantText: "unobserved no cid answer",
      startedAt: 1000,
      endedAt: 1100,
    }, senderNoBinding);
    assert.equal(resolveCalls.length, 0,
      "unobserved ChatGPT tab without continuity_id must not call resolveJournalContinuityId");
    assert.equal(journalAppends.length, 0,
      "unobserved ChatGPT tab without continuity_id must not call journalAppendFinalizedTurn");

    // 2. Unobserved ChatGPT tab with local binding lacking browser_account_ref must neither resolve nor append.
    const senderLegacyBinding = { tab: { id: 102, url: convLegacyBinding }, frameId: 0, documentLifecycle: "active" };
    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: convLegacyBinding,
      userText: "unobserved legacy-binding prompt",
      assistantText: "unobserved legacy-binding answer",
      startedAt: 1200,
      endedAt: 1300,
    }, senderLegacyBinding);
    assert.equal(resolveCalls.length, 0,
      "unobserved ChatGPT tab with accountless binding must not resolve");
    assert.equal(journalAppends.length, 0,
      "unobserved ChatGPT tab with accountless binding must not append");

    // 3. Observed ChatGPT tab without local binding keeps the dispatch-bound resolve + journal path.
    const senderObserved = { tab: { id: 103, url: convObservedDispatch }, frameId: 0, documentLifecycle: "active" };
    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: convObservedDispatch,
      userText: "observed dispatch prompt",
      assistantText: "observed dispatch answer",
      startedAt: 1400,
      endedAt: 1500,
    }, senderObserved);
    assert.equal(resolveCalls.length, 1);
    assert.equal(resolveCalls[0].scope?.accountRef, "bra_acctA");
    assert.equal(resolveCalls[0].scope?.sessionRef, "brs_acctA");
    assert.equal(journalAppends.length, 1);
    assert.equal(journalAppends[0].continuityId, "hc:dispatch-acctA");
    assert.equal(journalAppends[0].account_ref, "bra_acctA");

    // 4. DeepSeek tab without accountRef keeps working normally.
    const senderDeepSeek = { tab: { id: 104, url: dsConv }, frameId: 0, documentLifecycle: "active" };
    await h.dispatchTurnEnded({
      type: "h2w_turn_ended",
      convKey: dsConv,
      userText: "deepseek prompt",
      assistantText: "deepseek answer",
      startedAt: 1600,
      endedAt: 1700,
    }, senderDeepSeek);
    assert.equal(journalAppends.length, 2);
    assert.equal(journalAppends[1].continuityId, "hc:deepseek");
  },
);

test(
  "user isolates HUD, sidebar handoff state, and transfer read filters by account | Given account A has a binding and an active or recoverable handoff transfer on a shared ChatGPT conversation | When account B opens h2w_page_hud or h2w_state or queries transfer read filters on the same conversation | Then account B sees zero bindings, zero continuity_id, and zero handoff transfer or copy_prompt of account A",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/g/g-p-44444444444444444444444444444444/c/abababab-abab-4bab-8bab-abababababab";
    const projectKey = "https://chatgpt.com/g/g-p-44444444444444444444444444444444";
    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const sliceBg = (startMarker, endMarker, what) => {
      const start = bgSource.indexOf(startMarker);
      const end = bgSource.indexOf(endMarker, start);
      assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
      return bgSource.slice(start, end);
    };
    const ownershipSource = sliceBg(
      "// ---- WebChat registration ownership and document generation (begin) ----",
      "// ---- WebChat registration ownership and document generation (end) ----",
      "ownership",
    );
    const handoffHelpersSource = sliceBg(
      "function latestTransferForConversation(",
      "\nasync function markTransfer(",
      "handoffHelpers",
    );
    const hudBranch = sliceBg(
      '  if (msg?.type === "h2w_page_hud") {',
      '\n  if (msg?.type === "h2w_set_config") {',
      "h2w_page_hud",
    );
    const stateBranch = sliceBg(
      '  if (msg?.type === "h2w_state") {',
      '\n  if (msg?.type === "h2w_browser_webchat_control_set") {',
      "h2w_state",
    );

    const bindingsStore = {
      [`${projectKey}::wA`]: {
        convKey: projectKey,
        active_conv_key: conv,
        project_id: "g-p-44444444444444444444444444444444",
        workspace_id: "wA",
        workspace_label: "secret-ws-A (wA)",
        site: "chatgpt",
        binding_scope: "project",
        browser_account_ref: "bra_acctA",
        browser_session_ref: "brs_acctA",
        continuity_id: "hc:secret-acctA",
        tabId: 81,
        persistence: "explicit",
      },
    };
    const transfersStore = {
      hh_acctA: {
        id: "hh_acctA",
        continuity_id: "hc:secret-acctA",
        site: "chatgpt",
        status: "summary_ready",
        source_conv_key: conv,
        source_tab_id: 81,
        source_account_ref: "bra_acctA",
        source_session_ref: "brs_acctA",
        source_bindings: [{ workspace_id: "wA" }],
        project_id: "g-p-44444444444444444444444444444444",
        canonical_handoff: { message: "继续 continuity_id hc:secret-acctA 秘密交接" },
        trigger: "manual",
        created_at: 1000,
        updated_at: 1000,
      },
      hh_failed_pkt: {
        id: "hh_failed_pkt",
        site: "chatgpt",
        status: "failed",
        error: "handoff_packet_invalid",
        source_conv_key: conv,
        source_account_ref: "bra_acctA",
        created_at: 900,
        updated_at: 900,
      },
      hh_failed_seed: {
        id: "hh_failed_seed",
        site: "chatgpt",
        status: "failed",
        error: "seed_not_submitted",
        handoff_text: "legacy packet",
        target_tab_id: 91,
        source_conv_key: conv,
        source_account_ref: "bra_acctA",
        created_at: 800,
        updated_at: 800,
      },
    };
    const browserTabScopes = new Map([
      [81, { provider: "chatgpt", accountRef: "bra_acctB", spaceRef: "g-p-44444444444444444444444444444444", observationGeneration: 2 }],
    ]);
    const browserSessionTargets = new Map([
      ["brs_acctB", { provider: "chatgpt", tabId: 81, convKey: conv, conversationId: "abababab-abab-4bab-8bab-abababababab", accountRef: "bra_acctB", generation: 2 }],
    ]);
    const tabRegistrationStates = new Map([
      [81, { identityStatus: "observed", activeAccountNativeIdentity: "acctB" }],
    ]);

    const h = new Function(
      "bindingsStore",
      "transfersStore",
      "browserTabScopes",
      "browserSessionTargets",
      "tabRegistrationStates",
      `
      const H2W_SCRIPT_VERSION = "0.1.265";
      const CFG = { herdrMcpUrl: "http://127.0.0.1:8772", automationMode: "project", progressTickSec: 5, progressFallbackSec: 30 };
      const normalizeAutomationMode = (m) => m || "project";
      const controlCenterLastState = null;
      const controlCenterSnapshotAt = 0;
      const reconcileBindingsWithLiveWorkspaces = async (b) => b;
      const ensureAlive = () => {};
      const browserEndpoint = { endpoint_ref: "bep_test" };
      const browserEndpointView = (e) => e;
      const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
      const validBrowserProfileSeed = () => true;
      const callLog = () => {};
      const getProviderEntry = (site) => (site === "chatgpt" ? { site: "chatgpt", tier: "core" } : null);
      const experimentalSiteEnabled = () => true;
      const configReady = Promise.resolve();
      const localRuntimeReachable = true;
      const localRuntimeCheckedAt = 1000;
      const pushWorkspaceCatalogAt = 1000;
      const cachedPushWorkspaceCatalog = () => [{ id: "wA", label: "secret-ws-A", panes: [{ id: "wA:p1" }] }];
      const fetchState = async () => ({ ok: true, workspaces: [{ id: "wA", label: "secret-ws-A", panes: [{ id: "wA:p1" }] }] });
      const reconcileBindingWorkspaceLabels = async () => {};
      const canonicalWorkspaceLabel = (b) => b?.workspace_label || b?.workspace_id || null;
      const aggregateAgentTaskSummary = async () => ({ total: 0 });
      const runtimeSemanticCapabilities = async () => ({ chat_available: false, chat_providers: [] });
      const lastIdleNudgeResult = new Map();
      const getLocale = () => "en";
      const hudLabels = () => ({});
      const paceIntervalSec = () => 5;
      const bindingView = (b) => b;
      const reconcileTabExecutionState = async () => ({ state: "foreground" });
      const getBrowserRegistryRecoveryDiagnostics = () => null;
      const getBrowserRouteRecoveryDiagnostics = () => null;
      const normalizeWorkspaceId = (b) => b?.workspace_id || null;
      const loadBindings = async () => structuredClone(bindingsStore);
      const saveBindings = async () => {};
      const loadHandoffTransfers = async () => structuredClone(transfersStore);
      const saveHandoffTransfers = async () => {};
      const handoffStatusIsActive = (s) => ["summary_requested", "summary_ready", "target_opening", "seed_submitting", "seed_uncertain"].includes(String(s || ""));
      const bindingDeliveryConvKey = (b) => b?.active_conv_key || b?.convKey || null;
      const isProjectScopedBinding = (b) => b?.binding_scope === "project" || Boolean(b?.project_id);
      const bindingRevision = () => "rev-1";
      const directBindingsForConv = (b, convKey) => Object.entries(b)
        .filter(([, v]) => v && v.convKey === convKey)
        .map(([storeKey, v]) => ({ storeKey, ...v }));
      const bindingsForPageInfo = (b, info, fallback) => {
        const key = info?.project_key || info?.convKey || fallback;
        return directBindingsForConv(b, key);
      };
      const bindingsForConv = (b, convKey) => Object.entries(b)
        .filter(([, v]) => v && (v.convKey === convKey || v.active_conv_key === convKey || (v.project_key && String(convKey).startsWith(v.project_key))))
        .map(([storeKey, v]) => ({ storeKey, ...v }));
      const bindingKeyForConversationInfo = (info, fallback) => info?.project_key || info?.convKey || fallback || null;
      const browserPageContextInfoFromSupportedUrl = (url) => {
        if (!String(url || "").includes("chatgpt.com")) return null;
        return {
          site: "chatgpt",
          convKey: ${JSON.stringify(conv)},
          url,
          conversation_id: "abababab-abab-4bab-8bab-abababababab",
          project_id: "g-p-44444444444444444444444444444444",
          project_key: ${JSON.stringify(projectKey)},
        };
      };
      const browserConversationInfoFromSupportedUrl = browserPageContextInfoFromSupportedUrl;
      const conversationInfoForTab = async () => browserPageContextInfoFromSupportedUrl(${JSON.stringify(conv)});
      const chatGptConversationInfo = browserPageContextInfoFromSupportedUrl;
      const handoffConversationInfo = (url) => ({
        ...browserPageContextInfoFromSupportedUrl(url),
        manual_handoff_available: true,
        handoff_launch_url: ${JSON.stringify(projectKey + "/project")},
      });
      const jsonBridgeSiteForConversation = () => "chatgpt";
      const automationScopeForConversation = () => ({ enabled: false, global_mode: "off", project_id: "g-p-44444444444444444444444444444444" });
      const workingPaneMap = () => ({});
      const chatGptHandoffDurability = async () => ({ state: "unavailable", continuity_id: null });
      ${ownershipSource.replace("const tabRegistrationStates = new Map();", "// tabRegistrationStates injected")}
      ${handoffHelpersSource}
      async function dispatchHud(msg, sender) {
        return await new Promise((sendResponse) => {
          ${hudBranch}
        });
      }
      async function dispatchState(msg, sender) {
        return await new Promise((sendResponse) => {
          ${stateBranch}
        });
      }
      return {
        dispatchHud,
        dispatchState,
        latestTransferForConversation,
        activeTransferFromSource,
        recoverableFailedTransferFromSource,
        recoverableFailedSeedTransferFromSource,
        bindingsForTransferSource,
      };
      `,
    )(
      bindingsStore,
      transfersStore,
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
    );

    const hudB = await h.dispatchHud(
      { type: "h2w_page_hud", convKey: conv },
      { tab: { id: 81, url: conv }, frameId: 0, documentLifecycle: "active" },
    );
    assert.equal(hudB.bound, false, "account B HUD must not report account A bindings as bound");
    assert.equal(hudB.continuity_id, null, "account B HUD must not expose account A continuity_id");
    assert.equal(hudB.handoff, null, "account B HUD must not expose account A handoff or copy_prompt");

    const stateB = await h.dispatchState(
      { type: "h2w_state", tabId: 81, convKey: conv },
      { tab: { id: 81, url: conv }, frameId: 0, documentLifecycle: "active" },
    );
    assert.equal(stateB.sessionBindings.length, 0);
    assert.equal(stateB.handoff, null, "account B h2w_state must not expose account A handoff");

    assert.equal(h.latestTransferForConversation(transfersStore, conv, { accountRef: "bra_acctB" }), null);
    assert.equal(h.activeTransferFromSource(transfersStore, conv, { accountRef: "bra_acctB" }), null);
    assert.equal(h.recoverableFailedTransferFromSource(transfersStore, conv, { accountRef: "bra_acctB" }), null);
    assert.equal(h.recoverableFailedSeedTransferFromSource(transfersStore, conv, { accountRef: "bra_acctB" }), null);
    assert.equal(
      h.bindingsForTransferSource(bindingsStore, {
        source_conv_key: conv,
        source_account_ref: "bra_acctB",
        source_bindings: [{ workspace_id: "wA" }],
      }).length,
      0,
    );

    assert.equal(h.latestTransferForConversation(transfersStore, conv, { accountRef: "bra_acctA" })?.id, "hh_acctA");
    assert.equal(h.activeTransferFromSource(transfersStore, conv, { accountRef: "bra_acctA" })?.id, "hh_acctA");
    assert.equal(h.recoverableFailedTransferFromSource(transfersStore, conv)?.id, "hh_failed_pkt");
    assert.equal(h.recoverableFailedSeedTransferFromSource(transfersStore, conv)?.id, "hh_failed_seed");
    assert.equal(h.bindingsForTransferSource(bindingsStore, transfersStore.hh_acctA).length, 1);
  },
);

test(
  "user blocks accountless auto-bind watches and unobserved account-required turn_started and backfill resolves while keeping z.ai and deepseek working | Given an unobserved ChatGPT tab without accountRef and a watched ChatGPT tab with missing accountRef | When noteAutoBindWatch, autoBindWatchedSession, h2w_turn_started, or h2w_continuity_backfill runs | Then zero bindings are created and zero unscoped continuity resolves or writes occur, while z.ai and deepseek continue to journal without accountRef",
  { timeout: 10_000 },
  async () => {
    const conv = "https://chatgpt.com/c/67676767-6767-4676-8676-676767676767";
    const convLegacy = "https://chatgpt.com/c/68686868-6868-4686-8686-686868686868";
    const zaiConv = "https://chat.z.ai/c/zai-acc8-check";
    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const sliceBg = (startMarker, endMarker, what) => {
      const start = bgSource.indexOf(startMarker);
      const end = bgSource.indexOf(endMarker, start);
      assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
      return bgSource.slice(start, end);
    };
    const ownershipSource = sliceBg(
      "// ---- WebChat registration ownership and document generation (begin) ----",
      "// ---- WebChat registration ownership and document generation (end) ----",
      "ownership",
    );
    const backfillCheckSource = sliceBg(
      "function continuityBackfillScopeCheck(",
      "\nasync function requestOwnedTabSnapshot(",
      "continuityBackfillScopeCheck",
    );
    const autoBindSource = sliceBg(
      "const AUTO_BIND_WATCH_TTL_MS =",
      "\nasync function aggregateAgentTaskSummary(",
      "autoBind",
    );
    const turnStartedSource = sliceBg(
      '  if (msg?.type === "h2w_turn_started") {',
      '\n  if (msg?.type === "h2w_continuity_backfill") {',
      "h2w_turn_started",
    );
    const backfillSource = sliceBg(
      '  if (msg?.type === "h2w_continuity_backfill") {',
      '\n  if (msg?.type === "h2w_browser_result") {',
      "h2w_continuity_backfill",
    );

    const bindingsStore = {
      [`${convLegacy}::wLegacy`]: {
        convKey: convLegacy,
        workspace_id: "wLegacy",
        site: "chatgpt",
        tabId: 97,
        continuity_id: "hc:legacy-with-id-no-acct",
        persistence: "explicit",
      },
      [`${zaiConv}::wZ`]: {
        convKey: zaiConv,
        workspace_id: "wZ",
        site: "z.ai",
        tabId: 96,
        continuity_id: "hc:zai-acc8",
        persistence: "explicit",
      },
    };
    const resolveCalls = [];
    const journalAppends = [];
    const browserTabScopes = new Map();
    const browserSessionTargets = new Map();
    const tabRegistrationStates = new Map();

    const h = new Function(
      "bindingsStore",
      "resolveCalls",
      "journalAppends",
      "browserTabScopes",
      "browserSessionTargets",
      "tabRegistrationStates",
      `
      const AUTO_BIND_STORAGE_KEY = "herdrAutoBindState";
      const browserEndpoint = { device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV", endpoint_ref: "bep_test" };
      const browserEndpointView = (e) => e;
      const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
      const validBrowserProfileSeed = () => true;
      const callLog = () => {};
      const warnLog = () => {};
      const getProviderEntry = (site) => (site === "chatgpt" || site === "z.ai" ? { site, tier: "core" } : null);
      const experimentalSiteEnabled = () => true;
      const configReady = Promise.resolve();
      const postSourceTurnObserve = async () => {};
      const sourceTurnEndpointProvenance = async () => ({});
      const holdSourceTurnForLateSession = () => {};
      const dropHeldSourceTurn = () => {};
      const SOURCE_TURN_REGISTRATION_CODE = "browser_source_session_not_found";
      const browserPageContextInfoFromSupportedUrl = (url) => (
        String(url).includes("chat.z.ai")
          ? { site: "z.ai", convKey: url, conversation_id: "zai-acc8-check", project_id: null }
          : { site: "chatgpt", convKey: url, conversation_id: "67676767-6767-4676-8676-676767676767", project_id: null }
      );
      const browserConversationInfoFromSupportedUrl = browserPageContextInfoFromSupportedUrl;
      const bindingsForConv = (b, convKey) => Object.entries(b)
        .filter(([, v]) => v && v.convKey === convKey)
        .map(([storeKey, v]) => ({ storeKey, ...v }));
      const bindingsForPageInfo = (b, info, fallback) => bindingsForConv(b, info?.convKey || fallback);
      const normalizeWorkspaceId = (b) => b?.workspace_id || null;
      const loadBindings = async () => structuredClone(bindingsStore);
      const saveBindings = async (next) => { Object.assign(bindingsStore, next); };
      const fetchAgentTaskInbox = async () => ({ ok: true, tasks: [{ workspace_id: "wAuto", terminal: true }] });
      const fetchStateFresh = async () => ({ ok: true, workspaces: [{ id: "wAuto", label: "Auto WS", roots: ["/tmp"] }] });
      const buildWorkspaceBindingRecord = async (input) => ({
        convKey: input.bindingKey,
        workspace_id: input.workspaceId,
        site: input.pageInfo?.site || "chatgpt",
        continuity_id: input.continuityId,
        persistence: input.persistence,
      });
      const bindingStoreKey = (c, w) => c + "::" + w;
      const workspaceTitleWithId = ({ id }) => id;
      const newContinuityId = () => "hc:auto-new";
      const bindingRevision = () => "rev";
      const reconcileProgressTimers = () => {};
      const ensurePushStream = () => {};
      const broadcastControlMessage = () => {};
      const routeAgentTaskInboxWake = async () => ({ wake: true });
      const resolveJournalContinuityId = async (convKey, scope) => {
        resolveCalls.push({ convKey, scope });
        return "hc:should-not-resolve";
      };
      const journalAppendContinuityTurn = async (p) => { journalAppends.push(p); return { ok: true, durable: true }; };
      const journalAppendFinalizedTurn = async (p) => { journalAppends.push(p); return { ok: true, durable: true }; };
      const chrome = {
        storage: { session: { get: async () => ({}), set: async () => {} } },
        tabs: { get: async (id) => ({ id, url: id === 96 ? ${JSON.stringify(zaiConv)} : ${JSON.stringify(conv)} }) },
      };
      ${ownershipSource.replace("const tabRegistrationStates = new Map();", "// tabRegistrationStates injected")}
      ${backfillCheckSource}
      ${autoBindSource}
      async function dispatchTurnStarted(msg, sender) {
        return await new Promise((sendResponse) => {
          ${turnStartedSource}
        });
      }
      async function dispatchBackfill(msg, sender) {
        return await new Promise((sendResponse) => {
          ${backfillSource}
        });
      }
      return { noteAutoBindWatch, autoBindWatchedSession, dispatchTurnStarted, dispatchBackfill };
      `,
    )(
      bindingsStore,
      resolveCalls,
      journalAppends,
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
    );

    const watch = await h.noteAutoBindWatch({
      sessionRef: "brs_no_acct",
      convKey: conv,
      bindingKey: conv,
      pageInfo: { site: "chatgpt", convKey: conv },
      tabId: 95,
      tabUrl: conv,
      generation: 1,
      accountRef: null,
      site: "chatgpt",
    });
    assert.equal(watch, null, "accountless ChatGPT auto-bind watch must not be created");

    const boundWithoutAccount = await h.autoBindWatchedSession({
      browser_session_ref: "brs_no_acct",
      convKey: conv,
      binding_key: conv,
      pageInfo: { site: "chatgpt", convKey: conv },
      tabId: 95,
      tabUrl: conv,
      generation: 1,
      account_ref: null,
      site: "chatgpt",
    });
    assert.equal(boundWithoutAccount, null, "accountless ChatGPT watch must not auto-bind");
    assert.equal(bindingsStore[`${conv}::wAuto`], undefined);

    const unobservedSender = { tab: { id: 95, url: conv }, frameId: 0, documentLifecycle: "active" };
    const startedRes = await h.dispatchTurnStarted({
      type: "h2w_turn_started",
      convKey: conv,
      userText: "unobserved turn started",
      startedAt: 1000,
    }, unobservedSender);
    assert.equal(startedRes?.ok, false);
    assert.equal(resolveCalls.length, 0,
      "unobserved ChatGPT h2w_turn_started must not call resolveJournalContinuityId without accountRef");

    const backfillRes = await h.dispatchBackfill({
      type: "h2w_continuity_backfill",
      convKey: conv,
      userText: "unobserved backfill user",
      assistantText: "unobserved backfill assistant",
    }, unobservedSender);
    assert.equal(backfillRes?.ok, false);
    assert.equal(resolveCalls.length, 0,
      "unobserved ChatGPT h2w_continuity_backfill must not call resolveJournalContinuityId without accountRef");
    assert.equal(journalAppends.length, 0);

    // Legacy binding holding continuity_id without browser_account_ref must also block unobserved writes.
    const legacyUnobservedSender = { tab: { id: 97, url: convLegacy }, frameId: 0, documentLifecycle: "active" };
    const legacyStarted = await h.dispatchTurnStarted({
      type: "h2w_turn_started",
      convKey: convLegacy,
      userText: "unobserved legacy turn started",
      startedAt: 1050,
    }, legacyUnobservedSender);
    assert.equal(legacyStarted?.ok, false);
    assert.equal(legacyStarted?.error, "continuity_account_unavailable");
    const legacyBackfill = await h.dispatchBackfill({
      type: "h2w_continuity_backfill",
      convKey: convLegacy,
      userText: "unobserved legacy backfill",
      assistantText: "unobserved legacy reply",
    }, legacyUnobservedSender);
    assert.equal(legacyBackfill?.ok, false);
    assert.equal(legacyBackfill?.error, "continuity_account_unavailable");
    assert.equal(journalAppends.length, 0);

    // z.ai without accountRef continues journaling cleanly.
    const zaiRes = await h.dispatchTurnStarted({
      type: "h2w_turn_started",
      convKey: zaiConv,
      userText: "zai turn started",
      startedAt: 1100,
    }, { tab: { id: 96, url: zaiConv }, frameId: 0, documentLifecycle: "active" });
    assert.equal(zaiRes?.ok, true);
    assert.equal(journalAppends.length, 1);
    assert.equal(journalAppends[0].continuityId, "hc:zai-acc8");
  },
);

test(
  "user blocks cross-account handoff seed insert and submit in wake.js while preserving main behavior without expectedAccountRef | Given a handoff transfer with source_account_ref vs one without | When seedHandoffIntoTarget dispatches h2w_handoff_seed into wake.js on an account-B, unobserved, mid-flight-switching, or accountless page | Then mismatched, unobserved, and switched pages never insert or submit and mark the transfer failed while accountless transfers keep main commit behavior",
  { timeout: 10_000 },
  async () => {
    const projectId = "g-p-66666666666666666666666666666666";
    const conv = `https://chatgpt.com/g/${projectId}/c/eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee`;
    const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
    const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
    const sliceFrom = (source, startMarker, endMarker, what) => {
      const start = source.indexOf(startMarker);
      const end = source.indexOf(endMarker, start);
      assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
      return source.slice(start, end);
    };
    const seedHandoffSource = sliceFrom(
      bgSource,
      "async function seedHandoffIntoTarget(",
      "\nfunction manualChatGptProjectHandoff(",
      "seedHandoffIntoTarget",
    );
    const guardUtilsSource = sliceFrom(
      wakeSource,
      "  function activeActuationGuard() {",
      "\n  function mainWorldCommitted(",
      "activeActuationGuardUtils",
    );
    const sharedGuardBuilderSource = sliceFrom(
      wakeSource,
      "  async function readLiveAccountIdentityBounded(",
      "\n  async function performBrowserActuationCommand(",
      "sharedGuardBuilder",
    );
    const performWakeSource = sliceFrom(
      wakeSource,
      "  async function performWake(data) {",
      "\n  // ---- Delivery confirmation on SpeaksJSON sites ----",
      "performWake",
    );
    const handoffSeedBranch = sliceFrom(
      wakeSource,
      '      if (msg?.type === "h2w_handoff_seed") {',
      '\n      if (msg?.type === "h2w_handoff_probe") {',
      "h2w_handoff_seed",
    );

    const state = {
      liveIdentity: "acctB",
      registeredAccountRef: "bra_acctB",
      registeredNative: "acctB",
      registerResult: null,
      switchOnComposerIdle: false,
      clearRegisteredOnSubmit: false,
      switchLiveAfterSubmit: false,
      stats: {
        seedMsgs: [],
        probeCalls: 0,
        registerCalls: [],
        insertMainCalls: [],
        submitMainCalls: [],
        fillCalls: 0,
        sendCalls: 0,
        commits: [],
      },
    };
    const transfersStore = {
      ht_acctB: {
        id: "ht_acctB",
        site: "chatgpt",
        trigger: "automatic",
        source_account_ref: "bra_acctA",
        handoff_text: "handoff body B",
        status: "target_opening",
      },
      ht_unobs: {
        id: "ht_unobs",
        site: "chatgpt",
        trigger: "automatic",
        source_account_ref: "bra_acctA",
        handoff_text: "handoff body unobs",
        status: "target_opening",
      },
      ht_switch: {
        id: "ht_switch",
        site: "chatgpt",
        trigger: "automatic",
        source_account_ref: "bra_acctA",
        handoff_text: "handoff body switch",
        status: "target_opening",
      },
      ht_no_acct: {
        id: "ht_no_acct",
        site: "chatgpt",
        trigger: "automatic",
        handoff_text: "handoff body no acct",
        status: "target_opening",
      },
      ht_sw_restart: {
        id: "ht_sw_restart",
        site: "chatgpt",
        trigger: "automatic",
        source_account_ref: "bra_acctA",
        handoff_text: "handoff body sw restart",
        status: "target_opening",
      },
      ht_route_rereg: {
        id: "ht_route_rereg",
        site: "chatgpt",
        trigger: "automatic",
        source_account_ref: "bra_acctA",
        handoff_text: "handoff body route rereg",
        status: "target_opening",
      },
      ht_post_submit_switch: {
        id: "ht_post_submit_switch",
        site: "chatgpt",
        trigger: "automatic",
        source_account_ref: "bra_acctA",
        handoff_text: "handoff body post submit switch",
        status: "target_opening",
      },
    };

    const h = new Function(
      "state",
      "transfersStore",
      `
      const loadHandoffTransfers = async () => structuredClone(transfersStore);
      const markTransfer = async (id, patch) => { transfersStore[id] = { ...transfersStore[id], ...patch }; return transfersStore[id]; };
      const durableChainWindow = async () => ({ durable: false, turn_count: 0 });
      const prepareCanonicalBrowserHandoff = async () => ({ ok: false });
      const buildHandoffSeed = ({ packet }) => packet;
      const localizedText = () => "{handoff}";
      const automationRuntimeGate = async () => ({ ok: true });
      const manualChatGptProjectHandoff = () => false;
      const probeHandoffTargetSeed = async () => { state.stats.probeCalls += 1; return null; };
      const handoffSeedFailureIsDeliveryUncertain = () => false;
      const commitHandoffTransfer = async (id, convKey, tabId) => {
        state.stats.commits.push({ id, convKey, tabId });
        transfersStore[id].status = "committed";
        return { ok: true, id, targetConvKey: convKey, targetTabId: tabId };
      };
      const sendHandoffTabMessage = async (_tabId, _site, msg) => {
        state.stats.seedMsgs.push(msg);
        return await dispatchHandoffSeed(msg);
      };
      ${seedHandoffSource}

      // ---- Wake-side context for h2w_handoff_seed + performWake ----
      const ADAPTER = {
        name: "chatgpt",
        needsMainWorldInsert: true,
        getConversationKey: () => ${JSON.stringify(conv)},
        getWatchMainWorldSelector: () => "div[contenteditable='true']",
        getInputEl: () => ({ style: {}, innerText: "", textContent: "" }),
        inputHasContent: () => false,
        fillInput: () => { state.stats.fillCalls += 1; },
        send: () => { state.stats.sendCalls += 1; return true; },
        getAccountObservation: async () => ({ nativeIdentity: state.liveIdentity }),
        getSelectedComposerApps: () => [],
        composerHasOnlyAppPills: () => false,
      };
      const chrome = {
        runtime: {
          lastError: null,
          sendMessage(msg, cb) {
            if (msg?.type === "h2w_insert_main") state.stats.insertMainCalls.push(msg);
            if (msg?.type === "h2w_submit_main") state.stats.submitMainCalls.push(msg);
            cb?.({ ok: true });
          },
        },
      };
      let registeredBrowserAccountRef = state.registeredAccountRef;
      let registeredAccountNativeIdentity = state.registeredNative;
      let registeredBrowserSessionRef = null;
      let registeredBrowserGeneration = 1;
      let wakeInFlight = false;
      let activeWakeSiteEpoch = null;
      let uncertainSubmitWakeNorm = null;
      let lastWakeNorm = null;
      let lastWakeAt = 0;
      let conversationHealth = {};
      const CONVERSATION_HEALTH = { markReplyWaiting: (c) => c };
      const markConversationState = () => {};
      const currentExperimentalSiteEpoch = () => 1;
      const runtimeAlive = () => true;
      const isExperimentalSiteEpochCurrent = (ep) => ep === 1;
      const isWakeSiteRequestCurrent = () => true;
      const ensureConversationHealth = async () => {};
      const currentHerdrRequiredApps = () => [];
      const normalizeHerdrMentionAlias = (a) => String(a || "");
      const normText = (s) => String(s || "").trim();
      const wait = async () => {};
      const waitForComposerIdle = async () => {
        if (state.switchOnComposerIdle) {
          state.liveIdentity = "acctB";
        }
        return true;
      };
      const composerBusyReason = () => null;
      const startPermissionWatch = () => {};
      const noteWakeResult = () => {};
      const clearUncertainSubmit = () => {};
      const noteUncertainSubmit = () => {};
      const clearComposer = async () => {};
      const ensureCommitted = async (text) => {
        const check = await verifyActiveActuationGuard();
        if (!check.ok) return false;
        const r = await insertMainWorld(text, ADAPTER.getWatchMainWorldSelector());
        return Boolean(r?.ok);
      };
      const submitChatGptOnce = async (opts = {}) => {
        const guard = opts.actuationGuard || null;
        if (guard) {
          const c = await guard.verify();
          if (!c.ok) return { ok: false, attempted: false, identityInvalidated: true, error: c.reason };
          guard.noteAttempted();
        }
        await submitMainWorld(ADAPTER.getWatchMainWorldSelector());
        if (state.clearRegisteredOnSubmit) {
          registeredBrowserAccountRef = null;
          registeredAccountNativeIdentity = null;
        }
        if (state.switchLiveAfterSubmit) {
          state.liveIdentity = "acctB";
        }
        if (guard) {
          const postCheck = await guard.verify();
          if (!postCheck.ok) {
            return {
              ok: false,
              attempted: true,
              uncertain: true,
              identityInvalidated: true,
              error: postCheck.reason,
            };
          }
        }
        return { ok: true, attempted: true };
      };
      const resetRegistrationOnAccountSwitch = (nextIdentity) => {
        registeredBrowserAccountRef = null;
        registeredAccountNativeIdentity = null;
        state.liveIdentity = nextIdentity ?? state.liveIdentity;
      };
      const registerCurrentConversation = async (reason, options) => {
        state.stats.registerCalls.push({ reason, options: options || null, insertsBefore: state.stats.insertMainCalls.length });
        if (state.registerResult) {
          registeredBrowserAccountRef = state.registerResult.accountRef;
          registeredAccountNativeIdentity = state.registerResult.nativeIdentity;
        } else if (state.registerResult === null) {
          registeredBrowserAccountRef = null;
          registeredAccountNativeIdentity = null;
        }
        return state.registerResult || null;
      };
      const waitForHandoffTarget = async () => ({ seedConfirmed: true, targetConvKey: ${JSON.stringify(conv + "-target")} });
      ${guardUtilsSource}
      ${sharedGuardBuilderSource}
      ${performWakeSource}
      async function dispatchHandoffSeed(msg) {
        registeredBrowserAccountRef = state.registeredAccountRef;
        registeredAccountNativeIdentity = state.registeredNative;
        return await new Promise((sendResponse) => {
          ${handoffSeedBranch}
        });
      }
      return { seedHandoffIntoTarget };
      `,
    )(state, transfersStore);

    // 1. Account-B page blocks before any insert/submit/probe and marks transfer failed.
    const resB = await h.seedHandoffIntoTarget("ht_acctB", 201);
    assert.equal(state.stats.seedMsgs[0]?.expectedAccountRef, "bra_acctA");
    assert.equal(resB?.ok, false);
    assert.equal(resB?.error, "handoff_account_mismatch");
    assert.equal(transfersStore.ht_acctB.status, "failed");
    assert.equal(transfersStore.ht_acctB.error, "handoff_account_mismatch");
    assert.equal(state.stats.insertMainCalls.length, 0);
    assert.equal(state.stats.submitMainCalls.length, 0);
    assert.equal(state.stats.fillCalls, 0);
    assert.equal(state.stats.sendCalls, 0);
    assert.equal(state.stats.probeCalls, 0);

    // 2. Unobserved page (registration gives no accountRef) fails closed with zero page side effects.
    state.registeredAccountRef = null;
    state.registeredNative = null;
    state.liveIdentity = null;
    state.registerResult = null;
    const resUnobs = await h.seedHandoffIntoTarget("ht_unobs", 202);
    assert.equal(resUnobs?.ok, false);
    assert.equal(resUnobs?.error, "handoff_account_unavailable");
    assert.equal(transfersStore.ht_unobs.status, "failed");
    assert.equal(transfersStore.ht_unobs.error, "handoff_account_unavailable");
    assert.equal(state.stats.insertMainCalls.length, 0);
    assert.equal(state.stats.submitMainCalls.length, 0);
    assert.equal(state.stats.probeCalls, 0);

    // 3. Mid-flight switch from A -> B before insertion aborts inside performWake with attempted: false.
    state.registeredAccountRef = "bra_acctA";
    state.registeredNative = "acctA";
    state.liveIdentity = "acctA";
    state.registerResult = { accountRef: "bra_acctA", nativeIdentity: "acctA" };
    state.switchOnComposerIdle = true;
    const resSwitch = await h.seedHandoffIntoTarget("ht_switch", 203);
    assert.equal(resSwitch?.ok, false);
    assert.equal(resSwitch?.error, "handoff_account_mismatch");
    assert.equal(transfersStore.ht_switch.status, "failed");
    assert.equal(state.stats.insertMainCalls.length, 0);
    assert.equal(state.stats.submitMainCalls.length, 0);
    assert.equal(state.stats.probeCalls, 0);

    // 4. Transfer without source_account_ref omits expectedAccountRef and commits with main behavior.
    state.switchOnComposerIdle = false;
    state.registeredAccountRef = "bra_acctB";
    state.registeredNative = "acctB";
    state.liveIdentity = "acctB";
    const resNoAcct = await h.seedHandoffIntoTarget("ht_no_acct", 204);
    assert.equal(state.stats.seedMsgs.at(-1)?.expectedAccountRef, undefined);
    assert.equal(resNoAcct?.ok, true);
    assert.equal(transfersStore.ht_no_acct.status, "committed");
    assert.equal(state.stats.insertMainCalls.length, 1);
    assert.equal(state.stats.submitMainCalls.length, 1);

    // 5. BLOCK 3: cached account A across MV3 SW restart still runs refreshObservation registration before insert.
    state.registeredAccountRef = "bra_acctA";
    state.registeredNative = "acctA";
    state.liveIdentity = "acctA";
    state.registerResult = { accountRef: "bra_acctA", nativeIdentity: "acctA" };
    const regBeforeSwRestart = state.stats.registerCalls.length;
    const insertsBeforeSwRestart = state.stats.insertMainCalls.length;
    const resSwRestart = await h.seedHandoffIntoTarget("ht_sw_restart", 205);
    assert.equal(resSwRestart?.ok, true);
    assert.equal(transfersStore.ht_sw_restart.status, "committed");
    assert.ok(state.stats.registerCalls.length > regBeforeSwRestart);
    assert.equal(state.stats.registerCalls.at(-1)?.reason, "handoff-identity-check");
    assert.equal(state.stats.registerCalls.at(-1)?.options?.refreshObservation, true);
    assert.equal(state.stats.registerCalls.at(-1)?.insertsBefore, insertsBeforeSwRestart);

    // 6. BLOCK 2: same-account route re-registration (/project -> /c/<id>) nulling registered* during submit keeps ok.
    state.clearRegisteredOnSubmit = true;
    state.switchLiveAfterSubmit = false;
    const resRouteRereg = await h.seedHandoffIntoTarget("ht_route_rereg", 206);
    assert.equal(resRouteRereg?.ok, true);
    assert.equal(transfersStore.ht_route_rereg.status, "committed");

    // 7. BLOCK 1: post-submit A -> B switch (attempted: true, identityInvalidated: true) -> seed_uncertain, no probe.
    state.clearRegisteredOnSubmit = false;
    state.switchLiveAfterSubmit = true;
    const probesBeforePostSubmit = state.stats.probeCalls;
    const commitsBeforePostSubmit = state.stats.commits.length;
    const resPostSubmitSwitch = await h.seedHandoffIntoTarget("ht_post_submit_switch", 207);
    assert.equal(resPostSubmitSwitch?.ok, false);
    assert.equal(resPostSubmitSwitch?.error, "seed_delivery_uncertain");
    assert.equal(transfersStore.ht_post_submit_switch.status, "seed_uncertain");
    assert.equal(transfersStore.ht_post_submit_switch.target_tab_id, 207);
    assert.equal(transfersStore.ht_post_submit_switch.error, "seed_delivery_uncertain:handoff_account_mismatch");
    assert.equal(state.stats.probeCalls, probesBeforePostSubmit);
    assert.equal(state.stats.commits.length, commitsBeforePostSubmit);
  },
);

test(
  "user gets strict Gemini app and account-slot URL parsing | Given Gemini /app/ and /u/<n>/app/ URLs | When PROVIDER_REGISTRY parses them | Then valid /app/<16-hex> and /u/<0..99>/app/<16-hex> canonicalize to /app/<16-hex> while invalid shapes fail closed",
  () => {
    const valid = [
      ["https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
      ["https://gemini.google.com/app/0123456789abcdef/?hl=en#top", "0123456789abcdef"],
      ["https://gemini.google.com/u/0/app/0123456789abcdef", "0123456789abcdef"],
      ["https://gemini.google.com/u/1/app/fedcba9876543210/?hl=en#frag", "fedcba9876543210"],
      ["https://gemini.google.com/u/99/app/0011223344556677?pageId=none", "0011223344556677"],
    ];
    const invalid = [
      "https://gemini.google.com/app",
      "https://gemini.google.com/u/0/app",
      "https://gemini.google.com/app/conv-1",
      "https://gemini.google.com/u/0/app/conv-1",
      "https://gemini.google.com/app/abc%20def",
      `https://gemini.google.com/app/${"a".repeat(512)}`,
      "https://gemini.google.com/app/0123456789ABCDEF",
      "https://gemini.google.com/u/0/app/0123456789ABCDEF",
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
