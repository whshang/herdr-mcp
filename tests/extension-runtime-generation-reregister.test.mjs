// #632: the extension must re-register its browser endpoint when the runtime
// generation changes (boot_id) or the runtime says the endpoint is not
// registered, without a service-worker restart. These tests slice the real
// background.js code and drive it with contract-checked fakes at the
// native-host boundary (no mocking APIs).
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { chatGptConversationInfo } from "../extension/continuity-core.js";
import { conversationInfoFromSupportedUrl } from "../extension/binding-core.js";

const backgroundSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");

function sliceSource(startMarker, endMarker, what, source = backgroundSource) {
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
  return source.slice(start, end);
}

function harness() {
  const reconciliationSource = sliceSource(
    "// ---- #632 browser endpoint runtime reconciliation (begin) ----",
    "// ---- #632 browser endpoint runtime reconciliation (end) ----",
    "browser endpoint runtime reconciliation",
  );
  const registerOnceSource = sliceSource(
    "async function registerLocalBrowserEndpointOnce()",
    "\n/** Post one finalized turn",
    "single registration attempt",
  );
  const runtimeSource = sliceSource(
    "function reconcilePushStreamRuntime(state)",
    "\nasync function ensurePushStream(",
    "push stream runtime reconciliation",
  );
  const calls = { registers: [], recoveries: 0, stops: 0, ensures: 0, logs: [], failNextRegister: 0 };
  const gates = [];
  const api = new Function(
    "calls",
    "gates",
    `
    let browserEndpoint = null;
    let pushStream = null;
    let nextRef = 0;
    const configReady = Promise.resolve();
    const STATE_FETCH_MS = 1000;
    const H2W_SCRIPT_VERSION = "test";
    const browserRegistryUrl = () => "http://local/extension/browser/registry";
    const getOrCreateBrowserProfileSeed = async () => "seed";
    const getBrowserObservationGeneration = async () => 1;
    const recoverOpenChatGptBrowserRegistry = async () => { calls.recoveries += 1; return { observed: 1 }; };
    const callLog = (...args) => calls.logs.push(args.join(" "));
    const stopPushStream = () => { calls.stops += 1; pushStream = null; };
    const loadBindings = async () => ({});
    const ensurePushStream = async () => { calls.ensures += 1; };
    const localHerdrFetch = async (_url, init) => {
      const body = JSON.parse(init.body);
      calls.registers.push(body.operation);
      if (calls.failNextRegister) {
        calls.failNextRegister -= 1;
        throw new Error("native-fetch-failed");
      }
      if (gates.length) await gates.shift();
      nextRef += 1;
      const endpoint = { endpoint_ref: "bep_" + String(nextRef).padStart(64, "0"), consent_revision: 0 };
      return { ok: true, status: 200, json: async () => ({ ok: true, endpoint }) };
    };
    ${registerOnceSource}
    ${reconciliationSource}
    ${runtimeSource}
    return {
      hello: reconcileBrowserEndpointForHello,
      reconcileRuntime: reconcilePushStreamRuntime,
      register: registerLocalBrowserEndpoint,
      current: currentBrowserEndpoint,
      get endpoint() { return browserEndpoint; },
      setPushStream(value) { pushStream = value; },
      get pushStream() { return pushStream; },
    };
    `,
  )(calls, gates);
  return { api, calls, gates };
}

async function flush(turns = 20) {
  for (let i = 0; i < turns; i += 1) await Promise.resolve();
}

test("user re-registers once after a runtime generation change | Given a cached endpoint registered on runtime boot A | When the push hello reports boot B | Then the cache is cleared and endpoint.register runs exactly once", async () => {
  const { api, calls } = harness();
  const ctrl = {};
  api.setPushStream({ ctrl, bootId: null });
  await api.register();
  await api.hello({ boot_id: "boot-a", endpoint_registered: true }, ctrl);
  const first = api.endpoint.endpoint_ref;
  assert.equal(calls.registers.length, 1);
  const pending = api.hello({ boot_id: "boot-b", endpoint_registered: true }, ctrl);
  assert.equal(api.endpoint, null, "cached endpoint cleared on boot change");
  await pending;
  await flush();
  assert.equal(calls.registers.length, 2);
  assert.notEqual(api.endpoint.endpoint_ref, first);
  // The same boot_id seen again (e.g. the reconnect hello) never re-registers.
  await api.hello({ boot_id: "boot-b", endpoint_registered: true }, ctrl);
  await api.hello({ boot_id: "boot-b", endpoint_registered: false }, ctrl);
  await flush();
  assert.equal(calls.registers.length, 2, "one re-register per boot_id");
});

test("user re-registers when the runtime reports the endpoint unregistered | Given a cached endpoint and an unchanged boot_id | When the hello carries endpoint_registered false | Then the extension re-registers and reconnects the push stream", async () => {
  const { api, calls } = harness();
  const ctrl = {};
  api.setPushStream({ ctrl, bootId: null });
  await api.register();
  await api.hello({ boot_id: "boot-a", endpoint_registered: true }, ctrl);
  assert.equal(calls.registers.length, 1);
  await api.hello({ boot_id: "boot-a", endpoint_registered: false }, ctrl);
  await flush();
  assert.equal(calls.registers.length, 2);
  assert.ok(calls.recoveries >= 2, "open ChatGPT tabs are re-observed after re-register");
  assert.equal(calls.stops, 1, "stream reconnects with the fresh endpoint_ref");
  assert.equal(calls.ensures, 1);
});

test("user recovers browser delivery when the first re-registration fails | Given a shared push stream the runtime reported as endpoint_registered false | When the first re-registration attempt fails and a later keepalive registration succeeds | Then that stream is replaced so the runtime evaluates the registered endpoint again", async () => {
  const { api, calls } = harness();
  const ctrl = {};
  api.setPushStream({ ctrl, bootId: "boot-a" });
  await api.register();
  assert.equal(calls.registers.length, 1);
  // Runtime generation switch: the hello for boot-b reports the endpoint as
  // unregistered, and that first re-registration attempt fails at the native
  // boundary (runtime restarting, native fetch refused).
  calls.failNextRegister = 1;
  await api.hello({ boot_id: "boot-b", endpoint_registered: false }, ctrl);
  await flush();
  assert.equal(calls.registers.length, 2, "the first re-registration attempt is sent");
  assert.equal(api.endpoint, null, "a failed registration must not keep a cached endpoint");
  assert.equal(calls.stops, 0, "no stream refresh is claimed for a failed registration");
  // The keepalive path re-registers later and succeeds; the stream the runtime
  // opened as unregistered can still never receive actuation, so it must be
  // replaced once a registration actually succeeded.
  const endpoint = await api.current();
  await flush();
  assert.equal(calls.registers.length, 3);
  assert.ok(endpoint?.endpoint_ref, "the later registration returns an endpoint");
  assert.equal(calls.stops, 1, "the stream opened as unregistered is replaced");
  assert.equal(calls.ensures, 1);
});

test("user gets a single registration for concurrent triggers | Given a slow endpoint registration in flight | When the hello, the runtime boot check and the stream reconnect all request registration | Then only one endpoint.register is sent and every caller gets the same endpoint", async () => {
  const { api, calls, gates } = harness();
  let release;
  gates.push(new Promise((resolve) => { release = resolve; }));
  const ctrl = {};
  api.setPushStream({ ctrl, bootId: "boot-a" });
  const a = api.register();
  const b = api.hello({ boot_id: "boot-b", endpoint_registered: false }, ctrl);
  api.reconcileRuntime({ boot_id: "boot-b" });
  const c = api.current();
  const d = api.register();
  await flush();
  assert.equal(calls.registers.length, 1, "single-flight");
  release();
  const [ra, , rc, rd] = await Promise.all([a, b, c, d]);
  await flush();
  assert.equal(calls.registers.length, 1);
  assert.equal(ra.endpoint_ref, rc.endpoint_ref);
  assert.equal(ra.endpoint_ref, rd.endpoint_ref);
});

test("user keeps the cached endpoint when nothing changed | Given a registered endpoint on boot A | When later hellos report boot A and endpoint_registered true | Then no extra endpoint.register is sent", async () => {
  const { api, calls } = harness();
  const ctrl = {};
  api.setPushStream({ ctrl, bootId: null });
  await api.register();
  for (let i = 0; i < 3; i += 1) await api.hello({ boot_id: "boot-a", endpoint_registered: true }, ctrl);
  assert.equal(api.reconcileRuntime({ boot_id: "boot-a" }), false);
  await api.current();
  await flush();
  assert.equal(calls.registers.length, 1);
  assert.equal(calls.stops, 0);
});

test("user re-registers after a runtime switch detected by the keepalive | Given a cached endpoint and a push stream on boot A | When ensureAlive's state check reports boot B | Then the cache is cleared and the next endpoint lookup registers once", async () => {
  const { api, calls } = harness();
  api.setPushStream({ ctrl: {}, bootId: "boot-a" });
  await api.register();
  assert.equal(api.reconcileRuntime({ boot_id: "boot-b" }), true);
  assert.equal(api.endpoint, null);
  await api.current();
  await flush();
  assert.equal(calls.registers.length, 2);
});

// #633: the stream replacement scheduled after a late successful re-registration
// aborts the controller of the loop that is still awaiting that same
// registration (`await currentBrowserEndpoint()`). This harness drives the real
// stopPushStream / ensurePushStream / runPushStream and the real registration
// path; only the native boundaries (endpoint.register fetch, the native push
// transport, the reconnect timer) are contract-checked fakes. The earlier
// harness in this file replaces stopPushStream/ensurePushStream with call
// counters, so it cannot observe the loop that resumes after the abort.
function streamLoopHarness() {
  const endpointCacheSource = sliceSource(
    "function registerLocalBrowserEndpoint()",
    "\n/**\n * Drop the cached endpoint",
    "browser endpoint cache",
  );
  const registerOnceSource = sliceSource(
    "async function registerLocalBrowserEndpointOnce()",
    "\n/** Post one finalized turn",
    "single registration attempt",
  );
  const reconciliationSource = sliceSource(
    "// ---- #632 browser endpoint runtime reconciliation (begin) ----",
    "// ---- #632 browser endpoint runtime reconciliation (end) ----",
    "browser endpoint runtime reconciliation",
  );
  const streamSource = sliceSource(
    "function stopPushStream()",
    "\nasync function postBrowserActuationEvidence",
    "push stream lifecycle",
  );
  const calls = { registers: [], blocks: [], sleeps: [], reachability: [], logs: [] };
  const streams = {
    opened: [],
    live() { return streams.opened.filter((transport) => !transport.closed); },
    // The runtime closes the stream it opened while the endpoint was unregistered.
    endFromServer(transport) { transport.settle(); },
    deliver(transport, text) { transport.chunk(text); },
  };
  const plan = [];
  const api = new Function(
    "calls",
    "streams",
    "plan",
    `
    let browserEndpoint = null;
    let pushStream = null;
    let pushDispatch = Promise.resolve();
    let nextRef = 0;
    const configReady = Promise.resolve();
    const CFG = { herdrMcpUrl: "http://127.0.0.1:8772" };
    const PUSH_CONNECT_MS = 200;
    const PUSH_STREAM_STALL_MS = 30000;
    const STATE_FETCH_MS = 1000;
    const H2W_SCRIPT_VERSION = "test";
    const runtimeAlive = () => true;
    // The reconnect delay is a timer boundary: record it instead of waiting.
    const sleep = async (ms) => { calls.sleeps.push(ms); };
    const callLog = (...args) => calls.logs.push(args.join(" "));
    const noteLocalRuntimeReachability = (reachable) => calls.reachability.push(reachable);
    const loadBindings = async () => ({});
    const handlePushBlock = async (block) => { calls.blocks.push(block); };
    const browserRegistryUrl = () => "http://local/extension/browser/registry";
    const getOrCreateBrowserProfileSeed = async () => "seed";
    const getBrowserObservationGeneration = async () => 1;
    const recoverOpenChatGptBrowserRegistry = async () => ({ observed: 1 });
    // Native push transport boundary: one object per openLocalHerdrStream call.
    const openLocalHerdrStream = ({ path, onChunk }) => {
      const transport = { path, closed: false, settled: false };
      let resolveDone;
      transport.opened = Promise.resolve({ status: 200, transport: "fake-native" });
      transport.done = new Promise((resolve) => { resolveDone = resolve; });
      transport.settle = () => {
        if (transport.settled) return;
        transport.settled = true;
        transport.closed = true;
        resolveDone();
      };
      transport.close = () => transport.settle();
      transport.chunk = (text) => onChunk(new TextEncoder().encode(text));
      streams.opened.push(transport);
      return transport;
    };
    // Native endpoint.register boundary, driven by the per-attempt plan.
    const localHerdrFetch = async (_url, init) => {
      const body = JSON.parse(init.body);
      calls.registers.push(body.operation);
      const step = plan.shift() || {};
      if (step.gate) await step.gate;
      if (step.fail) throw new Error("native-fetch-failed");
      nextRef += 1;
      const endpoint = { endpoint_ref: "bep_" + String(nextRef).padStart(64, "0"), consent_revision: 0 };
      return { ok: true, status: 200, json: async () => ({ ok: true, endpoint }) };
    };
    ${endpointCacheSource}
    ${registerOnceSource}
    ${reconciliationSource}
    ${streamSource}
    return {
      ensurePushStream,
      stopPushStream,
      hello: reconcileBrowserEndpointForHello,
      get pushStream() { return pushStream; },
      get endpoint() { return browserEndpoint; },
    };
    `,
  )(calls, streams, plan);
  return { api, calls, streams, plan };
}

test("user keeps exactly one push transport when a replacement aborts the loop still awaiting its own re-registration | Given a push stream the runtime reported as unregistered and a failed re-registration | When that stream ends and the same loop's later registration succeeds while the replacement is scheduled | Then the aborted loop opens no stream and only the replacement receives the controlled event", async () => {
  const { api, calls, streams, plan } = streamLoopHarness();
  try {
    // One stream is open while the runtime has not registered the endpoint.
    api.ensurePushStream({});
    await flush();
    assert.equal(streams.opened.length, 1, "the first push stream opens");
    const first = streams.opened[0];
    const firstCtrl = api.pushStream.ctrl;

    // The runtime reports the endpoint unregistered; that first re-registration
    // attempt fails at the native boundary and the open stream is kept.
    plan.push({ fail: true });
    await api.hello({ boot_id: "boot-a", endpoint_registered: false }, firstCtrl);
    await flush();
    assert.equal(calls.registers.length, 2, "the first re-registration attempt is sent");
    assert.equal(api.endpoint, null, "a failed registration keeps no cached endpoint");
    assert.equal(streams.live().length, 1, "a failed registration does not replace the stream");

    // The runtime ends that unregistered stream. The same loop starts its next
    // iteration and blocks inside currentBrowserEndpoint() on its own later
    // registration attempt.
    const gate = {};
    gate.promise = new Promise((resolve) => { gate.release = resolve; });
    plan.push({ gate: gate.promise });
    streams.endFromServer(first);
    await flush(40);
    assert.equal(calls.registers.length, 3, "the loop awaits its own later registration");
    assert.equal(streams.opened.length, 1, "no stream opens while that registration is pending");

    // The later registration succeeds while the loop still awaits it: the
    // success path clears the pending refresh demand, aborts the loop's
    // controller through stopPushStream() and schedules the replacement.
    gate.release();
    await flush(40);
    assert.equal(firstCtrl.signal.aborted, true, "the awaiting loop's controller is aborted");
    assert.equal(streams.live().length, 1, "exactly one push transport remains after the replacement");
    assert.equal(streams.opened.length, 2, "the aborted loop must never open its own stream");
    assert.equal(streams.live()[0], streams.opened[1], "the survivor is the replacement transport");

    // Only that transport can receive an event.
    streams.deliver(streams.live()[0], 'data: {"type":"h2w_hello","boot_id":"boot-a"}\n\n');
    await flush();
    assert.deepEqual(calls.blocks, ['data: {"type":"h2w_hello","boot_id":"boot-a"}']);

    // Stopping the replacement ends the loop and opens nothing else.
    api.stopPushStream();
    await flush();
    assert.equal(streams.live().length, 0, "no transport is left open");
    assert.equal(streams.opened.length, 2, "stopping the replacement opens nothing else");
  } finally {
    api.stopPushStream();
    for (const transport of streams.live()) transport.close();
    await flush();
  }
});

function createVirtualClock() {
  let now = 0;
  let nextId = 1;
  const timers = new Map();
  return {
    now: () => now,
    setTimeout(fn, delay = 0, ...args) {
      const id = nextId;
      nextId += 1;
      timers.set(id, { at: now + Math.max(0, Number(delay) || 0), fn, args });
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
    },
    pendingCount() {
      return timers.size;
    },
    async advance(ms) {
      const target = now + Math.max(0, Number(ms) || 0);
      while (true) {
        let next = null;
        for (const [id, entry] of timers.entries()) {
          if (entry.at <= target && (!next || entry.at < next.entry.at)) {
            next = { id, entry };
          }
        }
        if (!next) break;
        timers.delete(next.id);
        now = next.entry.at;
        next.entry.fn(...next.entry.args);
        await flush(20);
      }
      now = target;
    },
  };
}

function crossRegistrationHarness({
  site = "claude",
  convKey = "https://claude.ai/chat/11111111-1111-1111-1111-111111111111",
  tabId = 101,
  tabs = null,
  initialAccount = "acct-a",
  initialRegisteredEndpoint = false,
  tabMessageOverride = null,
  registryHandler = null,
  loadBindingsHandler = null,
} = {}) {
  const clock = createVirtualClock();
  const registrySource = sliceSource(
    "const UUID_RE =",
    "\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =",
    "PROVIDER_REGISTRY",
  );
  const reclaimSource = sliceSource(
    "function reclaimClosedTabState(",
    "\nif (chrome.tabs?.onRemoved?.addListener)",
    "reclaimClosedTabState",
  );
  const urlAndTabInfoSource = sliceSource(
    "function browserConversationInfoFromSupportedUrl(",
    "\n// ---- ChatGPT MAIN-world",
    "URL parsers and conversationInfoForTab",
  );
  const browserConvSource = sliceSource(
    "function browserConversationInfo(",
    "\nasync function getBrowserObservationGeneration(",
    "browserConversationInfo",
  );
  const observeSource = sliceSource(
    "function browserProviderCapabilities(",
    "\nfunction validBrowserProfileSeed(",
    "observeBrowserConversation",
  );
  const recoverySource = sliceSource(
    "async function recoverOpenChatGptBrowserRegistry()",
    "\n// ---- #632 browser endpoint runtime reconciliation",
    "recoverOpenChatGptBrowserRegistry",
  );
  const reconciliationSource = sliceSource(
    "// ---- #632 browser endpoint runtime reconciliation (begin) ----",
    "// ---- #632 browser endpoint runtime reconciliation (end) ----",
    "browser endpoint runtime reconciliation",
  );
  const registerOnceSource = sliceSource(
    "async function registerLocalBrowserEndpointOnce()",
    "\n/** Post one finalized turn",
    "single registration attempt",
  );
  const clearScopeSource = sliceSource(
    '  if (msg?.type === "h2w_clear_scope") {',
    '\n  if (msg?.type === "h2w_extension_owner_status") {',
    "h2w_clear_scope",
  );
  const helloSource = sliceSource(
    '  if (msg?.type === "h2w_hello") {',
    '\n  if (msg?.type === "h2w_register") {',
    "h2w_hello",
  );
  const registerMsgSource = sliceSource(
    '  if (msg?.type === "h2w_register") {',
    '\n  if (msg?.type === "h2w_type_trusted_mention") {',
    "h2w_register",
  );
  const wakeRegistrationSource = sliceSource(
    "  async function currentAdapterProjectIdentity(convKey)",
    "\n  function startConversationRouteWatch()",
    "wake registration helpers",
    wakeSource,
  );
  const routeWatchSource = sliceSource(
    "  function startConversationRouteWatch()",
    "\n  function assistantSignature(",
    "conversation route watch",
    wakeSource,
  );
  const wakeGetConvKeySource = sliceSource(
    '      if (msg?.type === "h2w_get_convkey") {',
    '\n      if (msg?.type === "h2w_snapshot_turn") {',
    "wake h2w_get_convkey handler",
    wakeSource,
  );

  const openTabs = tabs || [{ id: tabId, url: convKey }];
  const calls = {
    endpointRegisters: [],
    registryOps: [],
    tabProbes: [],
    bgMessages: [],
    recoveries: [],
  };
  let endpointGate = null;
  let seq = 0;

  const defaultRegistryHandler = async (body) => {
    seq += 1;
    if (body.operation === "provider.observe") return { ok: true };
    if (body.operation === "resource.observe") {
      return {
        ok: true,
        resource: {
          resource_ref: `br_${body.kind}_${body.native_identity}_${seq}`,
        },
        pending_dispatch: null,
      };
    }
    return { ok: true };
  };

  const tabListeners = new Map();
  let bgDispatch = null;

  const chrome = {
    tabs: {
      async query() {
        return openTabs;
      },
      async get(id) {
        return openTabs.find((entry) => entry.id === id) || null;
      },
      async sendMessage(id, msg) {
        calls.tabProbes.push({ tabId: id, msg });
        if (tabMessageOverride) {
          const override = await tabMessageOverride(id, msg);
          if (override !== undefined) return override;
        }
        const listener = tabListeners.get(id);
        if (!listener) throw new Error("Receiving end does not exist");
        return await listener(msg);
      },
    },
  };

  const bg = new Function(
    "calls",
    "chrome",
    "chatGptConversationInfo",
    "conversationInfoFromSupportedUrl",
    "setTimeout",
    "clearTimeout",
    "getEndpointGate",
    "handleRegistryPost",
    "handleLoadBindings",
    "initialEndpoint",
    `
    let browserEndpoint = initialEndpoint;
    let pushStream = null;
    let nextEndpointRef = 0;
    const configReady = Promise.resolve();
    const STATE_FETCH_MS = 1000;
    const H2W_SCRIPT_VERSION = "test";
    const TAB_RECOVERY_COOLDOWN_MS = 30000;
    const PAGE_HEALTH_FORCE_RELOAD_COOLDOWN_MS = 30000;
    const tabVersions = new Map();
    const reloadedTabs = new Map();
    const tabRecoveryAttemptAt = new Map();
    const pageHealthForceReloadAt = new Map();
    const browserSessionTargets = new Map();
    const browserTabScopes = new Map();
    const experimentalSiteEnabled = () => false;
    const hasHostPermission = async () => true;
    const loadBindings = () => handleLoadBindings();
    const saveBindings = async () => {};
    const bindingsForPageInfo = () => [];
    const migrateChatGptRootBindingState = async () => ({ migrated: false });
    const migrateZaiRootConversationState = async () => ({ migrated: false });
    const formatPlatformAccountDisplay = (_site, email) => email || null;
    const observedAppKeywords = () => [];
    const noteAutoBindWatch = async () => null;
    const autoBindWatchedSession = async () => null;
    const forgetAutoBindWatch = async () => {};
    const adoptProjectConversationTarget = async () => {};
    const isProjectScopedBinding = () => false;
    const protectBoundTab = async () => null;
    const ensurePushStream = () => {};
    const bindingView = (b) => b;
    const normalizeWorkspaceId = (b) => b?.workspace_id || null;
    const normalizeAppKeyword = (k) => k || null;
    const bindingKeyForConversationInfo = (p, c) => p?.convKey || c || null;
    const replayHeldSourceTurn = async () => {};
    const stopPushStream = () => { pushStream = null; };
    const callLog = () => {};
    const sleep = async () => {};
    const waitForTabComplete = async () => {};
    const missingReceiverError = () => false;
    const browserRegistryUrl = () => "http://local/extension/browser/registry";
    const getOrCreateBrowserProfileSeed = async () => "0".repeat(64);
    const getBrowserObservationGeneration = async () => 1;
    const postBrowserRegistry = async (body) => {
      calls.registryOps.push(body);
      return await handleRegistryPost(body);
    };
    const localHerdrFetch = async (_url, init) => {
      const body = JSON.parse(init.body);
      calls.endpointRegisters.push(body.operation);
      const gate = getEndpointGate();
      if (gate) await gate;
      nextEndpointRef += 1;
      const endpoint = {
        endpoint_ref: "bep_" + String(nextEndpointRef).padStart(64, "0"),
        consent_revision: 0,
      };
      return { ok: true, status: 200, json: async () => ({ ok: true, endpoint }) };
    };
    ${registrySource}
    ${urlAndTabInfoSource}
    ${browserConvSource}
    ${observeSource}
    ${reclaimSource}
    ${recoverySource}
    const _origRecover = recoverOpenChatGptBrowserRegistry;
    recoverOpenChatGptBrowserRegistry = (...args) => {
      const p = _origRecover(...args);
      calls.recoveries.push(p);
      return p;
    };
    ${reconciliationSource}
    ${registerOnceSource}
    async function dispatchBg(msg, sender) {
      return await new Promise((sendResponse) => {
        ${clearScopeSource}
        if (msg?.type === "h2w_hello") {
          (() => {
            ${helloSource}
          })();
          sendResponse({ ok: true });
          return;
        }
        ${registerMsgSource}
        sendResponse({ ok: false, error: "unhandled" });
      });
    }
    return {
      dispatchBg,
      registerEndpoint: registerLocalBrowserEndpoint,
      recoverTabs: recoverOpenChatGptBrowserRegistry,
      reclaimClosedTabState,
      browserTabScopes,
      browserSessionTargets,
      get endpoint() { return browserEndpoint; },
    };
    `,
  )(
    calls,
    chrome,
    chatGptConversationInfo,
    conversationInfoFromSupportedUrl,
    clock.setTimeout,
    clock.clearTimeout,
    () => endpointGate,
    (body) => (registryHandler ? registryHandler(body, defaultRegistryHandler) : defaultRegistryHandler(body)),
    () => (loadBindingsHandler ? loadBindingsHandler() : Promise.resolve({})),
    initialRegisteredEndpoint
      ? { endpoint_ref: "bep_" + "0".repeat(64), consent_revision: 0 }
      : null,
  );
  bgDispatch = bg.dispatchBg;

  function mountTab(
    id = tabId,
    initialKey = convKey,
    tabSite = site,
    account = initialAccount,
    { projects = [], senderMeta = null, routeWatch = false } = {},
  ) {
    let currentKey = initialKey;
    let currentAccount = account;
    let currentProjects = projects;
    const intervalIds = [];
    const mountHiddenIdleInterval = (fn, ms) => {
      let active = true;
      let timerId = null;
      const scheduleNext = () => {
        if (!active) return;
        timerId = clock.setTimeout(() => {
          if (!active) return;
          fn();
          scheduleNext();
        }, ms);
      };
      scheduleNext();
      const handle = { stop() { active = false; if (timerId !== null) clock.clearTimeout(timerId); } };
      intervalIds.push(handle);
      return handle;
    };
    const contentApi = new Function(
      "setTimeout",
      "clearTimeout",
      "sendBg",
      "getKey",
      "getAccount",
      "getProjects",
      "mountHiddenIdleInterval",
      `
      let registeredConvKey = null;
      let registeredBrowserSessionRef = null;
      let registeredBrowserGeneration = null;
      let registeredHerdrAppKeyword = null;
      let registeredConversationBound = false;
      let browserRegistrationAttempt = 0;
      const ADAPTER = {
        name: ${JSON.stringify(tabSite)},
        getConversationKey: () => getKey(),
        resolveProjectIdentity: async () => null,
        getAccountNativeIdentity: async () => getAccount(),
      };
      const location = { get href() { return getKey(); } };
      const window = { addEventListener: () => {} };
      const document = { hidden: false, addEventListener: () => {} };
      const runtimeAlive = () => true;
      const browserAccountNativeIdentity = async () => {
        try {
          const value = await ADAPTER.getAccountNativeIdentity();
          return typeof value === "string" && value.trim() ? value.trim() : null;
        } catch (_) {
          return null;
        }
      };
      const chatGptProjectCatalogCache = { accountNativeIdentity: null, fetchedAt: 0, projects: [] };
      const chatGptProjectCatalog = async () => getProjects();
      const currentChatGptProjectFromCatalog = () => null;
      const chatGptConversationId = () => null;
      const fetchChatGptConversationSnapshot = async () => ({ ok: false });
      const fetchChatGptConversation = async () => ({ ok: false });
      const ensureConversationHealth = async () => {};
      const refreshQueuedInsertStatus = () => {};
      const backfillCurrentChatGptContinuity = () => {};
      const restoreBrowserResultAssignment = () => {};
      const acceptedDispatchAssignments = new Map();
      const clearBrowserPendingDispatchRefresh = () => {};
      const armBrowserPendingDispatchRefresh = () => {};
      const observeBrowserResultSettlement = async () => {};
      const maybeRefreshBrowserPendingDispatchAssignment = () => {};
      const ensureQueuedInsertButton = () => {};
      const permObs = null;
      const permScheduler = null;
      const permissionTryClick = () => {};
      const CONTEXT_PRESSURE = false;
      const loadContextPressure = async () => null;
      const updateContextPressure = async () => null;
      const paintPageHud = () => {};
      let queuedInsertCount = 0;
      let browserResultProbeState = null;
      let conversationHealth = null;
      let contextPressureRecord = null;
      const removeQueuedInsertButton = () => {};
      const latestTurnForRole = () => null;
      const usesOperationalHud = () => false;
      const refreshPageHud = () => {};
      const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
      ${wakeRegistrationSource}
      ${routeWatch ? routeWatchSource : ""}
      async function onMessage(msg) {
        return await new Promise((sendResponse) => {
          ${wakeGetConvKeySource}
          sendResponse(null);
        });
      }
      return {
        register: registerCurrentConversation,
        startRouteWatch: ${routeWatch ? "startConversationRouteWatch" : "() => {}"},
        onMessage,
        instanceId: typeof browserRegistrationInstanceId === "string" ? browserRegistrationInstanceId : null,
        state() {
          return {
            convKey: registeredConvKey,
            sessionRef: registeredBrowserSessionRef,
            generation: registeredBrowserGeneration,
            bound: registeredConversationBound,
          };
        },
        status: () => lastBrowserRegistrationStatus,
      };
      `,
    )(
      clock.setTimeout,
      clock.clearTimeout,
      async (msg) => {
        calls.bgMessages.push({ tabId: id, msg });
        return await bgDispatch(msg, { tab: { id, url: currentKey }, ...(senderMeta || {}) });
      },
      () => currentKey,
      () => currentAccount,
      () => currentProjects,
      mountHiddenIdleInterval,
    );
    tabListeners.set(id, contentApi.onMessage);
    if (routeWatch) contentApi.startRouteWatch();
    return {
      register: (reason, options) => contentApi.register(reason, options),
      getConvKey: (msg = { type: "h2w_get_convkey" }) => contentApi.onMessage(msg),
      sendHello: () => bgDispatch({
        type: "h2w_hello",
        version: "test",
        registrationInstanceId: contentApi.instanceId,
      }, { tab: { id, url: currentKey }, ...(senderMeta || {}) }),
      stopRouteWatch: () => { for (const h of intervalIds) h.stop(); },
      state: () => contentApi.state(),
      status: () => contentApi.status(),
      setRoute(value) { currentKey = value; },
      setAccount(value) { currentAccount = value; },
      setProjects(value) { currentProjects = value; },
    };
  }

  return {
    bg,
    calls,
    clock,
    mountTab,
    holdEndpointRegister() {
      let release;
      endpointGate = new Promise((resolve) => { release = resolve; });
      return () => {
        endpointGate = null;
        release();
      };
    },
  };
}

test("user completes cold-start registration without a circular wait | Given an unregistered browser endpoint and an open tab whose startup h2w_register overlaps endpoint.register | When endpoint.register succeeds and triggers open-tab h2w_get_convkey refreshObservation on the same tab | Then endpoint registration, startup registration, and tab recovery all settle without deadlocking", async () => {
  for (const startupFirst of [true, false]) {
    const convKey = "https://claude.ai/chat/11111111-1111-1111-1111-111111111111";
    const harness = crossRegistrationHarness({ site: "claude", convKey, tabId: 101 });
    const tab = harness.mountTab(101, convKey, "claude", "acct-cold-start");
    const releaseEndpoint = harness.holdEndpointRegister();

    const settled = { endpoint: false, startup: false, recovery: false };
    let endpointPromise;
    let startupPromise;

    if (startupFirst) {
      startupPromise = tab.register("startup").then((value) => { settled.startup = true; return value; });
      await flush(30);
      endpointPromise = harness.bg.registerEndpoint().then((value) => { settled.endpoint = true; return value; });
    } else {
      endpointPromise = harness.bg.registerEndpoint().then((value) => { settled.endpoint = true; return value; });
      await flush(10);
      startupPromise = tab.register("startup").then((value) => { settled.startup = true; return value; });
    }

    await flush(30);
    assert.equal(settled.endpoint, false, "endpoint.register stays pending until native reply");
    assert.equal(settled.startup, false, "startup registration awaits endpoint registration");

    releaseEndpoint();
    await flush(200);
    const recoveryPromise = harness.calls.recoveries[0]
      ? harness.calls.recoveries[0].then((value) => { settled.recovery = true; return value; })
      : Promise.resolve().then(() => { settled.recovery = true; return { observed: 0 }; });
    await flush(200);

    assert.equal(settled.endpoint, true, `endpoint.register must not deadlock (startupFirst=${startupFirst})`);
    assert.equal(settled.startup, true, `startup h2w_register must not deadlock (startupFirst=${startupFirst})`);
    assert.equal(settled.recovery, true, `open-tab recovery must not deadlock (startupFirst=${startupFirst})`);

    const [endpoint, startupResult, recoveryResult] = await Promise.all([
      endpointPromise,
      startupPromise,
      recoveryPromise,
    ]);
    assert.ok(endpoint?.endpoint_ref);
    assert.ok(startupResult?.browser_session_ref);
    assert.deepEqual(recoveryResult, { observed: 1 });
    assert.deepEqual(harness.calls.endpointRegisters, ["endpoint.register"]);
    const scope = harness.bg.browserTabScopes.get(101);
    assert.ok(scope?.accountRef, "background tab scope must retain the registered account");
    const finalSessionRef = tab.state().sessionRef;
    assert.ok(finalSessionRef, "content script must hold the settled sessionRef");
    assert.equal(harness.bg.browserSessionTargets.get(finalSessionRef)?.tabId, 101);
  }
});

test("user finishes open-tab recovery past a stalled tab | Given two open tabs where the first tab never answers h2w_get_convkey | When recoverOpenChatGptBrowserRegistry runs under a virtual clock | Then the first tab times out cleanly and the second tab is still observed", async () => {
  const convKey2 = "https://claude.ai/chat/22222222-2222-2222-2222-222222222222";
  const neverResolves = new Promise(() => {});
  const harness = crossRegistrationHarness({
    site: "claude",
    tabs: [
      { id: 201, url: "https://claude.ai/chat/11111111-1111-1111-1111-111111111111" },
      { id: 202, url: convKey2 },
    ],
    initialRegisteredEndpoint: true,
    tabMessageOverride: (id) => (id === 201 ? neverResolves : undefined),
  });
  harness.mountTab(202, convKey2, "claude", "acct-tab2");

  let settled = false;
  const recoveryPromise = harness.bg.recoverTabs().then((value) => {
    settled = true;
    return value;
  });
  await flush(30);
  assert.equal(settled, false, "recovery is bounded-waiting on stalled tab 201");
  assert.deepEqual(harness.calls.tabProbes.map((entry) => entry.tabId), [201]);

  await harness.clock.advance(10000);
  await flush(60);

  assert.equal(settled, true, "virtual clock timeout must unblock open-tab recovery");
  assert.deepEqual(await recoveryPromise, { observed: 1 });
  assert.deepEqual(harness.calls.tabProbes.map((entry) => entry.tabId), [201, 202]);
});

test("user keeps background tab caches clean across late A-B-A registration replies | Given one tab whose earlier h2w_register observations stall while the same URL switches accounts A to B, A to B to A, or clears scope | When earlier observations resolve out of order | Then stale replies are rejected and neither browserTabScopes nor browserSessionTargets is polluted", async () => {
  const convKey = "https://claude.ai/chat/33333333-3333-3333-3333-333333333333";
  const pendingGates = [];
  let gen = 0;

  const harness = crossRegistrationHarness({
    site: "claude",
    convKey,
    tabId: 101,
    initialRegisteredEndpoint: true,
    registryHandler: async (body, defaultHandler) => {
      if (body.operation === "resource.observe" && body.kind === "session") {
        const currentGate = pendingGates.shift();
        if (currentGate) {
          const payload = await currentGate.promise;
          return payload;
        }
        gen += 1;
        return {
          ok: true,
          resource: { resource_ref: `br_sess_${body.native_identity}_${gen}` },
          pending_dispatch: null,
        };
      }
      if (body.operation === "resource.observe" && body.kind === "account") {
        return {
          ok: true,
          resource: { resource_ref: `br_acct_${body.native_identity}` },
        };
      }
      return defaultHandler(body);
    },
  });

  const enqueueSessionGate = () => {
    let resolve;
    const promise = new Promise((r) => { resolve = r; });
    pendingGates.push({ promise, resolve });
    return resolve;
  };

  // Sub-case 1: A -> B on the same URL (A stalls on session observe, B completes, A resolves late).
  const releaseSessionA = enqueueSessionGate();
  const reqA = harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-a",
    registrationInstanceId: "inst-1",
    registrationAttempt: 1,
  }, { tab: { id: 101, url: convKey } });
  await flush(30);

  const respB = await harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-b",
    registrationInstanceId: "inst-1",
    registrationAttempt: 2,
  }, { tab: { id: 101, url: convKey } });
  assert.equal(respB.browser_account_ref, "br_acct_acct-b");
  const sessionBRef = respB.browser_session_ref;
  assert.ok(sessionBRef);

  releaseSessionA({
    ok: true,
    resource: { resource_ref: "br_sess_stale_A" },
    pending_dispatch: null,
  });
  const respA = await reqA;
  assert.equal(respA.stale, true, "superseded A registration must be marked stale");
  assert.equal(harness.bg.browserTabScopes.get(101)?.accountRef, "br_acct_acct-b");
  assert.equal(harness.bg.browserSessionTargets.has("br_sess_stale_A"), false);
  assert.equal(harness.bg.browserSessionTargets.get(sessionBRef)?.tabId, 101);

  // Sub-case 2: A -> B -> A on the same URL; B and older A settle after newest A2.
  const releaseA1 = enqueueSessionGate();
  const reqA1 = harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-a",
    registrationInstanceId: "inst-1",
    registrationAttempt: 3,
  }, { tab: { id: 101, url: convKey } });
  await flush(30);

  const releaseB2 = enqueueSessionGate();
  const reqB2 = harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-b",
    registrationInstanceId: "inst-1",
    registrationAttempt: 4,
  }, { tab: { id: 101, url: convKey } });
  await flush(30);

  const respA2 = await harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-a",
    registrationInstanceId: "inst-1",
    registrationAttempt: 5,
  }, { tab: { id: 101, url: convKey } });
  const sessionA2Ref = respA2.browser_session_ref;
  assert.equal(respA2.browser_account_ref, "br_acct_acct-a");
  assert.ok(sessionA2Ref);

  // Also ensure an out-of-order older IPC attempt from the same instance is refused immediately.
  const outOfOrderResp = await harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-b",
    registrationInstanceId: "inst-1",
    registrationAttempt: 2,
  }, { tab: { id: 101, url: convKey } });
  assert.equal(outOfOrderResp.stale, true);

  releaseB2({
    ok: true,
    resource: { resource_ref: "br_sess_stale_B2" },
    pending_dispatch: null,
  });
  releaseA1({
    ok: true,
    resource: { resource_ref: "br_sess_stale_A1" },
    pending_dispatch: null,
  });
  const [resB2, resA1] = await Promise.all([reqB2, reqA1]);
  assert.equal(resB2.stale, true);
  assert.equal(resA1.stale, true);
  assert.equal(harness.bg.browserTabScopes.get(101)?.accountRef, "br_acct_acct-a");
  assert.deepEqual([...harness.bg.browserSessionTargets.keys()], [sessionA2Ref]);

  // Sub-case 3: stalled registration followed by h2w_clear_scope leaves caches empty.
  const releaseCleared = enqueueSessionGate();
  const reqCleared = harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-a",
    registrationInstanceId: "inst-1",
    registrationAttempt: 6,
  }, { tab: { id: 101, url: convKey } });
  await flush(30);

  const clearResp = await harness.bg.dispatchBg({
    type: "h2w_clear_scope",
    registrationInstanceId: "inst-1",
    registrationAttempt: 7,
  }, { tab: { id: 101, url: convKey } });
  assert.equal(clearResp.cleared, true);
  assert.equal(harness.bg.browserTabScopes.has(101), false);
  assert.equal(harness.bg.browserSessionTargets.size, 0);

  releaseCleared({
    ok: true,
    resource: { resource_ref: "br_sess_after_clear" },
    pending_dispatch: null,
  });
  const resAfterClear = await reqCleared;
  assert.equal(resAfterClear.stale, true);
  assert.equal(harness.bg.browserTabScopes.has(101), false);
  assert.equal(harness.bg.browserSessionTargets.size, 0);

  // Sub-case 4: normal-path compatibility keeps exact response contract.
  const normalResp = await harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-normal",
  }, { tab: { id: 101, url: convKey } });
  assert.equal(normalResp.bound, false);
  assert.equal(normalResp.browser_account_ref, "br_acct_acct-normal");
  assert.equal(normalResp.browser_generation, 1);
  assert.equal(normalResp.browser_space_ref, null);
  assert.equal(normalResp.herdr_app_keyword, null);
  assert.equal(normalResp.browser_pending_dispatch, null);
  assert.ok(normalResp.browser_session_ref);
  assert.equal(harness.bg.browserTabScopes.get(101)?.accountRef, "br_acct_acct-normal");
  assert.equal(harness.bg.browserSessionTargets.get(normalResp.browser_session_ref)?.tabId, 101);
});

test("user never ends up with mismatched accounts after a content registration timeout | Given a tab registered to account A that switches to account B while background registry calls take 2.6s across 3 ChatGPT projects | When a hard background timeout fires or the 15s caller handshake returns before the 15.6s completion | Then timeout invalidates background and clears stale content identity while healthy 3-project registration converges on B without returning A", async () => {
  const convKey = "https://chatgpt.com/c/11111111-1111-1111-1111-111111111111";
  const projects = [
    { id: "g-p-alpha", name: "Alpha" },
    { id: "g-p-beta", name: "Beta" },
    { id: "g-p-gamma", name: "Gamma" },
  ];

  // Sub-case A: hard background timeout (0 projects, stalled registry > 15s) invalidates background & clears stale A.
  {
    let seq = 0;
    let releaseStalledRegistry = null;
    let sawAcctB = false;
    let stalledOnce = false;
    const harness = crossRegistrationHarness({
      site: "chatgpt",
      convKey,
      tabId: 101,
      initialRegisteredEndpoint: true,
      registryHandler: async (body, defaultHandler) => {
        if (body.kind === "account" && body.native_identity === "acct-b") {
          sawAcctB = true;
        }
        if (sawAcctB && !stalledOnce && body.kind === "session") {
          stalledOnce = true;
          await new Promise((resolve) => { releaseStalledRegistry = resolve; });
        }
        seq += 1;
        if (body.operation === "resource.observe" && body.kind === "account") {
          return { ok: true, resource: { resource_ref: `br_acct_${body.native_identity}` } };
        }
        if (body.operation === "resource.observe" && body.kind === "session") {
          return { ok: true, resource: { resource_ref: `br_sess_${body.native_identity}_${seq}` }, pending_dispatch: null };
        }
        return defaultHandler(body);
      },
    });
    const tab = harness.mountTab(101, convKey, "chatgpt", "acct-a", {
      senderMeta: { documentId: "doc-1", frameId: 0, documentLifecycle: "active" },
    });
    await tab.register("startup");
    const sessA = tab.state().sessionRef;
    assert.ok(sessA, "initial account A registration succeeds");

    tab.setAccount("acct-b");
    let handshakeResult = null;
    const handshakePromise = tab.getConvKey({ type: "h2w_get_convkey", refreshObservation: true })
      .then((res) => { handshakeResult = res; return res; });
    await flush(30);

    await harness.clock.advance(15000);
    await flush(40);
    assert.ok(handshakeResult, "handshake must settle at 15s timeout");
    assert.equal(handshakeResult.browserSessionRef, null, "stale A session must be cleared on timeout");
    assert.equal(handshakeResult.registrationStatus, "registration_timed_out");
    assert.ok(harness.calls.bgMessages.some((m) => m.msg?.type === "h2w_clear_scope"), "timeout must invalidate background");

    releaseStalledRegistry();
    await flush(40);
    assert.equal(harness.bg.browserTabScopes.has(101), false, "late B reply must not commit after timeout");
    assert.equal(harness.bg.browserSessionTargets.size, 0);
    assert.equal(tab.state().sessionRef, null);
    assert.equal(tab.status(), "registration_timed_out");
    const plainAfter = await tab.getConvKey({ type: "h2w_get_convkey" });
    assert.notEqual(plainAfter.browserSessionRef, sessA, "subsequent plain handshake must never return stale A");
    assert.equal(plainAfter.registrationStatus, "registry_observed");
  }

  // Sub-case B: 3 ChatGPT projects, 6 registry requests x 2.6s = 15.6s (exceeds 15s caller wait, within 3-project budget).
  {
    let seq = 0;
    let delayEnabled = false;
    const harness = crossRegistrationHarness({
      site: "chatgpt",
      convKey,
      tabId: 101,
      initialRegisteredEndpoint: true,
      registryHandler: async (body, defaultHandler) => {
        if (delayEnabled) {
          await new Promise((resolve) => harness.clock.setTimeout(resolve, 2600));
        }
        seq += 1;
        if (body.operation === "resource.observe" && body.kind === "account") {
          return { ok: true, resource: { resource_ref: `br_acct_${body.native_identity}` } };
        }
        if (body.operation === "resource.observe" && body.kind === "session") {
          return { ok: true, resource: { resource_ref: `br_sess_${body.native_identity}_${seq}` }, pending_dispatch: null };
        }
        return defaultHandler(body);
      },
    });
    const tab = harness.mountTab(101, convKey, "chatgpt", "acct-a", {
      senderMeta: { documentId: "doc-2", frameId: 0, documentLifecycle: "active" },
    });
    await tab.register("startup");
    const sessA = tab.state().sessionRef;
    assert.ok(sessA);

    delayEnabled = true;
    tab.setAccount("acct-b");
    tab.setProjects(projects);
    let handshakeAt15s = null;
    const handshakePromise = tab.getConvKey({ type: "h2w_get_convkey", refreshObservation: true })
      .then((res) => { handshakeAt15s = res; return res; });
    await flush(30);

    await harness.clock.advance(15000);
    await flush(40);
    assert.ok(handshakeAt15s, "caller wait settles at 15s while 3-project registration continues");
    assert.equal(handshakeAt15s.browserSessionRef, null, "must never return stale A session at 15s");
    assert.equal(handshakeAt15s.registrationStatus, "registering");

    await harness.clock.advance(1000);
    await flush(40);
    assert.equal(harness.bg.browserTabScopes.get(101)?.accountRef, "br_acct_acct-b");
    assert.ok(tab.state().sessionRef && tab.state().sessionRef !== sessA, "content commits B at 15.6s");
    assert.equal(tab.state().sessionRef, [...harness.bg.browserSessionTargets.keys()][0]);
    assert.equal(tab.status(), "registry_observed");
    const plainAfter = await tab.getConvKey({ type: "h2w_get_convkey" });
    assert.equal(plainAfter.browserSessionRef, tab.state().sessionRef, "plain handshake returns B");
  }
});

test("user finishes slow 100-project registration without route-poll retry storms | Given a ChatGPT tab with 100 Projects where each registry request takes 165ms (~17s total) and the 1s route poll runs | When startup registration runs under a virtual clock | Then the 15s caller wait shows registering without cancelling the in-flight run, registration completes once around 17s, and a truly hung 0-project run backs off after timing out", async () => {
  const convKey = "https://chatgpt.com/c/22222222-2222-2222-2222-222222222222";
  const projects = Array.from({ length: 100 }, (_, i) => ({
    id: `g-p-proj_${i + 1}`,
    name: `Project ${i + 1}`,
  }));

  // Sub-case A: 100 projects x 165ms (~17s total) completes with 1 h2w_register and 103 registry calls.
  {
    let seq = 0;
    const harness = crossRegistrationHarness({
      site: "chatgpt",
      convKey,
      tabId: 101,
      initialRegisteredEndpoint: true,
      registryHandler: async (body, defaultHandler) => {
        await new Promise((resolve) => harness.clock.setTimeout(resolve, 165));
        seq += 1;
        if (body.operation === "resource.observe" && body.kind === "account") {
          return { ok: true, resource: { resource_ref: `br_acct_${body.native_identity}` } };
        }
        if (body.operation === "resource.observe" && body.kind === "session") {
          return { ok: true, resource: { resource_ref: `br_sess_${seq}` }, pending_dispatch: null };
        }
        return defaultHandler(body);
      },
    });
    const tab = harness.mountTab(101, convKey, "chatgpt", "acct-100", {
      projects,
      routeWatch: true,
      senderMeta: { documentId: "doc-100", frameId: 0, documentLifecycle: "active" },
    });

    let startupSettled = false;
    const startupPromise = tab.register("startup").then((res) => { startupSettled = true; return res; });
    await flush(30);
    await harness.clock.advance(15000);
    await flush(40);
    assert.equal(startupSettled, true, "caller wait settles at 15s");
    assert.equal(tab.status(), "registering");
    assert.equal(
      harness.calls.bgMessages.filter((m) => m.msg?.type === "h2w_register").length,
      1,
      "route poll must not cancel or stack a second h2w_register",
    );

    await harness.clock.advance(49000);
    await flush(40);
    tab.stopRouteWatch();
    await startupPromise;

    assert.equal(harness.calls.bgMessages.filter((m) => m.msg?.type === "h2w_register").length, 1);
    assert.equal(harness.calls.registryOps.length, 103, "1 provider + 1 account + 100 spaces + 1 session");
    assert.equal(tab.status(), "registry_observed");
    assert.ok(tab.state().sessionRef, "content committed slow registration");
    assert.equal(harness.bg.browserSessionTargets.get(tab.state().sessionRef)?.tabId, 101);
  }

  // Sub-case B: truly hung 0-project registration with 1s route watch times out once at 15s and cools down.
  {
    const harness = crossRegistrationHarness({
      site: "chatgpt",
      convKey,
      tabId: 102,
      initialRegisteredEndpoint: true,
      registryHandler: async (body, defaultHandler) => {
        if (body.kind === "session") return await new Promise(() => {});
        return defaultHandler(body);
      },
    });
    const tab = harness.mountTab(102, convKey, "chatgpt", "acct-hung", {
      routeWatch: true,
      senderMeta: { documentId: "doc-hung", frameId: 0, documentLifecycle: "active" },
    });
    void tab.register("startup");
    await flush(30);
    await harness.clock.advance(40000);
    await flush(40);
    tab.stopRouteWatch();

    assert.equal(
      harness.calls.bgMessages.filter((m) => m.msg?.type === "h2w_register").length,
      1,
      "hung registration must not retry-storm during poll cooldown",
    );
    assert.equal(tab.status(), "registration_timed_out");
    assert.equal(harness.bg.browserTabScopes.has(102), false);
  }
});

test("user isolates background registration tokens by sender document across reloads, closes, and scope clears | Given an in-flight registration paused before loadBindings completes | When a newer document registers or clears, the tab closes, or an older/subframe document sends h2w_register or h2w_clear_scope | Then the older or non-active document can never preempt, revive, or clear the active document's cache", async () => {
  const convKey = "https://claude.ai/chat/44444444-4444-4444-4444-444444444444";
  const bindingGates = [];
  const nextBindingGate = () => {
    if (!bindingGates.length) return Promise.resolve({});
    return bindingGates.shift().promise;
  };
  let seq = 0;
  const harness = crossRegistrationHarness({
    site: "claude",
    convKey,
    tabId: 101,
    initialRegisteredEndpoint: true,
    loadBindingsHandler: nextBindingGate,
    registryHandler: async (body, defaultHandler) => {
      seq += 1;
      if (body.operation === "resource.observe" && body.kind === "account") {
        return { ok: true, resource: { resource_ref: `br_acct_${body.native_identity}` } };
      }
      if (body.operation === "resource.observe" && body.kind === "session") {
        return { ok: true, resource: { resource_ref: `br_sess_${body.native_identity}_${seq}` }, pending_dispatch: null };
      }
      return defaultHandler(body);
    },
  });

  // Sub-case A: doc A pauses in loadBindings(), doc B reloads and registers, doc A resumes -> A rejected, B kept.
  let releaseA;
  bindingGates.push({ promise: new Promise((r) => { releaseA = r; }) });
  const reqA = harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-old",
    registrationInstanceId: "inst-A",
    registrationAttempt: 1,
  }, { tab: { id: 101, url: convKey }, documentId: "doc-A", frameId: 0, documentLifecycle: "active" });
  await flush(20);

  const respB = await harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-new",
    registrationInstanceId: "inst-B",
    registrationAttempt: 1,
  }, { tab: { id: 101, url: convKey }, documentId: "doc-B", frameId: 0, documentLifecycle: "active" });
  assert.equal(respB.browser_account_ref, "br_acct_acct-new");
  const sessionB = respB.browser_session_ref;
  assert.ok(sessionB);

  releaseA({});
  const respA = await reqA;
  assert.equal(respA.stale, true, "older document A must be rejected as stale after doc B registers");
  assert.equal(harness.bg.browserTabScopes.get(101)?.accountRef, "br_acct_acct-new");
  assert.deepEqual([...harness.bg.browserSessionTargets.keys()], [sessionB]);

  // Sub-case B: tab 102 pauses in loadBindings(), tab closes (reclaimClosedTabState), release -> no cache revival.
  let releaseClosed;
  bindingGates.push({ promise: new Promise((r) => { releaseClosed = r; }) });
  const reqClosed = harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-closed",
    registrationInstanceId: "inst-closed",
    registrationAttempt: 1,
  }, { tab: { id: 102, url: convKey }, documentId: "doc-closed", frameId: 0, documentLifecycle: "active" });
  await flush(20);
  harness.bg.reclaimClosedTabState(102);
  releaseClosed({});
  const respClosed = await reqClosed;
  assert.equal(respClosed.stale, true, "closed tab registration must not revive caches");
  assert.equal(harness.bg.browserTabScopes.has(102), false);

  // Sub-case C: old document A sends h2w_clear_scope after B is active -> rejected, B's cache remains intact.
  const staleClear = await harness.bg.dispatchBg({
    type: "h2w_clear_scope",
    registrationInstanceId: "inst-A",
    registrationAttempt: 2,
  }, { tab: { id: 101, url: convKey }, documentId: "doc-A", frameId: 0, documentLifecycle: "active" });
  assert.equal(staleClear.cleared, false);
  assert.equal(staleClear.stale, true);
  assert.equal(harness.bg.browserTabScopes.get(101)?.accountRef, "br_acct_acct-new");
  assert.equal(harness.bg.browserSessionTargets.get(sessionB)?.tabId, 101);

  // Sub-case D: subframe (frameId: 1) and non-active documentLifecycle ("cached") are rejected.
  const subframeReg = await harness.bg.dispatchBg({
    type: "h2w_register",
    site: "claude",
    url: convKey,
    convKey,
    accountNativeIdentity: "acct-subframe",
    registrationInstanceId: "inst-sub",
    registrationAttempt: 1,
  }, { tab: { id: 101, url: convKey }, documentId: "doc-sub", frameId: 1, documentLifecycle: "active" });
  assert.equal(subframeReg.stale, true);
  const cachedClear = await harness.bg.dispatchBg({
    type: "h2w_clear_scope",
    registrationInstanceId: "inst-B",
    registrationAttempt: 2,
  }, { tab: { id: 101, url: convKey }, documentId: "doc-B", frameId: 0, documentLifecycle: "cached" });
  assert.equal(cachedClear.cleared, false);
  assert.equal(cachedClear.stale, true);
  assert.equal(harness.bg.browserTabScopes.get(101)?.accountRef, "br_acct_acct-new");
});
