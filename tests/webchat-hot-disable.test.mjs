// Hot-disable in-flight invalidation regression tests (PR3).
// Slices real handlers and helpers from extension/background.js,
// extension/content/wake.js, extension/content/webmcp/json-bridge.js, and
// extension/content/base.js, driving them with deterministic deferred Promises
// and virtual timers (no wall-clock sleeps, no mocking APIs).
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const baseSource = readFileSync(new URL("../extension/content/base.js", import.meta.url), "utf8");
const zaiSource = readFileSync(new URL("../extension/content/injector/zai.js", import.meta.url), "utf8");
const deepseekSource = readFileSync(new URL("../extension/content/injector/deepseek.js", import.meta.url), "utf8");
const geminiSource = readFileSync(new URL("../extension/content/injector/gemini.js", import.meta.url), "utf8");
const jsonBridgeCoreSource = readFileSync(
  new URL("../extension/content/webmcp/json-bridge-core.js", import.meta.url),
  "utf8",
);
const jsonBridgeSource = readFileSync(
  new URL("../extension/content/webmcp/json-bridge.js", import.meta.url),
  "utf8",
);
const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
const backgroundSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");

function sliceSource(source, startMarker, endMarker, what) {
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
  return source.slice(start, end);
}

function createDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks(turns = 12) {
  for (let i = 0; i < turns; i += 1) {
    await Promise.resolve();
  }
}

function createVirtualTimers() {
  let now = 1_000_000;
  let nextId = 1;
  const timers = new Map();
  const intervals = new Map();

  function setTimeoutFn(fn, delay = 0) {
    const id = nextId++;
    timers.set(id, { id, fn, at: now + Math.max(0, Number(delay) || 0) });
    return id;
  }
  function clearTimeoutFn(id) {
    timers.delete(id);
  }
  function setIntervalFn(fn, delay = 0) {
    const id = nextId++;
    intervals.set(id, { id, fn, delay: Math.max(1, Number(delay) || 1) });
    return id;
  }
  function clearIntervalFn(id) {
    intervals.delete(id);
  }
  async function advanceBy(ms) {
    const target = now + Math.max(0, Number(ms) || 0);
    while (true) {
      let earliest = null;
      for (const entry of timers.values()) {
        if (entry.at <= target && (!earliest || entry.at < earliest.at || (entry.at === earliest.at && entry.id < earliest.id))) {
          earliest = entry;
        }
      }
      if (!earliest) break;
      timers.delete(earliest.id);
      now = earliest.at;
      earliest.fn();
      await flushMicrotasks(8);
    }
    now = target;
    await flushMicrotasks(8);
  }
  return {
    now: () => now,
    setTimeout: setTimeoutFn,
    clearTimeout: clearTimeoutFn,
    setInterval: setIntervalFn,
    clearInterval: clearIntervalFn,
    pendingTimerCount: () => timers.size,
    advanceBy,
  };
}

function createBackgroundHarness(options = {}) {
  const {
    cfg: initialCfg = {},
    tabs = [],
    permissions = ["https://chat.z.ai/*", "https://chat.deepseek.com/*", "https://gemini.google.com/*", "https://grok.com/*"],
    loadBindings: customLoadBindings = null,
    saveBindings: customSaveBindings = null,
    observeBrowserConversation: customObserve = null,
    migrateZaiRootConversationState: customMigrateZai = null,
    protectBoundTab: customProtectBoundTab = null,
    fetchStateFresh: customFetchStateFresh = null,
    fetchState: customFetchState = null,
    fetchLlmJudge: customFetchLlmJudge = null,
    runtimeSemanticCapabilities: customSemanticCaps = null,
    automationRuntimeGate: customRuntimeGate = null,
    postBrowserActuationEvidence: customPostEvidence = null,
    sendBrowserActuationTabMessage: customSendActuationTab = null,
    tabsGet: customTabsGet = null,
    tabsSendMessage: customTabsSendMessage = null,
    executeScript: customExecuteScript = null,
    jsonBridgeRpc: customJsonBridgeRpc = null,
    runJsonBridgeBatch: customRunJsonBridgeBatch = null,
    bindings: initialBindings = {},
    browserTabScopes: initialScopes = [],
    browserSessionTargets: initialTargets = [],
  } = options;

  const registrySource = sliceSource(
    backgroundSource,
    "const UUID_RE =",
    "\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =",
    "PROVIDER_REGISTRY",
  );
  const tabUrlsSource = sliceSource(
    backgroundSource,
    "function experimentalSiteEnabled(",
    "\nfunction hostPermissionPatternForUrl(",
    "tab URL helpers",
  );
  const syncSource = sliceSource(
    backgroundSource,
    "async function syncProviderContentScriptsForTier(",
    "\nfunction conversationAutomationSiteForConversation(",
    "sync scripts",
  );
  const convAuthSource = sliceSource(
    backgroundSource,
    "function conversationAutomationSiteForConversation(",
    "\nasync function notifyAutomationChanged(",
    "conversation automation helpers",
  );
  const notifySource = sliceSource(
    backgroundSource,
    "async function notifyAutomationChanged(",
    "\nlet resolveConfigReady;",
    "notifyAutomationChanged",
  );
  const storageOnChangedSource = sliceSource(
    backgroundSource,
    "if (chrome.storage?.onChanged?.addListener) {",
    "\n// ---- Toolbar badge",
    "chrome.storage.onChanged",
  );
  const urlParsersSource = sliceSource(
    backgroundSource,
    "function browserConversationInfoFromSupportedUrl(",
    "\nfunction enrichConversationInfoWithBrowserScope(",
    "url parsers",
  );
  const convInfoTabSource = sliceSource(
    backgroundSource,
    "function enrichConversationInfoWithBrowserScope(",
    "\n// ---- ChatGPT MAIN-world",
    "conversationInfoForTab",
  );
  const browserConvSource = sliceSource(
    backgroundSource,
    "function browserConversationInfo(",
    "\nasync function getBrowserObservationGeneration(",
    "browserConversationInfo",
  );
  const ownershipSource = sliceSource(
    backgroundSource,
    "// ---- WebChat registration ownership and document generation (begin) ----",
    "// ---- WebChat registration ownership and document generation (end) ----",
    "registration ownership",
  );
  const observeSource = sliceSource(
    backgroundSource,
    "async function observeBrowserConversation(",
    "\nfunction validBrowserProfileSeed(",
    "observeBrowserConversation",
  );
  const recoveryTargetSource = sliceSource(
    backgroundSource,
    "async function findBrowserSessionTargetByCanonicalIdentity(",
    "\nasync function handleBrowserActuation(",
    "target recovery",
  );
  const handleActuationSource = sliceSource(
    backgroundSource,
    "async function handleBrowserActuation(",
    "\nasync function handlePushBlock(",
    "handleBrowserActuation",
  );
  const routeWakeSource = sliceSource(
    backgroundSource,
    "async function routeWakeAttempt(",
    "\n// ---- Conversation handoff",
    "routeWakeAttempt + deliverWakeToTab + manual continue",
  );
  const jsonBridgeMsgSource = sliceSource(
    backgroundSource,
    '  if (msg?.type === "h2w_json_bridge_catalog") {',
    '\n  if (msg?.type === "h2w_hello") {',
    "json bridge handlers",
  );
  const registerMsgSource = sliceSource(
    backgroundSource,
    '  if (msg?.type === "h2w_register") {',
    '\n  if (msg?.type === "h2w_type_trusted_mention") {',
    "h2w_register",
  );
  const insertSubmitMsgSource = sliceSource(
    backgroundSource,
    '  if (msg?.type === "h2w_insert_main") {',
    '\n  if (msg?.type === "h2w_get_config") {',
    "h2w_insert_main + h2w_submit_main",
  );
  const setConfigMsgSource = sliceSource(
    backgroundSource,
    '  if (msg?.type === "h2w_set_config") {',
    '\n  if (msg?.type === "h2w_set_project_automation") {',
    "h2w_set_config",
  );
  const manualContinueMsgSource = sliceSource(
    backgroundSource,
    '  if (msg?.type === "h2w_manual_continue") {',
    '\n  if (msg?.type === "h2w_queue_status") {',
    "h2w_manual_continue",
  );

  let storedBindings = structuredClone(initialBindings);
  const storageListeners = [];
  const storageData = {
    experimentalZAiEnabled: initialCfg.experimentalZAiEnabled === true,
    experimentalDeepSeekEnabled: initialCfg.experimentalDeepSeekEnabled === true,
    experimentalGeminiEnabled: initialCfg.experimentalGeminiEnabled === true,
  };
  const sentTabMessages = [];
  const executeScriptCalls = [];
  const actuationEvidencePosts = [];
  const storageWrites = [];
  const registeredScripts = new Set();
  const granted = new Set(permissions);

  const chrome = {
    tabs: {
      async query(spec) {
        const patterns = Array.isArray(spec?.url) ? spec.url : (spec?.url ? [spec.url] : []);
        if (!patterns.length) return tabs;
        return tabs.filter((t) => patterns.some((pat) => {
          const prefix = String(pat).replace(/^\*:\/\//, "https://").replace(/\*$/, "");
          return String(t.url || "").startsWith(prefix);
        }));
      },
      async get(tabId) {
        if (customTabsGet) return customTabsGet(tabId);
        const found = tabs.find((t) => t.id === tabId);
        if (!found) throw new Error(`No tab ${tabId}`);
        return found;
      },
      async sendMessage(tabId, message) {
        sentTabMessages.push({ tabId, message });
        if (customTabsSendMessage) return customTabsSendMessage(tabId, message);
        return { ok: true };
      },
      async reload() {},
      async create({ url }) { return { id: 999, url }; },
      async remove() {},
      async update() {},
    },
    scripting: {
      async getRegisteredContentScripts() {
        return [...registeredScripts].map((id) => ({ id }));
      },
      async registerContentScripts(list) {
        for (const item of list || []) registeredScripts.add(item.id);
      },
      async updateContentScripts() {},
      async unregisterContentScripts({ ids }) {
        for (const id of ids || []) registeredScripts.delete(id);
      },
      async executeScript(args) {
        executeScriptCalls.push(args);
        if (customExecuteScript) return customExecuteScript(args);
        return [{ result: { ok: true } }];
      },
    },
    storage: {
      local: {
        async get(keys) {
          const list = Array.isArray(keys) ? keys : [keys];
          const out = {};
          for (const k of list) out[k] = storageData[k];
          return out;
        },
        async set(patch) {
          storageWrites.push(patch);
          const changes = {};
          for (const [k, v] of Object.entries(patch || {})) {
            changes[k] = { oldValue: storageData[k], newValue: v };
            storageData[k] = v;
          }
          for (const listener of storageListeners) {
            listener(changes, "local");
          }
        },
        async remove(keys) {
          for (const k of Array.isArray(keys) ? keys : [keys]) delete storageData[k];
        },
      },
      onChanged: {
        addListener(fn) { storageListeners.push(fn); },
      },
    },
    permissions: {
      async contains({ origins }) {
        return (origins || []).every((o) => granted.has(o));
      },
    },
  };

  const CFG = {
    herdrMcpUrl: "http://127.0.0.1:8772",
    automationMode: "manual",
    enabled: false,
    idleNudgeEnabled: false,
    progressTickSec: 60,
    progressFallbackSec: 1200,
    experimentalZAiEnabled: false,
    experimentalDeepSeekEnabled: false,
    experimentalGeminiEnabled: false,
    ...initialCfg,
  };
  let PROJECT_AUTOMATION = {};
  let CONVERSATION_AUTOMATION = {};
  const browserTabScopes = new Map(initialScopes);
  const browserSessionTargets = new Map(initialTargets);
  const tabVersions = new Map();
  const reloadedTabs = new Set();
  const tabRecoveryAttemptAt = new Map();
  const pageHealthForceReloadAt = new Map();
  const PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS = 180000;
  const idleNudgeRetryTimers = new Map();
  const clearIdleNudgeRetry = (k) => { idleNudgeRetryTimers.delete(k); };
  const autoBindWatches = new Map();
  const persistAutoBindState = async () => {};

  const deps = {
    RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS: ["herdr-experimental-grok"],
    chrome,
    CFG,
    PROJECT_AUTOMATION,
    CONVERSATION_AUTOMATION,
    PROJECT_AUTOMATION_STORAGE_KEY: "herdrProjectAutomation",
    CONVERSATION_AUTOMATION_STORAGE_KEY: "herdrConversationAutomation",
    AUTOMATION_MODE_MANUAL: "manual",
    AUTOMATION_MODE_PROJECT: "project_auto",
    normalizeAutomationMode: (m) => (m === "project_auto" ? "project_auto" : "manual"),
    defaultManualContinueMessage: () => "Continue",
    configuredManualContinueMessage: () => "Continue",
    defaultWakeTemplate: () => "Wake {status}",
    defaultPartialTemplate: () => "Partial {status}",
    buildWakeTemplate: (t) => String(t || "Wake"),
    setLocale: async () => {},
    syncDynamicContentScriptsHook: null,
    rebuildStreams: async () => {},
    configReady: Promise.resolve(),
    browserTabScopes,
    browserSessionTargets,
    tabVersions,
    reloadedTabs,
    tabRecoveryAttemptAt,
    pageHealthForceReloadAt,
    PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS,
    idleNudgeRetryTimers,
    clearIdleNudgeRetry,
    autoBindWatches,
    persistAutoBindState,
    forgetAutoBindWatchesForTab: () => {},
    forgetConversationNudgeState: () => {},
    reclaimUnboundConversationState: () => {},
    reconcileProgressTimers: () => {},
    callLog: () => {},
    sleep: async () => {},
    hasHostPermission: async (pat) => granted.has(pat),
    hostPermissionPatternForUrl: (raw) => {
      try { const u = new URL(raw); return `${u.protocol}//${u.host}/*`; } catch { return null; }
    },
    reloadOpenTabsAfterDynamicRegistration: async () => {},
    waitForTabComplete: async () => {},
    missingReceiverError: () => false,
    sendTabMessageWithTimeout: async (tabId, msg) => chrome.tabs.sendMessage(tabId, msg),
    chatGptConversationInfo: (raw) => {
      try {
        const u = new URL(String(raw || ""));
        if (u.origin !== "https://chatgpt.com") return null;
        const m = u.pathname.match(/^\/c\/([^/?#]+)/);
        if (!m) return null;
        return { site: "chatgpt", conversation_id: m[1], project_id: null, convKey: `https://chatgpt.com/c/${m[1]}` };
      } catch { return null; }
    },
    conversationInfoFromSupportedUrl: (raw) => {
      try {
        const u = new URL(String(raw || ""));
        if (u.origin === "https://chatgpt.com") {
          const m = u.pathname.match(/^\/c\/([^/?#]+)/);
          return m ? { site: "chatgpt", conversation_id: m[1], project_id: null, convKey: `https://chatgpt.com/c/${m[1]}` } : null;
        }
        return null;
      } catch { return null; }
    },
    loadBindings: async () => (customLoadBindings ? customLoadBindings(storedBindings) : storedBindings),
    saveBindings: async (next) => {
      storedBindings = structuredClone(next);
      if (customSaveBindings) return customSaveBindings(storedBindings);
    },
    bindingsForConv: (bindings, convKey) => Object.entries(bindings)
      .filter(([, b]) => b?.convKey === convKey)
      .map(([storeKey, b]) => ({ storeKey, ...b })),
    primaryBindingForConv: (bindings, convKey) => {
      const e = Object.entries(bindings).find(([, b]) => b?.convKey === convKey);
      return e ? { storeKey: e[0], ...e[1] } : null;
    },
    bindingsForPageInfo: (bindings, pageInfo, convKey) => {
      const targetKey = pageInfo?.convKey || convKey;
      return Object.entries(bindings)
        .filter(([, b]) => b?.convKey === targetKey)
        .map(([storeKey, b]) => ({ storeKey, ...b }));
    },
    bindingKeyForConversationInfo: (p, c) => p?.convKey || c || null,
    bindingDeliveryConvKey: (b) => b?.convKey || null,
    bindingStoreKeyFromBinding: (b) => b?.storeKey || null,
    bindingRequiredApps: () => [],
    bindingView: (b) => b,
    normalizeWorkspaceId: (b) => b?.workspace_id || null,
    normalizeAppKeyword: (k) => k || null,
    workingPaneMap: () => ({}),
    isProjectScopedBinding: () => false,
    protectBoundTab: customProtectBoundTab || (async () => ({ protected: true })),
    restoreTabDiscardabilityIfUnbound: async () => {},
    ensurePushStream: () => {},
    observedAppKeywords: () => [],
    formatPlatformAccountDisplay: (_s, e) => e || null,
    replayHeldSourceTurn: async () => {},
    migrateChatGptRootBindingState: async () => ({ migrated: false }),
    migrateZaiRootConversationState: customMigrateZai || (async () => ({ migrated: false })),
    noteAutoBindWatch: async () => null,
    autoBindWatchedSession: async () => null,
    forgetAutoBindWatch: async () => {},
    adoptProjectConversationTarget: async () => {},
    registerLocalBrowserEndpoint: async () => ({ endpoint_ref: "ep_1" }),
    getOrCreateBrowserProfileSeed: async () => "0".repeat(64),
    browserProviderCapabilities: () => ({}),
    getBrowserObservationGeneration: async () => 1,
    postBrowserRegistry: async (payload) => ({
      ok: true,
      resource: {
        resource_ref: payload.kind === "account"
          ? `bra_${payload.native_identity}`
          : `br_${payload.native_identity}`,
      },
    }),
    observeBrowserConversationOverride: customObserve,
    postBrowserActuationEvidence: async (actuationId, evidence) => {
      actuationEvidencePosts.push({ actuationId, evidence });
      if (customPostEvidence) return customPostEvidence(actuationId, evidence);
    },
    unavailableBrowserActuationEvidence: (gen, reason, observedGen = gen) => ({
      expected_generation: gen,
      observed_generation: observedGen,
      command_accepted: false,
      resource_available: false,
      result: { error: reason },
    }),
    contentActuationEvidenceWithReason: (ev, fallback) => ({ ...ev, reason: ev.reason || fallback }),
    sendBrowserActuationTabMessage: async (tabId, message) => {
      sentTabMessages.push({ tabId, message });
      if (customSendActuationTab) return customSendActuationTab(tabId, message);
      return { ok: true, evidence: { command_accepted: true, resource_available: true } };
    },
    shouldCloseArchivedChatGptTab: () => false,
    closeArchivedChatGptTabAfterProjectHome: async () => {},
    automationRuntimeGate: customRuntimeGate || (async () => ({ ok: true })),
    loadHandoffTransfers: async () => ({}),
    activeTransferFromSource: () => false,
    cachedPushWorkspaceCatalog: () => [],
    workspaceMetaForBinding: () => null,
    canonicalWorkspaceLabel: () => null,
    fetchState: customFetchState || (async () => ({ ok: true, agents: [], workspaces: [] })),
    fetchStateFresh: customFetchStateFresh || (async () => ({ ok: true, agents: [], workspaces: [] })),
    agentsInWorkspace: () => [],
    formatWorkspaceRoster: () => ({ roster: "roster", idle_hint: "", working_count: 0, workspace_label: "ws" }),
    workspaceTitleWithId: ({ id }) => id,
    reconcileWorkspaceWakeKind: (k) => k,
    runtimeSemanticCapabilities: customSemanticCaps || (async () => ({ chat_available: true })),
    fetchLlmJudge: customFetchLlmJudge || (async () => ({ ok: true, content: "CONTINUE: keep going" })),
    interpretLlmJudgeReply: (content) => ({
      done: false,
      cont: true,
      nudgeText: String(content || "").replace(/^CONTINUE:\s*/i, "").trim(),
      raw: content,
    }),
    rememberIdleNudge: (_convKey, val) => val,
    MANUAL_LLM_JUDGE_TIMEOUT_MS: 15000,
    jsonBridgeRpc: customJsonBridgeRpc || (async () => ({ ok: true, result: { tools: [{ name: "herdr_status", description: "status", inputSchema: {} }] } })),
    normalizeJsonBridgeBatch: (calls) => ({ ok: true, calls: calls || [] }),
    runJsonBridgeBatch: customRunJsonBridgeBatch || (async () => [{ ok: true, result: {} }]),
    h2wMainWorldInsertText: () => ({ ok: true }),
    browserEndpoint: { endpoint_ref: "ep_1" },
  };

  const observeWrapped = customObserve
    ? "async function observeBrowserConversation(args) { return deps.observeBrowserConversationOverride(args, realObserveBrowserConversation); }\n"
      + observeSource.replace("async function observeBrowserConversation(", "async function realObserveBrowserConversation(")
    : observeSource;

  const script = `
    with (deps) {
      ${registrySource}
      ${tabUrlsSource}
      ${syncSource}
      ${convAuthSource}
      ${notifySource}
      ${storageOnChangedSource}
      ${urlParsersSource}
      ${convInfoTabSource}
      ${browserConvSource}
      ${ownershipSource}
      ${observeWrapped}
      ${recoveryTargetSource}
      ${handleActuationSource}
      ${routeWakeSource}
      async function dispatchMessage(msg, sender = {}) {
        return await new Promise((resolve) => {
          let settled = false;
          const sendResponse = (resp) => {
            if (!settled) { settled = true; resolve(resp); }
          };
          ${jsonBridgeMsgSource}
          ${registerMsgSource}
          ${insertSubmitMsgSource}
          ${setConfigMsgSource}
          ${manualContinueMsgSource}
          sendResponse({ ok: false, error: "unhandled" });
        });
      }
      return {
        CFG,
        browserTabScopes,
        browserSessionTargets,
        tabRegistrationStates,
        autoBindWatches,
        experimentalSiteEnabled,
        beginTabRegistrationClaim,
        isTabRegistrationClaimCurrent,
        handleBrowserActuation,
        routeWakeAttempt,
        deliverWakeToTab,
        manualDirectContinue,
        manualLlmJudgeContinue,
        notifyAutomationChanged,
        dispatchMessage,
        triggerStorageChange(changes) {
          return chrome.storage.local.set(changes);
        },
        getStoredBindings: () => storedBindings,
      };
    }
  `;

  // Compile with explicit storedBindings closure access
  const factory = new Function(
    "deps",
    "getStoredBindings",
    script.replace("getStoredBindings: () => storedBindings,", "getStoredBindings,"),
  );
  const api = factory(deps, () => storedBindings);

  return {
    api,
    sentTabMessages,
    executeScriptCalls,
    actuationEvidencePosts,
    storageWrites,
    registeredScripts,
    storageData,
  };
}

function createContentBridgeAndBaseHarness(options = {}) {
  const {
    site = "deepseek",
    initialEnabled = true,
    url = site === "z.ai" ? "https://chat.z.ai/c/chat-1" : "https://chat.deepseek.com/a/chat/s/chat-1",
    jsonBridgeCatalogDelay = null,
    jsonBridgeCatalogTools = [{ name: "herdr_status", description: "status", inputSchema: {} }],
  } = options;

  const timers = createVirtualTimers();
  const dispatchedEvents = [];
  const fillCalls = [];
  const formSubmitCalls = [];
  const sendBgCalls = [];
  const storageListeners = [];
  const runtimeMessageListeners = [];
  const storageState = {
    experimentalZAiEnabled: site === "z.ai" ? initialEnabled : false,
    experimentalDeepSeekEnabled: site === "deepseek" ? initialEnabled : false,
  };

  const textarea = {
    tagName: "TEXTAREA",
    value: "",
    isConnected: true,
    offsetParent: {},
    style: { opacity: "" },
    dataset: {},
    focus() {},
    addEventListener() {},
    closest(sel) {
      if (sel === "form") return formEl;
      return null;
    },
    dispatchEvent(event) {
      if (event.type === "keydown" || event.type === "keypress") {
        dispatchedEvents.push({
          type: event.type,
          key: event.key,
          code: event.code,
          valueAtSend: textarea.value,
        });
        if (event.type === "keypress" && event.key === "Enter") {
          textarea.value = "";
        }
      }
      return true;
    },
  };
  const formEl = {
    dataset: {},
    addEventListener() {},
    requestSubmit() {
      formSubmitCalls.push(textarea.value);
      textarea.value = "";
    },
  };

  const context = {
    console: { log() {}, warn() {}, error() {} },
    Date: { now: timers.now },
    setTimeout: timers.setTimeout,
    clearTimeout: timers.clearTimeout,
    setInterval: timers.setInterval,
    clearInterval: timers.clearInterval,
    queueMicrotask,
    Promise,
    Set,
    Map,
    Array,
    Object,
    String,
    Number,
    Boolean,
    RegExp,
    Error,
    TypeError,
    JSON,
    URL,
    HTMLTextAreaElement: {
      prototype: {
        __proto__: null,
      },
    },
    HTMLInputElement: { prototype: {} },
    KeyboardEvent: class KeyboardEvent {
      constructor(type, init = {}) {
        this.type = type;
        Object.assign(this, init);
      }
    },
    Event: class Event {
      constructor(type, init = {}) {
        this.type = type;
        Object.assign(this, init);
      }
    },
    MutationObserver: class MutationObserver {
      observe() {}
      disconnect() {}
    },
    location: new URL(url),
    document: {
      hidden: false,
      body: {},
      querySelector(sel) {
        if (sel === "textarea" || sel === "textarea[name=search]") return textarea;
        return null;
      },
      querySelectorAll() { return []; },
      createElement() { return { style: {}, dataset: {}, addEventListener() {}, remove() {} }; },
    },
    chrome: {
      runtime: {
        id: "ext-id",
        lastError: null,
        sendMessage(msg, cb) {
          sendBgCalls.push(msg);
          if (msg?.type === "h2w_json_bridge_catalog" && jsonBridgeCatalogDelay) {
            void jsonBridgeCatalogDelay.promise.then((resp) => cb?.(resp));
            return;
          }
          if (msg?.type === "h2w_json_bridge_catalog") {
            cb?.({ ok: true, tools: jsonBridgeCatalogTools });
            return;
          }
          cb?.({ ok: true });
        },
        onMessage: {
          addListener(fn) { runtimeMessageListeners.push(fn); },
        },
      },
      storage: {
        local: {
          async get(keys) {
            const out = {};
            for (const k of Array.isArray(keys) ? keys : [keys]) out[k] = storageState[k];
            return out;
          },
        },
        onChanged: {
          addListener(fn) { storageListeners.push(fn); },
        },
      },
    },
  };
  Object.defineProperty(context.HTMLTextAreaElement.prototype, "value", {
    configurable: true,
    set(v) {
      fillCalls.push(v);
      textarea.value = v;
    },
    get() {
      return textarea.value;
    },
  });
  context.window = context;
  context.globalThis = context;
  vm.createContext(context);

  vm.runInContext(baseSource, context, { filename: "base.js" });
  if (site === "z.ai") {
    vm.runInContext(zaiSource, context, { filename: "zai.js" });
  } else {
    vm.runInContext(deepseekSource, context, { filename: "deepseek.js" });
  }
  context.__H2W_SPEAKS_JSON__ = {
    enabled: true,
    getLatestReply: () => "",
    getReplyBlockCount: () => 0,
    isReplyDone: () => true,
  };
  vm.runInContext(jsonBridgeCoreSource, context, { filename: "json-bridge-core.js" });
  const jbPromise = vm.runInContext(jsonBridgeSource, context, { filename: "json-bridge.js" });

  return {
    context,
    ready: Promise.resolve(jbPromise),
    timers,
    textarea,
    dispatchedEvents,
    fillCalls,
    formSubmitCalls,
    sendBgCalls,
    async setExperimentalEnabled(enabled, { viaBroadcast = true, viaStorage = true } = {}) {
      const flag = site === "z.ai" ? "experimentalZAiEnabled" : "experimentalDeepSeekEnabled";
      const prev = storageState[flag];
      storageState[flag] = enabled;
      if (viaStorage) {
        for (const fn of storageListeners) {
          fn({ [flag]: { oldValue: prev, newValue: enabled } }, "local");
        }
      }
      if (viaBroadcast) {
        for (const fn of runtimeMessageListeners) {
          fn({ type: "h2w_automation_changed", experimentalSites: { [site]: enabled } }, {}, () => {});
        }
      }
      await flushMicrotasks(8);
    },
  };
}

function createWakeContentHarness(options = {}) {
  const {
    site = "gemini",
    initialEnabled = true,
    url = site === "gemini" ? "https://gemini.google.com/app/0123456789abcdef" : "https://chat.deepseek.com/a/chat/s/chat-1",
    insertMainDeferred = null,
    accountIdentityDeferred = null,
    registerDeferred = null,
    automationStateDeferreds = null,
    registerDeferreds = null,
    automationStateEnabled = false,
  } = options;

  const timers = createVirtualTimers();
  const runtimeMessageListeners = [];
  const storageListeners = [];
  const sendBgCalls = [];
  const insertMainCalls = [];
  const submitMainCalls = [];
  const sendButtonClicks = [];
  const enterEvents = [];
  const fillInputCalls = [];
  const clearComposerCalls = [];
  const domChildren = [];

  const storageState = {
    experimentalZAiEnabled: site === "z.ai" ? initialEnabled : false,
    experimentalDeepSeekEnabled: site === "deepseek" ? initialEnabled : false,
    experimentalGeminiEnabled: site === "gemini" ? initialEnabled : false,
  };

  const inputEl = {
    tagName: site === "gemini" ? "DIV" : "TEXTAREA",
    innerText: "",
    textContent: "",
    value: site === "gemini" ? undefined : "",
    isConnected: true,
    offsetParent: {},
    style: { opacity: "" },
    get childNodes() { return domChildren; },
    getAttribute(name) {
      if (site === "gemini" && name === "contenteditable") return "true";
      if (site === "gemini" && name === "role") return "textbox";
      return null;
    },
    closest(sel) {
      if (site === "gemini" && (sel.includes("input-area-v2") || sel.includes("input-area-container"))) {
        return composerEl;
      }
      return null;
    },
    focus() {},
    dispatchEvent(ev) {
      if (ev.type === "keydown" || ev.type === "keypress") {
        enterEvents.push({ type: ev.type, key: ev.key, valueAtSend: inputEl.value });
        if (site !== "gemini" && ev.type === "keypress" && ev.key === "Enter") {
          inputEl.value = "";
        }
      }
      return true;
    },
  };

  const sendButton = {
    tagName: "BUTTON",
    isConnected: true,
    disabled: false,
    offsetParent: {},
    getAttribute(name) {
      if (name === "aria-label") return "Send message";
      if (name === "class") return "send-button";
      return null;
    },
    click() {
      sendButtonClicks.push(Date.now());
    },
  };

  const composerEl = {
    tagName: "INPUT-AREA-V2",
    isConnected: true,
    offsetParent: {},
    querySelector(sel) {
      if (sel.includes("ql-editor") || sel.includes("contenteditable")) return inputEl;
      return null;
    },
    querySelectorAll(sel) {
      if (sel.includes("Send") || sel.includes("send-button")) return [sendButton];
      return [];
    },
  };

  const context = {
    console: { log() {}, warn() {}, error() {} },
    Date: { now: timers.now },
    setTimeout: timers.setTimeout,
    clearTimeout: timers.clearTimeout,
    setInterval: timers.setInterval,
    clearInterval: timers.clearInterval,
    Promise,
    Set,
    Map,
    Array,
    Object,
    String,
    Number,
    Boolean,
    RegExp,
    Error,
    TypeError,
    JSON,
    URL,
    WeakSet,
    crypto: {
      randomUUID: () => "11111111-1111-4111-8111-111111111111",
      subtle: {
        digest: async () => new Uint8Array(32).buffer,
      },
    },
    TextEncoder,
    Uint8Array,
    KeyboardEvent: class KeyboardEvent {
      constructor(type, init = {}) {
        this.type = type;
        Object.assign(this, init);
      }
    },
    Event: class Event {
      constructor(type, init = {}) {
        this.type = type;
        Object.assign(this, init);
      }
    },
    MutationObserver: class MutationObserver {
      observe() {}
      disconnect() {}
    },
    HTMLTextAreaElement: { prototype: {} },
    HTMLInputElement: { prototype: {} },
    location: new URL(url),
    sessionStorage: {
      getItem: () => null,
      setItem: () => {},
      removeItem: () => {},
    },
    document: {
      hidden: false,
      body: {
        appendChild() {},
      },
      documentElement: {
        style: { removeProperty() {} },
        setAttribute() {},
        getAttribute: () => null,
      },
      getElementById: () => null,
      querySelector(sel) {
        if (sel === "textarea" || sel === "textarea[name=search]" || sel.includes("ql-editor") || sel.includes("contenteditable")) {
          return inputEl;
        }
        return null;
      },
      querySelectorAll(sel) {
        if (site === "gemini" && sel.includes("conversation-container")) {
          return [{
            tagName: "DIV",
            id: "turn-1",
            isConnected: true,
            offsetParent: {},
            getAttribute: (name) => (name === "id" ? "turn-1" : name === "class" ? "conversation-container" : null),
          }];
        }
        if (site === "gemini" && (sel.includes("ql-editor") || sel.includes("contenteditable"))) return [inputEl];
        if (sel.includes("Send") || sel.includes("send-button")) return [sendButton];
        if (sel.includes("Google Account")) {
          return [{
            isConnected: true,
            offsetParent: {},
            closest: (s) => (s.includes("header") || s.includes("gb") ? { tagName: "HEADER" } : null),
            getAttribute: (name) => (name === "aria-label" ? "Google Account: user@example.com" : null),
          }];
        }
        return [];
      },
      hasFocus: () => true,
    },
    chrome: {
      runtime: {
        id: "ext-id",
        lastError: null,
        sendMessage(msg, cb) {
          sendBgCalls.push(msg);
          if (msg?.type === "h2w_read_gemini_wiz_data") {
            cb?.({ ok: true, data: { oPEP7c: "user@example.com", QrtxK: "0" } });
            return;
          }
          if (msg?.type === "h2w_extension_owner_status") {
            cb?.({ ok: true, active: true });
            return;
          }
          if (msg?.type === "h2w_automation_state") {
            if (Array.isArray(automationStateDeferreds) && automationStateDeferreds.length > 0) {
              const deferred = automationStateDeferreds.shift();
              void deferred.promise.then((r) => cb?.(r ?? { ok: true, enabled: automationStateEnabled, runtime_available: true, labels: {} }));
              return;
            }
            cb?.({ ok: true, enabled: automationStateEnabled, runtime_available: true, labels: {} });
            return;
          }
          if (msg?.type === "h2w_insert_main") {
            insertMainCalls.push(msg);
            if (insertMainDeferred) {
              void insertMainDeferred.promise.then((r) => cb?.(r));
              return;
            }
            inputEl.innerText = msg.text;
            inputEl.textContent = msg.text;
            cb?.({ ok: true });
            return;
          }
          if (msg?.type === "h2w_submit_main") {
            submitMainCalls.push(msg);
            cb?.({ ok: true });
            return;
          }
          if (msg?.type === "h2w_register") {
            if (Array.isArray(registerDeferreds) && registerDeferreds.length > 0) {
              const deferred = registerDeferreds.shift();
              void deferred.promise.then((r) => cb?.(r));
              return;
            }
            if (registerDeferred) {
              void registerDeferred.promise.then((r) => cb?.(r));
              return;
            }
            cb?.({
              bound: false,
              browser_session_ref: "br_sess_1",
              browser_generation: 1,
              browser_account_ref: "bra_1",
            });
            return;
          }
          cb?.({ ok: true });
        },
        onMessage: {
          addListener(fn) { runtimeMessageListeners.push(fn); },
        },
      },
      storage: {
        local: {
          async get(keys) {
            const out = {};
            for (const k of Array.isArray(keys) ? keys : [keys]) out[k] = storageState[k];
            return out;
          },
          async set() {},
        },
        onChanged: {
          addListener(fn) { storageListeners.push(fn); },
        },
      },
    },
  };
  Object.defineProperty(context.HTMLTextAreaElement.prototype, "value", {
    configurable: true,
    set(v) {
      fillInputCalls.push(v);
      inputEl.value = v;
    },
    get() {
      return inputEl.value;
    },
  });
  context.window = context;
  context.globalThis = context;
  vm.createContext(context);

  vm.runInContext(baseSource, context, { filename: "base.js" });
  if (site === "gemini") {
    vm.runInContext(geminiSource, context, { filename: "gemini.js" });
  } else if (site === "z.ai") {
    vm.runInContext(zaiSource, context, { filename: "zai.js" });
  } else {
    vm.runInContext(deepseekSource, context, { filename: "deepseek.js" });
  }
  if (accountIdentityDeferred) {
    let identityCallCount = 0;
    context.__H2W_ADAPTER__.getAccountNativeIdentity = async () => {
      identityCallCount += 1;
      if (identityCallCount === 1) return accountIdentityDeferred.promise;
      return new Promise(() => {});
    };
    if (typeof context.__H2W_ADAPTER__.getAccountObservation === "function") {
      let obsCallCount = 0;
      context.__H2W_ADAPTER__.getAccountObservation = async () => {
        obsCallCount += 1;
        if (obsCallCount === 1) {
          const val = await accountIdentityDeferred.promise;
          return val
            ? { state: "observed", nativeIdentity: val, source: "test_deferred" }
            : { state: "unobservable", nativeIdentity: null, source: "test_deferred" };
        }
        return new Promise(() => {});
      };
    }
  }
  const origClear = vm.runInContext("BaseAdapter.prototype.fillInput", context);
  vm.runInContext("BaseAdapter.prototype", context).fillInput = function (text) {
    if (text === "") clearComposerCalls.push("fill-empty");
    return origClear.call(this, text);
  };

  vm.runInContext(wakeSource, context, { filename: "wake.js" });

  async function dispatchContentMessage(msg) {
    if (!runtimeMessageListeners.length) {
      return { ok: false, error: "no-listener" };
    }
    return await new Promise((resolve) => {
      let settled = false;
      const sendResponse = (resp) => {
        if (!settled) { settled = true; resolve(resp); }
      };
      let asyncHandled = false;
      for (const fn of runtimeMessageListeners) {
        const asyncRet = fn(msg, {}, sendResponse);
        if (asyncRet === true) asyncHandled = true;
      }
      if (!settled && !asyncHandled) {
        settled = true;
        resolve({ ok: false, error: "unhandled" });
      }
    });
  }

  return {
    context,
    timers,
    inputEl,
    sendButton,
    sendBgCalls,
    insertMainCalls,
    submitMainCalls,
    sendButtonClicks,
    enterEvents,
    fillInputCalls,
    clearComposerCalls,
    domChildren,
    dispatchContentMessage,
    async setExperimentalEnabled(enabled, { viaBroadcast = true, viaStorage = true } = {}) {
      const flag = site === "gemini"
        ? "experimentalGeminiEnabled"
        : (site === "z.ai" ? "experimentalZAiEnabled" : "experimentalDeepSeekEnabled");
      const prev = storageState[flag];
      storageState[flag] = enabled;
      if (viaStorage) {
        for (const fn of storageListeners) {
          fn({ [flag]: { oldValue: prev, newValue: enabled } }, "local");
        }
      }
      if (viaBroadcast) {
        await dispatchContentMessage({
          type: "h2w_automation_changed",
          experimentalSites: { [site]: enabled },
        });
      }
      await flushMicrotasks(8);
    },
  };
}

test(
  "user invalidates hot-disabled broadcast and in-flight registration | Given Gemini and Z.ai tabs with in-flight registrations | When the experimental site is disabled mid-flight and even re-enabled before resume | Then disabled tabs receive the broadcast, old registrations commit nothing, and Z.ai/DeepSeek still bind without account_ref",
  { timeout: 10000 },
  async () => {
    const observePause = createDeferred();
    const geminiTab = { id: 101, url: "https://gemini.google.com/app/0123456789abcdef" };
    const zaiTab = { id: 102, url: "https://chat.z.ai/c/zai-1" };
    const deepseekTab = { id: 103, url: "https://chat.deepseek.com/a/chat/s/ds-1" };

    const bg = createBackgroundHarness({
      cfg: {
        experimentalGeminiEnabled: false,
        experimentalZAiEnabled: true,
        experimentalDeepSeekEnabled: true,
      },
      tabs: [geminiTab, zaiTab, deepseekTab],
      observeBrowserConversation: async (args, real) => {
        if (args.provider === "gemini") {
          await observePause.promise;
        }
        return real(args);
      },
    });

    // Already-disabled Gemini tab still receives h2w_automation_changed on broadcast.
    await bg.api.notifyAutomationChanged();
    assert.ok(
      bg.sentTabMessages.some((m) => m.tabId === 101 && m.message?.type === "h2w_automation_changed"),
      "notifyAutomationChanged must reach already-disabled experimental tabs",
    );

    // Z.ai and DeepSeek still register & bind cleanly without account_ref when enabled.
    const zaiReg = await bg.api.dispatchMessage(
      {
        type: "h2w_register",
        site: "z.ai",
        url: zaiTab.url,
        convKey: zaiTab.url,
        registrationInstanceId: "inst-zai",
        documentGeneration: 1,
        registrationAttempt: 1,
      },
      { tab: { id: 102, url: zaiTab.url }, frameId: 0, documentLifecycle: "active" },
    );
    assert.equal(zaiReg.bound, false);
    assert.equal(zaiReg.error, undefined);

    // Z.ai paused during h2w_register (no account_ref) invalidates on disable + re-enable and leaves bindings untouched.
    const zaiLoadPause = createDeferred();
    const zaiPauseBg = createBackgroundHarness({
      cfg: { experimentalZAiEnabled: true },
      tabs: [zaiTab],
      loadBindings: async () => zaiLoadPause.promise,
      bindings: {
        existing: { convKey: "https://chat.z.ai/c/existing", workspace_id: "ws-e", pane: "p1", site: "z.ai" },
      },
    });
    const zaiPausedReg = zaiPauseBg.api.dispatchMessage(
      {
        type: "h2w_register",
        site: "z.ai",
        url: zaiTab.url,
        convKey: zaiTab.url,
        registrationInstanceId: "inst-zai-pause",
        documentGeneration: 1,
        registrationAttempt: 1,
      },
      { tab: { id: 102, url: zaiTab.url }, frameId: 0, documentLifecycle: "active" },
    );
    await flushMicrotasks(10);
    await zaiPauseBg.api.dispatchMessage({ type: "h2w_set_config", config: { experimentalZAiEnabled: false } });
    await zaiPauseBg.api.dispatchMessage({ type: "h2w_set_config", config: { experimentalZAiEnabled: true } });
    zaiLoadPause.resolve(zaiPauseBg.api.getStoredBindings());
    const zaiStaleResp = await zaiPausedReg;
    assert.equal(zaiStaleResp.ok, false);
    assert.equal(zaiStaleResp.error, "experimental-site-disabled");
    assert.deepEqual(Object.keys(zaiPauseBg.api.getStoredBindings()), ["existing"]);

    // DeepSeek registers cleanly without account_ref as well.
    const dsReg = await bg.api.dispatchMessage(
      {
        type: "h2w_register",
        site: "deepseek",
        url: deepseekTab.url,
        convKey: deepseekTab.url,
        registrationInstanceId: "inst-ds",
        documentGeneration: 1,
        registrationAttempt: 1,
      },
      { tab: { id: 103, url: deepseekTab.url }, frameId: 0, documentLifecycle: "active" },
    );
    assert.equal(dsReg.bound, false);
    assert.equal(dsReg.error, undefined);

    // Enable Gemini, start registration, pause mid-observe, then hot-disable AND re-enable before resume.
    await bg.api.dispatchMessage({ type: "h2w_set_config", config: { experimentalGeminiEnabled: true } });
    const pendingReg = bg.api.dispatchMessage(
      {
        type: "h2w_register",
        site: "gemini",
        url: geminiTab.url,
        convKey: geminiTab.url,
        accountNativeIdentity: "google-acct-1",
        registrationInstanceId: "inst-gem",
        documentGeneration: 1,
        registrationAttempt: 1,
      },
      { tab: { id: 101, url: geminiTab.url }, frameId: 0, documentLifecycle: "active" },
    );
    await flushMicrotasks(10);

    await bg.api.dispatchMessage({ type: "h2w_set_config", config: { experimentalGeminiEnabled: false } });
    assert.equal(bg.api.browserTabScopes.has(101), false);
    // Re-enable before the paused observe resumes: old request MUST stay invalid.
    await bg.api.dispatchMessage({ type: "h2w_set_config", config: { experimentalGeminiEnabled: true } });

    observePause.resolve();
    const staleResp = await pendingReg;
    assert.equal(staleResp.ok, false);
    assert.equal(staleResp.error, "experimental-site-disabled");
    assert.equal(bg.api.browserTabScopes.has(101), false);
    assert.equal(bg.api.browserSessionTargets.size, 0);

    // Fresh registration after re-enable succeeds.
    const freshResp = await bg.api.dispatchMessage(
      {
        type: "h2w_register",
        site: "gemini",
        url: geminiTab.url,
        convKey: geminiTab.url,
        accountNativeIdentity: "google-acct-1",
        registrationInstanceId: "inst-gem",
        documentGeneration: 1,
        registrationAttempt: 2,
      },
      { tab: { id: 101, url: geminiTab.url }, frameId: 0, documentLifecycle: "active" },
    );
    assert.equal(freshResp.browser_account_ref, "bra_google-acct-1");
    assert.equal(bg.api.browserTabScopes.has(101), true);
  },
);

test(
  "user gets no h2w_register or local registration state after content-side disable during identity read | Given Gemini wake.js paused in account identity read | When hot-disabled and re-enabled before identity resolves | Then no h2w_register message is sent",
  { timeout: 10000 },
  async () => {
    const idDeferred = createDeferred();
    const wake = createWakeContentHarness({
      site: "gemini",
      initialEnabled: true,
      accountIdentityDeferred: idDeferred,
    });
    await flushMicrotasks(12);
    const registerCallsBefore = wake.sendBgCalls.filter((m) => m.type === "h2w_register").length;
    assert.equal(registerCallsBefore, 0);

    await wake.setExperimentalEnabled(false);
    await wake.setExperimentalEnabled(true);
    idDeferred.resolve("google-acct-1");
    await flushMicrotasks(16);

    const registerCallsAfter = wake.sendBgCalls.filter((m) => m.type === "h2w_register").length;
    assert.equal(registerCallsAfter, 0);
  },
);

test(
  "user gets no page mutation when experimental site is disabled during insert | Given Gemini MAIN-world insert and Z.ai JSON bridge in flight | When hot-disabled during insert and re-enabled | Then no further insert, submit click, Enter, or strip mutation happens",
  { timeout: 10000 },
  async () => {
    // 1. Background rejects h2w_insert_main and h2w_submit_main when disabled.
    const bg = createBackgroundHarness({
      cfg: { experimentalGeminiEnabled: false },
      tabs: [{ id: 201, url: "https://gemini.google.com/app/0123456789abcde2" }],
    });
    const bgInsertResp = await bg.api.dispatchMessage(
      { type: "h2w_insert_main", site: "gemini", text: "hello", selector: "div.ql-editor" },
      { tab: { id: 201, url: "https://gemini.google.com/app/0123456789abcde2" } },
    );
    assert.equal(bgInsertResp.ok, false);
    assert.equal(bgInsertResp.error, "experimental-site-disabled");
    assert.equal(bg.executeScriptCalls.length, 0);

    // 2. wake.js paused in insertMainWorld on Gemini: disable + re-enable before insert resolves.
    const insertDeferred = createDeferred();
    const wake = createWakeContentHarness({
      site: "gemini",
      initialEnabled: true,
      insertMainDeferred: insertDeferred,
      automationStateEnabled: true,
    });
    await flushMicrotasks(12);

    const wakePromise = wake.dispatchContentMessage({
      type: "h2w_wake",
      data: { template: "hello gemini", manual: true },
    });
    await flushMicrotasks(12);
    assert.equal(wake.insertMainCalls.length, 1);

    await wake.setExperimentalEnabled(false);
    await wake.setExperimentalEnabled(true);
    insertDeferred.resolve({ ok: false, error: "late" });
    const wakeResult = await wakePromise;
    await wake.timers.advanceBy(5000);

    assert.equal(wakeResult.ok, false);
    assert.equal(wake.insertMainCalls.length, 1);
    assert.equal(wake.submitMainCalls.length, 0);
    assert.equal(wake.sendButtonClicks.length, 0);
    assert.equal(wake.enterEvents.length, 0);

    // 3. json-bridge.js paused in ensureCatalog: disable must NOT fall back to sendRaw(userText).
    const catDeferred = createDeferred();
    const jb = createContentBridgeAndBaseHarness({
      site: "z.ai",
      initialEnabled: true,
      jsonBridgeCatalogDelay: catDeferred,
    });
    await jb.ready;
    await flushMicrotasks(8);
    const submitPromise = jb.context.__H2W_JSON_BRIDGE__.submitTask("run check");
    await flushMicrotasks(8);
    await jb.setExperimentalEnabled(false);
    await jb.setExperimentalEnabled(true);
    catDeferred.resolve({ ok: false, error: "unavailable" });
    const jbResult = await submitPromise;
    await jb.timers.advanceBy(2000);

    assert.equal(jbResult.ok, false);
    assert.equal(jb.fillCalls.length, 0);
    assert.equal(jb.dispatchedEvents.length, 0);
    assert.equal(jb.formSubmitCalls.length, 0);

    // 4. json-bridge.js sendRaw paused during its 420ms pre-send delay: disable + re-enable before 420ms.
    const jbSendRaw = createContentBridgeAndBaseHarness({
      site: "deepseek",
      initialEnabled: true,
    });
    await jbSendRaw.ready;
    await flushMicrotasks(8);
    const sendRawPromise = jbSendRaw.context.__H2W_JSON_BRIDGE__.sendRaw("late bridge text");
    await flushMicrotasks(4);
    assert.equal(jbSendRaw.fillCalls.length, 1);
    await jbSendRaw.timers.advanceBy(100);
    await jbSendRaw.setExperimentalEnabled(false);
    await jbSendRaw.setExperimentalEnabled(true);
    await jbSendRaw.timers.advanceBy(500);
    const sendRawOk = await sendRawPromise;
    await jbSendRaw.timers.advanceBy(500);
    assert.equal(sendRawOk, false);
    assert.equal(jbSendRaw.dispatchedEvents.length, 0);
    assert.equal(jbSendRaw.formSubmitCalls.length, 0);
  },
);

test(
  "user gets zero delayed Enter events when disabled during BaseAdapter 400ms send window | Given DeepSeek BaseAdapter.send() scheduled with 400ms delay | When hot-disabled at 100ms and even re-enabled at 200ms | Then the pre-disable timer fires zero Enter events while a post-reenable send succeeds",
  { timeout: 10000 },
  async () => {
    const jb = createContentBridgeAndBaseHarness({
      site: "deepseek",
      initialEnabled: true,
    });
    await jb.ready;
    await flushMicrotasks(8);

    jb.context.__H2W_ADAPTER__.fillInput("first message");
    const started = jb.context.__H2W_ADAPTER__.send();
    assert.equal(started, true);
    assert.equal(jb.dispatchedEvents.length, 0);

    await jb.timers.advanceBy(100);
    await jb.setExperimentalEnabled(false);
    await jb.timers.advanceBy(100);
    // Re-enable before 400ms elapses: old delayed Enter MUST NOT revive.
    await jb.setExperimentalEnabled(true);
    await jb.timers.advanceBy(400);
    assert.equal(jb.dispatchedEvents.length, 0);

    // A brand-new send after re-enable works normally.
    jb.context.__H2W_ADAPTER__.fillInput("second message");
    assert.equal(jb.context.__H2W_ADAPTER__.send(), true);
    await jb.timers.advanceBy(450);
    assert.equal(jb.dispatchedEvents.length, 2);
    assert.equal(jb.dispatchedEvents[0].valueAtSend, "second message");
  },
);

test(
  "user gets zero page wake when disabled during manual continue | Given Z.ai manual continue direct and judge paused mid-flight | When hot-disabled and re-enabled before resume | Then manual continue fails closed and sends zero h2w_wake messages",
  { timeout: 10000 },
  async () => {
    const bindingsDeferred = createDeferred();
    const judgeDeferred = createDeferred();
    const zaiUrl = "https://chat.z.ai/c/manual-1";

    const bg = createBackgroundHarness({
      cfg: { experimentalZAiEnabled: true },
      tabs: [{ id: 301, url: zaiUrl }],
      loadBindings: async () => bindingsDeferred.promise,
      fetchLlmJudge: async () => judgeDeferred.promise,
    });

    const directPromise = bg.api.dispatchMessage(
      { type: "h2w_manual_continue", action: "direct", convKey: zaiUrl, site: "z.ai" },
      { tab: { id: 301, url: zaiUrl } },
    );
    const judgePromise = bg.api.dispatchMessage(
      {
        type: "h2w_manual_continue",
        action: "judge",
        convKey: zaiUrl,
        site: "z.ai",
        userText: "hi",
        assistantText: "working",
      },
      { tab: { id: 301, url: zaiUrl } },
    );
    await flushMicrotasks(12);

    await bg.api.dispatchMessage({ type: "h2w_set_config", config: { experimentalZAiEnabled: false } });
    await bg.api.dispatchMessage({ type: "h2w_set_config", config: { experimentalZAiEnabled: true } });

    bindingsDeferred.resolve({
      "k1": { convKey: zaiUrl, workspace_id: "ws-1", pane: "p1", tabId: 301, site: "z.ai" },
    });
    judgeDeferred.resolve({ ok: true, content: "CONTINUE: keep going" });

    const directResp = await directPromise;
    const judgeResp = await judgePromise;
    assert.equal(directResp.ok, false);
    assert.equal(directResp.error, "experimental-site-disabled");
    assert.equal(judgeResp.ok, false);
    assert.equal(judgeResp.error, "experimental-site-disabled");
    assert.equal(
      bg.sentTabMessages.filter((m) => m.message?.type === "h2w_wake").length,
      0,
    );
  },
);

test(
  "user gets cached dispatch rejected and cache purged on hot-disable | Given cached Gemini browserSessionTargets and Z.ai binding paused mid-dispatch | When hot-disabled and re-enabled | Then cached targets are cleared and zero actuation or wake messages hit the page",
  { timeout: 10000 },
  async () => {
    const geminiUrl = "https://gemini.google.com/app/0123456789abcde3";
    const zaiUrl = "https://chat.z.ai/c/zai-cached";
    const tabsGetDeferred = createDeferred();
    const runtimeGateDeferred = createDeferred();

    const bg = createBackgroundHarness({
      cfg: { experimentalGeminiEnabled: true, experimentalZAiEnabled: true },
      tabs: [
        { id: 401, url: geminiUrl, status: "complete" },
        { id: 402, url: zaiUrl, status: "complete" },
      ],
      browserTabScopes: [
        [401, { provider: "gemini", accountRef: "bra_g1", observationGeneration: 1 }],
      ],
      browserSessionTargets: [
        ["br_gem_1", {
          provider: "gemini",
          tabId: 401,
          convKey: geminiUrl,
          conversationId: "0123456789abcde3",
          observationGeneration: 1,
          accountRef: "bra_g1",
        }],
      ],
      tabsGet: async (tabId) => {
        if (tabId === 401) return tabsGetDeferred.promise;
        return { id: tabId, url: zaiUrl };
      },
      automationRuntimeGate: async () => runtimeGateDeferred.promise,
    });

    const actuationPromise = bg.api.handleBrowserActuation({
      actuation_id: "ba_0000000000000001",
      dispatch_id: "bd_" + "a".repeat(64),
      protocol: "herdr-browser-actuation/v1",
      operation: "herdr_mcp.browser_dispatch.submit",
      expected_generation: 1,
      params: {
        provider: "gemini",
        session_ref: "br_gem_1",
        message: "hello cached gemini",
      },
    });
    const routePromise = bg.api.routeWakeAttempt(
      { convKey: zaiUrl, tabId: 402, site: "z.ai", workspace_id: "ws-1", pane: "p1" },
      { status: "idle", output: "" },
      "Wake",
      null,
      { ownTask: true },
    );
    await flushMicrotasks(12);

    // Hot-disable both and re-enable before paused awaits resolve.
    await bg.api.dispatchMessage({
      type: "h2w_set_config",
      config: { experimentalGeminiEnabled: false, experimentalZAiEnabled: false },
    });
    assert.equal(bg.api.browserTabScopes.has(401), false);
    assert.equal(bg.api.browserSessionTargets.has("br_gem_1"), false);

    await bg.api.dispatchMessage({
      type: "h2w_set_config",
      config: { experimentalGeminiEnabled: true, experimentalZAiEnabled: true },
    });

    tabsGetDeferred.resolve({ id: 401, url: geminiUrl });
    runtimeGateDeferred.resolve({ ok: true });
    await actuationPromise;
    const routeResp = await routePromise;

    assert.equal(routeResp.ok, false);
    assert.equal(routeResp.error, "experimental-site-disabled");
    assert.equal(
      bg.sentTabMessages.filter((m) => m.message?.type === "h2w_browser_actuation" || m.message?.type === "h2w_wake").length,
      0,
    );
    assert.equal(bg.actuationEvidencePosts.length, 1);
    assert.equal(bg.actuationEvidencePosts[0].evidence.result.error, "experimental_site_disabled");
  },
);

test(
  "user keeps ChatGPT, Claude, and Grok unaffected when experimental sites are hot-disabled | Given active core and dynamic provider scopes, session targets, and bindings | When Gemini and Z.ai are hot-disabled | Then ChatGPT, Claude, and Grok scopes, targets, and manual continue remain intact",
  { timeout: 10000 },
  async () => {
    const gptUrl = "https://chatgpt.com/c/gpt-1";
    const claudeUrl = "https://claude.ai/chat/11111111-2222-3333-4444-555555555555";
    const grokUrl = "https://grok.com/c/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    const gemUrl = "https://gemini.google.com/app/0123456789abcde4";

    const bg = createBackgroundHarness({
      cfg: { experimentalGeminiEnabled: true, experimentalZAiEnabled: true },
      tabs: [
        { id: 501, url: gptUrl },
        { id: 502, url: claudeUrl },
        { id: 503, url: grokUrl },
        { id: 504, url: gemUrl },
      ],
      browserTabScopes: [
        [501, { provider: "chatgpt", accountRef: "bra_gpt", observationGeneration: 1 }],
        [502, { provider: "claude", accountRef: "bra_claude", observationGeneration: 1 }],
        [503, { provider: "grok", accountRef: "bra_grok", observationGeneration: 1 }],
        [504, { provider: "gemini", accountRef: "bra_gem", observationGeneration: 1 }],
      ],
      browserSessionTargets: [
        ["br_gpt", { provider: "chatgpt", tabId: 501, convKey: gptUrl, conversationId: "gpt-1", observationGeneration: 1 }],
        ["br_claude", { provider: "claude", tabId: 502, convKey: claudeUrl, conversationId: "11111111-2222-3333-4444-555555555555", observationGeneration: 1 }],
        ["br_grok", { provider: "grok", tabId: 503, convKey: grokUrl, conversationId: "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", observationGeneration: 1 }],
        ["br_gem", { provider: "gemini", tabId: 504, convKey: gemUrl, conversationId: "0123456789abcde4", observationGeneration: 1 }],
      ],
      bindings: {
        "gpt": { convKey: gptUrl, tabId: 501, site: "chatgpt", workspace_id: "ws-1" },
      },
    });

    await bg.api.dispatchMessage({
      type: "h2w_set_config",
      config: { experimentalGeminiEnabled: false, experimentalZAiEnabled: false },
    });

    assert.equal(bg.api.browserTabScopes.has(504), false);
    assert.equal(bg.api.browserSessionTargets.has("br_gem"), false);
    assert.equal(bg.api.browserTabScopes.has(501), true);
    assert.equal(bg.api.browserTabScopes.has(502), true);
    assert.equal(bg.api.browserTabScopes.has(503), true);
    assert.equal(bg.api.browserSessionTargets.has("br_gpt"), true);
    assert.equal(bg.api.browserSessionTargets.has("br_claude"), true);
    assert.equal(bg.api.browserSessionTargets.has("br_grok"), true);

    const gptManual = await bg.api.dispatchMessage(
      { type: "h2w_manual_continue", action: "direct", convKey: gptUrl },
      { tab: { id: 501, url: gptUrl } },
    );
    assert.equal(gptManual.ok, true);
    assert.equal(
      bg.sentTabMessages.filter((m) => m.tabId === 501 && m.message?.type === "h2w_wake").length,
      1,
    );
  },
);

test(
  "user can register Gemini tab after enabling experimental site that started disabled | Given Gemini wake.js loaded while experimentalGeminiEnabled is false | When enabled later via storage change or broadcast | Then startup registration runs once and h2w_get_convkey returns the registered session",
  { timeout: 10000 },
  async () => {
    for (const mode of ["storage", "broadcast"]) {
      const wake = createWakeContentHarness({
        site: "gemini",
        initialEnabled: false,
      });
      await flushMicrotasks(12);

      assert.equal(wake.sendBgCalls.filter((m) => m.type === "h2w_hello").length, 0);
      assert.equal(wake.sendBgCalls.filter((m) => m.type === "h2w_register").length, 0);
      const disabledInfo = await wake.dispatchContentMessage({ type: "h2w_get_convkey" });
      assert.equal(disabledInfo.browserSessionRef ?? null, null);
      assert.notEqual(disabledInfo.error, "no-listener");

      if (mode === "storage") {
        await wake.setExperimentalEnabled(true, { viaStorage: true, viaBroadcast: false });
        // Duplicate enable must not re-run startup hello/register.
        await wake.setExperimentalEnabled(true, { viaStorage: true, viaBroadcast: true });
      } else {
        await wake.setExperimentalEnabled(true, { viaStorage: false, viaBroadcast: true });
        await wake.setExperimentalEnabled(true, { viaStorage: true, viaBroadcast: true });
      }
      await flushMicrotasks(12);

      assert.equal(wake.sendBgCalls.filter((m) => m.type === "h2w_hello").length, 1);
      assert.equal(wake.sendBgCalls.filter((m) => m.type === "h2w_register").length, 1);
      const enabledInfo = await wake.dispatchContentMessage({ type: "h2w_get_convkey" });
      assert.equal(enabledInfo.browserSessionRef, "br_sess_1");
      assert.equal(enabledInfo.browserGeneration, 1);
    }
  },
);

test(
  "user can activate Z.ai JSON bridge after enabling experimental site that started disabled | Given Z.ai json-bridge.js loaded while experimentalZAiEnabled is false | When enabled later via storage change or broadcast | Then the bridge initializes once and submits tasks",
  { timeout: 10000 },
  async () => {
    for (const mode of ["storage", "broadcast"]) {
      const jb = createContentBridgeAndBaseHarness({
        site: "z.ai",
        initialEnabled: false,
      });
      await jb.ready;
      await flushMicrotasks(8);

      assert.equal(jb.context.__H2W_JSON_BRIDGE__, null);
      assert.equal(jb.sendBgCalls.filter((m) => m.type === "h2w_json_bridge_catalog").length, 0);

      if (mode === "storage") {
        await jb.setExperimentalEnabled(true, { viaStorage: true, viaBroadcast: false });
        await jb.setExperimentalEnabled(true, { viaStorage: true, viaBroadcast: true });
      } else {
        await jb.setExperimentalEnabled(true, { viaStorage: false, viaBroadcast: true });
        await jb.setExperimentalEnabled(true, { viaStorage: true, viaBroadcast: true });
      }
      await flushMicrotasks(12);

      assert.ok(jb.context.__H2W_JSON_BRIDGE__, "bridge must be attached after enable");
      assert.equal(jb.context.__H2W_JSON_BRIDGE__.enabled, true);
      assert.equal(jb.sendBgCalls.filter((m) => m.type === "h2w_json_bridge_catalog").length, 1);

      const submitPromise = jb.context.__H2W_JSON_BRIDGE__.submitTask("check status");
      await flushMicrotasks(8);
      await jb.timers.advanceBy(1200);
      const submitRes = await submitPromise;
      assert.equal(submitRes.ok, true);
      assert.ok(jb.formSubmitCalls.length >= 1 || jb.dispatchedEvents.length >= 2);
    }
  },
);

test(
  "user never gets a cancelled in-flight send replayed after re-enable while a fresh send succeeds | Given DeepSeek wake.js and json-bridge.js with in-flight sends cancelled by hot-disable | When re-enabled before delays finish and a fresh send runs afterwards | Then only the fresh send dispatches Enter",
  { timeout: 10000 },
  async () => {
    // 1. wake.js textarea h2w_wake paused in 420ms pre-submit wait
    const wake = createWakeContentHarness({
      site: "deepseek",
      initialEnabled: true,
      automationStateEnabled: true,
    });
    await flushMicrotasks(12);

    const cancelledWake = wake.dispatchContentMessage({
      type: "h2w_wake",
      data: { template: "stale wake prompt", manual: true },
    });
    await flushMicrotasks(12);
    assert.equal(wake.fillInputCalls.length, 1);

    await wake.timers.advanceBy(100);
    await wake.setExperimentalEnabled(false);
    await wake.setExperimentalEnabled(true);
    await wake.timers.advanceBy(10000);
    const cancelledRes = await cancelledWake;
    assert.equal(cancelledRes.ok, false);
    assert.equal(wake.enterEvents.length, 0);

    // Fresh post-reenable wake on a clean composer succeeds
    wake.inputEl.value = "";
    const freshWake = wake.dispatchContentMessage({
      type: "h2w_wake",
      data: { template: "fresh wake prompt", manual: true },
    });
    await flushMicrotasks(12);
    await wake.timers.advanceBy(2000);
    const freshRes = await freshWake;
    assert.equal(freshRes.ok, true);
    assert.ok(wake.enterEvents.length >= 2);
    assert.equal(wake.enterEvents[0].valueAtSend, "fresh wake prompt");

    // 2. json-bridge.js sendRaw paused in 420ms delay, cancelled by disable, stays dead after re-enable; fresh submit works
    const jb = createContentBridgeAndBaseHarness({
      site: "deepseek",
      initialEnabled: true,
    });
    await jb.ready;
    await flushMicrotasks(8);

    const staleRaw = jb.context.__H2W_JSON_BRIDGE__.sendRaw("stale raw");
    await flushMicrotasks(4);
    await jb.timers.advanceBy(100);
    await jb.setExperimentalEnabled(false);
    await jb.setExperimentalEnabled(true);
    await jb.timers.advanceBy(1000);
    assert.equal(await staleRaw, false);
    assert.equal(jb.dispatchedEvents.length, 0);

    jb.textarea.value = "";
    const freshSubmit = jb.context.__H2W_JSON_BRIDGE__.submitTask("fresh bridge task");
    await flushMicrotasks(8);
    await jb.timers.advanceBy(1200);
    const freshSubmitRes = await freshSubmit;
    assert.equal(freshSubmitRes.ok, true);
    assert.ok(jb.dispatchedEvents.length >= 2);
  },
);

test(
  "user gets one fresh registration and no stale delayed Enter after re-enable following interrupted startup | Given DeepSeek and Gemini wake.js paused inside startup refreshAutomationState or deferred startup awaits with a delayed Enter in flight | When hot-disabled and re-enabled before startup finishes | Then exactly one h2w_register follows re-enable, duplicate enables do not re-register, and the cancelled delayed Enter never fires",
  { timeout: 10000 },
  async () => {
    // 1. Startup IIFE paused inside refreshAutomationState with a cancelled h2w_wake 420ms delayed Enter.
    const startupRefreshDeferred = createDeferred();
    const wake = createWakeContentHarness({
      site: "deepseek",
      initialEnabled: true,
      automationStateEnabled: true,
      automationStateDeferreds: [startupRefreshDeferred],
    });
    await flushMicrotasks(12);
    assert.equal(wake.sendBgCalls.filter((m) => m.type === "h2w_register").length, 0);

    const cancelledWake = wake.dispatchContentMessage({
      type: "h2w_wake",
      data: { template: "stale delayed enter", manual: true },
    });
    await flushMicrotasks(12);
    assert.equal(wake.fillInputCalls.length, 1);

    await wake.timers.advanceBy(100);
    await wake.setExperimentalEnabled(false);
    await wake.setExperimentalEnabled(true);
    await flushMicrotasks(16);

    assert.equal(
      wake.sendBgCalls.filter((m) => m.type === "h2w_register").length,
      1,
      "re-enabling after interrupted startup IIFE must send one fresh h2w_register",
    );

    startupRefreshDeferred.resolve({ ok: true, enabled: true, runtime_available: true, labels: {} });
    await flushMicrotasks(16);
    // Duplicate enable must not restart an already-current registration.
    await wake.setExperimentalEnabled(true);
    await flushMicrotasks(12);

    await wake.timers.advanceBy(5000);
    await flushMicrotasks(12);

    const cancelledRes = await cancelledWake;
    assert.equal(cancelledRes.ok, false);
    assert.equal(wake.enterEvents.length, 0);
    assert.equal(wake.sendBgCalls.filter((m) => m.type === "h2w_register").length, 1);
    const convInfo = await wake.dispatchContentMessage({ type: "h2w_get_convkey" });
    assert.equal(convInfo.browserSessionRef, "br_sess_1");

    // 2. runDeferredExperimentalWakeStartup paused inside refreshAutomationState with cancelled BaseAdapter.send() delayed Enter.
    const deferredRefresh2 = createDeferred();
    const wake2 = createWakeContentHarness({
      site: "deepseek",
      initialEnabled: false,
      automationStateDeferreds: [deferredRefresh2],
    });
    await flushMicrotasks(12);
    assert.equal(wake2.sendBgCalls.filter((m) => m.type === "h2w_register").length, 0);

    await wake2.setExperimentalEnabled(true);
    assert.equal(wake2.sendBgCalls.filter((m) => m.type === "h2w_register").length, 0);

    wake2.context.__H2W_ADAPTER__.send("stale base enter");
    await wake2.timers.advanceBy(50);
    await wake2.setExperimentalEnabled(false);
    await wake2.setExperimentalEnabled(true);
    await flushMicrotasks(16);

    assert.equal(
      wake2.sendBgCalls.filter((m) => m.type === "h2w_register").length,
      1,
      "re-enabling after interrupted deferred startup must send one fresh h2w_register",
    );

    deferredRefresh2.resolve({ ok: true, enabled: false, runtime_available: true, labels: {} });
    await wake2.setExperimentalEnabled(true);
    await wake2.timers.advanceBy(5000);
    await flushMicrotasks(12);

    assert.equal(wake2.sendBgCalls.filter((m) => m.type === "h2w_register").length, 1);
    assert.equal(wake2.enterEvents.length, 0);
    const convInfo2 = await wake2.dispatchContentMessage({ type: "h2w_get_convkey" });
    assert.equal(convInfo2.browserSessionRef, "br_sess_1");

    // 3. runDeferredExperimentalWakeStartup cancelled mid-registerCurrentConversation re-registers once on re-enable.
    const staleRegDeferred = createDeferred();
    const wake3 = createWakeContentHarness({
      site: "gemini",
      initialEnabled: false,
      registerDeferreds: [staleRegDeferred],
    });
    await flushMicrotasks(12);
    await wake3.setExperimentalEnabled(true);
    await flushMicrotasks(24);
    assert.equal(wake3.sendBgCalls.filter((m) => m.type === "h2w_register").length, 1);

    await wake3.setExperimentalEnabled(false);
    await wake3.setExperimentalEnabled(true);
    await flushMicrotasks(24);
    assert.equal(wake3.sendBgCalls.filter((m) => m.type === "h2w_register").length, 2);

    staleRegDeferred.resolve({ ok: false, error: "experimental-site-disabled" });
    await wake3.setExperimentalEnabled(true);
    await flushMicrotasks(12);

    assert.equal(wake3.sendBgCalls.filter((m) => m.type === "h2w_register").length, 2);
    const convInfo3 = await wake3.dispatchContentMessage({ type: "h2w_get_convkey" });
    assert.equal(convInfo3.browserSessionRef, "br_sess_1");
  },
);
