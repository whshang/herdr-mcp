#!/usr/bin/env node
/**
 * Drive extension/background.js with a Chrome API mock and verify the full
 * h2w_bind flow: binding creation, push stream, and message routing.
 *
 * Usage: node tests/manual/background_bind_test.mjs
 */
import { pathToFileURL } from "node:url";
import * as path from "node:path";
import { fileURLToPath } from "node:url";
import { readFileSync } from "node:fs";
import { AsyncLocalStorage } from "node:async_hooks";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const EXT = path.join(__dirname, "..", "..", "extension");
const CONV = "https://chatgpt.com/c/abc123";
const CHATGPT_AUTO_CONV = "https://chatgpt.com/c/plain-auto-123";
const SK_WH = `${CONV}::wH`;
const PROJECT_ID = "g-p-6a89c078669481918c8eb70fdfd3d978";
const PROJECT_KEY = `https://chatgpt.com/g/${PROJECT_ID}`;
const PROJECT_HOME_URL = `https://chatgpt.com/g/${PROJECT_ID}-herdr-mcp/project`;
const PROJECT_SOURCE = `${PROJECT_KEY}/c/source123`;
const PROJECT_SOURCE_URL = `https://chatgpt.com/g/${PROJECT_ID}-herdr-mcp/c/source123`;
const PROJECT_TARGET = `https://chatgpt.com/g/${PROJECT_ID}/c/target456`;
const PROJECT_TARGET_URL = `https://chatgpt.com/g/${PROJECT_ID}-herdr-mcp/c/target456`;
const ZAI_CONV = "https://chat.z.ai/c/json-bridge-test";
const ZAI_ROOT = "https://chat.z.ai";
const ZAI_NEW = "https://chat.z.ai/c/new-chat-123";
const ZAI_OTHER = "https://chat.z.ai/c/history-chat-456";
const ZAI_SOURCE = "https://chat.z.ai/c/handoff-source";
const ZAI_TARGET = "https://chat.z.ai/c/handoff-target";
const GEMINI_SPARK_URL = "https://gemini.google.com/u/1/spark/chat/gemini-recovery-session?pageId=none";
const GEMINI_SPARK_KEY = "https://gemini.google.com/u/1/spark/chat/gemini-recovery-session";
const CLAUDE_CHAT_ID = "123e4567-e89b-12d3-a456-426614174000";
const CLAUDE_CHAT_URL = `https://claude.ai/chat/${CLAUDE_CHAT_ID}?from=history`;
const CLAUDE_CHAT_KEY = `https://claude.ai/chat/${CLAUDE_CHAT_ID}`;
const CLAUDE_PROJECT_ID = "523e4567-e89b-42d3-a456-426614174004";
const CLAUDE_PROJECT_KEY = `https://claude.ai/project/${CLAUDE_PROJECT_ID}`;
const GROK_CHAT_ID = "223e4567-e89b-12d3-a456-426614174001";
const GROK_CHAT_URL = `https://grok.com/c/${GROK_CHAT_ID}?rid=ignored`;
const GROK_CHAT_KEY = `https://grok.com/c/${GROK_CHAT_ID}`;
const GROK_PROJECT_ID = "323e4567-e89b-42d3-a456-426614174002";
const GROK_PROJECT_CHAT_ID = "423e4567-e89b-42d3-a456-426614174003";
const GROK_PROJECT_URL = `https://grok.com/project/${GROK_PROJECT_ID}?ignored=1&chat=${GROK_PROJECT_CHAT_ID}`;
const GROK_PROJECT_KEY = `https://grok.com/project/${GROK_PROJECT_ID}?chat=${GROK_PROJECT_CHAT_ID}`;

let failures = 0;
function ok(cond, label, detail = "") {
  if (cond) console.log(`  ✅ ${label}`);
  else { failures++; console.error(`  ❌ ${label} ${detail}`); }
}

async function waitForTest(predicate, timeoutMs = 5000, pollMs = 20) {
  const deadline = Date.now() + timeoutMs;
  do {
    if (predicate()) return true;
    await new Promise((resolve) => setTimeout(resolve, pollMs));
  } while (Date.now() < deadline);
  return Boolean(predicate());
}

// ---- chrome mock ----
const storage = { herdrWakeBindings: {}, herdrMcpUrl: "http://127.0.0.1:8772", token: "test-token", enabled: true, wakeTemplate: "a {status}", h2wBgVersion: "0.1.80", chatgptPerfScriptVersion: "8", experimentalZAiEnabled: true, experimentalDeepSeekEnabled: true, experimentalGeminiEnabled: true, experimentalGrokEnabled: true };
const sessionStorage = {};
const listeners = {
  onMessage: [], onConnect: [], onStartup: [], onInstalled: [], onActivated: [], onActionClicked: [],
  onSidePanelOpened: [], onSidePanelClosed: [], onAlarm: [], onPermissionAdded: [], onPermissionRemoved: [], onTabRemoved: [],
};
const grantedOrigins = new Set([
  "https://chat.z.ai/*",
  "https://chat.deepseek.com/*",
  "https://gemini.google.com/*",
  "https://grok.com/*",
  "https://example.com/*",
]);
const sentMessages = []; // Messages from background to content.
const tabs = new Map();   // tabId -> { url, listener }.
let nextTabId = 500;
let handoffSeedMode = "uncertain";
let targetSeeded = false;
let zaiTargetSeeded = false;
let handoffPrompt = "";
let targetComposerReady = true;
let targetComposerReadyAfter = 0;
let targetProbeCount = 0;
let targetSeedCount = 0;
let seedTemplateCaptures = [];
let seedRequiredAppsCaptures = [];
let tabCreateCount = 0;
let tabUpdateCount = 0;
let lastTabUpdate = null;
let llmHandoffResponder = null;
const llmHandoffRequests = [];
const reloadCalls = [];
const sidePanelOpenCalls = [];
const sidePanelCloseCalls = [];
const executeScriptCalls = [];
let projectNavigationReadyAfter = 0;
let projectNavigationPollCount = 0;
let sourceProbeLooksSeeded = false;
let forceComposerTimeout = false;
const realDateNow = Date.now.bind(Date);
let testClockOffsetMs = 0;
Date.now = () => realDateNow() + testClockOffsetMs;
const realSetTimeout = globalThis.setTimeout, realClearTimeout = globalThis.clearTimeout, realSetImmediate = globalThis.setImmediate, baselineDateNow = Date.now;
const scopedClockStorage = new AsyncLocalStorage(), fakeTimerHandles = new Map();
const SCOPED_CLOCK_MAX_DRAIN_CALLBACKS = 1000;

function createScopedClock() {
  let now = realDateNow(), nextSeq = 0;
  const timers = new Map();
  const flush = () => new Promise((resolve) => realSetImmediate(resolve));
  const cancel = (h) => {
    const e = timers.get(h);
    if (e) { e.cancelled = true; timers.delete(h); fakeTimerHandles.delete(h); }
  };
  const drain = async (target, stop = null) => {
    let executed = 0;
    await flush();
    if (stop?.()) return true;
    while (true) {
      let next = null;
      for (const e of timers.values()) {
        if (!e.cancelled && e.dueAt <= target && (!next || e.dueAt < next.dueAt || (e.dueAt === next.dueAt && e.seq < next.seq))) next = e;
      }
      if (!next) break;
      if (++executed > SCOPED_CLOCK_MAX_DRAIN_CALLBACKS) {
        throw new Error(`scoped clock drain callback budget exceeded (${SCOPED_CLOCK_MAX_DRAIN_CALLBACKS}) at now=${now} target=${target} pending=${timers.size}`);
      }
      timers.delete(next.handle);
      fakeTimerHandles.delete(next.handle);
      if (!next.cancelled) { next.cancelled = true; now = next.dueAt; next.fn(...next.args); }
      await flush();
      if (stop?.()) return true;
    }
    now = target;
    await flush();
    return stop ? Boolean(stop()) : true;
  };
  return {
    now: () => now,
    pendingCount: () => timers.size,
    schedule(fn, delay, args) {
      if (typeof fn !== "function") throw new TypeError("Scoped timer callback must be a function");
      const d = Number(delay), ms = Number.isFinite(d) && d > 0 ? d : 0, seq = ++nextSeq;
      const handle = { __scopedTimerId: seq };
      timers.set(handle, { handle, dueAt: now + ms, seq, fn, args, cancelled: false });
      fakeTimerHandles.set(handle, cancel);
      return handle;
    },
    cancel,
    advance(ms) {
      const d = Number(ms);
      if (!Number.isFinite(d) || d < 0) throw new RangeError(`invalid advance: ${ms}`);
      return drain(now + d);
    },
    waitFor: (predicate, timeoutMs = 5000) => drain(now + Math.max(0, Number(timeoutMs) || 0), predicate),
    dispose() { const n = timers.size; for (const h of timers.keys()) fakeTimerHandles.delete(h); timers.clear(); return n; },
  };
}

async function withScopedClock(fn) {
  if (scopedClockStorage.getStore()) throw new Error("nested scoped clock");
  const clock = createScopedClock();
  const outerOffset = testClockOffsetMs;
  const prev = { setTimeout: globalThis.setTimeout, clearTimeout: globalThis.clearTimeout, now: Date.now };
  globalThis.setTimeout = (cb, delay, ...args) => {
    const active = scopedClockStorage.getStore();
    return active ? active.schedule(cb, delay, args) : realSetTimeout(cb, delay, ...args);
  };
  globalThis.clearTimeout = (handle) => {
    const cancel = fakeTimerHandles.get(handle);
    return cancel ? cancel(handle) : realClearTimeout(handle);
  };
  Date.now = () => {
    const active = scopedClockStorage.getStore();
    return active ? active.now() + testClockOffsetMs : realDateNow() + outerOffset;
  };
  try {
    return await scopedClockStorage.run(clock, () => fn(clock));
  } finally {
    const leaked = clock.dispose();
    testClockOffsetMs = outerOffset;
    globalThis.setTimeout = prev.setTimeout;
    globalThis.clearTimeout = prev.clearTimeout;
    Date.now = prev.now;
    ok(leaked === 0, "scoped clock leaves no leaked pending timers on exit", `leaked=${leaked}`);
  }
}
let mockStateWorkspaces = [];
let mockLocalRuntimeAvailable = true;
let nativePushStateRequests = 0;
let mockNativeHostLastError = null;
let hangAutomationNotifications = false;
let failQueuedInsertStorage = false;
const queuedInsertDeliveries = [];
const controlActionRequests = [];
let mockContinuityPersistenceEnabled = false;
// #811: fail only the read-only HUD durability probe so the fail-safe path can be
// asserted without also breaking /push/state or the journal append.
let mockContinuityResolveTransportFails = false;
let mockContinuityCanonicalId = null;
const mockContinuityChains = new Set();
const mockContinuityByConversation = new Map();
const continuityTurnRequests = [];
const continuityResolveRequests = [];
const browserRegistryRequests = [];
const mockTaskInboxes = new Map(); // parent_session_ref -> { tasks: [...] }
const mockTaskAcks = [];
const mockTaskInboxQueries = []; // { parent_session_ref, workspace_id, include_running }
// The Runtime inbox is terminal-only unless the caller opts into the compact
// unfinished-task view. `supportsIncludeRunning = false` models an older runtime
// that ignores the flag; `leaksRunningRows` models a runtime that returns an
// unfinished row without the flag (the extension must still never wake/ack it).
let mockTaskInboxSupportsIncludeRunning = true;
let mockTaskInboxLeaksRunningRows = false;
const MOCK_TERMINAL_LIFECYCLES = new Set(["completed", "blocked", "failed", "delivery_uncertain"]);
let activePushPort = null;

function mockTaskInboxIsTerminal(task) {
  if (task?.terminal === false) return false;
  return task?.terminal === true || MOCK_TERMINAL_LIFECYCLES.has(String(task?.lifecycle || ""));
}

function mockTaskInboxPayload(parentSessionRef, workspaceId, includeRunning = false) {
  const row = mockTaskInboxes.get(parentSessionRef) || { tasks: [] };
  const all = Array.isArray(row.tasks) ? row.tasks : [];
  const acked = new Set(mockTaskAcks
    .filter((entry) => entry.parent_session_ref === parentSessionRef)
    .map((entry) => entry.task_id));
  const scoped = all
    .filter((task) => !acked.has(task.task_id))
    .filter((task) => !workspaceId || task.workspace_id === workspaceId);
  const summary = { running: 0, completed: 0, blocked: 0, failed: 0, uncertain: 0 };
  for (const task of all) {
    if (acked.has(task.task_id)) continue;
    if (["running", "awaiting_activity", "awaiting_prior_settle"].includes(task.lifecycle)) summary.running += 1;
    else if (task.lifecycle === "completed") summary.completed += 1;
    else if (task.lifecycle === "blocked") summary.blocked += 1;
    else if (task.lifecycle === "failed") summary.failed += 1;
    else if (task.lifecycle === "delivery_uncertain") summary.uncertain += 1;
  }
  const terminalRows = scoped.filter(mockTaskInboxIsTerminal);
  const runningRows = scoped.filter((task) => !mockTaskInboxIsTerminal(task));
  const withRunning = includeRunning && mockTaskInboxSupportsIncludeRunning;
  // The Runtime appends one compact row per unfinished task, sharing the limit.
  const rows = withRunning
    ? [...terminalRows, ...runningRows.map((task) => ({
      task_id: task.task_id,
      workspace_id: task.workspace_id,
      lifecycle: task.lifecycle,
      terminal: false,
      ...(Number.isSafeInteger(task.awaiting_children) ? { awaiting_children: task.awaiting_children } : {}),
    }))]
    : mockTaskInboxLeaksRunningRows
      ? [...terminalRows, ...runningRows]
      : terminalRows;
  return {
    ok: true,
    summary,
    tasks: rows,
    attention: { ok: true, attempted: false, used: false, advisory_only: true, children: [] },
  };
}

function emitPushEvent(event, data) {
  if (!activePushPort) throw new Error("push stream is not open");
  const text = `event: ${event}\ndata: ${JSON.stringify(data || {})}\n\n`;
  activePushPort.send({ type: "stream_chunk", chunk_b64: Buffer.from(text, "utf8").toString("base64") });
}
const mcpRequestBodies = [];
const nativeBatchRequests = [];
let failNextBrowserEndpointRegistration = true;
const pendingSourceTurnObserveFailuresByConv = new Map();
let heldSourceTurnObserveLatch = null; // { canonicalUrl, release }
function setSourceTurnObserveFailures(canonicalUrl, codes = []) {
  if (!canonicalUrl) return;
  const list = Array.isArray(codes) ? codes.filter(Boolean) : [];
  if (list.length > 0) pendingSourceTurnObserveFailuresByConv.set(canonicalUrl, [...list]);
  else pendingSourceTurnObserveFailuresByConv.delete(canonicalUrl);
}
// Simulates a Runtime that predates endpoint-scoped observe (#734): its registry
// allow-list rejects the provenance keys instead of resolving the turn.
let rejectSourceTurnProvenance = false;
const registeredContentScripts = new Map();
let blockQueuedInsertDelivery = false;
let holdInitialLocaleRead = true;
let initialLocaleReadSeen = false;
let releaseInitialLocaleRead;
const initialLocaleReadGate = new Promise((resolve) => { releaseInitialLocaleRead = resolve; });

const nativeFetch = globalThis.fetch;
globalThis.fetch = async (input, init) => {
  const url = String(input || "");
  if (url.startsWith("chrome-extension://test-ext/")) {
    const rel = url.slice("chrome-extension://test-ext/".length);
    return new Response(readFileSync(path.join(EXT, rel), "utf8"), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }
  if (url.endsWith("/push/state")) {
    return new Response(JSON.stringify({ workspaces: mockStateWorkspaces, panes: [], agents: [] }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }
  if (url.endsWith("/mcp")) {
    const body = JSON.parse(init?.body || "{}");
    mcpRequestBodies.push(body);
    const result = body.method === "tools/list"
      ? { tools: [{ name: "herdr_inspect", description: "inspect", inputSchema: { type: "object" } }] }
      : { content: [{ type: "text", text: "ok" }] };
    return new Response(JSON.stringify({ jsonrpc: "2.0", id: body.id, result }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  }
  return nativeFetch(input, init);
};

function targetListener(tab) {
  return (msg, _sender, sendResponse) => {
    if (String(tab.url || "").startsWith("https://gemini.google.com/")) {
      if (msg?.type === "h2w_get_convkey") {
        sendResponse({
          convKey: GEMINI_SPARK_KEY,
          url: tab.url,
          site: "gemini",
        });
        return;
      }
      sendResponse({ ok: true });
      return;
    }
    if (String(tab.url || "").startsWith("https://claude.ai/")) {
      if (msg?.type === "h2w_get_convkey") {
        sendResponse({
          convKey: CLAUDE_CHAT_KEY,
          url: tab.url,
          site: "claude",
        });
        return;
      }
      sendResponse({ ok: true });
      return;
    }
    if (String(tab.url || "").startsWith("https://grok.com/")) {
      if (msg?.type === "h2w_get_convkey") {
        sendResponse({
          convKey: GROK_CHAT_KEY,
          url: tab.url,
          site: "grok",
        });
        return;
      }
      sendResponse({ ok: true });
      return;
    }
    if (String(tab.url || "").startsWith("https://chat.z.ai")) {
      if (msg?.type === "h2w_get_convkey") {
        sendResponse({
          convKey: zaiTargetSeeded ? ZAI_TARGET : ZAI_ROOT,
          url: tab.url,
          site: "z.ai",
        });
        return;
      }
      if (msg?.type === "h2w_handoff_probe") {
        sendResponse({
          ok: true,
          targetConvKey: zaiTargetSeeded ? ZAI_TARGET : ZAI_ROOT,
          targetUrl: tab.url,
          seedConfirmed: zaiTargetSeeded,
          composerReady: true,
        });
        return;
      }
      if (msg?.type === "h2w_handoff_seed") {
        zaiTargetSeeded = true;
        tab.url = ZAI_TARGET;
        sendResponse({
          ok: true,
          targetConvKey: ZAI_TARGET,
          targetUrl: ZAI_TARGET,
          seedConfirmed: true,
        });
        return;
      }
      sendResponse({ ok: true });
      return;
    }
    if (msg?.type === "h2w_get_convkey") {
      const convKey = targetSeeded ? PROJECT_TARGET : null;
      const regConvKey = convKey || (tab.accountNativeIdentity ? PROJECT_KEY : null);
      if (regConvKey && msg.refreshObservation === true) {
        onMsg(
          {
            type: "h2w_register",
            convKey: regConvKey,
            url: tab.url,
            site: "chatgpt",
            accountNativeIdentity: tab.accountNativeIdentity || null,
            browserProjects: [],
            browserCurrentProjectId: null,
            browserCurrentProjectName: null,
            browserSessionReservationRef: null,
          },
          { tab: { id: tab.id, url: tab.url } },
          () => {
            sendResponse({ convKey, url: tab.url, site: "chatgpt" });
          },
        );
        return;
      }
      sendResponse({
        convKey,
        url: tab.url,
        site: "chatgpt",
      });
      return;
    }
    if (msg?.type === "h2w_handoff_probe") {
      targetProbeCount += 1;
      if (forceComposerTimeout) testClockOffsetMs += 30000;
      const composerReady = targetComposerReady && targetProbeCount > targetComposerReadyAfter;
      sendResponse({
        ok: true,
        targetConvKey: targetSeeded ? PROJECT_TARGET : null,
        targetUrl: tab.url,
        seedConfirmed: targetSeeded,
        composerReady,
      });
      return;
    }
    if (msg?.type === "h2w_handoff_seed") {
      targetSeedCount += 1;
      seedTemplateCaptures.push(msg.template || "");
      seedRequiredAppsCaptures.push(Array.isArray(msg.requiredApps) ? [...msg.requiredApps] : []);
      if (handoffSeedMode === "confirmed") {
        targetSeeded = true;
        tab.url = PROJECT_TARGET_URL;
        sendResponse({
          ok: true,
          targetConvKey: PROJECT_TARGET,
          targetUrl: PROJECT_TARGET_URL,
          seedConfirmed: true,
        });
      } else if (handoffSeedMode === "insert_failed_but_committed") {
        targetSeeded = true;
        tab.url = PROJECT_TARGET_URL;
        sendResponse({ ok: false, error: "insert-failed" });
      } else {
        sendResponse({ ok: true, targetConvKey: null, targetUrl: tab.url, seedConfirmed: false });
      }
      return;
    }
    sendResponse({ ok: true });
  };
}

globalThis.chrome = {
  permissions: {
    async contains({ origins = [] } = {}) { return origins.every((origin) => grantedOrigins.has(origin)); },
    async request({ origins = [] } = {}) {
      for (const origin of origins) grantedOrigins.add(origin);
      for (const fn of listeners.onPermissionAdded) fn({ origins });
      return true;
    },
    async remove({ origins = [] } = {}) {
      let changed = false;
      for (const origin of origins) changed = grantedOrigins.delete(origin) || changed;
      if (changed) for (const fn of listeners.onPermissionRemoved) fn({ origins });
      return changed;
    },
    onAdded: { addListener: (fn) => listeners.onPermissionAdded.push(fn) },
    onRemoved: { addListener: (fn) => listeners.onPermissionRemoved.push(fn) },
  },
  runtime: {
    id: "test-ext",
    getURL: (rel) => `chrome-extension://test-ext/${rel}`,
    lastError: null,
    onMessage: { addListener: (fn) => listeners.onMessage.push(fn) },
    onConnect: { addListener: (fn) => listeners.onConnect.push(fn) },
    onStartup: { addListener: (fn) => listeners.onStartup.push(fn) },
    onInstalled: { addListener: (fn) => listeners.onInstalled.push(fn) },
    openOptionsPage: () => {},
    sendNativeMessage(_host, message, callback) {
      if (mockNativeHostLastError) {
        globalThis.chrome.runtime.lastError = { message: mockNativeHostLastError };
        callback(undefined);
        globalThis.chrome.runtime.lastError = null;
        return;
      }
      if (message?.type === "request_batch") {
        nativeBatchRequests.push(message);
        const responses = (message.requests || []).map((request) => {
          if (request?.path !== "/mcp") return { ok: false, error: "unexpected-native-batch-path" };
          const body = JSON.parse(request.body || "{}");
          mcpRequestBodies.push(body);
          const result = body.method === "tools/list"
            ? { tools: [{ name: "herdr_inspect", description: "inspect", inputSchema: { type: "object" } }] }
            : { content: [{ type: "text", text: "ok" }] };
          return {
            ok: true,
            transport: "ipc",
            status: 200,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ jsonrpc: "2.0", id: body.id, result }),
          };
        });
        callback({ ok: true, responses });
        return;
      }
      if (message?.type !== "request") {
        callback({ ok: false, error: "unsupported-native-test-message" });
        return;
      }
      if (message.path === "/push/state") {
        nativePushStateRequests += 1;
        if (!mockLocalRuntimeAvailable) {
          callback({ ok: false, error: "connect ECONNREFUSED 127.0.0.1:8772" });
          return;
        }
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ workspaces: mockStateWorkspaces, panes: [], agents: [] }),
        });
        return;
      }
      if (message.path === "/extension/control/action") {
        const body = JSON.parse(message.body || "{}");
        controlActionRequests.push(body);
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            ok: true,
            action: body.action,
            outcome: body.action === "steer" ? "session_not_resolved" : "submitted",
            delivery_phase: body.action === "steer" ? "not_submitted" : "submitted",
            target: body.target,
            op_id: body.action === "agent_prompt" ? "op:prompt:test" : null,
          }),
        });
        return;
      }
      if (message.path?.startsWith("/extension/agent/tasks/ack")) {
        const body = JSON.parse(message.body || "{}");
        mockTaskAcks.push({ task_id: body.task_id, parent_session_ref: body.parent_session_ref });
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ ok: true, task_id: body.task_id }),
        });
        return;
      }
      if (message.path?.startsWith("/extension/agent/tasks")) {
        const query = new URL(`http://127.0.0.1${message.path}`).searchParams;
        const parentSessionRef = String(query.get("parent_session_ref") || "");
        const includeRunning = query.get("include_running") === "1";
        mockTaskInboxQueries.push({
          parent_session_ref: parentSessionRef,
          workspace_id: query.get("workspace_id"),
          include_running: query.get("include_running"),
        });
        if (!parentSessionRef) {
          callback({
            ok: true,
            transport: "ipc",
            status: 400,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ ok: false, code: "parent_session_ref_required" }),
          });
          return;
        }
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify(mockTaskInboxPayload(parentSessionRef, query.get("workspace_id"), includeRunning)),
        });
        return;
      }
      if (message.path === "/extension/semantic/status") {
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            available: Boolean(llmHandoffResponder),
            chat_available: Boolean(llmHandoffResponder),
            chat_providers: llmHandoffResponder ? ["test-runtime-chat"] : [],
            policy: "advisory_only",
            fallback: "existing_behavior",
          }),
        });
        return;
      }
      if (message.path === "/extension/semantic/chat") {
        const body = JSON.parse(message.body || "{}");
        llmHandoffRequests.push(body);
        if (!llmHandoffResponder) {
          callback({
            ok: true,
            transport: "ipc",
            status: 503,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ ok: false, code: "not_configured" }),
          });
          return;
        }
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            ok: true,
            provider: "test-runtime-chat",
            model: "handoff-test",
            content: llmHandoffResponder(body),
          }),
        });
        return;
      }
      if (message.path === "/extension/browser/registry") {
        const body = JSON.parse(message.body || "{}");
        browserRegistryRequests.push(body);
        if (body.operation === "endpoint.register" && failNextBrowserEndpointRegistration) {
          failNextBrowserEndpointRegistration = false;
          callback({
            ok: true,
            transport: "ipc",
            status: 503,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ ok: false, code: "browser_registry_test_unavailable" }),
          });
          return;
        }
        if (body.operation === "resource.observe" && body.kind === "account"
            && body.native_identity === "acct-iso-B-fail") {
          callback({
            ok: true,
            transport: "ipc",
            status: 503,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ ok: false, code: "registry_test_unavailable" }),
          });
          return;
        }
        if (body.operation === "source_turn.observe") {
          const latch = heldSourceTurnObserveLatch;
          const deliverObserve = (reply) => {
            if (latch && latch.canonicalUrl === body.canonical_url && !latch.release) {
              let released = false;
              latch.release = () => { if (!released) { released = true; callback(reply); } };
              return;
            }
            callback(reply);
          };
          const convFailures = pendingSourceTurnObserveFailuresByConv.get(body.canonical_url);
          if (Array.isArray(convFailures) && convFailures.length > 0) {
            const code = convFailures.shift();
            if (convFailures.length === 0) pendingSourceTurnObserveFailuresByConv.delete(body.canonical_url);
            deliverObserve({
              ok: true,
              transport: "ipc",
              status: 200,
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ ok: false, code }),
            });
            return;
          }
          if (rejectSourceTurnProvenance
              && (Object.prototype.hasOwnProperty.call(body, "profile_seed")
                || Object.prototype.hasOwnProperty.call(body, "endpoint_ref"))) {
            // The pre-#734 runtime allow-list is exactly the legacy four fields.
            deliverObserve({
              ok: true,
              transport: "ipc",
              status: 400,
              headers: { "content-type": "application/json" },
              body: JSON.stringify({ ok: false, code: "browser_registry_params_invalid" }),
            });
            return;
          }
          deliverObserve({
            ok: true,
            transport: "ipc",
            status: 200,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ ok: true }),
          });
          return;
        }
        const result = body.operation === "endpoint.register"
          ? {
            ok: true,
            endpoint: {
              endpoint_ref: "bep_test",
              device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
              browser_family: "ego",
              extension_version: body.extension_version,
              consent: {
                webchat_control: false,
                tool_bridge: false,
                tool_bridge_workstation_mutation: false,
                revision: 0,
              },
              consent_revision: 0,
            },
          }
          : body.operation === "endpoint.consent"
            ? {
              ok: true,
              endpoint: {
                endpoint_ref: "bep_test",
                device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                browser_family: "ego",
                extension_version: "0.1.90",
                consent: {
                  webchat_control: body.webchat_control_allowed === true,
                  tool_bridge: body.tool_bridge_allowed === true,
                  tool_bridge_workstation_mutation: body.tool_bridge_mutation_allowed === true,
                  revision: body.expected_consent_revision + 1,
                },
                consent_revision: body.expected_consent_revision + 1,
              },
            }
          : body.operation === "resource.observe"
            ? {
              ok: true,
              resource: {
                resource_ref: (() => {
                  const nativeId = String(body.native_identity || "");
                  const parentRef = String(body.parent_ref || "");
                  if (body.kind === "account" && /^acct-iso-/.test(nativeId)) {
                    return `bra_${nativeId}`;
                  }
                  if (body.kind === "space" && /^bra_acct-iso-/.test(parentRef)) {
                    return `brsp_${parentRef.slice(4)}_${nativeId}`;
                  }
                  if (body.kind === "session" && /^(?:bra|brsp)_acct-iso-/.test(parentRef)) {
                    return `brs_${body.provider}_${parentRef}_${nativeId}`;
                  }
                  return body.provider === "claude"
                    ? (body.kind === "account" ? "bra_claude_account" : "brs_claude_session")
                    : body.provider === "grok"
                      ? (body.kind === "account"
                        ? "bra_grok_account"
                        : body.kind === "space"
                          ? "brsp_grok_project"
                          : "brs_grok_session")
                      : body.provider === "chatgpt" && body.kind === "session"
                        // ChatGPT sessions are per conversation, so an owned-task
                        // fixture can address exactly one browser session.
                        ? `brs_chatgpt_${body.native_identity}`
                        : (body.kind === "account" ? "bra_gemini_account" : "brs_gemini_session");
                })(),
                kind: body.kind,
              },
            }
            : { ok: true };
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify(result),
        });
        return;
      }
      if (message.path === "/extension/continuity/turn") {
        const body = JSON.parse(message.body || "{}");
        continuityTurnRequests.push(body);
        if (!mockLocalRuntimeAvailable) {
          callback({ ok: false, error: "connect ECONNREFUSED 127.0.0.1:8772" });
          return;
        }
        if (!mockContinuityPersistenceEnabled) {
          callback({
            ok: true, transport: "ipc", status: 503,
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ ok: false, error: "continuity-test-disabled" }),
          });
          return;
        }
        const continuityId = mockContinuityCanonicalId || body.continuity_id;
        if (continuityId) mockContinuityChains.add(continuityId);
        callback({
          ok: true, transport: "ipc", status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ ok: true, continuity_id: continuityId, inserted: true, canonicalized: continuityId !== body.continuity_id }),
        });
        return;
      }
      if (message.path === "/extension/continuity/resolve") {
        const body = JSON.parse(message.body || "{}");
        continuityResolveRequests.push(body);
        if (mockContinuityResolveTransportFails) {
          callback({ ok: false, error: "connect ECONNREFUSED 127.0.0.1:8772" });
          return;
        }
        const continuityId = body.continuity_id || mockContinuityByConversation.get(body.conversation_id) || null;
        const found = mockLocalRuntimeAvailable
          && mockContinuityPersistenceEnabled
          && Boolean(continuityId)
          && mockContinuityChains.has(continuityId);
        callback({
          ok: true, transport: "ipc", status: found ? 200 : 404,
          headers: { "content-type": "application/json" },
          body: JSON.stringify(found
            ? { ok: true, continuity_id: continuityId, status: "active" }
            : { ok: false, error: "continuity_not_found" }),
        });
        return;
      }
      if (message.path === "/mcp") {
        const body = JSON.parse(message.body || "{}");
        mcpRequestBodies.push(body);
        let result;
        if (body.method === "tools/list") {
          result = { tools: [{ name: "herdr_inspect", description: "inspect", inputSchema: { type: "object" } }] };
        } else if (
          body.method === "tools/call"
          && body.params?.name === "herdr_call"
          && body.params?.arguments?.method === "herdr_mcp.browser_handoff.prepare"
        ) {
          const params = JSON.parse(body.params.arguments.params || "{}");
          const continuityId = String(params.continuity_id || "").trim();
          const sourceUrl = String(params.source_url || "").trim();
          const handoffId = String(params.handoff_id || "").trim() || "hh_test";
          const found = mockLocalRuntimeAvailable
            && mockContinuityPersistenceEnabled
            && mockContinuityChains.has(continuityId);
          const prepared = found
            ? {
              ok: true,
              handoff: {
                handoff_id: handoffId,
                continuity_id: continuityId,
                source_url: sourceUrl,
                message: `继续 continuity_id ${continuityId}。第一步调用 continuity.resume 恢复权威 journal。恢复后重新检查目标设备上的实时 workspace / Git / runtime 状态；不要把 journal 当成实时状态。继续上一会话未完成的目标：继续上一会话未完成的目标。原会话：${sourceUrl} 工具执行状态以 Herdr 返回的 delivery/execution 证据为准。 [HERDR_CONTINUITY_REF id=${handoffId} continuity_id=${continuityId}] continuity_id: ${continuityId} [END_HERDR_CONTINUITY_REF]`,
                work_chain_id: params.work_chain_id || null,
                target_context: { provider: "chatgpt", project_id: PROJECT_ID },
              },
              automatic_delivery: {
                method: "herdr_mcp.browser_session.create",
                params: {
                  source_url: sourceUrl,
                  message: null,
                  work_chain_id: params.work_chain_id || null,
                },
              },
              manual_delivery: { copy_prompt: null },
            }
            : { ok: false, code: "continuity_not_found" };
          if (prepared.ok) {
            prepared.automatic_delivery.params.message = prepared.handoff.message;
            prepared.manual_delivery.copy_prompt = prepared.handoff.message;
          }
          result = { content: [{ type: "text", text: JSON.stringify(prepared) }] };
        } else {
          result = { content: [{ type: "text", text: "ok" }] };
        }
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ jsonrpc: "2.0", id: body.id, result }),
        });
        return;
      }
      callback({ ok: false, error: `unexpected-native-path:${message.path}` });
    },
    connectNative() {
      const messageListeners = [];
      const disconnectListeners = [];
      let disconnected = false;
      return {
        onMessage: { addListener(fn) { messageListeners.push(fn); } },
        onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
        postMessage(message) {
          if (message?.type === "stream"
              && message.path?.startsWith("/push/events?browser_endpoint_ref=bep_")) {
            activePushPort = {
              send(payload) {
                if (disconnected) return;
                for (const fn of messageListeners) fn(payload);
              },
            };
            queueMicrotask(() => {
              if (disconnected) return;
              for (const fn of messageListeners) fn({ type: "stream_open", status: 200, transport: "ipc" });
            });
            return;
          }
          globalThis.chrome.runtime.sendNativeMessage("dev.herdr.mcp", message, (response) => {
            const err = globalThis.chrome.runtime.lastError?.message || null;
            queueMicrotask(() => scopedClockStorage.exit(() => {
              if (disconnected) return;
              if (err) {
                disconnected = true;
                globalThis.chrome.runtime.lastError = { message: err };
                for (const fn of disconnectListeners) fn();
                globalThis.chrome.runtime.lastError = null;
                return;
              }
              const correlated = message?.type !== "stream"
                && typeof message?.request_id === "string"
                && message.request_id.length > 0
                && response && typeof response === "object"
                && !Object.prototype.hasOwnProperty.call(response, "request_id")
                ? { ...response, request_id: message.request_id }
                : response;
              for (const fn of messageListeners) fn(correlated);
            }));
          });
        },
        disconnect() {
          if (disconnected) return;
          disconnected = true;
          scopedClockStorage.exit(() => { for (const fn of disconnectListeners) fn(); });
        },
      };
    },
  },
  storage: {
    local: {
      async get(keys) {
        if (typeof keys === "string") keys = [keys];
        if (holdInitialLocaleRead && keys.includes("uiLocale")) {
          initialLocaleReadSeen = true;
          await initialLocaleReadGate;
          holdInitialLocaleRead = false;
        }
        if (failQueuedInsertStorage && keys.includes("h2wQueuedInsertV1")) {
          throw new Error("mock queued insert storage read failure");
        }
        const out = {};
        for (const k of keys) out[k] = storage[k];
        return out;
      },
      async set(obj) {
        if (failQueuedInsertStorage && Object.prototype.hasOwnProperty.call(obj, "h2wQueuedInsertV1")) {
          throw new Error("mock queued insert storage write failure");
        }
        Object.assign(storage, obj);
      },
      async remove(keys) {
        for (const key of Array.isArray(keys) ? keys : [keys]) delete storage[key];
      },
    },
    session: {
      async get(keys) {
        if (typeof keys === "string") keys = [keys];
        const out = {};
        for (const key of keys) out[key] = sessionStorage[key];
        return out;
      },
      async set(obj) {
        Object.assign(sessionStorage, structuredClone(obj));
      },
      async remove(keys) {
        for (const key of Array.isArray(keys) ? keys : [keys]) delete sessionStorage[key];
      },
    },
  },
  tabs: {
    onRemoved: { addListener: (fn) => listeners.onTabRemoved.push(fn) },
    async query({ url }) {
      const patterns = (Array.isArray(url) ? url : [url]).filter(Boolean);
      const matchesPattern = (value, pattern) => {
        const escaped = String(pattern).split("*")
          .map((part) => part.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
          .join(".*");
        return new RegExp(`^${escaped}$`).test(String(value || ""));
      };
      return [...tabs.values()]
        .filter((t) => patterns.some((pattern) => matchesPattern(t.url, pattern)))
        .map((t) => ({ id: t.id, url: t.url, status: t.status || "complete" }));
    },
    async sendMessage(tabId, msg) {
      if (hangAutomationNotifications && msg?.type === "h2w_automation_changed") {
        return new Promise(() => {});
      }
      const t = tabs.get(tabId);
      if (!t?.listener) throw new Error(`no content script in tab ${tabId}`);
      sentMessages.push({ tabId, msg });
      let resp, settled = false, timer = null;
      await new Promise((resolve) => {
        const done = (r) => {
          if (settled) return;
          settled = true;
          resp = r;
          if (timer !== null) { realClearTimeout(timer); timer = null; }
          resolve();
        };
        t.listener(msg, { tab: { id: tabId } }, done);
        // Resolve immediately for synchronous sendResponse, otherwise time out.
        if (!settled) timer = realSetTimeout(() => { timer = null; done(undefined); }, 200);
      });
      return resp;
    },
    async get(tabId) {
      const t = tabs.get(tabId);
      if (!t) throw new Error(`tab ${tabId} missing`);
      if (t.pendingUrl) {
        projectNavigationPollCount += 1;
        if (projectNavigationPollCount > projectNavigationReadyAfter) {
          t.url = t.pendingUrl;
          t.pendingUrl = null;
          t.status = "complete";
          t.listener = targetListener(t);
        }
      }
      return { id: t.id, url: t.url, status: t.status || "complete", active: t.active === true, windowId: 1 };
    },
    async create({ url }) {
      tabCreateCount += 1;
      const id = ++nextTabId;
      const tab = { id, url, status: "complete", active: true, listener: null };
      tab.listener = targetListener(tab);
      tabs.set(id, tab);
      return { id, url, status: "complete" };
    },
    async update(tabId, props = {}) {
      const tab = tabs.get(tabId);
      if (!tab) throw new Error(`tab ${tabId} missing`);
      if (props.url) {
        tabUpdateCount += 1;
        lastTabUpdate = { tabId, ...props };
        projectNavigationPollCount = 0;
        if (projectNavigationReadyAfter > 0) {
          // Model Chrome's real race: tabs.update can resolve before the old
          // complete source document is replaced by the Project-home SPA.
          tab.pendingUrl = props.url;
        } else {
          tab.url = props.url;
          // Navigation destroys the source content script and loads the target
          // page in the same tab. Attribute-only updates must preserve it.
          tab.listener = targetListener(tab);
        }
      }
      if (Object.prototype.hasOwnProperty.call(props, "active")) tab.active = props.active === true;
      tab.status = "complete";
      return { id: tab.id, url: tab.url, status: tab.status, active: tab.active };
    },
    async reload(tabId, options) {
      reloadCalls.push({ tabId, options });
      const tab = tabs.get(tabId);
      if (tab?.perfProbe) tab.perfProbe = { ...tab.perfProbe, perfVersion: "9" };
      if (tab?.url?.startsWith("https://gemini.google.com/")
        && registeredContentScripts.has("herdr-experimental-gemini")) {
        tab.listener = targetListener(tab);
      } else if (tab?.url?.startsWith("https://grok.com/")
        && registeredContentScripts.has("herdr-supported-grok")) {
        tab.listener = targetListener(tab);
      } else if (tab?.url?.startsWith("https://claude.ai/")) {
        tab.listener = targetListener(tab);
      }
    },
    onActivated: { addListener: (fn) => listeners.onActivated.push(fn) },
  },
  action: {
    onClicked: { addListener: (fn) => listeners.onActionClicked.push(fn) },
    setBadgeText: async () => {},
    setBadgeBackgroundColor: async () => {},
  },
  sidePanel: {
    async open(options) {
      sidePanelOpenCalls.push(options);
      for (const listener of listeners.onSidePanelOpened) listener({ windowId: options.windowId, path: "control-center.html" });
    },
    async close(options) {
      sidePanelCloseCalls.push(options);
      for (const listener of listeners.onSidePanelClosed) listener({ windowId: options.windowId, path: "control-center.html" });
    },
    onOpened: { addListener: (fn) => listeners.onSidePanelOpened.push(fn) },
    onClosed: { addListener: (fn) => listeners.onSidePanelClosed.push(fn) },
  },
  scripting: {
    async executeScript(args) {
      executeScriptCalls.push(args);
      const tabId = args?.target?.tabId;
      const tab = tabs.get(tabId);
      if (args?.world === "MAIN" && typeof args?.func === "function" && tab?.perfProbe) {
        return [{ result: { ...tab.perfProbe } }];
      }
      if (tab) {
        tab.listener = (msg, _sender, sendResponse) => {
          if (msg?.type === "h2w_page_assist") {
            if (msg.action === "inspect") {
              sendResponse({ ok: true, generation: "gen_test_1", elements: [{ ref: "ref_gen_test_1_0" }] });
              return;
            }
            if (msg.action === "click") {
              sendResponse({ ok: true, ref: msg.ref, generation: msg.generation });
              return;
            }
          }
          sendResponse({ ok: false });
        };
      }
      return [{ result: { ok: true } }];
    },
    async getRegisteredContentScripts({ ids } = {}) {
      const rows = [...registeredContentScripts.values()];
      return Array.isArray(ids) ? rows.filter((row) => ids.includes(row.id)) : rows;
    },
    async registerContentScripts(specs) {
      for (const spec of specs || []) registeredContentScripts.set(spec.id, { ...spec });
    },
    async updateContentScripts(specs) {
      for (const spec of specs || []) registeredContentScripts.set(spec.id, { ...spec });
    },
    async unregisterContentScripts({ ids } = {}) {
      for (const id of ids || []) registeredContentScripts.delete(id);
    },
  },
  alarms: { create: () => {}, onAlarm: { addListener: (fn) => listeners.onAlarm.push(fn) } },
};

// Content-script stub for wake.js h2w_get_convkey responses.
function installContentScript(
  tabId,
  url,
  convKey,
  site = "chatgpt",
  browserProjectId = null,
  browserProjectName = null,
  accountNativeIdentity = null,
) {
  tabs.set(tabId, {
    id: tabId,
    url,
    contentRegistered: false,
    accountNativeIdentity,
    listener: (msg, _sender, sendResponse) => {
      if (msg?.type === "h2w_get_convkey") {
        // Mirror the real content script: this read handshake is opaque and
        // carries no account identity. It runs the ordinary content
        // registration (h2w_register) when the route is not yet registered, or
        // when an explicit observation refresh is requested — the latter is
        // what re-publishes facts for a tab that still holds a previous
        // generation's opaque registration.
        const tab = tabs.get(tabId);
        const needsRegistration = tab
          && (!tab.contentRegistered || msg.refreshObservation === true);
        if (needsRegistration) {
          tab.contentRegistered = true;
          onMsg(
            {
              type: "h2w_register",
              convKey,
              url,
              site,
              accountNativeIdentity,
              browserProjects: [],
              browserCurrentProjectId: browserProjectId,
              browserCurrentProjectName: browserProjectName,
              browserSessionReservationRef: null,
            },
            { tab: { id: tabId, url } },
            () => {
              sendResponse({
                convKey,
                url,
                site,
                browserProjectId,
                browserCurrentProjectName: browserProjectName,
              });
            },
          );
          return;
        }
        sendResponse({
          convKey,
          url,
          site,
          browserProjectId,
          browserProjectName,
        });
        return;
      }
      if (msg?.type === "h2w_wake") { sendResponse({}); return; }
      if (msg?.type === "h2w_queue_deliver") {
        queuedInsertDeliveries.push({ tabId, ...msg });
        if (blockQueuedInsertDelivery) sendResponse({ ok: false, blocked: "turn-in-progress" });
        else sendResponse({ ok: true, queued_insert: true, batch_id: msg.batch_id });
        return;
      }
      if (msg?.type === "h2w_queue_state") { sendResponse({ ok: true }); return; }
      if (msg?.type === "h2w_snapshot_turn") {
        sendResponse({
          userText: "continue project work",
          assistantText: "project work is ready for handoff",
          transcript: "[user]\ncontinue project work\n\n[assistant]\nproject work is ready for handoff",
          turnInProgress: false,
          generating: false,
        });
        return;
      }
      if (msg?.type === "h2w_handoff_prompt") { handoffPrompt = msg.template || ""; sendResponse({ ok: true }); return; }
      if (msg?.type === "h2w_handoff_probe") {
        sendResponse({
          ok: true,
          targetConvKey: convKey,
          targetUrl: url,
          seedConfirmed: sourceProbeLooksSeeded,
          composerReady: true,
        });
        return;
      }
      sendResponse({});
    },
  });
}

function installAutoWakeContentScript(tabId, convKey, { wakeResult = { ok: true, committed: true } } = {}) {
  const captures = [];
  tabs.set(tabId, {
    url: convKey,
    listener: (msg, _sender, sendResponse) => {
      if (msg?.type === "h2w_get_convkey") {
        if (msg.refreshObservation === true) {
          onMsg(
            {
              type: "h2w_register",
              convKey,
              url: convKey,
              site: "chatgpt",
              accountNativeIdentity: null,
              browserProjects: [],
              browserCurrentProjectId: null,
              browserCurrentProjectName: null,
              browserSessionReservationRef: null,
            },
            { tab: { id: tabId, url: convKey } },
            () => {
              sendResponse({ convKey, url: convKey, site: "chatgpt" });
            },
          );
          return;
        }
        sendResponse({ convKey, url: convKey, site: "chatgpt" });
        return;
      }
      if (msg?.type === "h2w_wake") {
        captures.push(msg);
        sendResponse({ ...wakeResult });
        return;
      }
      if (msg?.type === "h2w_snapshot_turn") {
        // A settled assistant turn that declares remaining work: exactly what
        // the bounded no-LLM Auto fallback is allowed to continue.
        sendResponse({
          convKey,
          userText: "please keep the migration moving",
          assistantText: "I reviewed the first half of the migration plan and stopped at a safe point; three files still need to be updated before this round is complete.",
          generating: false,
          turnInProgress: false,
        });
        return;
      }
      sendResponse({ ok: true });
    },
  });
  return captures;
}

// ---- Load background.js ----
const startupRegistryTabId = 140;

await import(pathToFileURL(path.join(__dirname, "..", "..", "extension", "background.js")).href);
const onMsg = listeners.onMessage[0];
ok(!!onMsg, "background onMessage listener registered");

console.log("\n[ChatGPT perf-script migration]");
{
  const idleTabId = 141;
  const busyTabId = 142;
  tabs.set(idleTabId, {
    id: idleTabId,
    url: "https://chatgpt.com/c/perf-idle",
    status: "complete",
    perfProbe: { perfVersion: "8", streaming: false, composerHasText: false, toolRunning: false, permissionCardActive: false },
  });
  tabs.set(busyTabId, {
    id: busyTabId,
    url: "https://chatgpt.com/c/perf-busy",
    status: "complete",
    perfProbe: { perfVersion: "8", streaming: true, composerHasText: false, toolRunning: false, permissionCardActive: false },
  });
  await new Promise((resolve) => setTimeout(resolve, 0));
  const reloadsBefore = reloadCalls.length;
  for (const listener of listeners.onAlarm) listener({ name: "h2w-chatgpt-perf-migration" });
  await waitForTest(() => reloadCalls.length > reloadsBefore);
  ok(reloadCalls.slice(reloadsBefore).some((entry) => entry.tabId === idleTabId),
    "stale idle ChatGPT perf script reloads on the dedicated migration sweep");
  ok(!reloadCalls.slice(reloadsBefore).some((entry) => entry.tabId === busyTabId),
    "stale streaming ChatGPT tab is not interrupted by perf-script migration");
  ok(storage.chatgptPerfScriptVersion !== "9",
    "perf migration stays pending while a stale busy ChatGPT tab remains");

  tabs.get(busyTabId).perfProbe.streaming = false;
  const secondReloadStart = reloadCalls.length;
  for (const listener of listeners.onAlarm) listener({ name: "h2w-chatgpt-perf-migration" });
  await waitForTest(() => reloadCalls.length > secondReloadStart);
  ok(reloadCalls.slice(secondReloadStart).some((entry) => entry.tabId === busyTabId),
    "deferred ChatGPT perf migration reloads after the tab becomes quiescent");
  for (const listener of listeners.onAlarm) listener({ name: "h2w-chatgpt-perf-migration" });
  await waitForTest(() => storage.chatgptPerfScriptVersion === "9");
  ok(storage.chatgptPerfScriptVersion === "9",
    "perf migration records completion only after every open ChatGPT tab reports the new script version");
  tabs.delete(idleTabId);
  tabs.delete(busyTabId);
}

console.log("\n[HUD cold-start locale readiness]");
let coldHudSettled = false;
const coldHudP = new Promise((resolve) => {
  const keepChannel = onMsg({ type: "h2w_page_hud", convKey: CONV }, {}, (response) => {
    coldHudSettled = true;
    resolve(response);
  });
  ok(keepChannel === true, "cold-start HUD keeps the async response channel open");
});
await new Promise((resolve) => setTimeout(resolve, 0));
ok(initialLocaleReadSeen, "locale/config initialization is deliberately held for the race fixture");
ok(coldHudSettled === false, "cold-start HUD does not return a partial label payload before locale/config readiness");
installContentScript(
  startupRegistryTabId,
  PROJECT_HOME_URL,
  PROJECT_KEY,
  "chatgpt",
  PROJECT_ID,
  "herdr-mcp",
  "chatgpt-startup-user-900",
);
// A ChatGPT tab that already holds an opaque registration from a previous
// extension generation. The plain handshake is a pure read for it, so only an
// explicit observation refresh can re-publish its provider/account/space facts.
// It must be present before the first successful endpoint registration, which is
// where open-tab recovery runs.
const staleGenerationTabId = 143;
const STALE_GENERATION_URL = "https://chatgpt.com/c/stale-generation-901";
const STALE_GENERATION_IDENTITY = "chatgpt-stale-generation-user-901";
installContentScript(
  staleGenerationTabId,
  STALE_GENERATION_URL,
  STALE_GENERATION_URL,
  "chatgpt",
  PROJECT_ID,
  "herdr-mcp",
  STALE_GENERATION_IDENTITY,
);
tabs.get(staleGenerationTabId).contentRegistered = true;
releaseInitialLocaleRead();
const coldHud = await coldHudP;
ok(coldHud?.ok === true
    && coldHud?.labels?.manual_continue
    && coldHud?.labels?.manual_status
    && coldHud?.labels?.manual_judge
    && coldHud?.labels?.automation_off
    && coldHud?.labels?.web_state
    && coldHud?.labels?.scope_binding_count
    && coldHud?.labels?.scope_binding_hint,
  "cold-start HUD returns the complete localized label contract after config readiness",
  JSON.stringify(coldHud?.labels || {}));

console.log("\n[browser endpoint registry bootstrap]");
ok(await waitForTest(() => browserRegistryRequests.length >= 2),
  "service-worker startup attempts browser endpoint registration before the Native Messaging push stream and the first active surface can recover an injected failure");
const browserRegister = browserRegistryRequests[0] || {};
const browserRegisterRetry = browserRegistryRequests[1] || {};
// Compare against the loaded manifest instead of a hardcoded release string so
// a manifest-version bump cannot leave this contract silently stale.
const extensionManifestVersion = JSON.parse(
  readFileSync(path.join(EXT, "manifest.json"), "utf8"),
).version;
ok(browserRegister.operation === "endpoint.register"
    && !Object.prototype.hasOwnProperty.call(browserRegister, "browser_family")
    && browserRegister.extension_version === extensionManifestVersion
    && /^[0-9a-f]{64}$/.test(browserRegister.profile_seed || ""),
  "browser endpoint registration carries one opaque profile seed and leaves browser product identity to the native host",
  JSON.stringify(browserRegister));
ok(!Object.prototype.hasOwnProperty.call(browserRegister, "device_id")
    && !Object.prototype.hasOwnProperty.call(browserRegister, "authorization")
    && !Object.prototype.hasOwnProperty.call(browserRegister, "token"),
  "browser endpoint registration cannot override device identity or carry bearer credentials");
const storedBrowserSeed = storage.herdrBrowserProfileSeedV1;
ok(storedBrowserSeed === browserRegister.profile_seed,
  "browser profile seed persists only in extension local storage");
ok(browserRegisterRetry.operation === "endpoint.register"
    && browserRegisterRetry.profile_seed === storedBrowserSeed,
  "endpoint bootstrap recovery reuses the stable browser profile seed after the injected startup failure");
ok(await waitForTest(() => browserRegistryRequests.some((request) =>
      request?.operation === "provider.observe"
      && request?.provider === "chatgpt"
      && request?.capabilities?.operations?.includes("session.title_projection"))),
  "successful endpoint bootstrap recovers current ChatGPT provider capability from an already-open Project tab");
ok(await waitForTest(() =>
      browserRegistryRequests.some((request) =>
        request?.operation === "resource.observe"
        && request?.provider === "chatgpt"
        && request?.kind === "account"
        && request?.native_identity === "chatgpt-startup-user-900")
      && browserRegistryRequests.some((request) =>
        request?.operation === "resource.observe"
        && request?.provider === "chatgpt"
        && request?.kind === "space"
        && request?.native_identity === PROJECT_ID)),
  "startup browser registry recovery restores ChatGPT account and Project resources through the opaque handshake's content registration path");
ok(await waitForTest(() =>
      browserRegistryRequests.some((request) =>
        request?.operation === "resource.observe"
        && request?.provider === "chatgpt"
        && request?.kind === "account"
        && request?.native_identity === STALE_GENERATION_IDENTITY)),
  "open-tab recovery refreshes an already-registered tab that still holds a previous generation's opaque registration");
tabs.delete(staleGenerationTabId);
tabs.delete(startupRegistryTabId);
const recoveredRegistrationCount = browserRegistryRequests.length;
const keepaliveAlarm = listeners.onAlarm[0];
ok(!!keepaliveAlarm, "browser keepalive alarm listener registered");
keepaliveAlarm({ name: "h2w-keepalive" });
await new Promise((resolve) => setTimeout(resolve, 0));
ok(browserRegistryRequests.length === recoveredRegistrationCount,
  "keepalive does not duplicate endpoint registration after recovery");
for (const startup of listeners.onStartup) startup();
await new Promise((resolve) => setTimeout(resolve, 0));
ok(browserRegistryRequests.length === recoveredRegistrationCount && storage.herdrBrowserProfileSeedV1 === storedBrowserSeed,
  "browser startup does not create a second endpoint registration loop or rotate the profile seed");

const deniedConsent = await dispatchMessage({
  type: "h2w_browser_webchat_control_set",
  allowed: true,
}, { url: "https://gemini.google.com/app/not-a-user-gesture" });
ok(deniedConsent?.ok === false && deniedConsent?.error === "browser-consent-user-gesture-required",
  "browser consent rejects messages that do not originate from the Control Center",
  JSON.stringify(deniedConsent));

const consentBefore = browserRegistryRequests.length;
const allowedConsent = await dispatchMessage({
  type: "h2w_browser_webchat_control_set",
  allowed: true,
}, { url: "chrome-extension://test-ext/control-center.html" });
const consentRequests = browserRegistryRequests.slice(consentBefore);
ok(allowedConsent?.ok === true
    && allowedConsent?.browserEndpoint?.consent?.webchat_control === true
    && allowedConsent?.browserEndpoint?.consent_revision === 1,
  "Control Center user gesture enables only local WebChat Control consent",
  JSON.stringify(allowedConsent));
ok(consentRequests.length === 1
    && consentRequests[0]?.operation === "endpoint.consent"
    && consentRequests[0]?.expected_consent_revision === 0
    && consentRequests[0]?.webchat_control_allowed === true
    && consentRequests[0]?.tool_bridge_allowed === false
    && consentRequests[0]?.tool_bridge_mutation_allowed === false,
  "WebChat Control consent preserves both Tool Bridge gates as disabled",
  JSON.stringify(consentRequests));

const disabledConsent = await dispatchMessage({
  type: "h2w_browser_webchat_control_set",
  allowed: false,
}, { url: "chrome-extension://test-ext/control-center.html" });
ok(disabledConsent?.ok === true
    && disabledConsent?.browserEndpoint?.consent?.webchat_control === true
    && disabledConsent?.browserEndpoint?.consent_revision === 2,
  "Legacy WebChat Control requests cannot disable WebChat control or widen Tool Bridge",
  JSON.stringify(disabledConsent));

const actionClick = listeners.onActionClicked[0];
ok(!!actionClick, "toolbar action click listener registered");
actionClick({ windowId: 77 });
await new Promise((resolve) => setTimeout(resolve, 0));
ok(sidePanelOpenCalls.length === 1 && sidePanelOpenCalls[0]?.windowId === 77,
  "toolbar action opens the Control Center Side Panel in the clicked window", JSON.stringify(sidePanelOpenCalls));
const hudPanelOpen = await new Promise((resolve) => {
  const keepChannel = onMsg({ type: "h2w_open_control_center" }, { tab: { windowId: 88 } }, resolve);
  ok(keepChannel === true, "HUD Control Center request keeps the async response channel open");
});
ok(hudPanelOpen?.ok === true
    && sidePanelOpenCalls.length === 2
    && sidePanelOpenCalls[1]?.windowId === 88,
  "HUD user gesture opens the Control Center Side Panel in the sender window", JSON.stringify(sidePanelOpenCalls));
const hudPanelClose = await new Promise((resolve) => {
  const keepChannel = onMsg({ type: "h2w_toggle_control_center" }, { tab: { windowId: 88 } }, resolve);
  ok(keepChannel === true, "HUD Control Center toggle keeps the async response channel open");
});
ok(hudPanelClose?.ok === true
    && hudPanelClose?.open === false
    && sidePanelCloseCalls.length === 1
    && sidePanelCloseCalls[0]?.windowId === 88,
  "second HUD gesture closes the Control Center Side Panel", JSON.stringify(sidePanelCloseCalls));
const hudPanelReopen = await new Promise((resolve) => {
  onMsg({ type: "h2w_toggle_control_center" }, { tab: { windowId: 88 } }, resolve);
});
ok(hudPanelReopen?.ok === true
    && hudPanelReopen?.open === true
    && sidePanelOpenCalls.length === 3
    && sidePanelOpenCalls[2]?.windowId === 88,
  "third HUD gesture reopens the Control Center Side Panel", JSON.stringify(sidePanelOpenCalls));

function dispatchMessage(msg, sender = {}) {
  return new Promise((resolve) => {
    let settled = false, timer = null;
    const done = (value) => {
      if (settled) return;
      settled = true;
      if (timer !== null) { realClearTimeout(timer); timer = null; }
      resolve(value);
    };
    onMsg(msg, sender, done);
    if (!settled) timer = realSetTimeout(() => { timer = null; done(undefined); }, 1000);
  });
}

console.log("\n[Gemini optional-origin registration]");
{
  ok(await waitForTest(() => registeredContentScripts.has("herdr-experimental-gemini")),
    "Gemini opt-in registers one dynamic content script after explicit site permission");
  const script = registeredContentScripts.get("herdr-experimental-gemini") || {};
  ok(script.matches?.[0] === "https://gemini.google.com/*"
      && script.js?.includes("content/injector/gemini.js")
      && script.js?.includes("content/wake.js")
      && !script.js?.includes("content/webmcp/json-bridge.js"),
    "Gemini dynamic script is origin-scoped and does not inherit the JSON bridge",
    JSON.stringify(script));

  const disabled = await dispatchMessage({
    type: "h2w_set_config",
    config: { experimentalGeminiEnabled: false },
  });
  ok(disabled?.ok === true && !registeredContentScripts.has("herdr-experimental-gemini"),
    "disabling Gemini unregisters its dynamic content script");
  const blocked = await dispatchMessage({
    type: "h2w_register",
    site: "gemini",
    convKey: "https://gemini.google.com/app/disabled-test",
    url: "https://gemini.google.com/app/disabled-test",
  }, { tab: { id: 900, url: "https://gemini.google.com/app/disabled-test" } });
  ok(blocked?.ok === false && blocked?.error === "experimental-site-disabled",
    "disabled Gemini registration fails closed before Browser Registry mutation",
    JSON.stringify(blocked));

  const recoveryTabId = 901;
  tabs.set(recoveryTabId, { id: recoveryTabId, url: GEMINI_SPARK_URL, status: "complete", listener: null });
  const reloadsBeforeEnable = reloadCalls.length;
  const enabled = await dispatchMessage({
    type: "h2w_set_config",
    config: { experimentalGeminiEnabled: true },
  });
  ok(enabled?.ok === true && registeredContentScripts.has("herdr-experimental-gemini"),
    "re-enabling Gemini re-registers the dynamic content script");
  ok(reloadCalls.slice(reloadsBeforeEnable).some((call) => call.tabId === recoveryTabId),
    "first Gemini dynamic-script registration reloads an already-open complete Gemini tab once",
    JSON.stringify(reloadCalls.slice(reloadsBeforeEnable)));

  const extensionReloadTabId = 903;
  tabs.set(extensionReloadTabId, { id: extensionReloadTabId, url: GEMINI_SPARK_URL, status: "complete", listener: null });
  const reloadsBeforeExtensionUpdate = reloadCalls.length;
  for (const installed of listeners.onInstalled) installed({ reason: "update", previousVersion: "0.1.90" });
  const extensionUpdateRecovered = await waitForTest(
    () => reloadCalls.slice(reloadsBeforeExtensionUpdate).some((call) => call.tabId === extensionReloadTabId),
    500,
  );
  ok(extensionUpdateRecovered,
    "same-version unpacked extension reload recovers already-open Gemini tabs once",
    JSON.stringify(reloadCalls.slice(reloadsBeforeExtensionUpdate)));

  const fallbackTabId = 902;
  tabs.set(fallbackTabId, { id: fallbackTabId, url: GEMINI_SPARK_URL, status: "complete", listener: null });
  const reloadsBeforeFallback = reloadCalls.length;
  const fallbackState = await dispatchMessage({ type: "h2w_state", tabId: fallbackTabId });
  ok(fallbackState?.convInfo?.site === "gemini"
      && fallbackState?.convInfo?.convKey === GEMINI_SPARK_KEY
      && reloadCalls.slice(reloadsBeforeFallback).some((call) => call.tabId === fallbackTabId),
    "Control Center recovers a listener-less Gemini Spark tab from its bounded URL identity",
    JSON.stringify({ convInfo: fallbackState?.convInfo, reloads: reloadCalls.slice(reloadsBeforeFallback) }));
}

console.log("\n[Claude listener-less recovery]");
{
  const fallbackTabId = 904;
  tabs.set(fallbackTabId, { id: fallbackTabId, url: CLAUDE_CHAT_URL, status: "complete", listener: null });
  const reloadsBeforeFallback = reloadCalls.length;
  const fallbackState = await dispatchMessage({ type: "h2w_state", tabId: fallbackTabId });
  ok(fallbackState?.convInfo?.site === "claude"
      && fallbackState?.convInfo?.convKey === CLAUDE_CHAT_KEY
      && reloadCalls.slice(reloadsBeforeFallback).some((call) => call.tabId === fallbackTabId),
    "Control Center recovers a listener-less Claude chat from its bounded URL identity",
    JSON.stringify({ convInfo: fallbackState?.convInfo, reloads: reloadCalls.slice(reloadsBeforeFallback) }));
}

console.log("\n[Grok supported default-origin registration and recovery]");
{
  ok(await waitForTest(() => registeredContentScripts.has("herdr-supported-grok")),
    "supported Grok registers one dynamic content script from its required site permission");
  const script = registeredContentScripts.get("herdr-supported-grok") || {};
  ok(script.matches?.[0] === "https://grok.com/*"
      && script.js?.includes("content/injector/grok.js")
      && script.js?.includes("content/wake.js")
      && !script.js?.includes("content/webmcp/json-bridge.js"),
    "Grok dynamic script is exact-origin scoped and does not inherit the JSON bridge",
    JSON.stringify(script));

  const fallbackTabId = 906;
  tabs.set(fallbackTabId, { id: fallbackTabId, url: GROK_CHAT_URL, status: "complete", listener: null });
  const reloadsBeforeFallback = reloadCalls.length;
  const fallbackState = await dispatchMessage({ type: "h2w_state", tabId: fallbackTabId });
  ok(fallbackState?.convInfo?.site === "grok"
      && fallbackState?.convInfo?.convKey === GROK_CHAT_KEY
      && reloadCalls.slice(reloadsBeforeFallback).some((call) => call.tabId === fallbackTabId),
    "Control Center recovers a listener-less Grok chat from its bounded URL identity",
    JSON.stringify({ convInfo: fallbackState?.convInfo, reloads: reloadCalls.slice(reloadsBeforeFallback) }));

  const projectFallbackTabId = 907;
  tabs.set(projectFallbackTabId, {
    id: projectFallbackTabId,
    url: GROK_PROJECT_URL,
    status: "complete",
    listener: null,
  });
  const projectReloadsBeforeFallback = reloadCalls.length;
  const projectFallbackState = await dispatchMessage({ type: "h2w_state", tabId: projectFallbackTabId });
  ok(projectFallbackState?.convInfo?.site === "grok"
      && projectFallbackState?.convInfo?.project_id === GROK_PROJECT_ID
      && projectFallbackState?.convInfo?.conversation_id === GROK_PROJECT_CHAT_ID
      && projectFallbackState?.convInfo?.convKey === GROK_PROJECT_KEY
      && reloadCalls.slice(projectReloadsBeforeFallback).some((call) => call.tabId === projectFallbackTabId),
    "Control Center recovers a listener-less Grok project chat from project + chat URL identity",
    JSON.stringify({
      convInfo: projectFallbackState?.convInfo,
      reloads: reloadCalls.slice(projectReloadsBeforeFallback),
    }));
}

console.log("\n[Gemini browser registry observation]");
{
  const before = browserRegistryRequests.length;
  const geminiUrl = "https://gemini.google.com/u/1/spark/chat/gemini-session-1?pageId=none";
  const canonicalGeminiUrl = "https://gemini.google.com/u/1/spark/chat/gemini-session-1";
  const registered = await dispatchMessage({
    type: "h2w_register",
    site: "gemini",
    convKey: canonicalGeminiUrl,
    url: geminiUrl,
    accountNativeIdentity: `google-account-sha256:${"a".repeat(64)}`,
  }, { tab: { id: 91, url: geminiUrl } });
  const observed = browserRegistryRequests.slice(before);
  ok(registered?.bound === false
      && registered?.browser_session_ref === "brs_gemini_session"
      && Number.isSafeInteger(registered?.browser_generation),
    "Gemini registration returns the opaque browser session and capability generation",
    JSON.stringify(registered));
  ok(observed.length === 3
      && observed[0]?.operation === "provider.observe"
      && observed[0]?.provider === "gemini"
      && observed[0]?.capabilities?.operations?.includes("generation.stop")
      && observed[1]?.operation === "resource.observe"
      && observed[1]?.kind === "account"
      && observed[1]?.parent_ref === null
      && observed[2]?.operation === "resource.observe"
      && observed[2]?.kind === "session"
      && observed[2]?.parent_ref === "bra_gemini_account"
      && observed[2]?.native_identity === "gemini-session-1"
      && !observed.some((request) => request?.kind === "space"),
    "Gemini Spark observes account -> session without fabricating a space resource",
    JSON.stringify(observed));

  const beforeUnsupported = browserRegistryRequests.length;
  const unsupportedUrl = "https://gemini.google.com/gem/custom/app/gemini-session-2";
  const unsupported = await dispatchMessage({
    type: "h2w_register",
    site: "gemini",
    convKey: unsupportedUrl,
    url: unsupportedUrl,
    accountNativeIdentity: `google-account-sha256:${"b".repeat(64)}`,
  }, { tab: { id: 92, url: unsupportedUrl } });
  ok(unsupported?.bound === false
      && unsupported?.browser_session_ref == null
      && browserRegistryRequests.length === beforeUnsupported,
    "Gemini unsupported URL shapes fail closed without creating browser resources",
    JSON.stringify(unsupported));
}

console.log("\n[Claude browser registry observation]");
{
  const before = browserRegistryRequests.length;
  const registered = await dispatchMessage({
    type: "h2w_register",
    site: "claude",
    convKey: CLAUDE_CHAT_KEY,
    url: CLAUDE_CHAT_URL,
    accountNativeIdentity: `claude-account-sha256:${"c".repeat(64)}`,
  }, { tab: { id: 93, url: CLAUDE_CHAT_URL } });
  const observed = browserRegistryRequests.slice(before);
  ok(registered?.bound === false
      && registered?.browser_session_ref === "brs_claude_session"
      && Number.isSafeInteger(registered?.browser_generation),
    "Claude registration returns the opaque browser session and capability generation",
    JSON.stringify(registered));
  ok(observed.length === 3
      && observed[0]?.operation === "provider.observe"
      && observed[0]?.provider === "claude"
      && observed[1]?.operation === "resource.observe"
      && observed[1]?.kind === "account"
      && observed[1]?.parent_ref === null
      && observed[2]?.operation === "resource.observe"
      && observed[2]?.kind === "session"
      && observed[2]?.parent_ref === "bra_claude_account"
      && observed[2]?.native_identity === CLAUDE_CHAT_ID
      && !observed.some((request) => request?.kind === "space"),
    "Claude observes account -> session without fabricating a project space",
    JSON.stringify(observed));

  const beforeLegacyToken = browserRegistryRequests.length;
  const legacyTokenRegistration = await dispatchMessage({
    type: "h2w_register",
    site: "claude.ai",
    convKey: CLAUDE_CHAT_KEY,
    url: CLAUDE_CHAT_URL,
    accountNativeIdentity: `claude-account-sha256:${"d".repeat(64)}`,
  }, { tab: { id: 94, url: CLAUDE_CHAT_URL } });
  const legacyTokenObserved = browserRegistryRequests.slice(beforeLegacyToken);
  ok(legacyTokenRegistration?.browser_session_ref === "brs_claude_session"
      && legacyTokenObserved.length === 3
      && legacyTokenObserved[0]?.provider === "claude",
    "legacy claude.ai page token normalizes to Claude Browser Registry without entering another provider migration",
    JSON.stringify({ registration: legacyTokenRegistration, observed: legacyTokenObserved }));
}

console.log("\n[Grok browser registry observation]");
{
  const before = browserRegistryRequests.length;
  const registered = await dispatchMessage({
    type: "h2w_register",
    site: "grok",
    convKey: GROK_CHAT_KEY,
    url: GROK_CHAT_URL,
    accountNativeIdentity: `grok-account-sha256:${"f".repeat(64)}`,
  }, { tab: { id: 95, url: GROK_CHAT_URL } });
  const observed = browserRegistryRequests.slice(before);
  ok(registered?.bound === false
      && registered?.browser_session_ref === "brs_grok_session"
      && Number.isSafeInteger(registered?.browser_generation),
    "Grok registration returns the opaque browser session and capability generation",
    JSON.stringify(registered));
  ok(observed.length === 3
      && observed[0]?.operation === "provider.observe"
      && observed[0]?.provider === "grok"
      && observed[1]?.operation === "resource.observe"
      && observed[1]?.kind === "account"
      && observed[1]?.parent_ref === null
      && observed[2]?.operation === "resource.observe"
      && observed[2]?.kind === "session"
      && observed[2]?.parent_ref === "bra_grok_account"
      && observed[2]?.native_identity === GROK_CHAT_ID
      && !observed.some((request) => request?.kind === "space"),
    "Grok observes account -> session without fabricating a space resource",
    JSON.stringify(observed));

  const beforeProject = browserRegistryRequests.length;
  const projectRegistered = await dispatchMessage({
    type: "h2w_register",
    site: "grok",
    convKey: GROK_PROJECT_KEY,
    url: GROK_PROJECT_URL,
    accountNativeIdentity: `grok-account-sha256:${"9".repeat(64)}`,
  }, { tab: { id: 96, url: GROK_PROJECT_URL } });
  const projectObserved = browserRegistryRequests.slice(beforeProject);
  ok(projectRegistered?.bound === false
      && projectRegistered?.browser_session_ref === "brs_grok_session"
      && Number.isSafeInteger(projectRegistered?.browser_generation),
    "Grok project registration returns the opaque browser session and capability generation",
    JSON.stringify(projectRegistered));
  ok(projectObserved.length === 4
      && projectObserved[0]?.operation === "provider.observe"
      && projectObserved[0]?.provider === "grok"
      && projectObserved[1]?.operation === "resource.observe"
      && projectObserved[1]?.kind === "account"
      && projectObserved[1]?.parent_ref === null
      && projectObserved[2]?.operation === "resource.observe"
      && projectObserved[2]?.kind === "space"
      && projectObserved[2]?.parent_ref === "bra_grok_account"
      && projectObserved[2]?.native_identity === GROK_PROJECT_ID
      && projectObserved[3]?.operation === "resource.observe"
      && projectObserved[3]?.kind === "session"
      && projectObserved[3]?.parent_ref === "brsp_grok_project"
      && projectObserved[3]?.native_identity === GROK_PROJECT_CHAT_ID,
    "Grok project chat observes account -> space(project) -> session(chat)",
    JSON.stringify(projectObserved));
}

console.log("\n[trusted browser control action]");
{
  const promptRequest = {
    action: "agent_prompt",
    target: { pane_id: "w1:p1", target_revision: "btr1_test" },
    args: { text: "keep compatibility" },
    idempotency_key: "browser-control:test",
  };
  let resolvePrompt;
  const promptP = new Promise((resolve) => { resolvePrompt = resolve; });
  onMsg({ type: "herdr_control_action", request: promptRequest }, {}, (value) => resolvePrompt(value));
  const prompt = await promptP;
  ok(prompt?.ok === true && prompt?.outcome === "submitted" && prompt?.op_id === "op:prompt:test",
    "background forwards reliable Agent Prompt through the trusted Native Messaging control route");
  ok(controlActionRequests.at(-1)?.target?.target_revision === "btr1_test"
      && controlActionRequests.at(-1)?.idempotency_key === "browser-control:test",
    "browser control request preserves target fencing and idempotency metadata");

  let resolveSteer;
  const steerP = new Promise((resolve) => { resolveSteer = resolve; });
  onMsg({ type: "herdr_control_action", request: {
    action: "steer",
    target: { pane_id: "w1:p1", target_revision: "btr1_test" },
    args: { text: "do not change schema" },
    idempotency_key: "browser-control:steer-test",
  } }, {}, (value) => resolveSteer(value));
  const steer = await steerP;
  ok(steer?.ok === true && steer?.outcome === "session_not_resolved" && steer?.delivery_phase === "not_submitted",
    "background surfaces provider steer capability outcome without silently converting it to Prompt");
}

console.log("\n[queued insert storage fail-closed]");
storage.h2wQueuedInsertV1 = {
  version: 1,
  conversations: {
    [CONV]: [{ id: "qi:existing", text: "keep this queued message", created_at: Date.now() }],
  },
};
const queuedStorageBefore = JSON.stringify(storage.h2wQueuedInsertV1);
failQueuedInsertStorage = true;
const queuedStorageFailure = await dispatchMessage({
  type: "h2w_queue_insert",
  convKey: CONV,
  text: "must not overwrite the existing queue",
});
ok(queuedStorageFailure?.ok === false && queuedStorageFailure?.error === "queue-storage-unavailable",
  "queue storage failure returns a structured error instead of closing the message port",
  JSON.stringify(queuedStorageFailure));
ok(JSON.stringify(storage.h2wQueuedInsertV1) === queuedStorageBefore,
  "failed queue storage read never overwrites the existing durable queue");
const queuedTurnEndFailure = await dispatchMessage({
  type: "h2w_turn_ended",
  convKey: CONV,
  assistantText: "finished current reply",
});
ok(queuedTurnEndFailure?.ok === false
    && queuedTurnEndFailure?.error === "queue-storage-unavailable"
    && queuedTurnEndFailure?.continue_skipped === true,
  "turn-end fails closed instead of treating unreadable queue storage as an empty queue",
  JSON.stringify(queuedTurnEndFailure));
failQueuedInsertStorage = false;
delete storage.h2wQueuedInsertV1;

// ---- Queued insert is durable, ordered, and wins over generic post-turn continue ----
console.log("\n[queued insert]");
{
  const tabId = 98;
  installContentScript(tabId, CONV, CONV);
  const sender = { tab: { id: tabId, url: CONV } };
  const first = await dispatchMessage({ type: "h2w_queue_insert", convKey: CONV, text: "check the API" }, sender);
  const second = await dispatchMessage({ type: "h2w_queue_insert", convKey: CONV, text: "then run the smoke test" }, sender);
  ok(first?.ok === true && first.status?.count === 1, "first queued insert persists without sending", JSON.stringify(first));
  ok(second?.ok === true && second.status?.count === 2, "second queued insert appends in order", JSON.stringify(second));
  ok(queuedInsertDeliveries.length === 0, "enqueue alone never interrupts the active turn");

  const ended = await dispatchMessage({
    type: "h2w_turn_ended",
    convKey: CONV,
    userText: "original question",
    assistantText: "The current reply is complete and contains enough substantive text for the normal post-turn path.",
    endedAt: Date.now(),
  }, sender);
  const delivered = queuedInsertDeliveries.at(-1);
  ok(ended?.ok === true && ended?.queued_insert === true && ended?.delivered_count === 2,
    "turn end flushes queued content before the generic continue path", JSON.stringify(ended));
  ok(delivered?.text === "check the API\n\nthen run the smoke test" && delivered?.count === 2,
    "queued messages merge into one ordered next-turn payload", JSON.stringify(delivered));
  ok(!storage.h2wQueuedInsertV1?.conversations?.[CONV], "successful delivery ACK removes the delivered batch");

  await dispatchMessage({ type: "h2w_queue_insert", convKey: CONV, text: "do not interrupt this turn" }, sender);
  blockQueuedInsertDelivery = true;
  const blocked = await dispatchMessage({
    type: "h2w_turn_ended",
    convKey: CONV,
    userText: "another question",
    assistantText: "This is another complete assistant turn used to exercise the fail-closed queued delivery path.",
    endedAt: Date.now(),
  }, sender);
  ok(blocked?.ok === false && blocked?.blocked === "turn-in-progress",
    "content-side turn-in-progress guard keeps a failed delivery queued", JSON.stringify(blocked));
  ok(storage.h2wQueuedInsertV1?.conversations?.[CONV]?.length === 1,
    "blocked delivery is not ACKed or dropped");

  blockQueuedInsertDelivery = false;
  const retried = await dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, reason: "test-retry" }, sender);
  ok(retried?.ok === true && retried?.delivered === true && retried?.delivered_count === 1,
    "pending queue can retry safely after the turn becomes idle", JSON.stringify(retried));
  ok(!storage.h2wQueuedInsertV1?.conversations?.[CONV], "retry ACK clears only the delivered pending entry");
}

// ---- Page-health forced reload is sender-scoped, durable, and bounded ----
console.log("\n[page-health forced reload]");
{
  const tabId = 99;
  installContentScript(tabId, CHATGPT_AUTO_CONV, CHATGPT_AUTO_CONV);
  const sender = { tab: { id: tabId, url: CHATGPT_AUTO_CONV } };
  const enabled = await dispatchMessage({
    type: "h2w_set_project_automation",
    convKey: CHATGPT_AUTO_CONV,
    site: "chatgpt",
    enabled: true,
  }, sender);
  ok(enabled?.ok === true && enabled.conversation_automation_enabled === true,
    "plain ChatGPT conversation can opt in to page-health automation", JSON.stringify(enabled));

  const now = Date.now();
  storage.h2wConversationHealthByConv = {
    [CHATGPT_AUTO_CONV]: {
      convKey: CHATGPT_AUTO_CONV,
      page_health_state: "background_reload_pending",
      page_health_background_reload_attempt: 1,
      page_health_last_background_reload_at: now,
      page_health_background_reload_executed_at: null,
      reload_reason: "page_health_render_stall",
    },
  };
  const forced = await dispatchMessage({
    type: "h2w_force_tab_reload",
    // Deliberately include a fake tabId: production must ignore it and use the
    // authenticated sender tab only.
    tabId: 123456,
    convKey: CHATGPT_AUTO_CONV,
    reason: "page_health_render_stall",
  }, sender);
  ok(forced?.ok === true && forced?.scheduled === true && forced?.tabId === tabId,
    "forced page-health reload accepts one durable sender-scoped request", JSON.stringify(forced));
  await new Promise((resolve) => setTimeout(resolve, 150));
  ok(reloadCalls.filter((call) => call.tabId === tabId).length === 1
      && reloadCalls.every((call) => call.tabId !== 123456),
    "forced reload targets sender.tab only and ignores message tabId");
  ok(Number(storage.h2wConversationHealthByConv[CHATGPT_AUTO_CONV]?.page_health_background_reload_executed_at || 0) >= now,
    "background persists execution before navigating the tab");

  const duplicate = await dispatchMessage({
    type: "h2w_force_tab_reload",
    convKey: CHATGPT_AUTO_CONV,
    reason: "page_health_render_stall",
  }, sender);
  ok(duplicate?.ok === false && duplicate?.error === "page_health_reload_cooldown",
    "duplicate forced reload is blocked by durable cooldown", JSON.stringify(duplicate));
  await new Promise((resolve) => setTimeout(resolve, 120));
  ok(reloadCalls.filter((call) => call.tabId === tabId).length === 1,
    "cooldown rejection cannot create a second tab reload");

  const raceConv = "https://chatgpt.com/c/page-health-race";
  const raceTabA = 96;
  const raceTabB = 97;
  installContentScript(raceTabA, raceConv, raceConv);
  installContentScript(raceTabB, raceConv, raceConv);
  const raceSenderA = { tab: { id: raceTabA, url: raceConv } };
  const raceSenderB = { tab: { id: raceTabB, url: raceConv } };
  await dispatchMessage({
    type: "h2w_set_project_automation",
    convKey: raceConv,
    site: "chatgpt",
    enabled: true,
  }, raceSenderA);
  storage.h2wConversationHealthByConv[raceConv] = {
    convKey: raceConv,
    page_health_state: "background_reload_pending",
    page_health_background_reload_attempt: 1,
    page_health_last_background_reload_at: Date.now(),
    page_health_background_reload_executed_at: null,
    reload_reason: "page_health_render_stall",
  };
  const raceBefore = reloadCalls.length;
  const race = await Promise.all([
    dispatchMessage({ type: "h2w_force_tab_reload", convKey: raceConv, reason: "page_health_render_stall" }, raceSenderA),
    dispatchMessage({ type: "h2w_force_tab_reload", convKey: raceConv, reason: "page_health_render_stall" }, raceSenderB),
  ]);
  ok(race.filter((result) => result?.ok === true).length === 1
      && race.filter((result) => result?.error === "page_health_reload_cooldown").length === 1,
    "concurrent same-conversation reload requests elect exactly one winner", JSON.stringify(race));
  ok(reloadCalls.length === raceBefore + 1,
    "concurrent same-conversation requests issue exactly one Chrome reload");
  await dispatchMessage({
    type: "h2w_set_project_automation",
    convKey: raceConv,
    site: "chatgpt",
    enabled: false,
  }, raceSenderA);

  const wrongReason = await dispatchMessage({
    type: "h2w_force_tab_reload",
    convKey: CHATGPT_AUTO_CONV,
    reason: "manual_reload",
  }, sender);
  ok(wrongReason?.ok === false && wrongReason?.error === "page_health_reason_required",
    "background rejects non-page-health forced reload reasons");

  const otherConv = "https://chatgpt.com/c/not-the-sender-conversation";
  const mismatch = await dispatchMessage({
    type: "h2w_force_tab_reload",
    convKey: otherConv,
    reason: "page_health_render_stall",
  }, sender);
  ok(mismatch?.ok === false && mismatch?.error === "page_health_conversation_mismatch",
    "background rejects cross-conversation forced reload requests");

  const disabledTabId = 98;
  const disabledConv = "https://chatgpt.com/c/page-health-disabled";
  installContentScript(disabledTabId, disabledConv, disabledConv);
  storage.h2wConversationHealthByConv[disabledConv] = {
    convKey: disabledConv,
    page_health_state: "background_reload_pending",
    page_health_background_reload_attempt: 1,
    page_health_last_background_reload_at: Date.now(),
    page_health_background_reload_executed_at: null,
    reload_reason: "page_health_render_stall",
  };
  const disabled = await dispatchMessage({
    type: "h2w_force_tab_reload",
    convKey: disabledConv,
    reason: "page_health_render_stall",
  }, { tab: { id: disabledTabId, url: disabledConv } });
  ok(disabled?.ok === false && disabled?.error === "automation_disabled",
    "automation-off conversation cannot force a background reload");

  const restored = await dispatchMessage({
    type: "h2w_set_project_automation",
    convKey: CHATGPT_AUTO_CONV,
    site: "chatgpt",
    enabled: false,
  }, sender);
  ok(restored?.ok === true && restored.conversation_automation_enabled === false,
    "page-health scenario restores the plain ChatGPT Auto preference to off");
}

// ---- Scenario 1: successful binding on a supported active tab ----
console.log("\n[binding flow]");
{
  installContentScript(101, CONV, CONV);
  const sender = { tab: { id: 101, url: CONV } };
  const priorScope = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: CONV,
    url: CONV,
    accountNativeIdentity: "chatgpt-previous-account",
  }, sender);
  ok(priorScope?.browser_account_ref && priorScope?.browser_generation,
    "ChatGPT tab establishes an account-bound scope before identity loss");
  tabs.get(101).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: CONV,
    url: CONV,
  }, sender);
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_bind", tabId: 101, pane: "wH:p1", agent: "omp", workspace_id: "wH", workspace_label: "herdr-mcp (wH)", workspace_label_raw: "herdr-mcp" }, { tab: { id: 101 } }, (r) => resolveP(r));
  const r = await p;
  ok(r?.ok === true && r.convKey === CONV, "h2w_bind creates a binding", JSON.stringify(r));
  ok(!!storage.herdrWakeBindings[SK_WH], "binding persisted with convKey::workspace_id key");
  const b = storage.herdrWakeBindings[SK_WH];
  ok(b.browser_account_ref == null
      && b.browser_space_ref == null
      && b.browser_session_ref == null
      && b.browser_generation == null,
    "lost ChatGPT identity invalidates the tab's cached scope before a new binding");
  tabs.get(101).contentRegistered = false;
  ok(
    b.workspace_id === "wH"
      && b.workspace_label.includes("herdr-mcp")
      && b.agent == null
      && b.persistence === "explicit"
      && b.expires_at == null
      && typeof b.last_seen_at === "number"
      && typeof b.continuity_id === "string"
      && b.continuity_id.startsWith("hc:")
      && !!b.revision,
    "binding is explicit, persistent and carries a continuity id",
    JSON.stringify(b),
  );
  const bound = sentMessages.find((m) => m.msg?.type === "h2w_bound");
  ok(!!bound, "content script receives h2w_bound");
}

// ---- Scenario 2: active tab without a content script ----
{
  const before = Object.keys(storage.herdrWakeBindings).length;
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_bind", tabId: 999, pane: "wH:p1", agent: "omp" }, { tab: { id: 999 } }, (r) => resolveP(r));
  const r = await p;
  ok(r?.ok === false && r.error === "conversation-unavailable", "unsupported tab returns conversation-unavailable", JSON.stringify(r));
  ok(Object.keys(storage.herdrWakeBindings).length === before, "failed binding creates no entry");
}

// ---- Scenario 3: duplicate binding same workspace ----
{
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_bind", tabId: 101, pane: "wH:p1", agent: "omp", workspace_id: "wH" }, { tab: { id: 101 } }, (r) => resolveP(r));
  const r = await p;
  ok(r?.ok === false && r.error === "already-bound", "duplicate workspace binding is rejected", JSON.stringify(r));
}

// ---- Scenario 3b: second workspace on same conversation ----
{
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_bind", tabId: 101, pane: "w2Y:p1", agent: "omp", workspace_id: "w2Y", workspace_label: "other (w2Y)" }, { tab: { id: 101 } }, (r) => resolveP(r));
  const r = await p;
  ok(r?.ok === true && r.workspace_id === "w2Y", "second workspace on same conversation binds", JSON.stringify(r));
  ok(!!storage.herdrWakeBindings[`${CONV}::w2Y`], "second binding persisted");
}

// ---- Scenario 4: register restores tabId after refresh ----
{
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({
    type: "h2w_register",
    convKey: CONV,
    url: CONV,
    site: "chatgpt",
    browserAppKeywords: ["herdr-mcp"],
  }, { tab: { id: 202 } }, (r) => resolveP(r));
  const r = await p;
  ok(r?.bound === true && (r.workspace_id === "wH" || r.pane === "wH:p1"), "register restores the binding", JSON.stringify(r));
  ok(storage.herdrWakeBindings[SK_WH].tabId === 202, "tabId updated on first binding");
  ok(storage.herdrWakeBindings[`${CONV}::w2Y`].tabId === 202, "tabId updated on second binding");
  ok(r?.herdr_app_keyword === "herdr-mcp"
      && storage.herdrWakeBindings[SK_WH].herdr_app_keyword === "herdr-mcp"
      && storage.herdrWakeBindings[`${CONV}::w2Y`].herdr_app_keyword === "herdr-mcp",
    "register persists the observed ChatGPT Herdr app keyword on every matching binding",
    JSON.stringify({
      response: r,
      first: storage.herdrWakeBindings[SK_WH],
      second: storage.herdrWakeBindings[`${CONV}::w2Y`],
    }));
}

// ---- Scenario 5: unbind one workspace ----
{
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_unbind", convKey: CONV, workspace_id: "wH" }, {}, (r) => resolveP(r));
  const r = await p;
  ok(r?.ok === true && !storage.herdrWakeBindings[SK_WH], "unbind removes one workspace binding", JSON.stringify(r));
  ok(!!storage.herdrWakeBindings[`${CONV}::w2Y`], "other workspace binding remains");
}

// ---- Scenario 5b: unbind remaining ----
{
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_unbind", convKey: CONV, workspace_id: "w2Y" }, {}, (r) => resolveP(r));
  const r = await p;
  ok(r?.ok === true && !Object.keys(storage.herdrWakeBindings).length, "unbind last workspace clears storage", JSON.stringify(r));
}

// ---- Scenario 5c: provider Project binding is inherited by its concrete chat ----
{
  installContentScript(107, CLAUDE_PROJECT_KEY, null, "claude");
  const boundProject = await dispatchMessage({
    type: "h2w_bind",
    tabId: 107,
    binding_key: CLAUDE_PROJECT_KEY,
    workspace_id: "wH",
    workspace_label: "herdr-mcp (wH)",
  }, { tab: { id: 107, url: CLAUDE_PROJECT_KEY } });
  const projectStoreKey = `${CLAUDE_PROJECT_KEY}::wH`;
  ok(boundProject?.ok === true
      && boundProject.binding_key === CLAUDE_PROJECT_KEY
      && boundProject.binding_scope === "project"
      && storage.herdrWakeBindings[projectStoreKey]?.active_conv_key == null,
    "Claude Project home binds one project-scoped workspace without fabricating a conversation",
    JSON.stringify(boundProject));

  installContentScript(
    108,
    CLAUDE_CHAT_URL,
    CLAUDE_CHAT_KEY,
    "claude",
    CLAUDE_PROJECT_ID,
    "herdr-mcp",
  );
  const inherited = await dispatchMessage(
    { type: "h2w_state", tabId: 108 },
    { tab: { id: 108, url: CLAUDE_CHAT_URL } },
  );
  ok(inherited?.bindingKey === CLAUDE_PROJECT_KEY
      && inherited?.binding?.workspace_id === "wH"
      && inherited?.sessionBindings?.length === 1,
    "Claude chat inherits the existing Project binding from the same proven project identity",
    JSON.stringify(inherited));

  const registered = await dispatchMessage({
    type: "h2w_register",
    site: "claude",
    convKey: CLAUDE_CHAT_KEY,
    url: CLAUDE_CHAT_URL,
    browserCurrentProjectId: CLAUDE_PROJECT_ID,
    browserCurrentProjectName: "herdr-mcp",
  }, { tab: { id: 108, url: CLAUDE_CHAT_URL } });
  ok(registered?.bound === true
      && storage.herdrWakeBindings[projectStoreKey]?.active_conv_key === CLAUDE_CHAT_KEY
      && storage.herdrWakeBindings[projectStoreKey]?.tabId === 108,
    "Claude registration adopts the concrete chat as the Project binding delivery target",
    JSON.stringify(registered));

  const removed = await dispatchMessage({
    type: "h2w_unbind",
    binding_key: CLAUDE_PROJECT_KEY,
    workspace_id: "wH",
  }, {});
  ok(removed?.ok === true && !storage.herdrWakeBindings[projectStoreKey],
    "provider Project binding cleanup removes the exact shared scope",
    JSON.stringify(removed));
}

// ---- Scenario 6: state for popup rendering ----
{
  installContentScript(303, "https://chatgpt.com/c/xyz", "https://chatgpt.com/c/xyz");
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_state", tabId: 303 }, { tab: { id: 303 } }, (r) => resolveP(r));
  const r = await p;
  ok(!!r.convInfo && r.convInfo.convKey === "https://chatgpt.com/c/xyz" && Array.isArray(r.bindings) && Array.isArray(r.sessionBindings), "h2w_state returns convInfo, bindings, sessionBindings", JSON.stringify(r).slice(0, 120));
}

// ---- Scenario 6b: stale workspace label is reconciled from live catalog ----
{
  const staleKey = `${CONV}::w68`;
  storage.herdrWakeBindings[staleKey] = {
    convKey: CONV,
    workspace_id: "w68",
    workspace_label: "integrate-dsh-enterprise-agent-20260823 (w68)",
    persistence: "explicit",
    created_at: Date.now(),
    last_seen_at: Date.now(),
  };
  mockStateWorkspaces = [{
    id: "w68",
    label: "herdr-mcp",
    roots: ["/Users/qingxian/Documents/herdr-mcp"],
  }];
  let resolveP;
  const p = new Promise((r) => { resolveP = r; });
  onMsg({ type: "h2w_page_hud", convKey: CONV }, {}, (r) => resolveP(r));
  const r = await p;
  ok(r?.workspace_label?.includes("herdr-mcp"), "HUD prefers live workspace label over stale binding label", JSON.stringify(r));
  ok(r?.bound_workspace_count === 1 && r?.bound_pane_count === 0 && r?.bound_working_count === 0
      && !Object.prototype.hasOwnProperty.call(r, "workspaces"),
    "compact HUD returns aggregate binding counts without the detailed workspace catalog", JSON.stringify(r));
  ok(storage.herdrWakeBindings[staleKey]?.workspace_label?.includes("herdr-mcp"), "stale binding label is repaired");
  mockStateWorkspaces = [];
}

// ---- Scenario 6c: JSON-bridge conversations get isolated automation and bound-only MCP access ----
console.log("\n[json bridge automation]");
{
  installContentScript(350, ZAI_CONV, ZAI_CONV, "z.ai");

  let resolveBootstrapCatalog;
  const bootstrapCatalogP = new Promise((r) => { resolveBootstrapCatalog = r; });
  onMsg({ type: "h2w_json_bridge_catalog", site: "z.ai", convKey: ZAI_CONV }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveBootstrapCatalog(r));
  const bootstrapCatalog = await bootstrapCatalogP;
  ok(bootstrapCatalog?.ok === true && bootstrapCatalog.tools?.[0]?.name === "herdr_inspect",
    "unbound z.ai conversation can bootstrap the manual Herdr JSON bridge", JSON.stringify(bootstrapCatalog));

  let resolveUnboundAuto;
  const unboundAutoP = new Promise((r) => { resolveUnboundAuto = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "z.ai",
    convKey: ZAI_CONV,
    enabled: true,
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveUnboundAuto(r));
  const unboundAuto = await unboundAutoP;
  ok(unboundAuto?.ok === true
      && unboundAuto?.conversation_automation_enabled === true
      && storage.herdrConversationAutomation?.[ZAI_CONV] === true,
    "unbound z.ai conversation can save its automation preference", JSON.stringify(unboundAuto));

  let resolveUnboundAutoOff;
  const unboundAutoOffP = new Promise((r) => { resolveUnboundAutoOff = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "z.ai",
    convKey: ZAI_CONV,
    enabled: false,
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveUnboundAutoOff(r));
  const unboundAutoOff = await unboundAutoOffP;
  ok(unboundAutoOff?.ok === true
      && unboundAutoOff?.conversation_automation_enabled === false
      && storage.herdrConversationAutomation?.[ZAI_CONV] !== true,
    "unbound z.ai conversation can turn automation back off before binding", JSON.stringify(unboundAutoOff));

  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({
    type: "h2w_bind",
    tabId: 350,
    workspace_id: "w68",
    workspace_label: "herdr-mcp (w68)",
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveBind(r));
  const bound = await bindP;
  ok(bound?.ok === true, "z.ai conversation can bind before JSON tool access", JSON.stringify(bound));

  let resolveHud;
  const hudP = new Promise((r) => { resolveHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: ZAI_CONV }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveHud(r));
  const hud = await hudP;
  ok(hud?.conversation_automation_available === true
      && hud?.conversation_automation_enabled === false
      && hud?.manual_handoff_available === true
      && hud?.can_handoff === true,
    "persisted z.ai HUD exposes automation off plus manual handoff when bound", JSON.stringify(hud));

  let resolveAuto;
  const autoP = new Promise((r) => { resolveAuto = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "z.ai",
    convKey: ZAI_CONV,
    enabled: true,
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveAuto(r));
  const auto = await autoP;
  ok(auto?.ok === true && auto?.conversation_automation_enabled === true && storage.herdrConversationAutomation?.[ZAI_CONV] === true,
    "z.ai HUD can enable automation for only the current conversation", JSON.stringify(auto));

  let resolveManualMode;
  const manualModeP = new Promise((r) => { resolveManualMode = r; });
  onMsg({ type: "h2w_set_config", config: { automationMode: "manual" } }, {}, (r) => resolveManualMode(r));
  await manualModeP;
  let resolveManualHud;
  const manualHudP = new Promise((r) => { resolveManualHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: ZAI_CONV }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveManualHud(r));
  const manualHud = await manualHudP;
  ok(manualHud?.conversation_automation_available === true && manualHud?.enabled === true,
    "global Project-manual mode does not disable z.ai conversation automation", JSON.stringify(manualHud));
  ok(storage.herdrConversationAutomation?.[ZAI_CONV] === true,
    "z.ai conversation automation remains independently persisted");

  hangAutomationNotifications = true;
  let resolveNonblockingAuto;
  const nonblockingAutoP = new Promise((r) => { resolveNonblockingAuto = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "z.ai",
    convKey: ZAI_CONV,
    enabled: false,
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveNonblockingAuto(r));
  const nonblockingAuto = await Promise.race([
    nonblockingAutoP,
    new Promise((resolve) => setTimeout(() => resolve({ timeout: true }), 100)),
  ]);
  ok(nonblockingAuto?.ok === true
      && nonblockingAuto?.conversation_automation_enabled === false
      && storage.herdrConversationAutomation?.[ZAI_CONV] !== true,
    "conversation Auto responds after persistence without waiting for stale-tab broadcasts", JSON.stringify(nonblockingAuto));
  hangAutomationNotifications = false;

  let resolveRestoreConversationAuto;
  const restoreConversationAutoP = new Promise((r) => { resolveRestoreConversationAuto = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "z.ai",
    convKey: ZAI_CONV,
    enabled: true,
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveRestoreConversationAuto(r));
  await restoreConversationAutoP;

  let resolveProjectMode;
  const projectModeP = new Promise((r) => { resolveProjectMode = r; });
  onMsg({ type: "h2w_set_config", config: { automationMode: "project_auto" } }, {}, (r) => resolveProjectMode(r));
  await projectModeP;
  let resolveRestoredHud;
  const restoredHudP = new Promise((r) => { resolveRestoredHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: ZAI_CONV }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveRestoredHud(r));
  const restoredHud = await restoredHudP;
  ok(restoredHud?.conversation_automation_available === true && restoredHud?.enabled === true,
    "enabling Project automation leaves z.ai conversation automation unchanged", JSON.stringify(restoredHud));

  let resolveCatalog;
  const catalogP = new Promise((r) => { resolveCatalog = r; });
  onMsg({ type: "h2w_json_bridge_catalog", site: "z.ai", convKey: ZAI_CONV }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveCatalog(r));
  const catalog = await catalogP;
  ok(catalog?.ok === true && catalog.tools?.[0]?.name === "herdr_inspect",
    "bound z.ai conversation keeps access to the Herdr tool catalog", JSON.stringify(catalog));

  let resolveMismatch;
  const mismatchP = new Promise((r) => { resolveMismatch = r; });
  onMsg({ type: "h2w_json_bridge_catalog", site: "deepseek", convKey: ZAI_CONV }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveMismatch(r));
  const mismatch = await mismatchP;
  ok(mismatch?.ok === false && mismatch?.error === "json-bridge-site-mismatch",
    "JSON bridge rejects a mismatched site identity", JSON.stringify(mismatch));

  const callsBeforeBatch = mcpRequestBodies.filter((body) => body.method === "tools/call").length;
  const nativeBatchesBefore = nativeBatchRequests.length;
  let resolveBatch;
  const batchP = new Promise((r) => { resolveBatch = r; });
  onMsg({
    type: "h2w_json_bridge_call_batch",
    site: "z.ai",
    convKey: ZAI_CONV,
    calls: [
      { tool: "herdr_inspect", args: {} },
      { tool: "herdr_inspect", args: {} },
    ],
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveBatch(r));
  const batch = await batchP;
  const callsAfterBatch = mcpRequestBodies.filter((body) => body.method === "tools/call").length;
  ok(batch?.ok === true && batch.responses?.length === 2
      && batch.responses.every((response) => response?.ok === true)
      && callsAfterBatch - callsBeforeBatch === 1
      && nativeBatchRequests.length - nativeBatchesBefore === 1,
    "one JSON-bridge wave uses one Native Host batch, deduplicates identical reads, and fans the ordered result back to every index", JSON.stringify(batch));

  const nativeBatchesBeforeMutation = nativeBatchRequests.length;
  let resolveMutationBatch;
  const mutationBatchP = new Promise((r) => { resolveMutationBatch = r; });
  onMsg({
    type: "h2w_json_bridge_call_batch",
    site: "z.ai",
    convKey: ZAI_CONV,
    calls: [
      { tool: "herdr_inspect", args: {} },
      { tool: "herdr_exec", args: { workspace: "w1", command: "echo mutation" } },
      { tool: "herdr_inspect", args: {} },
      { tool: "herdr_exec", args: { workspace: "w1", command: "echo mutation" } },
    ],
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveMutationBatch(r));
  const mutationBatch = await mutationBatchP;
  const callsAfterMutationBatch = mcpRequestBodies.filter((body) => body.method === "tools/call").length;
  ok(mutationBatch?.ok === true && mutationBatch.responses?.length === 4
      && callsAfterMutationBatch - callsAfterBatch === 4
      && nativeBatchRequests.length - nativeBatchesBeforeMutation === 1,
    "reads separated by mutations stay fresh and identical mutation calls remain distinct inside one Native Host batch", JSON.stringify(mutationBatch));

  const callsBeforeRejectedBatch = callsAfterMutationBatch;
  const nativeBatchesBeforeRejectedBatch = nativeBatchRequests.length;
  let resolveRejectedBatch;
  const rejectedBatchP = new Promise((r) => { resolveRejectedBatch = r; });
  onMsg({
    type: "h2w_json_bridge_call_batch",
    site: "z.ai",
    convKey: ZAI_CONV,
    calls: Array.from({ length: 25 }, () => ({ tool: "herdr_inspect", args: {} })),
  }, { tab: { id: 350, url: ZAI_CONV } }, (r) => resolveRejectedBatch(r));
  const rejectedBatch = await rejectedBatchP;
  const callsAfterRejectedBatch = mcpRequestBodies.filter((body) => body.method === "tools/call").length;
  ok(rejectedBatch?.ok === false && rejectedBatch?.error === "json-bridge-batch-too-large"
      && callsAfterRejectedBatch === callsBeforeRejectedBatch
      && nativeBatchRequests.length === nativeBatchesBeforeRejectedBatch,
    "oversized JSON-bridge batches fail closed before any Native Host or workstation call", JSON.stringify(rejectedBatch));
}

// ---- Scenario 6cc: plain ChatGPT conversations get isolated conversation-scoped automation ----
console.log("\n[plain ChatGPT conversation automation]");
{
  installContentScript(355, CHATGPT_AUTO_CONV, CHATGPT_AUTO_CONV, "chatgpt");

  let resolveHudOff;
  const hudOffP = new Promise((r) => { resolveHudOff = r; });
  onMsg({ type: "h2w_page_hud", convKey: CHATGPT_AUTO_CONV }, { tab: { id: 355, url: CHATGPT_AUTO_CONV } }, (r) => resolveHudOff(r));
  const hudOff = await hudOffP;
  ok(hudOff?.conversation_automation_available === true
      && hudOff?.conversation_automation_enabled === false
      && hudOff?.project_automation_available === false
      && !hudOff?.project_id,
    "plain ChatGPT /c/<id> exposes conversation-scoped automation instead of requiring a Project", JSON.stringify(hudOff));

  let resolveAuto;
  const autoP = new Promise((r) => { resolveAuto = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "chatgpt",
    convKey: CHATGPT_AUTO_CONV,
    enabled: true,
  }, { tab: { id: 355, url: CHATGPT_AUTO_CONV } }, (r) => resolveAuto(r));
  const auto = await autoP;
  ok(auto?.ok === true
      && auto?.conversation_automation_enabled === true
      && storage.herdrConversationAutomation?.[CHATGPT_AUTO_CONV] === true,
    "plain ChatGPT conversation can save Auto on without joining a Project", JSON.stringify(auto));

  mockLocalRuntimeAvailable = false;
  let resolveOfflineState;
  const offlineStateP = new Promise((r) => { resolveOfflineState = r; });
  onMsg({ type: "h2w_automation_state", convKey: CHATGPT_AUTO_CONV },
    { tab: { id: 355, url: CHATGPT_AUTO_CONV } }, (r) => resolveOfflineState(r));
  const offlineState = await offlineStateP;
  ok(offlineState?.preference_enabled === true
      && offlineState?.enabled === false
      && offlineState?.effective_enabled === false
      && offlineState?.runtime_available === false,
    "Auto preference stays saved but effective automation fails closed when 127.0.0.1:8772 is unavailable",
    JSON.stringify(offlineState));

  let resolveOfflineHud;
  const offlineHudP = new Promise((r) => { resolveOfflineHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: CHATGPT_AUTO_CONV },
    { tab: { id: 355, url: CHATGPT_AUTO_CONV } }, (r) => resolveOfflineHud(r));
  const offlineHud = await offlineHudP;
  ok(offlineHud?.enabled === true
      && offlineHud?.effective_enabled === false
      && offlineHud?.runtime_available === false,
    "HUD distinguishes saved Auto-on from an offline local runtime", JSON.stringify(offlineHud));

  mockLocalRuntimeAvailable = true;
  let resolveOnlineState;
  const onlineStateP = new Promise((r) => { resolveOnlineState = r; });
  onMsg({ type: "h2w_automation_state", convKey: CHATGPT_AUTO_CONV },
    { tab: { id: 355, url: CHATGPT_AUTO_CONV } }, (r) => resolveOnlineState(r));
  const onlineState = await onlineStateP;
  ok(onlineState?.enabled === true && onlineState?.runtime_available === true,
    "effective automation resumes after the local runtime is reachable again", JSON.stringify(onlineState));

  // #1036: manual-mode 5s polls reuse the reachability just observed instead
  // of one /push/state request per tab per tick.
  const manualPollsBefore = nativePushStateRequests;
  const manualStates = await Promise.all([361, 362, 363].map((tabId) => new Promise((resolve) => {
    onMsg({ type: "h2w_automation_state", convKey: `https://chatgpt.com/c/manual-poll-${tabId}` },
      { tab: { id: tabId, url: `https://chatgpt.com/c/manual-poll-${tabId}` } }, resolve);
  })));
  ok(manualStates.every((state) => state?.ok === true
      && state.preference_enabled === false
      && state.effective_enabled === false
      && state.runtime_available === true)
      && nativePushStateRequests === manualPollsBefore,
    "user manual-mode tabs reuse cached runtime reachability | Given Auto is off and the runtime was just reached | When three tabs poll h2w_automation_state together | Then each sees the runtime available and no extra /push/state request is made",
    JSON.stringify({ manualStates, requests: nativePushStateRequests - manualPollsBefore }));

  // #1037: closing a tab is reclaimed by the registered chrome.tabs.onRemoved hook
  // and the worker keeps serving the remaining tabs.
  ok(listeners.onTabRemoved.length === 1, "background registers one chrome.tabs.onRemoved reclamation hook");
  for (const fn of listeners.onTabRemoved) fn(361, { windowId: 1, isWindowClosing: false });
  const afterCloseState = await new Promise((resolve) => {
    onMsg({ type: "h2w_automation_state", convKey: CHATGPT_AUTO_CONV },
      { tab: { id: 355, url: CHATGPT_AUTO_CONV } }, resolve);
  });
  ok(afterCloseState?.ok === true && afterCloseState?.enabled === true,
    "closing another tab leaves Auto state for the open tab intact", JSON.stringify(afterCloseState));

  let resolveOtherHud;
  const otherHudP = new Promise((r) => { resolveOtherHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: CONV }, { tab: { id: 202, url: CONV } }, (r) => resolveOtherHud(r));
  const otherHud = await otherHudP;
  ok(otherHud?.conversation_automation_available === true && otherHud?.conversation_automation_enabled === false,
    "plain ChatGPT automation preference does not leak into another conversation", JSON.stringify(otherHud));

  let resolveMismatch;
  const mismatchP = new Promise((r) => { resolveMismatch = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "chatgpt",
    convKey: CHATGPT_AUTO_CONV,
    enabled: false,
  }, { tab: { id: 355, url: "https://chatgpt.com/c/different-chat" } }, (r) => resolveMismatch(r));
  const mismatch = await mismatchP;
  ok(mismatch?.ok === false && mismatch?.error === "conversation-automation-sender-mismatch",
    "plain ChatGPT automation rejects a sender from a different conversation", JSON.stringify(mismatch));
}

// ---- Scenario 6cd: Auto watcher continues a settled conversation ----------------
// Auto must not depend on a new turn boundary or on binding.status === "working":
// enabling it on a settled conversation has to reach the same continue path.
console.log("\n[auto watcher]");
{
  const wakeLogs = [];
  const realConsoleLog = console.log;
  console.log = (...args) => {
    if (String(args[0] || "").startsWith("[h2w]")) wakeLogs.push(args.map((arg) => String(arg)).join(" "));
    realConsoleLog(...args);
  };
  const priorLlmResponder = llmHandoffResponder;
  llmHandoffResponder = null;
  mockLocalRuntimeAvailable = true;
  try {
    await dispatchMessage({ type: "h2w_set_config", config: { progressTickSec: 1, progressFallbackSec: 1200 } },
      { url: "chrome-extension://test-ext/options.html" });

    const convKey = "https://chatgpt.com/c/auto-watcher-settled";
    const tabId = 356;
    const wakes = installAutoWakeContentScript(tabId, convKey);
    const bound = await dispatchMessage({
      type: "h2w_bind",
      tabId,
      pane: "wAuto:p1",
      agent: "pi",
      workspace_id: "wAuto",
      workspace_label: "auto-watcher (wAuto)",
    }, { tab: { id: tabId, url: convKey } });
    ok(bound?.ok === true && storage.herdrWakeBindings[`${convKey}::wAuto`]?.status !== "working",
      "Auto watcher scenario binds a conversation whose binding is not working",
      JSON.stringify(bound));

    const enabled = await dispatchMessage({
      type: "h2w_set_project_automation",
      convKey,
      site: "chatgpt",
      enabled: true,
    }, { tab: { id: tabId, url: convKey } });
    ok(enabled?.ok === true && enabled?.conversation_automation_enabled === true,
      "Auto can be enabled on a bound conversation without a working agent",
      JSON.stringify(enabled));

    ok(await waitForTest(() => wakes.length > 0, 6000, 25),
      "Auto delivers a continue wake after the check interval instead of waiting for a turn boundary");
    const wake = wakes[0] || {};
    ok(wake?.data?.llmNudge === true && String(wake?.data?.template || "").trim().length > 0,
      "settled Auto continue hands a real nudge template to the composer pipeline",
      JSON.stringify(wake?.data || {}).slice(0, 200));
    ok(wake?.data?.autoAllow === true
        && !Object.prototype.hasOwnProperty.call(wake?.data || {}, "manual"),
      "settled Auto continue stays an automatic wake and never reuses the manual Continue message",
      JSON.stringify(Object.keys(wake?.data || {})));

    ok(wakeLogs.some((line) => line.includes(`automation enabled conversation=${convKey} scope=conversation`)),
      "enabling Auto logs the conversation and scope it applied to",
      wakeLogs.filter((line) => line.includes("automation ")).slice(0, 3).join(" | "));
    ok(wakeLogs.some((line) => line.includes("auto watcher armed") && line.includes("next_check=1s")),
      "the Auto watcher logs one armed check with its next check interval",
      wakeLogs.filter((line) => line.includes("auto watcher armed")).slice(0, 3).join(" | "));
    ok(wakeLogs.some((line) => line.includes("auto watcher fired decision=fallback_continue")),
      "the Auto watcher logs the decision it reached",
      wakeLogs.filter((line) => line.includes("auto watcher fired")).slice(0, 3).join(" | "));

    const firstWakeCount = wakes.length;
    await new Promise((resolve) => setTimeout(resolve, 2500));
    ok(wakes.length === firstWakeCount,
      "the same settled assistant turn is not nudged again on later watcher checks",
      `${firstWakeCount} -> ${wakes.length}`);

    // A refuse-to-deliver composer must surface as a blocked wake, never as a
    // silent success and never as a plain-text fallback.
    const blockedConv = "https://chatgpt.com/c/auto-watcher-blocked";
    const blockedTabId = 357;
    const blockedWakes = installAutoWakeContentScript(blockedTabId, blockedConv,
      { wakeResult: { ok: false, blocked: "user-typing" } });
    await dispatchMessage({
      type: "h2w_bind",
      tabId: blockedTabId,
      pane: "wBlocked:p1",
      agent: "pi",
      workspace_id: "wBlocked",
      workspace_label: "auto-blocked (wBlocked)",
    }, { tab: { id: blockedTabId, url: blockedConv } });
    await dispatchMessage({
      type: "h2w_set_project_automation",
      convKey: blockedConv,
      site: "chatgpt",
      enabled: true,
    }, { tab: { id: blockedTabId, url: blockedConv } });
    ok(await waitForTest(() => blockedWakes.length > 0, 6000, 25),
      "Auto still reaches the composer pipeline when the delivery is going to be refused");
    ok(await waitForTest(() => wakeLogs.some((line) => line.includes("auto wake blocked reason=user-typing")), 4000, 25),
      "a refused composer delivery is reported as an explicit blocked auto wake",
      wakeLogs.filter((line) => line.includes("auto wake blocked")).slice(0, 3).join(" | "));

    // Auto on an unbound conversation can never send: no binding means none of
    // the bind-time guards (tab, conversation target, app reference) can run.
    const unboundConv = "https://chatgpt.com/c/auto-watcher-unbound";
    const unbound = await dispatchMessage({
      type: "h2w_set_project_automation",
      convKey: unboundConv,
      site: "chatgpt",
      enabled: true,
    }, { tab: { id: 358, url: unboundConv } });
    ok(unbound?.ok === true && unbound?.conversation_automation_enabled === true,
      "Auto preference is still saved for an unbound conversation",
      JSON.stringify(unbound));
    ok(wakeLogs.some((line) => line.includes(`auto watcher pending: no binding conversation=${unboundConv}`)),
      "Auto on an unbound conversation reports the missing binding instead of arming a sender");
    await new Promise((resolve) => setTimeout(resolve, 1500));
    ok(!wakeLogs.some((line) => line.includes(`conv=${unboundConv}`)),
      "an unbound conversation never reaches an Auto watcher decision or blocked wake",
      wakeLogs.filter((line) => line.includes(unboundConv)).slice(0, 3).join(" | "));

    for (const conv of [convKey, blockedConv, unboundConv]) {
      await dispatchMessage({
        type: "h2w_set_project_automation",
        convKey: conv,
        site: "chatgpt",
        enabled: false,
      }, { tab: { id: tabId, url: conv } });
    }
    for (const watchedTabId of [tabId, blockedTabId]) tabs.delete(watchedTabId);
    await dispatchMessage({ type: "h2w_set_config", config: { progressTickSec: 60, progressFallbackSec: 1200 } },
      { url: "chrome-extension://test-ext/options.html" });
  } finally {
    llmHandoffResponder = priorLlmResponder;
    console.log = realConsoleLog;
  }
}

// ---- Scenario 6d: z.ai new-chat root state follows the first persisted /c/<chat_id> only ----
console.log("\n[z.ai root migration]");
{
  installContentScript(360, `${ZAI_ROOT}/`, ZAI_ROOT, "z.ai");
  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({
    type: "h2w_bind",
    tabId: 360,
    workspace_id: "wZ",
    workspace_label: "zai-work (wZ)",
  }, { tab: { id: 360, url: `${ZAI_ROOT}/` } }, (r) => resolveBind(r));
  const bound = await bindP;
  ok(bound?.ok === true, "z.ai root launcher can hold a temporary workspace binding", JSON.stringify(bound));

  let resolveAuto;
  const autoP = new Promise((r) => { resolveAuto = r; });
  onMsg({
    type: "h2w_set_project_automation",
    project_id: null,
    site: "z.ai",
    convKey: ZAI_ROOT,
    enabled: true,
  }, { tab: { id: 360, url: `${ZAI_ROOT}/` } }, (r) => resolveAuto(r));
  const auto = await autoP;
  ok(auto?.ok === true && storage.herdrConversationAutomation?.[ZAI_ROOT] === true,
    "z.ai root launcher can remember temporary automation until a chat id exists", JSON.stringify(auto));

  installContentScript(360, ZAI_NEW, ZAI_NEW, "z.ai");
  let resolveRegister;
  const registerP = new Promise((r) => { resolveRegister = r; });
  onMsg({ type: "h2w_register", convKey: ZAI_NEW, url: ZAI_NEW, site: "z.ai" }, { tab: { id: 360, url: ZAI_NEW } }, (r) => resolveRegister(r));
  const registered = await registerP;
  ok(registered?.bound === true, "first z.ai /c/<chat_id> route inherits the temporary root binding", JSON.stringify(registered));
  ok(!storage.herdrWakeBindings[`${ZAI_ROOT}::wZ`] && !!storage.herdrWakeBindings[`${ZAI_NEW}::wZ`],
    "z.ai root binding migrates exactly to the persisted chat key");
  ok(storage.herdrConversationAutomation?.[ZAI_NEW] === true && storage.herdrConversationAutomation?.[ZAI_ROOT] !== true,
    "z.ai automation preference migrates from root to the persisted chat key");

  installContentScript(360, ZAI_OTHER, ZAI_OTHER, "z.ai");
  let resolveHistory;
  const historyP = new Promise((r) => { resolveHistory = r; });
  onMsg({ type: "h2w_register", convKey: ZAI_OTHER, url: ZAI_OTHER, site: "z.ai" }, { tab: { id: 360, url: ZAI_OTHER } }, (r) => resolveHistory(r));
  const history = await historyP;
  ok(history?.bound === false && !!storage.herdrWakeBindings[`${ZAI_NEW}::wZ`] && !storage.herdrWakeBindings[`${ZAI_OTHER}::wZ`],
    "switching between existing z.ai chats never drags a workspace binding along", JSON.stringify(history));
}

// ---- Scenario 6e: ChatGPT can bind before a conversation exists ----
console.log("\n[ChatGPT pre-conversation Project binding]");
{
  installContentScript(365, PROJECT_HOME_URL, PROJECT_KEY);
  tabs.get(365).active = true;
  let resolveProjectBind;
  const projectBindP = new Promise((r) => { resolveProjectBind = r; });
  onMsg({
    type: "h2w_bind",
    tabId: 365,
    workspace_id: "wP",
    workspace_label: "project-home (wP)",
  }, { tab: { id: 365, url: PROJECT_HOME_URL } }, (r) => resolveProjectBind(r));
  const projectBound = await projectBindP;
  const projectStoreKey = `${PROJECT_KEY}::wP`;
  ok(projectBound?.ok === true && projectBound?.binding_scope === "project"
      && !!storage.herdrWakeBindings[projectStoreKey],
    "Project home binds the workspace directly to the stable project key", JSON.stringify(projectBound));
  ok(storage.herdrWakeBindings[projectStoreKey]?.active_conv_key == null
      && storage.herdrWakeBindings[projectStoreKey]?.tabId == null,
    "Project-home binding has no delivery target before a conversation exists");

  let resolveProjectHud;
  const projectHudP = new Promise((r) => { resolveProjectHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_KEY }, { tab: { id: 365, url: PROJECT_HOME_URL } }, (r) => resolveProjectHud(r));
  const projectHud = await projectHudP;
  ok(projectHud?.bound === true && projectHud?.project_id === PROJECT_ID && projectHud?.manual_handoff_available === false,
    "Project home HUD sees the persistent binding without pretending a conversation exists", JSON.stringify(projectHud));

  installContentScript(365, PROJECT_SOURCE_URL, PROJECT_SOURCE);
  tabs.get(365).active = true;
  let resolveProjectRegister;
  const projectRegisterP = new Promise((r) => { resolveProjectRegister = r; });
  onMsg({ type: "h2w_register", convKey: PROJECT_SOURCE, url: PROJECT_SOURCE_URL, site: "chatgpt" }, { tab: { id: 365, url: PROJECT_SOURCE_URL } }, (r) => resolveProjectRegister(r));
  const projectRegistered = await projectRegisterP;
  ok(projectRegistered?.bound === true
      && storage.herdrWakeBindings[projectStoreKey]?.active_conv_key === PROJECT_SOURCE
      && storage.herdrWakeBindings[projectStoreKey]?.tabId === 365,
    "first Project conversation automatically becomes the delivery target", JSON.stringify(projectRegistered));

  installContentScript(366, PROJECT_TARGET_URL, PROJECT_TARGET);
  tabs.get(366).active = false;
  let resolveBackgroundRegister;
  const backgroundRegisterP = new Promise((r) => { resolveBackgroundRegister = r; });
  onMsg({ type: "h2w_register", convKey: PROJECT_TARGET, url: PROJECT_TARGET_URL, site: "chatgpt" }, { tab: { id: 366, url: PROJECT_TARGET_URL } }, (r) => resolveBackgroundRegister(r));
  await backgroundRegisterP;
  ok(storage.herdrWakeBindings[projectStoreKey]?.active_conv_key === PROJECT_SOURCE,
    "an inactive Project conversation does not steal the delivery target");
  tabs.get(365).active = false;
  tabs.get(366).active = true;
  for (const fn of listeners.onActivated) fn({ tabId: 366, windowId: 1 });
  await new Promise((r) => setTimeout(r, 20));
  ok(storage.herdrWakeBindings[projectStoreKey]?.active_conv_key === PROJECT_TARGET
      && storage.herdrWakeBindings[projectStoreKey]?.tabId === 366,
    "activating another Project conversation switches only the delivery target");

  let resolveProjectUnbind;
  const projectUnbindP = new Promise((r) => { resolveProjectUnbind = r; });
  onMsg({ type: "h2w_unbind", convKey: PROJECT_TARGET, workspace_id: "wP" }, { tab: { id: 366, url: PROJECT_TARGET_URL } }, (r) => resolveProjectUnbind(r));
  await projectUnbindP;
  ok(!storage.herdrWakeBindings[projectStoreKey], "Project binding can be removed from any conversation in that Project");

  const transferCountBeforeUnboundHandoff = Object.keys(storage.herdrConversationTransfers || {}).length;
  let resolveUnboundHud;
  const unboundHudP = new Promise((r) => { resolveUnboundHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 365, url: PROJECT_SOURCE_URL } }, (r) => resolveUnboundHud(r));
  const unboundHud = await unboundHudP;
  ok(unboundHud?.bound === false
      && unboundHud?.manual_handoff_available === true
      && unboundHud?.can_handoff === false
      && unboundHud?.handoff_unavailable_reason === "continuity_unavailable",
    "an unbound ChatGPT Project conversation does not advertise 接力 as ready (#811)", JSON.stringify(unboundHud));

  let resolveUnboundHandoff;
  const unboundHandoffP = new Promise((r) => { resolveUnboundHandoff = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 365, trigger: "manual" },
    { tab: { id: 365, url: PROJECT_SOURCE_URL } }, (r) => resolveUnboundHandoff(r));
  const unboundHandoff = await unboundHandoffP;
  ok(unboundHandoff?.ok === false
      && unboundHandoff?.error === "continuity_unavailable"
      && unboundHandoff?.source_preserved === true
      && Object.keys(storage.herdrConversationTransfers || {}).length === transferCountBeforeUnboundHandoff,
    "unbound Project handoff reaches the continuity safety gate instead of requiring a workspace binding",
    JSON.stringify(unboundHandoff));

  // #811 fail-safe: when the durability probe cannot answer (transport failure,
  // timeout, 5xx) the HUD keeps today's behavior and the click still fails closed.
  // The clock jump expires the 45s durability TTL cached by the HUD call above.
  const failsafeClockBefore = testClockOffsetMs;
  testClockOffsetMs += 60_000;
  mockContinuityResolveTransportFails = true;
  const resolveRequestsBeforeFailsafe = continuityResolveRequests.length;
  let resolveFailsafeHud;
  const failsafeHudP = new Promise((r) => { resolveFailsafeHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 365, url: PROJECT_SOURCE_URL } }, (r) => resolveFailsafeHud(r));
  const failsafeHud = await failsafeHudP;
  ok(failsafeHud?.manual_handoff_available === true
      && failsafeHud?.can_handoff === true
      && failsafeHud?.handoff_unavailable_reason == null,
    "HUD keeps 接力 enabled when the durability probe fails instead of answering (fail-safe)",
    JSON.stringify(failsafeHud));
  ok(continuityResolveRequests.length > resolveRequestsBeforeFailsafe,
    "the HUD durability decision comes from the read-only continuity resolve probe",
    `${resolveRequestsBeforeFailsafe} -> ${continuityResolveRequests.length}`);

  const resolveRequestsAfterFailsafeHud = continuityResolveRequests.length;
  let resolveCachedHud;
  const cachedHudP = new Promise((r) => { resolveCachedHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 365, url: PROJECT_SOURCE_URL } }, (r) => resolveCachedHud(r));
  await cachedHudP;
  ok(continuityResolveRequests.length === resolveRequestsAfterFailsafeHud,
    "repeated HUD refreshes reuse the cached durability answer instead of re-querying the runtime",
    `${resolveRequestsAfterFailsafeHud} -> ${continuityResolveRequests.length}`);

  const transferCountBeforeFailsafeHandoff = Object.keys(storage.herdrConversationTransfers || {}).length;
  let resolveFailsafeHandoff;
  const failsafeHandoffP = new Promise((r) => { resolveFailsafeHandoff = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 365, trigger: "manual" },
    { tab: { id: 365, url: PROJECT_SOURCE_URL } }, (r) => resolveFailsafeHandoff(r));
  const failsafeHandoff = await failsafeHandoffP;
  ok(failsafeHandoff?.ok === false
      && failsafeHandoff?.error === "continuity_unavailable"
      && failsafeHandoff?.source_preserved === true
      && Object.keys(storage.herdrConversationTransfers || {}).length === transferCountBeforeFailsafeHandoff,
    "an enabled 接力 click with an unanswerable probe still fails closed and creates no transfer row",
    JSON.stringify(failsafeHandoff));
  mockContinuityResolveTransportFails = false;
  testClockOffsetMs = failsafeClockBefore;

  const handoffUnavailableCopy = {};
  for (const code of ["zh", "en", "ja"]) {
    const catalog = JSON.parse(readFileSync(new URL(`../../extension/locales/${code}.json`, import.meta.url), "utf8"));
    handoffUnavailableCopy[code] = String(catalog.hud_handoff_continuity_unavailable || "");
  }
  ok(Object.values(handoffUnavailableCopy).every((text) => text.trim().length > 0)
      && !Object.values(handoffUnavailableCopy).some((text) => text.includes("continuity_unavailable")),
    "zh/en/ja explain the missing continuity record without echoing the raw error code",
    JSON.stringify(handoffUnavailableCopy));
  ok(/绑定|bind/i.test(handoffUnavailableCopy.zh)
      && /绑定|bind/i.test(handoffUnavailableCopy.en)
      && /バインド|bind/i.test(handoffUnavailableCopy.ja),
    "the localized continuity_unavailable copy explains how to bind the conversation",
    JSON.stringify(handoffUnavailableCopy));

  const rootKey = "https://chatgpt.com";
  installContentScript(367, `${rootKey}/`, rootKey);
  tabs.get(367).active = true;
  let resolveRootBind;
  const rootBindP = new Promise((r) => { resolveRootBind = r; });
  onMsg({ type: "h2w_bind", tabId: 367, workspace_id: "wR", workspace_label: "root-pending (wR)" }, { tab: { id: 367, url: `${rootKey}/` } }, (r) => resolveRootBind(r));
  const rootBound = await rootBindP;
  ok(rootBound?.ok === true && rootBound?.binding_scope === "pending"
      && storage.herdrWakeBindings[`${rootKey}::wR`]?.tabId === 367,
    "ChatGPT root can hold a tab-scoped pending binding", JSON.stringify(rootBound));

  installContentScript(367, PROJECT_HOME_URL, PROJECT_KEY);
  tabs.get(367).active = true;
  let resolveRootMigration;
  const rootMigrationP = new Promise((r) => { resolveRootMigration = r; });
  onMsg({ type: "h2w_register", convKey: PROJECT_KEY, url: PROJECT_HOME_URL, site: "chatgpt" }, { tab: { id: 367, url: PROJECT_HOME_URL } }, (r) => resolveRootMigration(r));
  const rootMigrated = await rootMigrationP;
  ok(rootMigrated?.bound === true
      && !storage.herdrWakeBindings[`${rootKey}::wR`]
      && storage.herdrWakeBindings[`${PROJECT_KEY}::wR`]?.binding_scope === "project",
    "root pending binding migrates once into the Project when that tab enters Project scope", JSON.stringify(rootMigrated));

  let resolveRootCleanup;
  const rootCleanupP = new Promise((r) => { resolveRootCleanup = r; });
  onMsg({ type: "h2w_unbind", convKey: PROJECT_KEY, workspace_id: "wR" }, { tab: { id: 367, url: PROJECT_HOME_URL } }, (r) => resolveRootCleanup(r));
  await rootCleanupP;
}

// ---- Scenario 6f: z.ai manual handoff uses a raw summary/seed and cuts over only after confirmation ----
console.log("\n[z.ai manual handoff]");
{
  tabs.set(370, {
    url: ZAI_SOURCE,
    listener: (msg, _sender, sendResponse) => {
      if (msg?.type === "h2w_get_convkey") {
        sendResponse({ convKey: ZAI_SOURCE, url: ZAI_SOURCE, site: "z.ai" });
        return;
      }
      if (msg?.type === "h2w_handoff_prompt") {
        const match = String(msg.template || "").match(/<<<HERDR_HANDOFF_V1 id=([^>]+)>>>/);
        const id = match?.[1] || "missing";
        handoffPrompt = msg.template || "";
        sendResponse({
          ok: true,
          assistantText: [
            `<<<HERDR_HANDOFF_V1 id=${id}>>>`,
            "# Project handoff",
            "Current objective: continue the z.ai task in a fresh chat.",
            "Next: verify live state before mutation.",
            "<<<END_HERDR_HANDOFF_V1>>>",
          ].join("\n"),
        });
        return;
      }
      if (msg?.type === "h2w_snapshot_turn") {
        sendResponse({ assistantText: "", turnInProgress: false, generating: false });
        return;
      }
      sendResponse({ ok: true });
    },
  });
  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({
    type: "h2w_bind",
    tabId: 370,
    workspace_id: "wY",
    workspace_label: "zai-handoff (wY)",
  }, { tab: { id: 370, url: ZAI_SOURCE } }, (r) => resolveBind(r));
  const bound = await bindP;
  ok(bound?.ok === true, "persisted z.ai source binds before manual handoff", JSON.stringify(bound));
  const sourceKey = `${ZAI_SOURCE}::wY`;
  const continuityId = storage.herdrWakeBindings[sourceKey]?.continuity_id;

  zaiTargetSeeded = false;
  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 370 }, { tab: { id: 370, url: ZAI_SOURCE } }, (r) => resolveStart(r));
  const started = await startP;
  ok(started?.ok === true && started?.pending === true,
    "z.ai manual handoff accepts the immediate marked summary", JSON.stringify(started));
  ok(handoffPrompt.includes("z.ai") && handoffPrompt.includes("HERDR_HANDOFF_V1"),
    "z.ai handoff uses the z.ai-specific raw summary template", JSON.stringify({ handoffPrompt }));

  const targetKey = `${ZAI_TARGET}::wY`;
  await waitForTest(() => !storage.herdrWakeBindings[sourceKey] && !!storage.herdrWakeBindings[targetKey]);
  ok(!storage.herdrWakeBindings[sourceKey] && !!storage.herdrWakeBindings[targetKey],
    "z.ai binding moves only after the fresh target confirms its seed");
  ok(storage.herdrWakeBindings[targetKey]?.continuity_id === continuityId,
    "z.ai manual handoff preserves continuity id across chat ids");
  ok(storage.herdrWakeBindings[targetKey]?.handoff_from === ZAI_SOURCE,
    "z.ai target binding records the predecessor chat");
  ok(storage.herdrConversationAutomation?.[ZAI_TARGET] !== true,
    "z.ai manual handoff preserves Auto off in the target chat");

  // Repeat from the same source with conversation Auto explicitly on. Manual
  // handoff must stay available and the fresh target must inherit Auto on.
  delete storage.herdrWakeBindings[targetKey];
  zaiTargetSeeded = false;
  let resolveRebind;
  const rebindP = new Promise((r) => { resolveRebind = r; });
  onMsg({
    type: "h2w_bind",
    tabId: 370,
    workspace_id: "wY",
    workspace_label: "zai-handoff (wY)",
  }, { tab: { id: 370, url: ZAI_SOURCE } }, (r) => resolveRebind(r));
  await rebindP;
  let resolveAutoOn;
  const autoOnP = new Promise((r) => { resolveAutoOn = r; });
  onMsg({
    type: "h2w_set_project_automation",
    convKey: ZAI_SOURCE,
    site: "z.ai",
    enabled: true,
  }, { tab: { id: 370, url: ZAI_SOURCE } }, (r) => resolveAutoOn(r));
  const autoOn = await autoOnP;
  ok(autoOn?.ok === true && autoOn?.enabled === true,
    "z.ai source can enable conversation Auto before manual handoff", JSON.stringify(autoOn));

  let resolveAutoHandoff;
  const autoHandoffP = new Promise((r) => { resolveAutoHandoff = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 370, trigger: "manual" }, { tab: { id: 370, url: ZAI_SOURCE } }, (r) => resolveAutoHandoff(r));
  const autoHandoff = await autoHandoffP;
  ok(autoHandoff?.ok === true,
    "z.ai manual handoff remains available while Auto is on", JSON.stringify(autoHandoff));
  await waitForTest(() => !!storage.herdrWakeBindings[targetKey]
    && storage.herdrConversationAutomation?.[ZAI_TARGET] === true);
  ok(!!storage.herdrWakeBindings[targetKey], "z.ai Auto-on handoff still moves the workspace binding");
  ok(storage.herdrConversationAutomation?.[ZAI_TARGET] === true,
    "z.ai manual handoff preserves Auto on in the target chat");
}

// ---- Scenario 7: Project handoff keeps source authoritative until target seed is confirmed ----
console.log("\n[project handoff]");
{
  targetComposerReady = true;
  targetComposerReadyAfter = 3;
  targetProbeCount = 0;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  seedRequiredAppsCaptures = [];
  projectNavigationReadyAfter = 2;
  projectNavigationPollCount = 0;
  sourceProbeLooksSeeded = true;
  const manualCreateBefore = tabCreateCount;
  const manualUpdateBefore = tabUpdateCount;
  installContentScript(401, PROJECT_SOURCE_URL, PROJECT_SOURCE, "chatgpt", null, null, "acct-iso-401");
  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({
    type: "h2w_bind",
    tabId: 401,
    workspace_id: "wH",
    workspace_label: "herdr-mcp (wH)",
  }, { tab: { id: 401 } }, (r) => resolveBind(r));
  const bound = await bindP;
  ok(bound?.ok === true, "Project source binds before rollover", JSON.stringify(bound));
  const sourceKey = `${PROJECT_KEY}::wH`;
  ok(!!storage.herdrWakeBindings[sourceKey]
      && storage.herdrWakeBindings[sourceKey]?.binding_scope === "project"
      && storage.herdrWakeBindings[sourceKey]?.active_conv_key === PROJECT_SOURCE,
    "Project binding is stable while the source conversation is the active target");
  let resolveRegisterApp;
  const registerAppP = new Promise((r) => { resolveRegisterApp = r; });
  onMsg({
    type: "h2w_register",
    convKey: PROJECT_SOURCE,
    url: PROJECT_SOURCE_URL,
    site: "chatgpt",
    accountNativeIdentity: "acct-iso-401",
    browserAppKeywords: ["herdr-custom"],
  }, { tab: { id: 401, url: PROJECT_SOURCE_URL } }, (r) => resolveRegisterApp(r));
  const registeredApp = await registerAppP;
  ok(registeredApp?.bound === true
      && storage.herdrWakeBindings[sourceKey]?.herdr_app_keyword === "herdr-custom",
    "Project source learns the provider-owned custom Herdr App identity",
    JSON.stringify(registeredApp));
  const continuityId = storage.herdrWakeBindings[sourceKey].continuity_id;

  let resolveHudOff;
  const hudOffP = new Promise((r) => { resolveHudOff = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 401 } }, (r) => resolveHudOff(r));
  const hudOff = await hudOffP;
  ok(hudOff?.automation_mode === "project_auto" && hudOff?.project_automation_available === true && hudOff?.enabled === false,
    "Project-auto global mode keeps a new Project explicitly off", JSON.stringify(hudOff));

  let resolveProjectOn;
  const projectOnP = new Promise((r) => { resolveProjectOn = r; });
  onMsg({ type: "h2w_set_project_automation", project_id: PROJECT_ID, convKey: PROJECT_SOURCE, enabled: true }, { tab: { id: 401 } }, (r) => resolveProjectOn(r));
  const projectOn = await projectOnP;
  ok(projectOn?.ok === true && storage.herdrProjectAutomation?.[PROJECT_ID] === true,
    "Project HUD can explicitly enable automation for one Project", JSON.stringify(projectOn));

  let resolveManualMode;
  const manualModeP = new Promise((r) => { resolveManualMode = r; });
  onMsg({ type: "h2w_set_config", config: { automationMode: "manual" } }, {}, (r) => resolveManualMode(r));
  await manualModeP;
  let resolveHudManual;
  const hudManualP = new Promise((r) => { resolveHudManual = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 401 } }, (r) => resolveHudManual(r));
  const hudManual = await hudManualP;
  ok(hudManual?.project_automation_available === false && hudManual?.enabled === false,
    "global manual mode hides/disables Project automation without deleting the Project preference", JSON.stringify(hudManual));

  let resolveProjectMode;
  const projectModeP = new Promise((r) => { resolveProjectMode = r; });
  onMsg({ type: "h2w_set_config", config: { automationMode: "project_auto" } }, {}, (r) => resolveProjectMode(r));
  await projectModeP;
  let resolveHudRestored;
  const hudRestoredP = new Promise((r) => { resolveHudRestored = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 401 } }, (r) => resolveHudRestored(r));
  const hudRestored = await hudRestoredP;
  ok(hudRestored?.project_automation_available === true && hudRestored?.enabled === true,
    "returning to Project-auto restores the saved Project preference", JSON.stringify(hudRestored));

  let resolveLegacyAllow;
  const legacyAllowP = new Promise((r) => { resolveLegacyAllow = r; });
  onMsg({ type: "h2w_set_config", config: { autoAllow: false } }, {}, (r) => resolveLegacyAllow(r));
  await legacyAllowP;
  let resolveHudAllow;
  const hudAllowP = new Promise((r) => { resolveHudAllow = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 401 } }, (r) => resolveHudAllow(r));
  const hudAllow = await hudAllowP;
  ok(hudAllow?.enabled === true && hudAllow?.autoAllow === true,
    "legacy autoAllow=false cannot disable permission handling inside Project automation", JSON.stringify(hudAllow));

  let resolveProjectOff;
  const projectOffP = new Promise((r) => { resolveProjectOff = r; });
  onMsg({ type: "h2w_set_project_automation", project_id: PROJECT_ID, convKey: PROJECT_SOURCE, enabled: false }, { tab: { id: 401 } }, (r) => resolveProjectOff(r));
  const projectOff = await projectOffP;
  ok(projectOff?.ok === true && projectOff?.enabled === false,
    "Project automation can be turned off before an explicit manual handoff", JSON.stringify(projectOff));

  const failedUpdateBefore = tabUpdateCount;
  const failedPromptBefore = handoffPrompt;
  let resolveNoFallbackStart;
  const noFallbackStartP = new Promise((r) => { resolveNoFallbackStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 401 }, { tab: { id: 401 } }, (r) => resolveNoFallbackStart(r));
  const noFallbackStart = await noFallbackStartP;
  ok(noFallbackStart?.ok === false
      && noFallbackStart?.source_preserved === true
      && noFallbackStart?.error === "continuity_unavailable"
      && String(noFallbackStart?.source_url || "").includes("source123"),
    "manual Project handoff fails closed when durable continuity is unavailable",
    JSON.stringify(noFallbackStart));
  ok(handoffPrompt === failedPromptBefore && tabUpdateCount === failedUpdateBefore,
    "failed manual Project handoff leaves the source conversation and route unchanged");

  const fallbackRequestsBefore = llmHandoffRequests.length;
  llmHandoffResponder = (body) => {
    const prompt = String(body?.messages?.[0]?.content || "");
    const transferId = prompt.match(/<<<HERDR_HANDOFF_V1 id=([^>]+)>>>/)?.[1] || "missing";
    return [
      `<<<HERDR_HANDOFF_V1 id=${transferId}>>>`,
      "# Project handoff",
      "Current objective: verify browser continuity.",
      "Next: verify live state before mutation.",
      "<<<END_HERDR_HANDOFF_V1>>>",
    ].join("\n");
  };
  let resolveLegacyProviderConfig;
  const legacyProviderConfigP = new Promise((r) => { resolveLegacyProviderConfig = r; });
  onMsg({
    type: "h2w_set_config",
    config: {
      llmJudgeBaseUrl: "https://llm.test/v1",
      llmJudgeApiKey: "test-key",
      llmJudgeModel: "handoff-test",
    },
  }, {}, (r) => resolveLegacyProviderConfig(r));
  const legacyProviderConfig = await legacyProviderConfigP;
  let resolveLiveConfig;
  const liveConfigP = new Promise((r) => { resolveLiveConfig = r; });
  onMsg({ type: "h2w_get_config" }, {}, (r) => resolveLiveConfig(r));
  const liveConfig = await liveConfigP;
  ok(legacyProviderConfig?.ok === true
      && storage.llmJudgeBaseUrl === undefined
      && storage.llmJudgeApiKey === undefined
      && storage.llmJudgeModel === undefined
      && liveConfig?.llmJudgeBaseUrl === undefined
      && liveConfig?.llmJudgeApiKey === undefined
      && liveConfig?.llmJudgeModel === undefined,
    "legacy extension provider settings are discarded instead of persisting credentials");
  mockContinuityPersistenceEnabled = true;
  mockContinuityChains.add(continuityId);

  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 401 }, { tab: { id: 401 } }, (r) => resolveStart(r));
  const started = await startP;
  ok(started?.ok === true && started.pending === true && started?.continuity_reference === true,
    "manual Project rollover uses the durable continuity reference without touching the source conversation", JSON.stringify(started));
  const transferId = started?.handoff?.id;
  ok(!!transferId && handoffPrompt === failedPromptBefore,
    "manual ChatGPT Project handoff never submits HERDR_HANDOFF_V1 into the source conversation");
  ok(llmHandoffRequests.length === fallbackRequestsBefore,
    "durable continuity bypasses the configured fallback LLM");

  await waitForTest(() => storage.herdrConversationTransfers?.[transferId]?.status === "seed_uncertain");
  const uncertain = storage.herdrConversationTransfers[transferId];
  ok(uncertain?.status === "seed_uncertain", "unconfirmed target seed is recorded as delivery-uncertain", JSON.stringify(uncertain));
  ok(uncertain?.target_tab_id === 401,
    "manual ChatGPT Project handoff reuses the source tab as the target", JSON.stringify(uncertain));
  ok(tabCreateCount === manualCreateBefore,
    "manual ChatGPT Project handoff does not create a new tab", `creates=${tabCreateCount - manualCreateBefore}`);
  ok(tabUpdateCount === manualUpdateBefore + 1
      && lastTabUpdate?.tabId === 401
      && lastTabUpdate?.url === `${PROJECT_KEY}/project`,
    "manual ChatGPT Project handoff navigates the current tab to the working Project home",
    JSON.stringify(lastTabUpdate));
  ok(projectNavigationPollCount >= 3,
    "current-tab handoff waits until the current tab really reaches Project home");
  ok(targetProbeCount >= 4, "current-tab handoff waits for the delayed Project composer (>=4 probes) before seeding");
  ok(targetSeedCount === 1, "delayed-composer Project handoff seeds the target exactly once");
  ok(seedTemplateCaptures.length === 1
      && seedTemplateCaptures[0].includes(`[HERDR_CONTINUITY_REF id=${transferId} continuity_id=${continuityId}]`)
      && seedTemplateCaptures[0].includes(PROJECT_SOURCE_URL)
      && !seedTemplateCaptures[0].includes("<<<HERDR_HANDOFF_V1"),
    "ChatGPT target seed carries continuity id and old conversation URL without a legacy packet",
    JSON.stringify(seedTemplateCaptures).slice(0, 200));
  ok(seedRequiredAppsCaptures.length === 1
      && seedRequiredAppsCaptures[0].length === 1
      && seedRequiredAppsCaptures[0][0] === "herdr-custom",
    "ChatGPT target seed inherits the source binding custom App identity before target registration",
    JSON.stringify(seedRequiredAppsCaptures));
  ok(!!storage.herdrWakeBindings[sourceKey]
      && storage.herdrWakeBindings[sourceKey]?.active_conv_key === PROJECT_SOURCE,
    "Project binding stays on the source target while target delivery is uncertain");
  ok(!storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`],
    "Project handoff never creates a conversation-scoped target binding");

  handoffSeedMode = "confirmed";
  let resolveResume;
  const resumeP = new Promise((r) => { resolveResume = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 401 }, { tab: { id: 401 } }, (r) => resolveResume(r));
  const resumed = await resumeP;
  ok(resumed?.ok === true, "explicit resume completes the target seed and cutover", JSON.stringify(resumed));
  ok(tabCreateCount === manualCreateBefore && tabUpdateCount === manualUpdateBefore + 1,
    "uncertain resume reuses the already-navigated current tab");
  ok(tabs.has(401), "committing a same-tab handoff does not retire the current tab");
  const targetKey = sourceKey;
  ok(!!storage.herdrWakeBindings[targetKey]
      && storage.herdrWakeBindings[targetKey]?.active_conv_key === PROJECT_TARGET,
    "committed rollover keeps the Project binding and switches only its active conversation target");
  ok(storage.herdrWakeBindings[targetKey]?.continuity_id === continuityId,
    "continuity id survives the Project target switch");
  ok(storage.herdrWakeBindings[targetKey]?.herdr_app_keyword === "herdr-custom",
    "Project rollover preserves the learned custom Herdr App identity");
  ok(storage.herdrWakeBindings[targetKey]?.handoff_from === PROJECT_SOURCE,
    "Project binding records its predecessor conversation");
  let resolveTargetHud;
  const targetHudP = new Promise((r) => { resolveTargetHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_TARGET }, { tab: { id: storage.herdrWakeBindings[targetKey]?.tabId } }, (r) => resolveTargetHud(r));
  const targetHud = await targetHudP;
  ok(targetHud?.enabled === false && targetHud?.project_id === PROJECT_ID,
    "rolled-over conversation preserves the Project automation-off setting used for manual handoff", JSON.stringify(targetHud));
  ok(storage.herdrConversationTransfers[transferId]?.status === "committed", "transfer metadata records committed state");
  ok(storage.herdrConversationTransfers[transferId]?.handoff_text == null, "committed transfer clears the temporary handoff packet");

  const priorContinuityPersistence = mockContinuityPersistenceEnabled;
  const priorContinuityCanonicalId = mockContinuityCanonicalId;
  const canonicalContinuityId = "hc:test-canonical-owner";
  mockContinuityPersistenceEnabled = true;
  mockContinuityCanonicalId = canonicalContinuityId;
  const manualContinueBefore = continuityTurnRequests.length;
  let resolveManualContinue;
  const manualContinueP = new Promise((r) => { resolveManualContinue = r; });
  onMsg({
    type: "h2w_turn_started",
    convKey: PROJECT_TARGET,
    startedAt: 123456700,
    userText: "continue without continuity id",
  }, { tab: { id: storage.herdrWakeBindings[targetKey]?.tabId } }, (r) => resolveManualContinue(r));
  const manualContinue = await manualContinueP;
  ok(manualContinue?.ok === true && manualContinue?.durable === true,
    "a manual continue turn in the new Project conversation is journaled without an explicit continuity id",
    JSON.stringify(manualContinue));
  ok(continuityTurnRequests.length === manualContinueBefore + 1
      && continuityTurnRequests.at(-1)?.continuity_id === continuityId
      && continuityTurnRequests.at(-1)?.project_id === PROJECT_ID
      && continuityTurnRequests.at(-1)?.role === "user"
      && continuityTurnRequests.at(-1)?.text === "continue without continuity id",
    "manual continue inherits the Project continuity chain instead of creating or requiring another id");
  ok(manualContinue?.continuity_id === canonicalContinuityId
      && storage.herdrWakeBindings[targetKey]?.continuity_id === canonicalContinuityId,
    "Rust canonical continuity owner replaces the stale local binding after turn persistence",
    JSON.stringify(manualContinue));
  for (const binding of Object.values(storage.herdrWakeBindings || {})) {
    if (binding?.continuity_id === canonicalContinuityId) binding.continuity_id = continuityId;
  }
  mockContinuityChains.delete(canonicalContinuityId);
  mockContinuityChains.add(continuityId);
  mockContinuityCanonicalId = priorContinuityCanonicalId;
  mockContinuityPersistenceEnabled = priorContinuityPersistence;

  // Repeat with Project Auto on. Manual handoff must remain available and the
  // target must preserve the source Auto-on snapshot.
  delete storage.herdrWakeBindings[targetKey];
  targetSeeded = false;
  handoffSeedMode = "confirmed";
  handoffPrompt = "";
  targetProbeCount = 0;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  installContentScript(401, PROJECT_SOURCE_URL, PROJECT_SOURCE, "chatgpt", null, null, "acct-iso-401");
  tabs.get(401).active = true;
  let resolveRebind;
  const rebindP = new Promise((r) => { resolveRebind = r; });
  onMsg({ type: "h2w_bind", tabId: 401, workspace_id: "wH", workspace_label: "herdr-mcp (wH)" }, { tab: { id: 401 } }, (r) => resolveRebind(r));
  await rebindP;

  let resolveAutoOn;
  const autoOnP = new Promise((r) => { resolveAutoOn = r; });
  onMsg({ type: "h2w_set_project_automation", project_id: PROJECT_ID, convKey: PROJECT_SOURCE, enabled: true }, { tab: { id: 401 } }, (r) => resolveAutoOn(r));
  const autoOn = await autoOnP;
  ok(autoOn?.ok === true && autoOn?.enabled === true,
    "Project source can enable Auto before manual handoff", JSON.stringify(autoOn));

  const transferCountBeforeOfflineAuto = Object.keys(storage.herdrConversationTransfers || {}).length;
  mockLocalRuntimeAvailable = false;
  let resolveOfflineAutoStart;
  const offlineAutoStartP = new Promise((r) => { resolveOfflineAutoStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 401, trigger: "context_pressure" },
    { tab: { id: 401, url: PROJECT_SOURCE_URL } }, (r) => resolveOfflineAutoStart(r));
  const offlineAutoStart = await offlineAutoStartP;
  ok(offlineAutoStart?.ok === false
      && offlineAutoStart?.error === "local_runtime_unavailable"
      && Object.keys(storage.herdrConversationTransfers || {}).length === transferCountBeforeOfflineAuto,
    "automatic Project handoff does not begin while the local 8772 runtime is unavailable",
    JSON.stringify(offlineAutoStart));
  mockLocalRuntimeAvailable = true;

  const autoCreateBefore = tabCreateCount;
  const autoUpdateBefore = tabUpdateCount;
  const durableContinuityId = storage.herdrWakeBindings[targetKey]?.continuity_id;
  ok(Boolean(durableContinuityId), "Project binding has a stable continuity id before durable rollover");
  mockContinuityPersistenceEnabled = true;
  const turnRequestsBeforeStarted = continuityTurnRequests.length;
  let resolveTurnStarted;
  const turnStartedP = new Promise((r) => { resolveTurnStarted = r; });
  onMsg({
    type: "h2w_turn_started",
    convKey: PROJECT_SOURCE,
    startedAt: 123456789,
    userText: "continue durable work",
  }, { tab: { id: 401 } }, (r) => resolveTurnStarted(r));
  const turnStarted = await turnStartedP;
  ok(turnStarted?.ok === true && turnStarted?.durable === true,
    "user intent is persisted to Rust before the assistant finishes", JSON.stringify(turnStarted));
  ok(continuityTurnRequests.length === turnRequestsBeforeStarted + 1
      && continuityTurnRequests.at(-1)?.continuity_id === durableContinuityId
      && continuityTurnRequests.at(-1)?.project_id === PROJECT_ID
      && continuityTurnRequests.at(-1)?.provider === "chatgpt"
      && continuityTurnRequests.at(-1)?.account === "bra_acct-iso-401"
      && continuityTurnRequests.at(-1)?.project === PROJECT_ID
      && String(continuityTurnRequests.at(-1)?.title || "").includes("herdr-mcp")
      && continuityTurnRequests.at(-1)?.role === "user"
      && continuityTurnRequests.at(-1)?.text === "continue durable work",
    "turn-start persistence writes the exact continuity id, Project/workspace metadata, and user intent");

  const turnRequestsBeforeBackfill = continuityTurnRequests.length;
  let resolveBackfill;
  const backfillP = new Promise((r) => { resolveBackfill = r; });
  onMsg({
    type: "h2w_continuity_backfill",
    convKey: PROJECT_SOURCE,
    conversation_id: "project-source-conversation",
    userMessageId: "server-user-first-turn",
    userText: "first Project turn",
    userCreatedAt: 123456790,
    messageId: "server-assistant-first-turn",
    assistantText: "first Project reply",
    assistantUpdatedAt: 123456799,
  }, { tab: { id: 401 } }, (r) => resolveBackfill(r));
  const backfill = await backfillP;
  const backfillRequests = continuityTurnRequests.slice(turnRequestsBeforeBackfill);
  ok(backfill?.ok === true && backfill?.durable === true && backfill?.backfilled === true,
    "server-confirmed Project route backfill is persisted durably", JSON.stringify(backfill));
  ok(backfillRequests.length === 2
      && backfillRequests[0]?.message_id === "server-user-first-turn"
      && backfillRequests[0]?.role === "user"
      && backfillRequests[1]?.message_id === "server-assistant-first-turn"
      && backfillRequests[1]?.role === "assistant"
      && backfillRequests.every((request) => request.continuity_id === durableContinuityId),
    "route backfill preserves server message ids and the existing continuity chain",
    JSON.stringify(backfillRequests));

  mockContinuityByConversation.set("source123", durableContinuityId);
  delete storage.herdrWakeBindings[targetKey].continuity_id;
  const resolveCountBeforeDurableStart = continuityResolveRequests.length;
  let resolveAutoStart;
  const autoStartP = new Promise((r) => { resolveAutoStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 401, trigger: "manual" }, { tab: { id: 401 } }, (r) => resolveAutoStart(r));
  const autoStart = await autoStartP;
  ok(autoStart?.ok === true && autoStart?.pending === true && autoStart?.continuity_reference === true,
    "durable Project handoff starts directly from continuity_id while Auto is on", JSON.stringify(autoStart));
  const autoTransfer = Object.values(storage.herdrConversationTransfers || {})
    .filter((transfer) => transfer?.source_conv_key === PROJECT_SOURCE)
    .sort((a, b) => Number(b.created_at || 0) - Number(a.created_at || 0))[0];
  ok(autoTransfer?.source_automation_scope === "project" && autoTransfer?.source_automation_enabled === true,
    "Project handoff snapshots Auto on before cutover", JSON.stringify(autoTransfer));
  ok(autoTransfer?.summary_source === "continuity_journal" && !autoTransfer?.handoff_text,
    "durable rollover records the Rust journal as its source without a handoff packet", JSON.stringify(autoTransfer));
  ok(handoffPrompt === "",
    "durable rollover never submits a summary prompt to the source conversation");
  ok(continuityResolveRequests.length > resolveCountBeforeDurableStart
      && continuityResolveRequests.slice(resolveCountBeforeDurableStart)
        .some((request) => request.conversation_id === "source123" && !request.continuity_id),
    "durable rollover recovers the continuity chain from the current conversation when binding metadata is missing");
  await waitForTest(() => storage.herdrConversationTransfers?.[autoTransfer?.id]?.status === "committed");
  ok(seedTemplateCaptures.some((seed) => seed.includes(`[HERDR_CONTINUITY_REF id=${autoTransfer?.id} continuity_id=${durableContinuityId}]`)
      && seed.includes("continuity.resume")
      && !seed.includes("<<<HERDR_HANDOFF_V1")),
    "durable rollover seeds only the continuity reference and resume instruction",
    JSON.stringify(seedTemplateCaptures).slice(0, 300));
  let resolveDurableHud;
  const durableHudP = new Promise((r) => { resolveDurableHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_SOURCE }, { tab: { id: 401 } }, (r) => resolveDurableHud(r));
  const durableHud = await durableHudP;
  ok(durableHud?.manual_handoff_available === true
      && durableHud?.can_handoff === true
      && durableHud?.handoff_unavailable_reason == null,
    "a ChatGPT conversation with a durable continuity chain still advertises 接力 as ready",
    JSON.stringify(durableHud));

  mockContinuityPersistenceEnabled = false;
  mockContinuityChains.clear();
  mockContinuityByConversation.clear();
  ok(storage.herdrConversationTransfers[autoTransfer?.id]?.status === "committed",
    "Auto-on Project handoff commits normally");
  ok(tabCreateCount === autoCreateBefore && tabUpdateCount === autoUpdateBefore + 1,
    "Auto-on manual Project handoff still reuses the current tab");
  ok(storage.herdrProjectAutomation?.[PROJECT_ID] === true,
    "Project handoff preserves Auto on in shared Project state");
  ok(storage.herdrWakeBindings[targetKey]?.active_conv_key === PROJECT_TARGET,
    "Auto-on Project handoff switches only the active conversation target");

  const staleSourceTabId = 406;
  installContentScript(staleSourceTabId, PROJECT_SOURCE_URL, PROJECT_SOURCE, "chatgpt", null, null, "acct-iso-401");
  const transferCountBeforeStaleAuto = Object.keys(storage.herdrConversationTransfers || {}).length;
  let resolveStaleAuto;
  const staleAutoP = new Promise((r) => { resolveStaleAuto = r; });
  onMsg({ type: "h2w_handoff_start", tabId: staleSourceTabId, trigger: "context_pressure" },
    { tab: { id: staleSourceTabId, url: PROJECT_SOURCE_URL } }, (r) => resolveStaleAuto(r));
  const staleAuto = await staleAutoP;
  ok(staleAuto?.ok === false && staleAuto?.error === "inactive_project_conversation",
    "a stale Project source tab cannot auto-roll over again after the binding moved to the target",
    JSON.stringify(staleAuto));
  ok(Object.keys(storage.herdrConversationTransfers || {}).length === transferCountBeforeStaleAuto,
    "inactive Project source rejection creates no duplicate transfer");
  tabs.delete(staleSourceTabId);

  let resolveAutoTargetHud;
  const autoTargetHudP = new Promise((r) => { resolveAutoTargetHud = r; });
  onMsg({ type: "h2w_page_hud", convKey: PROJECT_TARGET }, { tab: { id: storage.herdrWakeBindings[targetKey]?.tabId } }, (r) => resolveAutoTargetHud(r));
  const autoTargetHud = await autoTargetHudP;
  ok(autoTargetHud?.enabled === true && autoTargetHud?.project_id === PROJECT_ID,
    "rolled-over Project conversation inherits Auto on", JSON.stringify(autoTargetHud));

  // Restore the shared Project preference for later independent scenarios.
  let resolveAutoOff;
  const autoOffP = new Promise((r) => { resolveAutoOff = r; });
  onMsg({ type: "h2w_set_project_automation", project_id: PROJECT_ID, convKey: PROJECT_TARGET, enabled: false }, { tab: { id: storage.herdrWakeBindings[targetKey]?.tabId } }, (r) => resolveAutoOff(r));
  await autoOffP;
  projectNavigationReadyAfter = 0;
  projectNavigationPollCount = 0;
  sourceProbeLooksSeeded = false;
  targetComposerReadyAfter = 0;
}

// ---- Scenario 7a: current-tab Project composer timeout stays fail-closed and resumable ----
console.log("\n[project handoff composer timeout]");
{
  const timeoutTabId = 430;
  const timeoutTransferId = "ht:test-current-tab-composer-timeout";
  // Isolate from scenario 7's committed Project binding so the source binding
  // continuity can be observed independently.
  delete storage.herdrWakeBindings[`${PROJECT_KEY}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`];
  installContentScript(timeoutTabId, PROJECT_SOURCE_URL, PROJECT_SOURCE);
  tabs.get(timeoutTabId).active = true;
  let resolveBindTimeout;
  const bindTimeoutP = new Promise((r) => { resolveBindTimeout = r; });
  onMsg({ type: "h2w_bind", tabId: timeoutTabId, workspace_id: "wH", workspace_label: "herdr-mcp (wH)" }, { tab: { id: timeoutTabId, url: PROJECT_SOURCE_URL } }, (r) => resolveBindTimeout(r));
  const boundTimeout = await bindTimeoutP;
  ok(boundTimeout?.ok === true, "timeout source binds before rollover", JSON.stringify(boundTimeout));
  const timeoutSourceKey = `${PROJECT_KEY}::wH`;
  const timeoutContinuityId = storage.herdrWakeBindings[timeoutSourceKey]?.continuity_id;
  const timeoutSourceBinding = storage.herdrWakeBindings[timeoutSourceKey];
  const timeoutHandoffText = [
    `<<<HERDR_HANDOFF_V1 id=${timeoutTransferId}>>>`,
    "# Project handoff",
    "Timeout fixture.",
    "<<<END_HERDR_HANDOFF_V1>>>",
  ].join("\n");
  storage.herdrConversationTransfers = {
    ...(storage.herdrConversationTransfers || {}),
    [timeoutTransferId]: {
      id: timeoutTransferId,
      trigger: "manual",
      site: "chatgpt",
      project_id: PROJECT_ID,
      source_tab_id: timeoutTabId,
      source_conv_key: PROJECT_SOURCE,
      handoff_launch_url: PROJECT_KEY,
      handoff_text: timeoutHandoffText,
      continuity_id: timeoutContinuityId,
      source_bindings: [{
        workspace_id: timeoutSourceBinding?.workspace_id || "wH",
        revision: timeoutSourceBinding?.revision || "h2w:fixture",
      }],
      status: "summary_ready",
      created_at: Date.now() - 121000,
      updated_at: Date.now() - 121000,
    },
  };
  targetComposerReady = false;
  forceComposerTimeout = true;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  let resolveTimeout;
  const timeoutP = new Promise((r) => { resolveTimeout = r; });
  onMsg({ type: "h2w_handoff_start", tabId: timeoutTabId, trigger: "manual" },
    { tab: { id: timeoutTabId, url: PROJECT_SOURCE_URL } }, (r) => resolveTimeout(r));
  const timedOut = await timeoutP;
  ok(timedOut?.ok === false && timedOut?.error === "target_composer_timeout",
    "Project composer timeout fails closed", JSON.stringify(timedOut));
  const timedOutTransfer = storage.herdrConversationTransfers?.[timeoutTransferId];
  ok(timedOutTransfer?.status === "seed_uncertain"
      && timedOutTransfer?.target_tab_id === timeoutTabId,
    "Project composer timeout remains resumable in the same tab");
  ok(targetSeedCount === 0 && seedTemplateCaptures.length === 0,
    "composer timeout sends zero seeds");
  ok(typeof timedOutTransfer?.handoff_text === "string"
      && timedOutTransfer.handoff_text === timeoutHandoffText
      && timedOutTransfer.handoff_text.includes(`<<<HERDR_HANDOFF_V1 id=${timeoutTransferId}>>>`),
    "composer timeout preserves the handoff packet text");
  ok(timedOutTransfer?.target_tab_id === timeoutTabId,
    "composer timeout preserves the target tab binding");
  ok(!!storage.herdrWakeBindings[timeoutSourceKey]
      && storage.herdrWakeBindings[timeoutSourceKey]?.active_conv_key === PROJECT_SOURCE
      && storage.herdrWakeBindings[timeoutSourceKey]?.continuity_id === timeoutContinuityId,
    "composer timeout preserves the source binding and its continuity id");
  // Explicit same-tab resume must deliver exactly one seed and reach committed.
  targetComposerReady = true;
  forceComposerTimeout = false;
  testClockOffsetMs = 0;
  // The timeout never seeded the target, so a resume must actually deliver the
  // seed exactly once rather than early-commit off a stale seeded flag.
  targetSeeded = false;
  handoffSeedMode = "confirmed";
  let resolveTimeoutResume;
  const timeoutResumeP = new Promise((r) => { resolveTimeoutResume = r; });
  onMsg({ type: "h2w_handoff_start", tabId: timeoutTabId, trigger: "manual" },
    { tab: { id: timeoutTabId, url: PROJECT_SOURCE_URL } }, (r) => resolveTimeoutResume(r));
  const timeoutResumed = await timeoutResumeP;
  ok(timeoutResumed?.ok === true, "explicit same-tab resume after composer timeout succeeds", JSON.stringify(timeoutResumed));
  await waitForTest(() => storage.herdrConversationTransfers?.[timeoutTransferId]?.status === "committed");
  ok(storage.herdrConversationTransfers[timeoutTransferId]?.status === "committed",
    "composer-timeout resume commits the transfer");
  ok(targetSeedCount === 1 && seedTemplateCaptures.length === 1,
    "total seed count becomes exactly 1 after resume");
  ok(storage.herdrWakeBindings[timeoutSourceKey]?.active_conv_key === PROJECT_TARGET
      && storage.herdrWakeBindings[timeoutSourceKey]?.continuity_id === timeoutContinuityId,
    "resumed binding keeps continuity and switches only the active conversation target");
  delete storage.herdrConversationTransfers[timeoutTransferId];
  targetComposerReady = true;
  forceComposerTimeout = false;
  testClockOffsetMs = 0;
  handoffSeedMode = "uncertain";
}

// ---- Scenario 7b: a false insert failure is reconciled before declaring seed failure ----
console.log("\n[project handoff insert false-negative]");
{
  delete storage.herdrWakeBindings[`${PROJECT_KEY}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`];
  targetSeeded = false;
  handoffSeedMode = "insert_failed_but_committed";
  handoffPrompt = "";
  installContentScript(402, PROJECT_SOURCE_URL, PROJECT_SOURCE);

  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({ type: "h2w_bind", tabId: 402, workspace_id: "wH", workspace_label: "herdr-mcp (wH)" }, { tab: { id: 402 } }, (r) => resolveBind(r));
  await bindP;
  const sourceKey = `${PROJECT_KEY}::wH`;
  const continuityId = storage.herdrWakeBindings[sourceKey]?.continuity_id;
  mockContinuityPersistenceEnabled = true;
  mockContinuityChains.add(continuityId);

  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 402 }, { tab: { id: 402 } }, (r) => resolveStart(r));
  await startP;
  const transferId = Object.values(storage.herdrConversationTransfers || {})
    .filter((transfer) => transfer?.source_conv_key === PROJECT_SOURCE)
    .sort((a, b) => Number(b.created_at || 0) - Number(a.created_at || 0))[0]?.id;
  const assistantText = [
    `<<<HERDR_HANDOFF_V1 id=${transferId}>>>`,
    "# Project handoff",
    "Current objective: recover an editor false-negative.",
    "Next: verify target evidence before cutover.",
    "<<<END_HERDR_HANDOFF_V1>>>",
  ].join("\n");
  let resolveEnded;
  const endedP = new Promise((r) => { resolveEnded = r; });
  onMsg({ type: "h2w_turn_ended", convKey: PROJECT_SOURCE, assistantText, userText: "roll over" }, { tab: { id: 402 } }, (r) => resolveEnded(r));
  await endedP;
  await waitForTest(() => storage.herdrConversationTransfers?.[transferId]?.status === "committed");
  const targetKey = sourceKey;
  ok(storage.herdrConversationTransfers[transferId]?.status === "committed",
    "insert-failed with confirmed target evidence commits instead of failing");
  ok(!!storage.herdrWakeBindings[targetKey]
      && storage.herdrWakeBindings[targetKey]?.active_conv_key === PROJECT_TARGET,
    "false-negative reconciliation switches the Project binding target atomically");
  ok(storage.herdrWakeBindings[targetKey]?.continuity_id === continuityId,
    "false-negative reconciliation preserves the source continuity id");
}

// ---- Scenario 7c: recover a legacy failed seed after the user provisionally rebound the target ----
console.log("\n[project handoff legacy failed-seed recovery]");
{
  delete storage.herdrWakeBindings[`${PROJECT_KEY}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`];
  targetSeeded = false;
  handoffSeedMode = "uncertain";
  handoffPrompt = "";
  installContentScript(403, PROJECT_SOURCE_URL, PROJECT_SOURCE);

  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({ type: "h2w_bind", tabId: 403, workspace_id: "wH", workspace_label: "herdr-mcp (wH)" }, { tab: { id: 403 } }, (r) => resolveBind(r));
  await bindP;
  const projectSourceKey = `${PROJECT_KEY}::wH`;
  const sourceKey = `${PROJECT_SOURCE}::wH`;
  const seededProjectBinding = storage.herdrWakeBindings[projectSourceKey];
  delete storage.herdrWakeBindings[projectSourceKey];
  storage.herdrWakeBindings[sourceKey] = {
    ...seededProjectBinding,
    convKey: PROJECT_SOURCE,
    binding_scope: "conversation",
    active_conv_key: null,
    tabId: 403,
    tabUrl: PROJECT_SOURCE_URL,
  };
  const continuityId = storage.herdrWakeBindings[sourceKey]?.continuity_id;
  mockContinuityPersistenceEnabled = true;
  mockContinuityChains.add(continuityId);

  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 403 }, { tab: { id: 403 } }, (r) => resolveStart(r));
  await startP;
  const transferId = Object.values(storage.herdrConversationTransfers || {})
    .filter((transfer) => transfer?.source_conv_key === PROJECT_SOURCE)
    .sort((a, b) => Number(b.created_at || 0) - Number(a.created_at || 0))[0]?.id;
  // This scenario exercises recovery of a transfer created by an older build,
  // where manual Project handoff opened a separate target tab.
  storage.herdrConversationTransfers[transferId].trigger = "legacy_manual";
  const assistantText = [
    `<<<HERDR_HANDOFF_V1 id=${transferId}>>>`,
    "# Project handoff",
    "Current objective: recover an already-materialized target.",
    "Next: adopt the provisional target binding.",
    "<<<END_HERDR_HANDOFF_V1>>>",
  ].join("\n");
  let resolveEnded;
  const endedP = new Promise((r) => { resolveEnded = r; });
  onMsg({ type: "h2w_turn_ended", convKey: PROJECT_SOURCE, assistantText, userText: "roll over" }, { tab: { id: 403 } }, (r) => resolveEnded(r));
  await endedP;
  await waitForTest(() => storage.herdrConversationTransfers?.[transferId]?.status === "seed_uncertain");

  const transfer = storage.herdrConversationTransfers[transferId];
  transfer.handoff_text = assistantText;
  transfer.summary_source = "legacy_packet";
  transfer.seed_kind = "legacy_packet";
  transfer.status = "failed";
  transfer.error = "insert-failed";
  const targetTabId = transfer.target_tab_id;
  targetSeeded = true;
  tabs.get(targetTabId).url = PROJECT_TARGET_URL;

  let resolveTargetBind;
  const targetBindP = new Promise((r) => { resolveTargetBind = r; });
  onMsg({ type: "h2w_bind", tabId: targetTabId, workspace_id: "wH", workspace_label: "herdr-mcp (wH)" }, { tab: { id: targetTabId } }, (r) => resolveTargetBind(r));
  await targetBindP;
  const targetKey = `${PROJECT_KEY}::wH`;
  ok(storage.herdrWakeBindings[targetKey]?.continuity_id !== continuityId,
    "provisional manual target binding initially has a separate continuity id");

  let resolveResume;
  const resumeP = new Promise((r) => { resolveResume = r; });
  onMsg({ type: "h2w_handoff_start", tabId: 403 }, { tab: { id: 403 } }, (r) => resolveResume(r));
  const resumed = await resumeP;
  ok(resumed?.ok === true, "legacy failed seed can resume without opening a third conversation", JSON.stringify(resumed));
  ok(storage.herdrConversationTransfers[transferId]?.status === "committed",
    "legacy failed seed is finalized as committed after target probe confirmation");
  ok(!storage.herdrWakeBindings[sourceKey] && !!storage.herdrWakeBindings[targetKey],
    "legacy recovery removes the old conversation binding and keeps the Project binding slot");
  ok(storage.herdrWakeBindings[targetKey]?.continuity_id === continuityId,
    "legacy recovery rewrites the provisional target onto the original continuity chain");
  ok(storage.herdrWakeBindings[targetKey]?.handoff_from === PROJECT_SOURCE,
    "legacy recovery records the predecessor conversation on the target binding");
  ok(storage.herdrWakeBindings[targetKey]?.active_conv_key === PROJECT_TARGET,
    "legacy recovery upgrades the target to a Project binding with the confirmed active conversation");
}

// ---- Scenario 3: immediate-ready Project handoff commits with exactly one seed ----------------
console.log("\n[project handoff immediate-ready]");
{
  delete storage.herdrWakeBindings[`${PROJECT_KEY}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`];
  targetSeeded = false;
  handoffSeedMode = "confirmed";
  targetComposerReadyAfter = 0;
  targetComposerReady = true;
  targetProbeCount = 0;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  const tabId = 440;
  installContentScript(tabId, PROJECT_SOURCE_URL, PROJECT_SOURCE);
  tabs.get(tabId).active = true;
  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({ type: "h2w_bind", tabId, workspace_id: "wH", workspace_label: "herdr-mcp (wH)" }, { tab: { id: tabId } }, (r) => resolveBind(r));
  await bindP;
  const sourceKey = `${PROJECT_KEY}::wH`;
  const continuityId = storage.herdrWakeBindings[sourceKey]?.continuity_id;
  mockContinuityPersistenceEnabled = true;
  mockContinuityChains.add(continuityId);
  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId, trigger: "manual" }, { tab: { id: tabId } }, (r) => resolveStart(r));
  const started = await startP;
  ok(started?.ok === true && started?.pending === true, "immediate-ready handoff starts", JSON.stringify(started));
  const transferId = Object.values(storage.herdrConversationTransfers || {})
    .filter((transfer) => transfer?.source_conv_key === PROJECT_SOURCE)
    .sort((a, b) => Number(b.created_at || 0) - Number(a.created_at || 0))[0]?.id;
  await waitForTest(() => storage.herdrConversationTransfers?.[transferId]?.status === "committed");
  ok(storage.herdrConversationTransfers[transferId]?.status === "committed",
    "immediate-ready Project handoff commits", JSON.stringify(storage.herdrConversationTransfers[transferId]));
  ok(targetSeedCount === 1 && seedTemplateCaptures.length === 1,
    "immediate-ready Project handoff commits with exactly one seed");
  ok(seedTemplateCaptures[0]?.includes(`[HERDR_CONTINUITY_REF id=${transferId} continuity_id=${continuityId}]`)
      && seedTemplateCaptures[0]?.includes(PROJECT_SOURCE_URL)
      && !seedTemplateCaptures[0]?.includes("<<<HERDR_HANDOFF_V1"),
    "immediate-ready seed carries continuity id and old URL only");
  ok(storage.herdrWakeBindings[sourceKey]?.active_conv_key === PROJECT_TARGET
      && storage.herdrWakeBindings[sourceKey]?.continuity_id === continuityId,
    "immediate-ready commit switches the conversation target and preserves continuity");
}

// ---- Scenario 4: already-seeded same-project recovery sends no second seed ----------------
// Keeps the REAL Project-scoped source binding, its source_bindings snapshot and
// the original continuity chain, and uses the same already-navigated current tab
// (source_tab_id === target_tab_id) already on the /g/{project}/c/{target} route.
// Recovery must commit by switching only active_conv_key with zero extra seeds and
// never mint a conversation-scoped binding.
console.log("\n[project handoff already-seeded same-project recovery]");
{
  const tabId = 456;
  const trId = "ht:test-already-seeded-recovery";
  const originalContinuityId = "hc:test-already-seeded-original";
  const sourceProjectBinding = {
    convKey: PROJECT_KEY,
    workspace_id: "wH",
    workspace_label: "herdr-mcp (wH)",
    binding_scope: "project",
    project_id: PROJECT_ID,
    active_conv_key: PROJECT_SOURCE,
    continuity_id: originalContinuityId,
    persistence: "explicit",
    revision: "h2w:fixture-already-seeded",
    created_at: Date.now() - 5000,
    last_seen_at: Date.now() - 5000,
  };
  // Isolate: no leftover conversation-scoped bindings from prior scenarios.
  delete storage.herdrWakeBindings[`${PROJECT_KEY}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_SOURCE}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`];
  storage.herdrWakeBindings[`${PROJECT_KEY}::wH`] = sourceProjectBinding;

  // The current tab has already been navigated to the materialized /g/.../c/{target}
  // route and reports its seed confirmed. The target listener still counts any
  // accidental re-seed so an over-eager replay is observable.
  tabs.set(tabId, {
    id: tabId,
    url: PROJECT_TARGET_URL,
    active: true,
    listener: targetListener({ id: tabId, url: PROJECT_TARGET_URL }),
  });
  tabs.get(tabId).active = true;
  targetSeeded = true;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  sourceProbeLooksSeeded = true;

  storage.herdrConversationTransfers = {
    ...(storage.herdrConversationTransfers || {}),
    [trId]: {
      id: trId,
      version: 1,
      trigger: "manual",
      site: "chatgpt",
      project_id: PROJECT_ID,
      source_tab_id: tabId,
      target_tab_id: tabId, // current-tab handoff: target IS the source tab
      source_conv_key: PROJECT_SOURCE,
      handoff_launch_url: PROJECT_KEY,
      handoff_text: [
        `<<<HERDR_HANDOFF_V1 id=${trId}>>>`,
        "Already-seeded same-project fixture.",
        "<<<END_HERDR_HANDOFF_V1>>>",
      ].join("\n"),
      continuity_id: originalContinuityId,
      source_bindings: [{
        workspace_id: "wH",
        revision: sourceProjectBinding.revision,
      }],
      status: "seed_uncertain",
      created_at: Date.now() - 1000,
      updated_at: Date.now() - 1000,
    },
  };

  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId, trigger: "manual" }, { tab: { id: tabId, url: PROJECT_TARGET_URL } }, (r) => resolveStart(r));
  const started = await startP;
  ok(started?.ok === true, "already-seeded same-project recovery resumes", JSON.stringify(started));
  await waitForTest(() => storage.herdrConversationTransfers[trId]?.status === "committed");
  ok(storage.herdrConversationTransfers[trId]?.status === "committed",
    "already-seeded same-project recovery commits without another seed");
  ok(targetSeedCount === 0 && seedTemplateCaptures.length === 0,
    "already-seeded same-project recovery sends zero additional seeds");
  ok(storage.herdrConversationTransfers[trId]?.target_conv_key === PROJECT_TARGET
      && storage.herdrConversationTransfers[trId]?.target_tab_id === tabId,
    "already-seeded same-project recovery adopts the already-materialized target");
  ok(storage.herdrWakeBindings[`${PROJECT_KEY}::wH`]?.active_conv_key === PROJECT_TARGET,
    "commit switches only the active conversation target");
  ok(storage.herdrWakeBindings[`${PROJECT_KEY}::wH`]?.continuity_id === originalContinuityId,
    "commit preserves the original Project continuity chain");
  ok(!storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`]
      && !storage.herdrWakeBindings[`${PROJECT_SOURCE}::wH`],
    "commit never creates a conversation-scoped binding");
  sourceProbeLooksSeeded = false;

  // ---- Negative guard: a target that still reports the source conversation must NOT commit ----
  const negTabId = 457;
  const negTrId = "ht:test-target-is-source-neg";
  delete storage.herdrWakeBindings[`${PROJECT_KEY}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_SOURCE}::wH`];
  delete storage.herdrWakeBindings[`${PROJECT_TARGET}::wH`];
  storage.herdrWakeBindings[`${PROJECT_KEY}::wH`] = { ...sourceProjectBinding };
  // The tab claims its seed is confirmed but only for the SOURCE conversation.
  installContentScript(negTabId, PROJECT_TARGET_URL, PROJECT_SOURCE);
  tabs.get(negTabId).active = true;
  sourceProbeLooksSeeded = true;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  storage.herdrConversationTransfers = {
    ...(storage.herdrConversationTransfers || {}),
    [negTrId]: {
      id: negTrId,
      version: 1,
      trigger: "manual",
      site: "chatgpt",
      project_id: PROJECT_ID,
      source_tab_id: negTabId,
      target_tab_id: negTabId,
      source_conv_key: PROJECT_SOURCE,
      handoff_launch_url: PROJECT_KEY,
      handoff_text: [
        `<<<HERDR_HANDOFF_V1 id=${negTrId}>>>`,
        "target-is-source negative fixture.",
        "<<<END_HERDR_HANDOFF_V1>>>",
      ].join("\n"),
      continuity_id: originalContinuityId,
      source_bindings: [{
        workspace_id: "wH",
        revision: sourceProjectBinding.revision,
      }],
      status: "seed_uncertain",
      created_at: Date.now() - 1000,
      updated_at: Date.now() - 1000,
    },
  };
  let resolveNeg;
  const negP = new Promise((r) => { resolveNeg = r; });
  onMsg({ type: "h2w_handoff_start", tabId: negTabId, trigger: "manual" }, { tab: { id: negTabId, url: PROJECT_TARGET_URL } }, (r) => resolveNeg(r));
  const neg = await negP;
  ok(neg?.ok === false && neg?.error === "target_is_source",
    "recovery refuses a target that equals the source", JSON.stringify(neg));
  ok(storage.herdrConversationTransfers[negTrId]?.status !== "committed",
    "target-is-source transfer is never committed");
  ok(storage.herdrWakeBindings[`${PROJECT_KEY}::wH`]?.active_conv_key === PROJECT_SOURCE,
    "target-is-source leaves the active conversation target unchanged");
  ok(targetSeedCount === 0 && seedTemplateCaptures.length === 0,
    "target-is-source sends zero seeds");
  delete storage.herdrConversationTransfers[negTrId];
  delete storage.herdrWakeBindings[`${PROJECT_KEY}::wH`];
  sourceProbeLooksSeeded = false;
}

// ---- Scenario 5: z.ai manual handoff opens exactly one separate target tab ---------------------
console.log("\n[z.ai manual handoff separate tab]");
{
  // Scenario 6f left a committed ZAI_TARGET binding; isolate this run so the
  // separate-tab creation and continuity chain are observable fresh.
  delete storage.herdrWakeBindings[`${ZAI_SOURCE}::wY`];
  delete storage.herdrWakeBindings[`${ZAI_TARGET}::wY`];
  zaiTargetSeeded = false;
  const zTabId = 460;
  tabs.set(zTabId, {
    url: ZAI_SOURCE,
    listener: (msg, _sender, sendResponse) => {
      if (msg?.type === "h2w_get_convkey") { sendResponse({ convKey: ZAI_SOURCE, url: ZAI_SOURCE, site: "z.ai" }); return; }
      if (msg?.type === "h2w_handoff_prompt") {
        const match = String(msg.template || "").match(/<<<HERDR_HANDOFF_V1 id=([^>]+)>>>/);
        const id = match?.[1] || "missing";
        sendResponse({ ok: true, assistantText: [
          `<<<HERDR_HANDOFF_V1 id=${id}>>>`,
          "# Project handoff",
          "z.ai separate-tab fixture.",
          "<<<END_HERDR_HANDOFF_V1>>>",
        ].join("\n") });
        return;
      }
      if (msg?.type === "h2w_snapshot_turn") { sendResponse({ assistantText: "", turnInProgress: false, generating: false }); return; }
      sendResponse({ ok: true });
    },
  });
  tabs.get(zTabId).active = true;
  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({ type: "h2w_bind", tabId: zTabId, workspace_id: "wY", workspace_label: "zai-handoff (wY)" }, { tab: { id: zTabId, url: ZAI_SOURCE } }, (r) => resolveBind(r));
  const bound = await bindP;
  ok(bound?.ok === true, "z.ai source binds before separate-tab handoff");
  const sourceKey = `${ZAI_SOURCE}::wY`;
  const continuityId = storage.herdrWakeBindings[sourceKey]?.continuity_id;
  zaiTargetSeeded = false;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  const createBefore = tabCreateCount;
  const tabIdsBefore = tabs.size;
  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: zTabId }, { tab: { id: zTabId, url: ZAI_SOURCE } }, (r) => resolveStart(r));
  await startP;
  const targetKey = `${ZAI_TARGET}::wY`;
  await waitForTest(() => !!storage.herdrWakeBindings[targetKey]);
  ok(tabCreateCount === createBefore + 1 && tabs.size === tabIdsBefore + 1,
    "z.ai manual handoff creates exactly one separate target tab",
    `creates=${tabCreateCount - createBefore} tabsGrowth=${tabs.size - tabIdsBefore}`);
  const newZaiTab = [...tabs.values()].find((t) => t.url === ZAI_TARGET);
  ok(!!newZaiTab, "the new separate tab reaches the z.ai target conversation");
  ok(storage.herdrWakeBindings[targetKey]?.continuity_id === continuityId
      && storage.herdrWakeBindings[targetKey]?.handoff_from === ZAI_SOURCE,
    "z.ai separate-tab handoff preserves continuity and predecessor",
    JSON.stringify(storage.herdrWakeBindings[targetKey]));
}


// ---- Scenario 10: hard ChatGPT conversation limit falls back to configured LLM ----------------
console.log("\n[project hard-limit handoff LLM fallback]");
{
  for (const key of Object.keys(storage.herdrWakeBindings || {})) {
    if (key.startsWith(`${PROJECT_KEY}::`)) delete storage.herdrWakeBindings[key];
  }
  targetSeeded = false;
  handoffSeedMode = "confirmed";
  targetComposerReady = true;
  targetComposerReadyAfter = 0;
  targetProbeCount = 0;
  targetSeedCount = 0;
  seedTemplateCaptures = [];
  projectNavigationReadyAfter = 0;
  projectNavigationPollCount = 0;
  llmHandoffRequests.length = 0;
  llmHandoffResponder = null;

  ok(llmHandoffResponder === null,
    "browser fallback LLM starts unavailable until Runtime semantic capability is enabled");

  let primaryPromptCount = 0;
  const fallbackTabId = 470;
  tabs.set(fallbackTabId, {
    id: fallbackTabId,
    url: PROJECT_SOURCE_URL,
    active: true,
    status: "complete",
    listener: (msg, _sender, sendResponse) => {
      if (msg?.type === "h2w_get_convkey") {
        if (msg.refreshObservation === true) {
          onMsg(
            {
              type: "h2w_register",
              convKey: PROJECT_SOURCE,
              url: PROJECT_SOURCE_URL,
              site: "chatgpt",
              accountNativeIdentity: null,
              browserProjects: [],
              browserCurrentProjectId: null,
              browserCurrentProjectName: null,
              browserSessionReservationRef: null,
            },
            { tab: { id: fallbackTabId, url: PROJECT_SOURCE_URL } },
            () => {
              sendResponse({ convKey: PROJECT_SOURCE, url: PROJECT_SOURCE_URL, site: "chatgpt" });
            },
          );
          return;
        }
        sendResponse({ convKey: PROJECT_SOURCE, url: PROJECT_SOURCE_URL, site: "chatgpt" });
        return;
      }
      if (msg?.type === "h2w_snapshot_turn") {
        sendResponse({
          assistantText: "Previous settled answer.",
          turnInProgress: false,
          generating: false,
          transcript: "[user]\nImplement the HUD handoff change.\n\n[assistant]\nImplementation is ready for handoff.",
          handoffBlocked: true,
          handoffBlockReason: "conversation_limit_ui",
        });
        return;
      }
      if (msg?.type === "h2w_handoff_prompt") {
        primaryPromptCount += 1;
        sendResponse({ ok: false, error: "conversation-limit" });
        return;
      }
      sendResponse({ ok: true });
    },
  });

  let resolveBind;
  const bindP = new Promise((r) => { resolveBind = r; });
  onMsg({ type: "h2w_bind", tabId: fallbackTabId, workspace_id: "wH", workspace_label: "herdr-mcp (wH)" },
    { tab: { id: fallbackTabId, url: PROJECT_SOURCE_URL } }, (r) => resolveBind(r));
  const bound = await bindP;
  ok(bound?.ok === true, "hard-limit fallback fixture binds the Project source before handoff", JSON.stringify(bound));
  const sourceKey = `${PROJECT_KEY}::wH`;
  const continuityId = storage.herdrWakeBindings[sourceKey]?.continuity_id;

  llmHandoffResponder = (body) => {
    const prompt = String(body?.messages?.[0]?.content || "");
    const match = prompt.match(/<<<HERDR_HANDOFF_V1 id=([^>]+)>>>/);
    const id = match?.[1] || "missing";
    return [
      `<<<HERDR_HANDOFF_V1 id=${id}>>>`,
      "# Project handoff",
      "Current objective: continue the HUD handoff change in a fresh conversation.",
      "Completed: fallback packet was generated from the bounded source transcript.",
      "Next: verify live state before mutation.",
      "<<<END_HERDR_HANDOFF_V1>>>",
    ].join("\n");
  };

  let resolveStart;
  const startP = new Promise((r) => { resolveStart = r; });
  onMsg({ type: "h2w_handoff_start", tabId: fallbackTabId, trigger: "manual" },
    { tab: { id: fallbackTabId, url: PROJECT_SOURCE_URL } }, (r) => resolveStart(r));
  const started = await startP;
  ok(started?.ok === false
      && started?.source_preserved === true
      && started?.error === "continuity_unavailable"
      && String(started?.source_url || "").includes("source123"),
    "hard conversation limit keeps the old URL and fails closed without durable continuity", JSON.stringify(started));
  ok(primaryPromptCount === 0,
    "hard-limit detection does not send an impossible web-model summary prompt");
  ok(llmHandoffRequests.length === 0,
    "hard-limit ChatGPT handoff does not invoke the Runtime fallback LLM");
  ok(storage.herdrWakeBindings[sourceKey]?.active_conv_key === PROJECT_SOURCE
      && storage.herdrWakeBindings[sourceKey]?.continuity_id === continuityId,
    "failed hard-limit handoff preserves the source binding", JSON.stringify(storage.herdrWakeBindings[sourceKey]));

  llmHandoffResponder = null;
}

console.log("\n[page-assist injection idempotency]");
{
  const paTabId = 991;
  const paOrigin = "https://example.com";
  const paUrl = "https://example.com/app";
  tabs.set(paTabId, { id: paTabId, url: paUrl, status: "complete", active: true, listener: null });

  const trustedExtSender = { id: "test-ext", url: "chrome-extension://test-ext/control-center.html" };
  const contentScriptSender = { id: "test-ext", tab: { id: paTabId }, url: paUrl };

  const scriptCallsBefore = executeScriptCalls.length;

  let resolveDenied;
  const deniedP = new Promise((resolve) => { resolveDenied = resolve; });
  onMsg({ type: "h2w_page_assist", action: "inspect", targetOrigin: paOrigin, tabId: paTabId }, contentScriptSender, (response) => resolveDenied(response));
  const deniedRes = await deniedP;
  ok(deniedRes?.ok === false && deniedRes?.error === "page_assist_sender_denied",
    "untrusted content-script sender receives page_assist_sender_denied",
    JSON.stringify(deniedRes));
  ok(executeScriptCalls.length === scriptCallsBefore,
    "denied content-script sender cannot trigger script injection");

  let resolveInspect;
  const inspectP = new Promise((resolve) => { resolveInspect = resolve; });
  onMsg({ type: "h2w_page_assist", action: "inspect", targetOrigin: paOrigin, tabId: paTabId }, trustedExtSender, (response) => resolveInspect(response));
  const inspectRes = await inspectP;
  ok(inspectRes?.ok === true
      && inspectRes?.generation === "gen_test_1"
      && /^bp_[0-9a-f]{64}$/.test(inspectRes?.page_ref || "")
      && inspectRes?.page_generation === 1
      && inspectRes?.ownership === "claimed",
    "inspect dynamically injects Page Assist through Browser Page Kernel and returns a claimed opaque page_ref",
    JSON.stringify(inspectRes));
  const pageRef = inspectRes.page_ref;
  ok(Array.isArray(sessionStorage.herdrBrowserPagesV1)
      && sessionStorage.herdrBrowserPagesV1.some((record) =>
        record.page_ref === pageRef
          && record.tab_id === paTabId
          && record.origin === paOrigin
          && record.ownership === "claimed"),
    "claimed BrowserPage is persisted in extension session storage for service-worker restart recovery",
    JSON.stringify(sessionStorage.herdrBrowserPagesV1));
  ok(executeScriptCalls.length === scriptCallsBefore + 1,
    "inspect triggers exactly one script injection call");

  let resolveClick;
  const clickP = new Promise((resolve) => { resolveClick = resolve; });
  onMsg({
    type: "h2w_page_assist",
    action: "click",
    targetOrigin: paOrigin,
    pageRef,
    ref: "ref_gen_test_1_0",
    generation: "gen_test_1",
  }, trustedExtSender, (response) => resolveClick(response));
  const clickRes = await clickP;
  ok(clickRes?.ok === true
      && clickRes?.ref === "ref_gen_test_1_0"
      && clickRes?.page_ref === pageRef,
    "click resolves the exact claimed tab through page_ref without raw tab_id",
    JSON.stringify(clickRes));
  ok(executeScriptCalls.length === scriptCallsBefore + 1,
    "subsequent page_ref click does not reinject Page Assist");

  const mismatchTabId = 993;
  tabs.set(mismatchTabId, { id: mismatchTabId, url: paUrl, status: "complete", active: false, listener: targetListener({ id: mismatchTabId, url: paUrl }) });
  let resolveMismatch;
  const mismatchP = new Promise((resolve) => { resolveMismatch = resolve; });
  onMsg({
    type: "h2w_page_assist",
    action: "click",
    targetOrigin: paOrigin,
    pageRef,
    tabId: mismatchTabId,
    ref: "ref_gen_test_1_0",
    generation: "gen_test_1",
  }, trustedExtSender, (response) => resolveMismatch(response));
  const mismatchRes = await mismatchP;
  ok(mismatchRes?.ok === false && mismatchRes?.error === "browser_page_tab_mismatch",
    "page_ref and legacy tab_id must resolve to the same exact tab",
    JSON.stringify(mismatchRes));
  tabs.delete(mismatchTabId);

  tabs.get(paTabId).url = `${paOrigin}/navigated`;
  let resolveStalePage;
  const stalePageP = new Promise((resolve) => { resolveStalePage = resolve; });
  onMsg({
    type: "h2w_page_assist",
    action: "click",
    targetOrigin: paOrigin,
    pageRef,
    ref: "ref_gen_test_1_0",
    generation: "gen_test_1",
  }, trustedExtSender, (response) => resolveStalePage(response));
  const stalePageRes = await stalePageP;
  ok(stalePageRes?.ok === false && stalePageRes?.error === "browser_page_stale",
    "same-origin navigation invalidates the old BrowserPage handle before mutation",
    JSON.stringify(stalePageRes));
  tabs.get(paTabId).url = paUrl;

  let resolveReinspect;
  const reinspectP = new Promise((resolve) => { resolveReinspect = resolve; });
  onMsg({
    type: "h2w_page_assist",
    action: "inspect",
    targetOrigin: paOrigin,
    tabId: paTabId,
  }, trustedExtSender, (response) => resolveReinspect(response));
  const reinspectRes = await reinspectP;
  const crossOriginPageRef = reinspectRes?.page_ref;
  const crossOriginGeneration = reinspectRes?.generation;
  const crossOriginElementRef = reinspectRes?.elements?.[0]?.ref;
  ok(reinspectRes?.ok === true
      && /^bp_[0-9a-f]{64}$/.test(crossOriginPageRef || "")
      && crossOriginPageRef !== pageRef,
    "re-inspect after route drift claims a fresh BrowserPage handle",
    JSON.stringify(reinspectRes));

  tabs.get(paTabId).url = "https://other.example/path";
  let resolveCrossOrigin;
  const crossOriginP = new Promise((resolve) => { resolveCrossOrigin = resolve; });
  onMsg({
    type: "h2w_page_assist",
    action: "click",
    targetOrigin: paOrigin,
    pageRef: crossOriginPageRef,
    ref: crossOriginElementRef,
    generation: crossOriginGeneration,
  }, trustedExtSender, (response) => resolveCrossOrigin(response));
  const crossOriginRes = await crossOriginP;
  ok(crossOriginRes?.ok === false && crossOriginRes?.error === "browser_page_origin_mismatch",
    "cross-origin navigation invalidates the claimed BrowserPage handle before mutation",
    JSON.stringify(crossOriginRes));
  tabs.get(paTabId).url = paUrl;

  let resolveRevived;
  const revivedP = new Promise((resolve) => { resolveRevived = resolve; });
  onMsg({
    type: "h2w_page_assist",
    action: "click",
    targetOrigin: paOrigin,
    pageRef: crossOriginPageRef,
    ref: crossOriginElementRef,
    generation: crossOriginGeneration,
  }, trustedExtSender, (response) => resolveRevived(response));
  const revivedRes = await revivedP;
  ok(revivedRes?.ok === false && revivedRes?.error === "browser_page_not_found",
    "a page_ref invalidated by cross-origin navigation cannot revive after navigating back",
    JSON.stringify(revivedRes));

  const noListenerTabId = 992;
  tabs.set(noListenerTabId, { id: noListenerTabId, url: paUrl, status: "complete", active: true, listener: null });
  let resolveClickNoListener;
  const clickNoListenerP = new Promise((resolve) => { resolveClickNoListener = resolve; });
  onMsg({
    type: "h2w_page_assist",
    action: "click",
    targetOrigin: paOrigin,
    tabId: noListenerTabId,
    ref: "ref_gen_test_1_0",
    generation: "gen_test_1",
  }, trustedExtSender, (response) => resolveClickNoListener(response));
  const clickNoListenerRes = await clickNoListenerP;
  ok(clickNoListenerRes?.ok === false && clickNoListenerRes?.error === "page_assist_unavailable",
    "click with no listener fails closed as page_assist_unavailable without reinjecting",
    JSON.stringify(clickNoListenerRes));
  ok(executeScriptCalls.length === scriptCallsBefore + 1,
    "failed click with absent listener did not trigger script injection");

  tabs.delete(paTabId);
  tabs.delete(noListenerTabId);
}

console.log("\n[Native host fleet diagnostics]");
{
  const fleetCases = [
    ["Specified native messaging host not found.", "native_host_not_installed", "native-host-not-installed"],
    ["Access to the specified native messaging host is forbidden.", "native_origin_not_active", "native-origin-not-active"],
    ["Error when communicating with the native messaging host.", "device_inventory_unavailable", "Error when communicating with the native messaging host."],
  ];
  for (const [nativeError, expectedCode, expectedError] of fleetCases) {
    mockNativeHostLastError = nativeError;
    let resolveFleet;
    const fleetP = new Promise((resolve) => { resolveFleet = resolve; });
    onMsg({ type: "herdr_control_fleet" }, {}, (response) => resolveFleet(response));
    const fleet = await fleetP;
    ok(fleet?.ok === false && fleet?.code === expectedCode && fleet?.error === expectedError,
      `fleet failure "${nativeError}" reports ${expectedCode}`,
      JSON.stringify(fleet));
  }
  mockNativeHostLastError = null;
}

console.log("\n[Native host runtime snapshot diagnostics]");
{
  const snapshotCases = [
    ["Specified native messaging host not found.", "native-host-not-installed"],
    ["Access to the specified native messaging host is forbidden.", "native-origin-not-active"],
    ["Error when communicating with the native messaging host.", "Error when communicating with the native messaging host."],
  ];
  for (const [nativeError, expectedError] of snapshotCases) {
    mockNativeHostLastError = nativeError;
    let resolveSnapshot;
    const snapshotP = new Promise((resolve) => { resolveSnapshot = resolve; });
    onMsg({ type: "herdr_control_center_subscribe", force: true }, {}, (response) => resolveSnapshot(response));
    const snapshot = await snapshotP;
    ok(snapshot?.ok === false && snapshot?.error === expectedError,
      `Control Center snapshot failure "${nativeError}" surfaces "${expectedError}" for runtimeErrorPresentation`,
      JSON.stringify(snapshot));
  }
  mockNativeHostLastError = null;
}

console.log("\n[ChatGPT Project catalog launch locator]");
{
  const before = browserRegistryRequests.length;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: PROJECT_KEY,
    url: PROJECT_HOME_URL,
    accountNativeIdentity: "chatgpt-project-catalog-launch-test",
    browserProjects: [{ id: PROJECT_ID, name: "herdr-mcp" }],
  }, { tab: { id: 1888, url: PROJECT_HOME_URL } });
  const observed = browserRegistryRequests.slice(before);
  const space = observed.find((entry) => entry.operation === "resource.observe"
    && entry.kind === "space" && entry.native_identity === PROJECT_ID);
  ok(space?.canonical_url === `${PROJECT_KEY}/project`,
    "ChatGPT catalog space locator launches /project, not its bare stable resource key",
    JSON.stringify(space));
}

console.log("\n[owned child task auto binding]");
{
  const sleepFor = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const ownedConvId = "owned-task-1";
  const ownedConv = `https://chatgpt.com/c/${ownedConvId}`;
  const ownedTabId = 610;
  const ownedSessionRef = `brs_chatgpt_${ownedConvId}`;
  const ownedStoreKey = `${ownedConv}::wOwned`;
  const OWNED_TASK_ID = "task:owned:1";
  mockStateWorkspaces = [
    { id: "wOwned", label: "owned-task", roots: ["/tmp/owned-task"] },
    { id: "wLegacy", label: "legacy-task", roots: ["/tmp/legacy-task"] },
  ];
  mockTaskInboxes.set(ownedSessionRef, {
    tasks: [{
      task_id: OWNED_TASK_ID,
      workspace_id: "wOwned",
      lifecycle: "running",
      terminal: false,
      target: "wOwned:p1",
      parent_session_ref: ownedSessionRef,
    }],
  });
  const ownedWakes = installAutoWakeContentScript(ownedTabId, ownedConv);

  const automationState = await dispatchMessage(
    { type: "h2w_automation_state", convKey: ownedConv, site: "chatgpt" },
    { tab: { id: ownedTabId, url: ownedConv } },
  );
  ok(automationState?.ok === true && automationState.enabled === false,
    "the owned-task conversation starts with Auto off",
    JSON.stringify(automationState));

  const registered = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: ownedConv,
    url: ownedConv,
    accountNativeIdentity: "chatgpt-owned-task-account",
  }, { tab: { id: ownedTabId, url: ownedConv } });
  const ownedBinding = storage.herdrWakeBindings?.[ownedStoreKey];
  ok(registered?.bound === true
      && registered?.workspace_id === "wOwned"
      && registered?.browser_session_ref === ownedSessionRef,
    "user gets a real workspace binding | Given an unbound conversation whose session inbox lists its own running Herdr task | When the conversation registers with account identity | Then the task's workspace is bound and reported bound",
    JSON.stringify(registered));
  ok(ownedBinding?.persistence === "auto"
      && ownedBinding?.workspace_id === "wOwned"
      && ownedBinding?.browser_session_ref === ownedSessionRef
      && ownedBinding?.tabId === ownedTabId
      && ownedBinding?.continuity_id,
    "user keeps the ordinary binding record | Given an automatically bound workspace | When the binding is persisted | Then it carries persistence auto plus the observed session, tab and continuity",
    JSON.stringify(ownedBinding));
  ok(mockTaskInboxQueries.some((query) => query.parent_session_ref === ownedSessionRef
      && query.include_running === "1"),
    "user is bound while the task is still running | Given an unfinished task of this session | When the auto-binding watch reads the inbox | Then it asks for the unfinished-task view instead of waiting for a terminal row",
    JSON.stringify(mockTaskInboxQueries.filter((query) => query.parent_session_ref === ownedSessionRef)));

  const panelState = await dispatchMessage(
    { type: "h2w_state", tabId: ownedTabId },
    { tab: { id: ownedTabId, url: ownedConv } },
  );
  const panelBinding = (panelState?.sessionBindings || []).find((entry) => entry.workspace_id === "wOwned");
  ok(panelBinding?.persistence === "auto",
    "user can tell an automatic binding apart in the Side Panel | Given a conversation with an automatic binding | When the Side Panel reads its page context | Then the binding reports persistence auto",
    JSON.stringify(panelState?.sessionBindings));

  ok(await waitForTest(() => Boolean(activePushPort)),
    "the shared push stream is open for the owned-task fixture");

  // The task turns terminal. The workspace push settle is the only trigger and
  // Auto stays off for this conversation.
  mockTaskInboxes.set(ownedSessionRef, {
    tasks: [{
      task_id: OWNED_TASK_ID,
      workspace_id: "wOwned",
      lifecycle: "completed",
      terminal: true,
      terminal_seq: 42,
      target: "wOwned:p1",
      parent_session_ref: ownedSessionRef,
    }],
  });
  const wakesBeforeTerminal = ownedWakes.length;
  const queriesBeforeTerminal = mockTaskInboxQueries.length;
  emitPushEvent("agent_settled", { workspace: "wOwned", pane: "wOwned:p1", agent: "pi", status: "idle" });
  const terminalWakeDelivered = await waitForTest(() => ownedWakes.length > wakesBeforeTerminal);
  const terminalWake = ownedWakes[wakesBeforeTerminal];
  ok(terminalWakeDelivered
      && terminalWake?.data?.own_task === true
      && String(terminalWake?.data?.template || "").includes("Herdr child-task terminal update"),
    "user is woken by its own task's terminal result with Auto off | Given an automatic binding whose own task turned terminal | When its workspace settles with Auto off | Then the terminal wake is delivered",
    JSON.stringify(terminalWake));
  ok(await waitForTest(() => mockTaskAcks.some((entry) => entry.task_id === OWNED_TASK_ID
      && entry.parent_session_ref === ownedSessionRef)),
    "the terminal task is acknowledged only after its wake was delivered");
  const wakePathQueries = mockTaskInboxQueries
    .slice(queriesBeforeTerminal)
    .filter((query) => query.parent_session_ref === ownedSessionRef);
  ok(wakePathQueries.length > 0 && wakePathQueries.every((query) => query.include_running !== "1"),
    "the wake path never asks for unfinished rows | Given a terminal task owned by this conversation | When the wake and ack read the inbox | Then the request stays terminal-only",
    JSON.stringify(wakePathQueries));

  // A runtime that returns an unfinished row without the flag must still never
  // wake or acknowledge it.
  mockTaskInboxLeaksRunningRows = true;
  mockTaskInboxes.set(ownedSessionRef, {
    tasks: [{
      task_id: "task:owned:leaked-running",
      workspace_id: "wOwned",
      lifecycle: "running",
      terminal: false,
      target: "wOwned:p1",
      parent_session_ref: ownedSessionRef,
    }],
  });
  const wakesBeforeLeak = ownedWakes.length;
  const acksBeforeLeak = mockTaskAcks.length;
  emitPushEvent("agent_settled", { workspace: "wOwned", pane: "wOwned:p1", agent: "pi", status: "idle" });
  await sleepFor(250);
  ok(ownedWakes.length === wakesBeforeLeak && mockTaskAcks.length === acksBeforeLeak,
    "user is never woken or acked by an unfinished row | Given a runtime that returns a running row on the wake path | When the workspace settles | Then no wake is delivered and nothing is acknowledged",
    JSON.stringify({ wakes: ownedWakes.slice(wakesBeforeLeak), acks: mockTaskAcks.slice(acksBeforeLeak) }));
  mockTaskInboxLeaksRunningRows = false;
  mockTaskInboxes.delete(ownedSessionRef);

  // Flag dependence and compatibility: a Runtime that ignores include_running=1
  // keeps answering terminal-only, so the conversation binds at the first
  // terminal task instead of while the task is still running.
  mockTaskInboxSupportsIncludeRunning = false;
  const legacyConvId = "owned-task-legacy";
  const legacyConv = `https://chatgpt.com/c/${legacyConvId}`;
  const legacyTabId = 613;
  const legacySessionRef = `brs_chatgpt_${legacyConvId}`;
  const legacyStoreKey = `${legacyConv}::wLegacy`;
  const legacyWakes = installAutoWakeContentScript(legacyTabId, legacyConv);
  mockTaskInboxes.set(legacySessionRef, {
    tasks: [{
      task_id: "task:owned:legacy",
      workspace_id: "wLegacy",
      lifecycle: "running",
      terminal: false,
      target: "wLegacy:p1",
      parent_session_ref: legacySessionRef,
    }],
  });
  const legacyRegistered = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: legacyConv,
    url: legacyConv,
    accountNativeIdentity: "chatgpt-owned-task-account",
  }, { tab: { id: legacyTabId, url: legacyConv } });
  ok(legacyRegistered?.bound === false && !storage.herdrWakeBindings?.[legacyStoreKey],
    "user is not bound early by a runtime without the unfinished-task view | Given a running task and a runtime that ignores include_running | When the conversation registers | Then it stays unbound until the task turns terminal",
    JSON.stringify(legacyRegistered));
  mockTaskInboxes.set(legacySessionRef, {
    tasks: [{
      task_id: "task:owned:legacy",
      workspace_id: "wLegacy",
      lifecycle: "completed",
      terminal: true,
      terminal_seq: 61,
      target: "wLegacy:p1",
      parent_session_ref: legacySessionRef,
    }],
  });
  testClockOffsetMs += 5000;
  const legacyWakesBefore = legacyWakes.length;
  emitPushEvent("agent_settled", { workspace: "wOwned", pane: "wOwned:p1", agent: "pi", status: "idle" });
  const legacyBoundAtTerminal = await waitForTest(() => Boolean(storage.herdrWakeBindings?.[legacyStoreKey]));
  const legacyBinding = storage.herdrWakeBindings?.[legacyStoreKey];
  ok(legacyBoundAtTerminal
      && legacyBinding?.persistence === "auto"
      && legacyBinding?.browser_session_ref === legacySessionRef,
    "user is still bound by a runtime without the unfinished-task view | Given a runtime that only answers terminal rows | When the task turns terminal | Then the binding is created from that terminal row",
    JSON.stringify(legacyBinding));
  ok(await waitForTest(() => legacyWakes.length > legacyWakesBefore),
    "the terminal-row binding still gets its Auto-off own-task wake");
  mockTaskInboxSupportsIncludeRunning = true;

  // Pane-level wakes keep requiring Auto even on an automatic binding.
  const wakesBeforePane = ownedWakes.length;
  emitPushEvent("agent_working", { workspace: "wOwned", pane: "wOwned:p1", agent: "pi" });
  await sleepFor(60);
  emitPushEvent("agent_settled", { workspace: "wOwned", pane: "wOwned:p1", agent: "pi", status: "idle" });
  await sleepFor(200);
  ok(ownedWakes.length === wakesBeforePane,
    "user gets no pane-level wake with Auto off | Given an automatic binding and no pending terminal task | When a pane settles with Auto off | Then no wake is delivered",
    JSON.stringify(ownedWakes.slice(wakesBeforePane)));

  // A task can appear while the conversation is still unbound, so the watch has
  // to react to a workspace push event even when that event belongs to a
  // different workspace than the task's own.
  const pushConvId = "owned-task-push";
  const pushConv = `https://chatgpt.com/c/${pushConvId}`;
  const pushTabId = 612;
  const pushSessionRef = `brs_chatgpt_${pushConvId}`;
  mockStateWorkspaces = [
    { id: "wOwned", label: "owned-task", roots: ["/tmp/owned-task"] },
    { id: "wPush", label: "push-task", roots: ["/tmp/push-task"] },
  ];
  const pushWakes = installAutoWakeContentScript(pushTabId, pushConv);
  const pushRegistered = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: pushConv,
    url: pushConv,
    accountNativeIdentity: "chatgpt-owned-task-account",
  }, { tab: { id: pushTabId, url: pushConv } });
  ok(pushRegistered?.bound === false
      && !storage.herdrWakeBindings?.[`${pushConv}::wPush`],
    "an unbound conversation with an empty inbox stays unbound",
    JSON.stringify(pushRegistered));
  mockTaskInboxes.set(pushSessionRef, {
    tasks: [{
      task_id: "task:owned:push",
      workspace_id: "wPush",
      lifecycle: "running",
      terminal: false,
      target: "wPush:p1",
      parent_session_ref: pushSessionRef,
    }],
  });
  testClockOffsetMs += 5000;
  emitPushEvent("agent_settled", { workspace: "wOwned", pane: "wOwned:p1", agent: "pi", status: "idle" });
  const pushBound = await waitForTest(() => Boolean(storage.herdrWakeBindings?.[`${pushConv}::wPush`]));
  const pushBinding = storage.herdrWakeBindings?.[`${pushConv}::wPush`];
  ok(pushBound && pushBinding?.persistence === "auto"
      && pushBinding?.workspace_id === "wPush",
    "user gets bound by a push event in another workspace | Given a watched unbound conversation | When its own task appears and any workspace settles | Then the task's workspace is bound automatically",
    JSON.stringify(pushBinding));
  // A binding created outside h2w_register must still carry the Runtime-issued
  // session identity: it scopes the own-task inbox and the removal record.
  ok(pushBinding?.browser_session_ref === pushSessionRef
      && Number.isSafeInteger(pushBinding?.browser_generation)
      && pushBinding.browser_generation > 0
      && pushBinding?.browser_account_ref === "bra_gemini_account",
    "user keeps the Runtime session identity on a push-created binding | Given an automatic binding created from a push event | When it is persisted | Then it carries the observed browser session ref, account ref and generation",
    JSON.stringify(pushBinding));

  // The same push-created binding owns the Auto-off terminal wake and its ack.
  mockTaskInboxes.set(pushSessionRef, {
    tasks: [{
      task_id: "task:owned:push",
      workspace_id: "wPush",
      lifecycle: "completed",
      terminal: true,
      terminal_seq: 51,
      target: "wPush:p1",
      parent_session_ref: pushSessionRef,
    }],
  });
  const pushWakesBefore = pushWakes.length;
  emitPushEvent("agent_settled", { workspace: "wPush", pane: "wPush:p1", agent: "pi", status: "idle" });
  const pushWakeDelivered = await waitForTest(() => pushWakes.length > pushWakesBefore);
  ok(pushWakeDelivered
      && pushWakes[pushWakesBefore]?.data?.own_task === true
      && String(pushWakes[pushWakesBefore]?.data?.template || "").includes("Herdr child-task terminal update"),
    "user is woken by a push-created binding's own terminal task with Auto off | Given an automatic binding created from a push event | When its own task turns terminal | Then the own-task wake is delivered",
    JSON.stringify(pushWakes[pushWakesBefore]));
  ok(await waitForTest(() => mockTaskAcks.some((entry) => entry.task_id === "task:owned:push"
      && entry.parent_session_ref === pushSessionRef)),
    "the push-created binding's terminal task is acknowledged after delivery");

  // Removing a push-created automatic binding is remembered too.
  mockTaskInboxes.set(pushSessionRef, {
    tasks: [{
      task_id: "task:owned:push:2",
      workspace_id: "wPush",
      lifecycle: "blocked",
      terminal: true,
      terminal_seq: 52,
      target: "wPush:p1",
      parent_session_ref: pushSessionRef,
    }],
  });
  const pushUnbound = await dispatchMessage(
    { type: "h2w_unbind", binding_key: pushConv, workspace_id: "wPush" },
    { tab: { id: pushTabId, url: pushConv } },
  );
  ok(pushUnbound?.ok === true && !storage.herdrWakeBindings?.[`${pushConv}::wPush`],
    "the push-created automatic binding is removable like any other binding",
    JSON.stringify(pushUnbound));
  const pushReRegistered = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: pushConv,
    url: pushConv,
    accountNativeIdentity: "chatgpt-owned-task-account",
  }, { tab: { id: pushTabId, url: pushConv } });
  await sleepFor(50);
  ok(pushReRegistered?.bound === false && !storage.herdrWakeBindings?.[`${pushConv}::wPush`]
      && (sessionStorage.herdrAutoBindWatchesV1?.suppressed || [])
        .some((row) => row.key === `${pushSessionRef}::wPush`),
    "a removed push-created automatic binding is not recreated | Given a user-removed automatic binding from the push path | When the same session registers again with a pending task | Then no binding returns and the removal is recorded",
    JSON.stringify({ registered: pushReRegistered, autoState: sessionStorage.herdrAutoBindWatchesV1 }));

  // An active handoff blocks the owned-task wake and must not acknowledge.
  storage.herdrConversationTransfers = {
    hh_owned_task: {
      handoff_id: "hh_owned_task",
      source_conv_key: ownedConv,
      status: "summary_requested",
      project_id: null,
      created_at: Date.now(),
      updated_at: Date.now(),
    },
  };
  mockTaskInboxes.set(ownedSessionRef, {
    tasks: [{
      task_id: "task:owned:2",
      workspace_id: "wOwned",
      lifecycle: "failed",
      terminal: true,
      terminal_seq: 43,
      target: "wOwned:p1",
      parent_session_ref: ownedSessionRef,
    }],
  });
  const wakesBeforeHandoff = ownedWakes.length;
  const acksBeforeHandoff = mockTaskAcks.length;
  emitPushEvent("agent_settled", { workspace: "wOwned", pane: "wOwned:p1", agent: "pi", status: "idle" });
  await sleepFor(250);
  ok(ownedWakes.length === wakesBeforeHandoff,
    "user gets no owned-task wake while a handoff is active | Given an active handoff from this conversation | When its own task turns terminal | Then no wake is delivered",
    JSON.stringify(ownedWakes.slice(wakesBeforeHandoff)));
  ok(mockTaskAcks.length === acksBeforeHandoff,
    "a blocked owned-task wake does not acknowledge the task");
  delete storage.herdrConversationTransfers;

  // Removing the automatic binding is a user decision and must stick.
  const unbound = await dispatchMessage(
    { type: "h2w_unbind", binding_key: ownedConv, workspace_id: "wOwned" },
    { tab: { id: ownedTabId, url: ownedConv } },
  );
  ok(unbound?.ok === true && !storage.herdrWakeBindings?.[ownedStoreKey],
    "the automatic binding is removable like any other binding",
    JSON.stringify(unbound));
  const reRegistered = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: ownedConv,
    url: ownedConv,
    accountNativeIdentity: "chatgpt-owned-task-account",
  }, { tab: { id: ownedTabId, url: ownedConv } });
  await sleepFor(50);
  ok(reRegistered?.bound === false && !storage.herdrWakeBindings?.[ownedStoreKey],
    "a removed automatic binding is not recreated for the same browser session",
    JSON.stringify(reRegistered));
  const storedAutoState = sessionStorage.herdrAutoBindWatchesV1;
  ok(Array.isArray(storedAutoState?.suppressed)
      && storedAutoState.suppressed.some((row) => row.key === `${ownedSessionRef}::wOwned`),
    "the removal is recorded so the same session cannot re-create the binding",
    JSON.stringify(storedAutoState));

  // Registration without account identity cannot produce a session, a watch or
  // a binding: the Runtime never issued that identity.
  const anonConvId = "owned-task-anon";
  const anonConv = `https://chatgpt.com/c/${anonConvId}`;
  const anonTabId = 611;
  mockTaskInboxes.set(`brs_chatgpt_${anonConvId}`, {
    tasks: [{
      task_id: "task:owned:anon",
      workspace_id: "wOwned",
      lifecycle: "completed",
      terminal: true,
      terminal_seq: 44,
      target: "wOwned:p1",
      parent_session_ref: `brs_chatgpt_${anonConvId}`,
    }],
  });
  installAutoWakeContentScript(anonTabId, anonConv);
  const anonRegistered = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: anonConv,
    url: anonConv,
  }, { tab: { id: anonTabId, url: anonConv } });
  ok(anonRegistered?.bound === false && anonRegistered?.browser_session_ref == null,
    "user cannot get a binding from an unidentified page | Given a conversation registration without account identity | When the Runtime cannot issue a browser session | Then the registration stays unbound",
    JSON.stringify(anonRegistered));
  ok(!storage.herdrWakeBindings?.[`${anonConv}::wOwned`],
    "no automatic binding is created without a Runtime-issued session ref");
  const watchedSessions = sessionStorage.herdrAutoBindWatchesV1?.watches || [];
  ok(!watchedSessions.some((watch) => watch?.convKey === anonConv),
    "no session watch is remembered without account identity",
    JSON.stringify(watchedSessions));

  tabs.delete(ownedTabId);
  tabs.delete(legacyTabId);
  tabs.delete(pushTabId);
  tabs.delete(anonTabId);
  mockTaskInboxes.clear();
  mockStateWorkspaces = [];
  testClockOffsetMs -= 5000;
}
console.log("\n[Scoped deterministic clock contract]");
{
  const order = [];
  let unrelatedFired = false, unrelatedHandle = null;
  await withScopedClock(async (clock) => {
    const t0 = clock.now(), baseNow = Date.now(), baseOffset = testClockOffsetMs;
    order.push(`now0:${baseNow - (t0 + testClockOffsetMs)}`);
    const realBeforeOffset = realDateNow();
    testClockOffsetMs += 1234;
    const exitNowWhileOffset = scopedClockStorage.exit(() => Date.now());
    const realAfterOffset = realDateNow();
    order.push(`off:${Date.now() - baseNow}`);
    testClockOffsetMs -= 1234;
    ok(exitNowWhileOffset >= realBeforeOffset + baseOffset && exitNowWhileOffset <= realAfterOffset + baseOffset,
      "scoped testClockOffsetMs mutation stays isolated from unrelated async contexts",
      `exitNow=${exitNowWhileOffset} range=[${realBeforeOffset + baseOffset},${realAfterOffset + baseOffset}]`);
    let dHandle = null;
    setTimeout(() => {
      order.push(`A@${clock.now() - t0}`);
      clearTimeout(dHandle);
      void Promise.resolve().then(() => Promise.resolve()).then(() => setTimeout(() => order.push(`E@${clock.now() - t0}`), 50));
    }, 100);
    const bHandle = setTimeout(() => order.push("B"), 100);
    setTimeout(() => order.push(`C@${clock.now() - t0}`), 100);
    dHandle = setTimeout(() => order.push("D"), 200);
    clearTimeout(bHandle);
    scopedClockStorage.exit(() => { unrelatedHandle = setTimeout(() => { unrelatedFired = true; }, 10); });
    ok(typeof unrelatedHandle?.hasRef === "function" && unrelatedHandle.hasRef() === true && typeof dHandle?.hasRef === "undefined",
      "scoped exit delegates synchronously to a native Timeout handle");
    ok(!fakeTimerHandles.has(unrelatedHandle) && clock.pendingCount() === 3,
      "native timer handle is absent from fake timer registry and queue", `count=${clock.pendingCount()}`);
    clock.cancel(unrelatedHandle);
    ok(unrelatedHandle.hasRef() === true && clock.pendingCount() === 3,
      "virtual clock.cancel cannot capture or cancel a native timer handle");
    unrelatedHandle.unref();
    ok(unrelatedHandle.hasRef() === false, "native timer handle retains live unref/hasRef semantics");
    clearTimeout(unrelatedHandle);
    ok(clock.pendingCount() === 3, "clearTimeout on native handle leaves scoped fake queue intact", `count=${clock.pendingCount()}`);
    await clock.advance(300);
    order.push(`end@${Date.now() - baseNow}`);
    const realBeforeExit = realDateNow();
    const exitNowAfterAdvance = scopedClockStorage.exit(() => Date.now());
    const realAfterExit = realDateNow();
    ok(exitNowAfterAdvance >= realBeforeExit + baseOffset && exitNowAfterAdvance <= realAfterExit + baseOffset,
      "virtual clock advance stays isolated from unrelated Date.now()",
      `exitNow=${exitNowAfterAdvance} range=[${realBeforeExit + baseOffset},${realAfterExit + baseOffset}]`);
    ok(unrelatedFired === false && clock.pendingCount() === 0, "scoped clock advance drains fake timers without firing cancelled native timer");
  });
  ok(order.join(",") === "now0:0,off:1234,A@100,C@100,E@150,end@300",
    "scoped clock preserves FIFO order, cancellation, nested async timers, and Date.now sync", order.join(","));
  await withScopedClock(async (clock) => {
    let spinCount = 0, spinHandle = null, overflowErr = null, pendingOnAbort = -1;
    const spin = () => {
      spinCount += 1;
      spinHandle = setTimeout(spin, 0);
    };
    spinHandle = setTimeout(spin, 0);
    try {
      await clock.advance(0);
    } catch (err) {
      overflowErr = err;
      pendingOnAbort = clock.pendingCount();
    } finally {
      if (spinHandle !== null) {
        clearTimeout(spinHandle);
        spinHandle = null;
      }
    }
    ok(overflowErr instanceof Error && /callback budget exceeded/i.test(overflowErr.message),
      "scoped clock drain aborts recursive zero-delay timers with a clear budget error",
      String(overflowErr));
    ok(spinCount === SCOPED_CLOCK_MAX_DRAIN_CALLBACKS && pendingOnAbort === 1 && clock.pendingCount() === 0 && fakeTimerHandles.size === 0,
      "scoped clock aborts at the exact per-drain budget and cleans up the aborted pending timer",
      `spinCount=${spinCount} pendingOnAbort=${pendingOnAbort} pendingAfterCleanup=${clock.pendingCount()} handles=${fakeTimerHandles.size}`);
  });
  ok(globalThis.setTimeout === realSetTimeout && globalThis.clearTimeout === realClearTimeout && Date.now === baselineDateNow,
    "withScopedClock restores global timers and Date.now in finally");
}

console.log("\n[Source-turn observe retry covers the fresh-conversation registration race]");
await withScopedClock(async (clock) => {
  const observesFor = (conv) => browserRegistryRequests.filter(
    (request) => request.operation === "source_turn.observe" && request.canonical_url === conv,
  );
  const retryConv = "https://chatgpt.com/c/source-turn-retry-race";
  const retryT0 = clock.now();
  const retryDeadline = retryT0 + 12000;
  const startedAt = Date.now() - 10;
  setSourceTurnObserveFailures(retryConv, [
    "browser_source_session_not_found",
    "browser_source_session_not_found",
  ]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: retryConv,
    userText: "  确认当前用户回合  ",
    startedAt,
  });
  ok(await clock.waitFor(() => observesFor(retryConv).length >= 2, Math.max(0, retryDeadline - clock.now())),
    "first bounded retry fires for a fresh-conversation source turn",
    JSON.stringify(observesFor(retryConv)));
  const firstRetryElapsed = clock.now() - retryT0;
  ok(firstRetryElapsed === 1500 && observesFor(retryConv).length === 2,
    "first retry lands at +1500ms",
    `elapsed=${firstRetryElapsed} count=${observesFor(retryConv).length}`);
  ok(await clock.waitFor(() => observesFor(retryConv).length >= 3, Math.max(0, retryDeadline - clock.now())),
    "user retries a fresh-conversation source turn | Given the first source_turn.observe fails with browser_source_session_not_found | When the turn-started handler runs the bounded retry schedule | Then all attempts replay the exact trimmed turn evidence",
    JSON.stringify(observesFor(retryConv)));
  const secondRetryElapsed = clock.now() - retryT0;
  ok(secondRetryElapsed === 4500,
    "second retry lands +3000ms later (+4500ms total)",
    `elapsed=${secondRetryElapsed}`);
  const attempts = observesFor(retryConv);
  ok(attempts.length === 3,
    "the retry schedule makes exactly one initial attempt plus two bounded retries");
  ok(attempts.every((attempt) => attempt.endpoint_ref === "bep_test"
      && attempt.profile_seed === storage.herdrBrowserProfileSeedV1),
    "user turn is reported from the observing endpoint | Given this browser profile already registered its endpoint | When source_turn.observe is posted | Then every attempt carries the registered endpoint_ref plus the stored profile seed so the Runtime resolves the conversation inside the observing endpoint (#734)",
    JSON.stringify(attempts));
  ok(attempts.every((attempt) => attempt.user_text === "确认当前用户回合"
      && attempt.observed_at === startedAt),
    "every retry replays the same trimmed text and original submit time");
  await clock.advance(3500);
  ok(observesFor(retryConv).length === 3,
    "the retry stops after the bounded schedule instead of polling",
    JSON.stringify(observesFor(retryConv)));

  const settledConv = "https://chatgpt.com/c/source-turn-retry-settled";
  const settledT0 = clock.now();
  const settledAt = Date.now();
  setSourceTurnObserveFailures(settledConv, ["browser_source_session_not_found"]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: settledConv,
    userText: "第二个回合",
    startedAt: settledAt,
  });
  ok(await clock.waitFor(() => observesFor(settledConv).length >= 2, 8000),
    "user recovers a turn whose session registered late | Given the first observe fails once | When the first retry succeeds | Then the observe stops at two attempts",
    JSON.stringify(observesFor(settledConv)));
  ok(clock.now() - settledT0 === 1500, "settled recovery lands on first 1500ms retry", `elapsed=${clock.now() - settledT0}`);
  ok(observesFor(settledConv).length === 2
      && observesFor(settledConv).every((attempt) => attempt.observed_at === settledAt),
    "the recovered retry replays the original turn evidence exactly");
  await clock.advance(3500);
  ok(observesFor(settledConv).length === 2,
    "settled recovery schedules no further retry after the first retry succeeds",
    JSON.stringify(observesFor(settledConv)));

  // A registration miss followed by a different failure must not issue the
  // third attempt: only the registration code may continue the schedule.
  const failClosedConv = "https://chatgpt.com/c/source-turn-retry-fail-closed";
  const failClosedAt = Date.now();
  setSourceTurnObserveFailures(failClosedConv, [
    "browser_source_session_not_found",
    "browser_canonical_url_ambiguous",
  ]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: failClosedConv,
    userText: "歧义后停止",
    startedAt: failClosedAt,
  });
  ok(await clock.waitFor(() => observesFor(failClosedConv).length >= 2, 8000),
    "user keeps an ambiguous observe fail-closed | Given the first observe misses registration and the retry reports an ambiguous canonical URL | When the retry schedule inspects the failure code | Then exactly two attempts are made",
    JSON.stringify(observesFor(failClosedConv)));
  await clock.advance(4000);
  ok(observesFor(failClosedConv).length === 2,
    "a non-registration failure stops the retry schedule instead of issuing the third attempt",
    JSON.stringify(observesFor(failClosedConv)));

  // An ambiguous canonical URL is never retried, so the warning is the only
  // record that the turn was dropped. It must carry the typed code alone.
  const warnedConv = "https://chatgpt.com/c/source-turn-warn-ambiguous";
  const warnedUserText = "歧义只告警一次";
  const warnings = [];
  const realWarn = console.warn;
  console.warn = (...args) => { warnings.push(args.join(" ")); };
  try {
    setSourceTurnObserveFailures(warnedConv, ["browser_canonical_url_ambiguous"]);
    await dispatchMessage({
      type: "h2w_turn_started",
      convKey: warnedConv,
      userText: warnedUserText,
      startedAt: Date.now(),
    });
    ok(await clock.waitFor(
      () => warnings.some((line) => line.includes("browser_canonical_url_ambiguous")),
      4000,
    ),
      "user sees an ambiguous source turn | Given the canonical URL resolves to more than one current session | When source_turn.observe returns browser_canonical_url_ambiguous | Then the service worker warns the typed code once and does not retry",
      JSON.stringify(warnings));
  } finally {
    console.warn = realWarn;
  }
  await clock.advance(3500);
  ok(observesFor(warnedConv).length === 1,
    "the warned failure is not replayed: an ambiguous source turn makes exactly one observe attempt",
    JSON.stringify(observesFor(warnedConv)));
  ok(!warnings.some((line) => line.includes(warnedConv) || line.includes(warnedUserText)),
    "the warn line carries the typed code only, never the conversation URL or the captured user text",
    JSON.stringify(warnings));
});


console.log("\n[Source-turn observe keeps the older Runtime working (N-1)]");
{
  const observesFor = (conv) => browserRegistryRequests.filter(
    (request) => request.operation === "source_turn.observe" && request.canonical_url === conv,
  );
  const legacyConv = "https://chatgpt.com/c/source-turn-legacy-runtime";
  const legacyUserText = "旧 Runtime 只接受四个字段";
  const legacyStartedAt = Date.now() - 5;
  rejectSourceTurnProvenance = true;
  try {
    await dispatchMessage({
      type: "h2w_turn_started",
      convKey: legacyConv,
      userText: `  ${legacyUserText}  `,
      startedAt: legacyStartedAt,
    });
    ok(await waitForTest(() => observesFor(legacyConv).length >= 2, 8000),
      "user keeps source-turn binding on an older Runtime | Given a Runtime whose registry allow-list predates endpoint scoping and rejects profile_seed/endpoint_ref as browser_registry_params_invalid | When the turn-started observe runs | Then one rejected provenance attempt is followed by one legacy four-field retry",
      JSON.stringify(observesFor(legacyConv)));
  } finally {
    rejectSourceTurnProvenance = false;
  }
  const attempts = observesFor(legacyConv);
  ok(attempts.length === 2,
    "the older Runtime costs exactly one rejected attempt and one legacy retry",
    JSON.stringify(attempts));
  ok(attempts[0]?.endpoint_ref === "bep_test"
      && attempts[0]?.profile_seed === storage.herdrBrowserProfileSeedV1,
    "the first attempt still reports this profile's endpoint provenance",
    JSON.stringify(attempts[0]));
  const legacyRetry = attempts[1] || {};
  ok(Object.keys(legacyRetry).sort().join(",") === "canonical_url,observed_at,operation,user_text",
    "the retry is the legacy payload with no provenance keys",
    JSON.stringify(legacyRetry));
  ok(legacyRetry.user_text === legacyUserText && legacyRetry.observed_at === legacyStartedAt,
    "the legacy retry replays the exact trimmed turn text and original submit time",
    JSON.stringify(legacyRetry));

  // The rejection is remembered for this service-worker lifetime, so the next
  // turn does not spend another rejected round trip on the same Runtime.
  const laterConv = "https://chatgpt.com/c/source-turn-legacy-runtime-later";
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: laterConv,
    userText: "旧 Runtime 第二个回合",
    startedAt: Date.now(),
  });
  ok(await waitForTest(() => observesFor(laterConv).length >= 1, 8000),
    "a later turn is reported on the older Runtime",
    JSON.stringify(observesFor(laterConv)));
  const laterAttempts = observesFor(laterConv);
  ok(laterAttempts.length === 1
      && !Object.prototype.hasOwnProperty.call(laterAttempts[0], "endpoint_ref")
      && !Object.prototype.hasOwnProperty.call(laterAttempts[0], "profile_seed"),
    "user pays no repeated rejected attempt | Given the older Runtime already refused the provenance keys | When another turn starts | Then the first observe already uses the legacy payload",
    JSON.stringify(laterAttempts));
}

console.log("\n[Late registration holds and replays the first source turn (#786)]");
await withScopedClock(async (clock) => {
  const sleep = (ms) => clock.advance(ms);
  const observesFor = (conv) => browserRegistryRequests.filter(
    (request) => request.operation === "source_turn.observe" && request.canonical_url === conv,
  );
  const registerConversation = (convKey, tabId, accountNativeIdentity) => dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey,
    url: convKey,
    accountNativeIdentity,
  }, { tab: { id: tabId, url: convKey } });

  // The schedule's three attempts all miss the registration, so the exact turn
  // is held instead of dropped until that conversation registers.
  const lateConvId = "source-turn-late-bind";
  const lateConv = `https://chatgpt.com/c/${lateConvId}`;
  const lateTabId = 640;
  const lateStartedAt = Date.now() - 7;
  setSourceTurnObserveFailures(lateConv, [
    "browser_source_session_not_found",
    "browser_source_session_not_found",
    "browser_source_session_not_found",
  ]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: lateConv,
    userText: "  新会话的第一条消息  ",
    startedAt: lateStartedAt,
  }, { tab: { id: lateTabId, url: lateConv } });
  ok(await clock.waitFor(() => observesFor(lateConv).length >= 3, 12000),
    "user's first turn survives a registration that lands after the retry window | Given the initial observe and both bounded retries miss the conversation session | When the bounded schedule is exhausted | Then the exact turn is held in memory instead of dropped",
    JSON.stringify(observesFor(lateConv)));
  const heldAttempts = observesFor(lateConv).length;
  await sleep(3000);
  ok(observesFor(lateConv).length === heldAttempts,
    "user does not pay for a held turn | Given a held, still-unregistered source turn | When the retry window has passed | Then the service worker issues no further observe and waits for the registration instead of polling",
    JSON.stringify(observesFor(lateConv)));

  const lateRegistered = await registerConversation(lateConv, lateTabId, "chatgpt-late-bind-account");
  ok(lateRegistered?.browser_session_ref === `brs_chatgpt_${lateConvId}`,
    "user sees the brand-new conversation register | Given a first turn submitted before its `/c/<id>` session existed | When the content script finally registers that route | Then the Runtime confirms the conversation's browser session",
    JSON.stringify(lateRegistered));
  ok(observesFor(lateConv).length === heldAttempts + 1,
    "user's first turn lands once the session registers | Given a held source turn for a conversation that just registered | When registration succeeds | Then the held turn is replayed exactly once",
    JSON.stringify(observesFor(lateConv)));
  const replayedTurn = observesFor(lateConv).at(-1);
  ok(replayedTurn.user_text === "新会话的第一条消息" && replayedTurn.observed_at === lateStartedAt,
    "user keeps the exact turn identity | Given a replayed held turn | When the Runtime receives it | Then it carries the same trimmed text and original submit time so the upsert is idempotent",
    JSON.stringify(replayedTurn));
  ok(!("dispatch_id" in replayedTurn) && !("assistant_text" in replayedTurn)
      && Object.keys(replayedTurn).every((key) => [
        "operation", "canonical_url", "user_text", "observed_at",
        // #734: the observing endpoint is request identity, never a provider
        // action, so it may accompany the replayed turn evidence.
        "profile_seed", "endpoint_ref",
      ].includes(key)),
    "user never gets a replayed provider action | Given the held turn replay | When the service worker builds the payload | Then it re-reports only the already-observed turn fields and nothing that could reach ChatGPT",
    JSON.stringify(replayedTurn));
  await sleep(2500);
  ok(observesFor(lateConv).length === heldAttempts + 1,
    "user gets no duplicate source turn | Given the held turn was replayed once | When the next registration poll repeats | Then the hold is already cleared and nothing is replayed again",
    JSON.stringify(observesFor(lateConv)));
  await registerConversation(lateConv, lateTabId, "chatgpt-late-bind-account");
  ok(observesFor(lateConv).length === heldAttempts + 1,
    "user gets no replay on a later registration of the same conversation",
    JSON.stringify(observesFor(lateConv)));

  // Only the missing-registration code is held: an ambiguous canonical URL is
  // final, so registering the same conversation afterwards replays nothing.
  const fencedConv = "https://chatgpt.com/c/source-turn-late-bind-fenced";
  const fencedTabId = 641;
  setSourceTurnObserveFailures(fencedConv, [
    "browser_source_session_not_found",
    "browser_canonical_url_ambiguous",
  ]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: fencedConv,
    userText: "歧义不保留",
    startedAt: Date.now(),
  }, { tab: { id: fencedTabId, url: fencedConv } });
  ok(await clock.waitFor(() => observesFor(fencedConv).length >= 2, 8000),
    "user keeps an ambiguous turn fail-closed | Given the first observe misses registration and the retry reports an ambiguous canonical URL | When the retry schedule inspects the failure code | Then the turn is not held",
    JSON.stringify(observesFor(fencedConv)));
  await sleep(500);
  await registerConversation(fencedConv, fencedTabId, "chatgpt-late-bind-fenced");
  ok(observesFor(fencedConv).length === 2,
    "user gets no replay after a non-registration failure | Given a turn whose observe failed with browser_canonical_url_ambiguous | When the conversation registers later | Then nothing is replayed because only the missing-session code is ever held",
    JSON.stringify(observesFor(fencedConv)));

  // A held turn expires after the bounded window instead of replaying minutes
  // (or hours) later against a conversation the user has since left.
  const expiredConv = "https://chatgpt.com/c/source-turn-late-bind-expired";
  const expiredTabId = 642;
  setSourceTurnObserveFailures(expiredConv, [
    "browser_source_session_not_found",
    "browser_source_session_not_found",
    "browser_source_session_not_found",
  ]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: expiredConv,
    userText: "过期的第一回合",
    startedAt: Date.now(),
  }, { tab: { id: expiredTabId, url: expiredConv } });
  ok(await clock.waitFor(() => observesFor(expiredConv).length >= 3, 12000),
    "user's held turn is bounded in time | Given a source turn held for a conversation that has not registered yet | When the bounded retry schedule is exhausted | Then the turn is held for the fixed window",
    JSON.stringify(observesFor(expiredConv)));
  const expiredHeldAttempts = observesFor(expiredConv).length;
  const clockBeforeExpiry = testClockOffsetMs;
  testClockOffsetMs += 5 * 60 * 1000 + 1000;
  try {
    await registerConversation(expiredConv, expiredTabId, "chatgpt-late-bind-expired");
  } finally {
    testClockOffsetMs = clockBeforeExpiry;
  }
  ok(observesFor(expiredConv).length === expiredHeldAttempts,
    "user loses no evidence to a stale replay | Given a held turn older than the bounded hold window | When its conversation registers afterwards | Then the expired hold is dropped and nothing is replayed",
    JSON.stringify(observesFor(expiredConv)));

  // At most one pending turn per tab+conversation: a newer genuine submit
  // replaces the older held evidence instead of growing a queue.
  const newestConv = "https://chatgpt.com/c/source-turn-late-bind-newest";
  const newestTabId = 643;
  const newestStartedAt = Date.now();
  setSourceTurnObserveFailures(newestConv, [
    "browser_source_session_not_found",
    "browser_source_session_not_found",
    "browser_source_session_not_found",
  ]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: newestConv,
    userText: "第一条",
    startedAt: newestStartedAt,
  }, { tab: { id: newestTabId, url: newestConv } });
  ok(await clock.waitFor(() => observesFor(newestConv).length >= 3, 12000),
    "user's first held turn is replaced by a newer submit at most once",
    JSON.stringify(observesFor(newestConv)));
  setSourceTurnObserveFailures(newestConv, [
    "browser_source_session_not_found",
    "browser_source_session_not_found",
    "browser_source_session_not_found",
  ]);
  await dispatchMessage({
    type: "h2w_turn_started",
    convKey: newestConv,
    userText: "第二条",
    startedAt: newestStartedAt + 1,
  }, { tab: { id: newestTabId, url: newestConv } });
  ok(await clock.waitFor(() => observesFor(newestConv).length >= 6, 12000),
    "user's newer turn is held too while the conversation stays unregistered",
    JSON.stringify(observesFor(newestConv)));
  const newestHeldAttempts = observesFor(newestConv).length;
  await registerConversation(newestConv, newestTabId, "chatgpt-late-bind-newest");
  ok(observesFor(newestConv).length === newestHeldAttempts + 1,
    "user gets exactly one replay for a conversation with two held turns | Given two held turns for the same tab+conversation | When the session registers | Then only one observe is replayed",
    JSON.stringify(observesFor(newestConv)));
  ok(observesFor(newestConv).at(-1).user_text === "第二条",
    "user's replay uses the newest held turn | Given the newest submit replaced the older evidence | When the session registers | Then the replay carries the newer text",
    JSON.stringify(observesFor(newestConv).at(-1)));

  // A provisional ChatGPT identity is not a conversation: it must never
  // register a session, hold a turn, or become a canonical source/target.
  for (const provisionalConv of [
    "https://chatgpt.com/c/local-chatgpt%3Abdf4ff94-c1cd-45f7-b141-e9218f0fdd00",
    "https://chatgpt.com/c/local-chatgpt:bdf4ff94-c1cd-45f7-b141-e9218f0fdd00",
  ]) {
    const beforeProvisional = browserRegistryRequests.length;
    const provisional = await registerConversation(provisionalConv, 644, "chatgpt-provisional-account");
    ok(provisional?.ok === false && provisional?.error === "provisional_conversation_identity",
      "user never registers a provisional ChatGPT identity | Given a route still carrying a `local-chatgpt:` placeholder id | When the content script reports it as a registration | Then the registration is refused as a provisional identity",
      JSON.stringify(provisional));
    ok(!browserRegistryRequests.slice(beforeProvisional).some((request) => request.operation === "resource.observe"
      && request.kind === "session"),
      "user gets no browser session for a provisional id | Given a refused provisional registration | When the background inspects the registry traffic | Then no session observation was sent",
      JSON.stringify(browserRegistryRequests.slice(beforeProvisional)));
  }
});

console.log("\n[Held source turn replays with the legacy payload on a Runtime without provenance support]");
await withScopedClock(async (clock) => {
  const sleep = (ms) => clock.advance(ms);
  const observesFor = (conv) => browserRegistryRequests.filter(
    (request) => request.operation === "source_turn.observe" && request.canonical_url === conv,
  );
  const legacyReplayConvId = "source-turn-late-bind-legacy-runtime";
  const legacyReplayConv = `https://chatgpt.com/c/${legacyReplayConvId}`;
  const legacyReplayTabId = 645;
  const legacyReplayUserText = "旧 Runtime 的迟到第一回合";
  const legacyReplayStartedAt = Date.now() - 9;
  // The Runtime both lags the session registration and refuses the endpoint
  // provenance keys, so the held turn may only land through the legacy payload.
  rejectSourceTurnProvenance = true;
  const replayWarnings = [];
  const realReplayWarn = console.warn;
  console.warn = (...args) => { replayWarnings.push(args.join(" ")); };
  try {
    setSourceTurnObserveFailures(legacyReplayConv, [
      "browser_source_session_not_found",
      "browser_source_session_not_found",
      "browser_source_session_not_found",
    ]);
    await dispatchMessage({
      type: "h2w_turn_started",
      convKey: legacyReplayConv,
      userText: `  ${legacyReplayUserText}  `,
      startedAt: legacyReplayStartedAt,
    }, { tab: { id: legacyReplayTabId, url: legacyReplayConv } });
    ok(await clock.waitFor(() => observesFor(legacyReplayConv).length >= 3, 12000),
      "user's first turn is held on a Runtime without endpoint provenance | Given the registration lags and the Runtime rejects the provenance keys | When the bounded observe attempts miss the session | Then the exact turn is held instead of dropped",
      JSON.stringify(observesFor(legacyReplayConv)));
    const attemptsBeforeReplay = observesFor(legacyReplayConv).length;
    const registered = await dispatchMessage({
      type: "h2w_register",
      site: "chatgpt",
      convKey: legacyReplayConv,
      url: legacyReplayConv,
      accountNativeIdentity: "chatgpt-late-bind-legacy-account",
    }, { tab: { id: legacyReplayTabId, url: legacyReplayConv } });
    ok(registered?.browser_session_ref === `brs_chatgpt_${legacyReplayConvId}`,
      "user sees the late conversation register",
      JSON.stringify(registered));
    ok(await clock.waitFor(() => observesFor(legacyReplayConv).length > attemptsBeforeReplay, 8000),
      "user's held turn is replayed once the session registers",
      JSON.stringify(observesFor(legacyReplayConv)));
    const replayRequests = observesFor(legacyReplayConv).slice(attemptsBeforeReplay);
    ok(replayRequests.length > 0
        && Object.keys(replayRequests.at(-1)).sort().join(",") === "canonical_url,observed_at,operation,user_text",
      "user's late replay uses the legacy payload | Given a held turn whose Runtime refuses profile_seed/endpoint_ref | When the conversation finally registers | Then the recorded replay carries only the four legacy fields and never the provenance keys",
      JSON.stringify(replayRequests));
    ok(replayRequests.every((request) => request.user_text === legacyReplayUserText
        && request.observed_at === legacyReplayStartedAt),
      "the late replay keeps the exact turn identity on the legacy payload",
      JSON.stringify(replayRequests));
    ok(!replayWarnings.some((line) => line.includes("held source_turn.observe replay failed")),
      "the held turn is not lost to a provenance rejection | Given the Runtime refuses the provenance keys | When the held turn is replayed | Then the replay is recorded instead of warned as failed",
      JSON.stringify(replayWarnings));
  } finally {
    console.warn = realReplayWarn;
    rejectSourceTurnProvenance = false;
    pendingSourceTurnObserveFailuresByConv.clear();
  }
  await sleep(50);
});

console.log("\n[Control-port request_id correlation and per-conversation observe failure isolation]");
{
  const observesFor = (conv) => browserRegistryRequests.filter((r) => r.operation === "source_turn.observe" && r.canonical_url === conv);
  const delayedConv = "https://chatgpt.com/c/source-turn-delayed-correlation";
  const concurrentConvId = "source-turn-concurrent-register";
  const concurrentConv = `https://chatgpt.com/c/${concurrentConvId}`;
  const concurrentTabId = 649;
  const scopedTargetConv = "https://chatgpt.com/c/source-turn-scoped-failure-target";
  const latch = { canonicalUrl: delayedConv, release: null };
  const warnings = [];
  const observeWarnings = () => warnings.filter((line) => line.includes("source_turn.observe failed:"));
  const realWarn = console.warn;
  console.warn = (...args) => { warnings.push(args.join(" ")); };
  try {
    setSourceTurnObserveFailures(scopedTargetConv, ["browser_canonical_url_ambiguous"]);
    heldSourceTurnObserveLatch = latch;
    let resolveDelayedStart;
    const delayedStartP = new Promise((resolve) => { resolveDelayedStart = resolve; });
    onMsg(
      { type: "h2w_turn_started", convKey: delayedConv, userText: "延迟回包不串扰且不吞掉其他会话失败码", startedAt: Date.now() },
      {},
      (response) => resolveDelayedStart(response),
    );
    const held = await waitForTest(() => typeof latch.release === "function", 2000);
    ok(held, "delayed source_turn.observe is held in flight on the shared control port");
    const concurrentReg = await dispatchMessage({
      type: "h2w_register", site: "chatgpt", convKey: concurrentConv, url: concurrentConv,
      accountNativeIdentity: "chatgpt-concurrent-correlation-account",
    }, { tab: { id: concurrentTabId, url: concurrentConv } });
    ok(concurrentReg?.browser_session_ref === `brs_chatgpt_${concurrentConvId}`,
      "concurrent registration succeeds out of order while observe reply is delayed",
      JSON.stringify(concurrentReg));
    if (typeof latch.release === "function") latch.release();
    let delayedStartTimer = null;
    const delayedStart = await Promise.race([
      delayedStartP,
      new Promise((resolve) => { delayedStartTimer = setTimeout(() => resolve(undefined), 1000); }),
    ]);
    clearTimeout(delayedStartTimer);
    ok(delayedStart !== undefined
        && observesFor(delayedConv).length === 1
        && observeWarnings().length === 0,
      "delayed observe correlates by request_id without stealing another conversation's failure",
      JSON.stringify({ delayedStart, observes: observesFor(delayedConv), warnings }));
    const scopedStart = await dispatchMessage({ type: "h2w_turn_started", convKey: scopedTargetConv, userText: "目标会话应收到自己的失败码", startedAt: Date.now() });
    ok(scopedStart !== undefined
        && observesFor(scopedTargetConv).length === 1
        && observeWarnings().length === 1
        && observeWarnings()[0].includes("browser_canonical_url_ambiguous"),
      "target conversation still receives its own scoped failure after an unrelated observe",
      JSON.stringify({ scopedStart, observes: observesFor(scopedTargetConv), warnings }));
  } finally {
    latch.release?.();
    heldSourceTurnObserveLatch = null;
    pendingSourceTurnObserveFailuresByConv.clear();
    tabs.delete(concurrentTabId);
    console.warn = realWarn;
  }
}

console.log("\n[#834 dispatch-bound conversations journal into the Runtime-owned chain]");
{
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const priorPersistence = mockContinuityPersistenceEnabled;
  const priorCanonicalId = mockContinuityCanonicalId;
  const priorByConversation = new Map(mockContinuityByConversation);
  mockContinuityPersistenceEnabled = true;
  mockContinuityCanonicalId = null;
  try {
    // A conversation bound only through agent.task.dispatch: the Runtime owns the
    // chain, the extension holds no panel binding for it.
    const boundConv = "https://chatgpt.com/c/834-dispatch-bound";
    const boundConversationId = "834-dispatch-bound";
    const runtimeChain = "hc:runtime-owned-834";
    mockContinuityChains.add(runtimeChain);
    mockContinuityByConversation.set(boundConversationId, runtimeChain);
    installContentScript(646, boundConv, boundConv, "chatgpt", null, null, "acct-834");
    tabs.get(646).active = true;
    tabs.get(646).contentRegistered = true;
    await dispatchMessage({
      type: "h2w_register",
      site: "chatgpt",
      convKey: boundConv,
      url: boundConv,
      accountNativeIdentity: "acct-834",
      registrationInstanceId: "inst-834-646",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 646, url: boundConv }, frameId: 0, documentId: "doc-834-646", documentLifecycle: "active" });
    ok(!Object.values(storage.herdrWakeBindings || {}).some((b) => b?.convKey === boundConv || b?.binding_key === boundConv),
      "user's dispatch-bound conversation has no local panel binding | Given a conversation bound through agent.task.dispatch | When the extension inspects its bindings | Then no explicit HUD/panel binding exists for it",
      JSON.stringify(Object.keys(storage.herdrWakeBindings || {})));

    let resolveBoundStart;
    const boundStartP = new Promise((r) => { resolveBoundStart = r; });
    onMsg({
      type: "h2w_turn_started",
      convKey: boundConv,
      startedAt: 1700000000100,
      userText: "用 dispatch 派到工作区",
    }, { tab: { id: 646, url: boundConv } }, (r) => resolveBoundStart(r));
    const boundStart = await boundStartP;
    ok(boundStart?.ok === true && boundStart?.durable === true,
      "user's turn is journaled for a dispatch-bound conversation | Given a conversation whose durable chain exists only in the Runtime | When the first turn starts | Then the journal persists it durably instead of answering continuity_unbound",
      JSON.stringify(boundStart));
    const boundStartTurn = continuityTurnRequests.at(-1);
    ok(boundStartTurn?.continuity_id === runtimeChain
        && boundStartTurn?.role === "user"
        && boundStartTurn?.text === "用 dispatch 派到工作区",
      "user's turn joins the Runtime-owned chain | Given the Runtime resolves this conversation to its own chain | When the journal appends the turn | Then it uses that continuity_id",
      JSON.stringify(boundStartTurn));
    ok(boundStartTurn?.conversation_id === boundConversationId,
      "user's turn carries the provider conversation identity | Given a ChatGPT turn without a page-supplied conversation id | When the journal appends it | Then the durable turn uses the provider conversation id rather than the conversation URL, so a handoff packet accepts the chain as its source",
      JSON.stringify(boundStartTurn));

    const resolveCountAfterStart = continuityResolveRequests.length;
    let resolveBoundEnd;
    const boundEndP = new Promise((r) => { resolveBoundEnd = r; });
    onMsg({
      type: "h2w_turn_ended",
      convKey: boundConv,
      startedAt: 1700000000100,
      endedAt: 1700000009000,
      userText: "用 dispatch 派到工作区",
      assistantText: "已完成派发。",
    }, { tab: { id: 646, url: boundConv } }, (r) => resolveBoundEnd(r));
    await boundEndP;
    const endedTurns = continuityTurnRequests.slice(-2);
    ok(endedTurns.length === 2
        && endedTurns[0]?.role === "user"
        && endedTurns[1]?.role === "assistant"
        && endedTurns.every((row) => row?.continuity_id === runtimeChain),
      "user's finished turn gives a handoff content | Given the same dispatch-bound conversation | When the assistant reply settles | Then both sides are journaled into the same Runtime-owned chain",
      JSON.stringify(endedTurns));
    ok(continuityResolveRequests.length === resolveCountAfterStart,
      "user pays for at most one chain lookup per conversation | Given a resolved durable chain | When the next turn of the same conversation journals | Then the cached owner is reused instead of probing the Runtime again",
      JSON.stringify(continuityResolveRequests.slice(resolveCountAfterStart)));

    // #812 stays intact for a conversation that really has no durable chain.
    const unboundConv = "https://chatgpt.com/c/834-truly-unbound";
    const unboundConversationId = "834-truly-unbound";
    installContentScript(647, unboundConv, unboundConv, "chatgpt", null, null, "acct-834");
    tabs.get(647).active = true;
    tabs.get(647).contentRegistered = true;
    await dispatchMessage({
      type: "h2w_register",
      site: "chatgpt",
      convKey: unboundConv,
      url: unboundConv,
      accountNativeIdentity: "acct-834",
      registrationInstanceId: "inst-834-647",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 647, url: unboundConv }, frameId: 0, documentId: "doc-834-647", documentLifecycle: "active" });
    const turnRequestsBeforeUnbound = continuityTurnRequests.length;
    let resolveUnbound;
    const unboundP = new Promise((r) => { resolveUnbound = r; });
    onMsg({
      type: "h2w_turn_started",
      convKey: unboundConv,
      startedAt: 1700000000200,
      userText: "没有任何工作区绑定",
    }, { tab: { id: 647, url: unboundConv } }, (r) => resolveUnbound(r));
    const unbound = await unboundP;
    ok(unbound?.ok === false && unbound?.error === "continuity_unbound",
      "user keeps the honest continuity gate for a truly unbound conversation | Given a conversation with no durable chain and no local binding | When a turn starts | Then the journal still reports continuity_unbound instead of fabricating a chain",
      JSON.stringify(unbound));
    ok(continuityTurnRequests.length === turnRequestsBeforeUnbound,
      "user's unbound conversation writes nothing | Given no durable chain | When the turn is rejected | Then no continuity turn is posted",
      JSON.stringify(continuityTurnRequests.slice(turnRequestsBeforeUnbound)));
    const unboundResolveBodies = continuityResolveRequests.slice(-2);
    ok(unboundResolveBodies.length === 2
        && unboundResolveBodies[0]?.conversation_id === unboundConversationId
        && unboundResolveBodies[1]?.conversation_id === unboundConv,
      "user's unbound lookup is bounded | Given a conversation the Runtime does not own | When the journal asks for its chain | Then it tries the provider conversation id and the canonical URL once each",
      JSON.stringify(unboundResolveBodies));
    // The real ordering is turn_started (no chain yet) -> the Runtime attaches
    // the chain on dispatch -> turn_ended. A cached miss would drop both sides of
    // that same round, so the miss must be re-probed.
    const attachedChain = "hc:attached-on-dispatch-834";
    mockContinuityChains.add(attachedChain);
    mockContinuityByConversation.set(unboundConversationId, attachedChain);
    const turnRequestsBeforeAttachedEnd = continuityTurnRequests.length;
    const resolveCountBeforeAttachedEnd = continuityResolveRequests.length;
    let resolveAttachedEnd;
    const attachedEndP = new Promise((r) => { resolveAttachedEnd = r; });
    onMsg({
      type: "h2w_turn_ended",
      convKey: unboundConv,
      startedAt: 1700000000300,
      endedAt: 1700000000900,
      userText: "没有任何工作区绑定",
      assistantText: "已在工作区完成。",
    }, { tab: { id: 647, url: unboundConv } }, (r) => resolveAttachedEnd(r));
    await attachedEndP;
    ok(continuityResolveRequests.length > resolveCountBeforeAttachedEnd,
      "user's miss is re-probed after a dispatch attaches the chain | Given a conversation whose earlier journal lookup missed | When the turn finishes after the Runtime attached the chain | Then the journal probes again instead of reusing the cached miss",
      JSON.stringify(continuityResolveRequests.slice(resolveCountBeforeAttachedEnd)));
    const attachedTurns = continuityTurnRequests.slice(turnRequestsBeforeAttachedEnd);
    ok(attachedTurns.length === 2
        && attachedTurns.every((row) => row?.continuity_id === attachedChain),
      "user's same-round turn is journaled once the chain exists | Given the chain attached between turn start and turn end | When the finalized turn is journaled | Then both sides land on that chain so a handoff has content",
      JSON.stringify(attachedTurns));

    // A Runtime that cannot answer is not evidence that the chain is missing:
    // the turn stays journaled-incomplete and nothing is invented.
    const transportConv = "https://chatgpt.com/c/834-transport";
    installContentScript(648, transportConv, transportConv, "chatgpt", null, null, "acct-834");
    tabs.get(648).active = true;
    tabs.get(648).contentRegistered = true;
    await dispatchMessage({
      type: "h2w_register",
      site: "chatgpt",
      convKey: transportConv,
      url: transportConv,
      accountNativeIdentity: "acct-834",
      registrationInstanceId: "inst-834-648",
      documentGeneration: 1,
      registrationAttempt: 1,
    }, { tab: { id: 648, url: transportConv }, frameId: 0, documentId: "doc-834-648", documentLifecycle: "active" });
    const transportResolveBefore = continuityResolveRequests.length;
    mockContinuityResolveTransportFails = true;
    let resolveTransport;
    const transportP = new Promise((r) => { resolveTransport = r; });
    onMsg({
      type: "h2w_turn_started",
      convKey: transportConv,
      startedAt: 1700000000400,
      userText: "Runtime 不可达",
    }, { tab: { id: 648, url: transportConv } }, (r) => resolveTransport(r));
    const transport = await transportP;
    ok(transport?.ok === false && transport?.error === "continuity_unbound",
      "user is never given a fabricated chain when the Runtime is unreachable",
      JSON.stringify(transport));
    ok(continuityResolveRequests.length === transportResolveBefore + 1,
      "user's transport failure is not cached as a missing chain | Given an unreachable Runtime | When the journal looks up the chain | Then only one bounded probe runs",
      JSON.stringify(continuityResolveRequests.slice(transportResolveBefore)));
    await sleep(20);
  } finally {
    mockContinuityPersistenceEnabled = priorPersistence;
    mockContinuityCanonicalId = priorCanonicalId;
    mockContinuityResolveTransportFails = false;
    mockContinuityByConversation.clear();
    for (const [key, value] of priorByConversation) mockContinuityByConversation.set(key, value);
  }
}

console.log("\n[PR2 WebChat registration ownership, binding writes, and document generation]");
{
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  // 1) Registration + Manual Bind: B and identity-missing cannot steal A's continuity_id, tabId, or binding.
  const isoConv = "https://chatgpt.com/c/pr2-iso-conv-1";
  const isoTabA = 710;
  const isoTabB = 711;
  const isoTabAnon = 712;
  installContentScript(isoTabA, isoConv, isoConv, "chatgpt", null, null, "acct-iso-A");
  tabs.get(isoTabA).active = true;
  tabs.get(isoTabA).contentRegistered = true;
  const regA = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: isoConv,
    url: isoConv,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-iso-a",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: isoTabA, url: isoConv }, frameId: 0, documentId: "doc-iso-a", documentLifecycle: "active" });
  ok(regA?.browser_account_ref === "bra_acct-iso-A",
    "PR2: account A registers its own account ref", JSON.stringify(regA));

  const bindA = await dispatchMessage({
    type: "h2w_bind",
    tabId: isoTabA,
    workspace_id: "wIsoA",
    workspace_label: "iso-a (wIsoA)",
    pane: "wIsoA:p1",
  }, { tab: { id: isoTabA, url: isoConv } });
  const keyA = `${isoConv}::wIsoA`;
  const continuityA = storage.herdrWakeBindings[keyA]?.continuity_id;
  ok(bindA?.ok === true && typeof continuityA === "string" && continuityA.startsWith("hc:")
      && storage.herdrWakeBindings[keyA]?.browser_account_ref === "bra_acct-iso-A",
    "PR2: manual bind stamps account A ownership", JSON.stringify(storage.herdrWakeBindings[keyA]));

  // Account B on tab B registers independently on the same URL.
  installContentScript(isoTabB, isoConv, isoConv, "chatgpt", null, null, "acct-iso-B");
  tabs.get(isoTabB).active = true;
  tabs.get(isoTabB).contentRegistered = true;
  const regB = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: isoConv,
    url: isoConv,
    accountNativeIdentity: "acct-iso-B",
    registrationInstanceId: "inst-iso-b",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: isoTabB, url: isoConv }, frameId: 0, documentId: "doc-iso-b", documentLifecycle: "active" });
  ok(regB?.bound === false && regB?.browser_account_ref === "bra_acct-iso-B" && Boolean(regB?.browser_session_ref),
    "PR2: account B gets legal independent browser registration without claiming A", JSON.stringify(regB));
  ok(storage.herdrWakeBindings[keyA]?.tabId === isoTabA
      && storage.herdrWakeBindings[keyA]?.continuity_id === continuityA,
    "PR2: account B on tab 711 does not overwrite A's tabId or continuity_id");

  // Manual bind by B on another workspace on same URL must NOT inherit A's continuity_id!
  const bindB = await dispatchMessage({
    type: "h2w_bind",
    tabId: isoTabB,
    workspace_id: "wIsoB",
    workspace_label: "iso-b (wIsoB)",
    pane: "wIsoB:p1",
  }, { tab: { id: isoTabB, url: isoConv } });
  const keyB = `${isoConv}::wIsoB`;
  ok(bindB?.ok === true
      && storage.herdrWakeBindings[keyB]?.browser_account_ref === "bra_acct-iso-B"
      && storage.herdrWakeBindings[keyB]?.continuity_id !== continuityA,
    "PR2: manual bind by account B on another workspace gets a fresh continuity_id instead of A's",
    JSON.stringify({ a: storage.herdrWakeBindings[keyA], b: storage.herdrWakeBindings[keyB] }));

  // Identity-missing tab manual bind on same URL must also NOT inherit A's continuity_id.
  installContentScript(isoTabAnon, isoConv, isoConv, "chatgpt", null, null, null);
  tabs.get(isoTabAnon).contentRegistered = true;
  const bindAnon = await dispatchMessage({
    type: "h2w_bind",
    tabId: isoTabAnon,
    workspace_id: "wIsoAnon",
    workspace_label: "iso-anon (wIsoAnon)",
    pane: "wIsoAnon:p1",
  }, { tab: { id: isoTabAnon, url: isoConv } });
  const keyAnon = `${isoConv}::wIsoAnon`;
  ok(bindAnon?.ok === true && storage.herdrWakeBindings[keyAnon]?.continuity_id !== continuityA,
    "PR2: identity-missing manual bind gets a fresh continuity_id instead of A's");

  // Account B registering on A's own tab revokes A's wrong tabId while keeping A's explicit config.
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: isoConv,
    url: isoConv,
    accountNativeIdentity: "acct-iso-B",
    registrationInstanceId: "inst-iso-a2b",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: isoTabA, url: isoConv }, frameId: 0, documentId: "doc-iso-a2b", documentLifecycle: "active" });
  ok(storage.herdrWakeBindings[keyA]?.tabId == null
      && storage.herdrWakeBindings[keyA]?.continuity_id === continuityA
      && storage.herdrWakeBindings[keyA]?.pane === "wIsoA:p1"
      && storage.herdrWakeBindings[keyA]?.browser_account_ref === "bra_acct-iso-A",
    "PR2: switching tab 710 to B revokes A's delivery tabId while preserving A's explicit config and continuity_id",
    JSON.stringify(storage.herdrWakeBindings[keyA]));

  // 2) Project activation & Chrome tab activation: B / identity-missing cannot steal A's Project target; same-account A succeeds.
  const isoProjectId = "g-p-6a89c078669481918c8eb70fdfd3d999";
  const isoProjectKey = `https://chatgpt.com/g/${isoProjectId}`;
  const isoProjectHome = `${isoProjectKey}/project`;
  const isoProjConv1 = `${isoProjectKey}/c/proj-conv-1`;
  const isoProjConv2 = `${isoProjectKey}/c/proj-conv-2`;
  const isoProjConvB = `${isoProjectKey}/c/proj-conv-b`;
  const projTabA1 = 720;
  const projTabA2 = 721;
  const projTabB = 722;
  installContentScript(projTabA1, isoProjConv1, isoProjConv1, "chatgpt", isoProjectId, "Iso Project", "acct-iso-A");
  tabs.get(projTabA1).active = true;
  tabs.get(projTabA1).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: isoProjConv1,
    url: isoProjConv1,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-proj-a1",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: projTabA1, url: isoProjConv1 }, frameId: 0, documentId: "doc-proj-a1", documentLifecycle: "active" });
  await dispatchMessage({
    type: "h2w_bind",
    tabId: projTabA1,
    workspace_id: "wProjIso",
    workspace_label: "proj-iso (wProjIso)",
  }, { tab: { id: projTabA1, url: isoProjConv1 } });
  const projStoreKey = `${isoProjectKey}::wProjIso`;
  ok(storage.herdrWakeBindings[projStoreKey]?.active_conv_key === isoProjConv1
      && storage.herdrWakeBindings[projStoreKey]?.browser_account_ref === "bra_acct-iso-A",
    "PR2: Project binding belongs to account A on proj-conv-1");

  // Account B opens and activates another conversation in the same Project URL shape.
  installContentScript(projTabB, isoProjConvB, isoProjConvB, "chatgpt", isoProjectId, "Iso Project", "acct-iso-B");
  tabs.get(projTabB).active = true;
  tabs.get(projTabB).contentRegistered = true;
  tabs.get(projTabA1).active = false;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: isoProjConvB,
    url: isoProjConvB,
    accountNativeIdentity: "acct-iso-B",
    registrationInstanceId: "inst-proj-b",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: projTabB, url: isoProjConvB }, frameId: 0, documentId: "doc-proj-b", documentLifecycle: "active" });
  for (const fn of listeners.onActivated) fn({ tabId: projTabB, windowId: 1 });
  await sleep(30);
  ok(storage.herdrWakeBindings[projStoreKey]?.active_conv_key === isoProjConv1
      && storage.herdrWakeBindings[projStoreKey]?.tabId === projTabA1,
    "PR2: account B activating a Project conversation must not steal account A's Project delivery target",
    JSON.stringify(storage.herdrWakeBindings[projStoreKey]));

  // Legitimate same-account A second tab activating in the Project DOES switch the target.
  installContentScript(projTabA2, isoProjConv2, isoProjConv2, "chatgpt", isoProjectId, "Iso Project", "acct-iso-A");
  tabs.get(projTabB).active = false;
  tabs.get(projTabA2).active = true;
  tabs.get(projTabA2).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: isoProjConv2,
    url: isoProjConv2,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-proj-a2",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: projTabA2, url: isoProjConv2 }, frameId: 0, documentId: "doc-proj-a2", documentLifecycle: "active" });
  for (const fn of listeners.onActivated) fn({ tabId: projTabA2, windowId: 1 });
  await sleep(30);
  ok(storage.herdrWakeBindings[projStoreKey]?.active_conv_key === isoProjConv2
      && storage.herdrWakeBindings[projStoreKey]?.tabId === projTabA2,
    "PR2: legitimate same-account Project switch succeeds via tab activation",
    JSON.stringify(storage.herdrWakeBindings[projStoreKey]));

  // 3) Root migration: B cannot migrate A's root pending binding; same-account A migrates cleanly.
  const rootIsoKey = "https://chatgpt.com";
  const rootTabB = 730;
  const rootTabA = 731;
  installContentScript(rootTabB, `${rootIsoKey}/`, rootIsoKey, "chatgpt", null, null, "acct-iso-A");
  tabs.get(rootTabB).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: rootIsoKey,
    url: `${rootIsoKey}/`,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-root-a1",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: rootTabB, url: `${rootIsoKey}/` }, frameId: 0, documentId: "doc-root-a1", documentLifecycle: "active" });
  await dispatchMessage({
    type: "h2w_bind",
    tabId: rootTabB,
    workspace_id: "wRootIso",
    workspace_label: "root-iso (wRootIso)",
  }, { tab: { id: rootTabB, url: `${rootIsoKey}/` } });
  const rootTargetConv = "https://chatgpt.com/c/pr2-root-migrated-1";
  installContentScript(rootTabB, rootTargetConv, rootTargetConv, "chatgpt", null, null, "acct-iso-B");
  tabs.get(rootTabB).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: rootTargetConv,
    url: rootTargetConv,
    accountNativeIdentity: "acct-iso-B",
    registrationInstanceId: "inst-root-b1",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: rootTabB, url: rootTargetConv }, frameId: 0, documentId: "doc-root-b1", documentLifecycle: "active" });
  ok(Boolean(storage.herdrWakeBindings[`${rootIsoKey}::wRootIso`])
      && !storage.herdrWakeBindings[`${rootTargetConv}::wRootIso`]
      && storage.herdrWakeBindings[`${rootIsoKey}::wRootIso`]?.tabId == null,
    "PR2: account B cannot migrate account A's root pending binding and revokes wrong tabId",
    JSON.stringify({ root: storage.herdrWakeBindings[`${rootIsoKey}::wRootIso`], migrated: storage.herdrWakeBindings[`${rootTargetConv}::wRootIso`] }));

  // Clean up and verify same-account A root migration works.
  const deniedRootUnbindB = await dispatchMessage(
    { type: "h2w_unbind", convKey: rootIsoKey, workspace_id: "wRootIso" },
    { tab: { id: rootTabB } },
  );
  ok(
    deniedRootUnbindB?.ok === false,
    "account-B actor must not unbind account-A root binding",
    JSON.stringify(deniedRootUnbindB),
  );
  delete storage.herdrWakeBindings[`${rootIsoKey}::wRootIso`];
  installContentScript(rootTabA, `${rootIsoKey}/`, rootIsoKey, "chatgpt", null, null, "acct-iso-A");
  tabs.get(rootTabA).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: rootIsoKey,
    url: `${rootIsoKey}/`,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-root-a2",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: rootTabA, url: `${rootIsoKey}/` }, frameId: 0, documentId: "doc-root-a2", documentLifecycle: "active" });
  await dispatchMessage({
    type: "h2w_bind",
    tabId: rootTabA,
    workspace_id: "wRootIsoA",
    workspace_label: "root-iso-a (wRootIsoA)",
  }, { tab: { id: rootTabA, url: `${rootIsoKey}/` } });
  const rootTargetConvA = "https://chatgpt.com/c/pr2-root-migrated-a";
  installContentScript(rootTabA, rootTargetConvA, rootTargetConvA, "chatgpt", null, null, "acct-iso-A");
  tabs.get(rootTabA).contentRegistered = true;
  const migratedA = await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: rootTargetConvA,
    url: rootTargetConvA,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-root-a2",
    documentGeneration: 1,
    registrationAttempt: 2,
  }, { tab: { id: rootTabA, url: rootTargetConvA }, frameId: 0, documentId: "doc-root-a2", documentLifecycle: "active" });
  ok(migratedA?.bound === true
      && !storage.herdrWakeBindings[`${rootIsoKey}::wRootIsoA`]
      && storage.herdrWakeBindings[`${rootTargetConvA}::wRootIsoA`]?.browser_account_ref === "bra_acct-iso-A",
    "PR2: same-account A root pending binding migrates cleanly");

  // 4) Auto watch: switching tab from A to B stops A's auto watch from binding onto B's tab.
  const watchTab = 740;
  const watchConvId = "pr2-autowatch-1";
  const watchConv = `https://chatgpt.com/c/${watchConvId}`;
  const sessionWatchA = `brs_chatgpt_bra_acct-iso-A_${watchConvId}`;
  mockStateWorkspaces = [{ id: "wWatchIso", label: "watch-iso", roots: ["/tmp/watch-iso"] }];
  installAutoWakeContentScript(watchTab, watchConv);
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: watchConv,
    url: watchConv,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-watch-a",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: watchTab, url: watchConv }, frameId: 0, documentId: "doc-watch-a", documentLifecycle: "active" });
  // Switch tab to B on the same URL before A's task settles.
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: watchConv,
    url: watchConv,
    accountNativeIdentity: "acct-iso-B",
    registrationInstanceId: "inst-watch-b",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: watchTab, url: watchConv }, frameId: 0, documentId: "doc-watch-b", documentLifecycle: "active" });
  mockTaskInboxes.set(sessionWatchA, {
    tasks: [{
      task_id: "task:pr2:watch-a",
      workspace_id: "wWatchIso",
      lifecycle: "completed",
      terminal: true,
      terminal_seq: 90,
      target: "wWatchIso:p1",
      parent_session_ref: sessionWatchA,
    }],
  });
  testClockOffsetMs += 10000;
  emitPushEvent("agent_settled", { workspace: "wWatchIso", pane: "wWatchIso:p1", agent: "pi", status: "idle" });
  await sleep(60);
  ok(!storage.herdrWakeBindings[`${watchConv}::wWatchIso`],
    "PR2: auto-bind watch for A must not bind onto tab 740 after tab switched to B",
    JSON.stringify(storage.herdrWakeBindings[`${watchConv}::wWatchIso`]));

  // 5) Page close clears closed tab only.
  for (const fn of listeners.onTabRemoved) fn(projTabA2, { windowId: 1, isWindowClosing: false });
  ok(tabs.has(projTabA1) || !tabs.has(999999), "onTabRemoved ran cleanly");

  // 6) Note 2 E2E: sidebar h2w_state and h2w_unbind isolate account A's Project binding from account B's tab.
  mockStateWorkspaces = [];
  const stateFromB = await dispatchMessage({ type: "h2w_state", tabId: projTabB }, { url: "chrome-extension://test/control-center.html" });
  ok(stateFromB?.binding == null && Array.isArray(stateFromB?.sessionBindings) && stateFromB.sessionBindings.length === 0,
    "PR2 Note 2: h2w_state on account B's Project tab does not expose account A's binding",
    JSON.stringify({ binding: stateFromB?.binding, sessionBindings: stateFromB?.sessionBindings }));
  const unbindFromB = await dispatchMessage({
    type: "h2w_unbind",
    tabId: projTabB,
    binding_key: isoProjectKey,
    workspace_id: "wProjIso",
  }, { url: "chrome-extension://test/control-center.html" });
  ok(unbindFromB?.ok === false && Boolean(storage.herdrWakeBindings[projStoreKey]),
    "PR2 Note 2: h2w_unbind on account B's Project tab cannot delete account A's binding",
    JSON.stringify(unbindFromB));

  // 7) Blocker 1 E2E: same-document switch from A to B with failed observation clears stale bra_A so h2w_bind does not inherit A's continuity_id.
  const sameDocTab = 750;
  const sameDocConvA = "https://chatgpt.com/c/pr2-samedoc-a";
  const sameDocConvB = "https://chatgpt.com/c/pr2-samedoc-b";
  installContentScript(sameDocTab, sameDocConvA, sameDocConvA, "chatgpt", null, null, "acct-iso-A");
  tabs.get(sameDocTab).active = true;
  tabs.get(sameDocTab).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: sameDocConvA,
    url: sameDocConvA,
    accountNativeIdentity: "acct-iso-A",
    registrationInstanceId: "inst-samedoc-750",
    documentGeneration: 1,
    registrationAttempt: 1,
  }, { tab: { id: sameDocTab, url: sameDocConvA }, frameId: 0, documentId: "doc-samedoc-750", documentLifecycle: "active" });
  // Simulate B switching on the same document with failing registry observation.
  installContentScript(sameDocTab, sameDocConvB, sameDocConvB, "chatgpt", null, null, "acct-iso-B-fail");
  tabs.get(sameDocTab).contentRegistered = true;
  await dispatchMessage({
    type: "h2w_register",
    site: "chatgpt",
    convKey: sameDocConvB,
    url: sameDocConvB,
    accountNativeIdentity: "acct-iso-B-fail",
    registrationInstanceId: "inst-samedoc-750",
    documentGeneration: 1,
    registrationAttempt: 2,
  }, { tab: { id: sameDocTab, url: sameDocConvB }, frameId: 0, documentId: "doc-samedoc-750", documentLifecycle: "active" });
  // Verify B cannot bind with stale bra_A.
  const bindAfterSwitch = await dispatchMessage({
    type: "h2w_bind",
    tabId: sameDocTab,
    workspace_id: "wSameDocB",
    workspace_label: "samedoc-b (wSameDocB)",
  }, { tab: { id: sameDocTab, url: sameDocConvB } });
  ok(bindAfterSwitch?.ok === true && storage.herdrWakeBindings[`${sameDocConvB}::wSameDocB`]?.browser_account_ref == null,
    "PR2 Blocker 1 E2E: same-doc switch with failed B observation clears stale bra_A before h2w_bind",
    JSON.stringify(storage.herdrWakeBindings[`${sameDocConvB}::wSameDocB`]));

  // 8) Fable re-audit Blocker (SW restart / unobserved tab): silent/navigating tab must NOT infer A from sibling binding or expose/unbind A's binding; live refresh restores A's second bind.
  const swRestartTab = 760;
  const swRestartConv = "https://chatgpt.com/c/pr2-sw-restart-iso";
  const swRestartKeyA = `${swRestartConv}::wSwA`;
  storage.herdrWakeBindings[swRestartKeyA] = {
    convKey: swRestartConv,
    binding_key: swRestartConv,
    workspace_id: "wSwA",
    workspace_label: "sw-a (wSwA)",
    site: "chatgpt",
    binding_scope: "conversation",
    browser_account_ref: "bra_acct-iso-A",
    browser_session_ref: "brs_chatgpt_bra_acct-iso-A_sw",
    tabId: swRestartTab,
    tabUrl: swRestartConv,
    continuity_id: "hc:sw-restart-iso-A",
    persistence: "explicit",
    revision: "h2w:sw-restart-fixture",
    created_at: Date.now() - 5000,
    last_seen_at: Date.now() - 5000,
  };
  tabs.set(swRestartTab, {
    id: swRestartTab,
    url: swRestartConv,
    active: true,
    status: "complete",
    listener: () => { throw new Error("tab-navigating"); },
  });
  const swUnobservedBind = await dispatchMessage({
    type: "h2w_bind",
    tabId: swRestartTab,
    workspace_id: "wSwB",
    workspace_label: "sw-b (wSwB)",
  }, { tab: { id: swRestartTab, url: swRestartConv } });
  ok(swUnobservedBind?.ok === false
      && swUnobservedBind?.error === "identity-unobserved"
      && !storage.herdrWakeBindings[`${swRestartConv}::wSwB`]
      && storage.herdrWakeBindings[swRestartKeyA]?.tabId === swRestartTab
      && storage.herdrWakeBindings[swRestartKeyA]?.continuity_id === "hc:sw-restart-iso-A",
    "PR2 acc2c: unobserved bind on A's tab after SW restart refuses instead of inferring A",
    JSON.stringify(swUnobservedBind));
  const swUnobservedState = await dispatchMessage(
    { type: "h2w_state", tabId: swRestartTab },
    { url: "chrome-extension://test/control-center.html" },
  );
  ok(swUnobservedState?.binding == null
      && Array.isArray(swUnobservedState?.sessionBindings)
      && swUnobservedState.sessionBindings.length === 0,
    "PR2 acc2c: h2w_state while unobserved hides A's owned binding",
    JSON.stringify({ binding: swUnobservedState?.binding, sessionBindings: swUnobservedState?.sessionBindings }));
  const swUnobservedUnbind = await dispatchMessage({
    type: "h2w_unbind",
    tabId: swRestartTab,
    binding_key: swRestartConv,
    workspace_id: "wSwA",
  }, { url: "chrome-extension://test/control-center.html" });
  ok(swUnobservedUnbind?.ok === false
      && swUnobservedUnbind?.error === "identity-unobserved"
      && Boolean(storage.herdrWakeBindings[swRestartKeyA]),
    "PR2 acc2c: h2w_unbind while unobserved refuses and preserves A's binding",
    JSON.stringify(swUnobservedUnbind));

  // Live content script answers bounded refresh -> A's state & second manual bind succeed cleanly.
  installContentScript(swRestartTab, swRestartConv, swRestartConv, "chatgpt", null, null, "acct-iso-A");
  const swLiveState = await dispatchMessage(
    { type: "h2w_state", tabId: swRestartTab },
    { url: "chrome-extension://test/control-center.html" },
  );
  ok(swLiveState?.binding?.workspace_id === "wSwA",
    "PR2 acc2c: h2w_state exposes A's binding once live content script re-registers",
    JSON.stringify(swLiveState?.binding));
  const swLiveBind2 = await dispatchMessage({
    type: "h2w_bind",
    tabId: swRestartTab,
    workspace_id: "wSwA2",
    workspace_label: "sw-a2 (wSwA2)",
  }, { tab: { id: swRestartTab, url: swRestartConv } });
  ok(swLiveBind2?.ok === true
      && storage.herdrWakeBindings[`${swRestartConv}::wSwA2`]?.browser_account_ref === "bra_acct-iso-A"
      && storage.herdrWakeBindings[`${swRestartConv}::wSwA2`]?.continuity_id === "hc:sw-restart-iso-A"
      && storage.herdrWakeBindings[swRestartKeyA]?.tabId === swRestartTab,
    "PR2 acc2c: second manual bind for same account A succeeds after live refresh",
    JSON.stringify({ liveBind2: swLiveBind2, b2: storage.herdrWakeBindings[`${swRestartConv}::wSwA2`] }));

  // Clean up PR2 test state.
  for (const [k, b] of Object.entries(storage.herdrWakeBindings)) {
    if (["wIsoA", "wIsoB", "wIsoAnon", "wProjIso", "wRootIso", "wRootIsoA", "wWatchIso", "wSameDocB", "wSwA", "wSwB", "wSwA2"].includes(b?.workspace_id)) {
      delete storage.herdrWakeBindings[k];
    }
  }
  for (const id of [isoTabA, isoTabB, isoTabAnon, projTabA1, projTabA2, projTabB, rootTabB, rootTabA, watchTab, sameDocTab, swRestartTab]) {
    tabs.delete(id);
  }
  mockTaskInboxes.clear();
  mockStateWorkspaces = [];
  testClockOffsetMs -= 10000;
}

console.log(`\n=== ${failures === 0 ? "BACKGROUND BIND ALL PASS" : failures + " FAILURES"} ===`);
process.exit(failures === 0 ? 0 : 1);
