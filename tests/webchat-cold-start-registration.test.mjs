// Cold-start mutual-wait deadlock regression test across extension/background.js
// and extension/content/wake.js. Slices the real registration, recovery, and
// endpoint reconciliation functions and wires them through a contract-checked
// native-fetch fake and an in-memory Chrome message bridge.
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const backgroundSource = readFileSync(
  new URL("../extension/background.js", import.meta.url),
  "utf8",
);
const wakeSource = readFileSync(
  new URL("../extension/content/wake.js", import.meta.url),
  "utf8",
);

function sliceSource(source, startMarker, endMarker, what) {
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
  return source.slice(start, end);
}

const conversationInfoForTabSource = sliceSource(
  backgroundSource,
  "function enrichConversationInfoWithBrowserScope(",
  "\n// ---- ChatGPT MAIN-world",
  "enrichConversationInfoWithBrowserScope + conversationInfoForTab",
);
const postBrowserRegistrySource = sliceSource(
  backgroundSource,
  "async function postBrowserRegistry(",
  "\n// #734 N-1:",
  "postBrowserRegistry",
);
const observeBrowserConversationSource = sliceSource(
  backgroundSource,
  "function browserProviderCapabilities(",
  "\nfunction validBrowserProfileSeed(",
  "observeBrowserConversation",
);
const recoverRegistrySource = sliceSource(
  backgroundSource,
  "async function recoverOpenChatGptBrowserRegistry()",
  "\n// ---- #632 browser endpoint runtime reconciliation (begin) ----",
  "recoverOpenChatGptBrowserRegistry",
).replace(
  "async function recoverOpenChatGptBrowserRegistry()",
  "async function realRecoverOpenChatGptBrowserRegistry()",
);
const reconciliation632Source = sliceSource(
  backgroundSource,
  "// ---- #632 browser endpoint runtime reconciliation (begin) ----",
  "// ---- #632 browser endpoint runtime reconciliation (end) ----",
  "browser endpoint runtime reconciliation",
);
const registerEndpointOnceSource = sliceSource(
  backgroundSource,
  "async function registerLocalBrowserEndpointOnce()",
  "\n/** Post one finalized turn",
  "registerLocalBrowserEndpointOnce",
);

const h2wGetConvKeySource = sliceSource(
  wakeSource,
  '      if (msg?.type === "h2w_get_convkey") {',
  '\n      if (msg?.type === "h2w_snapshot_turn") {',
  "h2w_get_convkey handler",
);
const registrationSource = sliceSource(
  wakeSource,
  "  async function currentAdapterProjectIdentity(convKey)",
  "\n  function startConversationRouteWatch()",
  "conversation registration helpers",
);

const TAB_ID = 42;
const CONV_ID = "11111111-1111-4111-8111-111111111111";
const CONV_KEY = `https://chatgpt.com/c/${CONV_ID}`;
const ACCOUNT_ID = "user-cold-start-1";

function createDeferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function awaitBounded(promise, label, timeoutMs = 300) {
  let timer = null;
  try {
    return await Promise.race([
      promise,
      new Promise((_, reject) => {
        timer = setTimeout(
          () => reject(new Error(`bounded wait expired (${timeoutMs}ms): ${label}`)),
          timeoutMs,
        );
        timer.unref?.();
      }),
    ]);
  } finally {
    if (timer) clearTimeout(timer);
  }
}

function createColdStartHarness({ gateEndpointRegister = false, hangRecovery = false } = {}) {
  const endpointRegisterStarted = createDeferred();
  const endpointRegisterGate = gateEndpointRegister ? createDeferred() : null;
  const h2wRegisterStarted = createDeferred();
  const recoveryStartedDeferred = createDeferred();
  const recoverySettledDeferred = createDeferred();
  const recoveryGate = hangRecovery ? createDeferred() : null;

  const calls = {
    endpointRegisters: 0,
    providerObserves: 0,
    resourceObserves: [],
    stops: 0,
    ensures: 0,
    recoveryStarted: 0,
    recoverySettled: 0,
    recoveryResult: null,
    recoveryError: null,
    logs: [],
  };

  let recoveryPromise = null;
  let contentMessageHandler = null;

  const localHerdrFetch = async (url, init) => {
    assert.equal(url, "http://local/extension/browser/registry");
    const body = JSON.parse(init.body);
    assert.match(String(body.profile_seed || ""), /^[0-9a-f]{64}$/);
    assert.ok(Number.isFinite(body.observed_at), "observed_at must be finite");

    if (body.operation === "endpoint.register") {
      assert.equal(typeof body.extension_version, "string");
      calls.endpointRegisters += 1;
      endpointRegisterStarted.resolve();
      if (endpointRegisterGate) await endpointRegisterGate.promise;
      const endpoint = {
        endpoint_ref: "bep_" + String(calls.endpointRegisters).padStart(64, "0"),
        consent_revision: 0,
      };
      return { ok: true, status: 200, json: async () => ({ ok: true, endpoint }) };
    }

    assert.match(String(body.endpoint_ref || ""), /^bep_[0-9a-f]{64}$/);
    if (body.operation === "provider.observe") {
      assert.equal(body.provider, "chatgpt");
      assert.equal(body.adapter_protocol_version, 1);
      calls.providerObserves += 1;
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }

    if (body.operation === "resource.observe") {
      assert.ok(["account", "space", "session"].includes(body.kind), `unexpected kind: ${body.kind}`);
      assert.equal(typeof body.native_identity, "string");
      calls.resourceObserves.push({ kind: body.kind, native_identity: body.native_identity });
      const prefix = body.kind === "account" ? "ba_" : body.kind === "space" ? "bp_" : "bs_";
      const ref = prefix + Buffer.from(body.native_identity).toString("hex").slice(0, 64).padEnd(64, "0");
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, resource: { resource_ref: ref }, pending_dispatch: null }),
      };
    }

    throw new Error(`unexpected browser registry operation: ${body.operation}`);
  };

  const bgApi = new Function(
    "calls",
    "localHerdrFetch",
    "recoveryGate",
    "trackRecovery",
    "dispatchTabMessage",
    "TAB_ID",
    "CONV_KEY",
    `
    let browserEndpoint = null;
    let pushStream = null;
    const configReady = Promise.resolve();
    const STATE_FETCH_MS = 1000;
    const TAB_RECOVERY_COOLDOWN_MS = 30000;
    const H2W_SCRIPT_VERSION = "0.1.258";
    const PROFILE_SEED = "a".repeat(64);
    const browserTabScopes = new Map();
    const browserSessionTargets = new Map();
    const tabRecoveryAttemptAt = new Map();
    const browserRegistryUrl = () => "http://local/extension/browser/registry";
    const getOrCreateBrowserProfileSeed = async () => PROFILE_SEED;
    const getBrowserObservationGeneration = async () => 1;
    const callLog = (...args) => calls.logs.push(args.join(" "));
    const stopPushStream = () => { calls.stops += 1; pushStream = null; };
    const loadBindings = async () => ({});
    const ensurePushStream = async () => { calls.ensures += 1; };
    const sleep = async () => {};
    const waitForTabComplete = async () => {};
    const missingReceiverError = () => false;
    const getProviderEntry = (site) => (site === "chatgpt"
      ? { site: "chatgpt", tier: "core", parseConversation: () => null }
      : null);
    const supportedBrowserRegistryProviders = () => [
      { site: "chatgpt", tier: "core", tabPattern: "https://chatgpt.com/*", parseConversation: () => null },
    ];
    const providerProjectPageKey = (_site, projectId) =>
      (projectId ? "https://chatgpt.com/g/" + encodeURIComponent(projectId) : null);
    const browserConversationInfoFromSupportedUrl = (rawUrl) => {
      const m = String(rawUrl || "").match(/^https:\\/\\/chatgpt\\.com\\/c\\/([^/?#]+)/);
      if (!m) return null;
      return {
        site: "chatgpt",
        convKey: "https://chatgpt.com/c/" + m[1],
        conversation_id: m[1],
        project_id: null,
        project_name: null,
      };
    };
    const browserConversationInfo = (_provider, rawUrl) => browserConversationInfoFromSupportedUrl(rawUrl);
    const chrome = {
      tabs: {
        query: async () => [{ id: TAB_ID, url: CONV_KEY }],
        get: async (tabId) => (tabId === TAB_ID ? { id: TAB_ID, url: CONV_KEY } : null),
        reload: async () => {},
        sendMessage: async (tabId, msg) => {
          if (recoveryGate) await recoveryGate.promise;
          return dispatchTabMessage(tabId, msg);
        },
      },
    };
    ${conversationInfoForTabSource}
    ${postBrowserRegistrySource}
    ${observeBrowserConversationSource}
    ${recoverRegistrySource}
    function recoverOpenChatGptBrowserRegistry() {
      const p = realRecoverOpenChatGptBrowserRegistry();
      trackRecovery(p);
      return p;
    }
    ${reconciliation632Source}
    ${registerEndpointOnceSource}
    return {
      registerEndpoint: registerLocalBrowserEndpoint,
      invalidateForRuntime: invalidateBrowserEndpointForRuntime,
      observeConversation: observeBrowserConversation,
      setPushStream(value) { pushStream = value; },
      sessionTarget(sessionRef) { return browserSessionTargets.get(sessionRef) || null; },
      get endpoint() { return browserEndpoint; },
    };
    `,
  )(
    calls,
    localHerdrFetch,
    recoveryGate,
    (p) => {
      recoveryPromise = p;
      calls.recoveryStarted += 1;
      recoveryStartedDeferred.resolve();
      p.then(
        (res) => {
          calls.recoverySettled += 1;
          calls.recoveryResult = res;
          recoverySettledDeferred.resolve(res);
        },
        (err) => {
          calls.recoverySettled += 1;
          calls.recoveryError = err;
          recoverySettledDeferred.resolve({ error: err });
        },
      );
    },
    (tabId, msg) => {
      if (tabId !== TAB_ID || !contentMessageHandler) return Promise.resolve(null);
      return contentMessageHandler(msg);
    },
    TAB_ID,
    CONV_KEY,
  );

  const handleH2wRegister = async (msg) => {
    const obsPromise = bgApi.observeConversation({
      provider: msg.site,
      tabId: TAB_ID,
      convKey: String(msg.convKey || ""),
      pageInfo: {
        site: "chatgpt",
        convKey: CONV_KEY,
        conversation_id: CONV_ID,
        project_id: null,
        project_name: null,
      },
      accountNativeIdentity: String(msg.accountNativeIdentity || "").trim(),
      accountDisplayLabel: null,
      projects: Array.isArray(msg.browserProjects) ? msg.browserProjects : [],
      reservationRef: null,
    });
    h2wRegisterStarted.resolve();
    const browserObservation = await obsPromise;
    return {
      bound: false,
      browser_session_ref: browserObservation?.sessionRef || null,
      herdr_app_keyword: null,
      browser_pending_dispatch: browserObservation?.pendingDispatch || null,
      browser_generation: browserObservation?.observationGeneration || null,
      browser_account_ref: browserObservation?.accountRef || null,
      browser_space_ref: browserObservation?.spaceRef || null,
    };
  };

  const contentApi = new Function(
    "handleH2wRegister",
    "CONV_ID",
    "CONV_KEY",
    "ACCOUNT_ID",
    `
    let registeredConvKey = null;
    let registeredBrowserSessionRef = null;
    let registeredBrowserGeneration = null;
    let registeredHerdrAppKeyword = null;
    let registeredConversationBound = false;
    let browserRegistrationAttempt = 0;
    const chatGptProjectCatalogCache = { projects: [] };
    const ADAPTER = {
      name: "chatgpt",
      getConversationKey: () => CONV_KEY,
      resolveProjectIdentity: async () => null,
      getAccountObservation: async () => ({ nativeIdentity: ACCOUNT_ID, email: null }),
    };
    const location = { href: CONV_KEY, origin: "https://chatgpt.com" };
    const runtimeAlive = () => true;
    const browserAccountNativeIdentity = async () => ACCOUNT_ID;
    const chatGptProjectCatalog = async () => [];
    const currentChatGptProjectFromCatalog = () => null;
    const chatGptConversationId = () => CONV_ID;
    const fetchChatGptConversationSnapshot = async () => ({ ok: true, userMessageId: "user-msg-1" });
    const fetchChatGptConversation = async () => ({ ok: false });
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationRef";
    const sessionStorage = { getItem: () => null, removeItem: () => {} };
    const sendBg = async (msg) => {
      if (msg?.type === "h2w_register") return handleH2wRegister(msg);
      return null;
    };
    const ensureConversationHealth = async () => {};
    const refreshQueuedInsertStatus = () => {};
    const backfillCurrentChatGptContinuity = () => {};
    const restoreBrowserResultAssignment = () => {};
    const armBrowserPendingDispatchRefresh = () => {};
    const clearBrowserPendingDispatchRefresh = () => {};
    const acceptedDispatchAssignments = new Map();
    const observeBrowserResultSettlement = async () => {};
    let browserResultProbeState = null;
    let conversationHealth = null;
    let contextPressureRecord = null;
    const CONTEXT_PRESSURE = false;
    const loadContextPressure = async () => null;
    const updateContextPressure = async () => null;
    const paintPageHud = () => {};
    let queuedInsertCount = 0;
    const removeQueuedInsertButton = () => {};
    const latestTurnForRole = () => null;
    const usesOperationalHud = () => false;
    const refreshPageHud = () => {};
    ${registrationSource}
    function handleMessage(msg) {
      return new Promise((resolve) => {
        const sendResponse = (payload) => resolve(payload);
        ${h2wGetConvKeySource}
        resolve(null);
      });
    }
    return {
      start: (reason) => registerCurrentConversation(reason),
      handleMessage,
      state: () => ({
        convKey: registeredConvKey,
        sessionRef: registeredBrowserSessionRef,
        generation: registeredBrowserGeneration,
      }),
    };
    `,
  )(handleH2wRegister, CONV_ID, CONV_KEY, ACCOUNT_ID);

  contentMessageHandler = (msg) => contentApi.handleMessage(msg);

  return {
    calls,
    endpointRegisterStarted: endpointRegisterStarted.promise,
    releaseEndpointRegister: () => endpointRegisterGate?.resolve(),
    h2wRegisterStarted: h2wRegisterStarted.promise,
    recoveryStarted: recoveryStartedDeferred.promise,
    waitForRecoveryResult: async () => {
      await recoveryStartedDeferred.promise;
      return recoveryPromise;
    },
    waitForRecoverySettled: () => recoverySettledDeferred.promise,
    rejectRecoveryGate: (error) => recoveryGate?.reject(error),
    bg: bgApi,
    content: contentApi,
  };
}

test("user completes cold-start WebChat registration without deadlocking | Given an open ChatGPT tab and an unregistered browser endpoint | When cold start runs startup-first, endpoint-first, or with hung tab recovery | Then endpoint registers once per cold start, both orders settle with observed=1 and matching session refs, and hung recovery does not block endpoint return", { timeout: 5000 }, async () => {
  const failures = [];

  // Scenario 1: content startup triggers h2w_register before endpoint is registered.
  try {
    const h1 = createColdStartHarness();
    const startupPromise = h1.content.start("startup");
    const startupResp = await awaitBounded(startupPromise, "startup-first content registration");
    const recoveryResult = await awaitBounded(h1.waitForRecoveryResult(), "startup-first recovery");

    assert.equal(h1.calls.endpointRegisters, 1, "endpoint must register exactly once");
    assert.deepEqual(recoveryResult, { observed: 1 }, "recovery must observe the open tab");
    const sessionRef = startupResp?.browser_session_ref;
    assert.match(String(sessionRef || ""), /^bs_[0-9a-f]{64}$/);
    assert.equal(h1.content.state().sessionRef, sessionRef, "content holds registered sessionRef");
    assert.deepEqual(
      {
        tabId: h1.bg.sessionTarget(sessionRef)?.tabId,
        convKey: h1.bg.sessionTarget(sessionRef)?.convKey,
      },
      { tabId: TAB_ID, convKey: CONV_KEY },
      "background session target must match content tab and convKey",
    );
  } catch (error) {
    failures.push(`startup-first: ${error.message}`);
  }

  // Scenario 2: background endpoint registration starts first while content startup joins mid-flight.
  try {
    const h2 = createColdStartHarness({ gateEndpointRegister: true });
    const endpointPromise = h2.bg.registerEndpoint();
    await awaitBounded(h2.endpointRegisterStarted, "endpoint-first endpoint.register started");

    const startupPromise = h2.content.start("startup");
    await awaitBounded(h2.h2wRegisterStarted, "endpoint-first h2w_register reached background");
    h2.releaseEndpointRegister();

    const endpoint = await awaitBounded(endpointPromise, "endpoint-first endpoint registration");
    const startupResp = await awaitBounded(startupPromise, "endpoint-first content registration");
    const recoveryResult = await awaitBounded(h2.waitForRecoveryResult(), "endpoint-first recovery");

    assert.match(String(endpoint?.endpoint_ref || ""), /^bep_[0-9a-f]{64}$/);
    assert.equal(h2.calls.endpointRegisters, 1, "endpoint must register exactly once");
    assert.deepEqual(recoveryResult, { observed: 1 }, "recovery must observe the open tab");
    const sessionRef = startupResp?.browser_session_ref;
    assert.match(String(sessionRef || ""), /^bs_[0-9a-f]{64}$/);
    assert.equal(h2.content.state().sessionRef, sessionRef, "content holds registered sessionRef");
    assert.deepEqual(
      {
        tabId: h2.bg.sessionTarget(sessionRef)?.tabId,
        convKey: h2.bg.sessionTarget(sessionRef)?.convKey,
      },
      { tabId: TAB_ID, convKey: CONV_KEY },
      "background session target must match content tab and convKey",
    );
  } catch (error) {
    failures.push(`endpoint-first: ${error.message}`);
  }

  // Scenario 3: tab recovery hangs while #633 push-stream refresh still runs before endpoint return.
  const h3 = createColdStartHarness({ hangRecovery: true });
  try {
    h3.bg.setPushStream({ ctrl: {} });
    const endpointPromise = h3.bg.invalidateForRuntime("boot-b", "endpoint_registered=false");
    const endpoint = await awaitBounded(endpointPromise, "recovery-hung endpoint return");

    assert.match(String(endpoint?.endpoint_ref || ""), /^bep_[0-9a-f]{64}$/);
    assert.equal(h3.calls.endpointRegisters, 1);
    assert.equal(h3.calls.stops, 1, "#633 push stream must be stopped before endpoint returns");
    assert.equal(h3.calls.ensures, 1, "#633 replacement push stream must be ensured before endpoint returns");
    assert.equal(h3.calls.recoveryStarted, 1, "recovery must be triggered asynchronously");
    assert.equal(h3.calls.recoverySettled, 0, "hung recovery must still be pending when endpoint returns");
  } catch (error) {
    failures.push(`recovery-hung: ${error.message}`);
  } finally {
    if (h3.calls.recoveryStarted > 0) {
      h3.rejectRecoveryGate(new Error("tab-recovery-aborted"));
      await awaitBounded(h3.waitForRecoverySettled(), "hung recovery error caught");
    }
  }

  assert.deepEqual(failures, [], failures.join(" | "));
});
