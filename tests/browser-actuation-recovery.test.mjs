import assert from "node:assert/strict";
import { createHash, webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import { chatGptConversationInfo } from "../extension/continuity-core.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const backgroundSource = readFileSync(path.join(__dirname, "..", "extension", "background.js"), "utf8");
const wakeSource = readFileSync(path.join(__dirname, "..", "extension", "content", "wake.js"), "utf8");
const chatGptAdapterSource = readFileSync(path.join(__dirname, "..", "extension", "content", "injector", "chatgpt.js"), "utf8");

function backgroundConstantNumber(name) {
  const match = backgroundSource.match(new RegExp(`const\\s+${name}\\s*=\\s*(\\d[\\d_]*)\\s*;`));
  assert.ok(match, `${name} must remain declared in extension/background.js`);
  return Number(match[1].replaceAll("_", ""));
}

// Read a frozen object/array declaration straight out of background.js so the
// sliced create branch and this harness can never drift from production.
function backgroundConstSource(name, reader) {
  const start = backgroundSource.indexOf(`const ${name} = `);
  assert.ok(start >= 0, `${name} must remain declared in extension/background.js`);
  const end = backgroundSource.indexOf("\nconst ", start + 1);
  const declaration = backgroundSource.slice(start, end === -1 ? undefined : end).trim();
  return new Function(`${declaration}\nreturn ${reader};`)();
}

const BROWSER_CREATE_CONTENT_TIMEOUT_MS = backgroundConstantNumber("BROWSER_CREATE_CONTENT_TIMEOUT_MS");
const BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS = backgroundConstantNumber("BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS");
const BROWSER_IDENTITY_SHAPE_CODES = backgroundConstSource("BROWSER_IDENTITY_SHAPE_CODES", "BROWSER_IDENTITY_SHAPE_CODES");
const BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS = backgroundConstSource(
  "BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS",
  "BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS",
);
// The late-content-script scenario uses a ready delay that must stay inside the
// production handshake window; the assertions below pin both bounds.
const LATE_CONTENT_SCRIPT_READY_MS = 12_000;

// Safety invariants kept out of the behavioural harnesses on purpose: these two
// boundaries are the ones a refactor is most likely to drop silently.

test("user returns ChatGPT browser actuation to Chat mode | Given Work mode is active | When browser actuation runs | Then the provider adapter switches to Chat mode and fails closed on timeout", () => {
  assert.match(chatGptAdapterSource, /chatModeGuard:\s*true/);
  assert.match(chatGptAdapterSource, /async prepareBrowserActuation\(\)/);
  assert.match(chatGptAdapterSource, /button\[role="radio"\]/);
  assert.match(chatGptAdapterSource, /getBoundingClientRect\(\)/);
  assert.match(chatGptAdapterSource, /rect\.width > 0/);
  assert.match(chatGptAdapterSource, /rect\.height > 0/);
  assert.match(chatGptAdapterSource, /work\.getAttribute\("aria-checked"\) !== "true"/);
  assert.match(chatGptAdapterSource, /chat\.click\(\)/);
  assert.match(chatGptAdapterSource, /chat\.getAttribute\("aria-checked"\) === "true"/);
  assert.match(chatGptAdapterSource, /work\.getAttribute\("aria-checked"\) === "false"/);
  assert.match(chatGptAdapterSource, /chat_mode_switch_timeout/);
  assert.match(wakeSource, /adapterSupports\("chatModeGuard"\)/);
  assert.match(wakeSource, /await ADAPTER\.prepareBrowserActuation\(\)/);
  assert.doesNotMatch(wakeSource, /function visibleChatGptModeRadio|function ensureChatGptChatMode/);
});

test("user gets the session.open capability projection | Given the provider capability snapshot | When the extension forwards an existing-view open | Then attachment_count stays capped at 0 and unknown reasoning evidence stays unknown", () => {
  assert.match(backgroundSource, /const capabilities = browserProviderCapabilities\(provider\)/);
  assert.match(backgroundSource, /capabilities,\s*observed_at:/);
  assert.match(backgroundSource, /input_modalities:\s*\["text"\]/);
  assert.match(backgroundSource, /attachment_count:\s*\{\s*status:\s*"known",\s*max:\s*0/);
  assert.match(backgroundSource, /provider_message_chars:\s*\{\s*status:\s*"unknown"/);
  assert.match(backgroundSource, /provider_model_reasoning_combinations:\s*\{\s*status:\s*"unknown"/);
  assert.match(backgroundSource, /"session\.open"/);
  assert.match(backgroundSource, /"session\.title_projection"/);
  assert.match(chatGptAdapterSource, /titleProjection:\s*true/);
  assert.match(wakeSource, /herdr_mcp\.browser_session\.open/);
});

test("user scrolls a browser page | Given a typed Rust actuation payload | When the extension bridge forwards it | Then direction and amount reach the normal Page Assist action path", () => {
  const start = backgroundSource.indexOf('  if (operation === "herdr_mcp.browser_page.action") {');
  const end = backgroundSource.indexOf('  if (operation === "herdr_mcp.browser_page.lifecycle") {', start);
  assert.ok(start > 0 && end > start);
  const bridge = backgroundSource.slice(start, end);
  assert.match(bridge, /pageRef:\s*params\.page_ref/);
  assert.match(bridge, /action:\s*params\.action/);
  assert.match(bridge, /generation:\s*params\.generation/);
  assert.match(bridge, /direction:\s*params\.direction/);
  assert.match(bridge, /amount:\s*params\.amount/);
});

test("user pages past the observed ref cap | Given a typed Rust actuation payload | When the extension bridge forwards observe paging | Then the read-only offset reaches both the native actuation and Page Assist paths", () => {
  const start = backgroundSource.indexOf('  if (operation === "herdr_mcp.browser_page.action") {');
  const end = backgroundSource.indexOf('  if (operation === "herdr_mcp.browser_page.lifecycle") {', start);
  assert.ok(start > 0 && end > start);
  const bridge = backgroundSource.slice(start, end);
});

const browserPageLifecycleStart = backgroundSource.indexOf("function validBrowserPageRef(");
const browserPageLifecycleEnd = backgroundSource.indexOf("\nasync function performPageAssistRequest", browserPageLifecycleStart);
assert.ok(browserPageLifecycleStart >= 0 && browserPageLifecycleEnd > browserPageLifecycleStart,
  "BrowserPage lifecycle helpers must remain extractable");
const browserPageLifecycleSource = backgroundSource.slice(browserPageLifecycleStart, browserPageLifecycleEnd);

function browserPageLifecycleHarness({
  sessionStorage = {},
  tabs = new Map(),
  contentResponder = null,
  permissionAllowed = true,
  screenshotResponder = null,
  artifactResponder = null,
  fetchResponder = null,
  scriptResponder = null,
  hoverResponder = null,
  historyResponder = null,
  navigationResponder = null,
  deferredCreate = false,
  windowFocused = true,
  documentFocused = true,
  documentVisibilityState = "visible",
} = {}) {
  let nextTabId = Math.max(100, ...tabs.keys(), 0) + 1;
  async function stepHistory(kind, tabId, delta) {
    const tab = tabs.get(tabId);
    if (!tab) throw new Error("tab missing");
    if (!Array.isArray(tab.history)) tab.history = [tab.url];
    if (!Number.isInteger(tab.historyIndex)) tab.historyIndex = tab.history.length - 1;
    const nextIndex = tab.historyIndex + delta;
    if (nextIndex < 0 || nextIndex >= tab.history.length) {
      throw new Error("Cannot find a next page in history.");
    }
    tab.historyIndex = nextIndex;
    tab.url = tab.history[nextIndex];
    tab.status = "loading";
    for (const listener of updatedListeners) listener(tabId, { status: "loading" });
    if (navigationResponder) await navigationResponder(kind, tabId, {}, tab);
    tab.pendingUrl = null;
    tab.status = "complete";
    for (const listener of updatedListeners) listener(tabId, { url: tab.url, status: "complete" });
    return { ...tab };
  }
  const activatedListeners = new Set();
  const focusListeners = new Set();
  const updatedListeners = new Set();
  const storageArea = {
    async get(key) { return { [key]: structuredClone(sessionStorage[key] || []) }; },
    async set(value) { Object.assign(sessionStorage, structuredClone(value)); },
  };
  let navigationHistorySnapshot = null;
  const debuggerResponder = historyResponder || hoverResponder;
  const debuggerApi = debuggerResponder ? {
    attach: (target, version) => debuggerResponder("attach", target, version),
    async sendCommand(target, method, params) {
      if (historyResponder) {
        const custom = await historyResponder("command", target, { method, params });
        if (custom !== undefined) {
          if (method === "Page.getNavigationHistory" && Array.isArray(custom?.entries)) {
            navigationHistorySnapshot = custom.entries;
          }
          return custom;
        }
      }
      if (method === "Page.getNavigationHistory") {
        const tab = tabs.get(target?.tabId);
        if (!tab) throw new Error("tab missing");
        if (!Array.isArray(tab.history)) tab.history = [tab.url];
        if (!Number.isInteger(tab.historyIndex)) tab.historyIndex = tab.history.length - 1;
        const entries = tab.history.map((url, index) => ({
          id: 5000 + index, url, transitionType: "link", title: "",
        }));
        navigationHistorySnapshot = entries;
        return { currentIndex: tab.historyIndex, entries };
      }
      if (method === "Page.navigateToHistoryEntry") {
        const tab = tabs.get(target?.tabId);
        if (!tab) throw new Error("tab missing");
        const index = (navigationHistorySnapshot || [])
          .findIndex((entry) => entry.id === params?.entryId);
        if (index < 0 || tab.history?.[index] !== navigationHistorySnapshot[index].url) {
          throw new Error("history entry unavailable");
        }
        tab.historyIndex = index;
        tab.url = tab.history[index];
        tab.status = "loading";
        for (const listener of updatedListeners) listener(tab.id, { status: "loading" });
        tab.status = "complete";
        for (const listener of updatedListeners) listener(tab.id, { url: tab.url, status: "complete" });
        return {};
      }
      if (hoverResponder) {
        const custom = await hoverResponder("command", target, { method, params });
        if (custom !== undefined) return custom;
      }
      return {};
    },
    detach: (target) => debuggerResponder("detach", target),
  } : undefined;
  const chrome = {
    storage: { session: storageArea },
    debugger: debuggerApi,
    tabs: {
      async get(tabId) {
        const tab = tabs.get(tabId);
        if (!tab) throw new Error("tab missing");
        return { ...tab };
      },
      async query(query = {}) {
        return [...tabs.values()]
          .filter((tab) => query.windowId == null || tab.windowId === query.windowId)
          .filter((tab) => query.active !== true || tab.active === true)
          .map((tab) => ({ ...tab }));
      },
      async create(info) {
        const tab = {
          id: nextTabId++,
          windowId: 1,
          url: deferredCreate ? null : info.url,
          pendingUrl: deferredCreate ? info.url : null,
          status: deferredCreate ? "loading" : "complete",
          active: info.active === true,
          history: [info.url],
          historyIndex: 0,
        };
        tabs.set(tab.id, tab);
        return { ...tab };
      },
      async update(tabId, info = {}) {
        const tab = tabs.get(tabId);
        if (!tab) throw new Error("tab missing");
        if (info.active === true) {
          for (const candidate of tabs.values()) {
            if (candidate.windowId === tab.windowId) candidate.active = candidate.id === tabId;
          }
          for (const listener of activatedListeners) {
            listener({ tabId, windowId: tab.windowId });
          }
        }
        if (typeof info.url === "string") {
          tab.status = "loading";
          for (const listener of updatedListeners) listener(tabId, { status: "loading" });
          let destination = info.url;
          if (navigationResponder) {
            const outcome = await navigationResponder("update", tabId, { url: info.url }, tab);
            if (outcome && typeof outcome === "object" && typeof outcome.url === "string") {
              destination = outcome.url;
            }
          }
          tab.url = destination;
          tab.pendingUrl = null;
          if (!Array.isArray(tab.history)) tab.history = [tab.url];
          if (!Number.isInteger(tab.historyIndex)) tab.historyIndex = tab.history.length - 1;
          tab.history = tab.history.slice(0, tab.historyIndex + 1);
          tab.history.push(destination);
          tab.historyIndex = tab.history.length - 1;
          tab.status = "complete";
          for (const listener of updatedListeners) listener(tabId, { url: destination, status: "complete" });
          return { ...tab };
        }
        Object.assign(tab, info);
        return { ...tab };
      },
      async reload(tabId) {
        const tab = tabs.get(tabId);
        if (!tab) throw new Error("tab missing");
        tab.status = "loading";
        for (const listener of updatedListeners) listener(tabId, { status: "loading" });
        if (navigationResponder) await navigationResponder("reload", tabId, {}, tab);
        tab.pendingUrl = null;
        tab.status = "complete";
        for (const listener of updatedListeners) listener(tabId, { url: tab.url, status: "complete" });
      },
      async goBack(tabId) {
        return stepHistory("back", tabId, -1);
      },
      async goForward(tabId) {
        return stepHistory("forward", tabId, 1);
      },
      async remove(tabId) {
        if (!tabs.delete(tabId)) throw new Error("tab missing");
      },
      async sendMessage(tabId, payload) {
        if (!contentResponder) throw new Error("Receiving end does not exist");
        return contentResponder(tabId, payload);
      },
      async captureVisibleTab(windowId, options) {
        if (!screenshotResponder) throw new Error("capture unavailable");
        return screenshotResponder(windowId, options, {
          activate(tabId) {
            for (const tab of tabs.values()) {
              if (tab.windowId === windowId) tab.active = tab.id === tabId;
            }
            for (const listener of activatedListeners) {
              listener({ tabId, windowId });
            }
          },
        });
      },
      onUpdated: {
        addListener(listener) { updatedListeners.add(listener); },
        removeListener(listener) { updatedListeners.delete(listener); },
      },
      onActivated: {
        addListener(listener) { activatedListeners.add(listener); },
        removeListener(listener) { activatedListeners.delete(listener); },
      },
    },
    windows: {
      async get(windowId) {
        const anyTab = [...tabs.values()].some((tab) => tab.windowId === windowId);
        if (!anyTab) throw new Error("window missing");
        return { id: windowId, focused: windowFocused };
      },
      async update(windowId, info = {}) {
        const anyTab = [...tabs.values()].some((tab) => tab.windowId === windowId);
        if (!anyTab) throw new Error("window missing");
        if (info.focused === true) {
          for (const listener of focusListeners) listener(windowId);
        }
        return { id: windowId, focused: info.focused === true || windowFocused };
      },
      onFocusChanged: {
        addListener(listener) { focusListeners.add(listener); },
        removeListener(listener) { focusListeners.delete(listener); },
      },
    },
    scripting: {
      async executeScript(details) {
        if (scriptResponder) return scriptResponder(details);
        if (typeof details?.func !== "function") return undefined;
        const tab = tabs.get(details.target?.tabId);
        return [{
          result: {
            hasFocus: documentFocused,
            visibilityState: documentVisibilityState,
            href: tab?.url,
            origin: tab?.url ? new URL(tab.url).origin : undefined,
            timeOrigin: tab?.documentTimeOrigin || 123456,
          },
        }];
      },
    },
  };
  const code = [
    "const crypto = ctx.crypto;",
    "const chrome = ctx.chrome;",
    "const URL = ctx.URL;",
    "const Date = ctx.Date;",
    "const BROWSER_PAGE_SESSION_STORAGE_KEY = 'herdrBrowserPagesV1';",
    "const BROWSER_PAGE_MAX_RECORDS = 128;",
    "const browserPagesByRef = new Map();",
    "let browserPagesLoaded = false;",
    "let browserPagesLoadPromise = null;",
    "let browserEndpoint = null;",
    "const configReady = Promise.resolve();",
    "const originToMatchPattern = (origin) => origin + '/*';",
    "const hasHostPermission = async () => ctx.permissionAllowed;",
    "const getBrowserObservationGeneration = async () => 17;",
    "const waitForTabComplete = async (tabId) => ctx.waitForTabComplete(tabId);",
    "const registerLocalBrowserEndpoint = async () => ({ endpoint_ref: 'bep_test' });",
    "const browserEndpointView = (endpoint) => endpoint;",
    "const fetch = (...args) => ctx.fetch(...args);",
    "const captureImageArtifactNative = async (artifact) => ctx.captureImageArtifactNative(artifact);",
    browserPageLifecycleSource,
    "return { performBrowserPageLifecycleRequest, performBrowserPageActionRequest, performDoubaoImageGenerateRequest, performDoubaoImageStatusRequest, browserPagesByRef };",
  ].join("\n");
  const api = new Function("ctx", code)({
    crypto: webcrypto,
    chrome,
    URL,
    Date,
    permissionAllowed,
    waitForTabComplete: async (tabId) => {
      const tab = tabs.get(tabId);
      if (!tab) return null;
      if (tab.pendingUrl) {
        tab.url = tab.pendingUrl;
        tab.pendingUrl = null;
        tab.status = "complete";
      }
      return { ...tab };
    },
    captureImageArtifactNative: async (artifact) => {
      if (!artifactResponder) throw new Error("artifact capture unavailable");
      return artifactResponder(artifact);
    },
    fetch: async (...args) => {
      if (!fetchResponder) throw new Error("fetch unavailable");
      return fetchResponder(...args);
    },
  });
  return {
    ...api, sessionStorage, tabs,
    emitTabUpdated(id, changeInfo) {
      for (const listener of updatedListeners) listener(id, changeInfo);
    },
  };
}

test("user opens a loading generic page | Given Chrome returns only pendingUrl from tabs.create | When BrowserPage waits for navigation completion | Then the owned page is bound to the live URL and retained", async () => {
  const sessionStorage = {};
  const tabs = new Map();
  const h = browserPageLifecycleHarness({ sessionStorage, tabs, deferredCreate: true });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "open-pending-url-1",
  });
  assert.equal(opened.ok, true);
  assert.equal(opened.ownership, "owned");
  assert.equal(opened.canonical_url, "https://example.com/app");
  assert.equal(tabs.size, 1);
  assert.equal([...tabs.values()][0].url, "https://example.com/app");
  assert.equal(sessionStorage.herdrBrowserPagesV1.length, 1);
});

test("user observes the next page of a long page | Given a claimed page and a bounded paging request | When observe passes the read-only offset | Then the Page Assist payload carries the cursor and next_element_offset reaches the caller", async () => {
  const tabs = new Map([
    [121, { id: 121, url: "https://example.com/long", status: "complete", active: true }],
  ]);
  let forwarded = null;
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      forwarded = payload;
      return {
        ok: true,
        generation: "pa_gen_page_2",
        element_offset: 128,
        next_element_offset: 256,
        elements: [{ text: "Action 128" }],
      };
    },
  });
  const page = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/long",
    idempotencyKey: "claim-observe-paging-1",
  });
  assert.equal(page.ok, true);
  const result = await h.performBrowserPageActionRequest({
    action: "observe",
    pageRef: page.page_ref,
    elementOffset: 128,
  });
  assert.equal(result.ok, true);
  assert.equal(forwarded.action, "observe");
  assert.equal(forwarded.elementOffset, 128);
  assert.ok(!Object.hasOwn(forwarded, "elementLimit"), "the 128-ref page size stays fixed");
  assert.equal(result.element_offset, 128);
  assert.equal(result.next_element_offset, 256);
  assert.ok(!Object.hasOwn(result, "delivery_state"), "paged observe stays read-only");
});

test("user finalizes one owned generic page | Given open is retried across a service-worker restart | When the same idempotency key and then page_ref are used | Then one tab is reused and the exact owned tab is closed", async () => {
  const sessionStorage = {};
  const tabs = new Map();
  const first = browserPageLifecycleHarness({ sessionStorage, tabs });
  const opened = await first.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "open-owned-1",
  });
  assert.equal(opened.ok, true);
  assert.equal(opened.ownership, "owned");
  assert.equal(opened.reused, false);
  assert.match(opened.page_ref, /^bp_[0-9a-f]{64}$/);
  assert.equal(tabs.size, 1);
  assert.equal([...tabs.values()][0].active, false);
  assert.equal(sessionStorage.herdrBrowserPagesV1.length, 1);

  const restarted = browserPageLifecycleHarness({ sessionStorage, tabs });
  const replayed = await restarted.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "open-owned-1",
  });
  assert.equal(replayed.ok, true);
  assert.equal(replayed.reused, true);
  assert.equal(replayed.page_ref, opened.page_ref);
  assert.equal(tabs.size, 1);

  const finalized = await restarted.performBrowserPageLifecycleRequest({
    action: "finalize",
    pageRef: opened.page_ref,
    idempotencyKey: "finalize-owned-1",
  });
  assert.equal(finalized.ok, true);
  assert.equal(finalized.finalized, true);
  assert.equal(finalized.tab_closed, true);
  assert.equal(finalized.tab_cleanup_verified, true);
  assert.equal(tabs.size, 0);
  assert.deepEqual(sessionStorage.herdrBrowserPagesV1, []);

  const capacityStorage = {};
  const capacityTabs = new Map();
  const capacity = browserPageLifecycleHarness({
    sessionStorage: capacityStorage,
    tabs: capacityTabs,
  });
  for (let index = 0; index < 128; index += 1) {
    const result = await capacity.performBrowserPageLifecycleRequest({
      action: "open",
      targetOrigin: "https://example.com",
      url: `https://example.com/page-${index}`,
      idempotencyKey: `open-capacity-${index}`,
    });
    assert.equal(result.ok, true);
  }
  const overCapacity = await capacity.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/page-over-capacity",
    idempotencyKey: "open-capacity-overflow",
  });
  assert.equal(overCapacity.ok, false);
  assert.equal(overCapacity.error, "browser_page_storage_unavailable");
  assert.equal(overCapacity.tab_cleanup_verified, true);
  assert.equal(capacityTabs.size, 128);
  assert.equal(capacityStorage.herdrBrowserPagesV1.length, 128);
  assert.ok(capacityStorage.herdrBrowserPagesV1.every((record) => record.ownership === "owned"));
});

test("user opens a page that exceeds the 15s load completion fence | Given waitForTabComplete returns a still-loading tab | When BrowserPage open runs | Then it reports browser_page_load_timeout instead of browser_page_storage_unavailable and cleans up the tab (#883)", async () => {
  const sessionStorage = {};
  const tabs = new Map();
  const h = browserPageLifecycleHarness({ sessionStorage, tabs, deferredCreate: true });
  const origCreate = tabs.set.bind(tabs);
  tabs.set = (id, tab) => origCreate(id, { ...tab, pendingUrl: null, url: "https://example.com/slow", status: "loading" });
  const timedOut = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/slow",
    idempotencyKey: "open-load-timeout-883",
  });
  assert.equal(timedOut.ok, false);
  assert.equal(timedOut.error, "browser_page_load_timeout");
  assert.equal(timedOut.reason, "tab_load_fence_timeout");
  assert.equal(timedOut.tab_opened, true);
  assert.equal(timedOut.tab_closed, true);
  assert.equal(timedOut.tab_cleanup_verified, true);
  assert.equal(tabs.size, 0);
});

test("user finalizes an owned page whose tab is already gone | Given another tab still shows the same URL | When finalize runs | Then cleanup is not reported verified and the remaining tab is counted", async () => {
  const sessionStorage = {};
  const tabs = new Map();
  const harness = browserPageLifecycleHarness({ sessionStorage, tabs });
  const opened = await harness.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "open-owned-dup",
  });
  assert.equal(opened.ok, true);
  const [ownedId] = [...tabs.keys()];
  tabs.delete(ownedId);
  tabs.set(900, { id: 900, url: "https://example.com/app", status: "complete", windowId: 1, active: false });
  const finalized = await harness.performBrowserPageLifecycleRequest({
    action: "finalize",
    pageRef: opened.page_ref,
    idempotencyKey: "finalize-owned-dup",
  });
  assert.equal(finalized.finalized, true);
  assert.equal(finalized.already_closed, true);
  assert.equal(finalized.tab_cleanup_verified, false);
  assert.equal(finalized.same_url_tabs_open, 1);
  assert.equal(tabs.has(900), true);
});

test("user can clean up an owned search page | Given a form navigates to a new URL | When the old ref becomes stale | Then mutations remain fenced and finalize closes exactly that task-owned tab", async () => {
  const sessionStorage = {};
  const tabs = new Map();
  const h = browserPageLifecycleHarness({ sessionStorage, tabs });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/search",
    idempotencyKey: "form-search-owned-1",
  });
  assert.equal(opened.ok, true);
  const tab = [...tabs.values()][0];
  tab.url = "https://example.com/results?q=sample";

  const stale = await h.performBrowserPageActionRequest({
    action: "observe",
    pageRef: opened.page_ref,
  });
  assert.equal(stale.ok, false);
  assert.equal(stale.error, "browser_page_stale");
  assert.equal(sessionStorage.herdrBrowserPagesV1[0]?.stale, true);
  assert.equal(sessionStorage.herdrBrowserPagesV1[0]?.ownership, "owned");

  tab.url = "https://example.com/search";
  const restarted = browserPageLifecycleHarness({ sessionStorage, tabs });
  const revived = await restarted.performBrowserPageActionRequest({
    action: "observe",
    pageRef: opened.page_ref,
  });
  assert.equal(revived.error, "browser_page_stale");
  const replayed = await restarted.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/search",
    idempotencyKey: "form-search-owned-1",
  });
  assert.equal(replayed.error, "browser_page_operation_stale");
  assert.equal(tabs.size, 1);

  tab.url = "https://example.com/results?q=sample";
  const resultsPage = await restarted.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/results?q=sample",
    idempotencyKey: "form-search-results-claim-1",
  });
  assert.equal(resultsPage.ok, true);
  assert.equal(resultsPage.ownership, "claimed");
  assert.notEqual(resultsPage.page_ref, opened.page_ref);
  const releasedResults = await restarted.performBrowserPageLifecycleRequest({
    action: "release",
    pageRef: resultsPage.page_ref,
  });
  assert.equal(releasedResults.ok, true);
  assert.equal(releasedResults.tab_closed, false);
  assert.equal(tabs.size, 1);

  tab.url = "https://other.example/redirect";
  const outsideOrigin = await restarted.performBrowserPageActionRequest({
    action: "observe",
    pageRef: opened.page_ref,
  });
  assert.equal(outsideOrigin.error, "browser_page_origin_mismatch");
  const finalized = await restarted.performBrowserPageLifecycleRequest({
    action: "finalize",
    pageRef: opened.page_ref,
  });
  assert.equal(finalized.ok, true);
  assert.equal(finalized.tab_cleanup_verified, true);
  assert.equal(finalized.tab_closed, true);
  assert.equal(tabs.size, 0);
  assert.deepEqual(sessionStorage.herdrBrowserPagesV1, []);
});

test("user releases a claimed generic page | Given one exact user tab and another unrelated tab | When claim and release run | Then the user tab survives and ambiguous duplicate claims fail closed", async () => {
  const tabs = new Map([
    [41, { id: 41, url: "https://example.com/app", active: true }],
    [42, { id: 42, url: "https://example.com/other", active: false }],
  ]);
  const h = browserPageLifecycleHarness({ tabs });
  const claimed = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "claim-user-1",
  });
  assert.equal(claimed.ok, true);
  assert.equal(claimed.ownership, "claimed");
  assert.equal(tabs.has(41), true);

  const released = await h.performBrowserPageLifecycleRequest({
    action: "release",
    pageRef: claimed.page_ref,
    idempotencyKey: "release-user-1",
  });
  assert.equal(released.ok, true);
  assert.equal(released.released, true);
  assert.equal(released.tab_closed, false);
  assert.equal(tabs.has(41), true);

  tabs.set(43, { id: 43, url: "https://example.com/app", active: false });
  const ambiguous = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "claim-user-2",
  });
  assert.equal(ambiguous.ok, false);
  assert.equal(ambiguous.error, "target_tab_ambiguous");
  assert.equal(tabs.has(41), true);
  assert.equal(tabs.has(43), true);
});

const projectPageInfoStart = backgroundSource.indexOf("function browserProjectPageInfoFromSupportedUrl(");
const projectPageInfoEnd = backgroundSource.indexOf("\nfunction browserPageContextInfoFromSupportedUrl", projectPageInfoStart);
assert.ok(projectPageInfoStart >= 0 && projectPageInfoEnd > projectPageInfoStart, "provider project page helper must remain extractable");
const projectPageInfoSource = backgroundSource.slice(projectPageInfoStart, projectPageInfoEnd);
const browserProjectPageInfoFromSupportedUrl = new Function(
  `${projectPageInfoSource}; return browserProjectPageInfoFromSupportedUrl;`,
)();

const canonicalRecoveryStart = backgroundSource.indexOf("async function findBrowserSessionTargetByCanonicalIdentity(");
const recoveryStart = backgroundSource.indexOf("async function recoverBrowserSessionTarget(");
const recoveryEnd = backgroundSource.indexOf("\nasync function handleBrowserActuation", recoveryStart);
assert.ok(canonicalRecoveryStart >= 0 && recoveryStart > canonicalRecoveryStart, "canonical identity recovery helper must remain extractable");
assert.ok(recoveryStart >= 0 && recoveryEnd > recoveryStart, "recovery helper must remain extractable");
const canonicalRecoverySource = backgroundSource.slice(canonicalRecoveryStart, recoveryStart);
const recoverySource = backgroundSource.slice(recoveryStart, recoveryEnd);

const createAnchorStart = backgroundSource.indexOf("async function resolveBrowserCreateAnchorWindow(");
const createAnchorEnd = backgroundSource.indexOf("\nasync function handleBrowserActuation", createAnchorStart);
assert.ok(createAnchorStart >= 0 && createAnchorEnd > createAnchorStart, "create anchor helper must remain extractable");
const createAnchorSource = backgroundSource.slice(createAnchorStart, createAnchorEnd);

const archiveCleanupStart = backgroundSource.indexOf("function shouldCloseArchivedChatGptTab(");
const archiveCleanupEnd = backgroundSource.indexOf("\nasync function recoverBrowserSessionTarget", archiveCleanupStart);
assert.ok(archiveCleanupStart >= 0 && archiveCleanupEnd > archiveCleanupStart, "archive tab cleanup helpers must remain extractable");
const archiveCleanupSource = backgroundSource.slice(archiveCleanupStart, archiveCleanupEnd);

const projectIdentityStart = wakeSource.indexOf("async function currentAdapterProjectIdentity(convKey)");
const registrationStart = projectIdentityStart;
const registrationEnd = wakeSource.indexOf("\n  function startConversationRouteWatch()", registrationStart);
assert.ok(registrationStart >= 0 && registrationEnd > registrationStart, "registration helper must remain extractable");
const registrationSource = wakeSource.slice(registrationStart, registrationEnd);
const projectIdentityEnd = wakeSource.indexOf(
  "\n  const registrationInFlight = new Map();",
  projectIdentityStart,
);
assert.ok(projectIdentityStart >= 0 && projectIdentityEnd > projectIdentityStart, "provider project identity helper must remain extractable");
const projectIdentitySource = wakeSource.slice(projectIdentityStart, projectIdentityEnd);

function projectIdentityDelegationHarness(project) {
  const calls = [];
  const convKey = "https://claude.ai/chat/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
  const ADAPTER = {
    resolveProjectIdentity: async (value) => {
      calls.push(value);
      return project;
    },
  };
  const observe = new Function(
    "ADAPTER",
    `${projectIdentitySource}; return currentAdapterProjectIdentity;`,
  )(ADAPTER);
  return { observe, convKey, calls };
}

function canonicalIdentityRecoveryHarness(tabRecords, scopeRecords = new Map()) {
  const queryArgs = [];
  const chrome = {
    tabs: {
      async query(args) {
        queryArgs.push(args);
        return tabRecords.map(({ id, url, status = "complete" }) => ({ id, url, status }));
      },
    },
  };
  const hostPermissionPatternForUrl = (rawUrl) => new URL(rawUrl).origin + "/*";
  const browserTabScopes = scopeRecords;
  const browserConversationInfo = (provider, rawUrl) => provider === "chatgpt"
    ? chatGptConversationInfo(rawUrl)
    : null;
  const find = new Function(
    "chrome",
    "hostPermissionPatternForUrl",
    "browserConversationInfo",
    "browserTabScopes",
    `${canonicalRecoverySource}; return findBrowserSessionTargetByCanonicalIdentity;`,
  )(chrome, hostPermissionPatternForUrl, browserConversationInfo, browserTabScopes);
  return { find, queryArgs };
}

function claudeCanonicalIdentityRecoveryHarness(tabRecords) {
  const queryArgs = [];
  const chrome = {
    tabs: {
      async query(args) {
        queryArgs.push(args);
        return tabRecords.map(({ id, url, status = "complete" }) => ({ id, url, status }));
      },
    },
  };
  const hostPermissionPatternForUrl = (rawUrl) => new URL(rawUrl).origin + "/*";
  const browserTabScopes = new Map(tabRecords
    .filter((record) => record.scope)
    .map((record) => [record.id, record.scope]));
  const browserConversationInfo = (provider, rawUrl) => {
    if (provider !== "claude") return null;
    const match = String(rawUrl || "").match(
      /^https:\/\/claude\.ai\/chat\/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\/?$/i,
    );
    if (!match) return null;
    const conversationId = match[1].toLowerCase();
    return {
      site: "claude",
      conversation_id: conversationId,
      project_id: null,
      convKey: `https://claude.ai/chat/${conversationId}`,
    };
  };
  const find = new Function(
    "chrome",
    "hostPermissionPatternForUrl",
    "browserConversationInfo",
    "browserTabScopes",
    `${canonicalRecoverySource}; return findBrowserSessionTargetByCanonicalIdentity;`,
  )(chrome, hostPermissionPatternForUrl, browserConversationInfo, browserTabScopes);
  return { find, queryArgs };
}

function grokCanonicalIdentityRecoveryHarness(tabRecords) {
  const queryArgs = [];
  const chrome = {
    tabs: {
      async query(args) {
        queryArgs.push(args);
        return tabRecords.map(({ id, url, status = "complete" }) => ({ id, url, status }));
      },
    },
  };
  const hostPermissionPatternForUrl = (rawUrl) => new URL(rawUrl).origin + "/*";
  const browserTabScopes = new Map();
  const browserConversationInfo = (provider, rawUrl) => {
    if (provider !== "grok") return null;
    const url = new URL(String(rawUrl || ""));
    const match = url.pathname.match(/^\/c\/([0-9a-f-]{36})\/?$/i);
    if (!match) return null;
    const conversationId = match[1].toLowerCase();
    return {
      site: "grok",
      conversation_id: conversationId,
      project_id: null,
      convKey: url.origin + "/c/" + conversationId,
    };
  };
  const find = new Function(
    "chrome",
    "hostPermissionPatternForUrl",
    "browserConversationInfo",
    "browserTabScopes",
    `${canonicalRecoverySource}; return findBrowserSessionTargetByCanonicalIdentity;`,
  )(chrome, hostPermissionPatternForUrl, browserConversationInfo, browserTabScopes);
  return { find, queryArgs };
}

function recoveryHarness(tabRecords) {
  const browserSessionTargets = new Map();
  const queryArgs = [];
  const chrome = {
    tabs: {
      async query(args = {}) {
        queryArgs.push(args);
        const patterns = Array.isArray(args.url) ? args.url : args.url ? [args.url] : [];
        return tabRecords
          .filter(({ url }) => {
            if (!patterns.length) return true;
            const host = new URL(url).host;
            return patterns.some((pattern) => String(pattern).includes(host));
          })
          .map(({ id, url, status = "complete" }) => ({ id, url, status }));
      },
      async sendMessage(tabId, message) {
        assert.equal(message?.type, "h2w_get_convkey");
        const record = tabRecords.find((item) => item.id === tabId);
        if (!record || record.error) throw new Error("missing content listener");
        if (record.hang) return new Promise(() => {});
        return record.live;
      },
    },
  };
  const activeH2WTabUrlsForProvider = async (provider) => {
    if (provider === "claude") return ["https://claude.ai/*"];
    if (provider === "grok") return ["https://grok.com/*"];
    return ["https://chatgpt.com/*"];
  };
  const browserConversationInfoFromSupportedUrl = (rawUrl) => {
    const url = new URL(String(rawUrl || ""));
    const match = url.pathname.match(/^\/c\/([^/?#]+)/);
    if (url.hostname === "chatgpt.com" && match) {
      return {
        site: "chatgpt",
        conversation_id: match[1],
        project_id: null,
        convKey: `https://chatgpt.com/c/${match[1]}`,
      };
    }
    const claudeMatch = url.pathname.match(/^\/chat\/([^/?#]+)/);
    if (url.hostname === "claude.ai" && claudeMatch) {
      return {
        site: "claude",
        conversation_id: claudeMatch[1],
        project_id: null,
        convKey: `https://claude.ai/chat/${claudeMatch[1]}`,
      };
    }
    if (!match) return null;
    return {
      site: "grok",
      conversation_id: match[1],
      project_id: null,
      convKey: `https://grok.com/c/${match[1]}`,
    };
  };
  const sendTabMessageWithTimeout = async (tabId, message) => {
    const record = tabRecords.find((item) => item.id === tabId);
    if (record?.hang) throw new Error("tab_message_timeout");
    return chrome.tabs.sendMessage(tabId, message);
  };
  const recover = new Function(
    "chrome",
    "activeH2WTabUrlsForProvider",
    "browserConversationInfoFromSupportedUrl",
    "browserSessionTargets",
    "sendTabMessageWithTimeout",
    `${recoverySource}; return recoverBrowserSessionTarget;`,
  )(
    chrome,
    activeH2WTabUrlsForProvider,
    browserConversationInfoFromSupportedUrl,
    browserSessionTargets,
    sendTabMessageWithTimeout,
  );
  return { recover, browserSessionTargets, queryArgs };
}

test("user acts on an opaque generic page | Given one claimed BrowserPage and a current DOM generation | When observe and click run through the shared kernel route | Then raw tab identity stays local and lost mutation response is uncertain", async () => {
  const sessionStorage = {};
  const tabs = new Map([
    [51, { id: 51, url: "https://example.com/app", active: true }],
  ]);
  let failMutationTransport = false;
  const contentResponder = (tabId, payload) => {
    if (failMutationTransport && payload.action === "click") {
      throw new Error("response channel lost");
    }
    if (payload.action === "observe") {
      return {
        ok: true,
        origin: "https://example.com",
        url: "https://example.com/app",
        generation: "pa_gen_test",
        text: "Ready",
        elements: [{ ref: "ref_pa_gen_test_0", role: "button", text: "Run" }],
      };
    }
    if (payload.action === "click") {
      const tab = tabs.get(tabId);
      tab.url = "https://example.com/next";
      tab.status = "complete";
      return {
        ok: true,
        generation: payload.generation,
        ref: payload.ref,
        navigation_url: "https://example.com/next",
      };
    }
    throw new Error(`unexpected action ${payload.action}`);
  };
  const h = browserPageLifecycleHarness({ sessionStorage, tabs, contentResponder });
  const claimed = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "claim-action-1",
  });
  assert.equal(claimed.ok, true);

  const observed = await h.performBrowserPageActionRequest({
    action: "observe",
    pageRef: claimed.page_ref,
    maxChars: 128,
  });
  assert.equal(observed.ok, true);
  assert.equal(observed.page_ref, claimed.page_ref);
  assert.equal(observed.generation, "pa_gen_test");
  assert.equal(Object.hasOwn(observed, "tab_id"), false);

  const restricted = browserPageLifecycleHarness({
    sessionStorage,
    tabs,
    contentResponder,
    permissionAllowed: false,
  });
  const denied = await restricted.performBrowserPageActionRequest({
    action: "click",
    pageRef: claimed.page_ref,
    generation: observed.generation,
    ref: observed.elements[0].ref,
  });
  assert.equal(denied.ok, false);
  assert.equal(denied.error, "permission_required");
  assert.equal(denied.reason, "host_permission_missing");
  assert.equal(denied.delivery_state, "not_applied");
  assert.equal(denied.retry_safe, true);
  assert.equal(denied.mutation_submitted, false);

  const applied = await h.performBrowserPageActionRequest({
    action: "click",
    pageRef: claimed.page_ref,
    generation: observed.generation,
    ref: observed.elements[0].ref,
  });
  assert.equal(applied.ok, true);
  assert.equal(applied.delivery_state, "applied");
  assert.equal(applied.retry_safe, false);
  assert.equal(applied.mutation_submitted, true);
  assert.equal(Object.hasOwn(applied, "tab_id"), false);
  assert.equal(Object.hasOwn(applied, "navigation_url"), false);
  assert.equal(applied.page_generation, 2);
  const rebound = h.browserPagesByRef.get(claimed.page_ref);
  assert.equal(rebound.canonical_url, "https://example.com/next");
  assert.equal(rebound.page_generation, 2);

  failMutationTransport = true;
  const uncertain = await h.performBrowserPageActionRequest({
    action: "click",
    pageRef: claimed.page_ref,
    generation: "pa_gen_next",
    ref: "ref_pa_gen_next_0",
  });
  assert.equal(uncertain.ok, false);
  assert.equal(uncertain.delivery_state, "delivery_unknown");
  assert.equal(uncertain.retry_safe, false);
  assert.equal(uncertain.mutation_submitted, true);
});

test("user verifies an explicit same-origin history target | Given an observed button with no link URL | When click supplies a bounded expected URL | Then only the confirmed destination can retain page ownership", async () => {
  const tab = { id: 83, url: "https://example.com/route-two", status: "complete", active: true };
  const tabs = new Map([[tab.id, tab]]);
  let clicks = 0;
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      if (payload.action === "observe") return {
        ok: true, generation: "pa_gen_history_1", origin: "https://example.com",
        url: tab.url, elements: [{ ref: "ref_pa_gen_history_1_0", text: "History back" }],
      };
      if (payload.action === "click") {
        clicks++;
        tab.url = "https://example.com/route-one";
        return { ok: true, generation: payload.generation, ref: payload.ref };
      }
      throw new Error("unexpected action");
    },
  });
  const claimed = await h.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com",
    url: tab.url, idempotencyKey: "history-claim-1",
  });
  assert.equal(claimed.ok, true);

  const denied = await h.performBrowserPageActionRequest({
    action: "click", pageRef: claimed.page_ref, generation: "pa_gen_history_1",
    ref: "ref_pa_gen_history_1_0", expectedUrl: "https://other.example/path",
  });
  assert.equal(denied.error, "navigation_expectation_invalid");
  assert.equal(denied.delivery_state, "not_applied");
  assert.equal(denied.mutation_submitted, false);
  assert.equal(clicks, 0);

  const applied = await h.performBrowserPageActionRequest({
    action: "click", pageRef: claimed.page_ref, generation: "pa_gen_history_1",
    ref: "ref_pa_gen_history_1_0", expectedUrl: "https://example.com/route-one",
  });
  assert.equal(applied.ok, true);
  assert.equal(applied.delivery_state, "applied");
  assert.equal(applied.page_generation, 2);
  assert.equal(h.browserPagesByRef.get(claimed.page_ref).canonical_url, "https://example.com/route-one");
  assert.equal(clicks, 1);
  const observed = await h.performBrowserPageActionRequest({ action: "observe", pageRef: claimed.page_ref });
  assert.equal(observed.ok, true);
  assert.equal(observed.url, "https://example.com/route-one");

  const unmatchedTab = { id: 84, url: "https://example.com/route-two", status: "complete", active: true };
  const failing = browserPageLifecycleHarness({
    tabs: new Map([[unmatchedTab.id, unmatchedTab]]),
    contentResponder: (_tabId, payload) => {
      unmatchedTab.url = "https://example.com/route-unexpected";
      return { ok: true, generation: payload.generation, ref: payload.ref };
    },
  });
  const initial = await failing.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com",
    url: unmatchedTab.url, idempotencyKey: "history-claim-2",
  });
  const uncertain = await failing.performBrowserPageActionRequest({
    action: "click", pageRef: initial.page_ref, generation: "pa_gen_history_1",
    ref: "ref_pa_gen_history_1_0", expectedUrl: "https://example.com/route-one",
  });
  assert.equal(uncertain.ok, false);
  assert.equal(uncertain.error, "navigation_postcondition_unverified");
  assert.equal(uncertain.delivery_state, "delivery_unknown");
  assert.equal(uncertain.retry_safe, false);
  assert.equal(uncertain.mutation_submitted, true);
  assert.equal(unmatchedTab.url, "https://example.com/route-unexpected");
  assert.equal(failing.browserPagesByRef.get(initial.page_ref).canonical_url, "https://example.com/route-two");
});

test("user reveals controls with a trusted hover | Given one owned generic page with a scoped card ref | When the debugger moves the virtual mouse | Then observe sees the edit button, focus stays unchanged, and debugger detaches", async () => {
  let revealed = false;
  let failAttach = false;
  let failCommand = false;
  const events = [];
  const h = browserPageLifecycleHarness({
    contentResponder(_tabId, payload) {
      if (payload.action === "observe") return {
        ok: true, generation: "pa_gen_hover_1", origin: "https://example.com",
        url: "https://example.com/card",
        elements: revealed
          ? [{ ref: "ref_pa_gen_hover_1_1", text: "Edit", tag: "button" }]
          : [{ ref: "ref_pa_gen_hover_1_0", text: "Existing evaluation", hover_only: true }],
      };
      if (payload.action === "hover") return {
        ok: true, generation: payload.generation, ref: payload.ref,
        hover_point: { x: 94, y: 71 },
      };
      throw new Error("unexpected action");
    },
    hoverResponder(phase, target, data) {
      events.push(phase);
      if (phase === "attach" && failAttach) throw new Error("debugger in use");
      if (phase === "command") {
        if (data.method === "Page.getFrameTree") {
          return { frameTree: { frame: {
            id: "frame-hover-1", loaderId: "loader-hover-1", url: "https://example.com/card",
          } } };
        }
        if (failCommand) throw new Error("mouse dispatch uncertain");
        assert.equal(data.method, "Input.dispatchMouseEvent");
        assert.equal(data.params.type, "mouseMoved");
        assert.equal(data.params.x, 94);
        assert.equal(data.params.y, 71);
        revealed = true;
      }
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open", targetOrigin: "https://example.com",
    url: "https://example.com/card", idempotencyKey: "hover-owned-1",
  });
  assert.equal(opened.ok, true);
  const before = await h.performBrowserPageActionRequest({ action: "observe", pageRef: opened.page_ref });
  assert.equal(before.elements[0].hover_only, true);
  const applied = await h.performBrowserPageActionRequest({
    action: "hover", pageRef: opened.page_ref, generation: before.generation,
    ref: before.elements[0].ref,
  });
  assert.equal(applied.ok, true);
  assert.equal(applied.delivery_state, "applied");
  assert.equal(applied.postcondition_observed, false);
  assert.equal(applied.hover_requires_observe, true);
  assert.equal(Object.hasOwn(applied, "hover_point"), false);
  assert.deepEqual(events, ["attach", "command", "command", "command", "detach"]);
  const after = await h.performBrowserPageActionRequest({ action: "observe", pageRef: opened.page_ref });
  assert.equal(after.elements[0].text, "Edit");

  failAttach = true;
  const unavailable = await h.performBrowserPageActionRequest({
    action: "hover", pageRef: opened.page_ref, generation: after.generation,
    ref: after.elements[0].ref,
  });
  assert.equal(unavailable.error, "browser_page_hover_unavailable");
  assert.equal(unavailable.delivery_state, "not_applied");
  assert.equal(unavailable.mutation_submitted, false);
  assert.deepEqual(events.slice(-1), ["attach"]);

  failAttach = false;
  failCommand = true;
  const uncertain = await h.performBrowserPageActionRequest({
    action: "hover", pageRef: opened.page_ref, generation: after.generation,
    ref: after.elements[0].ref,
  });
  assert.equal(uncertain.error, "hover_delivery_unconfirmed");
  assert.equal(uncertain.delivery_state, "delivery_unknown");
  assert.equal(uncertain.retry_safe, false);
  assert.equal(uncertain.mutation_submitted, true);
  assert.deepEqual(events.slice(-5), ["attach", "command", "command", "command", "detach"]);
});

test("user hovers with a fenced dispatch | Given the document navigates between hover-point preparation and the debugger dispatch | When the post-attach fence sees a different live document | Then no mouse event is dispatched and the hover fails closed retryably", async () => {
  let mouseDispatches = 0;
  const tabs = new Map();
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      if (payload.action === "observe") return {
        ok: true, generation: "pa_gen_hovrace_1", origin: "https://example.com",
        url: "https://example.com/feed",
        elements: [{ ref: "ref_pa_gen_hovrace_1_0", text: "Card", hover_only: true }],
      };
      if (payload.action === "hover") return {
        ok: true, generation: payload.generation, ref: payload.ref,
        hover_point: { x: 51, y: 49 },
      };
      throw new Error("unexpected action");
    },
    scriptResponder() {
      // Document probe: report document A until the second in-hover probe,
      // then report the navigated document (same URL, new timeOrigin) — the
      // navigation commits between point preparation and the dispatch fence.
      probeCalls += 1;
      const navigated = probeCalls - hoverProbeBaseline >= 2;
      return [{ result: {
        href: "https://example.com/feed",
        origin: "https://example.com",
        timeOrigin: navigated ? 987654 : 123456,
      } }];
    },
    hoverResponder(phase, _target, data) {
      if (phase === "command" && data.method === "Input.dispatchMouseEvent") mouseDispatches += 1;
      if (phase === "command" && data.method === "Page.getFrameTree") {
        return { frameTree: { frame: {
          id: "frame-race-1", loaderId: "loader-race-1", url: "https://example.com/feed",
        } } };
      }
    },
  });
  let probeCalls = 0;
  let hoverProbeBaseline = 0;
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open", targetOrigin: "https://example.com",
    url: "https://example.com/feed", idempotencyKey: "hover-race-1",
  });
  assert.equal(opened.ok, true);
  const observed = await h.performBrowserPageActionRequest({ action: "observe", pageRef: opened.page_ref });
  // From here the next two probes belong to the hover request: the first is
  // the pre-send anchor (document A), the second is the post-attach fence —
  // which must already observe the navigated document B.
  hoverProbeBaseline = probeCalls;
  const fenced = await h.performBrowserPageActionRequest({
    action: "hover", pageRef: opened.page_ref, generation: observed.generation,
    ref: observed.elements[0].ref,
  });
  assert.equal(fenced.ok, false);
  assert.equal(fenced.error, "browser_page_hover_view_changed");
  assert.equal(fenced.retryable, true);
  assert.equal(fenced.delivery_state, "not_applied");
  assert.equal(fenced.mutation_submitted, false);
  assert.equal(mouseDispatches, 0, "no mouse event may be dispatched after a navigation");
});

test("user hovers with a fenced dispatch | Given a navigation fires while the final awaited fence leg is in flight | When the post-await gate re-reads the navigation flag | Then no mouse event is dispatched", async () => {
  let mouseDispatches = 0;
  let frameReads = 0;
  const harness = browserPageLifecycleHarness({
    contentResponder(_tabId, payload) {
      if (payload.action === "observe") return {
        ok: true, generation: "pa_gen_hovgate_1", origin: "https://example.com",
        url: "https://example.com/list",
        elements: [{ ref: "ref_pa_gen_hovgate_1_0", text: "Row", hover_only: true }],
      };
      if (payload.action === "hover") return {
        ok: true, generation: payload.generation, ref: payload.ref,
        hover_point: { x: 40, y: 40 },
      };
      throw new Error("unexpected action");
    },
    hoverResponder(phase, target, data) {
      if (phase === "command" && data.method === "Page.getFrameTree") {
        frameReads += 1;
        // Navigation commits during the final awaited leg: the tab-update
        // listener fires after the tab query resolves but before the gate.
        if (frameReads === 2) harness.emitTabUpdated(target.tabId, { status: "loading" });
        return { frameTree: { frame: {
          id: "frame-gate-1", loaderId: "loader-gate-1", url: "https://example.com/list",
        } } };
      }
      if (phase === "command" && data.method === "Input.dispatchMouseEvent") mouseDispatches += 1;
    },
  });
  const opened = await harness.performBrowserPageLifecycleRequest({
    action: "open", targetOrigin: "https://example.com",
    url: "https://example.com/list", idempotencyKey: "hover-gate-1",
  });
  assert.equal(opened.ok, true);
  const observed = await harness.performBrowserPageActionRequest({ action: "observe", pageRef: opened.page_ref });
  const fenced = await harness.performBrowserPageActionRequest({
    action: "hover", pageRef: opened.page_ref, generation: observed.generation,
    ref: observed.elements[0].ref,
  });
  assert.equal(fenced.ok, false);
  assert.equal(fenced.error, "browser_page_hover_view_changed");
  assert.equal(fenced.mutation_submitted, false);
  assert.equal(mouseDispatches, 0, "navigation during the final await must yield zero mouse events");
});

test("user probes the hover document anchor | Given the real injected probe source | When it runs in a page-like world | Then it reads location and performance.timeOrigin, not Node globals", async () => {
  const match = backgroundSource.match(/function h2wHoverDocumentProbe\(\) \{[\s\S]*?\n\}/);
  assert.ok(match, "h2wHoverDocumentProbe source must stay extractable");
  const probe = new Function("location", "performance", "globalThis",
    `${match[0]}\nreturn h2wHoverDocumentProbe();`)(
    { href: "https://example.com/feed", origin: "https://example.com" },
    { timeOrigin: 123456.5 },
    { document: { timeOrigin: 999999 } },
  );
  assert.deepEqual(probe, {
    href: "https://example.com/feed",
    origin: "https://example.com",
    timeOrigin: 123456.5,
  });
});

test("user rejects invalid native form states | Given unavailable dropdown or unsupported checkable state | When fill checks the observed control | Then delivery is not_applied and retry-safe", async () => {
  const tabs = new Map([[71, { id: 71, url: "https://example.com/form", active: true }]]);
  let rejection = "select_option_unavailable";
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      if (payload.action !== "fill") throw new Error("unexpected test action");
      return { ok: false, error: rejection };
    },
  });
  const page = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/form",
    idempotencyKey: "claim-native-select-reject-1",
  });
  assert.equal(page.ok, true);

  for (const error of [
    "select_option_unavailable",
    "select_option_not_observed",
    "select_option_ambiguous",
    "select_option_stale",
    "multiple_select_unsupported",
    "checkable_state_required",
    "radio_uncheck_unsupported",
    "control_already_in_state",
  ]) {
    rejection = error;
    const result = await h.performBrowserPageActionRequest({
      action: "fill",
      pageRef: page.page_ref,
      generation: "pa_gen_select_test",
      ref: "ref_pa_gen_select_test_0",
      value: "Disabled or changed option",
    });
    assert.equal(result.ok, false);
    assert.equal(result.error, error);
    assert.equal(result.delivery_state, "not_applied");
    assert.equal(result.retry_safe, true);
    assert.equal(result.mutation_submitted, false);
  }
  rejection = "select_not_applied";
  const uncertain = await h.performBrowserPageActionRequest({
    action: "fill",
    pageRef: page.page_ref,
    generation: "pa_gen_select_test",
    ref: "ref_pa_gen_select_test_0",
    value: "Unknown setter outcome",
  });
  assert.equal(uncertain.delivery_state, "delivery_unknown");
  assert.equal(uncertain.retry_safe, false);
  rejection = "control_state_not_applied";
  const controlOutcome = await h.performBrowserPageActionRequest({
    action: "fill",
    pageRef: page.page_ref,
    generation: "pa_gen_select_test",
    ref: "ref_pa_gen_select_test_0",
    value: "true",
  });
  assert.equal(controlOutcome.delivery_state, "delivery_unknown");
  assert.equal(controlOutcome.retry_safe, false);
});

test("user receives safe scroll mutation errors | Given an owned page and invalid scroll inputs | When the content kernel rejects before scrolling | Then delivery stays not_applied", async () => {
  const tabs = new Map([[72, { id: 72, url: "https://example.com/list", active: true }]]);
  let rejection = "scroll_params_invalid";
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      assert.equal(payload.action, "scroll");
      assert.equal(payload.direction, "down");
      assert.equal(payload.amount, 500);
      return { ok: false, error: rejection };
    },
  });
  const page = await h.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com", url: "https://example.com/list",
    idempotencyKey: "claim-scroll-reject",
  });
  assert.equal(page.ok, true);
  for (const error of ["scroll_params_invalid", "scroll_unavailable"]) {
    rejection = error;
    const result = await h.performBrowserPageActionRequest({
      action: "scroll", pageRef: page.page_ref, generation: "pa_scroll_1", direction: "down", amount: 500,
    });
    assert.equal(result.ok, false);
    assert.equal(result.error, error);
    assert.equal(result.delivery_state, "not_applied");
    assert.equal(result.retry_safe, true);
    assert.equal(result.mutation_submitted, false);
  }
  rejection = "scroll_delivery_unknown";
  const uncertain = await h.performBrowserPageActionRequest({
    action: "scroll", pageRef: page.page_ref, generation: "pa_scroll_1", direction: "down", amount: 500,
  });
  assert.equal(uncertain.delivery_state, "delivery_unknown");
  assert.equal(uncertain.retry_safe, false);
});

test("user receives safe press mutation errors | Given an owned page and out-of-vocabulary keys | When the content kernel rejects before dispatch | Then delivery stays not_applied", async () => {
  const tabs = new Map([[74, { id: 74, url: "https://example.com/feed", active: true }]]);
  let rejection = "press_params_invalid";
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      assert.equal(payload.action, "press");
      assert.equal(payload.key, "Enter");
      assert.equal(payload.ref, undefined);
      return { ok: false, error: rejection };
    },
  });
  const page = await h.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com", url: "https://example.com/feed",
    idempotencyKey: "claim-press-reject",
  });
  assert.equal(page.ok, true);
  for (const error of ["press_params_invalid", "press_unavailable", "stale_generation", "unsupported_element", "element_detached"]) {
    rejection = error;
    const result = await h.performBrowserPageActionRequest({
      action: "press", pageRef: page.page_ref, generation: "pa_press_1", key: "Enter",
    });
    assert.equal(result.ok, false);
    assert.equal(result.error, error);
    assert.equal(result.delivery_state, "not_applied");
    assert.equal(result.retry_safe, true);
    assert.equal(result.mutation_submitted, false);
  }
  rejection = "press_delivery_unknown";
  const uncertain = await h.performBrowserPageActionRequest({
    action: "press", pageRef: page.page_ref, generation: "pa_press_1", key: "Enter",
  });
  assert.equal(uncertain.delivery_state, "delivery_unknown");
  assert.equal(uncertain.retry_safe, false);

  let applied = false;
  const forwarder = browserPageLifecycleHarness({
    sessionStorage: h.sessionStorage,
    tabs,
    contentResponder(_tabId, payload) {
      assert.equal(payload.action, "press");
      assert.equal(payload.key, "Tab");
      assert.equal(payload.ref, "ref_pa_press_2_0");
      applied = true;
      return { ok: true, key: "Tab" };
    },
  });
  const delivered = await forwarder.performBrowserPageActionRequest({
    action: "press", pageRef: page.page_ref, generation: "pa_press_2", key: "Tab", ref: "ref_pa_press_2_0",
  });
  assert.equal(applied, true);
  assert.equal(delivered.ok, true);
  assert.equal(delivered.delivery_state, "applied");
  assert.equal(delivered.mutation_submitted, true);
});

test("user extracts table rows from an observed page | Given a claimed page with an observed table ref | When extract_table requests bounded rows | Then the bridge forwards max_rows without a mutation envelope", async () => {
  const tabs = new Map([[76, { id: 76, url: "https://example.com/report", active: true }]]);
  let forwarded = null;
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      forwarded = payload;
      return { ok: true, headers: ["Name", "Qty"], rows: [["Widget", "3"]], rows_truncated: false };
    },
  });
  const page = await h.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com", url: "https://example.com/report",
    idempotencyKey: "claim-table-extract",
  });
  assert.equal(page.ok, true);
  const result = await h.performBrowserPageActionRequest({
    action: "extract_table", pageRef: page.page_ref, generation: "pa_table_1",
    ref: "ref_pa_table_1_0", maxRows: 10,
  });
  assert.equal(forwarded.action, "extract_table");
  assert.equal(forwarded.maxRows, 10);
  assert.equal(forwarded.ref, "ref_pa_table_1_0");
  assert.equal(forwarded.generation, "pa_table_1");
  assert.equal(result.ok, true);
  assert.deepEqual(result.headers, ["Name", "Qty"]);
  assert.deepEqual(result.rows, [["Widget", "3"]]);
  assert.equal(result.page_ref, page.page_ref);
  assert.ok(!Object.hasOwn(result, "delivery_state"), "read-only extract_table carries no mutation envelope");
  assert.ok(!Object.hasOwn(result, "tab_id"));
});

test("user reads a table without claiming a mutation | Given a claimed page and an observed table ref | When extract_table omits max_rows and the kernel rejects a stale generation | Then the read stays read-only and the rejection is returned verbatim", async () => {
  const tabs = new Map([[77, { id: 77, url: "https://example.com/report", active: true }]]);
  let forwarded = null;
  const h = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      forwarded = payload;
      return { ok: false, error: "stale_generation" };
    },
  });
  const page = await h.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com", url: "https://example.com/report",
    idempotencyKey: "claim-table-readonly",
  });
  assert.equal(page.ok, true);
  const result = await h.performBrowserPageActionRequest({
    action: "extract_table", pageRef: page.page_ref, generation: "pa_table_stale_1",
    ref: "ref_pa_table_stale_1_0",
  });
  assert.equal(forwarded.action, "extract_table");
  assert.equal(forwarded.maxRows, undefined, "an absent max_rows leaves the kernel default in charge");
  assert.equal(forwarded.generation, "pa_table_stale_1");
  assert.equal(forwarded.ref, "ref_pa_table_stale_1_0");
  assert.equal(result.ok, false);
  assert.equal(result.error, "stale_generation");
  assert.equal(result.page_ref, page.page_ref);
  for (const key of ["delivery_state", "retry_safe", "mutation_submitted", "tab_id"]) {
    assert.equal(Object.hasOwn(result, key), false, `read-only extract_table must not carry ${key}`);
  }
});

// ---- Native actuation entry path ----
//
// The Page Assist tests above call performBrowserPageActionRequest directly
// with camelCase arguments, which skips the snake_case native entry hop the
// Rust runtime actually drives. These tests extract the real
// handleBrowserActuation handler (the same function the push stream invokes
// for protocol "herdr-browser-actuation/v1" commands) together with the real
// evidence helpers, wire it to the real lifecycle bridge, and fake only the
// localhost evidence boundary so the exact posted evidence stays observable.

const nativeActuationEntrySources = (() => {
  const postEvidenceStart = backgroundSource.indexOf("async function postBrowserActuationEvidence(");
  const postEvidenceEnd = backgroundSource.indexOf("\nfunction contentActuationEvidenceWithReason", postEvidenceStart);
  const unavailableStart = backgroundSource.indexOf("function unavailableBrowserActuationEvidence(");
  const unavailableEnd = backgroundSource.indexOf("\nfunction shouldCloseArchivedChatGptTab", unavailableStart);
  const handlerStart = backgroundSource.indexOf("async function handleBrowserActuation(");
  const handlerEnd = backgroundSource.indexOf("\nasync function handlePushBlock", handlerStart);
  assert.ok(postEvidenceStart >= 0 && postEvidenceEnd > postEvidenceStart,
    "actuation evidence poster must remain extractable");
  assert.ok(unavailableStart >= 0 && unavailableEnd > unavailableStart,
    "unavailable evidence helper must remain extractable");
  assert.ok(handlerStart >= 0 && handlerEnd > handlerStart,
    "native actuation entry handler must remain extractable");
  return {
    postEvidenceSource: backgroundSource.slice(postEvidenceStart, postEvidenceEnd),
    unavailableEvidenceSource: backgroundSource.slice(unavailableStart, unavailableEnd),
    handlerSource: backgroundSource.slice(handlerStart, handlerEnd),
  };
})();

function nativeActuationEntryHarness({ lifecycle } = {}) {
  const postedEvidence = [];
  const handleBrowserActuation = new Function(
    "performBrowserPageActionRequest",
    "performBrowserPageLifecycleRequest",
    "localHerdrFetch",
    "browserActuationUrl",
    "STATE_FETCH_MS",
    [
      nativeActuationEntrySources.postEvidenceSource,
      nativeActuationEntrySources.unavailableEvidenceSource,
      nativeActuationEntrySources.handlerSource,
      "return handleBrowserActuation;",
    ].join("\n"),
  )(
    lifecycle.performBrowserPageActionRequest,
    lifecycle.performBrowserPageLifecycleRequest,
    async (_url, init = {}) => {
      postedEvidence.push(JSON.parse(init.body));
      return { ok: true, json: async () => ({}) };
    },
    () => "http://127.0.0.1:1/browser-actuation",
    2000,
  );
  return { handleBrowserActuation, postedEvidence };
}

test("user presses a bound key through the native entry | Given a claimed BrowserPage and a herdr-browser-actuation/v1 press command with snake_case params | When the native entry handler forwards it | Then the content kernel receives key Escape", async () => {
  const tabs = new Map([[78, { id: 78, url: "https://example.com/panel", active: true }]]);
  const delivered = [];
  const lifecycle = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      delivered.push(payload);
      // Mirror the real content kernel: a press without a key is invalid.
      if (payload.action === "press" && typeof payload.key !== "string") {
        return { ok: false, error: "press_params_invalid" };
      }
      return { ok: true, key: payload.key };
    },
  });
  const page = await lifecycle.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com", url: "https://example.com/panel",
    idempotencyKey: "claim-native-entry-press",
  });
  assert.equal(page.ok, true);
  const native = nativeActuationEntryHarness({ lifecycle });
  await native.handleBrowserActuation({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: `ba_${"ab".repeat(8)}`,
    dispatch_id: `bd_${"cd".repeat(8)}`,
    operation: "herdr_mcp.browser_page.action",
    expected_generation: 17,
    params: {
      page_ref: page.page_ref,
      action: "press",
      generation: "pa_native_entry_1",
      ref: "ref_pa_native_entry_1_0",
      key: "Escape",
    },
  });
  assert.equal(native.postedEvidence.length, 1, "the native entry must post exactly one actuation evidence");
  assert.equal(native.postedEvidence[0].command_accepted, true);
  const press = delivered.find((payload) => payload.action === "press");
  assert.ok(press, "press must reach chrome.tabs.sendMessage");
  assert.equal(press.key, "Escape");
  assert.equal(native.postedEvidence[0].result.ok, true);
});

test("user bounds a native table extraction | Given a claimed BrowserPage and a herdr-browser-actuation/v1 extract_table command with max_rows 1 | When the native entry handler forwards it | Then the content kernel receives maxRows 1", async () => {
  const tabs = new Map([[79, { id: 79, url: "https://example.com/report", active: true }]]);
  const delivered = [];
  const lifecycle = browserPageLifecycleHarness({
    tabs,
    contentResponder(_tabId, payload) {
      delivered.push(payload);
      return { ok: true, headers: ["Name"], rows: [["Widget"]], rows_truncated: payload.maxRows === 1 };
    },
  });
  const page = await lifecycle.performBrowserPageLifecycleRequest({
    action: "claim", targetOrigin: "https://example.com", url: "https://example.com/report",
    idempotencyKey: "claim-native-entry-table",
  });
  assert.equal(page.ok, true);
  const native = nativeActuationEntryHarness({ lifecycle });
  await native.handleBrowserActuation({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: `ba_${"ef".repeat(8)}`,
    dispatch_id: `bd_${"ab".repeat(8)}`,
    operation: "herdr_mcp.browser_page.action",
    expected_generation: 17,
    params: {
      page_ref: page.page_ref,
      action: "extract_table",
      generation: "pa_native_entry_table_1",
      ref: "ref_pa_native_entry_table_1_0",
      max_rows: 1,
    },
  });
  assert.equal(native.postedEvidence.length, 1, "the native entry must post exactly one actuation evidence");
  assert.equal(native.postedEvidence[0].command_accepted, true);
  const table = delivered.find((payload) => payload.action === "extract_table");
  assert.ok(table, "extract_table must reach chrome.tabs.sendMessage");
  assert.equal(table.maxRows, 1);
});

test("user captures bounded visual evidence | Given one visible claimed BrowserPage | When screenshot runs | Then image bytes enter the artifact cache and MCP receives only bounded artifact metadata", async () => {
  const sessionStorage = {};
  const tabs = new Map([
    [61, {
      id: 61,
      windowId: 7,
      url: "https://example.com/app",
      active: true,
    }],
  ]);
  let artifactCalls = 0;
  const h = browserPageLifecycleHarness({
    sessionStorage,
    tabs,
    windowFocused: false,
    screenshotResponder(windowId, options) {
      assert.equal(windowId, 7);
      assert.deepEqual(options, { format: "jpeg", quality: 80 });
      return "data:image/jpeg;base64,/9j/4AAQSkZJRg==";
    },
    artifactResponder(artifact) {
      artifactCalls += 1;
      assert.match(artifact.source_id, /^bp_[0-9a-f]{64}$/);
      assert.match(artifact.artifact_key, /^screenshot_[0-9]+_[0-9a-f]{16}$/);
      assert.equal(artifact.mime, "image/jpeg");
      assert.equal(artifact.bytes_b64, "/9j/4AAQSkZJRg==");
      return {
        ok: true,
        artifact: {
          artifact_id: "0123456789abcdef0123456789abcdef",
          conversation_id: artifact.source_id,
          file_id: artifact.artifact_key,
          mime: "image/jpeg",
          bytes: 42,
          sha256: "b".repeat(64),
          captured_at: 100,
          expires_at: 200,
        },
      };
    },
  });
  const claimed = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "claim-screenshot-1",
  });
  assert.equal(claimed.ok, true);

  const screenshot = await h.performBrowserPageActionRequest({
    action: "screenshot",
    pageRef: claimed.page_ref,
  });
  assert.equal(screenshot.ok, true);
  assert.equal(screenshot.capture_scope, "visible_tab");
  assert.equal(screenshot.page_ref, claimed.page_ref);
  assert.equal(screenshot.origin, "https://example.com");
  assert.equal(screenshot.canonical_url, "https://example.com/app");
  assert.deepEqual(screenshot.artifact, {
    artifact_id: "0123456789abcdef0123456789abcdef",
    mime: "image/jpeg",
    bytes: 42,
    sha256: "b".repeat(64),
    captured_at: 100,
    expires_at: 200,
  });
  assert.equal(Object.hasOwn(screenshot.artifact, "bytes_b64"), false);
  assert.equal(Object.hasOwn(screenshot, "tab_id"), false);
  assert.equal(artifactCalls, 1);

  const background = browserPageLifecycleHarness({
    sessionStorage,
    tabs,
    windowFocused: false,
    documentFocused: false,
    screenshotResponder() {
      throw new Error("background document must never be captured");
    },
  });
  const backgroundResult = await background.performBrowserPageActionRequest({
    action: "screenshot",
    pageRef: claimed.page_ref,
  });
  assert.equal(backgroundResult.ok, false);
  assert.equal(backgroundResult.error, "browser_page_screenshot_not_visible");
  assert.equal(backgroundResult.retryable, true);

  tabs.get(61).active = false;
  const hidden = await h.performBrowserPageActionRequest({
    action: "screenshot",
    pageRef: claimed.page_ref,
  });
  assert.equal(hidden.ok, false);
  assert.equal(hidden.error, "browser_page_screenshot_not_visible");
  assert.equal(hidden.retryable, true);
  assert.equal(artifactCalls, 1);

  tabs.get(61).active = true;
  tabs.set(62, {
    id: 62,
    windowId: 7,
    url: "https://example.com/other",
    active: false,
  });
  const raced = browserPageLifecycleHarness({
    sessionStorage,
    tabs,
    screenshotResponder(_windowId, _options, control) {
      control.activate(62);
      control.activate(61);
      return "data:image/jpeg;base64,/9j/4AAQSkZJRg==";
    },
    artifactResponder() {
      artifactCalls += 1;
      throw new Error("raced screenshot must never reach artifact capture");
    },
  });
  const racedResult = await raced.performBrowserPageActionRequest({
    action: "screenshot",
    pageRef: claimed.page_ref,
  });
  assert.equal(racedResult.ok, false);
  assert.equal(racedResult.error, "browser_page_screenshot_view_changed");
  assert.equal(racedResult.retryable, true);
  assert.equal(artifactCalls, 1);

  const urlRaced = browserPageLifecycleHarness({
    sessionStorage, tabs,
    screenshotResponder() {
      tabs.get(61).url = "https://other.example/private";
      urlRaced.emitTabUpdated(61, { url: "https://other.example/private", status: "loading" });
      tabs.get(61).url = "https://example.com/app";
      urlRaced.emitTabUpdated(61, { url: "https://example.com/app", status: "complete" });
      return "data:image/jpeg;base64,/9j/4AAQSkZJRg==";
    },
    artifactResponder() {
      throw new Error("a visible screenshot with A-B-A navigation must never be stored");
    },
  });
  const urlRaceResult = await urlRaced.performBrowserPageActionRequest({
    action: "screenshot", pageRef: claimed.page_ref,
  });
  assert.equal(urlRaceResult.ok, false);
  assert.equal(urlRaceResult.error, "browser_page_screenshot_view_changed");

  const reloadRace = browserPageLifecycleHarness({
    sessionStorage, tabs,
    screenshotResponder() {
      tabs.get(61).documentTimeOrigin = 234567;
      return "data:image/jpeg;base64,/9j/4AAQSkZJRg==";
    },
    artifactResponder() {
      throw new Error("a visible screenshot of a replaced document must never be stored");
    },
  });
  const reloadResult = await reloadRace.performBrowserPageActionRequest({
    action: "screenshot", pageRef: claimed.page_ref,
  });
  assert.equal(reloadResult.ok, false);
  assert.equal(reloadResult.error, "browser_page_screenshot_view_changed");
});

test("user screenshots an owned background tab without stealing focus | Given an inactive owned page | When capture uses trusted Chrome debugger | Then only bounded artifact metadata is returned and debugger detaches", async () => {
  const userTab = { id: 91, windowId: 1, url: "https://example.com/user", active: true, status: "complete" };
  const tabs = new Map([[91, userTab]]);
  const calls = [];
  let uploaded = 0;
  let navigationMode = "none";
  let loaderId = "load-1";
  const h = browserPageLifecycleHarness({
    tabs,
    windowFocused: true,
    screenshotResponder() {
      throw new Error("background screenshot must not capture the user's visible tab");
    },
    hoverResponder(phase, target, arg) {
      calls.push(phase);
      if (phase === "attach") {
        assert.equal(arg, "1.3");
        assert.notEqual(target.tabId, userTab.id);
      }
      if (phase === "command") {
        if (arg.method === "Page.getFrameTree") {
          return { frameTree: { frame: {
            id: "frame-1", loaderId, url: "https://example.com/app",
          } } };
        }
        assert.equal(arg.method, "Page.captureScreenshot");
        assert.equal(arg.params.format, "jpeg");
        assert.equal(arg.params.captureBeyondViewport, false);
        if (navigationMode === "document_aba") {
          tabs.get(target.tabId).url = "https://other.example/secret";
          tabs.get(target.tabId).url = "https://example.com/app";
          loaderId = "load-2";
        }
        if (navigationMode === "history_aba") {
          h.emitTabUpdated(target.tabId, { url: "https://example.com/other" });
          h.emitTabUpdated(target.tabId, { url: "https://example.com/app" });
        }
        return { data: "/9j/4AAQSkZJRg==" };
      }
    },
    artifactResponder(image) {
      uploaded++;
      assert.match(image.source_id, /^bp_[a-f0-9]{64}$/);
      assert.equal(image.mime, "image/jpeg");
      assert.equal(image.bytes_b64, "/9j/4AAQSkZJRg==");
      return {
        ok: true,
        artifact: {
          artifact_id: "0123456789abcdef0123456789abcdef",
          conversation_id: image.source_id,
          file_id: image.artifact_key,
          mime: "image/jpeg", bytes: 42, sha256: "b".repeat(64),
          captured_at: 100, expires_at: 200,
        },
      };
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open", targetOrigin: "https://example.com",
    url: "https://example.com/app", idempotencyKey: "owned-background-capture-1",
  });
  assert.equal(opened.ok, true);
  const ownedTab = [...tabs.values()].find(t => t.id !== 91);
  assert.equal(ownedTab.active, false);
  const captured = await h.performBrowserPageActionRequest({
    action: "screenshot", pageRef: opened.page_ref,
  });
  assert.equal(captured.ok, true, JSON.stringify(captured));
  assert.equal(captured.capture_scope, "owned_background");
  assert.equal(captured.artifact.mime, "image/jpeg");
  assert.equal(Object.hasOwn(captured, "bytes_b64"), false);
  assert.deepEqual(calls, ["attach", "command", "command", "command", "detach"]);
  assert.equal(tabs.get(91).active, true);
  assert.equal(ownedTab.active, false);
  assert.equal(uploaded, 1);

  for (const mode of ["document_aba", "history_aba"]) {
    navigationMode = mode;
    const stale = await h.performBrowserPageActionRequest({
      action: "screenshot", pageRef: opened.page_ref,
    });
    assert.equal(stale.ok, false);
    assert.equal(stale.error, "browser_page_screenshot_view_changed", mode);
    assert.equal(stale.capture_scope, "owned_background");
    assert.deepEqual(calls.slice(-5), ["attach", "command", "command", "command", "detach"]);
    assert.equal(uploaded, 1, `${mode} must not upload a mismatched image`);
  }
});

test("user generates one Doubao image with durable settlement | Given one exact Doubao BrowserPage | When submit and status run | Then submit is bounded and image bytes become artifact metadata", async () => {
  const tabs = new Map([
    [73, {
      id: 73,
      windowId: 11,
      url: "https://www.doubao.com/chat/",
      active: false,
    }],
  ]);
  const sessionStorage = {};
  let scriptCall = 0;
  let artifactCalls = 0;
  const h = browserPageLifecycleHarness({
    sessionStorage,
    tabs,
    scriptResponder(details) {
      assert.equal(details.target.tabId, 73);
      assert.equal(details.world, "MAIN");
      scriptCall += 1;
      if (scriptCall === 1) {
        assert.equal(details.args, undefined);
        return [{ result: { visibilityState: "visible", hasFocus: true } }];
      }
      if (scriptCall === 2) {
        assert.deepEqual(details.args, ["draw a small blue robot"]);
        return [{ result: {
          ok: true,
          status: "running",
          delivery_state: "applied",
          retry_safe: false,
          mutation_submitted: true,
          baseline_image_count: 0,
          source_url: "https://www.doubao.com/chat/",
        } }];
      }
      if (scriptCall === 3) {
        assert.equal(details.args, undefined);
        return [{ result: { visibilityState: "visible", hasFocus: true } }];
      }
      assert.equal(scriptCall, 4);
      assert.deepEqual(details.args, [0]);
      return [{ result: {
        ok: true,
        status: "complete_candidate",
        source_url: "https://www.doubao.com/chat/123",
        image_url: "https://p26-flow-imagex-sign.byteimg.com/tos-cn-i-a9rns2rl98/rc_gen_image/test.webp?sig=local",
      } }];
    },
    fetchResponder(url, options) {
      assert.equal(url, "https://p26-flow-imagex-sign.byteimg.com/tos-cn-i-a9rns2rl98/rc_gen_image/test.webp?sig=local");
      assert.deepEqual(options, { credentials: "omit", cache: "no-store" });
      return {
        ok: true,
        async blob() {
          return {
            type: "image/webp",
            size: 8,
            async arrayBuffer() {
              return Uint8Array.from([82, 73, 70, 70, 0, 0, 0, 0]).buffer;
            },
          };
        },
      };
    },
    artifactResponder(artifact) {
      artifactCalls += 1;
      assert.match(artifact.source_id, /^bp_[0-9a-f]{64}$/);
      assert.equal(artifact.artifact_key, "doubao_0123456789abcdef0123456789abcdef");
      assert.equal(artifact.mime, "image/webp");
      assert.equal(artifact.bytes_b64, "UklGRgAAAAA=");
      return {
        ok: true,
        artifact: {
          artifact_id: "abcdef0123456789abcdef0123456789",
          conversation_id: artifact.source_id,
          file_id: artifact.artifact_key,
          mime: "image/webp",
          bytes: 8,
          sha256: "c".repeat(64),
          captured_at: 300,
          expires_at: 400,
        },
      };
    },
  });
  const claimed = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://www.doubao.com",
    url: "https://www.doubao.com/chat/",
    idempotencyKey: "claim-doubao-image-1",
  });
  assert.equal(claimed.ok, true);

  const generated = await h.performDoubaoImageGenerateRequest({
    pageRef: claimed.page_ref,
    prompt: "draw a small blue robot",
    promptSha256: "a".repeat(64),
    opId: "op:doubao_image:0123456789abcdef0123456789abcdef",
  });
  assert.equal(generated.ok, true);
  assert.equal(generated.delivery_state, "applied");
  assert.equal(generated.status, "running");
  assert.equal(generated.baseline_image_count, 0);
  assert.equal(tabs.get(73).active, true);
  assert.equal(Object.hasOwn(generated, "prompt"), false);

  tabs.get(73).url = "https://www.doubao.com/chat/123";
  const status = await h.performDoubaoImageStatusRequest({
    pageRef: claimed.page_ref,
    opId: "op:doubao_image:0123456789abcdef0123456789abcdef",
    baselineImageCount: 0,
    promptSha256: "a".repeat(64),
  });
  assert.equal(status.ok, true);
  assert.equal(status.status, "complete");
  assert.equal(status.source_url, "https://www.doubao.com/chat/123");
  assert.equal(status.page_generation, 2);
  assert.deepEqual(status.artifact, {
    artifact_id: "abcdef0123456789abcdef0123456789",
    mime: "image/webp",
    bytes: 8,
    sha256: "c".repeat(64),
    captured_at: 300,
    expires_at: 400,
  });
  assert.equal(Object.hasOwn(status.artifact, "bytes_b64"), false);
  assert.equal(Object.hasOwn(status, "image"), false);
  assert.equal(artifactCalls, 1);

  const loggedOut = browserPageLifecycleHarness({
    sessionStorage,
    tabs,
    scriptResponder(details) {
      if (details.args === undefined) {
        return [{ result: { visibilityState: "visible", hasFocus: true } }];
      }
      return [{ result: {
        ok: false,
        error: "doubao_auth_required",
        delivery_state: "not_applied",
        retry_safe: true,
        mutation_submitted: false,
      } }];
    },
  });
  const denied = await loggedOut.performDoubaoImageGenerateRequest({
    pageRef: claimed.page_ref,
    prompt: "draw a small blue robot",
    promptSha256: "a".repeat(64),
    opId: "op:doubao_image:fedcba9876543210fedcba9876543210",
  });
  assert.equal(denied.ok, false);
  assert.equal(denied.error, "doubao_auth_required");
  assert.equal(denied.delivery_state, "not_applied");
  assert.equal(denied.retry_safe, true);
  assert.equal(artifactCalls, 1);
});

test("user sees WebChat control on Claude and Grok project homes | Given supported provider project URLs without conversations | When project page identity is parsed | Then project context exists without a conversation key", () => {
  const claude = browserProjectPageInfoFromSupportedUrl(
    "https://claude.ai/project/01a0606c-0d44-773b-b0b5-f4ed8ebf78c4",
  );
  assert.deepEqual(claude, {
    site: "claude",
    project_id: "01a0606c-0d44-773b-b0b5-f4ed8ebf78c4",
    conversation_id: null,
    convKey: null,
    pageKey: "https://claude.ai/project/01a0606c-0d44-773b-b0b5-f4ed8ebf78c4",
  });

  const grok = browserProjectPageInfoFromSupportedUrl(
    "https://grok.com/project/eacfb5b0-1ce3-4724-8b10-8d323896ffec",
  );
  assert.deepEqual(grok, {
    site: "grok",
    project_id: "eacfb5b0-1ce3-4724-8b10-8d323896ffec",
    conversation_id: null,
    convKey: null,
    pageKey: "https://grok.com/project/eacfb5b0-1ce3-4724-8b10-8d323896ffec",
  });

  assert.equal(
    browserProjectPageInfoFromSupportedUrl(
      "https://grok.com/project/eacfb5b0-1ce3-4724-8b10-8d323896ffec?chat=cd60accd-c663-4a40-a292-53a192996423",
    ),
    null,
    "a real Grok project chat remains owned by the session parser",
  );
  assert.equal(
    browserProjectPageInfoFromSupportedUrl(
      "https://claude.ai/chat/ace3312e-1eac-424f-8363-ad0ee0f6b24d",
    ),
    null,
    "a real Claude chat remains owned by the session parser",
  );
});

function createAnchorHarness({ tabs = [], scopes = [], targets = [], recovered = null } = {}) {
  const tabMap = new Map(tabs.map((tab) => [tab.id, { ...tab }]));
  const browserTabScopes = new Map(scopes);
  const browserSessionTargets = new Map(targets);
  const chrome = {
    tabs: {
      async get(tabId) {
        const tab = tabMap.get(tabId);
        if (!tab) throw new Error(`tab ${tabId} missing`);
        return { ...tab };
      },
    },
  };
  const recoverCalls = [];
  const recoverBrowserSessionTarget = async (sessionRef, expectedGeneration) => {
    recoverCalls.push({ sessionRef, expectedGeneration });
    return recovered || { target: null, observedGeneration: expectedGeneration, ambiguous: false };
  };
  const resolve = new Function(
    "chrome",
    "browserTabScopes",
    "browserSessionTargets",
    "recoverBrowserSessionTarget",
    `${createAnchorSource}; return resolveBrowserCreateAnchorWindow;`,
  )(chrome, browserTabScopes, browserSessionTargets, recoverBrowserSessionTarget);
  return { resolve, recoverCalls };
}

function archiveCleanupHarness({
  tabUrl,
  sessionRef = "br_archive_cleanup",
  generation = 7,
  projectId = "g-p-6a89c078669481918c8eb70fdfd3d978",
  target = null,
  scope = null,
} = {}) {
  const tabId = 41;
  const tabs = new Map([[tabId, { id: tabId, url: tabUrl }]]);
  const removeCalls = [];
  const updateCalls = [];
  const chrome = {
    tabs: {
      async get(id) {
        const tab = tabs.get(id);
        if (!tab) throw new Error(`tab ${id} missing`);
        return { ...tab };
      },
      async remove(id) {
        removeCalls.push(id);
        tabs.delete(id);
      },
      async update(id, update) {
        updateCalls.push({ id, update: { ...update } });
        const tab = tabs.get(id);
        if (!tab) throw new Error(`tab ${id} missing`);
        tabs.set(id, { ...tab, ...update });
        return { ...tabs.get(id) };
      },
    },
  };
  const browserSessionTargets = new Map([[sessionRef, target || {
    provider: "chatgpt",
    tabId,
    projectId,
    observationGeneration: generation,
  }]]);
  const browserTabScopes = new Map([[tabId, scope || {
    provider: "chatgpt",
    projectId,
    observationGeneration: generation,
  }]]);
  const archiveTabCloseInFlight = new Set();
  const browserConversationInfo = (provider, url) => provider === "chatgpt"
    ? chatGptConversationInfo(url)
    : null;
  const api = new Function(
    "chrome",
    "browserConversationInfo",
    "browserSessionTargets",
    "browserTabScopes",
    "archiveTabCloseInFlight",
    `${archiveCleanupSource}; return { shouldCloseArchivedChatGptTab, closeArchivedChatGptTabAfterProjectHome };`,
  )(chrome, browserConversationInfo, browserSessionTargets, browserTabScopes, archiveTabCloseInFlight);
  return {
    ...api,
    tabId,
    sessionRef,
    generation,
    projectId,
    tabs,
    removeCalls,
    updateCalls,
    browserSessionTargets,
    browserTabScopes,
  };
}

function registrationHarness(initialConvKey = "https://claude.ai/chat/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", { provider = "claude", routeAuthorized = true, messageIdAvailable = true, archivedConversation = false } = {}) {
  return new Function("provider", "routeAuthorized", "messageIdAvailable", "archivedConversation", `
    let currentConvKey = ${JSON.stringify(initialConvKey)};
    let currentUrl = currentConvKey;
    let registeredConvKey = currentConvKey;
    let registeredBrowserSessionRef = "br_initial";
    let registeredBrowserGeneration = 1;
    let browserRegistrationAttempt = 0;
    const pending = [];
    const ADAPTER = {
      name: provider,
      getConversationKey: () => currentConvKey,
      resolveProjectIdentity: () => null,
    };
    const location = { get href() { return currentUrl; } };
    const runtimeAlive = () => true;
    const browserAccountNativeIdentity = async () => "opaque-account";
    const chatGptProjectCatalog = async () => [];
    const currentChatGptProjectFromCatalog = () => null;
    const sendBg = async (payload) => new Promise((resolve) => pending.push({ payload, resolve }));
    const ensureConversationHealth = async () => {};
    const chatGptConversationId = () => provider === "chatgpt" ? "6ad1c73f-a03c-83ea-a661-27a64edee2a0" : null;
    const registrationReadbackTimeouts = [];
    const fetchChatGptConversationSnapshot = async (timeoutMs = 6000) => {
      registrationReadbackTimeouts.push(timeoutMs);
      return { ok: routeAuthorized, userMessageId: messageIdAvailable ? "prior-user-message" : null };
    };
    // #623: the registration precondition proof now also accepts a provider
    // readback that proves the conversation is archived. A conversation the
    // current provider session cannot read at all stays unreadable here too,
    // so the other-account refusal below is unchanged.
    const fetchChatGptConversation = async () => (
      routeAuthorized && archivedConversation
        ? { ok: true, body: { is_archived: true } }
        : { ok: false, reason: "http-404" }
    );
    const refreshQueuedInsertStatus = () => {};
    const backfillCurrentChatGptContinuity = () => {};
    const restoreBrowserResultAssignment = () => {};
    const CONTEXT_PRESSURE = false;
    const usesOperationalHud = () => false;
    const refreshPageHud = () => {};
    let conversationHealth = null;
    let contextPressureRecord = null;
    let queuedInsertCount = 0;
    const removeQueuedInsertButton = () => {};
    ${registrationSource}
    return {
      register: registerCurrentConversation,
      pending,
      registrationReadbackTimeouts,
      setRoute(value) { currentConvKey = value; currentUrl = value; },
      state() {
        return {
          convKey: registeredConvKey,
          sessionRef: registeredBrowserSessionRef,
          generation: registeredBrowserGeneration,
          attempt: browserRegistrationAttempt,
        };
      },
    };
  `)(provider, routeAuthorized, messageIdAvailable);
}

async function flushRegistrationToSend(harness, expected = 1) {
  for (let i = 0; i < 24 && harness.pending.length < expected; i += 1) await Promise.resolve();
  assert.ok(harness.pending.length >= expected, "registration must reach background send");
}

test("canonical ChatGPT session recovery reuses one slugged Project alias instead of opening a duplicate tab", async () => {
  const conversationId = "6aa8f808-4a18-83e9-8919-ef5ed2acdfeb";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const canonical = `https://chatgpt.com/g/${projectId}/c/${conversationId}`;
  const slugged = `https://chatgpt.com/g/${projectId}-herdr-mcp/c/${conversationId}`;
  const scopes = new Map([[71, {
    provider: "chatgpt",
    projectId,
    observationGeneration: 17,
    accountRef: "br_account",
    spaceRef: "br_space",
  }]]);
  const harness = canonicalIdentityRecoveryHarness([{ id: 71, url: slugged }], scopes);
  const result = await harness.find("chatgpt", canonical, 17);
  assert.equal(result.ambiguous, false);
  assert.equal(result.target?.tabId, 71);
  assert.equal(result.target?.conversationId, conversationId);
  assert.equal(result.target?.projectId, projectId);
  assert.equal(result.target?.convKey, canonical);
  assert.equal(result.target?.observationGeneration, 17);
});

test("user recovers a Grok direct session | Given service-worker target cache is lost | When canonical recovery runs | Then only the Grok origin is queried and the exact existing tab is reused", async () => {
  const url = "https://grok.com/c/5fe91b62-b7f0-4e7a-8e4d-fac53208475b";
  const harness = grokCanonicalIdentityRecoveryHarness([{ id: 81, url }]);
  const result = await harness.find("grok", url, 7);
  assert.equal(result.ambiguous, false);
  assert.equal(result.target?.provider, "grok");
  assert.equal(result.target?.tabId, 81);
  assert.equal(result.target?.convKey, url);
  assert.deepEqual(harness.queryArgs, [{ url: ["https://grok.com/*"] }]);
});

test("canonical ChatGPT session recovery fails closed when slugged and unslugged aliases are both open", async () => {
  const conversationId = "6aa8f808-4a18-83e9-8919-ef5ed2acdfeb";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const canonical = `https://chatgpt.com/g/${projectId}/c/${conversationId}`;
  const slugged = `https://chatgpt.com/g/${projectId}-herdr-mcp/c/${conversationId}`;
  const scopes = new Map([
    [71, { provider: "chatgpt", projectId, observationGeneration: 17 }],
    [72, { provider: "chatgpt", projectId, observationGeneration: 17 }],
  ]);
  const harness = canonicalIdentityRecoveryHarness([
    { id: 71, url: slugged },
    { id: 72, url: canonical },
  ], scopes);
  const result = await harness.find("chatgpt", canonical, 17);
  assert.deepEqual(result, { target: null, ambiguous: true });
});

test("canonical ChatGPT session recovery rejects a stale browser scope generation", async () => {
  const conversationId = "6aa8f808-4a18-83e9-8919-ef5ed2acdfeb";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const canonical = `https://chatgpt.com/g/${projectId}/c/${conversationId}`;
  const slugged = `https://chatgpt.com/g/${projectId}-herdr-mcp/c/${conversationId}`;
  const scopes = new Map([[71, {
    provider: "chatgpt",
    projectId,
    observationGeneration: 16,
  }]]);
  const harness = canonicalIdentityRecoveryHarness([{ id: 71, url: slugged }], scopes);
  const result = await harness.find("chatgpt", canonical, 17);
  assert.deepEqual(result, { target: null, ambiguous: false });
});

test("ChatGPT session.create anchors to the exact source session window across matching Project windows", async () => {
  const sourceSessionRef = "br_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const harness = createAnchorHarness({
    tabs: [
      { id: 71, windowId: 11, url: "https://chatgpt.com/c/other-conv" },
      { id: 72, windowId: 22, url: "https://chatgpt.com/c/source-conv" },
    ],
    scopes: [
      [71, { provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space", observationGeneration: 17 }],
      [72, { provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space", observationGeneration: 17 }],
    ],
    targets: [[sourceSessionRef, {
      provider: "chatgpt",
      tabId: 72,
      conversationId: "source-conv",
      observationGeneration: 17,
    }]],
  });
  const result = await harness.resolve({
    provider: "chatgpt",
    accountRef: "br_account",
    spaceRef: "br_space",
    expectedGeneration: 17,
    sourceSessionRef,
  });
  assert.deepEqual(result, { windowId: 22, unavailable: false, reason: "source_session" });
  assert.deepEqual(harness.recoverCalls, []);
});

test("ChatGPT session.create recovers instead of trusting a stale cached source tab route", async () => {
  const sourceSessionRef = "br_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const harness = createAnchorHarness({
    tabs: [
      { id: 71, windowId: 11, url: "https://chatgpt.com/c/source-conv" },
      { id: 72, windowId: 22, url: "https://chatgpt.com/g/g-p-project/project" },
    ],
    targets: [[sourceSessionRef, {
      provider: "chatgpt",
      tabId: 72,
      conversationId: "source-conv",
      observationGeneration: 17,
    }]],
    recovered: {
      target: {
        provider: "chatgpt",
        tabId: 71,
        conversationId: "source-conv",
        observationGeneration: 17,
      },
      observedGeneration: 17,
      ambiguous: false,
    },
  });
  const result = await harness.resolve({
    provider: "chatgpt",
    accountRef: "br_account",
    spaceRef: "br_space",
    expectedGeneration: 17,
    sourceSessionRef,
  });
  assert.deepEqual(result, { windowId: 11, unavailable: false, reason: "source_session" });
  assert.deepEqual(harness.recoverCalls, [{ sessionRef: sourceSessionRef, expectedGeneration: 17 }]);
});

test("user keeps exact Project affinity | Given the same authorized Project is open in multiple windows | When session.create needs a host window | Then it deterministically selects one exact-scope window", async () => {
  const harness = createAnchorHarness({
    tabs: [
      { id: 71, windowId: 11 },
      { id: 72, windowId: 22 },
    ],
    scopes: [
      [71, { provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space", observationGeneration: 17 }],
      [72, { provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space", observationGeneration: 17 }],
    ],
  });
  const result = await harness.resolve({
    provider: "chatgpt",
    accountRef: "br_account",
    spaceRef: "br_space",
    expectedGeneration: 17,
  });
  assert.deepEqual(result, { windowId: 11, unavailable: false, reason: "exact_scope_window" });
});

test("user can fan out after source route drift | Given the registered source tab is unavailable but exact account Project generation scope remains | When session.create resolves its anchor | Then it uses the exact scope without reusing a worker tab", async () => {
  const sourceSessionRef = "br_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
  const harness = createAnchorHarness({
    tabs: [
      { id: 71, windowId: 22, url: "https://chatgpt.com/c/worker-a" },
      { id: 72, windowId: 11, url: "https://chatgpt.com/c/worker-b" },
    ],
    scopes: [
      [71, {
        provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space",
        observationGeneration: 17, executionState: "generating",
      }],
      [72, {
        provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space",
        observationGeneration: 17, executionState: "generating",
      }],
    ],
  });
  const result = await harness.resolve({
    provider: "chatgpt",
    accountRef: "br_account",
    spaceRef: "br_space",
    expectedGeneration: 17,
    sourceSessionRef,
  });
  assert.deepEqual(result, { windowId: 11, unavailable: false, reason: "source_scope_window" });
  assert.deepEqual(harness.recoverCalls, [{ sessionRef: sourceSessionRef, expectedGeneration: 17 }]);
});

test("ChatGPT session.create without source affinity keeps single-window compatibility", async () => {
  const harness = createAnchorHarness({
    tabs: [
      { id: 71, windowId: 11 },
      { id: 72, windowId: 11 },
    ],
    scopes: [
      [71, { provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space", observationGeneration: 17 }],
      [72, { provider: "chatgpt", accountRef: "br_account", spaceRef: "br_space", observationGeneration: 17 }],
    ],
  });
  const result = await harness.resolve({
    provider: "chatgpt",
    accountRef: "br_account",
    spaceRef: "br_space",
    expectedGeneration: 17,
  });
  assert.deepEqual(result, { windowId: 11, unavailable: false, reason: "unique_scope_window" });
});

test("archive cleanup closes only the exact ChatGPT tab after proven archive reaches the same Project home", async () => {
  const harness = archiveCleanupHarness({
    tabUrl: "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978-herdr-mcp/project",
  });
  const appliedEvidence = {
    command_accepted: true,
    resource_available: true,
    rejected: false,
    stable_resource_ref_observed: true,
    lifecycle_observed: true,
  };
  assert.equal(harness.shouldCloseArchivedChatGptTab(
    "herdr_mcp.browser_session.archive",
    appliedEvidence,
    "chatgpt",
    harness.projectId,
  ), true);
  const result = await harness.closeArchivedChatGptTabAfterProjectHome({
    tabId: harness.tabId,
    sessionRef: harness.sessionRef,
    expectedGeneration: harness.generation,
    projectId: harness.projectId,
    timeoutMs: 0,
  });
  assert.deepEqual(result, { closed: true, reason: "archived_project_home" });
  assert.deepEqual(harness.removeCalls, [harness.tabId]);
  assert.equal(harness.tabs.has(harness.tabId), false);
  assert.equal(harness.browserSessionTargets.has(harness.sessionRef), false);
  assert.equal(harness.browserTabScopes.has(harness.tabId), false);
});

test("archive cleanup keeps the tab when archive is uncertain or the exact Project home is not proven", async () => {
  const conversationHarness = archiveCleanupHarness({
    tabUrl: "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978/c/still-open",
  });
  const uncertainEvidence = {
    command_accepted: true,
    resource_available: true,
    rejected: false,
    stable_resource_ref_observed: true,
    lifecycle_observed: false,
  };
  assert.equal(conversationHarness.shouldCloseArchivedChatGptTab(
    "herdr_mcp.browser_session.archive",
    uncertainEvidence,
    "chatgpt",
    conversationHarness.projectId,
  ), false);
  const stillConversation = await conversationHarness.closeArchivedChatGptTabAfterProjectHome({
    tabId: conversationHarness.tabId,
    sessionRef: conversationHarness.sessionRef,
    expectedGeneration: conversationHarness.generation,
    projectId: conversationHarness.projectId,
    timeoutMs: 0,
  });
  assert.deepEqual(stillConversation, { closed: false, reason: "project_home_not_observed" });
  assert.deepEqual(conversationHarness.removeCalls, []);

  const wrongProjectHarness = archiveCleanupHarness({
    tabUrl: "https://chatgpt.com/g/g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-other/project",
  });
  const wrongProject = await wrongProjectHarness.closeArchivedChatGptTabAfterProjectHome({
    tabId: wrongProjectHarness.tabId,
    sessionRef: wrongProjectHarness.sessionRef,
    expectedGeneration: wrongProjectHarness.generation,
    projectId: wrongProjectHarness.projectId,
    timeoutMs: 0,
  });
  assert.deepEqual(wrongProject, { closed: false, reason: "wrong_project" });
  assert.deepEqual(wrongProjectHarness.removeCalls, []);
});

test("archive cleanup restores a proven archived Project tab from ChatGPT root before closing", async () => {
  const harness = archiveCleanupHarness({
    tabUrl: "https://chatgpt.com/",
  });
  const result = await harness.closeArchivedChatGptTabAfterProjectHome({
    tabId: harness.tabId,
    sessionRef: harness.sessionRef,
    expectedGeneration: harness.generation,
    projectId: harness.projectId,
    timeoutMs: 0,
  });
  assert.deepEqual(harness.updateCalls, [{
    id: harness.tabId,
    update: { url: `https://chatgpt.com/g/${harness.projectId}` },
  }]);
  assert.deepEqual(result, { closed: true, reason: "archived_project_home" });
  assert.deepEqual(harness.removeCalls, [harness.tabId]);
  assert.equal(harness.tabs.has(harness.tabId), false);
});

test("archive cleanup is exact-generation fenced and duplicate close attempts are idempotent", async () => {
  const mismatched = archiveCleanupHarness({
    tabUrl: "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978/project",
    target: {
      provider: "chatgpt",
      tabId: 41,
      projectId: "g-p-6a89c078669481918c8eb70fdfd3d978",
      observationGeneration: 8,
    },
  });
  const fenced = await mismatched.closeArchivedChatGptTabAfterProjectHome({
    tabId: mismatched.tabId,
    sessionRef: mismatched.sessionRef,
    expectedGeneration: mismatched.generation,
    projectId: mismatched.projectId,
    timeoutMs: 0,
  });
  assert.deepEqual(fenced, { closed: false, reason: "session_identity_changed" });
  assert.deepEqual(mismatched.removeCalls, []);

  const duplicate = archiveCleanupHarness({
    tabUrl: "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978/project",
  });
  const [first, second] = await Promise.all([
    duplicate.closeArchivedChatGptTabAfterProjectHome({
      tabId: duplicate.tabId,
      sessionRef: duplicate.sessionRef,
      expectedGeneration: duplicate.generation,
      projectId: duplicate.projectId,
      timeoutMs: 0,
    }),
    duplicate.closeArchivedChatGptTabAfterProjectHome({
      tabId: duplicate.tabId,
      sessionRef: duplicate.sessionRef,
      expectedGeneration: duplicate.generation,
      projectId: duplicate.projectId,
      timeoutMs: 0,
    }),
  ]);
  assert.equal(first.closed || second.closed, true);
  assert.deepEqual(duplicate.removeCalls, [duplicate.tabId]);
});

test("service-worker recovery rebuilds exactly one stable session target without page mutation", async () => {
  const sessionRef = "br_session_recovery";
  const { recover, browserSessionTargets } = recoveryHarness([{
    id: 41,
    url: "https://chatgpt.com/c/recovery-1",
    live: {
      convKey: "https://chatgpt.com/c/recovery-1",
      url: "https://chatgpt.com/c/recovery-1",
      site: "chatgpt",
      browserSessionRef: sessionRef,
      browserGeneration: 7,
    },
  }]);

  const recovered = await recover(sessionRef, 7);
  assert.equal(recovered.ambiguous, false);
  assert.equal(recovered.observedGeneration, 7);
  assert.equal(recovered.target?.tabId, 41);
  assert.equal(recovered.target?.conversationId, "recovery-1");
  assert.equal(recovered.target?.observationGeneration, 7);
  assert.deepEqual(browserSessionTargets.get(sessionRef), recovered.target);
});

test("service-worker recovery fails closed when the same logical session is open twice", async () => {
  const sessionRef = "br_duplicate_session";
  const live = {
    convKey: "https://chatgpt.com/c/duplicate",
    url: "https://chatgpt.com/c/duplicate",
    site: "chatgpt",
    browserSessionRef: sessionRef,
    browserGeneration: 7,
  };
  const { recover, browserSessionTargets } = recoveryHarness([
    { id: 51, url: live.url, live },
    { id: 52, url: live.url, live },
  ]);

  const recovered = await recover(sessionRef, 7);
  assert.equal(recovered.target, null);
  assert.equal(recovered.ambiguous, true);
  assert.equal(browserSessionTargets.has(sessionRef), false);
});

test("service-worker recovery reports a newer generation instead of reusing a stale target", async () => {
  const sessionRef = "br_stale_session";
  const { recover, browserSessionTargets } = recoveryHarness([{
    id: 61,
    url: "https://chatgpt.com/c/stale",
    live: {
      convKey: "https://chatgpt.com/c/stale",
      url: "https://chatgpt.com/c/stale",
      site: "chatgpt",
      browserSessionRef: sessionRef,
      browserGeneration: 8,
    },
  }]);

  const recovered = await recover(sessionRef, 7);
  assert.equal(recovered.target, null);
  assert.equal(recovered.ambiguous, false);
  assert.equal(recovered.observedGeneration, 8);
  assert.equal(browserSessionTargets.has(sessionRef), false);
});

test("user recovers an exact browser session | Given another supported tab never answers identity probing | When service-worker target recovery scans the browser | Then the exact live session is returned without waiting on the stalled tab", async () => {
  const sessionRef = "br_exact";
  const generation = 17;
  const { recover } = recoveryHarness([
    {
      id: 71,
      url: "https://chatgpt.com/c/exact",
      live: {
        convKey: "https://chatgpt.com/c/exact",
        url: "https://chatgpt.com/c/exact",
        site: "chatgpt",
        browserSessionRef: sessionRef,
        browserGeneration: generation,
      },
    },
    {
      id: 72,
      url: "https://chatgpt.com/c/unrelated",
      hang: true,
    },
  ]);

  const recovered = await recover(sessionRef, generation);
  assert.equal(recovered.ambiguous, false);
  assert.equal(recovered.target?.tabId, 71);
  assert.equal(recovered.target?.conversationId, "exact");
});

test("user recovers the requested provider session | Given an unrelated provider tab is stalled | When exact service-worker recovery runs | Then only the requested provider origin is scanned", async () => {
  const sessionRef = "br_claude_exact";
  const generation = 19;
  const { recover, queryArgs } = recoveryHarness([
    {
      id: 81,
      url: "https://chatgpt.com/c/stalled",
      hang: true,
    },
    {
      id: 82,
      url: "https://claude.ai/chat/claude-exact",
      live: {
        convKey: "https://claude.ai/chat/claude-exact",
        url: "https://claude.ai/chat/claude-exact",
        site: "claude",
        browserSessionRef: sessionRef,
        browserGeneration: generation,
      },
    },
  ]);

  const recovered = await recover(sessionRef, generation, "claude");
  assert.equal(recovered.ambiguous, false);
  assert.equal(recovered.target?.provider, "claude");
  assert.equal(recovered.target?.tabId, 82);
  assert.equal(recovered.target?.conversationId, "claude-exact");
  assert.deepEqual(queryArgs, [{ url: ["https://claude.ai/*"] }]);
});

test("page identity handshake lazily recovers only opaque Browser Registry identity", () => {
  const identitySegment = wakeSource.slice(
    wakeSource.indexOf('if (msg?.type === "h2w_get_convkey")'),
    wakeSource.indexOf('if (msg?.type === "h2w_snapshot_turn")'),
  );
  assert.match(identitySegment, /registerCurrentConversation\("identity-recovery", \{ refreshObservation \}\)/);
  assert.match(identitySegment, /return true;/);
  assert.match(identitySegment, /const identityMatchesRoute = Boolean\(convKey && registeredConvKey === convKey\)/);
  assert.doesNotMatch(identitySegment, /accountNativeIdentity|email|userId/i);
});

test("user keeps the ordinary ChatGPT submit path bounded | Given a ready composer | When fallback ordering is inspected | Then MAIN-world send-button click precedes isolated-world fallbacks", () => {
  const submitStart = wakeSource.indexOf("async function submit() {");
  const submitEnd = wakeSource.indexOf("// ---- Auto-allow", submitStart);
  const submitSegment = wakeSource.slice(submitStart, submitEnd);
  assert.match(submitSegment, /await submitMainWorld\(selector\)/);
  assert.match(submitSegment, /ADAPTER\.name === "chatgpt" && ADAPTER\.inputHasContent\(\)/);
  assert.doesNotMatch(submitSegment, /ADAPTER\.name === "chatgpt" && attempt === 0/);
  const mainFallbackStart = submitSegment.indexOf("const mainSubmit = selector ? await submitMainWorld(selector) : null;");
  const mainFallbackEnd = submitSegment.indexOf("const baseline = captureSubmitAckBaseline(btn);", mainFallbackStart);
  assert.ok(mainFallbackStart >= 0 && mainFallbackEnd > mainFallbackStart, "MAIN submit fallback must remain bounded");
  assert.doesNotMatch(submitSegment.slice(mainFallbackStart, mainFallbackEnd), /return false;/);
  assert.match(submitSegment.slice(mainFallbackStart, mainFallbackEnd), /waitForSubmitAck\(mainBaseline, 4000\)/);
  const clickIndex = submitSegment.indexOf("btn.click();", mainFallbackEnd);
  const enterIndex = submitSegment.indexOf("dispatchEnterSubmit(el)", clickIndex);
  assert.ok(clickIndex > mainFallbackEnd && enterIndex > clickIndex, "DOM click and Enter remain ordered fallbacks");

  const ackStart = wakeSource.indexOf("function submitWasAccepted(baseline) {");
  const ackEnd = wakeSource.indexOf("async function waitForSubmitAck", ackStart);
  const ackSegment = wakeSource.slice(ackStart, ackEnd);
  assert.match(ackSegment, /ADAPTER\.name !== "chatgpt"\) return !ADAPTER\.inputHasContent\(\)/);
  assert.doesNotMatch(ackSegment, /if \(!ADAPTER\.inputHasContent\(\)\) return true/);
  // A URL change is no longer acceptance on its own, and the 120-character
  // prefix overlap is gone: only exact canonical text equality counts.
  assert.doesNotMatch(ackSegment, /location\.href !== baseline\.href/);
  assert.match(ackSegment, /providerUserTextMatchesSubmitted\(latestText, baseline\)/);
  assert.doesNotMatch(ackSegment, /slice\(0, 120\)/);
  assert.doesNotMatch(ackSegment, /baseline\?\.generating|isComposerGenerating\(\)/);
  assert.doesNotMatch(ackSegment, /sendButton\.isConnected|isSendButton\(baseline\.sendButton\)/);
});

test("terminal stale session reservations do not block ordinary browser identity recovery", () => {
  const registerStart = backgroundSource.indexOf('if (msg?.type === "h2w_register")');
  const registerEnd = backgroundSource.indexOf('if (msg?.type === "h2w_insert_main")', registerStart);
  const segment = backgroundSource.slice(registerStart, registerEnd);
  for (const code of [
    "browser_session_reservation_not_found",
    "browser_session_reservation_not_pending",
    "browser_session_reservation_expired",
    "stale_capability_generation",
  ]) {
    assert.match(segment, new RegExp(code));
  }
  assert.match(segment, /reservationRef:\s*null/);
  assert.doesNotMatch(segment, /browser_session_materialization_conflict[\s\S]*reservationRef:\s*null/);
});

test("user keeps provider-specific Project resolution inside the adapter | Given one exact conversation key | When registration resolves provider scope | Then it delegates that key without provider branching", async () => {
  const project = {
    id: "01a0606c-0d44-773b-b0b5-f4ed8ebf78c4",
    name: "herdr-mcp",
    key: "https://claude.ai/project/01a0606c-0d44-773b-b0b5-f4ed8ebf78c4",
  };
  const harness = projectIdentityDelegationHarness(project);
  assert.deepEqual(await harness.observe(harness.convKey), project);
  assert.deepEqual(harness.calls, [harness.convKey]);
});

test("user rejects a stale other-account ChatGPT conversation | Given a previous account's tab whose conversation is unreadable in the current provider session | When Browser Registry registration runs | Then nothing is registered and a real provider user-message ID is required", async () => {
  const url = "https://chatgpt.com/g/g-p-6ab246bef27c81918744ac4fc330dac2/c/6ab474db-ced0-83ec-9a37-cd6b4e183d96";
  const denied = registrationHarness(url, { provider: "chatgpt", routeAuthorized: false });
  const deniedAttempt = denied.register("account-switched");
  for (let i = 0; i < 20; i += 1) await Promise.resolve();
  // A refusal may send the identity-clear message; only h2w_register counts here.
  const registrations = (harness) => harness.pending
    .filter((send) => send.payload?.type === "h2w_register").length;
  assert.equal(registrations(denied), 0, "unreadable previous-account conversation must never be registered");
  assert.equal(await deniedAttempt, null);

  const empty = registrationHarness(url, { provider: "chatgpt", routeAuthorized: true, messageIdAvailable: false });
  const emptyAttempt = empty.register("empty-provider-snapshot");
  for (let i = 0; i < 20; i += 1) await Promise.resolve();
  const emptyPublished = registrations(empty);
  for (const pending of empty.pending) pending.resolve(null);
  await emptyAttempt;
  assert.equal(emptyPublished, 0, "HTTP success without a real user-message ID cannot associate another account's conversation");

  const valid = registrationHarness(url, { provider: "chatgpt", routeAuthorized: true });
  const started = valid.register("current-account");
  await flushRegistrationToSend(valid);
  assert.equal(valid.pending.length, 1);
  assert.deepEqual(valid.registrationReadbackTimeouts, [6000],
    "account validation should use the existing bounded provider readback budget");
  valid.pending[0].resolve({ browser_session_ref: "br_verified", browser_generation: 9, bound: true });
  await started;
  assert.equal(valid.state().sessionRef, "br_verified");
});

test("conversation registration fences route changes before and after async background registration", () => {
  const send = registrationSource.indexOf("const response = await sendBg({");
  const fences = [...registrationSource.matchAll(/registrationAttempt !== browserRegistrationAttempt \|\| ADAPTER\.getConversationKey\(\) !== convKey/g)].map((match) => match.index);
  assert.equal(fences.length, 2, "registration must fence route drift on both sides of sendBg");
  assert.ok(fences[0] < send, "route drift during account lookup must stop before registration send");
  assert.ok(fences[1] > send, "stale registration response must not overwrite the current route identity");
});

test("user shares one in-flight registration per conversation | Given concurrent same-route registration callers | When both callers await | Then exactly one h2w_register is sent and both receive the same result", async () => {
  const harness = registrationHarness();
  const first = harness.register("first");
  const second = harness.register("second");
  await flushRegistrationToSend(harness);
  assert.equal(harness.pending.length, 1, "concurrent same-route callers must not start a second attempt");

  harness.pending[0].resolve({ browser_session_ref: "br_one", browser_generation: 9, bound: false });
  const [firstResult, secondResult] = await Promise.all([first, second]);
  assert.equal(firstResult, secondResult, "both callers share the same registration result");
  assert.equal(firstResult?.browser_session_ref, "br_one");
  assert.deepEqual(harness.state(), {
    convKey: "https://claude.ai/chat/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
    sessionRef: "br_one",
    generation: 9,
    attempt: 1,
  });
});

test("A to B to A registration cannot resurrect an older A response", async () => {
  const a = "https://claude.ai/chat/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
  const b = "https://claude.ai/chat/bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
  const harness = registrationHarness(a);

  const oldA = harness.register("old-a");
  await flushRegistrationToSend(harness);
  harness.setRoute(b);
  const pendingB = harness.register("b");
  await flushRegistrationToSend(harness, 2);
  harness.setRoute(a);
  const newA = harness.register("new-a");
  await flushRegistrationToSend(harness, 3);
  assert.equal(harness.pending.length, 3);

  harness.pending[2].resolve({ browser_session_ref: "br_a_new", browser_generation: 12, bound: false });
  await newA;
  harness.pending[0].resolve({ browser_session_ref: "br_a_old", browser_generation: 10, bound: false });
  harness.pending[1].resolve({ browser_session_ref: "br_b_late", browser_generation: 11, bound: false });
  await Promise.all([oldA, pendingB]);
  assert.equal(harness.state().convKey, a);
  assert.equal(harness.state().sessionRef, "br_a_new");
  assert.equal(harness.state().generation, 12);
});

test("user Given unavailable browser actuation When the content script rejects it Then the exact machine reason is returned", async () => {
  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const commandStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", commandStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart, "browser evidence helpers must remain extractable");
  assert.ok(commandStart >= 0 && commandEnd > commandStart, "browser actuation command must remain extractable");
  const evidenceSource = wakeSource.slice(evidenceStart, evidenceEnd);
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  assert.ok(baselineHelperStart >= 0 && baselineHelperStart < commandStart,
    "the baseline enum classifier must accompany the isolated command");
  const commandSource = wakeSource.slice(baselineHelperStart, commandEnd);

  function makeActuator(ctx = {}) {
    return new Function("ctx", `
      const adapterName = ctx.adapterName || "chatgpt";
      const capabilities = adapterName === "chatgpt"
        ? {
            browserActuation: true,
            stopGeneration: true,
            sessionCreate: true,
            sessionOpen: true,
            chatModeGuard: true,
          }
        : (["gemini", "claude", "grok"].includes(adapterName)
          ? { browserActuation: true, stopGeneration: true }
          : {});
      const ADAPTER = {
        name: adapterName,
        capabilities,
        prepareBrowserActuation: async () => ({ ok: true, switched: false }),
        getConversationKey: () => ctx.currentConvKey || "conv-current",
        getCanonicalConversationUrl: () => ctx.canonicalObserved === false ? "" : "https://chatgpt.com/c/current",
      };
      const chatGptConversationId = () => "current";
      const sessionStorage = {
        setItem: () => { if (ctx.storageFails) throw new Error("storage unavailable"); },
        removeItem: () => {},
      };
      const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
      let registeredBrowserSessionRef = ctx.registeredSessionRef || "br_${"a".repeat(64)}";
      let registeredBrowserGeneration = ctx.registeredGeneration || 17;
      let registeredConvKey = ctx.registeredConvKey || "conv-current";
      const providerCanonicalConversationObserved = () => ctx.canonicalObserved !== false;
      const document = { hidden: ctx.hidden === true };
      ${evidenceSource}
      ${commandSource}
      return performBrowserActuationCommand;
    `)(ctx);
  }

  const cases = [
    {
      name: "unsupported provider context",
      ctx: { adapterName: "z.ai" },
      command: { operation: "herdr_mcp.browser_dispatch.submit", expected_generation: 17 },
      reason: "browser_actuation_context_unavailable",
    },
    {
      name: "non-ChatGPT session.open",
      ctx: { adapterName: "gemini" },
      command: { operation: "herdr_mcp.browser_session.open", expected_generation: 17 },
      reason: "browser_open_provider_unavailable",
    },
    {
      name: "wrong session",
      ctx: {},
      command: { operation: "herdr_mcp.browser_session.open", expected_generation: 17, params: { session_ref: "br_" + "b".repeat(64) } },
      reason: "browser_open_session_unavailable",
    },
    {
      name: "generation drift",
      ctx: { registeredSessionRef: "br_" + "b".repeat(64), registeredGeneration: 18 },
      command: { operation: "herdr_mcp.browser_session.open", expected_generation: 17, params: { session_ref: "br_" + "b".repeat(64) } },
      reason: "browser_open_generation_unavailable",
    },
    {
      name: "conversation drift",
      ctx: { registeredSessionRef: "br_" + "b".repeat(64), registeredConvKey: "conv-old", currentConvKey: "conv-current" },
      command: { operation: "herdr_mcp.browser_session.open", expected_generation: 17, params: { session_ref: "br_" + "b".repeat(64) } },
      reason: "browser_open_conversation_unavailable",
    },
    {
      name: "canonical URL unavailable",
      ctx: { registeredSessionRef: "br_" + "b".repeat(64), canonicalObserved: false },
      command: { operation: "herdr_mcp.browser_session.open", expected_generation: 17, params: { session_ref: "br_" + "b".repeat(64) } },
      reason: "browser_open_canonical_url_unavailable",
    },
    {
      name: "hidden page",
      ctx: { registeredSessionRef: "br_" + "b".repeat(64), hidden: true },
      command: { operation: "herdr_mcp.browser_session.open", expected_generation: 17, params: { session_ref: "br_" + "b".repeat(64) } },
      reason: "browser_open_page_hidden",
    },
    {
      name: "invalid create reservation",
      ctx: {},
      command: { operation: "herdr_mcp.browser_session.create", expected_generation: 17, params: { reservation_ref: "invalid" } },
      reason: "browser_create_reservation_invalid",
    },
    {
      name: "create reservation storage unavailable",
      ctx: { storageFails: true },
      command: { operation: "herdr_mcp.browser_session.create", expected_generation: 17, params: { reservation_ref: "bsr_" + "c".repeat(64) } },
      reason: "browser_create_reservation_storage_unavailable",
    },
  ];

  for (const item of cases) {
    const result = await makeActuator(item.ctx)(item.command);
    assert.equal(result.resource_available, false, item.name);
    assert.equal(result.command_accepted, false, item.name);
    assert.equal(result.result?.error, item.reason, item.name);
  }
});

test("user can stop a live answer | Given an explicit visible stop control while the generic turn probe lags | When stop is requested | Then Herdr clicks once and verifies the stopped postcondition", async () => {
  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const commandStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", commandStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart);
  assert.ok(commandStart >= 0 && commandEnd > commandStart);
  const evidenceSource = wakeSource.slice(evidenceStart, evidenceEnd);
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  assert.ok(baselineHelperStart >= 0 && baselineHelperStart < commandStart,
    "the baseline enum classifier must accompany the isolated command");
  const commandSource = wakeSource.slice(baselineHelperStart, commandEnd);
  const ctx = { clicked: false };
  const act = new Function("ctx", `
    const stopButton = {
      disabled: false,
      getAttribute: (name) => name === "aria-disabled" ? "false" : null,
      click: () => { ctx.clicked = true; },
    };
    const ADAPTER = {
      name: "chatgpt",
      capabilities: { browserActuation: true, stopGeneration: true },
      getConversationKey: () => "conv-current",
      getCanonicalConversationUrl: () => "https://chatgpt.com/c/current",
      getStopButtonCandidates: () => ctx.clicked ? [] : [stopButton],
      elementVisible: () => true,
    };
    const chatGptConversationId = () => "current";
    const sessionStorage = { setItem: () => {}, removeItem: () => {} };
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
    let registeredBrowserSessionRef = "br_${"a".repeat(64)}";
    let registeredBrowserGeneration = 17;
    let registeredConvKey = "conv-current";
    const providerCanonicalConversationObserved = () => true;
    const document = { hidden: false };
    const isTurnInProgress = () => false;
    const wait = async () => {};
    ${evidenceSource}
    ${commandSource}
    return performBrowserActuationCommand;
  `)(ctx);

  const result = await act({
    operation: "herdr_mcp.browser_dispatch.stop",
    expected_generation: 17,
    params: {},
  });
  assert.equal(ctx.clicked, true);
  assert.equal(result.command_accepted, true);
  assert.equal(result.generation_owner, 17);
  assert.equal(result.generation_status_observed, true);
  assert.equal(result.generation_stopped, true);
});

test("user never duplicates a Browser Actuation submit | Given ChatGPT acknowledgement is delayed | When Herdr submits once | Then one Enter submit is attempted and uncertain delivery never falls through to another submit", async () => {
  const start = wakeSource.indexOf("  async function submitBrowserActuationOnce(");
  const end = wakeSource.indexOf("  // ---- Submission ----", start);
  assert.ok(start >= 0 && end > start, "bounded Browser Actuation submit helper must remain extractable");
  const helperSource = wakeSource.slice(start, end);

  async function run({ busy = false, ack = false } = {}) {
    const ctx = { busy, ack, clicks: 0, mainSubmits: 0, enterSubmits: 0 };
    ctx.input = { innerText: "next turn" };
    ctx.button = {
      disabled: false,
      click() { ctx.clicks += 1; },
    };
    const submitOnce = new Function("ctx", `
      const isComposerGenerating = () => ctx.busy;
      const ADAPTER = {
        name: "chatgpt",
        needsMainWorldInsert: true,
        inputHasContent: () => true,
        getInputEl: () => ctx.input,
        getWatchMainWorldSelector: () => "#prompt-textarea",
      };
      const wait = async () => {};
      const findSendButton = () => ctx.button;
      const isSendButton = (button) => Boolean(button) && button.disabled !== true;
      const captureSubmitAckBaseline = () => ({});
      const waitForSubmitAck = async () => ctx.ack;
      const submitMainWorld = async () => {
        ctx.mainSubmits += 1;
        return { ok: true, submitted: true };
      };
      const dispatchEnterSubmit = () => { ctx.enterSubmits += 1; };
      ${helperSource}
      return submitBrowserActuationOnce;
    `)(ctx);
    return {
      result: await submitOnce(),
      clicks: ctx.clicks,
      mainSubmits: ctx.mainSubmits,
      enterSubmits: ctx.enterSubmits,
    };
  }

  const delayed = await run({ ack: false });
  assert.equal(delayed.enterSubmits, 1);
  assert.equal(delayed.mainSubmits, 0);
  assert.equal(delayed.clicks, 0);
  assert.equal(delayed.result.ok, false);
  assert.equal(delayed.result.attempted, true);
  assert.equal(delayed.result.uncertain, true);

  const accepted = await run({ ack: true });
  assert.equal(accepted.enterSubmits, 1);
  assert.equal(accepted.mainSubmits, 0);
  assert.equal(accepted.clicks, 0);
  assert.equal(accepted.result.ok, true);
  assert.equal(accepted.result.attempted, true);

  const busy = await run({ busy: true });
  assert.equal(busy.enterSubmits, 0);
  assert.equal(busy.mainSubmits, 0);
  assert.equal(busy.clicks, 0);
  assert.equal(busy.result.ok, false);
  assert.equal(busy.result.attempted, false);
});

test("user keeps an unconfirmed ChatGPT submit fail-closed | Given one dispatch or fresh-create attempt cannot be proven | When Browser Actuation returns | Then it stays uncertain without replaying or dropping the create reservation", async () => {
  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const commandStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", commandStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart);
  assert.ok(commandStart >= 0 && commandEnd > commandStart);
  const evidenceSource = wakeSource.slice(evidenceStart, evidenceEnd);
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  assert.ok(baselineHelperStart >= 0 && baselineHelperStart < commandStart,
    "the baseline enum classifier must accompany the isolated command");
  const commandSource = wakeSource.slice(baselineHelperStart, commandEnd);
  const ctx = {
    snapshotTimeouts: [],
    wakeArgs: [],
    reservationWrites: [],
    reservationRemovals: 0,
    now: 0,
    delivered: false,
    submitted: false,
    serverAssistantProgressOnly: false,
    baselineAvailable: true,
  };

  const act = new Function("ctx", `
    const ADAPTER = {
      name: "chatgpt",
      capabilities: {
        browserActuation: true,
        sessionCreate: true,
        chatModeGuard: true,
      },
      prepareBrowserActuation: async () => ({ ok: true, switched: false }),
      getConversationKey: () => "https://chatgpt.com/c/current",
      getCanonicalConversationUrl: () => "https://chatgpt.com/c/current",
      getInputEl: () => ({}),
      inputHasContent: () => false,
      getMessageSnapshot: () => ({}),
    };
    const chatGptConversationId = () => "current";
    const sessionStorage = {
      setItem: (key, value) => ctx.reservationWrites.push([key, value]),
      removeItem: () => { ctx.reservationRemovals += 1; },
    };
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
    let registeredBrowserSessionRef = "br_${"a".repeat(64)}";
    let registeredBrowserGeneration = 17;
    let registeredConvKey = "https://chatgpt.com/c/current";
    const currentHerdrRequiredApps = () => ["herdr"];
    const providerCanonicalConversationObserved = () => true;
    const document = { hidden: false };
    const isTurnInProgress = () => ctx.delivered && ctx.submitted && !ctx.serverAssistantProgressOnly;
    const runtimeAlive = () => true;
    const Date = { now: () => ctx.now };
    const wait = async () => { ctx.now += 1000; };
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    const fetchChatGptConversationSnapshot = async (timeoutMs) => {
      ctx.snapshotTimeouts.push(timeoutMs);
      return ctx.delivered
        ? (ctx.submitted
          ? { ok: true, userMessageId: "new-user-message", userText: "next turn", messageId: "new-assistant" }
          : { ok: true, userMessageId: "prior-user-message", userText: "prior turn", messageId: "prior-assistant" })
        : (ctx.baselineAvailable
          ? { ok: true, userMessageId: "prior-user-message", userText: "prior turn", messageId: "prior-assistant" }
          : { ok: false });
    };
    const performWake = async (args) => {
      ctx.wakeArgs.push(args);
      ctx.submitted = true;
      return { ok: false, attempted: true, uncertain: true, error: "submit-unconfirmed" };
    };
    const providerMessageSnapshot = () => ({ messageId: null, text: "", count: 0 });
    const exactDomAcceptedUserMessageRef = () => null;
    const providerUserTextMatchesSubmitted = (value, baseline) => value === baseline.messageText;
    const providerAcceptanceDigests = async () => ({ accepted_user_text_sha256: "a".repeat(64) });
    const acceptedDispatchAssignments = new Map();
    ${evidenceSource}
    ${commandSource}
    return performBrowserActuationCommand;
  `)(ctx);

  const result = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { message: "next turn", required_apps: [] },
  });

  assert.equal(ctx.wakeArgs[0].browserActuation, true);
  assert.ok(ctx.snapshotTimeouts.length > 1, "unconfirmed submit continues bounded readback");
  assert.ok(ctx.snapshotTimeouts.every((ms) => ms === 3000), "dispatch allows bounded provider readback latency");
  const firstReadbacks = ctx.snapshotTimeouts.length;
  assert.equal(result.command_accepted, true);
  assert.equal(result.rejected, false);
  assert.equal(result.accepted_message_observed, false);
  assert.equal(result.generation_owner, null);

  const reservationRef = "bsr_" + "c".repeat(64);
  const create = await act({
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      reservation_ref: reservationRef,
      message: "first worker turn",
      required_apps: [],
    },
  });

  assert.equal(ctx.wakeArgs[1].browserActuation, true);
  assert.ok(ctx.snapshotTimeouts.length > firstReadbacks + 1, "unconfirmed create also continues bounded readback");
  assert.ok(ctx.snapshotTimeouts.slice(firstReadbacks).every((ms) => ms === 1200));
  assert.equal(create.command_accepted, true);
  assert.equal(create.rejected, false);
  assert.equal(create.stable_resource_ref_observed, false);
  assert.deepEqual(ctx.reservationWrites, [["herdrBrowserSessionReservationV1", reservationRef]]);
  assert.equal(ctx.reservationRemovals, 0);

  ctx.delivered = true;
  ctx.submitted = false;
  ctx.serverAssistantProgressOnly = true;
  const late = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { message: "next turn", required_apps: [] },
  });
  assert.equal(late.command_accepted, true);
  assert.equal(late.accepted_message_observed, true, "exact provider ref upgrades late acceptance");
  assert.equal(late.result?.accepted_user_message_ref, "new-user-message");
  assert.equal(late.generation_status_observed, true, "exact new provider assistant ID proves generation progress");
  assert.equal(late.generation_owner, 17);
  assert.equal(ctx.wakeArgs.length, 3, "each simulated intent invokes one provider submit only");

  ctx.delivered = false;
  ctx.submitted = false;
  ctx.baselineAvailable = false;
  const priorSends = ctx.wakeArgs.length;
  const noBaseline = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { message: "next turn", required_apps: [] },
  });
  assert.equal(noBaseline.rejected, true, "unreadable provider baseline must refuse the mutation");
  assert.equal(noBaseline.result?.error, "browser_dispatch_baseline_unavailable");
  assert.equal(ctx.wakeArgs.length, priorSends, "unreadable provider baseline must never submit");
});

test("user preserves late browser dispatch evidence | Given content completes after the broker initial wait | When the same fenced content message resolves | Then Dispatch waits within late-completion TTL without any second send", async () => {
  const timeoutMatch = backgroundSource.match(/const BROWSER_DISPATCH_CONTENT_TIMEOUT_MS = ([0-9_]+);/);
  assert.ok(timeoutMatch, "dispatch needs a dedicated bounded content-response timeout");
  const timeoutMs = Number(timeoutMatch[1].replace(/_/g, ""));
  assert.ok(timeoutMs > 22000 && timeoutMs <= 45000, "allow proof after the 22s broker wait but before 60s late TTL");
  const start = backgroundSource.indexOf("async function sendBrowserActuationTabMessage(");
  const end = backgroundSource.indexOf("\nasync function handoffMessageWithRequiredApps(", start);
  assert.ok(start >= 0 && end > start);
  const calls = [];
  const func = new Function("sendTabMessageWithTimeout", "BROWSER_DISPATCH_CONTENT_TIMEOUT_MS",
    backgroundSource.slice(start, end) + "\nreturn sendBrowserActuationTabMessage;")(
    async (_tabId, command, timeout) => {
      calls.push({ op: command.command.operation, timeout });
      // A simulated 25s single physical response must not be abandoned.
      return timeout >= 25000 ? { evidence: { accepted_message_observed: true } } : { evidence: null };
    },
    timeoutMs,
  );
  const accepted = await func(9, { command: { operation: "herdr_mcp.browser_dispatch.submit" } });
  assert.equal(accepted?.evidence?.accepted_message_observed, true);
  assert.equal(calls.length, 1, "never replay a sent command");
  assert.equal(calls[0].timeout, timeoutMs);
  await func(9, { command: { operation: "herdr_mcp.browser_session.archive" } });
  assert.equal(calls[1].timeout, 18000, "non-Dispatch operations retain their previous bound");
});

test("user can classify an unavailable Provider dispatch baseline | Given authenticated readback or user-ID failures | When the bounded pre-submit baseline rejects | Then the error is an enum and there is no second submit", () => {
  const start = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  const end = wakeSource.indexOf("  async function performBrowserActuationCommand(", start);
  assert.ok(start >= 0 && end > start);
  const classify = new Function(wakeSource.slice(start, end) + "\nreturn chatGptDispatchBaselineRejectionReason;")();
  assert.equal(classify({ ok: false, reason: "http-429" }), "browser_dispatch_baseline_http429");
  assert.equal(classify({ ok: false, reason: "timeout" }), "browser_dispatch_baseline_timeout");
  assert.equal(classify({ ok: false, reason: "auth" }), "browser_dispatch_baseline_auth");
  assert.equal(classify({ ok: false, reason: "http-403" }), "browser_dispatch_baseline_forbidden");
  assert.equal(classify({ ok: false, reason: "http-404" }), "browser_dispatch_baseline_not_found");
  assert.equal(classify({ ok: false, reason: "fetch-failed" }), "browser_dispatch_baseline_network");
  assert.equal(classify({ ok: false, reason: "http-500" }), "browser_dispatch_baseline_server");
  assert.equal(classify({ ok: true, userMessageId: null }), "browser_dispatch_baseline_user_id_missing");
  assert.equal(classify({ ok: false, reason: "some-untrusted-text" }), "browser_dispatch_baseline_unavailable");
  const command = wakeSource.slice(end, wakeSource.indexOf("  async function reportBrowserResultSettlement(", end));
  assert.match(command, /return browserRejectedEvidence\(evidence, chatGptDispatchBaselineRejectionReason\(beforeServer\)\)/);
});

test("user waits through transient fresh ChatGPT composer busy without a second submit | Given the new Project tab is scoped but still hydrating | When composer readiness changes from busy to idle | Then the same actuation submits once and keeps its reservation", async () => {
  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const commandStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", commandStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart);
  assert.ok(commandStart >= 0 && commandEnd > commandStart);
  const evidenceSource = wakeSource.slice(evidenceStart, evidenceEnd);
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  assert.ok(baselineHelperStart >= 0 && baselineHelperStart < commandStart,
    "the baseline enum classifier must accompany the isolated command");
  const commandSource = wakeSource.slice(baselineHelperStart, commandEnd);
  const ctx = {
    busyChecks: 0,
    busySequence: [true, true, false, true, false, false, false, true],
    waits: 0,
    now: 0,
    wakeCalls: 0,
    reservationRemovals: 0,
  };

  const act = new Function("ctx", `
    const ADAPTER = {
      name: "chatgpt",
      capabilities: {
        browserActuation: true,
        sessionCreate: true,
        chatModeGuard: true,
      },
      prepareBrowserActuation: async () => ({ ok: true, switched: false }),
      getConversationKey: () => "https://chatgpt.com/g/g-p-test/project",
      getCanonicalConversationUrl: () => "",
      getInputEl: () => ({}),
      inputHasContent: () => false,
      getMessageSnapshot: () => ({}),
    };
    const chatGptConversationId = () => null;
    const sessionStorage = {
      setItem: () => {},
      removeItem: () => { ctx.reservationRemovals += 1; },
    };
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
    let registeredBrowserSessionRef = null;
    let registeredBrowserGeneration = 17;
    let registeredConvKey = "https://chatgpt.com/g/g-p-test/project";
    const currentHerdrRequiredApps = () => [];
    const providerCanonicalConversationObserved = () => false;
    const document = { hidden: false };
    const isTurnInProgress = () => {
      const value = ctx.busySequence[ctx.busyChecks] ?? false;
      ctx.busyChecks += 1;
      return value;
    };
    const runtimeAlive = () => true;
    const Date = { now: () => ctx.now };
    const wait = async () => { ctx.waits += 1; ctx.now += 1000; };
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    const fetchChatGptConversationSnapshot = async () => ({ ok: false });
    const performWake = async () => {
      ctx.wakeCalls += 1;
      return { ok: false, attempted: true, uncertain: true, error: "submit-unconfirmed" };
    };
    const providerMessageSnapshot = () => ({ messageId: null, text: "", count: 0 });
    const exactDomAcceptedUserMessageRef = () => null;
    ${evidenceSource}
    ${commandSource}
    return performBrowserActuationCommand;
  `)(ctx);

  const reservationRef = "bsr_" + "d".repeat(64);
  const result = await act({
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      reservation_ref: reservationRef,
      message: "fresh worker turn",
      required_apps: [],
    },
  });

  assert.ok(ctx.waits >= 2, "fresh create should wait for transient composer busy state to clear");
  assert.equal(ctx.wakeCalls, 1, "the provider submit path must be entered exactly once");
  assert.equal(result.command_accepted, true);
  assert.equal(result.rejected, false);
  assert.equal(ctx.reservationRemovals, 0, "uncertain delivery keeps the reservation for reconciliation");
});

test("user receives exact content rejection reasons | Given browser controls reject before provider mutation | When create dispatch or stop is attempted | Then each result has a bounded machine reason", async () => {
  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const commandStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", commandStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart);
  assert.ok(commandStart >= 0 && commandEnd > commandStart);
  const evidenceSource = wakeSource.slice(evidenceStart, evidenceEnd);
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  assert.ok(baselineHelperStart >= 0 && baselineHelperStart < commandStart,
    "the baseline enum classifier must accompany the isolated command");
  const commandSource = wakeSource.slice(baselineHelperStart, commandEnd);

  function makeActuator(ctx = {}) {
    return new Function("ctx", `
      const ADAPTER = {
        name: "chatgpt",
        capabilities: {
          browserActuation: true,
          stopGeneration: true,
          sessionCreate: true,
          chatModeGuard: true,
        },
        prepareBrowserActuation: async () => ({ ok: true, switched: false }),
        getConversationKey: () => "conv-current",
        getCanonicalConversationUrl: () => "https://chatgpt.com/c/current",
        getInputEl: () => (ctx.inputAvailable === false ? null : {}),
        inputHasContent: () => ctx.inputHasContent === true,
        getStopButtonCandidates: () => [],
        getMessageSnapshot: () => ({}),
      };
      const chatGptConversationId = () => "current";
      const sessionStorage = { setItem: () => {}, removeItem: () => {} };
      const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
      let registeredBrowserSessionRef = "br_${"a".repeat(64)}";
      let registeredBrowserGeneration = 17;
      let registeredConvKey = "conv-current";
      const currentHerdrRequiredApps = () => ["herdr"];
      const providerCanonicalConversationObserved = () => true;
      const document = { hidden: false };
      const isTurnInProgress = () => ctx.turnInProgress === true;
      const runtimeAlive = () => true;
      const Date = { now: () => ctx.now || 0 };
      const wait = async (ms = 0) => { ctx.now = (ctx.now || 0) + Math.max(1, ms); };
      const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
      const fetchChatGptConversationSnapshot = async () => ({ ok: false });
      const performWake = async () => ({ ok: ctx.wakeOk !== false });
      const providerMessageSnapshot = () => ({ messageId: null, text: "", count: 0 });
      ${evidenceSource}
      ${commandSource}
      return performBrowserActuationCommand;
    `)(ctx);
  }

  const reservation = "bsr_" + "c".repeat(64);
  const cases = [
    {
      name: "create composer busy",
      ctx: { turnInProgress: true },
      command: {
        operation: "herdr_mcp.browser_session.create",
        expected_generation: 17,
        params: { reservation_ref: reservation, message: "worker A" },
      },
      reason: "browser_create_composer_busy",
    },
    {
      name: "create submit failure",
      ctx: { wakeOk: false },
      command: {
        operation: "herdr_mcp.browser_session.create",
        expected_generation: 17,
        params: { reservation_ref: reservation, message: "worker A" },
      },
      reason: "browser_create_submit_failed",
    },
    {
      name: "dispatch composer busy",
      ctx: { inputHasContent: true },
      command: {
        operation: "herdr_mcp.browser_dispatch.submit",
        expected_generation: 17,
        params: { message: "next turn" },
      },
      reason: "browser_dispatch_composer_busy",
    },
    {
      name: "stop control unavailable",
      ctx: {},
      command: {
        operation: "herdr_mcp.browser_dispatch.stop",
        expected_generation: 17,
        params: {},
      },
      reason: "browser_stop_control_unavailable",
    },
  ];

  for (const item of cases) {
    const result = await makeActuator(item.ctx)(item.command);
    assert.equal(result.command_accepted, false, item.name);
    assert.equal(result.rejected, true, item.name);
    assert.equal(result.result?.error, item.reason, item.name);
  }
});

test("user keeps shared browser control responsive | Given one stale content view never answers | When Herdr sends a browser actuation command | Then one tab message times out without reload or resend", async () => {
  const start = backgroundSource.indexOf("async function sendTabMessageWithTimeout(");
  const end = backgroundSource.indexOf("async function sendHandoffTabMessage(", start);
  assert.ok(start >= 0 && end > start, "bounded tab-message helpers must remain extractable");
  const helperSource = backgroundSource.slice(start, end);
  const ctx = { sends: 0, reloads: 0 };
  const send = new Function("ctx", `
    const chrome = {
      tabs: {
        sendMessage: () => {
          ctx.sends += 1;
          return new Promise(() => {});
        },
        reload: async () => { ctx.reloads += 1; },
      },
    };
    const setTimeout = (fn) => { fn(); return 1; };
    const clearTimeout = () => {};
    const waitForTabComplete = async () => null;
    const missingReceiverError = () => false;
    const sleep = async () => {};
    ${helperSource}
    return sendBrowserActuationTabMessage;
  `)(ctx);

  await assert.rejects(
    () => send(41, { type: "h2w_browser_actuation" }),
    /browser-actuation-content-timeout/,
  );
  assert.equal(ctx.sends, 1);
  assert.equal(ctx.reloads, 0);
});

test("user resumes an exact ChatGPT session | Given service-worker target cache is lost | When session.open has a canonical locator | Then Herdr reuses that view before broad probing and caches the verified target", () => {
  const start = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.open")');
  assert.ok(start >= 0, "session.open branch must exist in handleBrowserActuation");
  const segment = backgroundSource.slice(start, backgroundSource.indexOf("\n  const sessionRef = String(params.session_ref", start));
  assert.match(segment, /recoverBrowserSessionTarget/);
  assert.match(segment, /findBrowserSessionTargetByCanonicalIdentity/);
  assert.match(segment, /recovered\.ambiguous/);
  assert.ok(
    segment.indexOf("findBrowserSessionTargetByCanonicalIdentity") < segment.indexOf("recoverBrowserSessionTarget"),
    "session.open must reuse the durable canonical locator before broad identity probing",
  );
  assert.ok(
    segment.indexOf("findBrowserSessionTargetByCanonicalIdentity") < segment.indexOf("chrome.tabs.create"),
    "session.open must try canonical-identity tab reuse before creating a new view",
  );
  assert.match(segment, /browserSessionTargets\.set\(sessionRefOpen/);
  assert.match(segment, /stable_resource_ref_observed === true/);
  assert.match(segment, /sendChatGptTabMessage\(targetOpen\.tabId/);
  assert.match(segment, /\}, 2000\)/);
  assert.doesNotMatch(segment, /sendBrowserActuationTabMessage\(targetOpen\.tabId/);
  assert.match(segment, /chrome\.tabs\.update.*active:\s*true.*autoDiscardable:\s*false/);
  assert.match(segment, /protectBoundTab/);
  assert.match(segment, /browser_open_target_register_timeout/);
  assert.match(segment, /chrome\.tabs\.remove\(createdTab\.id\)/);
  assert.match(segment, /tab_cleanup_verified:\s*tabCleanupVerified/);
  assert.doesNotMatch(segment, /insertMainWorld|performWake|executeScript/);
  assert.match(segment, /observedGenerationOpen/);
  assert.match(segment, /providerOpen !== "chatgpt"/);
});

test("user archive recovery reuses canonical aliases | Given an exact session target is absent | When archive or archive-status resolves its canonical route | Then one existing alias is reused before any disposable view", () => {
  const openStart = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.open")');
  const archiveStart = backgroundSource.indexOf('if (!target && (', openStart);
  assert.ok(archiveStart > openStart, "archive fallback must exist after session.open");
  const segment = backgroundSource.slice(archiveStart, archiveStart + 5000);
  assert.match(segment, /operation === "herdr_mcp\.browser_session\.archive"/);
  assert.match(segment, /operation === "herdr_mcp\.browser_session\.archive_status"/);
  assert.match(segment, /findBrowserSessionTargetByCanonicalIdentity/);
  assert.match(segment, /existing\.ambiguous/);
  assert.ok(
    segment.indexOf("findBrowserSessionTargetByCanonicalIdentity") < segment.indexOf("chrome.tabs.create"),
    "archive recovery must reuse one logical alias before creating a new view",
  );
});

test("content script session.open verifies identity, generation, route, canonical readiness and never submits", () => {
  const start = wakeSource.indexOf('if (command?.operation === "herdr_mcp.browser_session.open")');
  assert.ok(start >= 0, "wake must handle session.open");
  const stopStart = wakeSource.indexOf('if (command?.operation === "herdr_mcp.browser_dispatch.stop")', start);
  const segment = wakeSource.slice(start, stopStart >= 0 ? stopStart : start + 3000);
  assert.match(segment, /registeredBrowserSessionRef/);
  assert.match(segment, /registeredBrowserGeneration/);
  assert.match(segment, /registeredConvKey/);
  assert.match(segment, /providerCanonicalConversationObserved/);
  assert.match(segment, /ADAPTER\.getConversationKey/);
  assert.doesNotMatch(segment, /performWake|insertMainWorld|dispatchEnterSubmit|findSendButton|isTurnInProgress/);
  // Must set the session.open postcondition evidence without message fields.
  assert.match(segment, /stable_resource_ref_observed\s*=\s*true/);
  assert.match(segment, /lifecycle_observed\s*=\s*true/);
  assert.match(segment, /canonical_url_observed\s*=\s*true/);
  assert.match(segment, /command_accepted\s*=\s*true/);
});

test("accepted ChatGPT user turns register a current-source identity before continuity binding", () => {
  const start = backgroundSource.indexOf('if (msg?.type === "h2w_turn_started")');
  const end = backgroundSource.indexOf('if (msg?.type === "h2w_turn_ended")', start);
  assert.ok(start >= 0 && end > start, "turn-start handler must remain extractable");
  const segment = backgroundSource.slice(start, end);
  const sourceObserve = segment.indexOf('operation: "source_turn.observe"');
  const bindingLookup = segment.indexOf('loadBindings()');
  assert.ok(sourceObserve >= 0, "accepted turn must register current-source identity");
  assert.ok(bindingLookup > sourceObserve, "source identity must not depend on continuity binding");
  assert.match(segment, /canonical_url:\s*convKey/);
  assert.match(segment, /user_text:\s*userText/);
});

test("user replays a held first turn through the shared source-turn payload | Given a held turn replayed once its conversation session registers | When the replay posts source_turn.observe | Then it uses the same payload builder as the turn handler so a Runtime without endpoint provenance still records the turn", () => {
  const start = backgroundSource.indexOf("async function replayHeldSourceTurn");
  const end = backgroundSource.indexOf("\n}\n", start);
  assert.ok(start >= 0 && end > start, "held-turn replay must remain extractable");
  const segment = backgroundSource.slice(start, end);
  assert.match(segment, /postSourceTurnObserve\(/);
  assert.doesNotMatch(segment, /postBrowserRegistry\(/);
  assert.match(segment, /operation:\s*"source_turn\.observe"/);
  assert.match(segment, /observed_at:\s*held\.observedAt/);
  assert.match(segment, /user_text:\s*held\.userText/);
});

test("user records a fast-settled ChatGPT turn | Given a fresh submit anchor and matching new user message | When the assistant reply is already settled before the next tick | Then source-turn observation is emitted once with the accepted user text", () => {
  // The confirmed-turn capture lives in its own helper now (#846), shared by the
  // visible tick and the bounded hidden-tab capture, so the slice starts there.
  const start = wakeSource.indexOf("    const maybeCaptureSourceTurn = () => {");
  const end = wakeSource.indexOf('      const currentAssistant = roleSnapshot("assistant");', start);
  assert.ok(start >= 0 && end > start, "ChatGPT turn observer must remain extractable");
  const onTickSource = `${wakeSource.slice(start, end)}\n};\nreturn onTick;`;
  const submitAt = Date.now() - 1000;
  const conversationUrl = "https://chatgpt.com/c/source-turn-fast-reply";
  const sent = [];
  // The first sampled render is a truncated form of the accepted message; a
  // later render of the same turn is the full text. Both belong to one submit.
  let sampledUserText = "Accepted prompt";
  const onTick = new Function(
    "document", "uiPressure", "chatGptConversationId", "generating", "sawGrowth", "stableRounds",
    "markLatestTurnsDirty", "settleTimer", "clearInterval", "syncPendingSubmitAnchor",
    "conversationHealth", "lastNoBubbleLoggedSubmitAt", "console",
    "isComposerGenerating", "wasStopping", "roleSnapshot", "assistantSignature", "lastUserSignature",
    "lastUserCount", "normText", "pendingUserTextHint", "hasPendingReply", "lastStartedJournalKey",
    "sendBg", "ADAPTER", "Date", "pendingUserTextMatches",
    onTickSource,
  )(
    { hidden: false }, null, () => "conversation", false, false, 0, () => {}, null, () => {},
    () => submitAt, { last_user_submit_at: submitAt }, 0, { debug: () => {} },
    () => false, false,
    () => ({ text: sampledUserText, count: 2 }),
    (value) => String(value ?? "").trim().toLowerCase(), "previous user turn", 1,
    (value) => String(value ?? "").trim().toLowerCase(), () => "accepted prompt", () => false, "",
    (message) => { sent.push(message); }, { getConversationKey: () => conversationUrl }, Date,
    (expected, bubble) => bubble.includes(expected.slice(0, 160)) || expected.includes(bubble.slice(0, 160)),
  );

  onTick();
  onTick();
  sampledUserText = "Accepted prompt with the rest of the message now rendered";
  onTick();

  assert.deepEqual(sent, [{
    type: "h2w_turn_started",
    convKey: conversationUrl,
    startedAt: submitAt,
    userText: "Accepted prompt",
  }]);
});

test("user keeps a source turn fail-closed | Given a page-captured turn whose canonical URL no longer resolves to one current session | When source_turn.observe is rejected | Then the service worker warns the typed code and retries only a missing registration", () => {
  const start = backgroundSource.indexOf('if (msg?.type === "h2w_turn_started")');
  const end = backgroundSource.indexOf('if (msg?.type === "h2w_turn_ended")', start);
  assert.ok(start >= 0 && end > start, "turn-start handler must remain extractable");
  const segment = backgroundSource.slice(start, end);
  assert.ok(
    backgroundSource.indexOf("function warnLog(...args) { console.warn(\"[h2w]\", ...args); }") >= 0,
    "a rejected source turn must be visible on the warn channel",
  );
  assert.match(segment, /warnLog\("source_turn\.observe failed:", code\)/);
  assert.match(segment, /warnLog\("source_turn\.observe failed:", retryCode\)/);
  assert.doesNotMatch(
    segment,
    /warnLog\([^)]*(convKey|userText|canonical_url)/,
    "the warn line may carry the typed Runtime code only",
  );
  // Only a missing registration may schedule the bounded retry; an ambiguous
  // canonical URL (or any other rejection) stops immediately and stays
  // fail-closed instead of replaying the observe.
  assert.match(segment, /if \(code === SOURCE_TURN_REGISTRATION_CODE\)/);
  assert.match(segment, /if \(retryCode !== SOURCE_TURN_REGISTRATION_CODE\) \{/);
  assert.doesNotMatch(segment, /browser_canonical_url_ambiguous/);
});

test("ChatGPT session.archive targets the exact registered session and verifies provider archive state", () => {
  const start = wakeSource.indexOf("const PENDING_SELF_ARCHIVE_STORAGE_KEY");
  const end = wakeSource.indexOf("async function performBrowserActuationCommand", start);
  assert.ok(start >= 0 && end > start, "deferred self-archive helper must exist before browser actuation");
  const segment = wakeSource.slice(start, end);
  assert.match(segment, /sessionRef !== registeredBrowserSessionRef/);
  assert.match(segment, /registeredBrowserGeneration/);
  assert.match(segment, /isTurnInProgress\(\)/);
  assert.match(segment, /openChatGptArchiveMenu/);
  assert.match(segment, /is_archived === true/);
  assert.match(segment, /stable_resource_ref_observed = true/);
  assert.match(segment, /lifecycle_observed = true/);
  assert.doesNotMatch(segment, /performWake|dispatchEnterSubmit|findSendButton|delete/);
});

test("durable self-archive is runtime-claimed after turn end or idle reload", () => {
  const drainStart = backgroundSource.indexOf("async function drainDurableSelfArchive");
  const drainEnd = backgroundSource.indexOf("\nfunction browserProviderCapabilities", drainStart);
  assert.ok(drainStart >= 0 && drainEnd > drainStart, "durable archive drain helper must exist");
  const drain = backgroundSource.slice(drainStart, drainEnd);
  const beginStart = backgroundSource.indexOf("async function beginDurableSelfArchive");
  const completeStart = backgroundSource.indexOf("async function completeDurableSelfArchive");
  const completeEnd = backgroundSource.indexOf("\nasync function drainDurableSelfArchive", completeStart);
  assert.ok(beginStart >= 0 && beginStart < completeStart, "durable archive begin helper must precede completion helper");
  assert.ok(completeStart >= 0 && completeEnd > completeStart, "durable archive completion helper must exist");
  assert.match(drain, /operation:\s*"herdr_mcp\.browser_session\.archive"/);
  assert.match(drain, /durable_archive:\s*true/);
  assert.match(drain, /idempotency_key:\s*archiveRef/);
  const beginCall = drain.indexOf("await beginDurableSelfArchive(");
  const sendCall = drain.indexOf("sendBrowserActuationTabMessage(tabId");
  assert.ok(beginCall >= 0 && sendCall > beginCall, "durable no-replay fence must commit before browser send");
  assert.match(drain, /command_accepted:\s*true[\s\S]*resource_available:\s*true/);
  assert.match(drain, /DURABLE_ARCHIVE_CLAIM_RECOVERY_MS/);
  assert.match(drain, /DURABLE_ARCHIVE_RETRY_MS/);

  const turnStart = backgroundSource.indexOf('if (msg?.type === "h2w_turn_ended")');
  const turnEnd = backgroundSource.indexOf('if (msg?.type === "h2w_handoff_start")', turnStart);
  const turnSegment = backgroundSource.slice(turnStart, turnEnd);
  assert.match(turnSegment, /drainDurableSelfArchive\(msg\?\.convKey \|\| "", sender\.tab\?\.id, "turn-ended"\)/);
  assert.ok(
    turnSegment.indexOf("drainDurableSelfArchive") < turnSegment.indexOf("handleHandoffTurnEnded"),
    "handoff completion must not short-circuit the durable archive drain",
  );

  const archiveStart = wakeSource.indexOf("async function performChatGptSessionArchive");
  const archiveEnd = wakeSource.indexOf("\n  async function performBrowserActuationCommand", archiveStart);
  const archiveSegment = wakeSource.slice(archiveStart, archiveEnd);
  assert.match(archiveSegment, /durableAuthority = command\?\.durable_archive === true/);
  assert.match(archiveSegment, /if \(durableAuthority\)[\s\S]*command_accepted:\s*false/);
  const durableBranch = archiveSegment.slice(
    archiveSegment.indexOf("if (durableAuthority)"),
    archiveSegment.indexOf("// The authoritative self-archive request"),
  );

  const startupStart = wakeSource.lastIndexOf("(async () => {");
  const startupEnd = wakeSource.indexOf("// ---- Idle nudge", startupStart);
  const startup = wakeSource.slice(startupStart, startupEnd);
  assert.match(startup, /!isTurnInProgress\(\)/);
  assert.match(startup, /type:\s*"h2w_durable_archive_ready"/);
  assert.match(startup, /trigger:\s*"startup-idle"/);
});

const SELF_ARCHIVE_KEY = "herdrPendingSelfArchiveV1";

async function flushUntil(predicate, turns = 24) {
  for (let i = 0; i < turns; i += 1) {
    if (predicate()) return;
    await Promise.resolve();
  }
}

function withTimeout(promise, ms, label) {
  let timer;
  const timeout = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`bounded-wait timeout: ${label}`)), ms);
  });
  return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
}

function selfArchiveHarness(overrides = {}) {
  const { storage: sharedStorage, failWrites = false, ...ctxOverrides } = overrides;
  const ctx = {
    turnInProgress: true,
    generation: 7,
    sessionRef: "br_self_archive",
    conversationId: "conv-self-archive",
    archiveAvailable: true,
    archiveVerifies: true,
    archiveListContains: false,
    providerArchived: false,
    archiveClickThrows: false,
    onArchiveClick: null,
    verifyGate: null,
    menuGate: null,
    clicks: [],
    // Counts every provider readback the extracted handlers perform, so a test
    // can prove a rejected capability gate never reached the provider.
    readbacks: 0,
    ...ctxOverrides,
  };
  const storage = sharedStorage instanceof Map ? sharedStorage : new Map();
  const writeState = { fail: failWrites };
  const sessionStorage = {
    getItem: (key) => (storage.has(key) ? storage.get(key) : null),
    setItem: (key, value) => {
      if (writeState.fail) throw new Error("sessionStorage write failed");
      storage.set(key, String(value));
    },
    removeItem: (key) => {
      if (writeState.fail) throw new Error("sessionStorage write failed");
      storage.delete(key);
    },
  };
  // Virtual clock: the unverified archive path polls to a 6s deadline, which
  // would otherwise make every uncertainty test take real seconds.
  const clock = { value: 1_000_000 };
  const dateShim = {
    now: () => clock.value,
    advance: (ms) => { clock.value += Number(ms) || 0; },
  };
  const start = wakeSource.indexOf("const PENDING_SELF_ARCHIVE_STORAGE_KEY");
  const end = wakeSource.indexOf("async function performBrowserActuationCommand", start);
  assert.ok(start >= 0 && end > start, "deferred self-archive helper must remain extractable");
  const segment = wakeSource.slice(start, end);
  // The acceptance trim/canonical helpers live earlier in the file than the
  // deferred-self-archive block, so inject the real ones for the late readback.
  const acceptanceStart = wakeSource.indexOf("  // The exact Unicode White_Space set Rust");
  const acceptanceEnd = wakeSource.indexOf("\n  // Exact submit acceptance.", acceptanceStart);
  assert.ok(acceptanceStart >= 0 && acceptanceEnd > acceptanceStart,
    "acceptance canonicalization helpers must remain extractable");
  const acceptanceSource = wakeSource.slice(acceptanceStart, acceptanceEnd);
  const api = new Function("ctx", "sessionStorage", "setTimeout", "Date", `
    const ADAPTER = {
      name: "chatgpt",
      capabilities: { sessionArchive: true, sessionArchiveStatus: true },
      ...(ctx.adapter || {}),
    };
    // Mirrors the host helper (wake.js adapterSupports) that the extracted
    // archive handlers now call instead of a provider-name check.
    const adapterSupports = (capability) => (typeof ADAPTER.supportsCapability === "function"
      ? ADAPTER.supportsCapability(capability)
      : ADAPTER.capabilities?.[String(capability || "")] === true);
    const chatGptConversationId = () => ctx.conversationId;
    const isTurnInProgress = () => ctx.turnInProgress;
    const fetch = ctx.fetch || (() => { throw new Error("unexpected fetch"); });
    // The archive API fallback is opt-in: existing fixtures keep the historical
    // "no provider token" behaviour unless a test supplies one.
    const readChatGptAccessToken = async () => (ctx.accessToken === undefined ? null : ctx.accessToken);
    const openChatGptArchiveMenu = async () => {
      if (ctx.menuGate) await ctx.menuGate;
      return ctx.archiveAvailable
        ? { click: () => {
            ctx.clicks.push(Date.now());
            if (typeof ctx.onArchiveClick === "function") ctx.onArchiveClick();
            if (ctx.archiveVerifies) ctx.providerArchived = true;
            if (ctx.archiveClickThrows) throw new Error("archive click failed after dispatch");
          } }
        : null;
    };
    const fetchChatGptConversation = async () => {
      ctx.readbacks = (ctx.readbacks || 0) + 1;
      if (ctx.verifyGate && ctx.clicks.length > 0) await ctx.verifyGate;
      if (ctx.readbackStatus) {
        return { ok: false, status: ctx.readbackStatus, error: "conversation-http", reason: "http-" + ctx.readbackStatus };
      }
      return ctx.archiveVerifies
        ? { ok: true, body: { is_archived: ctx.providerArchived === true } }
        : { ok: false };
    };
    const fetchChatGptConversationDetail = async () => ctx.detail || { ok: false };
    const fetchChatGptArchivedConversationList = async () => ({
      ...(ctx.readbacks = (ctx.readbacks || 0) + 1, {}),
      ok: true,
      items: ctx.archiveListContains
        ? [{ id: ctx.conversationId, is_archived: true }]
        : [],
    });
    const wait = (ms) => { Date.advance(ms); return Promise.resolve(); };
    const browserRejectedEvidence = (evidence, reason) => ({
      ...evidence,
      rejected: true,
      result: { error: reason },
    });
    // Mirrors wake.js browserUnavailableEvidence: a capability gate reports the
    // resource as unavailable instead of rejecting an attempted mutation.
    const browserUnavailableEvidence = (evidence, reason) => ({
      ...evidence,
      resource_available: false,
      result: { error: reason },
    });
    let registeredBrowserSessionRef = ctx.sessionRef;
    let registeredBrowserGeneration = ctx.generation;
    ${acceptanceSource}
    ${segment}
    return {
      performChatGptSessionArchive,
      performChatGptSessionArchiveStatus,
      drain: drainPendingSelfArchives,
      pendingCount: () => readPendingSelfArchives().length,
      setGeneration: (value) => { registeredBrowserGeneration = value; },
      setSession: (value) => { registeredBrowserSessionRef = value; },
    };
  `)(ctx, sessionStorage, () => 0, dateShim);
  return { ctx, api, storage, writeState };
}

test("user cannot archive through a provider without the archive capability | Given a capability-absent adapter shaped like Claude | When archive and archive-status are requested | Then both fail closed with the provider-unavailable codes and no click, readback or pending intent happens", async () => {
  const { ctx, api, storage } = selfArchiveHarness({
    // Claude/Grok declare browserActuation + stopGeneration only; neither
    // sessionArchive nor sessionArchiveStatus.
    adapter: {
      name: "claude",
      capabilities: { browserActuation: true, stopGeneration: true },
    },
  });
  const params = { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-cap-1" };

  const archive = await api.performChatGptSessionArchive(
    { operation: "herdr_mcp.browser_session.archive", expected_generation: 7, params },
    { observed_generation: 7 },
  );
  assert.equal(archive.result?.error, "browser_archive_provider_unavailable");
  assert.equal(archive.resource_available, false);
  assert.equal(archive.command_accepted, undefined, "a gated archive must not be accepted");
  assert.equal(archive.lifecycle_observed, undefined);

  const status = await api.performChatGptSessionArchiveStatus(
    { operation: "herdr_mcp.browser_session.archive_status", expected_generation: 7, params },
    { observed_generation: 7 },
  );
  assert.equal(status.result?.error, "browser_archive_status_provider_unavailable");
  assert.equal(status.resource_available, false);

  // The gate runs before any provider work: no click, no readback, no queued intent.
  assert.deepEqual(ctx.clicks, []);
  assert.equal(ctx.readbacks, 0);
  assert.equal(storage.size, 0, "a gated archive must not enqueue a pending intent");
});

test("user archives through any adapter that declares the archive capability | Given a non-ChatGPT adapter that opts into sessionArchive | When archive is requested | Then the gate passes and the call is accepted instead of refused by provider name", async () => {
  const { ctx, api } = selfArchiveHarness({
    adapter: {
      name: "claude",
      capabilities: { browserActuation: true, sessionArchive: true, sessionArchiveStatus: true },
    },
  });
  const params = { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-cap-3" };
  const archive = await api.performChatGptSessionArchive(
    { operation: "herdr_mcp.browser_session.archive", expected_generation: 7, params },
    { observed_generation: 7 },
  );
  assert.notEqual(archive.result?.error, "browser_archive_provider_unavailable");
  assert.equal(archive.command_accepted, true);

  const status = await api.performChatGptSessionArchiveStatus(
    { operation: "herdr_mcp.browser_session.archive_status", expected_generation: 7, params },
    { observed_generation: 7 },
  );
  assert.notEqual(status.result?.error, "browser_archive_status_provider_unavailable");
});

test("user keeps archive on the provider that declares the capability | Given the ChatGPT adapter declares sessionArchive and sessionArchiveStatus | When archive runs through the capability gate | Then the deferred intent is still accepted and the archive-status read still reaches the provider", async () => {
  const { ctx, api } = selfArchiveHarness({});
  const params = { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-cap-2" };
  const archive = await api.performChatGptSessionArchive(
    { operation: "herdr_mcp.browser_session.archive", expected_generation: 7, params },
    { observed_generation: 7 },
  );
  // Capability present: the call is accepted (the assistant's own turn is active,
  // so the click itself is deferred exactly as before this change).
  assert.equal(archive.result?.error, undefined, JSON.stringify(archive));
  assert.equal(archive.command_accepted, true);
  assert.equal(archive.stable_resource_ref_observed, true);

  const status = await api.performChatGptSessionArchiveStatus(
    { operation: "herdr_mcp.browser_session.archive_status", expected_generation: 7, params },
    { observed_generation: 7 },
  );
  assert.equal(status.result?.error, undefined, JSON.stringify(status));
  assert.equal(status.lifecycle_observed, true);
  assert.ok(ctx.readbacks > 0, "the capable provider path still reads the conversation back");
});

test("user archive status reads provider state without clicking Archive | Given an active then archived conversation | When status is read | Then state changes and click count stays zero", async () => {
  const { ctx, api } = selfArchiveHarness();
  const command = {
    operation: "herdr_mcp.browser_session.archive_status",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7 },
  };
  const evidence = () => ({ observed_generation: 7 });

  const active = await api.performChatGptSessionArchiveStatus(command, evidence());
  assert.equal(active.command_accepted, true);
  assert.equal(active.lifecycle_observed, true);
  assert.equal(active.result?.is_archived, false);
  assert.equal(active.result?.archive_state, "active");
  assert.equal(ctx.clicks.length, 0);

  ctx.providerArchived = true;
  const archived = await api.performChatGptSessionArchiveStatus(command, evidence());
  assert.equal(archived.command_accepted, true);
  assert.equal(archived.lifecycle_observed, true);
  assert.equal(archived.result?.is_archived, true);
  assert.equal(archived.result?.archive_state, "archived");
  assert.equal(ctx.clicks.length, 0);
});

test("user archive status stays unknown on readback failure and never clicks | Given provider readback unavailable | When status is read | Then lifecycle is unconfirmed", async () => {
  const { ctx, api } = selfArchiveHarness({ archiveVerifies: false });
  const command = {
    operation: "herdr_mcp.browser_session.archive_status",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7 },
  };
  const result = await api.performChatGptSessionArchiveStatus(command, { observed_generation: 7 });
  assert.equal(result.command_accepted, true);
  assert.equal(result.lifecycle_observed, false);
  assert.equal(result.result?.error, "browser_archive_status_readback_unavailable");
  assert.equal(ctx.clicks.length, 0);
});

test("user archive status reconciles from the archived list without mutation | Given direct conversation readback is unavailable but the exact id is in the archived list | When status is read | Then archived is proven and Archive is never clicked", async () => {
  const { ctx, api } = selfArchiveHarness({
    archiveVerifies: false,
    archiveListContains: true,
  });
  const command = {
    operation: "herdr_mcp.browser_session.archive_status",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7 },
  };
  const result = await api.performChatGptSessionArchiveStatus(command, { observed_generation: 7 });
  assert.equal(result.command_accepted, true);
  assert.equal(result.lifecycle_observed, true);
  assert.equal(result.result?.is_archived, true);
  assert.equal(result.result?.archive_state, "archived");
  assert.equal(result.result?.readback_source, "archive_list");
  assert.equal(ctx.clicks.length, 0);
});

test("user re-archive of an already archived conversation confirms lifecycle without a second click | Given provider state already archived | When archive runs | Then it is applied readback-only", async () => {
  const { ctx, api } = selfArchiveHarness({ providerArchived: true, turnInProgress: false });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-known-1" },
  };
  const result = await api.performChatGptSessionArchive(command, { observed_generation: 7 });
  assert.equal(result.command_accepted, true);
  assert.equal(result.lifecycle_observed, true);
  assert.equal(result.result?.is_archived, true);
  assert.equal(result.result?.already_archived, true);
  assert.equal(ctx.clicks.length, 0);
});

test("deferred self-archive waits for idle, dedupes idempotently, and fails closed on generation drift", async () => {
  const sessionRef = "br_self_archive";
  const { ctx, api } = selfArchiveHarness();
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: sessionRef, expected_generation: 7, idempotency_key: "archive-key-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  // While the assistant's own turn is active the request is accepted but must
  // not archive early.
  const accepted = await api.performChatGptSessionArchive(command, evidence());
  assert.equal(accepted.command_accepted, true);
  assert.equal(accepted.stable_resource_ref_observed, true);
  assert.equal(accepted.lifecycle_observed, false);
  assert.notEqual(accepted.rejected, true);
  assert.equal(ctx.clicks.length, 0);
  assert.equal(api.pendingCount(), 1);

  // A duplicate idempotent request must not enqueue or actuate a second archive.
  const duplicate = await api.performChatGptSessionArchive(command, evidence());
  assert.equal(duplicate.command_accepted, true);
  assert.equal(ctx.clicks.length, 0);
  assert.equal(api.pendingCount(), 1);

  // Once the source turn is idle the persisted archive executes exactly once.
  ctx.turnInProgress = false;
  await api.drain();
  assert.equal(ctx.clicks.length, 1);
  assert.equal(api.pendingCount(), 0);

  // A stale generation drops the persisted intent without actuation.
  ctx.turnInProgress = true;
  await api.performChatGptSessionArchive(command, evidence());
  assert.equal(api.pendingCount(), 1);
  api.setGeneration(8);
  ctx.turnInProgress = false;
  await api.drain();
  assert.equal(ctx.clicks.length, 1);
  assert.equal(api.pendingCount(), 0);
});

test("an unverified self-archive click is terminal and is never replayed by later drains", async () => {
  const { ctx, api } = selfArchiveHarness({ archiveVerifies: false });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-uncertain-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  ctx.turnInProgress = true;
  const accepted = await api.performChatGptSessionArchive(command, evidence());
  assert.equal(accepted.command_accepted, true);
  assert.equal(accepted.lifecycle_observed, false);
  assert.equal(api.pendingCount(), 1);

  ctx.turnInProgress = false;
  await api.drain();
  assert.equal(ctx.clicks.length, 1, "the first drain dispatches exactly one archive click");
  // The provider never confirmed the archive, so the outcome stays unverified
  // and the intent stays terminal instead of being dropped as applied.
  assert.equal(api.pendingCount(), 1);

  await api.drain();
  await api.drain();
  assert.equal(ctx.clicks.length, 1, "no later drain may replay an already-clicked archive");

  // The same idempotency key re-entering the intent queue stays idempotent.
  ctx.turnInProgress = true;
  const reentry = await api.performChatGptSessionArchive(command, evidence());
  assert.equal(reentry.command_accepted, true);
  assert.equal(reentry.lifecycle_observed, false);
  ctx.turnInProgress = false;
  await api.drain();
  assert.equal(ctx.clicks.length, 1, "same-key re-entry must not dispatch a second click");

  // The existing identity fence still drops a terminal intent when the
  // generation is superseded, without actuating it.
  api.setGeneration(8);
  await api.drain();
  assert.equal(ctx.clicks.length, 1);
  assert.equal(api.pendingCount(), 0);
});

test("a post-click exception and a reload leave the archive intent terminal, not retryable", async () => {
  const storage = new Map();
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: "br_self_archive", expected_generation: 7, idempotency_key: "archive-throw-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  const throwing = selfArchiveHarness({ archiveVerifies: false, archiveClickThrows: true, storage });
  throwing.ctx.turnInProgress = true;
  await throwing.api.performChatGptSessionArchive(command, evidence());
  throwing.ctx.turnInProgress = false;
  await throwing.api.drain();
  assert.equal(throwing.ctx.clicks.length, 1, "the archive click is dispatched exactly once");
  await throwing.api.drain();
  assert.equal(throwing.ctx.clicks.length, 1, "a click that threw after dispatch must not be replayed");

  // Reload: a fresh page instance restores the same sessionStorage intent and
  // must not actuate it again.
  const reloaded = selfArchiveHarness({ archiveVerifies: false, storage });
  reloaded.ctx.turnInProgress = false;
  await reloaded.api.drain();
  assert.equal(reloaded.ctx.clicks.length, 0, "a persisted delivered intent must survive reload without replay");
});

test("a self-archive that is clearly not delivered before the click stays retryable", async () => {
  const { ctx, api } = selfArchiveHarness({ archiveAvailable: false, archiveVerifies: false });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-retry-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  ctx.turnInProgress = true;
  await api.performChatGptSessionArchive(command, evidence());
  ctx.turnInProgress = false;
  await api.drain();
  assert.equal(ctx.clicks.length, 0);
  assert.equal(api.pendingCount(), 1, "a rejected pre-click attempt must stay retryable");

  ctx.archiveAvailable = true;
  await api.drain();
  assert.equal(ctx.clicks.length, 1);
  assert.equal(api.pendingCount(), 1, "the retried click is now terminal and unverified");
  await api.drain();
  assert.equal(ctx.clicks.length, 1, "a terminal retry is not replayed either");
});

test("the delivery claim is durable before the archive click is dispatched", { timeout: 3000 }, async () => {
  const storage = new Map();
  let persistedAtClick = null;
  const harness = selfArchiveHarness({
    archiveVerifies: false,
    storage,
    onArchiveClick: () => { persistedAtClick = storage.get(SELF_ARCHIVE_KEY); },
  });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: harness.ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-preclick-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  harness.ctx.turnInProgress = true;
  await harness.api.performChatGptSessionArchive(command, evidence());
  harness.ctx.turnInProgress = false;
  await harness.api.drain();
  assert.equal(harness.ctx.clicks.length, 1);

  // The click callback observes sessionStorage as it is at dispatch time.
  const atClick = JSON.parse(String(persistedAtClick || "[]"));
  assert.equal(atClick.length, 1);
  assert.equal(atClick[0].idempotencyKey, "archive-preclick-1");
  assert.equal(atClick[0].deliveryAttempted, true, "the delivery claim must persist before the click");

  // Reload inside the click window: a fresh page reading the same
  // sessionStorage must not replay the already-clicked intent.
  const reloaded = selfArchiveHarness({ archiveVerifies: false, storage });
  reloaded.ctx.turnInProgress = false;
  await reloaded.api.drain();
  assert.equal(reloaded.ctx.clicks.length, 0, "a click-window reload must not replay the intent");
});

test("a same-key re-entry during the in-flight archive poll cannot click again", { timeout: 3000 }, async () => {
  let releasePoll;
  const pollGate = new Promise((resolve) => { releasePoll = resolve; });
  const { ctx, api, storage } = selfArchiveHarness({ archiveVerifies: false, verifyGate: pollGate });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-inflight-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  ctx.turnInProgress = true;
  await api.performChatGptSessionArchive(command, evidence());
  ctx.turnInProgress = false;

  const draining = withTimeout(api.drain(), 2000, "in-flight drain");
  await flushUntil(() => ctx.clicks.length > 0);
  assert.equal(ctx.clicks.length, 1, "the first drain dispatches one click before the poll settles");

  // The click is mid-verification. The direct path for the same key must see the
  // durable claim and must not dispatch a second click. The poll gate is always
  // released so a failing assertion here cannot leave the gated drain pending.
  const reentryPromise = api.performChatGptSessionArchive(command, evidence());
  try {
    await flushUntil(() => ctx.clicks.length > 1);
    assert.equal(ctx.clicks.length, 1, "in-flight same-key re-entry must not click");
  } finally {
    releasePoll();
  }
  const reentry = await withTimeout(reentryPromise, 1000, "in-flight same-key re-entry");
  assert.equal(reentry.command_accepted, true);
  assert.equal(reentry.lifecycle_observed, false);
  await draining;
  assert.equal(ctx.clicks.length, 1);
  const records = JSON.parse(String(storage.get(SELF_ARCHIVE_KEY)));
  assert.equal(records[0].deliveryAttempted, true, "the claim survives same-key re-entry");
});

test("two concurrent same-key calls cannot both click the archive", { timeout: 3000 }, async () => {
  let releaseMenu;
  const menuGate = new Promise((resolve) => { releaseMenu = resolve; });
  const { ctx, api } = selfArchiveHarness({ archiveVerifies: false, menuGate });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-concurrent-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  ctx.turnInProgress = true;
  await api.performChatGptSessionArchive(command, evidence());
  ctx.turnInProgress = false;

  // Both calls pass the pre-menu guard, then park on the gated menu await.
  const draining = api.drain();
  const direct = api.performChatGptSessionArchive(command, evidence());
  await flushUntil(() => ctx.clicks.length > 0, 8);
  assert.equal(ctx.clicks.length, 0, "neither call may click while the menu is unresolved");

  let directResult;
  try {
    releaseMenu();
    directResult = await withTimeout(direct, 1000, "concurrent direct call");
    await withTimeout(draining, 1000, "concurrent drain");
  } finally {
    releaseMenu();
  }
  assert.equal(ctx.clicks.length, 1, "exactly one concurrent same-key call may click");
  assert.equal(directResult.command_accepted, true);
  assert.notEqual(directResult.rejected, true);
  assert.equal(directResult.lifecycle_observed, false);
});

test("an unpersistable delivery claim suppresses the archive click", { timeout: 3000 }, async () => {
  const { ctx, api, writeState } = selfArchiveHarness({ archiveVerifies: false });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: { session_ref: ctx.sessionRef, expected_generation: 7, idempotency_key: "archive-storage-1" },
  };
  const evidence = () => ({ observed_generation: 7 });

  ctx.turnInProgress = true;
  await api.performChatGptSessionArchive(command, evidence());
  assert.equal(api.pendingCount(), 1);
  ctx.turnInProgress = false;

  writeState.fail = true;
  await api.drain();
  assert.equal(ctx.clicks.length, 0, "a delivery claim that cannot be persisted must not click");
  assert.equal(api.pendingCount(), 1);

  writeState.fail = false;
  await api.drain();
  assert.equal(ctx.clicks.length, 1, "the archive proceeds once the claim is durable");

  // The direct path must also refuse an unpersistable mutation.
  const direct = selfArchiveHarness({ archiveVerifies: false, failWrites: true });
  const rejected = await direct.api.performChatGptSessionArchive(command, evidence());
  assert.equal(rejected.rejected, true);
  assert.equal(direct.ctx.clicks.length, 0);
});

test("ChatGPT session.open can restore a disposable view from a local canonical locator", () => {
  const start = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.open")');
  assert.ok(start >= 0, "session.open branch must exist in handleBrowserActuation");
  const end = backgroundSource.indexOf("\n  const sessionRef = String(params.session_ref", start);
  const segment = backgroundSource.slice(start, end >= 0 ? end : start + 9000);
  assert.match(segment, /recoverBrowserSessionTarget/);
  assert.match(segment, /canonical_url/);
  assert.match(segment, /chrome\.tabs\.create\(\{ url: canonicalUrl, active: true \}\)/);
  assert.match(segment, /chrome\.tabs\.update\(targetOpen\.tabId, \{ active: true, autoDiscardable: false \}\)/);

  const contentStart = wakeSource.indexOf('if (command?.operation === "herdr_mcp.browser_session.open")');
  const contentEnd = wakeSource.indexOf('if (command?.operation === "herdr_mcp.browser_dispatch.stop")', contentStart);
  const contentSegment = wakeSource.slice(contentStart, contentEnd);
  assert.match(contentSegment, /registeredBrowserSessionRef/);
  assert.match(contentSegment, /registeredBrowserGeneration/);
  assert.match(contentSegment, /providerCanonicalConversationObserved/);
  assert.match(contentSegment, /canonical_url_observed\s*=\s*true/);
  assert.doesNotMatch(contentSegment, /performWake|findSendButton|dispatchEnterSubmit/);
});

test("user archive reconciliation uses bounded temporary views | Given the exact session tab is closed | When archive or archive-status restores the canonical URL | Then mutation is visible while read-only status uses and closes an inactive temporary tab", () => {
  const start = backgroundSource.indexOf('const sessionRef = String(params.session_ref || "")');
  const end = backgroundSource.indexOf('const evidence = response?.evidence', start);
  assert.ok(start >= 0 && end > start, "archive target routing block must remain extractable");
  const segment = backgroundSource.slice(start, end);
  assert.match(segment, /operation === "herdr_mcp\.browser_session\.archive"/);
  assert.match(segment, /operation === "herdr_mcp\.browser_session\.archive_status"/);
  assert.match(segment, /const canonicalUrl = String\(params\.canonical_url \|\| ""\)/);
  assert.match(segment, /browserConversationInfo\(providerArchive, canonicalUrl\)/);
  assert.match(
    segment,
    /chrome\.tabs\.create\(\{\s*url: canonicalUrl,\s*active: operation !== "herdr_mcp\.browser_session\.archive_status"/,
  );
  assert.match(segment, /temporaryArchiveStatusTabId = createdTab\.id/);
  assert.match(segment, /chrome\.tabs\.remove\(temporaryArchiveStatusTabId\)/);
  assert.match(segment, /let actuationSessionRef = sessionRef/);
  assert.match(segment, /for \(const \[candidateRef, candidateTarget\] of browserSessionTargets\.entries\(\)\)/);
  assert.match(segment, /candidateTarget\?\.convKey === canonicalInfo\.convKey/);
  assert.match(segment, /actuationSessionRef = candidateRef/);
  assert.match(segment, /params: actuationParams/);
  assert.match(segment, /browserSessionTargets\.get\(sessionRef\)/);
  assert.match(segment, /Date\.now\(\) \+ 8000/);
  assert.match(segment, /createdTab\?\.id/);
});

test("user recovers a Claude dispatch target | Given one canonical Claude tab after service-worker target loss | When background performs canonical recovery | Then the unique tab is restored and duplicate views stay ambiguous", async () => {
  const canonical = "https://claude.ai/chat/46ea4d77-ef82-4ef6-a8f0-46c27f7593d0";
  const scope = {
    provider: "claude",
    observationGeneration: 17,
    accountRef: "br_claude_account",
    spaceRef: null,
  };
  const unique = claudeCanonicalIdentityRecoveryHarness([
    { id: 71, url: canonical, scope },
  ]);
  const recovered = await unique.find("claude", canonical, 17);
  assert.equal(recovered.ambiguous, false);
  assert.equal(recovered.target?.tabId, 71);
  assert.equal(recovered.target?.provider, "claude");
  assert.equal(recovered.target?.convKey, canonical);

  const loading = claudeCanonicalIdentityRecoveryHarness([
    { id: 73, url: canonical, status: "loading", scope },
  ]);
  const recoveredLoading = await loading.find("claude", canonical, 17);
  assert.equal(recoveredLoading.ambiguous, false);
  assert.equal(recoveredLoading.target?.tabId, 73);
  assert.equal(recoveredLoading.target?.convKey, canonical);

  const duplicate = claudeCanonicalIdentityRecoveryHarness([
    { id: 71, url: canonical, scope },
    { id: 72, url: canonical, scope },
  ]);
  const ambiguous = await duplicate.find("claude", canonical, 17);
  assert.equal(ambiguous.target, null);
  assert.equal(ambiguous.ambiguous, true);
});

test("browser dispatch evicts a stale cached target before exact recovery", () => {
  const start = backgroundSource.indexOf('const sessionRef = String(params.session_ref || "")');
  const end = backgroundSource.indexOf('const response = await sendBrowserActuationTabMessage(target.tabId', start);
  assert.ok(start >= 0 && end > start, "dispatch target routing block must remain extractable");
  const segment = backgroundSource.slice(start, end);
  assert.match(segment, /cachedTargetCurrent/);
  assert.match(segment, /cachedLive\?\.convKey === target\.convKey/);
  assert.match(segment, /browserSessionTargets\.delete\(sessionRef\);\s*target = null;/);
  const staleEviction = segment.indexOf("browserSessionTargets.delete(sessionRef)");
  const recovery = segment.indexOf("recoverBrowserSessionTarget(", staleEviction);
  const canonicalRecovery = segment.indexOf(
    "findBrowserSessionTargetByCanonicalIdentity(",
    recovery,
  );
  assert.ok(staleEviction >= 0 && recovery > staleEviction, "stale cached target must be evicted before one exact recovery");
  assert.ok(canonicalRecovery > recovery, "canonical recovery must remain a bounded fallback after exact session-ref recovery");
  assert.match(
    segment,
    /recoverBrowserSessionTarget\(\s*sessionRef,\s*expectedGeneration,\s*String\(params\.provider \|\| ""\),\s*\)/,
  );
  assert.match(segment, /browserSessionTargets\.set\(sessionRef, target\)/);
  assert.match(segment, /live\?\.convKey !== target\.convKey/);
});

test("shared native push stream self-heals when heartbeat bytes stall", () => {
  const start = backgroundSource.indexOf("async function runPushStream(ctrl)");
  const end = backgroundSource.indexOf("\nasync function postBrowserActuationEvidence", start);
  assert.ok(start >= 0 && end > start, "push stream loop must remain extractable");
  const segment = backgroundSource.slice(start, end);
  assert.match(segment, /const armStallWatchdog = \(\) =>/);
  assert.match(segment, /stallTimer = setTimeout\(\(\) => \{[\s\S]*?stream\?\.close\(\)/);
  assert.match(segment, /onChunk: \(bytes\) => \{\s*armStallWatchdog\(\);/);
  assert.match(segment, /noteLocalRuntimeReachability\(true\);\s*armStallWatchdog\(\);/);
  assert.match(segment, /await stream\.done;\s*disarmStallWatchdog\(\);/);
  assert.match(segment, /finally \{[\s\S]*?if \(stallTimer\) clearTimeout\(stallTimer\)/);
});

test("shared native push stream fences retired runtime boots and reconnects", () => {
  const pushStart = backgroundSource.indexOf("async function runPushStream(ctrl)");
  const pushEnd = backgroundSource.indexOf("\nasync function postBrowserActuationEvidence", pushStart);
  const pushSegment = backgroundSource.slice(pushStart, pushEnd);
  const blockStart = backgroundSource.indexOf("async function handlePushBlock(block, streamCtrl = null)");
  const blockEnd = backgroundSource.indexOf("\nasync function onPushHello", blockStart);
  const blockSegment = backgroundSource.slice(blockStart, blockEnd);
  const aliveStart = backgroundSource.indexOf("async function ensureAlive(preloaded, runtimeState = null)");
  const aliveEnd = backgroundSource.indexOf("\n// ---- Install, browser startup", aliveStart);
  const aliveSegment = backgroundSource.slice(aliveStart, aliveEnd);
  const agentsStart = backgroundSource.indexOf('if (msg?.type === "h2w_agents")');
  const agentsEnd = backgroundSource.indexOf('if (msg?.type === "h2w_bind")', agentsStart);
  const agentsSegment = backgroundSource.slice(agentsStart, agentsEnd);
  assert.match(agentsSegment, /const state = await fetchStateFresh\(\)/);
  assert.match(agentsSegment, /await ensureAlive\(undefined, state\)/);
});

test("user learns safe registration failures | Given a create scope handshake after account switch | When registration cannot publish a scope | Then diagnostics are enum-only and no account IDs are exposed", () => {
  const registrationStart = wakeSource.indexOf("async function runConversationRegistration");
  const registrationStatus = wakeSource.slice(registrationStart, registrationStart + 1300);
  assert.match(registrationStatus, /lastBrowserRegistrationStatus\s*=\s*accountNativeIdentity/);
  const start = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.create")');
  const end = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.open")', start);
  assert.ok(start >= 0 && end > start);
  const createSegment = backgroundSource.slice(start, end);
  assert.match(createSegment, /registration_status:\s*probeRegistrationStatus/);
  assert.match(createSegment, /identity_relation:\s*probeIdentityRelation/);
  assert.match(createSegment, /identityProbeResponded = true/);
  assert.match(createSegment, /message_submitted:\s*false/);
  assert.doesNotMatch(createSegment, /registration_status:\s*(?:accountRefCreate|accountNativeIdentity)/);
  // A fenced refusal and a throttled identity probe are first-class enum states:
  // the content script names them and the background must let them through.
  // Every refusal path drops the stale tab scope through the clear message.
});

test("ChatGPT session.create carries one durable reservation across the new-conversation route", () => {
  const start = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.create")');
  const end = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.open")', start);
  assert.ok(start >= 0 && end > start, "session.create branch must precede session.open");
  const segment = backgroundSource.slice(start, end);
  assert.match(segment, /browserTabScopes\.get\(createdTab\.id\)/);
  assert.match(segment, /scope\.accountRef === accountRefCreate/);
  assert.match(segment, /scope\.spaceRef === spaceRefCreate/);
  assert.match(segment, /source_session_ref/);
  assert.match(segment, /resolveBrowserCreateAnchorWindow/);
  assert.match(segment, /scope\.observationGeneration === expectedGeneration/);
  assert.match(segment, /windowId: anchorWindowId/);
  assert.match(segment, /chrome\.tabs\.create\(\{ url: launchUrl, active: true \}\)/);
  assert.doesNotMatch(segment, /lastSeenAt/);
  assert.match(segment, /reservationRef/);
  assert.match(segment, /void sendBrowserActuationTabMessage\(createdTab\.id,/);
  assert.doesNotMatch(segment, /const response = await sendBrowserActuationTabMessage\(createdTab\.id,/);
  assert.match(segment, /\.then\(async \(response\) => \{/);

  const createStart = wakeSource.indexOf('const creatingSession = command?.operation === "herdr_mcp.browser_session.create"');
  const createEnd = wakeSource.indexOf("\n  // Browser Registry identity cached by the page script", createStart);
  const createSegment = wakeSource.slice(createStart, createEnd);
  assert.match(createSegment, /sessionStorage\.setItem\(BROWSER_SESSION_RESERVATION_STORAGE_KEY, reservationRef\)/);
  assert.match(createSegment, /adapterSupports\("sessionCreate"\)/);
  assert.match(createSegment, /adapterSupports\("chatModeGuard"\)/);
  assert.match(createSegment, /const ready = await ADAPTER\.prepareBrowserActuation\(\)/);
  assert.match(createSegment, /result: \{ error: ready\?\.error \|\| "browser_adapter_not_ready" \}/);
  assert.ok(
    createSegment.indexOf("const ready = await ADAPTER.prepareBrowserActuation()") < createSegment.indexOf("const composerReadyDeadline"),
    "fresh-session actuation must prepare the provider before waiting for the composer",
  );
  assert.match(createSegment, /const composerReadyDeadline = Date\.now\(\) \+ 20000/);
  assert.match(createSegment, /let freshCreateStableIdleSamples = 0/);
  assert.match(createSegment, /const idleAndEmpty = inputMounted/);
  assert.match(createSegment, /&& !isTurnInProgress\(\)/);
  assert.match(createSegment, /&& !ADAPTER\.inputHasContent\(\)/);
  assert.match(createSegment, /freshCreateStableIdleSamples \+= 1/);
  assert.match(createSegment, /freshCreateStableIdleSamples >= 3/);
  assert.match(createSegment, /freshCreateStableIdleSamples = 0/);
  assert.match(createSegment, /if \(\(!creatingSession && isTurnInProgress\(\)\) \|\| ADAPTER\.inputHasContent\(\)\)/);
  assert.match(createSegment, /await wait\(200\)/);
  assert.ok(
    createSegment.indexOf("const composerReadyDeadline") < createSegment.indexOf("if ((!creatingSession && isTurnInProgress()) || ADAPTER.inputHasContent())"),
    "fresh-session composer readiness must settle before the normal busy guard",
  );
  assert.match(createSegment, /registerCurrentConversation\("browser-session-create"\)/);
  assert.match(createSegment, /registeredBrowserSessionRef/);
  assert.match(createSegment, /adapterSupports\("titleProjection"\)/);
  assert.match(createSegment, /projectChatGptConversationTitle\(params\.display_label\)/);
  assert.match(createSegment, /title_projection:\s*titleProjection/);
  const createRegistration = createSegment.indexOf("registerCurrentConversation(\"browser-session-create\")");
  const createSettlementAssignment = createSegment.indexOf("acceptedDispatchAssignments.set(registeredBrowserSessionRef");
  assert.ok(
    createRegistration >= 0 && createSettlementAssignment > createRegistration,
    "session.create must register its reservation-backed session before storing the accepted dispatch settlement assignment",
  );
  assert.doesNotMatch(createSegment, /reasoning != null \|\| requiredApps\.length > 0/);
  assert.match(createSegment, /ensureRequiredComposerApps\(requiredApps\)/);
  // The runtime-visible App readback must come from the accepted provider
  // message, never from the pre-submit composer selection.
  assert.match(createSegment, /evidence\.required_apps_readback = acceptedApps\.map\(\(app\) => app\.name\)/);
  assert.match(createSegment, /getAcceptedUserAppIdentity\(acceptedUserMessageRef\)/);
  assert.doesNotMatch(createSegment, /evidence\.required_apps_readback = appSelection\.apps/);

  const registrationStart = wakeSource.indexOf('async function runConversationRegistration');
  const registrationEnd = wakeSource.indexOf("\n  function startConversationRouteWatch", registrationStart);
  assert.ok(registrationStart >= 0 && registrationEnd > registrationStart);
  const registrationSegment = wakeSource.slice(registrationStart, registrationEnd);
  assert.match(registrationSegment, /chatGptProjectRoute/);
  assert.match(registrationSegment, /chatGptProjectRoute\s*\?\s*\[\]\s*:\s*await chatGptProjectCatalog\(accountNativeIdentity\)/);
  const refreshClearStart = wakeSource.indexOf("function clearBrowserPendingDispatchRefresh");
  const refreshClearSegment = wakeSource.slice(refreshClearStart, refreshClearStart + 500);
  assert.match(refreshClearSegment, /sessionStorage\.removeItem\(BROWSER_SESSION_RESERVATION_STORAGE_KEY\)/);
});

function chatGptTitleProjectionHarness({
  initialTitle = "Provider title",
  readbackTitles = [],
  readbackStatus = 200,
  readbackFails = false,
  patchOk = true,
  patchAbort = false,
  sidebarTitle = null,
  documentTitle = null,
  liveConversationId = "conv-123",
  navigateAfterReads = 0,
  installTargetOnRead = 0,
  newerTarget = null,
} = {}) {
  const constantsStart = wakeSource.indexOf("  const CHATGPT_TITLE_AUTH_TIMEOUT_MS = ");
  const start = wakeSource.indexOf("  async function projectChatGptConversationTitle(");
  const end = wakeSource.indexOf("\n  async function fetchChatGptArchivedConversationList", start);
  assert.ok(
    constantsStart >= 0 && start > constantsStart && end > start,
    "ChatGPT title projection helper and its phase budgets must remain extractable",
  );
  const helperSource = wakeSource.slice(constantsStart, end);
  const ctx = {
    now: 0,
    reads: [initialTitle, ...readbackTitles],
    lastRead: initialTitle,
    patchCalls: [],
    patchOk,
    patchAbort,
    readbackStatus,
    readbackFails,
    sidebarTitle,
    documentTitle,
    liveConversationId,
    navigateAfterReads,
    installTargetOnRead,
    newerTarget,
    readCount: 0,
  };
  const api = new Function("ctx", `
    const ADAPTER = { name: "chatgpt", capabilities: { titleProjection: true } };
    const adapterSupports = (capability) => ADAPTER.capabilities?.[capability] === true;
    const normText = (value) => String(value || "").replace(/\\s+/g, " ").trim();
    const chatGptConversationId = () => ctx.liveConversationId;
    const chatGptCurrentConversationAnchor = (id) => (ctx.sidebarTitle == null ? null : {
      innerText: ctx.sidebarTitle,
      textContent: ctx.sidebarTitle,
      getAttribute: () => null,
    });
    const fetchChatGptConversationDetail = async ({ conversationId }) => {
      ctx.readCount += 1;
      ctx.now += 100;
      // The live page can move away while a scoped step is running: the move
      // lands right after the Nth provider read returns.
      const movedNow = Boolean(ctx.navigateAfterReads) && ctx.readCount === ctx.navigateAfterReads;
      if (movedNow) ctx.liveConversationId = "conv-OTHER";
      // A concurrent create can install a newer target while this read awaits.
      if (ctx.installTargetOnRead && ctx.readCount === ctx.installTargetOnRead) {
        chatGptTitleProjectionTarget = ctx.newerTarget;
      }
      if (ctx.readCount > 1 && ctx.readbackStatus === 429) {
        return { ok: false, status: 429, reason: "http-429" };
      }
      if (ctx.readCount > 1 && ctx.readbackFails) {
        return { ok: false, reason: "timeout" };
      }
      const title = ctx.reads.length ? ctx.reads.shift() : ctx.lastRead;
      ctx.lastRead = title;
      return { ok: true, body: { title } };
    };
    const fetchChatGptConversation = async () => ({ ok: false, reason: "plural-unused" });
    const readChatGptAccessToken = async () => {
      ctx.now += 100;
      return "short-lived-test-token";
    };
    const fetch = async (url, init) => {
      ctx.patchCalls.push({ url, init });
      ctx.now += 100;
      if (ctx.patchAbort) {
        const error = new Error("aborted");
        error.name = "AbortError";
        throw error;
      }
      return { ok: ctx.patchOk };
    };
    class AbortController {
      constructor() { this.signal = {}; }
      abort() {}
    }
    const setTimeout = () => 1;
    const clearTimeout = () => {};
    const wait = async (ms) => { ctx.now += ms; };
    const Date = { now: () => ctx.now };
    const document = { title: ctx.documentTitle || "" };
    let chatGptTitleProjectionTarget = null;
    let chatGptTitleProjectionResult = null;
    let chatGptTitleProjectionReapplied = false;
    let chatGptTitleProjectionReapplying = false;
    ${helperSource}
    return { project: projectChatGptConversationTitle, target: () => chatGptTitleProjectionTarget };
  `)(ctx);
  return { ctx, project: api.project, target: api.target };
}

test("user sees the requested ChatGPT worker title | Given a new conversation has a different provider title | When session.create projects its display label | Then one provider PATCH is accepted only after exact title readback", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackTitles: ["Worker A"],
  });
  const result = await project("  Worker   A  ");

  assert.deepEqual(result, {
    status: "verified",
    changed: true,
    provider: "chatgpt",
    readback_verified: true,
    reason: null,
  });
  assert.equal(ctx.patchCalls.length, 1);
  assert.equal(ctx.patchCalls[0].url, "/backend-api/conversation/conv-123");
  assert.equal(ctx.patchCalls[0].init.method, "PATCH");
  assert.equal(ctx.patchCalls[0].init.credentials, "include");
  assert.equal(ctx.patchCalls[0].init.redirect, "error");
  assert.equal(ctx.patchCalls[0].init.headers["content-type"], "application/json");
  assert.equal(ctx.patchCalls[0].init.headers.authorization, "Bearer short-lived-test-token");
  assert.deepEqual(JSON.parse(ctx.patchCalls[0].init.body), { title: "Worker A" });
  assert.equal(JSON.stringify(result).includes("short-lived-test-token"), false);
});

test("user avoids retrying a rate-limited title readback | Given provider title verification returns 429 | When a title is projected | Then one readback attempt is made", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({ readbackStatus: 429 });
  const result = await project("Worker C");
  assert.equal(result.status, "failed");
  assert.equal(result.reason, "title_projection_readback_unverified");
  assert.equal(ctx.patchCalls.length, 1);
  assert.equal(ctx.readCount, 2, "one initial read and one throttled readback");
});

test("user keeps a successful create when title projection cannot be verified | Given the provider keeps returning another title | When session.create attempts projection | Then the projection fails after one PATCH without claiming readback success", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackTitles: ["Still provider title"],
  });
  const projection = await project("Worker B");

  assert.equal(projection.status, "failed");
  assert.equal(projection.changed, null);
  assert.equal(projection.provider, "chatgpt");
  assert.equal(projection.readback_verified, false);
  assert.equal(projection.reason, "title_projection_readback_unverified");
  assert.equal(ctx.patchCalls.length, 1);

  const successStart = wakeSource.indexOf("      if (evidence.accepted_message_observed");
  const successEnd = wakeSource.indexOf("\n      await wait(200);", successStart);
  assert.ok(successStart >= 0 && successEnd > successStart, "create success gate must remain extractable");
  const successGate = wakeSource.slice(successStart, successEnd);
  const settleCreate = new Function("projection", `
    return async function settleCreate() {
      const evidence = {
        command_accepted: true,
        resource_available: true,
        rejected: false,
        stable_resource_ref_observed: true,
        lifecycle_observed: true,
        canonical_url_observed: true,
        accepted_message_observed: true,
        generation_status_observed: true,
        generation_owner: null,
        result: { accepted_user_message_ref: "provider-user-1" },
      };
      const exactChatGptDispatchIdentity = false;
      const acceptedUserMessageRef = "provider-user-1";
      const creatingSession = true;
      const expectedGeneration = 17;
      const params = { display_label: "Worker B" };
      const ADAPTER = { name: "chatgpt" };
      const adapterSupports = (capability) => capability === "titleProjection";
      const projectChatGptConversationTitle = async () => projection;
      ${successGate}
      throw new Error("create success gate did not return");
    };
  `)(projection);
  const evidence = await settleCreate();
  assert.equal(evidence.command_accepted, true);
  assert.equal(evidence.resource_available, true);
  assert.equal(evidence.rejected, false);
  assert.equal(evidence.stable_resource_ref_observed, true);
  assert.equal(evidence.lifecycle_observed, true);
  assert.equal(evidence.canonical_url_observed, true);
  assert.equal(evidence.accepted_message_observed, true);
  assert.equal(evidence.generation_status_observed, true);
  assert.equal(evidence.generation_owner, 17);
  assert.equal(evidence.result.accepted_user_message_ref, "provider-user-1");
  assert.deepEqual(evidence.result.title_projection, projection);
});

test("user sees a verified title even when the readback is slow | Given the provider applies the rename but answers slowly | When session.create projects its display label | Then the phase budgets keep the readback alive and one PATCH verifies it", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackTitles: ["Provider title", "Provider title", "Worker slow"],
  });
  const result = await project("Worker slow");

  assert.equal(result.status, "verified");
  assert.equal(result.changed, true);
  assert.equal(result.readback_verified, true);
  assert.equal(ctx.patchCalls.length, 1, "a slow readback must never trigger a second provider write");
});

test("user sees a verified title after the provider PATCH client aborts | Given the rename was applied but the request timed out client-side | When the readback observes the exact title | Then the create reports verified instead of a timeout", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackTitles: ["Provider title", "Worker aborted"],
    patchAbort: true,
  });
  const result = await project("Worker aborted");

  assert.equal(ctx.patchCalls.length, 1);
  assert.equal(result.status, "verified");
  assert.equal(result.changed, true);
  assert.equal(result.readback_verified, true);
});

test("user sees a verified title from the provider sidebar | Given the conversation read times out but the sidebar shows the label | When a title is projected | Then two stable sidebar samples verify it", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackFails: true,
    sidebarTitle: "Worker sidebar",
  });
  const result = await project("Worker sidebar");

  assert.equal(ctx.patchCalls.length, 1);
  assert.equal(result.status, "verified");
  assert.equal(result.readback_verified, true);
  assert.ok(ctx.readCount > 2, "the readback must keep polling the provider inside its own window");
});

test("user never gets a title verified from the Herdr page title | Given only document.title matches the label | When a title is projected | Then the projection stays unverified", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackTitles: ["Still provider title"],
    documentTitle: "Herdr project：Worker doc",
  });
  const result = await project("Herdr project：Worker doc");

  assert.equal(ctx.patchCalls.length, 1);
  assert.equal(result.status, "failed");
  assert.equal(result.readback_verified, false);
  assert.equal(result.reason, "title_projection_readback_unverified");
});

test("user never gets a title verified while the provider rejects the rename | Given the provider PATCH is rejected | When a title is projected | Then the projection fails without a readback claim", async () => {
  const { ctx, project } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    patchOk: false,
  });
  const result = await project("Worker rejected");

  assert.equal(ctx.patchCalls.length, 1);
  assert.equal(result.status, "failed");
  assert.equal(result.reason, "title_projection_provider_rejected");
  assert.equal(result.readback_verified, false);
});

test("user never gets a title written into another conversation | Given a scoped projection whose page already shows a different conversation | When the projection runs | Then nothing is read, written or recorded", async () => {
  const { ctx, project, target } = chatGptTitleProjectionHarness({ liveConversationId: "conv-OTHER" });
  const result = await project("Worker scoped", { conversationId: "conv-123" });

  assert.equal(result.status, "failed");
  assert.equal(result.reason, "title_projection_conversation_changed");
  assert.equal(result.readback_verified, false);
  assert.equal(ctx.patchCalls.length, 0, "a scoped projection never writes another conversation");
  assert.equal(ctx.readCount, 0, "a scoped projection does not even read another conversation");
  assert.equal(target(), null, "no target is recorded for a conversation the page is not showing");
});

test("user never gets a title written after the page moves mid-projection | Given a scoped projection whose page moves after the baseline read | When the single PATCH would run | Then the scope re-check blocks the write", async () => {
  const { ctx, project, target } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackTitles: ["Worker moved"],
    navigateAfterReads: 1,
  });
  const result = await project("Worker moved", { conversationId: "conv-123" });

  assert.equal(result.status, "failed");
  assert.equal(result.reason, "title_projection_conversation_changed");
  assert.equal(ctx.patchCalls.length, 0, "the write must not follow the live page id");
  assert.equal(ctx.readCount, 1, "the move is detected before the write");
  assert.equal(target(), null, "a moved page never records a target or a fresh baseline");
});

test("user keeps the label when the provider title already matched | Given the provider title already equals the label | When the projection runs | Then the target records the scope without a baseline that would fake an auto-title", async () => {
  const { ctx, project, target } = chatGptTitleProjectionHarness({ initialTitle: "Worker already" });
  const result = await project("Worker already");

  assert.equal(result.status, "verified");
  assert.equal(result.changed, false);
  assert.equal(ctx.patchCalls.length, 0);
  assert.deepEqual(target(), {
    title: "Worker already",
    conversationId: "conv-123",
    baselineTitle: null,
  }, "the label is never stored as its own baseline");
});

test("user never gets a newer target replaced by an in-flight read | Given a concurrent create installs a newer target during the projection read | When the read returns | Then the newer target survives and nothing is written", async () => {
  const newerTarget = { title: "Newer worker", conversationId: "conv-NEW", baselineTitle: "Other chat" };
  const { ctx, project, target } = chatGptTitleProjectionHarness({
    initialTitle: "Provider title",
    readbackTitles: ["Worker superseded"],
    installTargetOnRead: 1,
    newerTarget,
  });
  const result = await project("Worker superseded");

  assert.equal(result.status, "failed");
  assert.equal(result.reason, "title_projection_superseded");
  assert.equal(ctx.patchCalls.length, 0, "a superseded projection never writes");
  assert.deepEqual(target(), newerTarget, "the newer target is never replaced");
});

test("user keeps the previous baseline when the page moves on the projection read | Given the page moves during the re-apply's own read | When the watch is retried on the original conversation | Then the baseline is unchanged and exactly one PATCH is sent", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务"], navigateAfterReads: 3 });
  const target = { title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" };
  api.setTarget(target);

  const first = await api.reapply();
  assert.equal(ctx.patchCount, 0, "a moved page never writes");
  assert.equal(first, null);
  assert.equal(api.state().reapplied, false, "the watch stays unspent");
  assert.equal(api.state().target.baselineTitle, "New chat", "the moved read must not overwrite the baseline");

  // Back on the projected conversation the same watch must still re-apply once.
  ctx.liveConversationId = "conv-624";
  const second = await api.reapply();
  assert.equal(ctx.patchCount, 1, "exactly one PATCH after the retry");
  assert.deepEqual(ctx.patchedTitles, ["Herdr worker"]);
  assert.equal(second?.status, "verified");
  assert.equal(api.state().reapplied, true);
});

test("user keeps a manual rename that appears on the re-apply's own read | Given the provider auto-title was confirmed and the user then renamed | When the re-apply reads the title | Then nothing is written", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务", "下发任务", "User renamed"] });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0, "the last read is a user rename, not the auto-title");
  assert.equal(result?.status, "failed");
  assert.equal(result?.reason, "title_projection_title_changed");
  assert.equal(api.state().reapplied, true, "the watch is spent instead of retried");
});

test("user keeps a manual rename after an already-matching projection | Given the label was already applied and the user later renamed | When the first assistant turn settles | Then no provider write happens", async () => {
  const { ctx, project, target } = chatGptTitleProjectionHarness({ initialTitle: "Herdr worker" });
  assert.equal((await project("Herdr worker")).status, "verified");
  assert.equal(ctx.patchCalls.length, 0);

  const { ctx: reapplyCtx, api } = chatGptTitleReapplyHarness({
    titles: ["User renamed"],
    liveConversationId: "conv-123",
  });
  api.setTarget(target());
  const result = await api.reapply();

  assert.equal(reapplyCtx.patchCount, 0, "a rename after an already-matching projection is never overwritten");
  assert.equal(result, null);
  assert.equal(api.state().reapplied, true);
});

test("ChatGPT required_apps selects a real composer app pill and fails closed on ambiguity", () => {
  // Direct @ typing triggers the provider suggestion list; a unique visible
  // candidate and a real selected pill are still mandatory before submit.
  // Candidates come only from the popup the composer itself owns through its
  // own association attributes; a document-wide popup/menu scan is never a
  // fallback and substring text is never a keyword match.
  assert.ok(wakeSource.indexOf("await insertMainWorld('@', selector")
    < wakeSource.indexOf("await insertMainWorld(app, selector, true)"));
  // Rejections carry fixed-shape DOM diagnostics captured before cleanup.
});

test("user keeps Herdr attached across auto turns | Given one Herdr-enabled conversation | When Auto wakes continue the thread | Then only Herdr-generated turns reassert the app requirement", () => {
  const routeStart = backgroundSource.indexOf("async function routeWakeAttempt(");
  const routeEnd = backgroundSource.indexOf("async function deliverWakeToTab(", routeStart);
  assert.ok(routeStart >= 0 && routeEnd > routeStart);
  const route = backgroundSource.slice(routeStart, routeEnd);

  const wakeStart = wakeSource.indexOf("async function performWake(data)");
  const wakeEnd = wakeSource.indexOf("\n  // ---- Delivery confirmation", wakeStart);
  assert.ok(wakeStart >= 0 && wakeEnd > wakeStart);
  const wake = wakeSource.slice(wakeStart, wakeEnd);
  assert.match(wake, /const requiredApps =/);
  assert.match(wake, /if \(requiredApps\.length > 0\)/);
  assert.match(wake, /ensureRequiredComposerApps\(requiredApps\)/);
  assert.doesNotMatch(wake, /ensureHerdrComposerReference/);
  const resumeStart = wake.indexOf("if (resumeOnly) {");
  const resumeEnd = wake.indexOf("if (clearBeforeInsert) await clearComposer();", resumeStart);
  assert.ok(resumeStart >= 0 && resumeEnd > resumeStart);
  const resume = wake.slice(resumeStart, resumeEnd);
  assert.match(resume, /ensureRequiredComposerApps\(requiredApps\)/);
  assert.ok(resume.indexOf("ensureRequiredComposerApps(requiredApps)") < resume.indexOf("submitWakeText()"),
    "resume-only submission must restore the required App before the single-shot submit");
  assert.doesNotMatch(resume, /await submit\(\)/,
    "resume-only must not fall back to the retrying submit loop");
  const clearBeforeInsert = wake.indexOf("if (clearBeforeInsert) await clearComposer()");
  const mainAppSelection = wake.indexOf("let appSelection = { ok: true, apps: [] }");
  assert.ok(clearBeforeInsert >= 0 && mainAppSelection > clearBeforeInsert,
    "normal wake replacement clears stale text before selecting the required App");
});

test("user keeps Herdr attached on queued next-turn delivery | Given a bound ChatGPT conversation with an observed Herdr app keyword | When Queue delivers the next user turn | Then the delivery reuses only the observed app identity and never guesses an unknown keyword", () => {
  const queueStart = wakeSource.indexOf('if (msg?.type === "h2w_queue_deliver")');
  const queueEnd = wakeSource.indexOf('if (msg?.type === "h2w_wake")', queueStart);
  assert.ok(queueStart >= 0 && queueEnd > queueStart);
  const queue = wakeSource.slice(queueStart, queueEnd);
  assert.match(queue, /const queuedSelectedApps =/);
  const enqueueStart = wakeSource.indexOf("async function queueCurrentComposerMessage()");
  const enqueueEnd = wakeSource.indexOf("\n  function ensureQueuedInsertButton", enqueueStart);
  assert.ok(enqueueStart >= 0 && enqueueEnd > enqueueStart);
  const enqueue = wakeSource.slice(enqueueStart, enqueueEnd);
  assert.match(enqueue, /getComposerTextWithoutAppPills/);
  assert.match(enqueue, /selectedAppsBeforeQueue/);
  assert.match(enqueue, /ensureRequiredComposerApps\(selectedAppsBeforeQueue\)/);
  assert.ok(enqueue.indexOf("await clearComposer()") < enqueue.indexOf("ensureRequiredComposerApps(selectedAppsBeforeQueue)"),
    "queue must restore provider-owned App pills after clearing queued text");
});

// Regression: session.create must not passively deadlock on a Browser Registry
// scope only a freshly-created ChatGPT tab's content script can publish. After
// a worker reload or a slow Project mount the fresh tab's registration can lag
// the create scope-gate, so the handler used to time out its passive wait and
// misreport a healthy create as resource_unavailable — with a visible new tab
// already open but no authoritative create command ever delivered. The fix
// actively probes the exact tab with the non-mutating h2w_get_convkey identity
// handshake (which drives lazy registerCurrentConversation registration) while
// retaining the account/space/generation equality gate. Old code never probes,
// so the scope never materializes and the create still fails closed.
const contentActuationEvidenceWithReasonSource = (() => {
  const start = backgroundSource.indexOf("function contentActuationEvidenceWithReason(");
  const end = backgroundSource.indexOf("function unavailableBrowserActuationEvidence(", start);
  assert.ok(start >= 0 && end > start, "content evidence reason helper must remain extractable");
  return backgroundSource.slice(start, end);
})();

const recoverBrowserSessionTargetSource = (() => {
  const start = backgroundSource.indexOf("async function recoverBrowserSessionTarget(");
  const end = backgroundSource.indexOf("async function resolveBrowserCreateAnchorWindow({", start);
  assert.ok(start >= 0 && end > start, "session target recovery helper must remain extractable");
  return backgroundSource.slice(start, end);
})();
const createAnchorSource2 = (() => {
  const start = backgroundSource.indexOf("async function resolveBrowserCreateAnchorWindow({");
  const end = backgroundSource.indexOf("async function handleBrowserActuation", start);
  assert.ok(start >= 0 && end > start, "create anchor helper must remain extractable");
  return backgroundSource.slice(start, end);
})();
const createBranchSource = (() => {
  const start = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.create")');
  const end = backgroundSource.indexOf('if (operation === "herdr_mcp.browser_session.open")', start);
  assert.ok(start >= 0 && end > start, "create branch must remain extractable");
  return backgroundSource.slice(start, end);
})();

function createActuationBranchHarness({
  publishOnProbe = true,
  publishOnProbeAttempt = 1,
  contentMode = "success",
  probeReadyAfterMs = 0,
  probeReply = null,
} = {}) {
  // Virtual clock: each 200ms handshake-loop tick advances the clock, so the
  // scope-gate deadline (BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS) elapses
  // after a bounded number of cheap synchronous iterations.
  const clock = { value: 1_000_000 };
  const dateShim = { now: () => clock.value };
  const setTimeoutShim = (fn) => { clock.value += 200; fn(); return 0; };

  const tabs = new Map();
  const browserTabScopes = new Map();
  const browserSessionTargets = new Map();
  const postCalls = [];
  const actuationMessages = [];
  const removedTabs = [];
  let nextTabId = 100;
  let identityProbeAttempts = 0;
  let firstIdentityProbeAt = 0;
  const liveScopesByTab = new Map();

  const chrome = {
    tabs: {
      async get(tabId) {
        const t = tabs.get(tabId);
        if (!t) throw new Error(`tab ${tabId} missing`);
        return { ...t };
      },
      async query() {
        return [...tabs.values()].map((t) => ({ id: t.id, url: t.url, status: "complete" }));
      },
      async create(info) {
        const id = nextTabId++;
        const tab = { id, url: info.url, windowId: info.windowId ?? null };
        tabs.set(id, tab);
        return { ...tab };
      },
      async remove(tabId) {
        removedTabs.push(tabId);
        if (!tabs.delete(tabId)) throw new Error(`tab ${tabId} missing`);
      },
      async sendMessage(tabId, message) {
        if (message?.type === "h2w_get_convkey") {
          identityProbeAttempts += 1;
          if (!firstIdentityProbeAt) firstIdentityProbeAt = clock.value;
          // Content scripts inject at document_idle: on a slow network the
          // identity handshake rejects until the content script becomes ready.
          if (probeReadyAfterMs > 0
              && clock.value - firstIdentityProbeAt < probeReadyAfterMs) {
            throw new Error("Could not establish connection. Receiving end does not exist.");
          }
          if (publishOnProbe && identityProbeAttempts >= publishOnProbeAttempt) {
            // The content-script identity handshake drives lazy registration,
            // which publishes the tab's Browser Registry scope on the next poll.
            if (liveScopesByTab.has(tabId)) browserTabScopes.set(tabId, liveScopesByTab.get(tabId));
          }
          return probeReply || {};
        }
        return {};
      },
    },
  };
  const activeH2WTabUrlsForProvider = async () => ["https://chatgpt.com/*"];
  const browserConversationInfo = (provider, url) => provider === "chatgpt" ? chatGptConversationInfo(url) : null;
  const browserConversationInfoFromSupportedUrl = (rawUrl) => {
    const info = chatGptConversationInfo(rawUrl);
    return info ? { ...info } : null;
  };
  const sendTabMessageWithTimeout = async (tabId, message) => chrome.tabs.sendMessage(tabId, message);
  const unavailable = (expectedGeneration, reason, observedGeneration = expectedGeneration) => ({
    observed_generation: Math.max(1, Number(observedGeneration) || Number(expectedGeneration) || 1),
    command_accepted: false, browser_online: false, resource_available: false, rejected: false,
    stable_resource_ref_observed: false, lifecycle_observed: false, canonical_url_observed: false,
    accepted_message_observed: false, message_baseline_advanced: false,
    reasoning_effort_readback: null, required_apps_readback: [],
    generation_owner: null, generation_status_observed: false, generation_stopped: false,
    result: { error: reason },
  });
  const postBrowserActuationEvidence = async (id, evidence) => { postCalls.push({ id, evidence }); };
  const protectBoundTab = async () => {};
  const sendBrowserActuationTabMessage = async (tabId, message) => {
    actuationMessages.push({ tabId, message });
    if (contentMode === "throw") throw new Error("content dispatch failed");
    if (contentMode === "missing") return {};
    if (contentMode === "unavailable-missing-reason") {
      return {
        evidence: {
          observed_generation: 17,
          command_accepted: false,
          browser_online: true,
          resource_available: false,
          rejected: false,
          stable_resource_ref_observed: false,
          lifecycle_observed: false,
          canonical_url_observed: false,
          accepted_message_observed: false,
          message_baseline_advanced: false,
          reasoning_effort_readback: null,
          required_apps_readback: [],
          generation_owner: null,
          generation_status_observed: false,
          generation_stopped: false,
          result: null,
        },
      };
    }
    return {
      evidence: {
        observed_generation: 17,
        command_accepted: true,
        browser_online: true,
        resource_available: true,
        rejected: false,
        stable_resource_ref_observed: true,
        lifecycle_observed: true,
        canonical_url_observed: true,
        accepted_message_observed: true,
        message_baseline_advanced: false,
        reasoning_effort_readback: null,
        required_apps_readback: [],
        generation_owner: 17,
        generation_status_observed: true,
        generation_stopped: false,
        result: null,
      },
    };
  };

  const actuate = new Function(
    "chrome", "browserTabScopes", "browserSessionTargets", "activeH2WTabUrlsForProvider",
    "browserConversationInfo", "browserConversationInfoFromSupportedUrl",
    "sendTabMessageWithTimeout",
    "postBrowserActuationEvidence", "protectBoundTab", "sendBrowserActuationTabMessage",
    "unavailableBrowserActuationEvidence", "BROWSER_CREATE_CONTENT_TIMEOUT_MS",
    "BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS", "BROWSER_IDENTITY_SHAPE_CODES",
    "BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS", "Date", "setTimeout",
    `async function __actuate(command) {\n` +
    `const actuationId = String(command?.actuation_id || "");\n` +
    `const dispatchId = String(command?.dispatch_id || "");\n` +
    `const operation = String(command?.operation || "");\n` +
    `const expectedGeneration = Number(command?.expected_generation || 0);\n` +
    `const params = command?.params && typeof command.params === "object" ? command.params : {};\n` +
    `${contentActuationEvidenceWithReasonSource}\n${recoverBrowserSessionTargetSource}\n${createAnchorSource2}\n${createBranchSource}\n}\nreturn __actuate;`,
  )(chrome, browserTabScopes, browserSessionTargets, activeH2WTabUrlsForProvider,
    browserConversationInfo, browserConversationInfoFromSupportedUrl,
    sendTabMessageWithTimeout,
    postBrowserActuationEvidence, protectBoundTab, sendBrowserActuationTabMessage,
    unavailable, BROWSER_CREATE_CONTENT_TIMEOUT_MS, BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS,
    BROWSER_IDENTITY_SHAPE_CODES, BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS, dateShim, setTimeoutShim);

  return {
    actuate,
    postCalls,
    actuationMessages,
    browserTabScopes,
    browserSessionTargets,
    tabs,
    removedTabs,
    liveScopesByTab,
    identityProbeAttempts: () => identityProbeAttempts,
    dateShim,
  };
}

test("session.create closes the startup scope deadlock with a non-mutating identity probe", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness();
  const sourceTabId = 71;
  harness.browserTabScopes.set(sourceTabId, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(sourceTabId, { id: sourceTabId, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });
  // The freshly-created tab (id 100) will only publish its scope on the
  // non-mutating h2w_get_convkey probe, not on a passive poll.
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  const actuate = harness.actuate;
  await actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "0".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "1".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 8; i += 1) await Promise.resolve();

  // The gate must not deadlock: the authoritative create command is delivered
  // to the exact freshly-created tab (window affinity preserved, new tab id 100).
  assert.deepEqual(harness.actuationMessages.map((m) => m.tabId), [100]);
  assert.equal(
    harness.actuationMessages[0].message.command.operation,
    "herdr_mcp.browser_session.create",
  );
  // On probe-driven scope success the create proceeds and reports resource_available.
  assert.ok(harness.postCalls.length > 0, "create must post actuation evidence");
  const success = harness.postCalls.find((c) => c.evidence?.resource_available === true);
  assert.ok(success, "probe-driven create must complete with resource_available=true");
  assert.equal(success.evidence.command_accepted, true);
  assert.equal(harness.postCalls.some((c) => c.evidence?.resource_available === false), false);
});

test("user Given a late ChatGPT content script When create retries read-only identity probes Then the matching scope is accepted without retrying the mutation", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({ publishOnProbeAttempt: 3 });
  harness.browserTabScopes.set(71, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(71, { id: 71, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "9".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "a".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 12; i += 1) await Promise.resolve();

  assert.ok(
    harness.identityProbeAttempts() >= 3,
    "late content injection must trigger another read-only identity probe",
  );
  assert.deepEqual(
    harness.actuationMessages.map((message) => message.tabId),
    [100],
    "the create mutation must still be delivered exactly once",
  );
  const success = harness.postCalls.find((call) => call.evidence?.resource_available === true);
  assert.ok(success, "late scope registration must still complete the create actuation");
  assert.equal(success.evidence.command_accepted, true);
  assert.equal(
    harness.postCalls.some((call) => call.evidence?.result?.error === "browser_create_scope_unavailable"),
    false,
  );
});

test("user keeps the create-scope handshake window ahead of a slow content script | Given the create-scope handshake timeout declared in background.js | When the 12s-ready scenario is compared with the fixed bounds | Then the handshake timeout is at least 25s and the scenario is strictly between 8s and that timeout", () => {
  assert.ok(
    BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS >= 25_000,
    `create-scope handshake timeout must stay >= 25_000ms, got ${BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS}`,
  );
  assert.ok(
    LATE_CONTENT_SCRIPT_READY_MS > 8000
      && LATE_CONTENT_SCRIPT_READY_MS < BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS,
    `the 12s-ready scenario (${LATE_CONTENT_SCRIPT_READY_MS}ms) must lie strictly between 8000ms and ${BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS}ms`,
  );
});

test("user sees which Project identity payload refused the create | Given a Project tab whose identity handshake reports an unprovable namespace and never publishes a scope | When the create gate gives up | Then the failed-create evidence carries the bounded shape codes and the precise registration status", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({
    publishOnProbe: false,
    probeReply: {
      convKey: `https://chatgpt.com/g/${projectId}`,
      site: "chatgpt",
      registrationStatus: "id_namespace_unconfirmed",
      identityRelation: "not_observed",
      contactProof: "both_emails_missing",
      bearerRelation: "not_observed",
      identityShape: {
        me_user_id: "me_user_id_present",
        session_user_id: "session_user_id_absent",
        session_top_id: "session_top_id_absent",
        id_comparison: "single_user_id_present",
        me_account_id: "me_account_id_absent",
        // Non-conforming extras must never reach the evidence.
        session_user_id_value: "user-1234567890",
      },
    },
  });
  const sourceTabId = 71;
  harness.browserTabScopes.set(sourceTabId, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(sourceTabId, { id: sourceTabId, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "e".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "e".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 12; i += 1) await Promise.resolve();

  assert.equal(harness.actuationMessages.length, 0, "an unprovable identity must never submit");
  const failure = harness.postCalls.find((call) => call.evidence?.resource_available === false);
  assert.ok(failure, "the create must fail closed with evidence");
  assert.equal(failure.evidence.result?.error, "browser_create_scope_unavailable");
  assert.equal(failure.evidence.result?.phase, "scope_handshake");
  assert.equal(failure.evidence.result?.registration_status, "id_namespace_unconfirmed");
  assert.equal(failure.evidence.result?.me_user_id_shape, "me_user_id_present");
  assert.equal(failure.evidence.result?.session_user_id_shape, "session_user_id_absent");
  assert.equal(failure.evidence.result?.session_top_id_shape, "session_top_id_absent");
  assert.equal(failure.evidence.result?.id_namespace_comparison, "single_user_id_present");
  assert.equal(failure.evidence.result?.me_account_id_shape, "me_account_id_absent");
  assert.equal(failure.evidence.result?.message_submitted, false);
  assert.equal(JSON.stringify(failure.evidence).includes("user-1234567890"), false,
    "no provider identifier may cross into evidence");
});

test("user create still completes after document_idle injection | Given a freshly created tab whose identity probes reject and whose scope is not registered until ~12s after tab creation | When the content script becomes ready and publishes the matching scope | Then the create command is delivered to that tab instead of failing with scope_unavailable", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({ probeReadyAfterMs: LATE_CONTENT_SCRIPT_READY_MS });
  const sourceTabId = 71;
  harness.browserTabScopes.set(sourceTabId, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(sourceTabId, { id: sourceTabId, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });
  // The freshly-created tab (id 100) publishes its scope only once its content
  // script becomes ready ~12s after tab creation, after many rejected probes.
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "c".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "c".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 12; i += 1) await Promise.resolve();

  assert.ok(
    harness.identityProbeAttempts() >= 20,
    "the handshake must keep probing on a bounded cadence while the content script is not ready",
  );
  assert.deepEqual(
    harness.actuationMessages.map((message) => message.tabId),
    [100],
    "the create command must be delivered to the freshly-created tab once the scope arrives",
  );
  assert.equal(
    harness.actuationMessages[0].message.command.operation,
    "herdr_mcp.browser_session.create",
  );
  const success = harness.postCalls.find((call) => call.evidence?.resource_available === true);
  assert.ok(success, "a scope published ~12s after tab creation must still complete the create actuation");
  assert.equal(success.evidence.command_accepted, true);
  assert.equal(
    harness.postCalls.some((call) => call.evidence?.result?.error === "browser_create_scope_unavailable"),
    false,
  );
});

test("user create fails closed at the extended handshake deadline | Given the fresh tab's content script never becomes ready and no scope is published before the 30s scope deadline | When the create actuation settles | Then browser_create_scope_unavailable is reported with phase scope_handshake, nothing submitted, and the tab removed", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({ probeReadyAfterMs: 60_000 });
  const sourceTabId = 71;
  harness.browserTabScopes.set(sourceTabId, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(sourceTabId, { id: sourceTabId, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "d".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "d".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 12; i += 1) await Promise.resolve();

  assert.equal(harness.actuationMessages.length, 0, "no create command may be submitted without a matching scope");
  const failure = harness.postCalls.find((call) => call.evidence?.resource_available === false);
  assert.ok(failure, "a scope that never arrives before the deadline must fail closed");
  assert.equal(failure.evidence.command_accepted, false);
  assert.equal(failure.evidence.result?.error, "browser_create_scope_unavailable");
  assert.equal(failure.evidence.result?.phase, "scope_handshake");
  assert.equal(failure.evidence.result?.scope_failure, "content_script_unavailable");
  assert.equal(failure.evidence.result?.message_submitted, false);
  assert.equal(failure.evidence.result?.tab_opened, true);
  assert.equal(failure.evidence.result?.tab_closed, true);
  assert.equal(failure.evidence.result?.tab_cleanup_verified, true);
  assert.deepEqual(harness.removedTabs, [100]);
  assert.equal(harness.tabs.has(100), false);
  assert.equal(harness.tabs.has(sourceTabId), true, "scope cleanup must not close the user's anchor tab");
});

test("user receives a precise boundary reason | Given fresh create content reports unavailable without a reason | When background settles the actuation | Then the missing content reason is classified", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({ contentMode: "unavailable-missing-reason" });
  harness.browserTabScopes.set(71, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(71, { id: 71, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "9".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "9".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 12; i += 1) await Promise.resolve();

  const evidence = harness.postCalls.at(-1)?.evidence;
  assert.equal(evidence?.resource_available, false);
  assert.equal(evidence?.result?.error, "browser_create_content_reason_missing");
});

test("user Given a fresh ChatGPT create When the content response is missing Then the exact machine reason is preserved", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({ contentMode: "missing" });
  harness.browserTabScopes.set(71, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(71, { id: 71, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "5".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "6".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 12; i += 1) await Promise.resolve();

  const evidence = harness.postCalls.at(-1)?.evidence;
  assert.equal(evidence?.command_accepted, true);
  assert.equal(evidence?.resource_available, true);
  assert.equal(evidence?.result?.error, "browser_create_content_response_missing");
});

test("user Given a fresh ChatGPT create When content dispatch throws Then the exact machine reason is preserved", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({ contentMode: "throw" });
  harness.browserTabScopes.set(71, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(71, { id: 71, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "7".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "8".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 12; i += 1) await Promise.resolve();

  const evidence = harness.postCalls.at(-1)?.evidence;
  assert.equal(evidence?.command_accepted, true);
  assert.equal(evidence?.resource_available, true);
  assert.equal(evidence?.result?.error, "browser_create_content_dispatch_failed");
  assert.equal(evidence?.result?.tab_opened, true);
  assert.equal(evidence?.result?.tab_closed, true);
  assert.equal(evidence?.result?.tab_cleanup_verified, true);
  assert.deepEqual(harness.removedTabs, [100]);
  assert.equal(harness.tabs.has(71), true, "content failure cleanup must preserve the user's anchor tab");
});

test("user can create two independent workers | Given one exact Project scope spans multiple windows and the original source tab is unavailable | When two session.create mutations run consecutively while sibling workers are generating | Then each mutation opens and delivers only to its own fresh tab", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const sourceSessionRef = "br_" + "3".repeat(64);
  const harness = createActuationBranchHarness();
  harness.browserTabScopes.set(71, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17, executionState: "generating",
  });
  harness.browserTabScopes.set(72, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17, executionState: "generating",
  });
  harness.tabs.set(71, { id: 71, url: `https://chatgpt.com/g/${projectId}/c/worker-a`, windowId: 22 });
  harness.tabs.set(72, { id: 72, url: `https://chatgpt.com/g/${projectId}/c/worker-b`, windowId: 11 });
  harness.liveScopesByTab.set(100, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.liveScopesByTab.set(101, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });

  for (const [suffix, reservationDigit] of [["a", "4"], ["b", "5"]]) {
    await harness.actuate({
      protocol: "herdr-browser-actuation/v1",
      actuation_id: "ba_" + suffix.repeat(16),
      operation: "herdr_mcp.browser_session.create",
      expected_generation: 17,
      params: {
        provider: "chatgpt",
        account_ref: accountRef,
        space_ref: spaceRef,
        source_session_ref: sourceSessionRef,
        reservation_ref: "bsr_" + reservationDigit.repeat(64),
        launch_url: `https://chatgpt.com/g/${projectId}`,
      },
    });
    for (let i = 0; i < 8; i += 1) await Promise.resolve();
  }

  assert.deepEqual(harness.actuationMessages.map((message) => message.tabId), [100, 101]);
  assert.equal(harness.tabs.get(100)?.windowId, 11);
  assert.equal(harness.tabs.get(101)?.windowId, 11);
  assert.equal(harness.postCalls.filter((call) => call.evidence?.command_accepted === true).length, 2);
  assert.equal(
    harness.postCalls.some((call) => call.evidence?.result?.error === "source_session_unavailable"),
    false,
  );
});

test("session.create still fails closed when the fresh tab can never be identified", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness({ publishOnProbe: false });
  const sourceTabId = 71;
  harness.browserTabScopes.set(sourceTabId, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(sourceTabId, { id: sourceTabId, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });

  const actuate = harness.actuate;
  await actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "0".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      reservation_ref: "bsr_" + "1".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });
  for (let i = 0; i < 60; i += 1) await Promise.resolve();

  assert.equal(harness.actuationMessages.length, 0, "no create command may be delivered without a matching scope");
  const failure = harness.postCalls.find((c) => c.evidence?.resource_available === false);
  assert.ok(failure, "unidentifiable fresh tab must fail closed with resource_available=false");
  assert.equal(failure.evidence.command_accepted, false);
  assert.equal(failure.evidence.result?.error, "browser_create_scope_unavailable");
  assert.equal(failure.evidence.browser_online, true);
  assert.equal(failure.evidence.result?.phase, "scope_handshake");
  assert.equal(failure.evidence.result?.message_submitted, false);
  assert.equal(failure.evidence.result?.retry_safe, true);
  assert.equal(failure.evidence.result?.tab_opened, true);
  assert.equal(failure.evidence.result?.tab_closed, true);
  assert.equal(failure.evidence.result?.tab_cleanup_verified, true);
  assert.deepEqual(harness.removedTabs, [100]);
  assert.equal(harness.tabs.has(100), false);
  assert.equal(harness.tabs.has(sourceTabId), true, "scope cleanup must not close the user's anchor tab");
});

test("user still fails closed after source recovery | Given source affinity falls back to an exact Project scope | When the fresh tab never proves that scope | Then no create command is delivered", async () => {
  const accountRef = "br_account_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
  const spaceRef = "br_space_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
  const projectId = "g-p-6a89c078669481918c8eb70fdfd3d978";
  const harness = createActuationBranchHarness();
  const sourceTabId = 71;
  harness.browserTabScopes.set(sourceTabId, {
    provider: "chatgpt", accountRef, spaceRef, observationGeneration: 17,
  });
  harness.tabs.set(sourceTabId, { id: sourceTabId, url: `https://chatgpt.com/g/${projectId}/project`, windowId: 11 });

  await harness.actuate({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "2".repeat(16),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      account_ref: accountRef,
      space_ref: spaceRef,
      source_session_ref: "br_" + "3".repeat(64),
      reservation_ref: "bsr_" + "4".repeat(64),
      launch_url: `https://chatgpt.com/g/${projectId}`,
    },
  });

  const failure = harness.postCalls.find((c) => c.evidence?.resource_available === false);
  assert.ok(failure, "unverified fresh tab must fail closed");
  assert.equal(failure.evidence.command_accepted, false);
  assert.equal(failure.evidence.result?.error, "browser_create_scope_unavailable");
  assert.equal(harness.actuationMessages.length, 0);
});

test('user mentions an App in ChatGPT | Given an inline-mention App pill | When the composer is inspected | Then the pill is recognised only with provider identity attributes', () => {
  const adapter = readFileSync(new URL('../extension/content/injector/chatgpt.js', import.meta.url), 'utf8');
  assert.match(adapter, /span\[data-appearance="inline-mention"\]\[app-mention-name\]\[app-mention-path\]/);
  assert.match(adapter, /for \(const keyword of this\.getInlineAppMentionKeywords\(input\)\) selected\.add\(keyword\);/);
  assert.match(adapter, /for \(const node of this\.getInlineAppMentionNodes\(clone\)\) node\.remove\(\);/);
  assert.match(adapter, /\^\[a-z0-9_-\]\{1,64\}\$/);
});

// Shared harness for the submit-acceptance rules. It extracts the real
// evidence + command sources from wake.js so the tests exercise the shipped
// acceptance logic instead of source text alone.
function browserSubmitAcceptanceHarness(ctx = {}) {
  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const commandStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", commandStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart, "browser evidence helpers must remain extractable");
  assert.ok(commandStart >= 0 && commandEnd > commandStart, "browser actuation command must remain extractable");
  const helperStart = wakeSource.indexOf("  // The exact Unicode White_Space set Rust");
  const helperEnd = wakeSource.indexOf("\n  function providerCanonicalConversationObserved()", helperStart);
  assert.ok(helperStart >= 0 && helperEnd > helperStart, "exact acceptance helpers must remain extractable");
  const evidenceSource = wakeSource.slice(evidenceStart, evidenceEnd);
  const helperSource = wakeSource.slice(helperStart, helperEnd);
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  assert.ok(baselineHelperStart >= 0 && baselineHelperStart < commandStart,
    "the baseline enum classifier must accompany the isolated command");
  const commandSource = wakeSource.slice(baselineHelperStart, commandEnd);
  return new Function("ctx", `
    const crypto = ctx.crypto;
    const ADAPTER = {
      name: "chatgpt",
      capabilities: { browserActuation: true, sessionCreate: true, chatModeGuard: true },
      prepareBrowserActuation: async () => ({ ok: true, switched: false }),
      getConversationKey: () => ctx.currentConvKey,
      getCanonicalConversationUrl: () => ctx.canonicalUrl === "" ? "" : "https://chatgpt.com/c/current",
      getInputEl: () => ({}),
      inputHasContent: () => ctx.inputHasContent === true,
      getAcceptedUserAppIdentity: (messageId) => (typeof ctx.acceptedUserApps === "function"
        ? ctx.acceptedUserApps(messageId)
        : []),
    };
    const chatGptConversationId = () => {
      const match = String(ADAPTER.getConversationKey() || "").match(/\\/c\\/([^/?#]+)/);
      return match ? match[1] : null;
    };
    const sessionStorage = { setItem: () => {}, removeItem: () => {} };
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
    let registeredBrowserSessionRef = ctx.registeredSessionRef || null;
    let registeredBrowserGeneration = 17;
    let registeredConvKey = ctx.registeredConvKey || null;
    const registerCurrentConversation = async () => { ctx.registers = (ctx.registers || 0) + 1; };
    const currentHerdrRequiredApps = () => ctx.herdrApps || [];
    const providerCanonicalConversationObserved = () => ctx.canonicalObserved !== false;
    const document = { hidden: false };
    const isTurnInProgress = () => ctx.turnInProgress === true;
    const runtimeAlive = () => true;
    const BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS = 30000;
    const acceptedDispatchAssignments = new Map();
    const Date = { now: () => ctx.now || 0 };
    const wait = async (ms = 0) => { ctx.now = (ctx.now || 0) + Math.max(1, ms); };
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    let snapshotIndex = 0;
    const fetchChatGptConversationSnapshot = async () => {
      const snapshots = ctx.snapshots || [];
      const value = snapshots[Math.min(snapshotIndex, snapshots.length - 1)] || { ok: false };
      snapshotIndex += 1;
      return value;
    };
    let userSnapshotIndex = 0;
    const providerMessageSnapshot = (role) => {
      if (role === "assistant") return ctx.assistantSnapshot || { messageId: null, text: "", count: 0 };
      const first = userSnapshotIndex === 0;
      userSnapshotIndex += 1;
      return first ? ctx.domBefore : ctx.domAfter;
    };
    const performWake = async (args) => {
      ctx.wakeArgs = ctx.wakeArgs || [];
      ctx.wakeArgs.push(args);
      if (typeof ctx.afterWake === "function") ctx.afterWake();
      return ctx.wakeResult || { ok: true };
    };
    const projectChatGptConversationTitle = async () => ({
      status: "unsupported",
      changed: null,
      provider: "chatgpt",
      readback_verified: false,
      reason: "title_projection_unsupported",
    });
    ${evidenceSource}
    ${helperSource}
    ${commandSource}
    return performBrowserActuationCommand;
  `)({ crypto: webcrypto, ...ctx });
}

test("user can service nested submit requests | Given one Dispatch with a pending content response | When the browser actuation push event arrives | Then the shared push handler releases without waiting for content", async () => {
  const start = backgroundSource.indexOf("async function handlePushBlock(");
  const end = backgroundSource.indexOf('  if (event === "hello")', start);
  assert.ok(start >= 0 && end > start);
  let releaseContent;
  const content = new Promise((resolve) => { releaseContent = resolve; });
  let evidencePosted = false;
  const handler = new Function("handleBrowserActuation", "callLog",
    backgroundSource.slice(start, end) + "\n}\nreturn handlePushBlock;")(
    async () => { await content; evidencePosted = true; },
    () => {},
  );
  const pushEvent = 'event: browser_actuation\ndata: {"operation":"herdr_mcp.browser_dispatch.submit"}';
  const processing = handler(pushEvent);
  let pushReleased = false;
  void processing.then(() => { pushReleased = true; });
  for (let i = 0; i < 6; i += 1) await Promise.resolve();
  const releasedBeforeContent = pushReleased;
  releaseContent();
  await processing;
  for (let i = 0; i < 4; i += 1) await Promise.resolve();
  assert.equal(releasedBeforeContent, true, "Dispatch must not starve nested service-worker requests");
  assert.equal(evidencePosted, true, "the original attempt still completes exactly once");
});

test("user refuses dispatch before mutation | Given the provider user-message baseline is unreadable | When dispatch.submit starts | Then no provider mutation is attempted and the refusal is a fixed enum", async () => {
  const act = browserSubmitAcceptanceHarness({
    currentConvKey: "https://chatgpt.com/c/current",
    snapshots: [{ ok: false }, { ok: false }],
    domBefore: { messageId: "user-1", exactMessageId: true, text: "previous turn", count: 1 },
    domAfter: { messageId: "user-1", exactMessageId: true, text: "previous turn", count: 1 },
  });

  const result = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/current",
    params: { message: "next turn", required_apps: [] },
  });

  assert.equal(result.command_accepted, false);
  assert.equal(result.rejected, true);
  assert.equal(result.accepted_message_observed, false);
  assert.equal(result.generation_owner, null);
  assert.equal(result.result?.error, "browser_dispatch_baseline_unavailable");
});

test("user dispatch does not adopt a short overlapping turn | Given a submitted prompt that contains 'ok' | When a new user turn is only 'ok' | Then delivery stays uncertain and no accepted user message is recorded", async () => {
  const prompt = "Please reply with ok once the patch is ready and the tests pass.";
  const act = browserSubmitAcceptanceHarness({
    currentConvKey: "https://chatgpt.com/c/current",
    snapshots: [
      { ok: true, userMessageId: "user-1", userText: "previous turn" },
      { ok: true, userMessageId: "user-2", userText: "ok" },
    ],
    domBefore: { messageId: "user-1", exactMessageId: true, text: "previous turn", count: 1 },
    domAfter: { messageId: "user-2", exactMessageId: true, text: "ok", count: 2 },
  });

  const result = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/current",
    params: { message: prompt, required_apps: [] },
  });

  assert.equal(result.command_accepted, true);
  assert.equal(result.accepted_message_observed, false);
  assert.equal(result.message_baseline_advanced, false);
  assert.equal(result.generation_owner, null);
  assert.equal(result.result, undefined, "a short foreign turn inside the prompt must not become the accepted user message");
});

test("user dispatch ignores an idle prior generation | Given the conversation is idle on an assistant node | When no new generation starts | Then generation_status_observed remains false", async () => {
  const act = browserSubmitAcceptanceHarness({
    currentConvKey: "https://chatgpt.com/c/current",
    snapshots: [
      { ok: true, userMessageId: "user-1", userText: "previous turn", currentNodeRole: "assistant" },
      { ok: true, userMessageId: "user-2", userText: "next turn", currentNodeRole: "assistant" },
    ],
    domBefore: { messageId: "user-1", exactMessageId: true, text: "previous turn", count: 1 },
    domAfter: { messageId: "user-2", exactMessageId: true, text: "next turn", count: 2 },
    assistantSnapshot: { messageId: "assistant-1", text: "previous answer", count: 1 },
    turnInProgress: false,
  });

  const result = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/current",
    params: { message: "next turn", required_apps: [] },
  });

  assert.equal(result.accepted_message_observed, true);
  assert.equal(result.result.accepted_user_message_ref, "user-2");
  assert.match(result.result.accepted_user_text_canonical_sha256, /^[0-9a-f]{64}$/);
  assert.equal(result.generation_status_observed, false, "an idle pre-existing conversation is not an observed generation");
  assert.equal(result.generation_owner, null, "dispatch must not claim generation ownership without proof");
});

test("user create does not adopt a foreign conversation | Given a Project-home tab whose URL changes to an existing conversation with different user text | When session.create submits | Then delivery proof is absent and the conversation is not registered", async () => {
  const ctx = {
    currentConvKey: "https://chatgpt.com/g/g-p-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    canonicalObserved: true,
    snapshots: [
      { ok: false },
      { ok: true, userMessageId: "user-foreign", userText: "someone else's turn" },
    ],
    domBefore: { messageId: null, exactMessageId: false, text: "", count: 0 },
    domAfter: { messageId: "user-foreign", exactMessageId: true, text: "someone else's turn", count: 1 },
    afterWake: () => { ctx.currentConvKey = "https://chatgpt.com/c/foreign-conversation"; },
  };
  const act = browserSubmitAcceptanceHarness(ctx);

  const result = await act({
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: {
      reservation_ref: "bsr_" + "e".repeat(64),
      message: "ship the patch",
      required_apps: [],
    },
  });

  assert.equal(result.rejected, false);
  assert.equal(result.accepted_message_observed, false);
  assert.equal(result.message_baseline_advanced, false);
  assert.equal(result.stable_resource_ref_observed, false);
  assert.equal(result.result, undefined, "a foreign conversation's latest turn is not this create's acceptance");
  assert.equal(ctx.registers || 0, 0, "the landed conversation must not be materialized as the new session");
});

test("user accepted message must carry the required app | Given the composer selected herdr but the accepted provider message carries no app identity | When acceptance is evaluated | Then the required-app readback is empty and no app is credited", async () => {
  const act = browserSubmitAcceptanceHarness({
    currentConvKey: "https://chatgpt.com/c/current",
    snapshots: [
      { ok: true, userMessageId: "user-1", userText: "previous turn" },
      { ok: true, userMessageId: "user-2", userText: "next turn" },
    ],
    domBefore: { messageId: "user-1", exactMessageId: true, text: "previous turn", count: 1 },
    domAfter: { messageId: "user-2", exactMessageId: true, text: "next turn", count: 2 },
    assistantSnapshot: { messageId: "assistant-1", text: "previous answer", count: 1 },
    turnInProgress: false,
    acceptedUserApps: () => [],
  });

  const result = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/current",
    params: { message: "next turn", required_apps: ["herdr"] },
  });

  assert.equal(result.accepted_message_observed, true);
  assert.equal(result.result.accepted_user_message_ref, "user-2");
  assert.equal(
    result.required_apps_readback.length,
    0,
    "a pre-submit composer pill must never satisfy the required app",
  );
  assert.equal(result.result.accepted_user_apps, undefined);

  const credited = browserSubmitAcceptanceHarness({
    currentConvKey: "https://chatgpt.com/c/current",
    snapshots: [
      { ok: true, userMessageId: "user-1", userText: "previous turn" },
      { ok: true, userMessageId: "user-2", userText: "next turn" },
    ],
    domBefore: { messageId: "user-1", exactMessageId: true, text: "previous turn", count: 1 },
    domAfter: { messageId: "user-2", exactMessageId: true, text: "next turn", count: 2 },
    assistantSnapshot: { messageId: "assistant-1", text: "previous answer", count: 1 },
    turnInProgress: false,
    acceptedUserApps: (messageId) => (messageId === "user-2"
      ? [{ name: "herdr", path: "connectors/herdr" }]
      : []),
  });
  const applied = await credited({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/current",
    params: { message: "next turn", required_apps: ["herdr"] },
  });
  assert.deepEqual([...applied.required_apps_readback], ["herdr"]);
  assert.deepEqual([...applied.result.accepted_user_apps].map((app) => ({
    name: app.name,
    path: app.path,
  })), [{ name: "herdr", path: "connectors/herdr" }]);
});

test("user archive handles a rate-limited preflight | Given the preflight read returns HTTP 429 | When archive is requested | Then rate_limited is returned without any provider mutation", async () => {
  const fetchCalls = [];
  const { ctx, api } = selfArchiveHarness({
    turnInProgress: false,
    archiveAvailable: false,
    readbackStatus: 429,
    fetch: async (url, init = {}) => {
      fetchCalls.push({ url, method: init.method || "GET" });
      return { ok: false, status: 429 };
    },
  });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: {
      session_ref: ctx.sessionRef,
      expected_generation: 7,
      idempotency_key: "archive-preflight-rate-limited",
    },
  };
  const evidence = await api.performChatGptSessionArchive(command, { observed_generation: 7 });
  assert.equal(evidence.rejected, true);
  assert.equal(evidence.result.error, "rate_limited");
  assert.equal(fetchCalls.length, 0, "nothing may be mutated while the preflight read is throttled");
});

test("user archive retry never repeats mutation | Given the archive PATCH is throttled with 429 | When the same key is retried | Then it stays unconfirmed and only one PATCH is dispatched", async () => {
  const patches = [];
  const { ctx, api } = selfArchiveHarness({
    turnInProgress: false,
    archiveAvailable: false,
    accessToken: "archive-test-token",
    fetch: async (url, init = {}) => {
      if ((init.method || "GET") === "PATCH") {
        patches.push(url);
        return { ok: false, status: 429 };
      }
      return { ok: false, status: 500 };
    },
  });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: {
      session_ref: ctx.sessionRef,
      expected_generation: 7,
      idempotency_key: "archive-patch-rate-limited",
    },
  };
  const first = await api.performChatGptSessionArchive(command, { observed_generation: 7 });
  assert.equal(first.command_accepted, true);
  assert.equal(first.lifecycle_observed, false, "a throttled PATCH may have been applied: stay unconfirmed");
  assert.equal(patches.length, 1);

  const second = await api.performChatGptSessionArchive(command, { observed_generation: 7 });
  assert.equal(second.command_accepted, true);
  assert.equal(second.lifecycle_observed, false);
  assert.equal(patches.length, 1, "an uncertain archive is terminal and must never be re-mutated");
});

test("user archive treats a definitive provider rejection as not applied | Given the archive PATCH is rejected with HTTP 400 | When archive is requested | Then the provider is reported as rejecting it without a replay", async () => {
  const patches = [];
  const { ctx, api } = selfArchiveHarness({
    turnInProgress: false,
    archiveAvailable: false,
    accessToken: "archive-test-token",
    fetch: async (url, init = {}) => {
      if ((init.method || "GET") === "PATCH") patches.push(url);
      return { ok: false, status: 400 };
    },
  });
  const command = {
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 7,
    params: {
      session_ref: ctx.sessionRef,
      expected_generation: 7,
      idempotency_key: "archive-patch-rejected",
    },
  };
  const evidence = await api.performChatGptSessionArchive(command, { observed_generation: 7 });
  assert.equal(evidence.rejected, true);
  assert.equal(evidence.result.error, "browser_archive_control_unavailable");
  assert.equal(patches.length, 1);
});

test("user late acceptance verifies app identity | Given a matching message digest without the required App path | When the late readback runs | Then the app readback is empty and only the exact provider message identity is offered", async () => {
  const detail = {
    ok: true,
    body: {
      mapping: {
        n1: {
          message: {
            id: "m1",
            author: { role: "user" },
            content: { content_type: "text", parts: ["late accepted turn"] },
            metadata: {},
          },
        },
      },
    },
  };
  const commandFor = (ctx) => ({
    operation: "herdr_mcp.browser_session.archive_status",
    expected_generation: 7,
    params: {
      session_ref: ctx.sessionRef,
      expected_generation: 7,
      readback_accepted: true,
      required_apps: ["herdr"],
    },
  });

  const withoutApps = selfArchiveHarness({
    turnInProgress: false,
    detail,
    adapter: { getAcceptedUserAppIdentity: () => [] },
  });
  const plain = await withoutApps.api.performChatGptSessionArchiveStatus(
    commandFor(withoutApps.ctx),
    { observed_generation: 7 },
  );
  assert.equal(plain.result.accepted_user_message_ref, "m1");
  assert.equal(plain.required_apps_readback.length, 0);
  assert.equal(plain.result.accepted_user_apps, undefined, "a digest match without app proof stays app-less");

  const withApps = selfArchiveHarness({
    turnInProgress: false,
    detail,
    adapter: {
      getAcceptedUserAppIdentity: (messageId) => (messageId === "m1"
        ? [{ name: "herdr", path: "connectors/herdr" }]
        : []),
    },
  });
  const credited = await withApps.api.performChatGptSessionArchiveStatus(
    commandFor(withApps.ctx),
    { observed_generation: 7 },
  );
  assert.deepEqual([...credited.required_apps_readback], ["herdr"]);
  assert.deepEqual([...credited.result.accepted_user_apps].map((app) => ({
    name: app.name,
    path: app.path,
  })), [{ name: "herdr", path: "connectors/herdr" }]);
});

test("user drives bounded page navigation | Given a typed Rust actuation payload for navigation | When the extension bridge forwards it | Then the destination URL, expected history URL and page generation reach the BrowserPage action path", () => {
  const start = backgroundSource.indexOf('  if (operation === "herdr_mcp.browser_page.action") {');
  const end = backgroundSource.indexOf('  if (operation === "herdr_mcp.browser_page.lifecycle") {', start);
  assert.ok(start > 0 && end > start);
  const bridge = backgroundSource.slice(start, end);
  assert.match(bridge, /url:\s*params\.url/);
  assert.match(bridge, /expectedUrl:\s*params\.expected_url/);
  assert.match(bridge, /pageGeneration:\s*params\.page_generation/);
});

test("user navigates one owned page to an exact same-origin URL | Given an owned BrowserPage and its current page generation | When navigate receives stale, out-of-scope, unchanged and valid destinations | Then only the exact destination navigates and the same page handle adopts it", async () => {
  const tabs = new Map();
  let updates = 0;
  const h = browserPageLifecycleHarness({
    tabs,
    navigationResponder(kind) {
      if (kind === "update") updates += 1;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/start",
    idempotencyKey: "open-navigate-1",
  });
  assert.equal(opened.ok, true);
  assert.equal(opened.ownership, "owned");
  assert.equal(opened.page_generation, 1);

  const stale = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/next",
    pageGeneration: opened.page_generation + 1,
  });
  assert.equal(stale.error, "browser_page_generation_stale");
  assert.equal(stale.delivery_state, "not_applied");
  assert.equal(stale.retry_safe, true);
  assert.equal(stale.mutation_submitted, false);
  assert.equal(updates, 0);
  assert.equal([...tabs.values()][0].url, "https://example.com/start");

  const outOfScope = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://other.example/next",
    pageGeneration: opened.page_generation,
  });
  assert.equal(outOfScope.error, "browser_page_navigation_out_of_scope");
  assert.equal(outOfScope.delivery_state, "not_applied");
  assert.equal(updates, 0);

  const credentialBearing = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://user:secret@example.com/next",
    pageGeneration: opened.page_generation,
  });
  assert.equal(credentialBearing.error, "browser_page_navigation_out_of_scope");
  assert.equal(credentialBearing.delivery_state, "not_applied");
  assert.equal(updates, 0);

  const unchanged = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: opened.canonical_url,
    pageGeneration: opened.page_generation,
  });
  assert.equal(unchanged.error, "browser_page_navigation_unchanged");
  assert.equal(unchanged.delivery_state, "not_applied");
  assert.equal(updates, 0);

  const navigated = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/next?view=2",
    pageGeneration: opened.page_generation,
  });
  assert.equal(navigated.ok, true);
  assert.equal(navigated.delivery_state, "applied");
  assert.equal(navigated.navigated, true);
  assert.equal(navigated.navigated_url, "https://example.com/next?view=2");
  assert.equal(navigated.page_generation, opened.page_generation + 1);
  assert.equal(navigated.retry_safe, false);
  assert.equal(navigated.mutation_submitted, true);
  assert.equal(updates, 1);
  const live = [...tabs.values()][0];
  assert.equal(live.url, "https://example.com/next?view=2");
  const record = h.browserPagesByRef.get(opened.page_ref);
  assert.equal(record.canonical_url, "https://example.com/next?view=2");
  assert.equal(record.stale, false);

  const oldGeneration = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/third",
    pageGeneration: opened.page_generation,
  });
  assert.equal(oldGeneration.error, "browser_page_generation_stale");
  assert.equal(oldGeneration.delivery_state, "not_applied");
  assert.equal(updates, 1);
  assert.equal(live.url, "https://example.com/next?view=2");
});

test("user refuses to navigate a claimed user tab | Given a claimed BrowserPage and its current page generation | When navigate requests an exact same-origin destination | Then no navigation is dispatched and the rejection is not_applied and retry-safe", async () => {
  const tabs = new Map([
    [93, { id: 93, url: "https://example.com/claimed-start", status: "complete", active: true }],
  ]);
  const h = browserPageLifecycleHarness({ tabs });
  const claimed = await h.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/claimed-start",
    idempotencyKey: "claim-navigate-owned-only-1",
  });
  assert.equal(claimed.ok, true);
  assert.equal(claimed.ownership, "claimed");

  const refused = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: claimed.page_ref,
    url: "https://example.com/claimed-next",
    pageGeneration: claimed.page_generation,
  });
  assert.equal(refused.ok, false);
  assert.equal(refused.error, "browser_page_navigation_owned_only");
  assert.equal(refused.delivery_state, "not_applied");
  assert.equal(refused.retry_safe, true);
  assert.equal(refused.mutation_submitted, false);
  assert.equal(tabs.get(93).url, "https://example.com/claimed-start");
  assert.equal(h.browserPagesByRef.get(claimed.page_ref)?.stale, false);
});

test("user refuses to guess after an unverified navigation | Given Chrome accepts the navigation call but lands on another document | When the destination document cannot be proven | Then delivery stays unknown and the old page handle is stale", async () => {
  const mismatchedTabs = new Map();
  const mismatched = browserPageLifecycleHarness({
    tabs: mismatchedTabs,
    navigationResponder(kind) {
      if (kind === "update") return { url: "https://example.com/interstitial" };
    },
  });
  const opened = await mismatched.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/start",
    idempotencyKey: "open-navigate-mismatch-1",
  });
  const result = await mismatched.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/next",
    pageGeneration: opened.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_mismatch");
  assert.equal(result.delivery_state, "delivery_unknown");
  assert.equal(result.retry_safe, false);
  assert.equal(result.mutation_submitted, true);
  assert.equal(mismatched.browserPagesByRef.get(opened.page_ref)?.stale, true);
  const afterMismatch = await mismatched.performBrowserPageActionRequest({
    action: "observe",
    pageRef: opened.page_ref,
  });
  assert.equal(afterMismatch.error, "browser_page_stale");

  const escapedTabs = new Map();
  const escaped = browserPageLifecycleHarness({
    tabs: escapedTabs,
    navigationResponder(kind) {
      if (kind === "update") return { url: "https://other.example/landing" };
    },
  });
  const escapedOpened = await escaped.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/start",
    idempotencyKey: "open-navigate-escape-1",
  });
  const escapedResult = await escaped.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: escapedOpened.page_ref,
    url: "https://example.com/next",
    pageGeneration: escapedOpened.page_generation,
  });
  assert.equal(escapedResult.error, "browser_page_navigation_out_of_scope");
  assert.equal(escapedResult.delivery_state, "delivery_unknown");
  assert.equal(escapedResult.retry_safe, false);
  assert.equal(escaped.browserPagesByRef.get(escapedOpened.page_ref)?.stale, true);

  const lostTabs = new Map();
  const lost = browserPageLifecycleHarness({
    tabs: lostTabs,
    navigationResponder(kind) {
      if (kind === "update") throw new Error("navigation response channel lost");
    },
  });
  const lostOpened = await lost.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/start",
    idempotencyKey: "open-navigate-lost-1",
  });
  const lostResult = await lost.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: lostOpened.page_ref,
    url: "https://example.com/next",
    pageGeneration: lostOpened.page_generation,
  });
  assert.equal(lostResult.error, "browser_page_navigation_transport_failed");
  assert.equal(lostResult.delivery_state, "delivery_unknown");
  assert.equal(lostResult.retry_safe, false);
  assert.equal(lostResult.mutation_submitted, true);
  assert.equal(lost.browserPagesByRef.get(lostOpened.page_ref)?.stale, true);
});

test("user reloads only a task-owned page | Given an owned BrowserPage and a claimed user tab | When reload runs with a current page generation | Then the owned page reloads in place, advances its document generation and the claimed tab is refused", async () => {
  const claimedTabs = new Map([[91, { id: 91, url: "https://example.com/claimed", status: "complete", active: true }]]);
  const claimedHarness = browserPageLifecycleHarness({ tabs: claimedTabs });
  const claimed = await claimedHarness.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/claimed",
    idempotencyKey: "claim-reload-1",
  });
  const refused = await claimedHarness.performBrowserPageActionRequest({
    action: "reload",
    pageRef: claimed.page_ref,
    pageGeneration: claimed.page_generation,
  });
  assert.equal(refused.error, "browser_page_navigation_owned_only");
  assert.equal(refused.delivery_state, "not_applied");
  assert.equal(refused.retry_safe, true);
  assert.equal(claimedTabs.get(91).status, "complete");

  const tabs = new Map();
  let reloads = 0;
  const h = browserPageLifecycleHarness({
    tabs,
    navigationResponder(kind) {
      if (kind === "reload") reloads += 1;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "open-reload-1",
  });
  assert.equal(opened.ok, true);

  const stale = await h.performBrowserPageActionRequest({
    action: "reload",
    pageRef: opened.page_ref,
    pageGeneration: opened.page_generation + 1,
  });
  assert.equal(stale.error, "browser_page_generation_stale");
  assert.equal(stale.delivery_state, "not_applied");
  assert.equal(reloads, 0);

  const reloaded = await h.performBrowserPageActionRequest({
    action: "reload",
    pageRef: opened.page_ref,
    pageGeneration: opened.page_generation,
  });
  assert.equal(reloaded.ok, true);
  assert.equal(reloaded.delivery_state, "applied");
  assert.equal(reloaded.reloaded, true);
  assert.equal(reloaded.reloaded_url, "https://example.com/app");
  assert.equal(reloaded.page_generation, opened.page_generation + 1);
  assert.equal(reloaded.mutation_submitted, true);
  assert.equal(reloads, 1);
  const live = [...tabs.values()][0];
  assert.equal(live.url, "https://example.com/app");
  const record = h.browserPagesByRef.get(opened.page_ref);
  assert.equal(record.canonical_url, "https://example.com/app");
  assert.equal(record.stale, false);

  const oldGeneration = await h.performBrowserPageActionRequest({
    action: "reload",
    pageRef: opened.page_ref,
    pageGeneration: opened.page_generation,
  });
  assert.equal(oldGeneration.error, "browser_page_generation_stale");
  assert.equal(reloads, 1);
});

test("user refuses a redirected reload | Given an owned page reload that lands on a different document | When the reloaded URL is not the recorded page URL | Then delivery stays unknown and the handle is stale instead of pretending the page is intact", async () => {
  const tabs = new Map();
  const h = browserPageLifecycleHarness({
    tabs,
    navigationResponder(kind, tabId, _info, tab) {
      if (kind === "reload") tab.url = "https://example.com/signed-out";
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/app",
    idempotencyKey: "open-reload-redirect-1",
  });
  const result = await h.performBrowserPageActionRequest({
    action: "reload",
    pageRef: opened.page_ref,
    pageGeneration: opened.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_mismatch");
  assert.equal(result.delivery_state, "delivery_unknown");
  assert.equal(result.retry_safe, false);
  assert.equal(result.mutation_submitted, true);
  assert.equal([...tabs.values()][0].url, "https://example.com/signed-out");
  assert.equal(h.browserPagesByRef.get(opened.page_ref)?.stale, true);
});

test("user moves through task-owned history | Given an owned page with three same-origin history entries | When back and forward name the exact expected URL | Then the validated adjacent entry is traversed by CDP and the advanced generation is adopted", async () => {
  const tabs = new Map();
  let attaches = 0;
  let detaches = 0;
  const traversed = [];
  const h = browserPageLifecycleHarness({
    tabs,
    historyResponder(kind, _target, payload) {
      if (kind === "attach") attaches += 1;
      if (kind === "detach") detaches += 1;
      if (kind === "command" && payload.method === "Page.navigateToHistoryEntry") {
        traversed.push(payload.params.entryId);
      }
      return undefined;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/first",
    idempotencyKey: "open-history-1",
  });
  const second = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/second",
    pageGeneration: opened.page_generation,
  });
  assert.equal(second.ok, true);
  const third = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/third",
    pageGeneration: second.page_generation,
  });
  assert.equal(third.ok, true);

  const crossOrigin = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://other.example/second",
    pageGeneration: third.page_generation,
  });
  assert.equal(crossOrigin.error, "browser_page_navigation_out_of_scope");
  assert.equal(crossOrigin.delivery_state, "not_applied");
  assert.equal([...tabs.values()][0].url, "https://example.com/third");

  const back = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/second",
    pageGeneration: third.page_generation,
  });
  assert.equal(back.ok, true);
  assert.equal(back.delivery_state, "applied");
  assert.equal(back.navigated_url, "https://example.com/second");
  assert.equal(back.page_generation, third.page_generation + 1);
  assert.equal([...tabs.values()][0].url, "https://example.com/second");
  assert.deepEqual(traversed, [5001], "back must traverse the validated previous entry id");
  assert.equal(attaches, 1);
  assert.equal(detaches, 1);

  const staleBack = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/first",
    pageGeneration: third.page_generation,
  });
  assert.equal(staleBack.error, "browser_page_generation_stale");
  assert.equal(staleBack.delivery_state, "not_applied");
  assert.equal([...tabs.values()][0].url, "https://example.com/second");

  const forward = await h.performBrowserPageActionRequest({
    action: "forward",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/third",
    pageGeneration: back.page_generation,
  });
  assert.equal(forward.ok, true);
  assert.equal(forward.delivery_state, "applied");
  assert.equal(forward.navigated_url, "https://example.com/third");
  assert.equal(forward.page_generation, back.page_generation + 1);
  assert.equal([...tabs.values()][0].url, "https://example.com/third");
  assert.deepEqual(traversed, [5001, 5002], "forward must traverse the validated next entry id");
  assert.equal(attaches, 2);
  assert.equal(detaches, 2);

  const claimedTabs = new Map([[95, { id: 95, url: "https://example.com/third", status: "complete", active: true }]]);
  const claimedHarness = browserPageLifecycleHarness({ tabs: claimedTabs });
  const claimed = await claimedHarness.performBrowserPageLifecycleRequest({
    action: "claim",
    targetOrigin: "https://example.com",
    url: "https://example.com/third",
    idempotencyKey: "claim-history-1",
  });
  const claimedBack = await claimedHarness.performBrowserPageActionRequest({
    action: "back",
    pageRef: claimed.page_ref,
    expectedUrl: "https://example.com/second",
    pageGeneration: claimed.page_generation,
  });
  assert.equal(claimedBack.error, "browser_page_navigation_owned_only");
  assert.equal(claimedBack.delivery_state, "not_applied");
});

test("user blocks an off-origin adjacent history entry | Given an owned page whose previous history entry is outside the origin | When back requests a same-origin expected URL | Then no history traversal is dispatched and the rejection is not_applied and retry-safe", async () => {
  const tabs = new Map();
  let traversals = 0;
  const h = browserPageLifecycleHarness({
    tabs,
    historyResponder(kind, _target, payload) {
      if (kind === "command" && payload.method === "Page.getNavigationHistory") {
        return {
          currentIndex: 1,
          entries: [
            { id: 71, url: "https://other.example/exit" },
            { id: 72, url: "https://example.com/second" },
          ],
        };
      }
      if (kind === "command" && payload.method === "Page.navigateToHistoryEntry") traversals += 1;
      return undefined;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/second",
    idempotencyKey: "open-history-cross-origin-1",
  });
  const result = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/first",
    pageGeneration: opened.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_history_out_of_scope");
  assert.equal(result.delivery_state, "not_applied");
  assert.equal(result.retry_safe, true);
  assert.equal(result.mutation_submitted, false);
  assert.equal([...tabs.values()][0].url, "https://example.com/second");
  assert.equal(traversals, 0);
  assert.equal(h.browserPagesByRef.get(opened.page_ref)?.stale, false);
});

test("user blocks a history destination that differs from the expected URL | Given an owned page whose previous entry is another same-origin URL | When back names a different expected URL | Then the preflight rejects it before any traversal", async () => {
  const tabs = new Map();
  let traversals = 0;
  const h = browserPageLifecycleHarness({
    tabs,
    historyResponder(kind, _target, payload) {
      if (kind === "command" && payload.method === "Page.getNavigationHistory") {
        return {
          currentIndex: 1,
          entries: [
            { id: 73, url: "https://example.com/landing" },
            { id: 74, url: "https://example.com/second" },
          ],
        };
      }
      if (kind === "command" && payload.method === "Page.navigateToHistoryEntry") traversals += 1;
      return undefined;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/second",
    idempotencyKey: "open-history-mismatch-1",
  });
  const result = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/first",
    pageGeneration: opened.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_history_mismatch");
  assert.equal(result.delivery_state, "not_applied");
  assert.equal(result.retry_safe, true);
  assert.equal(result.mutation_submitted, false);
  assert.equal([...tabs.values()][0].url, "https://example.com/second");
  assert.equal(traversals, 0);
});

test("user blocks history without the debugger | Given an owned page and no debugger capability | When back is requested | Then nothing is dispatched and the rejection is not_applied and retry-safe", async () => {
  const tabs = new Map();
  const h = browserPageLifecycleHarness({ tabs });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/second",
    idempotencyKey: "open-history-no-debugger-1",
  });
  const result = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/first",
    pageGeneration: opened.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_history_unavailable");
  assert.equal(result.delivery_state, "not_applied");
  assert.equal(result.retry_safe, true);
  assert.equal(result.mutation_submitted, false);
  assert.equal([...tabs.values()][0].url, "https://example.com/second");
});

test("user blocks history when the live tab moved during preflight | Given the tab URL changes after resolution | When back reads the history snapshot | Then the view-change fence rejects the move before traversal", async () => {
  const tabs = new Map();
  let traversals = 0;
  const h = browserPageLifecycleHarness({
    tabs,
    historyResponder(kind, _target, payload) {
      if (kind === "command" && payload.method === "Page.getNavigationHistory") {
        const tab = [...tabs.values()][0];
        tab.url = "https://example.com/elsewhere";
        return {
          currentIndex: 1,
          entries: [
            { id: 81, url: "https://example.com/first" },
            { id: 82, url: "https://example.com/second" },
          ],
        };
      }
      if (kind === "command" && payload.method === "Page.navigateToHistoryEntry") traversals += 1;
      return undefined;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/second",
    idempotencyKey: "open-history-race-1",
  });
  const result = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/first",
    pageGeneration: opened.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_view_changed");
  assert.equal(result.delivery_state, "not_applied");
  assert.equal(result.retry_safe, true);
  assert.equal(result.mutation_submitted, false);
  assert.equal([...tabs.values()][0].url, "https://example.com/elsewhere");
  assert.equal(traversals, 0);
});

test("user blocks history without an adjacent entry | Given an owned page at the oldest history entry | When back is requested | Then the ambiguous history is rejected before traversal", async () => {
  const tabs = new Map();
  let traversals = 0;
  const h = browserPageLifecycleHarness({
    tabs,
    historyResponder(kind, _target, payload) {
      if (kind === "command" && payload.method === "Page.navigateToHistoryEntry") traversals += 1;
      return undefined;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/first",
    idempotencyKey: "open-history-ambiguous-1",
  });
  const result = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/start",
    pageGeneration: opened.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_history_ambiguous");
  assert.equal(result.delivery_state, "not_applied");
  assert.equal(result.retry_safe, true);
  assert.equal(result.mutation_submitted, false);
  assert.equal([...tabs.values()][0].url, "https://example.com/first");
  assert.equal(traversals, 0);
});

test("user never leaves a debugger attached after history traversal | Given a verified history move whose detach fails | When back dispatches the validated entry | Then the result is delivery unknown and the page handle is stale", async () => {
  const tabs = new Map();
  const h = browserPageLifecycleHarness({
    tabs,
    historyResponder(kind) {
      if (kind === "detach") throw new Error("detach failed");
      return undefined;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/first",
    idempotencyKey: "open-history-detach-1",
  });
  const second = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/second",
    pageGeneration: opened.page_generation,
  });
  const result = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/first",
    pageGeneration: second.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_debugger_detach_unverified");
  assert.equal(result.delivery_state, "delivery_unknown");
  assert.equal(result.retry_safe, false);
  assert.equal(result.mutation_submitted, true);
  assert.equal([...tabs.values()][0].url, "https://example.com/first");
  assert.equal(h.browserPagesByRef.get(opened.page_ref)?.stale, true);
});

test("user never replays an unconfirmed history command | Given the history command channel fails after preflight | When back dispatches | Then delivery is unknown and the handle is stale", async () => {
  const tabs = new Map();
  const h = browserPageLifecycleHarness({
    tabs,
    historyResponder(kind, _target, payload) {
      if (kind === "command" && payload.method === "Page.navigateToHistoryEntry") {
        throw new Error("cdp channel lost");
      }
      return undefined;
    },
  });
  const opened = await h.performBrowserPageLifecycleRequest({
    action: "open",
    targetOrigin: "https://example.com",
    url: "https://example.com/first",
    idempotencyKey: "open-history-unconfirmed-1",
  });
  const second = await h.performBrowserPageActionRequest({
    action: "navigate",
    pageRef: opened.page_ref,
    url: "https://example.com/second",
    pageGeneration: opened.page_generation,
  });
  const result = await h.performBrowserPageActionRequest({
    action: "back",
    pageRef: opened.page_ref,
    expectedUrl: "https://example.com/first",
    pageGeneration: second.page_generation,
  });
  assert.equal(result.ok, false);
  assert.equal(result.error, "browser_page_navigation_history_unconfirmed");
  assert.equal(result.delivery_state, "delivery_unknown");
  assert.equal(result.retry_safe, false);
  assert.equal(result.mutation_submitted, true);
  assert.equal([...tabs.values()][0].url, "https://example.com/second");
  assert.equal(h.browserPagesByRef.get(opened.page_ref)?.stale, true);

});

test("user avoids re-reading ChatGPT while rate limited | Given a conversation GET returns HTTP 429 and Retry-After | When settlement probes repeat | Then no authenticated reads occur before the cooldown expires", async () => {
  const start = wakeSource.indexOf("  // Shared authenticated ChatGPT conversation fetch.");
  const end = wakeSource.indexOf("  async function projectChatGptConversationTitle(", start);
  const authStart = wakeSource.indexOf("  async function readChatGptAccessToken(", end);
  const authEnd = wakeSource.indexOf("  const HERDR_PROJECT_CONTEXT_START", authStart);
  assert.ok(start > 0 && end > start && authStart > end && authEnd > authStart);

  const context = { now: 0, urls: [] };
  const read = new Function("ctx", `
    const ADAPTER = { name: "chatgpt" };
    const CORE = { conversationsUrl: (id) => "/backend-api/conversations/" + id };
    const BROWSER_PERFORMANCE = { rateLimitBackoffMs: () => 30000 };
    const Date = { now: () => ctx.now };
    const setTimeout = () => 1;
    const clearTimeout = () => {};
    class AbortController { constructor() { this.signal = {}; } abort() {} }
    const noteChatGptRateLimit = () => {};
    const fetch = async (url) => {
      ctx.urls.push(url);
      if (url === "/api/auth/session") {
        if (ctx.authThrottled) return { ok: false, status: 429, headers: { get: () => "30" } };
        return { ok: true, json: async () => ({ accessToken: "test-token" }) };
      }
      if (ctx.urls.filter((x) => x.startsWith("/backend-api/")).length === 1) {
        return { ok: false, status: 429, headers: { get: () => "45" } };
      }
      return { ok: true, json: async () => ({ mapping: {} }) };
    };
    ${wakeSource.slice(start, end)}
    ${wakeSource.slice(authStart, authEnd)}
    return fetchChatGptConversation;
  `)(context);

  const first = await read({ conversationId: "conv-1" });
  assert.equal(first.status, 429);
  assert.equal(context.urls.length, 2);
  context.now = 1000;
  const suppressed = await read({ conversationId: "conv-1" });
  assert.equal(suppressed.status, 429);
  assert.equal(context.urls.length, 2, "the cooldown must suppress both auth and conversation requests");

  context.now = 46000;
  const resumed = await read({ conversationId: "conv-1" });
  assert.equal(resumed.ok, true);
  assert.equal(context.urls.length, 4);

  context.now = 47000;
  context.authThrottled = true;
  const authThrottled = await read({ conversationId: "conv-1" });
  assert.equal(authThrottled.status, 429);
  assert.equal(context.urls.length, 5);
  context.now = 48000;
  await read({ conversationId: "conv-1" });
  assert.equal(context.urls.length, 5, "auth endpoint 429 must also block repeated reads");
});

test("user bounds an untrusted read Retry-After | Given an authenticated conversation GET returns HTTP 429 with Retry-After 999999 | When the settlement probes repeat | Then the cooldown stays at the bounded policy minimum instead of trusting the header", async () => {
  const start = wakeSource.indexOf("  // Shared authenticated ChatGPT conversation fetch.");
  const end = wakeSource.indexOf("  async function projectChatGptConversationTitle(", start);
  const authStart = wakeSource.indexOf("  async function readChatGptAccessToken(", end);
  const authEnd = wakeSource.indexOf("  const HERDR_PROJECT_CONTEXT_START", authStart);
  assert.ok(start > 0 && end > start && authStart > end && authEnd > authStart);

  const context = { now: 0, urls: [] };
  const read = new Function("ctx", `
    const ADAPTER = { name: "chatgpt" };
    const CORE = { conversationsUrl: (id) => "/backend-api/conversations/" + id };
    const BROWSER_PERFORMANCE = { rateLimitBackoffMs: () => 30000 };
    const Date = { now: () => ctx.now };
    const setTimeout = () => 1;
    const clearTimeout = () => {};
    class AbortController { constructor() { this.signal = {}; } abort() {} }
    const noteChatGptRateLimit = () => {};
    const fetch = async (url) => {
      ctx.urls.push(url);
      if (url === "/api/auth/session") {
        return { ok: true, json: async () => ({ accessToken: "test-token" }) };
      }
      return { ok: false, status: 429, headers: { get: () => "999999" } };
    };
    ${wakeSource.slice(start, end)}
    ${wakeSource.slice(authStart, authEnd)}
    return fetchChatGptConversation;
  `)(context);

  const first = await read({ conversationId: "conv-1" });
  assert.equal(first.status, 429);
  const urlsAfterFirst = context.urls.length;

  // The minimum cooldown still applies, so an immediate repeat reads nothing.
  context.now = 29000;
  assert.equal((await read({ conversationId: "conv-1" })).status, 429);
  assert.equal(context.urls.length, urlsAfterFirst, "the cooldown must not be shorter than the policy minimum");

  // 999999 seconds must never be trusted: one policy step later the read runs.
  context.now = 31000;
  assert.equal((await read({ conversationId: "conv-1" })).status, 429);
  assert.ok(context.urls.length > urlsAfterFirst, "an unbounded Retry-After must not disable reads permanently");
});
function chatGptTitleReapplyHarness({
  titles = ["Provider title"],
  sidebarTitles = null,
  liveConversationId = "conv-624",
  navigateAfterReads = 0,
  confirmationFails = false,
  installTargetOnRead = 0,
  newerTarget = null,
} = {}) {
  const constantsStart = wakeSource.indexOf("  const CHATGPT_TITLE_AUTH_TIMEOUT_MS = ");
  const helperStart = wakeSource.indexOf("  async function reapplyChatGptConversationTitleAfterSettlement() {");
  const projectionEnd = wakeSource.indexOf("  async function fetchChatGptArchivedConversationList(", helperStart);
  assert.ok(
    constantsStart >= 0 && helperStart > constantsStart && projectionEnd > helperStart,
    "the bounded reapply helper and its phase budgets must remain extractable",
  );

  const stateStart = wakeSource.indexOf("  let chatGptTitleProjectionTarget = null;");
  const stateEnd = wakeSource.indexOf("  let registeredBrowserGeneration = null;", stateStart);
  assert.ok(stateStart >= 0 && stateEnd > stateStart, "the title projection state must exist");

  const code = wakeSource.slice(stateStart, stateEnd)
    + wakeSource.slice(constantsStart, projectionEnd)
    + "\nreturn { reapply: reapplyChatGptConversationTitleAfterSettlement,"
    + " setTarget: (value) => { chatGptTitleProjectionTarget = value; },"
    + " setResult: (value) => { chatGptTitleProjectionResult = value; },"
    + " target: () => chatGptTitleProjectionTarget,"
    + " state: () => ({ reapplied: chatGptTitleProjectionReapplied, result: chatGptTitleProjectionResult, target: chatGptTitleProjectionTarget }) };";

  const factory = new Function("ctx", `
    const ADAPTER = { name: "chatgpt" };
    function adapterSupports(capability) { return capability === "titleProjection"; }
    function normText(value) { return String(value ?? "").replace(/\\s+/g, " ").trim(); }
    function chatGptConversationId() { return ctx.liveConversationId; }
    function chatGptCurrentConversationAnchor() {
      // A null entry models a conversation the sidebar no longer lists.
      if (ctx.sidebarTitles == null) return ctx.lastTitle == null ? null
        : { innerText: ctx.lastTitle, textContent: ctx.lastTitle, getAttribute: () => null };
      const title = ctx.sidebarTitles.length > 1 ? ctx.sidebarTitles.shift() : ctx.sidebarTitles[0];
      return title == null ? null : { innerText: title, textContent: title, getAttribute: () => null };
    }
    async function wait(ms) { ctx.now += ms || 1; }
    async function readChatGptAccessToken() { return "token"; }
    async function fetchChatGptConversation() { return { ok: false, reason: "plural-unused" }; }
    async function fetchChatGptConversationDetail() {
      ctx.reads += 1;
      // The confirmation read is the one immediately before the write.
      if (ctx.confirmationFails && ctx.reads >= ctx.confirmationAt) return { ok: false, reason: "timeout" };
      const title = ctx.titles.length > 1 ? ctx.titles.shift() : ctx.titles[0];
      ctx.lastTitle = title;
      // A page move lands right after the Nth provider read returns.
      if (ctx.navigateAfterReads && ctx.reads === ctx.navigateAfterReads) {
        ctx.liveConversationId = "conv-OTHER";
      }
      // A concurrent create can install a newer target while this read awaits.
      if (ctx.installTargetOnRead && ctx.reads === ctx.installTargetOnRead) {
        chatGptTitleProjectionTarget = ctx.newerTarget;
      }
      return { ok: true, body: { title } };
    }
    const fetch = async (url, init) => {
      if (init?.method === "PATCH") {
        ctx.patchCount += 1;
        ctx.patchUrls.push(url);
        const title = JSON.parse(init.body).title;
        ctx.patchedTitles.push(title);
        ctx.titles = [title];
        ctx.lastTitle = title;
        return { ok: true };
      }
      return { ok: true };
    };
    class AbortController { constructor() { this.signal = {}; } abort() {} }
    const setTimeout = () => 1;
    const clearTimeout = () => {};
    const Date = { now: () => ctx.now };
    ${code}
  `);

  const ctx = {
    now: 0,
    reads: 0,
    patchCount: 0,
    patchUrls: [],
    patchedTitles: [],
    liveConversationId,
    navigateAfterReads,
    confirmationFails,
    installTargetOnRead,
    newerTarget,
    confirmationAt: 2,
    lastTitle: titles.length === 1 ? titles[0] : null,
    titles: [...titles],
    sidebarTitles: sidebarTitles == null ? null : [...sidebarTitles],
  };
  return { ctx, api: factory(ctx) };
}

test("user keeps a projected conversation title after the first assistant reply | Given ChatGPT wrote its auto-title | When the first assistant turn settles | Then the projected title is re-applied exactly once and the final state is reported", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["UAT reply"] });

  // Nothing projected yet: the reapply must be a no-op.
  assert.equal(await api.reapply(), null, "no reapply without a projected title");
  assert.equal(ctx.patchCount, 0, "no provider write without a projected title");

  // The provider already wrote its auto-title over the projected one.
  api.setTarget({ title: "Ordered", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();
  assert.equal(ctx.patchCount, 1, "the projected title is re-applied exactly once");
  assert.deepEqual(ctx.patchedTitles, ["Ordered"], "the projected title wins over the provider auto-title");
  assert.equal(result?.status, "verified");
  assert.equal(result?.changed, true);
  assert.equal(result?.readback_verified, true);

  // A later settlement must not re-apply the title again.
  const repeat = await api.reapply();
  assert.equal(ctx.patchCount, 1, "the reapply happens at most once per session");
  assert.equal(repeat?.status, "verified");
  assert.equal(api.state().reapplied, true);
});

test("user keeps a manual rename | Given the provider auto-title appears and the user renames again before the re-apply | When the first assistant turn settles | Then the manual title is never overwritten", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务", "User renamed"] });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0, "a title the provider did not write itself is never overwritten");
  assert.deepEqual(ctx.patchedTitles, []);
  assert.equal(result, null, "the untouched projection result is reported unchanged");
  assert.equal(api.state().reapplied, true, "the one-shot window is spent either way");
});

test("user keeps the label when the provider never auto-titles | Given the title stays at the pre-projection baseline | When the first assistant turn settles | Then no second PATCH is sent and the verified result stands", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["New chat"] });
  const first = { status: "verified", changed: true, provider: "chatgpt", readback_verified: true, reason: null };
  api.setResult(first);
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0, "no provider write without a provider auto-title");
  assert.deepEqual(result, first);
});

test("user never gets a title re-applied to another conversation | Given the page moved to a different conversation | When the first assistant turn settles | Then nothing is written", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务"] });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-other", baselineTitle: "New chat" });
  assert.equal(await api.reapply(), null);
  assert.equal(ctx.patchCount, 0);
  assert.equal(ctx.reads, 0, "no provider read for a conversation the page no longer shows");
});

test("user never gets a title re-applied after the page moves mid-wait | Given the watch window sees a page move | When the provider auto-title never appears | Then nothing is written and the watch stays unspent", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["New chat"], navigateAfterReads: 1 });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0);
  assert.deepEqual(ctx.patchUrls, []);
  assert.equal(result, null);
  assert.equal(api.state().reapplied, false, "a moved page never spends the watch");
});

test("user never gets a title re-applied after the page moves before the write | Given the auto-title was observed and the page then moved | When the single re-apply would run | Then nothing is written and the watch stays unspent", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务"], navigateAfterReads: 1 });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0, "the re-apply must not follow the live page id");
  assert.equal(result, null);
  assert.equal(api.state().reapplied, false);
});

test("user keeps a manual rename when the confirmation read fails | Given the auto-title was observed and the confirmation read times out | When the re-apply would run | Then no provider write happens", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务"], confirmationFails: true });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0, "missing evidence is never permission to overwrite");
  assert.equal(result, null);
  assert.equal(api.state().reapplied, true);
});

test("user keeps a manual rename when the sidebar has no entry | Given the auto-title was observed and the sidebar lists no entry | When the re-apply would run | Then no provider write happens", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务"], sidebarTitles: [null] });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0);
  assert.equal(result, null);
  assert.equal(api.state().reapplied, true);
});

test("user keeps a manual rename when the pre-projection baseline is unknown | Given a target with no baseline title | When the first assistant turn settles | Then no provider write happens", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务"] });
  api.setTarget({ title: "Herdr worker", conversationId: "conv-624", baselineTitle: null });
  const result = await api.reapply();

  assert.equal(ctx.patchCount, 0, "without a baseline the auto-title cannot be told apart from a rename");
  assert.equal(ctx.reads, 0);
  assert.equal(result, null);
  assert.equal(api.state().reapplied, true);
});

test("user never gets a title re-applied from a target without a conversation | Given a target whose conversation id is null | When the first assistant turn settles | Then nothing is read or written", async () => {
  const { ctx, api } = chatGptTitleReapplyHarness({ titles: ["下发任务"] });
  api.setTarget({ title: "Herdr worker", conversationId: null, baselineTitle: "New chat" });
  const result = await api.reapply();

  assert.equal(ctx.reads, 0, "no provider read is authorized without a concrete conversation");
  assert.equal(ctx.patchCount, 0);
  assert.equal(result, null);
  assert.equal(api.state().reapplied, false);
});

test("user recovers from an unaccepted automation draft and reconciles DOM turns | Given an unaccepted automation draft or a post-timeout DOM turn | When dispatch.submit or dispatch.reconcile runs | Then Herdr drafts are cleared, user drafts are preserved, and DOM reconciliation settles", async () => {
  // 1. h2wMainWorldInsertText empty-string delete must check got === "", not got.includes("")
  const mainStart = backgroundSource.indexOf("function h2wMainWorldInsertText(text, selector, append)");
  const mainEnd = backgroundSource.indexOf("\nfunction h2wFillTargetProbe", mainStart);
  assert.ok(mainStart >= 0 && mainEnd > mainStart);
  const mainSegment = backgroundSource.slice(mainStart, mainEnd);

  // 2. Without matching recoverable digest, inputHasContent rejects with browser_dispatch_composer_busy
  const act = browserSubmitAcceptanceHarness({
    currentConvKey: "https://chatgpt.com/c/current",
    registeredSessionRef: "br_session",
    registeredConvKey: "https://chatgpt.com/c/current",
    inputHasContent: true,
    snapshots: [
      { ok: true, userMessageId: "user-1", userText: "previous turn" },
      { ok: true, userMessageId: "user-2", userText: "next turn", messageId: "asst-2" },
    ],
    domBefore: { messageId: "user-1", exactMessageId: true, text: "previous turn", count: 1 },
    domAfter: { messageId: "user-2", exactMessageId: true, text: "next turn", count: 2 },
  });
  const busyRes = await act({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/current",
    params: {
      message: "next turn",
      required_apps: [],
      recoverable_automation_draft_sha256s: ["0".repeat(64)],
    },
  });
  assert.equal(busyRes.rejected, true);
  assert.equal(busyRes.result?.error, "browser_dispatch_composer_busy");

  // 3. Reconcile operation returns Applied postcondition evidence when DOM user turn matches digest
  const promptText = "reconciled Claude turn";
  const promptSha = Buffer.from(await webcrypto.subtle.digest("SHA-256", new TextEncoder().encode(promptText))).toString("hex");
  const reconcileAct = browserSubmitAcceptanceHarness({
    currentConvKey: "https://chatgpt.com/c/current",
    registeredSessionRef: "br_session",
    registeredConvKey: "https://chatgpt.com/c/current",
    snapshots: [{ ok: false }],
    domBefore: {
      messageId: "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:user:4",
      exactMessageId: true,
      text: promptText,
      count: 5,
    },
    assistantSnapshot: {
      messageId: "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:assistant:5",
      text: "Claude reply",
      count: 5,
    },
  });
  const reconcileRes = await reconcileAct({
    dispatch_id: "bd_" + "a".repeat(64),
    operation: "herdr_mcp.browser_dispatch.reconcile",
    expected_generation: 17,
    params: {
      session_ref: "br_session",
      dispatch_generation: 15,
      message_sha256: promptSha,
      message_canonical_sha256: promptSha,
    },
  });
  assert.equal(reconcileRes.command_accepted, true);
  assert.equal(reconcileRes.accepted_message_observed, true);
  assert.equal(reconcileRes.message_baseline_advanced, true);
  assert.equal(reconcileRes.generation_status_observed, true);
  assert.equal(
    reconcileRes.result?.accepted_user_message_ref,
    "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:user:4",
  );
});

test("user generates a Doubao image in the new skill-bar and AI-creation UI | Given skill_bar_button_more and skill-panel-v2 with a TipTap contenteditable composer | When performDoubaoImageGenerateRequest executes its page script | Then it dispatches pointer press events and fills the contenteditable composer", () => {
  const start = backgroundSource.indexOf("async function performDoubaoImageGenerateRequest");
  const end = backgroundSource.indexOf("async function performDoubaoImageStatusRequest", start);
  const fnBody = backgroundSource.slice(start, end);
  assert.match(fnBody, /\[data-testid="skill_bar_button_more"\]/);
  assert.match(fnBody, /\[data-testid="skill-panel-v2"\]/);
  assert.match(fnBody, /\^AI\\s\*创作\$/);
  assert.match(fnBody, /\[data-testid="chat_input"\] \[contenteditable="true"\]/);
  assert.match(fnBody, /isImageModeActive/);
  assert.match(fnBody, /firePressClick/);
  assert.match(fnBody, /new ClipboardEvent\("paste"/);
});

function backgroundActuationIsolationHarness({
  tabs = [],
  tabScopes = [],
  sessionTargets = [],
  tabRegStates = [],
  liveByTab = {},
  executeScriptResult = [{ result: { ok: true } }],
} = {}) {
  const tabMap = new Map(tabs.map((t) => [t.id, { status: "complete", windowId: 1, active: false, ...t }]));
  const browserTabScopes = new Map(tabScopes);
  const browserSessionTargets = new Map(sessionTargets);
  const tabRegistrationStates = new Map(tabRegStates);
  const postedEvidence = [];
  const sentActuations = [];
  const executeScriptCalls = [];
  const createdTabs = [];

  const chrome = {
    tabs: {
      async get(tabId) {
        const tab = tabMap.get(tabId);
        if (!tab) throw new Error(`missing tab ${tabId}`);
        return { ...tab };
      },
      async query(spec = {}) {
        const patterns = Array.isArray(spec.url) ? spec.url : (spec.url ? [spec.url] : []);
        return [...tabMap.values()]
          .filter((tab) => !patterns.length || patterns.some((p) => String(tab.url || "").startsWith(String(p).replace(/\*$/, ""))))
          .map((tab) => ({ ...tab }));
      },
      async update(tabId, info = {}) {
        const tab = tabMap.get(tabId);
        if (!tab) throw new Error(`missing tab ${tabId}`);
        Object.assign(tab, info);
        return { ...tab };
      },
      async remove(tabId) { tabMap.delete(tabId); },
      async create(info = {}) {
        const id = Math.max(200, ...tabMap.keys(), 0) + 1;
        const tab = { id, windowId: info.windowId || 1, url: info.url, status: "complete", active: Boolean(info.active) };
        tabMap.set(id, tab);
        createdTabs.push({ ...tab });
        return { ...tab };
      },
      async sendMessage(tabId, message) {
        if (message?.type === "h2w_get_convkey") {
          return typeof liveByTab[tabId] === "function" ? liveByTab[tabId]() : (liveByTab[tabId] || null);
        }
        return null;
      },
    },
    scripting: {
      async executeScript(details) {
        executeScriptCalls.push(details);
        return executeScriptResult;
      },
    },
  };

  const activeH2WTabUrlsForProvider = async (provider) => {
    if (provider === "claude") return ["https://claude.ai/*"];
    if (provider === "grok") return ["https://grok.com/*"];
    if (provider === "gemini") return ["https://gemini.google.com/*"];
    return ["https://chatgpt.com/*"];
  };
  const browserConversationInfo = (provider, rawUrl) => {
    if (provider === "chatgpt") return chatGptConversationInfo(rawUrl);
    if (provider === "claude") {
      const m = String(rawUrl || "").match(/^https:\/\/claude\.ai\/chat\/([0-9a-f-]{36})\/?$/i);
      return m ? { site: "claude", conversation_id: m[1].toLowerCase(), project_id: null, convKey: `https://claude.ai/chat/${m[1].toLowerCase()}` } : null;
    }
    return null;
  };
  const browserConversationInfoFromSupportedUrl = (rawUrl) => (
    browserConversationInfo("chatgpt", rawUrl) || browserConversationInfo("claude", rawUrl)
  );
  const hostPermissionPatternForUrl = (rawUrl) => {
    try { return new URL(rawUrl).origin + "/*"; } catch { return null; }
  };
  const sendTabMessageWithTimeout = async (tabId, message) => chrome.tabs.sendMessage(tabId, message);
  const postBrowserActuationEvidence = async (actuationId, evidence) => {
    postedEvidence.push({ actuationId, evidence });
  };
  const mainWorldScopeStart = backgroundSource.indexOf("function mainWorldActuationScopeError(");
  const mainWorldScopeEnd = backgroundSource.indexOf("// ---- WebChat registration ownership and document generation (end) ----", mainWorldScopeStart);
  assert.ok(mainWorldScopeStart >= 0 && mainWorldScopeEnd > mainWorldScopeStart);
  const unavailableStart = backgroundSource.indexOf("function unavailableBrowserActuationEvidence(");
  const unavailableEnd = backgroundSource.indexOf("\nfunction shouldCloseArchivedChatGptTab", unavailableStart);
  const contentReasonStart = backgroundSource.indexOf("function contentActuationEvidenceWithReason(");
  const handlerStart = backgroundSource.indexOf("async function handleBrowserActuation(");
  const handlerEnd = backgroundSource.indexOf("\nasync function handlePushBlock", handlerStart);
  const insertStart = backgroundSource.indexOf('  if (msg?.type === "h2w_insert_main") {');
  const insertEnd = backgroundSource.indexOf('\n  if (msg?.type === "h2w_get_config") {', insertStart);

  const api = new Function("deps", `
    with (deps) {
      ${backgroundSource.slice(mainWorldScopeStart, mainWorldScopeEnd)}
      ${backgroundSource.slice(contentReasonStart, unavailableStart)}
      ${backgroundSource.slice(unavailableStart, unavailableEnd)}
      ${canonicalRecoverySource}
      ${recoverySource}
      ${backgroundSource.slice(handlerStart, handlerEnd)}
      async function dispatchMainWorldMsg(msg, sender) {
        return await new Promise((resolve) => {
          const sendResponse = (resp) => resolve(resp);
          ${backgroundSource.slice(insertStart, insertEnd)}
          resolve({ ok: false, error: "unhandled" });
        });
      }
      return {
        findBrowserSessionTargetByCanonicalIdentity,
        recoverBrowserSessionTarget,
        handleBrowserActuation,
        dispatchMainWorldMsg,
      };
    }
  `)({
    chrome,
    browserTabScopes,
    browserSessionTargets,
    tabRegistrationStates,
    activeH2WTabUrlsForProvider,
    browserConversationInfo,
    browserConversationInfoFromSupportedUrl,
    hostPermissionPatternForUrl,
    sendTabMessageWithTimeout,
    postBrowserActuationEvidence,
    sendBrowserActuationTabMessage: async (tabId, message) => {
      sentActuations.push({ tabId, message });
      return { ok: true, evidence: { observed_generation: 17, command_accepted: true, resource_available: true } };
    },
    sendChatGptTabMessage: async (tabId, message) => {
      sentActuations.push({ tabId, message });
      return {
        ok: true,
        evidence: {
          observed_generation: 17,
          command_accepted: true,
          resource_available: true,
          stable_resource_ref_observed: true,
          lifecycle_observed: true,
          canonical_url_observed: true,
        },
      };
    },
    protectBoundTab: async () => {},
    loadBindings: async () => ({}),
    learnedBindingRequiredApps: () => [],
    bindingsForConv: () => [],
    shouldCloseArchivedChatGptTab: () => false,
    closeArchivedChatGptTabAfterProjectHome: async () => {},
    snapshotExperimentalSiteEpochs: () => ({}),
    isExperimentalSiteSnapshotCurrent: () => true,
    captureExperimentalSiteToken: () => null,
    isExperimentalSiteTokenCurrent: () => true,
    experimentalSiteForRequest: () => null,
    configReady: Promise.resolve(),
    h2wMainWorldInsertText: () => ({ ok: true }),
    BROWSER_CREATE_SCOPE_HANDSHAKE_TIMEOUT_MS: 1000,
    BROWSER_CREATE_CONTENT_TIMEOUT_MS: 1000,
    BROWSER_IDENTITY_SHAPE_CODES: {},
    BROWSER_IDENTITY_SHAPE_EVIDENCE_KEYS: {},
    chatGptConversationInfo,
  });

  return {
    ...api,
    browserTabScopes,
    browserSessionTargets,
    tabRegistrationStates,
    postedEvidence,
    sentActuations,
    executeScriptCalls,
    createdTabs,
  };
}

test("user isolates cached target and URL recovery from foreign account tabs | Given account A session_ref with cached or cleared target and account B holding the same canonical URL | When submit, stop, reconcile, and open run | Then account B's tab is never targeted or cached while same-account recovery preserves accountRef", { timeout: 10000 }, async () => {
  const canonicalUrl = "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555";
  const sessionA = "br_" + "a".repeat(64);
  const sessionB = "br_" + "b".repeat(64);
  const accountA = "bra_" + "a".repeat(64);
  const accountB = "bra_" + "b".repeat(64);

  // 1. Stale cached target whose tab scope drifted to account B: must be evicted and URL recovery must reject tab 71.
  const cachedDrift = backgroundActuationIsolationHarness({
    tabs: [{ id: 71, url: canonicalUrl }],
    tabScopes: [[71, { provider: "chatgpt", accountRef: accountB, spaceRef: null, observationGeneration: 17 }]],
    sessionTargets: [[sessionA, {
      provider: "chatgpt",
      tabId: 71,
      convKey: canonicalUrl,
      conversationId: "11111111-2222-4333-8444-555555555555",
      projectId: null,
      observationGeneration: 17,
      accountRef: accountA,
    }]],
    liveByTab: {
      71: {
        convKey: canonicalUrl,
        url: canonicalUrl,
        site: "chatgpt",
        browserSessionRef: sessionB,
        browserGeneration: 17,
      },
    },
  });

  await cachedDrift.handleBrowserActuation({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: "ba_" + "1".repeat(16),
    dispatch_id: "bd_" + "1".repeat(64),
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: {
      provider: "chatgpt",
      session_ref: sessionA,
      canonical_url: canonicalUrl,
      message: "for account A only",
    },
  });
  assert.equal(cachedDrift.sentActuations.length, 0, "must never send actuation to account B tab");
  assert.equal(cachedDrift.browserSessionTargets.has(sessionA), false, "account B tab must never be cached under account A session_ref");
  assert.equal(cachedDrift.postedEvidence[0]?.evidence?.resource_available, false);

  // 2. Empty cache (SW restart) with account B open on canonical URL across submit, stop, reconcile, and open.
  for (const op of [
    "herdr_mcp.browser_dispatch.submit",
    "herdr_mcp.browser_dispatch.stop",
    "herdr_mcp.browser_dispatch.reconcile",
    "herdr_mcp.browser_session.open",
  ]) {
    const swRestart = backgroundActuationIsolationHarness({
      tabs: [{ id: 81, url: canonicalUrl }],
      tabScopes: [[81, { provider: "chatgpt", accountRef: accountB, spaceRef: null, observationGeneration: 17 }]],
      liveByTab: {
        81: {
          convKey: canonicalUrl,
          url: canonicalUrl,
          site: "chatgpt",
          browserSessionRef: sessionB,
          browserGeneration: 17,
        },
      },
    });
    await swRestart.handleBrowserActuation({
      protocol: "herdr-browser-actuation/v1",
      actuation_id: "ba_" + "2".repeat(16),
      dispatch_id: "bd_" + "2".repeat(64),
      operation: op,
      expected_generation: 17,
      params: {
        provider: "chatgpt",
        session_ref: sessionA,
        canonical_url: canonicalUrl,
        message: "for account A only",
      },
    });
    assert.equal(swRestart.sentActuations.length, 0, `${op} must not hit account B tab`);
    assert.equal(swRestart.createdTabs.length, 0, `${op} must not open a new tab for foreign account mismatch`);
    assert.equal(swRestart.browserSessionTargets.has(sessionA), false, `${op} must not cache account B tab`);
    assert.equal(swRestart.postedEvidence[0]?.evidence?.resource_available, false, `${op} must report unavailable`);
  }

  // 3. Same-account recovery preserves accountRef and spaceRef and succeeds normally.
  const spaceA = "brs_" + "a".repeat(64);
  const sameAccount = backgroundActuationIsolationHarness({
    tabs: [{ id: 91, url: canonicalUrl }],
    tabScopes: [[91, { provider: "chatgpt", accountRef: accountA, spaceRef: spaceA, observationGeneration: 17 }]],
    liveByTab: {
      91: {
        convKey: canonicalUrl,
        url: canonicalUrl,
        site: "chatgpt",
        browserSessionRef: sessionA,
        browserGeneration: 17,
      },
    },
  });
  const recovered = await sameAccount.recoverBrowserSessionTarget(sessionA, 17, "chatgpt");
  assert.equal(recovered.target?.tabId, 91);
  assert.equal(recovered.target?.accountRef, accountA);
  assert.equal(recovered.target?.spaceRef, spaceA);
});

test("user blocks MAIN-world insert and submit when tab scope switched accounts | Given a tab whose scope drifted to account B | When h2w_insert_main or h2w_submit_main carries account A expectation | Then executeScript is never invoked", { timeout: 10000 }, async () => {
  const canonicalUrl = "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555";
  const h = backgroundActuationIsolationHarness({
    tabs: [{ id: 75, url: canonicalUrl }],
    tabScopes: [[75, { provider: "chatgpt", accountRef: "bra_B", spaceRef: null, observationGeneration: 17 }]],
    sessionTargets: [["br_B", {
      provider: "chatgpt",
      tabId: 75,
      convKey: canonicalUrl,
      conversationId: "11111111-2222-4333-8444-555555555555",
      observationGeneration: 17,
      accountRef: "bra_B",
    }]],
  });

  const insertResp = await h.dispatchMainWorldMsg(
    {
      type: "h2w_insert_main",
      site: "chatgpt",
      convKey: canonicalUrl,
      text: "secret prompt",
      selector: "#prompt-textarea",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 75, url: canonicalUrl } },
  );
  const submitResp = await h.dispatchMainWorldMsg(
    {
      type: "h2w_submit_main",
      site: "chatgpt",
      convKey: canonicalUrl,
      selector: "#prompt-textarea",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 75, url: canonicalUrl } },
  );

  assert.equal(insertResp.ok, false);
  assert.equal(submitResp.ok, false);
  assert.equal(h.executeScriptCalls.length, 0, "mismatched tab scope must never execute MAIN-world scripts");
});

test("user bounds Claude and Grok identity reads on hanging network | Given /api/auth hangs without resolving | When getAccountObservation runs with a bounded timeout | Then it aborts the fetch and returns a bounded result without hanging", { timeout: 10000 }, async () => {
  for (const spec of [
    {
      file: "../extension/content/injector/claude.js",
      url: "https://claude.ai/chat/123e4567-e89b-12d3-a456-426614174000",
    },
    {
      file: "../extension/content/injector/grok.js",
      url: "https://grok.com/c/123e4567-e89b-12d3-a456-426614174000",
    },
  ]) {
    const adapterSource = readFileSync(new URL(spec.file, import.meta.url), "utf8");
    const scheduled = [];
    let clearedCount = 0;
    let aborted = false;
    let sawSignal = false;
    class FakeAbortController {
      constructor() {
        this.signal = {
          aborted: false,
          listeners: [],
          addEventListener(type, fn) {
            if (type === "abort") this.listeners.push(fn);
          },
        };
      }
      abort() {
        aborted = true;
        this.signal.aborted = true;
        for (const fn of this.signal.listeners) fn();
      }
    }
    class BaseAdapter {
      elementVisible() { return true; }
    }
    const window = {};
    const ctx = vm.createContext({
      BaseAdapter,
      registerH2WAdapter: (adapter) => { window.__H2W_ADAPTER__ = adapter; return adapter; },
      URL,
      TextEncoder,
      Uint8Array,
      crypto: webcrypto,
      globalThis: null,
      AbortController: FakeAbortController,
      document: { querySelector: () => null, querySelectorAll: () => [] },
      location: new URL(spec.url),
      localStorage: { getItem: () => null },
      window,
      setTimeout: (fn, ms) => {
        const token = scheduled.length + 1;
        scheduled.push({ token, fn, ms, cleared: false });
        return token;
      },
      clearTimeout: (token) => {
        const entry = scheduled.find((item) => item.token === token);
        if (entry && !entry.cleared) {
          entry.cleared = true;
          clearedCount += 1;
        }
      },
      fetch: (_input, init = {}) => {
        sawSignal = Boolean(init.signal);
        return new Promise((_resolve, reject) => {
          init.signal?.addEventListener("abort", () => reject(new Error("Aborted")));
        });
      },
    });
    ctx.globalThis = ctx;
    vm.runInContext(adapterSource, ctx, { filename: spec.file });

    const pending = window.__H2W_ADAPTER__.getAccountObservation(50);
    await Promise.resolve();
    assert.equal(sawSignal, true, `${spec.file} must pass AbortController signal to fetch`);
    assert.equal(scheduled.length, 1, `${spec.file} must schedule a bounded timeout`);
    assert.equal(scheduled[0].ms, 50);
    scheduled[0].fn();

    const observed = await pending;
    assert.equal(aborted, true, `${spec.file} must abort hanging fetch on timeout`);
    assert.equal(clearedCount, 1, `${spec.file} must clear timeout timer in finally`);
    assert.deepEqual(JSON.parse(JSON.stringify(observed)), { nativeIdentity: null, email: null });
  }
});

function actuationRevalidationHarness(ctx = {}) {
  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const commandStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", commandStart);
  const helperStart = wakeSource.indexOf("  // The exact Unicode White_Space set Rust");
  const helperEnd = wakeSource.indexOf("\n  function providerCanonicalConversationObserved()", helperStart);
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  const wakeSubmitStart = wakeSource.indexOf("  function captureSubmitAckBaseline(");
  const wakeSubmitEnd = wakeSource.indexOf("  // ---- Delivery confirmation on SpeaksJSON sites ----", wakeSubmitStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart);
  assert.ok(commandStart >= 0 && commandEnd > commandStart);
  assert.ok(helperStart >= 0 && helperEnd > helperStart);
  assert.ok(baselineHelperStart >= 0 && baselineHelperStart < commandStart);
  assert.ok(wakeSubmitStart >= 0 && wakeSubmitEnd > wakeSubmitStart);

  const state = {
    now: 1_000,
    clicks: 0,
    stopClicks: 0,
    enterSubmits: 0,
    mainWorldSubmits: 0,
    clearComposerCalls: 0,
    clearDraftCalls: 0,
    registerCalls: 0,
    titleProjectionCalls: 0,
    observeSettlementCalls: 0,
    adapterName: "chatgpt",
    currentConvKey: "https://chatgpt.com/c/current",
    registeredSessionRef: "br_" + "a".repeat(64),
    registeredGeneration: 17,
    registeredConvKey: "https://chatgpt.com/c/current",
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-A",
    canonicalObserved: true,
    inputHasContent: false,
    composerText: "",
    stopVisible: false,
    turnInProgress: false,
    snapshots: [{ ok: true, userMessageId: "user-1", userText: "prior" }],
    domBefore: { messageId: "user-1", exactMessageId: true, text: "prior", count: 1 },
    domAfter: { messageId: "user-1", exactMessageId: true, text: "prior", count: 1 },
    assistantSnapshot: { messageId: "asst-1", text: "prior reply", count: 1 },
    reservationWrites: [],
    reservationRemovals: 0,
    ...ctx,
  };
  if (!state.stopButton) {
    state.stopButton = {
      disabled: false,
      getAttribute: () => null,
      click() {
        state.stopClicks += 1;
        state.stopVisible = false;
        if (typeof state.onStopClick === "function") state.onStopClick(state);
      },
    };
  }
  state.input = state.input || { innerText: state.composerText || "" };
  state.sendButton = state.sendButton || {
    disabled: false,
    click() {
      state.clicks += 1;
      if (typeof state.onSendClick === "function") state.onSendClick(state);
    },
  };

  state.crypto = webcrypto;
  const api = new Function("ctx", `
    const crypto = ctx.crypto;
    const MutationObserver = class { observe() {} disconnect() {} };
    const BROWSER_PERFORMANCE = null;
    const window = {
      __H2W_PERMISSION__: {
        createPermissionClicker: () => ({ tryClick: () => ({ handled: false }) }),
      },
    };
    const document = { hidden: false };
    const Date = { now: () => ctx.now };
    const scheduledTimers = [];
    const setTimeout = (fn, ms) => {
      const id = scheduledTimers.length + 1;
      scheduledTimers.push({ id, fn, ms, cleared: false });
      return id;
    };
    const clearTimeout = (id) => {
      const entry = scheduledTimers.find((t) => t.id === id);
      if (entry) entry.cleared = true;
    };
    const wait = async (ms = 0) => {
      ctx.now += Math.max(1, ms || 1);
      if (typeof ctx.onWait === "function") await ctx.onWait(ms, ctx);
    };
    const runtimeAlive = () => true;
    let siteActive = true;
    let siteEpoch = 1;
    const currentExperimentalSiteEpoch = () => siteEpoch;
    const isExperimentalSiteEpochCurrent = (epoch) => siteActive && epoch === siteEpoch;
    const isWakeSiteRequestCurrent = () => siteActive;
    const normText = (value) => String(value || "").replace(/\\s+/g, " ").trim();
    const composerNorm = () => normText(ctx.composerText || "");
    const composerHasSameWake = () => ctx.composerHasSameWake === true;
    const isExtensionStaleComposer = () => false;
    const normalizeHerdrMentionAlias = (value) => String(value || "").toLowerCase();
    const currentHerdrRequiredApps = () => ctx.herdrApps || [];
    const ADAPTER = {
      name: ctx.adapterName,
      capabilities: {
        browserActuation: true,
        stopGeneration: true,
        sessionCreate: ctx.adapterName === "chatgpt",
        sessionOpen: ctx.adapterName === "chatgpt",
        chatModeGuard: ctx.adapterName === "chatgpt",
        titleProjection: ctx.adapterName === "chatgpt",
      },
      policy: { submitAckTimeoutMs: 4000 },
      needsMainWorldInsert: ctx.needsMainWorldInsert !== false,
      prepareBrowserActuation: async () => {
        if (typeof ctx.onPrepareActuation === "function") return ctx.onPrepareActuation(ctx);
        return { ok: true, switched: false };
      },
      getConversationKey: () => (typeof ctx.getConvKey === "function" ? ctx.getConvKey(ctx) : ctx.currentConvKey),
      getCanonicalConversationUrl: () => (ctx.canonicalObserved === false ? "" : ctx.currentConvKey),
      getInputEl: () => ctx.input,
      inputHasContent: () => (typeof ctx.getInputHasContent === "function" ? ctx.getInputHasContent(ctx) : ctx.inputHasContent === true),
      getComposerTextWithoutAppPills: () => ctx.composerText || "",
      getSelectedComposerApps: () => [],
      getWatchMainWorldSelector: () => "#prompt-textarea",
      composerHasOnlyAppPills: () => false,
      getStopButtonCandidates: () => (ctx.stopVisible ? [ctx.stopButton] : []),
      elementVisible: () => true,
      getAcceptedUserAppIdentity: () => [],
      getAccountObservation: ctx.hangIdentity
        ? () => new Promise(() => {})
        : (typeof ctx.getAccountObservation === "function"
          ? () => ctx.getAccountObservation(ctx)
          : async () => ({
              nativeIdentity: typeof ctx.getLiveAccount === "function"
                ? ctx.getLiveAccount(ctx)
                : ctx.liveAccountNativeIdentity,
              email: null,
            })),
      getAccountNativeIdentity: async () => (typeof ctx.getLiveAccount === "function"
        ? ctx.getLiveAccount(ctx)
        : ctx.liveAccountNativeIdentity),
    };
    const chatGptConversationId = () => {
      const m = String(ADAPTER.getConversationKey() || "").match(/\\/c\\/([^/?#]+)/);
      return m ? m[1] : null;
    };
    const sessionStorage = {
      setItem: (k, v) => ctx.reservationWrites.push([k, v]),
      removeItem: () => { ctx.reservationRemovals += 1; },
    };
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
    const BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS = 30000;
    let registeredBrowserSessionRef = ctx.registeredSessionRef;
    let registeredBrowserGeneration = ctx.registeredGeneration;
    let registeredConvKey = ctx.registeredConvKey;
    let registeredAccountNativeIdentity = ctx.registeredAccountNativeIdentity;
    let lastPublishedAccountNativeIdentity = ctx.registeredAccountNativeIdentity;
    const acceptedDispatchAssignments = new Map();
    const providerCanonicalConversationObserved = () => ctx.canonicalObserved !== false;
    const isTurnInProgress = () => (typeof ctx.isTurnInProgressFn === "function" ? ctx.isTurnInProgressFn(ctx) : ctx.turnInProgress === true);
    const isComposerGenerating = () => isTurnInProgress();
    const composerBusyReason = () => null;
    const findSendButton = () => ctx.sendButton;
    const isSendButton = (btn) => Boolean(btn) && btn.disabled !== true;
    const dispatchEnterSubmit = () => {
      ctx.enterSubmits += 1;
      if (typeof ctx.onEnterSubmit === "function") ctx.onEnterSubmit(ctx);
    };
    const submitMainWorld = async () => { ctx.mainWorldSubmits += 1; return { ok: true }; };
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    const ensureTextAfterComposerAppSelection = async () => true;
    const ensureCommitted = async (text) => {
      ctx.composerText = text;
      ctx.inputHasContent = true;
      if (typeof ctx.onEnsureCommitted === "function") await ctx.onEnsureCommitted(ctx);
      return true;
    };
    const clearComposer = async () => {
      ctx.clearComposerCalls += 1;
      ctx.composerText = "";
      ctx.inputHasContent = false;
    };
    const clearAutomationDraft = async () => {
      ctx.clearDraftCalls += 1;
      return "cleared";
    };
    const waitForComposerIdle = async () => true;
    const latestTurnForRole = (role) => {
      if (role !== "user") return null;
      return typeof ctx.latestUserTurn === "function" ? ctx.latestUserTurn(ctx) : null;
    };
    const resetRegistrationOnAccountSwitch = (nextId) => {
      ctx.resetAccountSwitchCalls = (ctx.resetAccountSwitchCalls || 0) + 1;
      if (registeredAccountNativeIdentity && nextId !== registeredAccountNativeIdentity) {
        registeredBrowserSessionRef = null;
        registeredBrowserGeneration = null;
        registeredConvKey = null;
        registeredAccountNativeIdentity = null;
      } else if (!nextId && (registeredBrowserSessionRef || registeredAccountNativeIdentity)) {
        registeredBrowserSessionRef = null;
        registeredBrowserGeneration = null;
        registeredConvKey = null;
        registeredAccountNativeIdentity = null;
      }
    };
    const registerCurrentConversation = async (reason) => {
      ctx.registerCalls += 1;
      ctx.registerReasons = ctx.registerReasons || [];
      ctx.registerReasons.push(reason);
      if (typeof ctx.onRegister === "function") {
        const res = await ctx.onRegister(reason, ctx);
        if (res) {
          registeredConvKey = res.convKey ?? ADAPTER.getConversationKey();
          registeredBrowserSessionRef = res.sessionRef ?? null;
          registeredBrowserGeneration = res.generation ?? 17;
          registeredAccountNativeIdentity = res.accountNativeIdentity ?? null;
        }
        return res;
      }
      return null;
    };
    const observeBrowserResultSettlement = async () => {
      ctx.observeSettlementCalls += 1;
      if (typeof ctx.onObserveSettlement === "function") return ctx.onObserveSettlement(ctx);
      return true;
    };
    let snapshotIndex = 0;
    const fetchChatGptConversationSnapshot = async () => {
      if (typeof ctx.onSnapshot === "function") return ctx.onSnapshot(ctx);
      const val = ctx.snapshots[Math.min(snapshotIndex, ctx.snapshots.length - 1)] || { ok: false };
      snapshotIndex += 1;
      return val;
    };
    let userSnapshotCalls = 0;
    const providerMessageSnapshot = (role) => {
      if (role === "assistant") return ctx.assistantSnapshot;
      const first = userSnapshotCalls === 0;
      userSnapshotCalls += 1;
      return first ? ctx.domBefore : ctx.domAfter;
    };
    const projectChatGptConversationTitle = async () => {
      ctx.titleProjectionCalls += 1;
      return { status: "applied", changed: true, provider: "chatgpt", readback_verified: true };
    };
    ${wakeSource.slice(evidenceStart, evidenceEnd)}
    ${wakeSource.slice(helperStart, helperEnd)}
    ${wakeSource.slice(wakeSubmitStart, wakeSubmitEnd)}
    ${wakeSource.slice(baselineHelperStart, commandEnd)}
    return {
      performBrowserActuationCommand,
      acceptedDispatchAssignments,
      getRegistrationState: () => ({
        registeredBrowserSessionRef,
        registeredBrowserGeneration,
        registeredConvKey,
        registeredAccountNativeIdentity,
      }),
      flushTimers: () => {
        for (const t of scheduledTimers) {
          if (!t.cleared) t.fn();
        }
      },
    };
  `)(state);

  return { ...api, ctx: state };
}

test("user prevents Stop success when account switches before or during Stop wait | Given ChatGPT, Claude, or Grok with a visible Stop control | When account switches before click or while waiting for Stop to settle | Then before-click refuses with zero clicks and mid-wait stays uncertain without reporting stopped", { timeout: 10000 }, async () => {
  for (const adapterName of ["chatgpt", "claude", "grok"]) {
    // 1. Account switched before Stop click -> zero clicks, resource_available: false.
    const beforeClick = actuationRevalidationHarness({
      adapterName,
      currentConvKey: adapterName === "chatgpt"
        ? "https://chatgpt.com/c/current"
        : (adapterName === "claude"
          ? "https://claude.ai/chat/123e4567-e89b-12d3-a456-426614174000"
          : "https://grok.com/c/123e4567-e89b-12d3-a456-426614174000"),
      registeredConvKey: adapterName === "chatgpt"
        ? "https://chatgpt.com/c/current"
        : (adapterName === "claude"
          ? "https://claude.ai/chat/123e4567-e89b-12d3-a456-426614174000"
          : "https://grok.com/c/123e4567-e89b-12d3-a456-426614174000"),
      stopVisible: true,
      registeredAccountNativeIdentity: "acct-A",
      liveAccountNativeIdentity: "acct-B",
    });
    const beforeEvidence = await beforeClick.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.stop",
      expected_generation: 17,
      params: { session_ref: "br_" + "a".repeat(64), provider: adapterName },
    });
    assert.equal(beforeClick.ctx.stopClicks, 0, `${adapterName} must not click Stop after account switch`);
    assert.equal(beforeEvidence.command_accepted, false);
    assert.equal(beforeEvidence.resource_available, false);
    assert.equal(beforeEvidence.result?.error, "browser_stop_account_mismatch");

    // 2. Account switched after Stop click while waiting for stop control disappearance -> uncertain, NOT generation_stopped.
    const convKey = adapterName === "chatgpt"
      ? "https://chatgpt.com/c/current"
      : (adapterName === "claude"
        ? "https://claude.ai/chat/123e4567-e89b-12d3-a456-426614174000"
        : "https://grok.com/c/123e4567-e89b-12d3-a456-426614174000");
    const duringWait = actuationRevalidationHarness({
      adapterName,
      currentConvKey: convKey,
      registeredConvKey: convKey,
      stopVisible: true,
      registeredAccountNativeIdentity: "acct-A",
      liveAccountNativeIdentity: "acct-A",
      onStopClick: (s) => { s.liveAccountNativeIdentity = "acct-B"; },
    });
    const midEvidence = await duringWait.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.stop",
      expected_generation: 17,
      params: { session_ref: "br_" + "a".repeat(64), provider: adapterName },
    });
    assert.equal(duringWait.ctx.stopClicks, 1);
    assert.equal(midEvidence.command_accepted, true);
    assert.equal(midEvidence.resource_available, true);
    assert.equal(midEvidence.rejected, false);
    assert.equal(midEvidence.generation_stopped, false, `${adapterName} must not treat disappeared Stop on account B as stopped`);
    assert.equal(midEvidence.generation_status_observed, false);
    assert.equal(midEvidence.generation_owner, null);
    assert.equal(midEvidence.result?.error, "browser_stop_account_mismatch");
  }
});

test("user blocks draft clear and submit before mutation and keeps post-submit switch uncertain | Given recoverable draft or mid-dispatch account switch | When dispatch.submit runs | Then switch before clear or before Enter refuses with zero mutation and switch after Enter stays uncertain", { timeout: 10000 }, async () => {
  // 1. Account switched before recoverable draft cleanup -> clearComposer never called.
  const prompt = "my prompt";
  const promptSha = Buffer.from(await webcrypto.subtle.digest("SHA-256", new TextEncoder().encode(prompt))).toString("hex");
  const beforeClear = actuationRevalidationHarness({
    inputHasContent: true,
    composerText: prompt,
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-B",
  });
  const beforeClearRes = await beforeClear.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: {
      session_ref: "br_" + "a".repeat(64),
      message: prompt,
      required_apps: [],
      recoverable_automation_draft_sha256s: [promptSha],
    },
  });
  assert.equal(beforeClear.ctx.clearComposerCalls, 0, "must not clear composer after account switch");
  assert.equal(beforeClear.ctx.enterSubmits, 0);
  assert.equal(beforeClearRes.command_accepted, false);
  assert.equal(beforeClearRes.resource_available, false);
  assert.equal(beforeClearRes.result?.error, "browser_dispatch_account_mismatch");

  // 2. Account switched right after MAIN-world insert and before Enter -> zero Enter submits, zero draft clear.
  const beforeEnter = actuationRevalidationHarness({
    snapshots: [{ ok: true, userMessageId: "user-1", userText: "prior" }],
    onEnsureCommitted: (s) => { s.liveAccountNativeIdentity = "acct-B"; },
  });
  const beforeEnterRes = await beforeEnter.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { session_ref: "br_" + "a".repeat(64), message: prompt, required_apps: [] },
  });
  assert.equal(beforeEnter.ctx.enterSubmits, 0, "must not press Enter after account switch");
  assert.equal(beforeEnter.ctx.clearDraftCalls, 0, "must not mutate account B composer with draft cleanup");
  assert.equal(beforeEnterRes.command_accepted, false);
  assert.equal(beforeEnterRes.resource_available, false);
  assert.equal(beforeEnterRes.result?.error, "browser_dispatch_account_mismatch");

  // 3. Account switched after Enter -> stays uncertain, does not write acceptedDispatchAssignments.
  let snapshotCall = 0;
  const afterEnter = actuationRevalidationHarness({
    onEnterSubmit: (s) => { s.liveAccountNativeIdentity = "acct-B"; },
    onSnapshot: () => {
      snapshotCall += 1;
      return snapshotCall === 1
        ? { ok: true, userMessageId: "user-1", userText: "prior" }
        : { ok: true, userMessageId: "user-2", userText: prompt, messageId: "asst-2" };
    },
  });
  const afterEnterRes = await afterEnter.performBrowserActuationCommand({
    dispatch_id: "bd_" + "f".repeat(64),
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { session_ref: "br_" + "a".repeat(64), message: prompt, required_apps: [] },
  });
  assert.equal(afterEnter.ctx.enterSubmits, 1);
  assert.equal(afterEnterRes.command_accepted, true);
  assert.equal(afterEnterRes.resource_available, true);
  assert.equal(afterEnterRes.rejected, false);
  assert.equal(afterEnterRes.accepted_message_observed, false);
  assert.equal(afterEnterRes.message_baseline_advanced, false);
  assert.equal(afterEnterRes.generation_owner, null);
  assert.equal(afterEnterRes.result?.error, "browser_dispatch_account_mismatch");
  assert.equal(afterEnter.acceptedDispatchAssignments.size, 0);
});

test("user handles reload registration safely at actuation points | Given a freshly reloaded tab without local registration state | When actuation re-checks identity | Then same-account succeeds, switched account refuses with zero mutation, and unavailable identity fails closed", { timeout: 10000 }, async () => {
  const sessionA = "br_" + "a".repeat(64);
  const sessionB = "br_" + "b".repeat(64);

  // 1. Reloaded tab still under account A: registers once and succeeds.
  let snapA = 0;
  const sameAfterReload = actuationRevalidationHarness({
    registeredSessionRef: null,
    registeredGeneration: null,
    registeredConvKey: null,
    registeredAccountNativeIdentity: null,
    liveAccountNativeIdentity: "acct-A",
    onRegister: async (_reason, s) => ({
      sessionRef: sessionA,
      generation: 17,
      convKey: "https://chatgpt.com/c/current",
      accountNativeIdentity: s.liveAccountNativeIdentity,
    }),
    onSnapshot: () => {
      snapA += 1;
      return snapA === 1
        ? { ok: true, userMessageId: "u1", userText: "prior" }
        : { ok: true, userMessageId: "u2", userText: "hello", messageId: "a2" };
    },
    latestUserTurn: (s) => (s.enterSubmits >= 1 ? { innerText: "hello" } : null),
    isTurnInProgressFn: (s) => s.enterSubmits >= 1,
  });
  const okRes = await sameAfterReload.performBrowserActuationCommand({
    dispatch_id: "bd_" + "3".repeat(64),
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { session_ref: sessionA, message: "hello", required_apps: [] },
  });
  assert.equal(sameAfterReload.ctx.registerCalls, 1);
  assert.equal(okRes.accepted_message_observed, true);
  assert.equal(okRes.result?.accepted_user_message_ref, "u2");

  // 2. Reloaded tab now under account B -> refuses before any submit with zero mutation.
  const switchedAfterReload = actuationRevalidationHarness({
    registeredSessionRef: null,
    registeredGeneration: null,
    registeredConvKey: null,
    registeredAccountNativeIdentity: null,
    liveAccountNativeIdentity: "acct-B",
    onRegister: async (_reason, s) => ({
      sessionRef: sessionB,
      generation: 17,
      convKey: "https://chatgpt.com/c/current",
      accountNativeIdentity: s.liveAccountNativeIdentity,
    }),
  });
  const switchedRes = await switchedAfterReload.performBrowserActuationCommand({
    dispatch_id: "bd_" + "4".repeat(64),
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { session_ref: sessionA, message: "hello", required_apps: [] },
  });
  assert.equal(switchedAfterReload.ctx.enterSubmits, 0);
  assert.equal(switchedRes.command_accepted, false);
  assert.equal(switchedRes.resource_available, false);
  assert.equal(switchedRes.result?.error, "browser_dispatch_account_mismatch");

  // 3. Reloaded tab with unreadable/unavailable identity -> fails closed with zero mutation.
  const unavailableAfterReload = actuationRevalidationHarness({
    registeredSessionRef: null,
    registeredGeneration: null,
    registeredConvKey: null,
    registeredAccountNativeIdentity: null,
    liveAccountNativeIdentity: null,
  });
  const unavailRes = await unavailableAfterReload.performBrowserActuationCommand({
    dispatch_id: "bd_" + "5".repeat(64),
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { session_ref: sessionA, message: "hello", required_apps: [] },
  });
  assert.equal(unavailableAfterReload.ctx.enterSubmits, 0);
  assert.equal(unavailRes.command_accepted, false);
  assert.equal(unavailRes.resource_available, false);
  assert.equal(unavailRes.result?.error, "browser_dispatch_account_unavailable");
});

test("user allows normal create route replacement while blocking account switch during create | Given session.create on launcher | When navigating to the new conversation under the same account vs after switching to account B | Then same-account create succeeds and switched-account create stays uncertain without registering or projecting title", { timeout: 10000 }, async () => {
  const newConv = "https://chatgpt.com/c/new-conv-1";
  const newSessionRef = "br_" + "9".repeat(64);
  const reservationRef = "bsr_" + "8".repeat(64);

  // 1. Normal replacement route under same account (even if route watcher transiently cleared registeredAccountNativeIdentity).
  let navigated = false;
  const normalCreate = actuationRevalidationHarness({
    currentConvKey: "https://chatgpt.com",
    registeredConvKey: "https://chatgpt.com",
    registeredSessionRef: null,
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-A",
    getConvKey: (s) => s.currentConvKey,
    onEnterSubmit: (s) => {
      navigated = true;
      s.currentConvKey = newConv;
      // Simulate route change clearing local registration state transiently before browser-session-create registers.
    },
    onSnapshot: () => (navigated
      ? { ok: true, userMessageId: "user-new-1", userText: "first turn", messageId: "asst-new-1" }
      : { ok: false }),
    latestUserTurn: () => (navigated ? { innerText: "first turn" } : null),
    onRegister: async () => ({
      sessionRef: newSessionRef,
      generation: 17,
      convKey: newConv,
      accountNativeIdentity: "acct-A",
    }),
  });
  const normalRes = await normalCreate.performBrowserActuationCommand({
    dispatch_id: "bd_" + "6".repeat(64),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: { reservation_ref: reservationRef, message: "first turn", required_apps: [], display_label: "Worker" },
  });
  assert.equal(normalRes.command_accepted, true);
  assert.equal(normalRes.accepted_message_observed, true);
  assert.equal(normalRes.stable_resource_ref_observed, true);
  assert.equal(normalRes.lifecycle_observed, true);
  assert.equal(normalRes.canonical_url_observed, true);
  assert.equal(normalCreate.ctx.titleProjectionCalls, 1);

  // 2. Account switch to B during post-submit replacement route -> uncertain, no register, no title projection, clears reservation.
  let switchedNav = false;
  const switchedCreate = actuationRevalidationHarness({
    currentConvKey: "https://chatgpt.com",
    registeredConvKey: "https://chatgpt.com",
    registeredSessionRef: null,
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-A",
    getConvKey: (s) => s.currentConvKey,
    onEnterSubmit: (s) => {
      switchedNav = true;
      s.currentConvKey = newConv;
      s.liveAccountNativeIdentity = "acct-B";
    },
    onSnapshot: () => (switchedNav
      ? { ok: true, userMessageId: "user-foreign", userText: "first turn", messageId: "asst-foreign" }
      : { ok: false }),
    latestUserTurn: () => (switchedNav ? { innerText: "first turn" } : null),
  });
  const switchedRes = await switchedCreate.performBrowserActuationCommand({
    dispatch_id: "bd_" + "7".repeat(64),
    operation: "herdr_mcp.browser_session.create",
    expected_generation: 17,
    params: { reservation_ref: reservationRef, message: "first turn", required_apps: [], display_label: "Worker" },
  });
  assert.equal(switchedRes.command_accepted, true);
  assert.equal(switchedRes.resource_available, true);
  assert.equal(switchedRes.rejected, false);
  assert.equal(switchedRes.accepted_message_observed, false);
  assert.equal(switchedRes.stable_resource_ref_observed, false);
  assert.equal(switchedRes.result?.error, "browser_create_account_mismatch");
  assert.equal(switchedCreate.ctx.registerCalls, 0);
  assert.equal(switchedCreate.ctx.titleProjectionCalls, 0);
  assert.equal(switchedCreate.ctx.reservationRemovals, 1);
});

test("user blocks reconcile when account switches before or mid-reconcile | Given dispatch.reconcile for session A | When account switches before reconcile, during snapshot read, or during settle_result wait | Then no acceptance or settlement state is recorded", { timeout: 10000 }, async () => {
  const sessionA = "br_" + "a".repeat(64);
  const prompt = "reconciled prompt";
  const promptSha = Buffer.from(await webcrypto.subtle.digest("SHA-256", new TextEncoder().encode(prompt))).toString("hex");

  // 1. Account switched before reconcile -> refused, zero writes.
  const beforeReconcile = actuationRevalidationHarness({
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-B",
    snapshots: [{ ok: true, userMessageId: "u-9", userText: prompt }],
  });
  const beforeRes = await beforeReconcile.performBrowserActuationCommand({
    dispatch_id: "bd_" + "a".repeat(64),
    operation: "herdr_mcp.browser_dispatch.reconcile",
    expected_generation: 17,
    params: { session_ref: sessionA, message_sha256: promptSha, message_canonical_sha256: promptSha },
  });
  assert.equal(beforeRes.command_accepted, false);
  assert.equal(beforeRes.resource_available, false);
  assert.equal(beforeRes.accepted_message_observed, false);
  assert.equal(beforeRes.result?.error, "browser_reconcile_account_mismatch");
  assert.equal(beforeReconcile.acceptedDispatchAssignments.size, 0);

  // 2. Account switched during fetchChatGptConversationSnapshot inside digest-reconcile -> refused, zero acceptance/assignment.
  const midDigest = actuationRevalidationHarness({
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-A",
    onSnapshot: (s) => {
      s.liveAccountNativeIdentity = "acct-B";
      return { ok: true, userMessageId: "u-10", userText: prompt, messageId: "a-10" };
    },
  });
  const midDigestRes = await midDigest.performBrowserActuationCommand({
    dispatch_id: "bd_" + "b".repeat(64),
    operation: "herdr_mcp.browser_dispatch.reconcile",
    expected_generation: 17,
    params: { session_ref: sessionA, message_sha256: promptSha, message_canonical_sha256: promptSha },
  });
  assert.equal(midDigestRes.resource_available, false);
  assert.equal(midDigestRes.accepted_message_observed, false);
  assert.equal(midDigestRes.result?.error, "browser_reconcile_account_mismatch");
  assert.equal(midDigest.acceptedDispatchAssignments.size, 0);

  // 3. Account switched during wait(1050) inside settle_result: true -> skips second settlement observe.
  const midSettle = actuationRevalidationHarness({
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-A",
    onObserveSettlement: async () => false,
    onWait: async (_ms, s) => { s.liveAccountNativeIdentity = "acct-B"; },
  });
  const midSettleRes = await midSettle.performBrowserActuationCommand({
    dispatch_id: "bd_" + "c".repeat(64),
    operation: "herdr_mcp.browser_dispatch.reconcile",
    expected_generation: 17,
    params: {
      session_ref: sessionA,
      settle_result: true,
      accepted_user_message_ref: "u-11",
    },
  });
  assert.equal(midSettle.ctx.observeSettlementCalls, 1, "must not run second settlement observe after account switch");
  assert.equal(midSettleRes.resource_available, false);
  assert.equal(midSettleRes.result?.error, "browser_reconcile_account_mismatch");
});

function mainWorldPageExecutionHarness({
  tabs = [],
  tabScopes = [],
  sessionTargets = [],
  tabRegStates = [],
  pageState = {},
  onBeforeExecute = null,
  onDebuggerAttach = null,
  onDebuggerSendCommand = null,
  onSleep = null,
} = {}) {
  const tabMap = new Map(tabs.map((t) => [t.id, { status: "complete", windowId: 1, active: false, ...t }]));
  const browserTabScopes = new Map(tabScopes);
  const browserSessionTargets = new Map(sessionTargets);
  const tabRegistrationStates = new Map(tabRegStates);
  const focusCalls = [];
  const execCommandCalls = [];
  const sendClickCalls = [];
  const sentDebuggerKeys = [];
  const debuggerCalls = [];
  const sleepCalls = [];
  let debuggerAttached = false;
  let detachCalls = 0;

  const page = {
    locationUrl: pageState.locationUrl || "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555",
    composerText: pageState.composerText || "",
    localStorageData: { ...(pageState.localStorageData || {}) },
    authPayloads: pageState.authPayloads || {},
    authFetchCount: 0,
    ...pageState,
  };

  const makePageVmContext = (args) => {
    const u = new URL(page.locationUrl);
    const sendButton = {
      disabled: false,
      getAttribute: (name) => (name === "type" ? "submit" : null),
      click: () => { sendClickCalls.push({ locationUrl: page.locationUrl }); },
    };
    const form = {
      requestSubmit: () => {},
      querySelector: (sel) => (sel.includes("send-button") ? sendButton : null),
    };
    const inputEl = {
      offsetParent: {},
      get innerText() { return page.composerText; },
      set innerText(v) { page.composerText = String(v || ""); },
      get textContent() { return page.composerText; },
      set textContent(v) { page.composerText = String(v || ""); },
      lastChild: null,
      focus: () => { focusCalls.push({ locationUrl: page.locationUrl }); },
      dispatchEvent: () => true,
      closest: (sel) => (sel === "form" ? form : null),
      cloneNode: () => ({
        querySelectorAll: () => [],
        innerText: page.composerText,
        textContent: page.composerText,
      }),
    };
    const document = {
      querySelectorAll: (sel) => (String(sel || "").includes("prompt-textarea") || String(sel || "").includes("ProseMirror") || String(sel || "").includes("ql-editor") || String(sel || "").includes("ds-scroll-area") || String(sel || "").includes("textbox") ? [inputEl] : []),
      createRange: () => ({
        selectNodeContents: () => {},
        collapse: () => {},
      }),
      execCommand: (cmd, _ui, val) => {
        execCommandCalls.push({ cmd, val });
        if (cmd === "insertText") {
          page.composerText = `${page.composerText}${String(val || "")}`;
          return true;
        }
        if (cmd === "delete") {
          page.composerText = "";
          return true;
        }
        return true;
      },
    };
    const windowObj = {
      getSelection: () => ({ removeAllRanges() {}, addRange() {} }),
    };
    class FakeInputEvent { constructor(type, init = {}) { this.type = type; this.init = init; } }
    class FakeClipboardEvent { constructor(type, init = {}) { this.type = type; this.init = init; } }
    class FakeDataTransfer { constructor() { this.map = new Map(); } setData(k, v) { this.map.set(k, v); } }
    class FakeAbortController { constructor() { this.signal = { aborted: false }; } abort() { this.signal.aborted = true; } }

    return vm.createContext({
      args,
      document,
      window: windowObj,
      location: { origin: u.origin, pathname: u.pathname, href: page.locationUrl },
      localStorage: {
        getItem: (k) => (Object.prototype.hasOwnProperty.call(page.localStorageData, k) ? page.localStorageData[k] : null),
      },
      fetch: async (url) => {
        page.authFetchCount += 1;
        const spec = typeof page.resolveAuthPayload === "function"
          ? await page.resolveAuthPayload(String(url), page)
          : page.authPayloads[String(url)];
        if (!spec) return { ok: false, status: 404, json: async () => ({}) };
        return {
          ok: spec.ok !== false,
          status: spec.status ?? 200,
          json: async () => spec.body,
        };
      },
      crypto: webcrypto,
      AbortController: FakeAbortController,
      setTimeout,
      clearTimeout,
      InputEvent: FakeInputEvent,
      ClipboardEvent: FakeClipboardEvent,
      DataTransfer: FakeDataTransfer,
      Promise,
      RegExp,
      URL,
      Array,
      Object,
      String,
      Boolean,
      Number,
      JSON,
      TextEncoder,
      Uint8Array,
    });
  };

  const chrome = {
    runtime: {
      getManifest: () => ({}),
    },
    tabs: {
      async get(tabId) {
        const tab = tabMap.get(tabId);
        if (!tab) throw new Error(`missing tab ${tabId}`);
        return { ...tab };
      },
    },
    scripting: {
      async executeScript(details) {
        await Promise.resolve();
        if (typeof onBeforeExecute === "function") await onBeforeExecute(details, page, browserTabScopes);
        const fnSource = details.func.toString();
        const clonedArgs = details.args ? structuredClone(details.args) : [];
        const ctx = makePageVmContext(clonedArgs);
        const result = await vm.runInNewContext(`(${fnSource})(...args)`, ctx);
        return [{ result }];
      },
    },
    debugger: {
      async attach(target, version) {
        debuggerAttached = true;
        debuggerCalls.push({ op: "attach", target, version });
        if (typeof onDebuggerAttach === "function") await onDebuggerAttach(target, page, browserTabScopes);
      },
      async sendCommand(target, method, params) {
        debuggerCalls.push({ op: "sendCommand", target, method, params });
        if (method === "Input.dispatchKeyEvent" && params?.type === "keyDown") {
          sentDebuggerKeys.push(params);
        }
        if (typeof onDebuggerSendCommand === "function") {
          await onDebuggerSendCommand(target, method, params, page, browserTabScopes);
        }
      },
      async detach(target) {
        debuggerAttached = false;
        detachCalls += 1;
        debuggerCalls.push({ op: "detach", target });
      },
    },
  };

  const mainWorldScopeStart = backgroundSource.indexOf("function mainWorldActuationScopeError(");
  const mainWorldScopeEnd = backgroundSource.indexOf("// ---- WebChat registration ownership and document generation (end) ----", mainWorldScopeStart);
  assert.ok(mainWorldScopeStart >= 0 && mainWorldScopeEnd > mainWorldScopeStart);

  const insertFnIdx = backgroundSource.indexOf("function h2wMainWorldInsertText(text, selector, append)");
  const insertLineStart = backgroundSource.lastIndexOf("\n", insertFnIdx) + 1;
  const insertFnEnd = backgroundSource.indexOf("\nfunction h2wFillTargetProbe", insertFnIdx);
  assert.ok(insertFnIdx >= 0 && insertFnEnd > insertFnIdx);

  const trustedStart = backgroundSource.indexOf('  if (msg?.type === "h2w_type_trusted_mention") {');
  const trustedEnd = backgroundSource.indexOf('\n  if (msg?.type === "h2w_get_config") {', trustedStart);
  assert.ok(trustedStart >= 0 && trustedEnd > trustedStart);

  const sleep = async (ms) => {
    sleepCalls.push(ms);
    if (typeof onSleep === "function") await onSleep(ms, page, browserTabScopes);
  };

  const api = new Function("deps", `
    with (deps) {
      ${backgroundSource.slice(mainWorldScopeStart, mainWorldScopeEnd)}
      ${backgroundSource.slice(insertLineStart, insertFnEnd)}
      async function dispatch(msg, sender) {
        return await new Promise((resolve) => {
          const sendResponse = (resp) => resolve(resp);
          ${backgroundSource.slice(trustedStart, trustedEnd)}
          resolve({ ok: false, error: "unhandled" });
        });
      }
      return { dispatch };
    }
  `)({
    chrome,
    browserTabScopes,
    browserSessionTargets,
    tabRegistrationStates,
    experimentalSiteForRequest: () => null,
    captureExperimentalSiteToken: () => null,
    isExperimentalSiteTokenCurrent: () => true,
    configReady: Promise.resolve(),
    sleep,
  });

  return {
    dispatch: api.dispatch,
    page,
    browserTabScopes,
    focusCalls,
    execCommandCalls,
    sendClickCalls,
    sentDebuggerKeys,
    debuggerCalls,
    sleepCalls,
    isDebuggerAttached: () => debuggerAttached,
    getDetachCalls: () => detachCalls,
  };
}

test("user blocks MAIN-world insert and submit when account switches during executeScript | Given account A passed background scope check for ChatGPT, Claude, or Grok | When the page switches to account B before the MAIN-world script writes or clicks | Then zero DOM writes or Send clicks occur while Z.ai and DeepSeek still insert without account_ref", { timeout: 10000 }, async () => {
  const sha256Hex = (value) => createHash("sha256").update(String(value)).digest("hex");
  const claudeUuidA = "11111111-1111-4111-8111-111111111111";
  const claudeUuidB = "22222222-2222-4222-8222-222222222222";
  const grokUuidA = "33333333-3333-4333-8333-333333333333";
  const grokUuidB = "44444444-4444-4444-8444-444444444444";

  const isolatedCases = [
    {
      name: "chatgpt",
      site: "chatgpt",
      convKey: "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555",
      selector: "#prompt-textarea",
      acctA: "user-chatA1111111",
      initialAuth: {
        "/backend-api/me": { body: { id: "user-chatA1111111", email: "a@example.com" } },
        "/api/auth/session": { body: { user: { id: "user-chatA1111111", email: "a@example.com" } } },
      },
      switchedAuth: {
        "/backend-api/me": { body: { id: "user-chatB2222222", email: "b@example.com" } },
        "/api/auth/session": { body: { user: { id: "user-chatB2222222", email: "b@example.com" } } },
      },
    },
    {
      name: "claude-endpoint",
      site: "claude",
      convKey: "https://claude.ai/chat/11111111-2222-4333-8444-555555555555",
      selector: "div.ProseMirror[contenteditable=\"true\"]",
      acctA: `claude-account-sha256:${sha256Hex("claude-a@example.com")}`,
      initialAuth: {
        "/api/auth/current_account": { body: { account: { email_address: "claude-a@example.com" } } },
      },
      switchedAuth: {
        "/api/auth/current_account": { body: { account: { email_address: "claude-b@example.com" } } },
      },
    },
    {
      name: "claude-localstorage",
      site: "claude",
      convKey: "https://claude.ai/chat/11111111-2222-4333-8444-555555555555",
      selector: "div.ProseMirror[contenteditable=\"true\"]",
      acctA: `claude-account-sha256:${sha256Hex(claudeUuidA)}`,
      initialLocalStorage: {
        __qk_hint_account_uuid: claudeUuidA,
        "rq-cache-confirmed-account": claudeUuidA,
      },
      switchedLocalStorage: {
        __qk_hint_account_uuid: claudeUuidB,
        "rq-cache-confirmed-account": claudeUuidB,
      },
      initialAuth: {},
      switchedAuth: {},
    },
    {
      name: "grok",
      site: "grok",
      convKey: "https://grok.com/c/11111111-2222-4333-8444-555555555555",
      selector: "div[role=\"textbox\"][contenteditable=\"true\"]",
      acctA: `grok-account-sha256:${sha256Hex(grokUuidA)}`,
      initialAuth: {
        "/api/auth/session": { body: { session: { userId: grokUuidA, email: "grok-a@example.com" } } },
      },
      switchedAuth: {
        "/api/auth/session": { body: { session: { userId: grokUuidB, email: "grok-b@example.com" } } },
      },
    },
  ];

  for (const spec of isolatedCases) {
    // 1. Account switches during chrome.scripting.executeScript await -> zero DOM writes & zero clicks.
    const switched = mainWorldPageExecutionHarness({
      tabs: [{ id: 801, url: spec.convKey }],
      tabScopes: [[801, { provider: spec.site, accountRef: "bra_A", spaceRef: null, observationGeneration: 17 }]],
      tabRegStates: [[801, { activeAccountNativeIdentity: spec.acctA, identityStatus: "verified" }]],
      pageState: {
        locationUrl: spec.convKey,
        composerText: "existing text",
        authPayloads: spec.initialAuth,
        localStorageData: spec.initialLocalStorage,
      },
      onBeforeExecute: async (_details, page) => {
        page.authPayloads = spec.switchedAuth;
        if (spec.switchedLocalStorage) page.localStorageData = { ...spec.switchedLocalStorage };
      },
    });

    const insertResp = await switched.dispatch(
      {
        type: "h2w_insert_main",
        site: spec.site,
        convKey: spec.convKey,
        text: "secret prompt",
        selector: spec.selector,
        expectedSessionRef: "br_A",
        expectedAccountRef: "bra_A",
        expectedGeneration: 17,
      },
      { tab: { id: 801, url: spec.convKey } },
    );
    const submitResp = await switched.dispatch(
      {
        type: "h2w_submit_main",
        site: spec.site,
        convKey: spec.convKey,
        selector: spec.selector,
        expectedSessionRef: "br_A",
        expectedAccountRef: "bra_A",
        expectedGeneration: 17,
      },
      { tab: { id: 801, url: spec.convKey } },
    );
    assert.equal(insertResp.ok, false, `${spec.name} h2w_insert_main must fail when account switched during executeScript`);
    assert.equal(submitResp.ok, false, `${spec.name} h2w_submit_main must fail when account switched during executeScript`);
    assert.equal(switched.focusCalls.length, 0, `${spec.name} must not focus composer after account switch`);
    assert.equal(switched.execCommandCalls.length, 0, `${spec.name} must not execute DOM insertText after account switch`);
    assert.equal(switched.sendClickCalls.length, 0, `${spec.name} must not click Send after account switch`);

    // 2. Same account still inserts and submits normally.
    const sameAcct = mainWorldPageExecutionHarness({
      tabs: [{ id: 802, url: spec.convKey }],
      tabScopes: [[802, { provider: spec.site, accountRef: "bra_A", spaceRef: null, observationGeneration: 17 }]],
      tabRegStates: [[802, { activeAccountNativeIdentity: spec.acctA, identityStatus: "verified" }]],
      pageState: {
        locationUrl: spec.convKey,
        composerText: "",
        authPayloads: spec.initialAuth,
        localStorageData: spec.initialLocalStorage,
      },
    });
    const okInsert = await sameAcct.dispatch(
      {
        type: "h2w_insert_main",
        site: spec.site,
        convKey: spec.convKey,
        text: "same account prompt",
        selector: spec.selector,
        expectedSessionRef: "br_A",
        expectedAccountRef: "bra_A",
        expectedGeneration: 17,
      },
      { tab: { id: 802, url: spec.convKey } },
    );
    const okSubmit = await sameAcct.dispatch(
      {
        type: "h2w_submit_main",
        site: spec.site,
        convKey: spec.convKey,
        selector: spec.selector,
        expectedSessionRef: "br_A",
        expectedAccountRef: "bra_A",
        expectedGeneration: 17,
      },
      { tab: { id: 802, url: spec.convKey } },
    );
    assert.equal(okInsert.ok, true, `${spec.name} same-account insert must succeed`);
    assert.equal(okSubmit.ok, true, `${spec.name} same-account submit must succeed`);
  }

  // 3. Z.ai and DeepSeek remain free of account_ref requirement and do no auth fetches.
  for (const expSite of [
    { site: "zai", url: "https://chat.z.ai/c/123", selector: "div[role=\"textbox\"]" },
    { site: "deepseek", url: "https://chat.deepseek.com/a/chat/s/123", selector: "div.ds-scroll-area div[role=\"textbox\"]" },
  ]) {
    const exp = mainWorldPageExecutionHarness({
      tabs: [{ id: 803, url: expSite.url }],
      pageState: { locationUrl: expSite.url, composerText: "" },
    });
    const expResp = await exp.dispatch(
      {
        type: "h2w_insert_main",
        site: expSite.site,
        convKey: expSite.url,
        text: "experimental hello",
        selector: expSite.selector,
      },
      { tab: { id: 803, url: expSite.url } },
    );
    assert.equal(expResp.ok, true, `${expSite.site} insert must still succeed without account_ref`);
    assert.equal(exp.page.authFetchCount, 0, `${expSite.site} must not perform account auth fetch`);
  }
});

test("user blocks trusted mention keystrokes when account switches during debugger attach | Given account A passed background scope check for h2w_type_trusted_mention | When the tab switches to account B during chrome.debugger.attach or between keystrokes | Then zero keys hit B and the debugger detaches cleanly", { timeout: 10000 }, async () => {
  const convKey = "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555";
  const baseScopes = [[810, { provider: "chatgpt", accountRef: "bra_A", spaceRef: null, observationGeneration: 17 }]];
  const baseRegStates = [[810, { activeAccountNativeIdentity: "user-chatA1111111", identityStatus: "verified" }]];
  const chatGptAuthA = {
    "/backend-api/me": { body: { id: "user-chatA1111111", email: "a@example.com" } },
    "/api/auth/session": { body: { user: { id: "user-chatA1111111", email: "a@example.com" } } },
  };
  const chatGptAuthB = {
    "/backend-api/me": { body: { id: "user-chatB2222222", email: "b@example.com" } },
    "/api/auth/session": { body: { user: { id: "user-chatB2222222", email: "b@example.com" } } },
  };

  // 1. Background tab scope switches during chrome.debugger.attach -> zero keystrokes, detaches.
  const scopeDuringAttach = mainWorldPageExecutionHarness({
    tabs: [{ id: 810, url: convKey }],
    tabScopes: baseScopes,
    tabRegStates: baseRegStates,
    pageState: { locationUrl: convKey, authPayloads: chatGptAuthA },
    onDebuggerAttach: async (_target, _page, scopes) => {
      scopes.set(810, { provider: "chatgpt", accountRef: "bra_B", spaceRef: null, observationGeneration: 17 });
    },
  });
  const resp1 = await scopeDuringAttach.dispatch(
    {
      type: "h2w_type_trusted_mention",
      site: "chatgpt",
      convKey,
      keyword: "herdr",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 810, url: convKey } },
  );
  assert.equal(resp1.ok, false);
  assert.equal(scopeDuringAttach.sentDebuggerKeys.length, 0, "zero keystrokes after scope switches during attach");
  assert.equal(scopeDuringAttach.getDetachCalls(), 1, "debugger must detach on abort");
  assert.equal(scopeDuringAttach.isDebuggerAttached(), false);

  // 2. Live page auth switches to B during attach while background cache is still stale -> zero keystrokes, detaches.
  const pageDuringAttach = mainWorldPageExecutionHarness({
    tabs: [{ id: 810, url: convKey }],
    tabScopes: baseScopes,
    tabRegStates: baseRegStates,
    pageState: { locationUrl: convKey, authPayloads: chatGptAuthA },
    onDebuggerAttach: async (_target, page) => {
      page.authPayloads = chatGptAuthB;
    },
  });
  const resp2 = await pageDuringAttach.dispatch(
    {
      type: "h2w_type_trusted_mention",
      site: "chatgpt",
      convKey,
      keyword: "herdr",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 810, url: convKey } },
  );
  assert.equal(resp2.ok, false);
  assert.equal(pageDuringAttach.sentDebuggerKeys.length, 0, "zero keystrokes when live page switches to B during attach");
  assert.equal(pageDuringAttach.getDetachCalls(), 1);
  assert.equal(pageDuringAttach.isDebuggerAttached(), false);

  // 3. Switch during inter-key sleep stops remaining keystrokes immediately and detaches.
  const midTypingSwitch = mainWorldPageExecutionHarness({
    tabs: [{ id: 810, url: convKey }],
    tabScopes: baseScopes,
    tabRegStates: baseRegStates,
    pageState: { locationUrl: convKey, authPayloads: chatGptAuthA },
    onSleep: async (_ms, _page, scopes) => {
      scopes.set(810, { provider: "chatgpt", accountRef: "bra_B", spaceRef: null, observationGeneration: 17 });
    },
  });
  const resp3 = await midTypingSwitch.dispatch(
    {
      type: "h2w_type_trusted_mention",
      site: "chatgpt",
      convKey,
      keyword: "herdr",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 810, url: convKey } },
  );
  assert.equal(resp3.ok, false);
  assert.equal(midTypingSwitch.sentDebuggerKeys.length, 1, "must abort before remaining chars once switched");
  assert.equal(midTypingSwitch.getDetachCalls(), 1);

  // 4. Same-account mention typing dispatches all 6 chars and detaches cleanly.
  const sameAccount = mainWorldPageExecutionHarness({
    tabs: [{ id: 810, url: convKey }],
    tabScopes: baseScopes,
    tabRegStates: baseRegStates,
    pageState: { locationUrl: convKey, authPayloads: chatGptAuthA },
  });
  const resp4 = await sameAccount.dispatch(
    {
      type: "h2w_type_trusted_mention",
      site: "chatgpt",
      convKey,
      keyword: "herdr",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 810, url: convKey } },
  );
  assert.equal(resp4.ok, true);
  assert.equal(sameAccount.sentDebuggerKeys.length, 6);
  assert.equal(sameAccount.getDetachCalls(), 1);
});

test("user blocks permission card click when account switches during wait | Given a ChatGPT permission watcher waiting for an Allow card under account A | When the account switches to B before the click or after a first click already occurred | Then zero clicks run on B and no second click happens after a post-click switch", { timeout: 10000 }, async () => {
  const baseSource = readFileSync(path.join(__dirname, "..", "extension", "content", "base.js"), "utf8");
  const basePermStart = baseSource.indexOf("const H2W_PERMISSION_DIALOG_RE");
  const basePermEnd = baseSource.indexOf("\nwindow.__H2W_ADAPTER__ =", basePermStart);
  assert.ok(basePermStart >= 0 && basePermEnd > basePermStart);

  const guardHelperStart = wakeSource.indexOf("  function activeActuationGuard()");
  const guardHelperEnd = wakeSource.indexOf("\n  async function insertMainWorld", guardHelperStart);
  assert.ok(guardHelperStart >= 0 && guardHelperEnd > guardHelperStart);

  const permStart = wakeSource.indexOf("  const PERM = window.__H2W_PERMISSION__;");
  const permEnd = wakeSource.indexOf("\n  // ---- Perform one wake-up ----", permStart);
  assert.ok(permStart >= 0 && permEnd > permStart);

  function buildPermissionHarness({
    initialAccount = "user-A",
    initialGuard = null,
    initialMounted = true,
  } = {}) {
    const state = {
      liveAccount: initialAccount,
      registeredAccount: initialAccount,
      currentConvKey: "https://chatgpt.com/c/perm-conv",
      authReads: 0,
      resolveObservation: null,
      mounted: initialMounted,
    };

    const makeElement = (tag, attrs = {}, children = [], text = "") => {
      const el = {
        nodeType: 1,
        tagName: tag.toUpperCase(),
        isConnected: true,
        disabled: false,
        hidden: false,
        className: attrs.class || "",
        childNodes: [],
        parentElement: null,
        ownerDocument: null,
        clickCount: 0,
        attrs: { ...attrs },
        getAttribute: (k) => (Object.prototype.hasOwnProperty.call(el.attrs, k) ? el.attrs[k] : null),
        hasAttribute: (k) => Object.prototype.hasOwnProperty.call(el.attrs, k),
        matches: (sel) => {
          const s = String(sel || "");
          if (tag === "button" && s.includes("button")) return true;
          return false;
        },
        querySelectorAll: (sel) => {
          const out = [];
          const wantBtn = String(sel || "").includes("button");
          const walk = (n) => {
            for (const c of n.childNodes || []) {
              if (c.nodeType === 1) {
                if (wantBtn && c.tagName === "BUTTON") out.push(c);
                walk(c);
              }
            }
          };
          walk(el);
          return out;
        },
        click: () => {
          el.clickCount += 1;
          if (typeof state.onAllowClick === "function" && tag === "button") state.onAllowClick(el, state);
        },
      };
      if (text) {
        el.childNodes.push({ nodeType: 3, data: text });
        el.innerText = text;
        el.textContent = text;
      }
      for (const ch of children) {
        ch.parentElement = el;
        el.childNodes.push(ch);
      }
      return el;
    };

    const allowBtn = makeElement("button", {}, [], "Allow");
    const denyBtn = makeElement("button", {}, [], "Deny");
    const cardText = { nodeType: 3, data: "Herdr asks permission to run tool action" };
    const actionArea = makeElement("div", { "data-testid": "tool-action-buttons" }, [allowBtn, denyBtn]);
    const dialog = makeElement("div", { role: "dialog" }, [cardText, actionArea]);
    const body = makeElement("body", {}, []);
    const docEl = makeElement("html", {}, [body]);
    const document = {
      hidden: false,
      body,
      documentElement: docEl,
      querySelectorAll: (sel) => (state.mounted ? body.querySelectorAll(sel) : []),
    };
    const setOwner = (n) => {
      n.ownerDocument = document;
      for (const c of n.childNodes || []) {
        if (c.nodeType === 1) setOwner(c);
      }
    };
    body.childNodes.push(dialog);
    dialog.parentElement = body;
    setOwner(docEl);

    const MutationObserver = class {
      constructor(cb) { this.cb = cb; }
      observe() {}
      disconnect() {}
    };

    const windowObj = {};
    const globalShim = { __H2W_ACTIVE_ACTUATION_GUARD__: initialGuard };

    const api = new Function("window", "document", "MutationObserver", "globalThis", "state", "allowBtn", "actionArea", "makeElement", `
      const location = { hostname: "chatgpt.com" };
      const BROWSER_PERFORMANCE = null;
      const runtimeAlive = () => true;
      const isExperimentalSiteActive = () => true;
      const resetRegistrationOnAccountSwitch = (nextId) => {
        if (state.registeredAccount && nextId !== state.registeredAccount) state.registeredAccount = null;
      };
      let registeredAccountNativeIdentity = state.registeredAccount;
      const ADAPTER = {
        name: "chatgpt",
        getConversationKey: () => state.currentConvKey,
        getAccountObservation: async () => {
          state.authReads += 1;
          if (typeof state.resolveObservation === "function") {
            return await state.resolveObservation(state);
          }
          return { nativeIdentity: state.liveAccount, email: null };
        },
        getAccountNativeIdentity: async () => (await ADAPTER.getAccountObservation()).nativeIdentity,
      };
      const uiPressure = { recordMutation() {} };
      ${baseSource.slice(basePermStart, basePermEnd)}
      ${wakeSource.slice(guardHelperStart, guardHelperEnd)}
      ${wakeSource.slice(permStart, permEnd)}
      return {
        permissionTryClick,
        startPermissionWatch,
        permissionStop,
        syncAutomationPermissionWatch,
        allowBtn,
        getLastPermClickAt: () => lastPermClickAt,
        addSecondAllowButton: () => {
          const secondAllow = makeElement("button", {}, [], "Allow");
          secondAllow.parentElement = actionArea;
          secondAllow.ownerDocument = document;
          actionArea.childNodes.push(secondAllow);
          return secondAllow;
        },
      };
    `)(windowObj, document, MutationObserver, globalShim, state, allowBtn, actionArea, makeElement);

    return { api, state, globalShim };
  }

  // 1. No Allow card present -> zero identity reads (preserves R1-4 / avoids DOM mutation polling spam).
  const idle = buildPermissionHarness({ initialMounted: false });
  idle.api.syncAutomationPermissionWatch();
  await Promise.resolve();
  await Promise.resolve();
  assert.equal(idle.state.authReads, 0, "must not probe account identity when no Allow card is mounted");

  // 2. Active actuation guard detects account switch to B while verifying before click -> zero clicks.
  let guardSwitchVerify = 0;
  const guarded = buildPermissionHarness({
    initialAccount: "user-A",
    initialGuard: {
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
      attempted: false,
      identityInvalidated: false,
      noteAttempted() { this.attempted = true; },
      async verify() {
        guardSwitchVerify += 1;
        this.identityInvalidated = true;
        this.failureKind = "mismatch";
        this.failureReason = "browser_dispatch_account_mismatch";
        return { ok: false, kind: "mismatch", reason: "browser_dispatch_account_mismatch" };
      },
    },
  });
  guarded.api.startPermissionWatch(Number.POSITIVE_INFINITY);
  for (let i = 0; i < 8; i += 1) await Promise.resolve();
  assert.ok(guardSwitchVerify >= 1, "active guard verify must run before permission click");
  assert.equal(guarded.api.allowBtn.clickCount, 0, "account switch before permission click must click 0 times");

  // 3. Persistent observer (no active actuationGuard) catches account B via live read during wait -> zero clicks.
  const persistent = buildPermissionHarness({
    initialAccount: "user-A",
    initialGuard: null,
  });
  persistent.state.resolveObservation = async (s) => {
    await Promise.resolve();
    s.liveAccount = "user-B";
    return { nativeIdentity: "user-B", email: null };
  };
  persistent.api.syncAutomationPermissionWatch();
  for (let i = 0; i < 8; i += 1) await Promise.resolve();
  assert.equal(persistent.api.allowBtn.clickCount, 0, "persistent observer must not click after account switched to B");

  // 4. Same-account first click marks attempted, then post-click switch to B prevents a second card click.
  let activeGuardSame = {
    expectedSessionRef: "br_A",
    expectedAccountRef: "bra_A",
    expectedGeneration: 17,
    attempted: false,
    identityInvalidated: false,
    noteAttempted() { this.attempted = true; },
    async verify() {
      if (same.state.liveAccount !== "user-A") {
        this.identityInvalidated = true;
        this.failureKind = "mismatch";
        this.failureReason = "browser_dispatch_account_mismatch";
        return { ok: false, kind: "mismatch", reason: "browser_dispatch_account_mismatch" };
      }
      return { ok: true, nativeIdentity: "user-A" };
    },
  };
  const same = buildPermissionHarness({
    initialAccount: "user-A",
    initialGuard: activeGuardSame,
  });
  same.api.startPermissionWatch(Number.POSITIVE_INFINITY);
  for (let i = 0; i < 8; i += 1) await Promise.resolve();
  assert.equal(same.api.allowBtn.clickCount, 1, "same-account Allow card must still click once");
  assert.equal(activeGuardSame.attempted, true, "permission click must mark actuationGuard.attempted");
  same.state.liveAccount = "user-B";
  const secondAllow = same.api.addSecondAllowButton();
  same.api.permissionTryClick();
  for (let i = 0; i < 8; i += 1) await Promise.resolve();
  assert.equal(secondAllow.clickCount, 0, "second permission card after account switch must not be clicked");
  assert.equal(same.api.allowBtn.clickCount, 1);
});

function archiveRevalidationHarness(overrides = {}) {
  const state = {
    now: 1_000_000,
    currentConvKey: "https://chatgpt.com/c/arch-conv",
    registeredConvKey: "https://chatgpt.com/c/arch-conv",
    registeredSessionRef: "br_" + "a".repeat(64),
    registeredGeneration: 17,
    registeredAccountNativeIdentity: "acct-A",
    liveAccountNativeIdentity: "acct-A",
    headerClicks: 0,
    archiveClicks: 0,
    patchCalls: 0,
    menuReadyAfterPolls: 2,
    pollCount: 0,
    preflightReadbacks: 0,
    postClickReadbacks: 0,
    onPreflightRead: null,
    onMenuPollWait: null,
    onPostClickRead: null,
    accessToken: null,
    ...overrides,
  };
  const storage = new Map();
  const menuHelpersStart = wakeSource.indexOf("  function visibleChatGptArchiveMenuItem()");
  const menuHelpersEnd = wakeSource.indexOf("\n  // ---- Deferred self-archive ----", menuHelpersStart);
  assert.ok(menuHelpersStart >= 0 && menuHelpersEnd > menuHelpersStart);

  const archiveStart = wakeSource.indexOf("  const PENDING_SELF_ARCHIVE_STORAGE_KEY");
  const actuationCmdStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const commandEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", actuationCmdStart);
  assert.ok(archiveStart >= 0 && actuationCmdStart > archiveStart && commandEnd > actuationCmdStart);

  const evidenceStart = wakeSource.indexOf("  function browserActuationEvidence(");
  const evidenceEnd = wakeSource.indexOf("  function providerMessageSnapshot(", evidenceStart);
  const acceptanceStart = wakeSource.indexOf("  // The exact Unicode White_Space set Rust");
  const acceptanceEnd = wakeSource.indexOf("\n  function providerCanonicalConversationObserved()", acceptanceStart);
  const guardStart = wakeSource.indexOf("  function activeActuationGuard()");
  const guardEnd = wakeSource.indexOf("\n  async function insertMainWorld", guardStart);
  const wakeSubmitStart = wakeSource.indexOf("  function captureSubmitAckBaseline(");
  const wakeSubmitEnd = wakeSource.indexOf("  // ---- Delivery confirmation on SpeaksJSON sites ----", wakeSubmitStart);
  assert.ok(evidenceStart >= 0 && evidenceEnd > evidenceStart);
  assert.ok(acceptanceStart >= 0 && acceptanceEnd > acceptanceStart);
  assert.ok(guardStart >= 0 && guardEnd > guardStart);
  assert.ok(wakeSubmitStart >= 0 && wakeSubmitEnd > wakeSubmitStart);

  const sessionStorage = {
    getItem: (k) => (storage.has(k) ? storage.get(k) : null),
    setItem: (k, v) => { storage.set(k, String(v)); },
    removeItem: (k) => { storage.delete(k); },
  };
  const dateShim = { now: () => state.now };
  state.crypto = webcrypto;

  const api = new Function("ctx", "sessionStorage", "Date", `
    const crypto = ctx.crypto;
    const wait = async (ms = 0) => {
      ctx.now += Math.max(1, ms || 1);
      if (typeof ctx.onMenuPollWait === "function") await ctx.onMenuPollWait(ms, ctx);
    };
    const runtimeAlive = () => true;
    const currentExperimentalSiteEpoch = () => 1;
    const isExperimentalSiteEpochCurrent = () => true;
    const isWakeSiteRequestCurrent = () => true;
    const normText = (v) => String(v || "").replace(/\\s+/g, " ").trim();
    const ADAPTER = {
      name: "chatgpt",
      capabilities: {
        browserActuation: true,
        sessionArchive: true,
        sessionArchiveStatus: true,
      },
      policy: { submitAckTimeoutMs: 4000 },
      elementVisible: () => true,
      getConversationKey: () => ctx.currentConvKey,
      getCanonicalConversationUrl: () => ctx.currentConvKey,
      getAccountObservation: async () => ({
        nativeIdentity: typeof ctx.getLiveAccount === "function" ? ctx.getLiveAccount(ctx) : ctx.liveAccountNativeIdentity,
        email: null,
      }),
      getAccountNativeIdentity: async () => (typeof ctx.getLiveAccount === "function" ? ctx.getLiveAccount(ctx) : ctx.liveAccountNativeIdentity),
      getStopButtonCandidates: () => [],
      getInputEl: () => null,
      inputHasContent: () => false,
    };
    const chatGptConversationId = () => {
      const m = String(ADAPTER.getConversationKey() || "").match(/\\/c\\/([^/?#]+)/);
      return m ? m[1] : null;
    };
    const stopButtons = () => [];
    const assistantStreaming = () => false;
    const assistantToolsInProgress = () => false;
    const composerBusyReason = () => null;
    const performWake = async () => ({ ok: false });
    const chatGptCurrentConversationAnchor = () => null;
    const headerButton = {
      getAttribute: (k) => (k === "aria-label" ? "More" : null),
      textContent: "More",
      dispatchEvent: () => {},
      click: () => { ctx.headerClicks += 1; },
    };
    const archiveMenuItem = {
      innerText: "Archive",
      textContent: "Archive",
      click: () => { ctx.archiveClicks += 1; },
    };
    const document = {
      hidden: false,
      querySelectorAll: (sel) => {
        if (String(sel).includes("aria-haspopup")) return [headerButton];
        if (String(sel) === '[role="menuitem"]') {
          ctx.pollCount += 1;
          return ctx.headerClicks > 0 && ctx.pollCount >= ctx.menuReadyAfterPolls ? [archiveMenuItem] : [];
        }
        return [];
      },
    };
    const PointerEvent = class {};
    const MouseEvent = class {};
    const fetch = async (url, opts) => {
      if (opts?.method === "PATCH") {
        ctx.patchCalls += 1;
        return { ok: true, status: 200, json: async () => ({ is_archived: true }) };
      }
      return { ok: false, status: 404, json: async () => ({}) };
    };
    const fetchChatGptConversation = async () => {
      if (ctx.archiveClicks === 0 && ctx.patchCalls === 0) {
        ctx.preflightReadbacks += 1;
        if (typeof ctx.onPreflightRead === "function") await ctx.onPreflightRead(ctx);
        return { ok: true, status: 200, body: { is_archived: false } };
      }
      ctx.postClickReadbacks += 1;
      if (typeof ctx.onPostClickRead === "function") return await ctx.onPostClickRead(ctx);
      return { ok: true, status: 200, body: { is_archived: true } };
    };
    const fetchChatGptConversationDetail = async () => ({ ok: false });
    const fetchChatGptArchivedConversationList = async () => ({ ok: false });
    const readChatGptAccessToken = async () => ctx.accessToken;
    const isTurnInProgress = () => false;
    const isComposerGenerating = () => false;
    const acceptedDispatchAssignments = new Map();
    const providerCanonicalConversationObserved = () => true;
    const composerNorm = () => "";
    const composerHasSameWake = () => false;
    const isExtensionStaleComposer = () => false;
    const normalizeHerdrMentionAlias = (v) => String(v || "").toLowerCase();
    const currentHerdrRequiredApps = () => [];
    const registerCurrentConversation = async () => {
      if (ctx.liveAccountNativeIdentity === ctx.registeredAccountNativeIdentity) {
        registeredBrowserSessionRef = ctx.registeredSessionRef;
        registeredBrowserGeneration = ctx.registeredGeneration;
        registeredConvKey = ctx.registeredConvKey;
        registeredAccountNativeIdentity = ctx.registeredAccountNativeIdentity;
        return { sessionRef: registeredBrowserSessionRef, generation: registeredBrowserGeneration };
      }
      return null;
    };
    const resetRegistrationOnAccountSwitch = (nextId) => {
      if (registeredAccountNativeIdentity && nextId !== registeredAccountNativeIdentity) {
        registeredBrowserSessionRef = null;
        registeredBrowserGeneration = null;
        registeredConvKey = null;
        registeredAccountNativeIdentity = null;
      }
    };
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    const ensureTextAfterComposerAppSelection = async () => true;
    const ensureCommitted = async () => true;
    const clearComposer = async () => {};
    const clearAutomationDraft = async () => "cleared";
    const waitForComposerIdle = async () => true;
    const latestTurnForRole = () => null;
    const observeBrowserResultSettlement = async () => true;
    const fetchChatGptConversationSnapshot = async () => ({ ok: false });
    const providerMessageSnapshot = () => null;
    const projectChatGptConversationTitle = async () => ({ status: "applied" });
    const chatGptDisplayTitle = () => "";
    let registeredBrowserSessionRef = ctx.registeredSessionRef;
    let registeredBrowserGeneration = ctx.registeredGeneration;
    let registeredConvKey = ctx.registeredConvKey;
    let registeredAccountNativeIdentity = ctx.registeredAccountNativeIdentity;
    ${wakeSource.slice(guardStart, guardEnd)}
    ${wakeSource.slice(evidenceStart, evidenceEnd)}
    ${wakeSource.slice(acceptanceStart, acceptanceEnd)}
    ${wakeSource.slice(menuHelpersStart, menuHelpersEnd)}
    ${wakeSource.slice(archiveStart, actuationCmdStart)}
    ${wakeSource.slice(actuationCmdStart, commandEnd)}
    return { performBrowserActuationCommand };
  `)(state, sessionStorage, dateShim);

  return { performBrowserActuationCommand: api.performBrowserActuationCommand, ctx: state };
}

test("user blocks archive click on pre-click account switch and keeps post-click switch uncertain | Given ChatGPT archive actuation waiting for the archive menu or post-click readback | When the account switches to B during the menu wait versus after the archive click | Then pre-click switch performs zero archive clicks or PATCH writes and post-click switch stays uncertain without clicking again", { timeout: 10000 }, async () => {
  const sessionA = "br_" + "a".repeat(64);

  // 1. Account switches during openChatGptArchiveMenu wait -> zero archive clicks, zero PATCH, resource_available: false.
  const midMenu = archiveRevalidationHarness({
    menuReadyAfterPolls: 3,
    onMenuPollWait: (_ms, s) => {
      s.liveAccountNativeIdentity = "acct-B";
    },
  });
  const midMenuRes = await midMenu.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/arch-conv",
    params: { session_ref: sessionA, idempotency_key: "arch-mid-menu-1" },
  });
  assert.equal(midMenu.ctx.archiveClicks, 0, "must not click archive menu item after account switched during wait");
  assert.equal(midMenu.ctx.patchCalls, 0, "must not PATCH archive after account switched during menu wait");
  assert.equal(midMenuRes.command_accepted, false);
  assert.equal(midMenuRes.resource_available, false);
  assert.match(String(midMenuRes.result?.error || ""), /account_mismatch/);

  // 2. Account switches before headerMore click (during preflight fetchChatGptConversation) -> zero menu or archive clicks.
  const preMenu = archiveRevalidationHarness({
    onPreflightRead: (s) => {
      s.liveAccountNativeIdentity = "acct-B";
    },
  });
  const preMenuRes = await preMenu.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/arch-conv",
    params: { session_ref: sessionA, idempotency_key: "arch-pre-menu-1" },
  });
  assert.equal(preMenu.ctx.headerClicks, 0, "must not open More menu after preflight detects account switch");
  assert.equal(preMenu.ctx.archiveClicks, 0);
  assert.equal(preMenu.ctx.patchCalls, 0);
  assert.equal(preMenuRes.command_accepted, false);
  assert.equal(preMenuRes.resource_available, false);

  // 3. Account switches AFTER archive click (during post-click readback) -> stay uncertain, never accept B's is_archived, never click twice.
  const postClick = archiveRevalidationHarness({
    menuReadyAfterPolls: 1,
    onPostClickRead: (s) => {
      s.liveAccountNativeIdentity = "acct-B";
      return { ok: true, status: 200, body: { is_archived: true } };
    },
  });
  const postClickRes = await postClick.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/arch-conv",
    params: { session_ref: sessionA, idempotency_key: "arch-post-click-1" },
  });
  assert.equal(postClick.ctx.archiveClicks, 1, "archive was clicked once before switch");
  assert.equal(postClickRes.command_accepted, true);
  assert.equal(postClickRes.resource_available, true);
  assert.equal(postClickRes.rejected, false);
  assert.equal(postClickRes.lifecycle_observed, false, "must never accept post-click readback after account switched to B");
  assert.match(String(postClickRes.result?.error || ""), /account_mismatch/);

  // Re-entering with the same key under account A after resetting identity still never clicks twice.
  postClick.ctx.liveAccountNativeIdentity = "acct-A";
  const retryRes = await postClick.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/arch-conv",
    params: { session_ref: sessionA, idempotency_key: "arch-post-click-1" },
  });
  assert.equal(postClick.ctx.archiveClicks, 1, "must never click archive a second time for an already-clicked key");
  assert.equal(retryRes.command_accepted, true);

  // 4. Same-account archive succeeds normally.
  const sameAcct = archiveRevalidationHarness({ menuReadyAfterPolls: 1 });
  const sameRes = await sameAcct.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_session.archive",
    expected_generation: 17,
    expectedConvKey: "https://chatgpt.com/c/arch-conv",
    params: { session_ref: sessionA, idempotency_key: "arch-same-1" },
  });
  assert.equal(sameAcct.ctx.archiveClicks, 1);
  assert.equal(sameRes.command_accepted, true);
  assert.equal(sameRes.resource_available, true);
  assert.equal(sameRes.lifecycle_observed, true);
});

test("user fails closed on MAIN-world insert and submit when ChatGPT session read fails after me returns A | Given /backend-api/me returns account A and /api/auth/session fails with 401 or /backend-api/me fails with 500 | When h2w_insert_main or h2w_submit_main runs | Then both return account-identity-unavailable with zero DOM writes or Send clicks", { timeout: 10000 }, async () => {
  const convKey = "https://chatgpt.com";
  const cases = [
    {
      name: "me-A-then-session-401",
      authPayloads: {
        "/backend-api/me": { ok: true, status: 200, body: { id: "user-chatA1111111", email: "a@example.com" } },
        "/api/auth/session": { ok: false, status: 401, body: { detail: "unauthorized" } },
      },
    },
    {
      name: "me-500-then-session-A",
      authPayloads: {
        "/backend-api/me": { ok: false, status: 500, body: {} },
        "/api/auth/session": { ok: true, status: 200, body: { user: { id: "user-chatA1111111", email: "a@example.com" } } },
      },
    },
  ];

  for (const spec of cases) {
    const h = mainWorldPageExecutionHarness({
      tabs: [{ id: 830, url: convKey }],
      tabScopes: [[830, { provider: "chatgpt", accountRef: "bra_A", spaceRef: null, observationGeneration: 17 }]],
      tabRegStates: [[830, { activeAccountNativeIdentity: "user-chatA1111111", identityStatus: "verified" }]],
      pageState: {
        locationUrl: convKey,
        composerText: "existing",
        authPayloads: spec.authPayloads,
      },
    });

    const insertResp = await h.dispatch(
      {
        type: "h2w_insert_main",
        site: "chatgpt",
        convKey,
        text: "secret prompt",
        selector: "#prompt-textarea",
        expectedSessionRef: "br_A",
        expectedAccountRef: "bra_A",
        expectedGeneration: 17,
      },
      { tab: { id: 830, url: convKey } },
    );
    const submitResp = await h.dispatch(
      {
        type: "h2w_submit_main",
        site: "chatgpt",
        convKey,
        selector: "#prompt-textarea",
        expectedSessionRef: "br_A",
        expectedAccountRef: "bra_A",
        expectedGeneration: 17,
      },
      { tab: { id: 830, url: convKey } },
    );

    assert.equal(insertResp.ok, false, `${spec.name} h2w_insert_main must fail closed when one endpoint fails`);
    assert.equal(insertResp.error, "account-identity-unavailable", `${spec.name} insert must report account-identity-unavailable`);
    assert.equal(submitResp.ok, false, `${spec.name} h2w_submit_main must fail closed when one endpoint fails`);
    assert.equal(submitResp.error, "account-identity-unavailable", `${spec.name} submit must report account-identity-unavailable`);
    assert.equal(h.focusCalls.length, 0);
    assert.equal(h.execCommandCalls.length, 0);
    assert.equal(h.sendClickCalls.length, 0);
  }
});

test("user blocks further trusted mention keys when live page switches between keys | Given background scope cache still shows account A during h2w_type_trusted_mention | When the live page switches to account B between two typed characters or before Backspace | Then no further key is dispatched and the debugger detaches", { timeout: 10000 }, async () => {
  const convKey = "https://chatgpt.com/c/11111111-2222-4333-8444-555555555555";
  const chatGptAuthA = {
    "/backend-api/me": { body: { id: "user-chatA1111111", email: "a@example.com" } },
    "/api/auth/session": { body: { user: { id: "user-chatA1111111", email: "a@example.com" } } },
  };
  const chatGptAuthB = {
    "/backend-api/me": { body: { id: "user-chatB2222222", email: "b@example.com" } },
    "/api/auth/session": { body: { user: { id: "user-chatB2222222", email: "b@example.com" } } },
  };

  // 1. Switch on live page between `@` and `h` while background browserTabScopes stays stale on A.
  const betweenChars = mainWorldPageExecutionHarness({
    tabs: [{ id: 840, url: convKey }],
    tabScopes: [[840, { provider: "chatgpt", accountRef: "bra_A", spaceRef: null, observationGeneration: 17 }]],
    tabRegStates: [[840, { activeAccountNativeIdentity: "user-chatA1111111", identityStatus: "verified" }]],
    pageState: { locationUrl: convKey, authPayloads: chatGptAuthA },
    onSleep: async (_ms, page) => {
      page.authPayloads = chatGptAuthB;
    },
  });
  const charResp = await betweenChars.dispatch(
    {
      type: "h2w_type_trusted_mention",
      site: "chatgpt",
      convKey,
      keyword: "herdr",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 840, url: convKey } },
  );
  assert.equal(charResp.ok, false, "must abort when live page switches between trusted keys");
  assert.equal(betweenChars.sentDebuggerKeys.length, 1, "must not send second character after live switch");
  assert.equal(betweenChars.getDetachCalls(), 1);
  assert.equal(betweenChars.isDebuggerAttached(), false);

  // 2. Switch on live page after selectAll and before Backspace in clear mode while browserTabScopes stays stale on A.
  const beforeBackspace = mainWorldPageExecutionHarness({
    tabs: [{ id: 841, url: convKey }],
    tabScopes: [[841, { provider: "chatgpt", accountRef: "bra_A", spaceRef: null, observationGeneration: 17 }]],
    tabRegStates: [[841, { activeAccountNativeIdentity: "user-chatA1111111", identityStatus: "verified" }]],
    pageState: { locationUrl: convKey, authPayloads: chatGptAuthA },
    onDebuggerSendCommand: async (_target, _method, params, page) => {
      if (params?.key === "a" && params?.type === "keyUp") {
        page.authPayloads = chatGptAuthB;
      }
    },
  });
  const clearResp = await beforeBackspace.dispatch(
    {
      type: "h2w_type_trusted_mention",
      site: "chatgpt",
      convKey,
      keyword: "herdr",
      mode: "clear",
      expectedSessionRef: "br_A",
      expectedAccountRef: "bra_A",
      expectedGeneration: 17,
    },
    { tab: { id: 841, url: convKey } },
  );
  const backspaceCalls = beforeBackspace.debuggerCalls.filter(
    (c) => c.op === "sendCommand" && c.params?.key === "Backspace",
  );
  assert.equal(clearResp.ok, false, "must abort before Backspace when live page switched after selectAll");
  assert.equal(backspaceCalls.length, 0, "must never dispatch Backspace into switched account B");
  assert.equal(beforeBackspace.getDetachCalls(), 1);
  assert.equal(beforeBackspace.isDebuggerAttached(), false);
});
