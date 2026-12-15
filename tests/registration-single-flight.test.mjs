// Single-flight conversation registration (bug: registry_handshake_delay).
//
// registerCurrentConversation used to bump a newest-attempt-wins counter on
// every call, so repeated handshake probes and the 1s route poll cancelled the
// in-flight run before h2w_register was ever sent. These tests slice the real
// registration, route-watch, and project-catalog code out of
// extension/content/wake.js and exercise the shipped implementation with
// controllable promises instead of re-implementations.
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
const chatgptAdapterSource = readFileSync(
  new URL("../extension/content/injector/chatgpt.js", import.meta.url),
  "utf8",
);

const KEY_A = "https://claude.ai/chat/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const KEY_B = "https://claude.ai/chat/bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
// The Project-scoped new-chat surface from #847: a `/g/g-p-…` route whose
// registration gate must publish a scope before any create may submit.
const PROJECT_KEY = "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978";

// The shipped ChatGPT adapter, so registration tests exercise the real identity
// extraction (#847) instead of a hand-written observation object.
function loadChatGptAdapter(fetchImpl) {
  let adapter = null;
  class BaseAdapter {
    elementVisible() { return true; }
  }
  vm.runInNewContext(chatgptAdapterSource, {
    BaseAdapter,
    registerH2WAdapter: (registered) => { adapter = registered; },
    document: { querySelector: () => null, querySelectorAll: () => [] },
    location: { origin: "https://chatgpt.com", pathname: "/g/g-p-6a89c078669481918c8eb70fdfd3d978/project" },
    AbortController,
    setTimeout,
    clearTimeout,
    fetch: fetchImpl,
  }, { filename: "chatgpt.js" });
  return adapter;
}

// The real adapter reads these two authenticated endpoints; the fixtures below
// are the payload shapes involved in #847. Returns an observation thunk so the
// registration harness drives the live adapter.
function identityObservation(payloads) {
  const adapter = loadChatGptAdapter(async (url) => ({
    ok: true,
    json: async () => payloads[url],
  }));
  return () => adapter.getAccountObservation();
}

function sliceSource(startMarker, endMarker, what) {
  const start = wakeSource.indexOf(startMarker);
  const end = wakeSource.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
  return wakeSource.slice(start, end);
}

const registrationSource = sliceSource(
  "  async function currentAdapterProjectIdentity(convKey)",
  "\n  function startConversationRouteWatch()",
  "conversation registration helpers",
);
const routeWatchSource = sliceSource(
  "  function startConversationRouteWatch()",
  "\n  function assistantSignature(",
  "conversation route watch",
);
const catalogSource = sliceSource(
  "  async function chatGptProjectCatalog(accountNativeIdentity)",
  "\n  function currentChatGptProjectFromCatalog(",
  "ChatGPT project catalog",
);

async function flush(turns = 12) {
  for (let i = 0; i < turns; i += 1) await Promise.resolve();
}

function registrationHarness(
  initialConvKey = KEY_A,
  {
    site = "claude",
    projectSequence = null,
    accountObservation = null,
    chatGptConversationId = null,
    fetchChatGptConversationSnapshot = null,
    fetchChatGptConversation = null,
  } = {},
) {
  const sends = [];
  let resolveAccount;
  let resolveCatalog;
  const accountBox = { promise: new Promise((resolve) => { resolveAccount = resolve; }) };
  const catalogBox = { promise: new Promise((resolve) => { resolveCatalog = resolve; }) };
  // Optional provider-shaped account observation. When present it is the only
  // identity source, exactly like ADAPTER.getAccountObservation() in wake.js.
  const observationBox = {
    value: accountObservation,
    get() { return typeof this.value === "function" ? this.value() : this.value; },
  };
  const api = new Function(
    "accountBox",
    "catalogBox",
    "sends",
    "observationBox",
    "customChatGptConversationId",
    "customFetchSnapshot",
    "customFetchConversation",
    `
    let currentConvKey = ${JSON.stringify(initialConvKey)};
    let currentUrl = currentConvKey;
    let registeredConvKey = null;
    let registeredBrowserSessionRef = null;
    let registeredBrowserGeneration = null;
    let registeredHerdrAppKeyword = null;
    let registeredConversationBound = false;
    let browserRegistrationAttempt = 0;
    const pending = sends;
    const ADAPTER = {
      name: ${JSON.stringify(site)},
      getConversationKey: () => currentConvKey,
      resolveProjectIdentity: async () => null,
      ${accountObservation ? "getAccountObservation: () => observationBox.get()," : ""}
    };
    const location = { get href() { return currentUrl; } };
    const runtimeAlive = () => true;
    const browserAccountNativeIdentity = () => accountBox.promise.then((value) => value);
    const chatGptProjectCatalog = () => catalogBox.promise.then((projects) => projects);
    const projectSequence = ${JSON.stringify(projectSequence)};
    let projectCalls = 0;
    const currentChatGptProjectFromCatalog = () => {
      if (!projectSequence) return null;
      const value = projectSequence[Math.min(projectCalls, projectSequence.length - 1)];
      projectCalls += 1;
      return value;
    };
    const sendBg = async (payload) => new Promise((resolve) => pending.push({ payload, resolve }));
    const ensureConversationHealth = async () => {};
    const chatGptConversationId = customChatGptConversationId || (() => null);
    const fetchChatGptConversationSnapshot = customFetchSnapshot || (async () => ({ ok: true, userMessageId: "u1" }));
    const fetchChatGptConversation = customFetchConversation || (async () => ({ ok: false }));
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
    return {
      register: registerCurrentConversation,
      setRoute(value) { currentConvKey = value; currentUrl = value; },
      status() { return lastBrowserRegistrationStatus; },
      identityShape() { return lastBrowserIdentityShape; },
      state() {
        return {
          convKey: registeredConvKey,
          sessionRef: registeredBrowserSessionRef,
          generation: registeredBrowserGeneration,
          bound: registeredConversationBound,
          attempt: browserRegistrationAttempt,
        };
      },
    };
    `,
  )(
    accountBox,
    catalogBox,
    sends,
    observationBox,
    chatGptConversationId,
    fetchChatGptConversationSnapshot,
    fetchChatGptConversation,
  );
  return {
    register: (reason, options) => api.register(reason, options),
    setRoute: (value) => api.setRoute(value),
    state: () => api.state(),
    status: () => api.status(),
    identityShape: () => api.identityShape(),
    sends,
    // Later observations can converge (or start failing) mid-registration.
    setAccountObservation(value) { observationBox.value = value; },
    // Resolve the stalled pre-registration work and make later runs flow.
    releaseAccount(identity = "opaque-account") {
      resolveAccount(identity);
      accountBox.promise = Promise.resolve(identity);
    },
    changeAccount(identity) { accountBox.promise = Promise.resolve(identity); },
    releaseCatalog() {
      resolveCatalog([]);
      catalogBox.promise = Promise.resolve([]);
    },
    releasePreWork() {
      this.releaseAccount();
      this.releaseCatalog();
    },
  };
}

function routeWatchHarness({ convKey = KEY_A, registeredConvKey = null, hidden = false } = {}) {
  const ticks = [];
  const registrationReasons = [];
  let currentRegistration = null;
  let currentConvKey = convKey;
  const registerCurrentConversation = (reason) => {
    registrationReasons.push(reason);
    currentRegistration = {};
    currentRegistration.promise = new Promise((resolve) => { currentRegistration.resolve = resolve; });
    return currentRegistration.promise;
  };
  const documentStub = { hidden, addEventListener: () => {} };
  const windowStub = { addEventListener: () => {} };
  const adapterStub = {
    name: "claude",
    getConversationKey: () => currentConvKey,
  };
  const api = new Function(
    "mountHiddenIdleInterval",
    "window",
    "document",
    "ADAPTER",
    "registerCurrentConversation",
    "registeredConversationBound",
    "registeredHerdrAppKeyword",
    "latestTurnForRole",
    "ensureQueuedInsertButton",
    "observeBrowserResultSettlement",
    "maybeRefreshBrowserPendingDispatchAssignment",
    "permObs",
    "permScheduler",
    "permissionTryClick",
    "initialRegisteredConvKey",
    `
    let registeredConvKey = initialRegisteredConvKey;
    ${routeWatchSource}
    return {
      start: startConversationRouteWatch,
      commitRegistration(key) { registeredConvKey = key; },
    };
    `,
  )(
    (fn) => { ticks.push(fn); return null; },
    windowStub,
    documentStub,
    adapterStub,
    registerCurrentConversation,
    false,
    null,
    () => null,
    () => {},
    async () => {},
    () => {},
    null,
    null,
    () => {},
    registeredConvKey,
  );
  return {
    start: api.start,
    commitRegistration: (key) => api.commitRegistration(key),
    tick() { for (const fn of ticks) fn(); },
    registrationReasons,
    settleRegistration() { currentRegistration.resolve({ ok: true }); },
    setConvKey(value) { currentConvKey = value; },
  };
}

function catalogHarness(fetchHandlers = []) {
  const fetches = [];
  const adapterStub = { name: "chatgpt" };
  const cache = { accountNativeIdentity: null, fetchedAt: 0, projects: [] };
  const handlers = [...fetchHandlers];
  const hangUntilAbort = (init) => new Promise((resolve, reject) => {
    init?.signal?.addEventListener("abort", () => reject(new Error("aborted")));
  });
  const fetchStub = (url, init) => {
    fetches.push({ url, init });
    return (handlers.shift() || hangUntilAbort)(init);
  };
  const catalog = new Function(
    "ADAPTER",
    "chatGptProjectCatalogCache",
    "readChatGptAccessToken",
    "fetch",
    `${catalogSource}
    return chatGptProjectCatalog;`,
  )(adapterStub, cache, async () => "token", fetchStub);
  return { catalog, fetches };
}

async function abortFirstFetch(harness) {
  await flush();
  const signal = harness.fetches[0].init?.signal;
  assert.ok(signal, "sidebar fetch must carry an abort signal");
  assert.ok(signal instanceof AbortSignal, "the abort signal must come from the shipped AbortSignal.timeout source");
  // AbortSignal.timeout uses an unref'd timer; drive the abort deterministically
  // instead of waiting for the real 3s timeout (test-design policy).
  signal.dispatchEvent(new Event("abort"));
}

test("user gets exactly one registration per conversation | Given slow pre-registration work and repeated handshake probes | When registration is requested four times for the same conversation | Then one h2w_register is sent and every caller shares the same result", async () => {
  const harness = registrationHarness(KEY_A);
  const callers = [
    harness.register("startup"),
    harness.register("identity-recovery"),
    harness.register("poll"),
    harness.register("identity-recovery"),
  ];
  harness.releasePreWork();
  await flush();
  assert.equal(harness.sends.length, 1, "shared callers must not stack registration attempts");
  assert.equal(harness.sends[0].payload.type, "h2w_register");
  assert.equal(harness.sends[0].payload.convKey, KEY_A);
  harness.sends[0].resolve({ browser_session_ref: "br_shared", browser_generation: 7, bound: true });
  const results = await Promise.all(callers);
  assert.ok(results.every((result) => result === results[0]), "all callers share one result");
  assert.equal(results[0]?.browser_session_ref, "br_shared");
  assert.deepEqual(harness.state(), {
    convKey: KEY_A,
    sessionRef: "br_shared",
    generation: 7,
    bound: true,
    attempt: 1,
  });
});

test("user cannot register a stale account | Given an account switch during project discovery | When registration is about to publish | Then no old-account identity is sent and the stale tab scope is cleared", async () => {
  const harness = registrationHarness(KEY_A);
  const registration = harness.register("startup");
  harness.releaseAccount("account-one");
  await flush();
  harness.changeAccount("account-two");
  harness.releaseCatalog();
  const result = await registration;
  assert.equal(result, null);
  assert.deepEqual(harness.sends.map((send) => send.payload.type), ["h2w_clear_scope"],
    "the old account must never reach h2w_register and the stale scope must be dropped");
  assert.equal(harness.status(), "account_changed", "the refusal reason stays a fixed enum");
});

test("user cannot register a switched project | Given the conversation's project changes during discovery | When registration is about to publish | Then no registration is sent and the stale tab scope is cleared", async () => {
  const harness = registrationHarness(KEY_A, {
    site: "chatgpt",
    projectSequence: [{ id: "g-p-expected", name: "Expected" }, { id: "g-p-other", name: "Other" }],
  });
  const registration = harness.register("startup");
  harness.releaseAccount("opaque-account");
  await flush();
  harness.releaseCatalog();
  const result = await registration;
  assert.equal(result, null);
  assert.deepEqual(harness.sends.map((send) => send.payload.type), ["h2w_clear_scope"],
    "a project change must refuse registration and drop the stale tab scope");
  assert.equal(harness.status(), "project_changed", "the refusal reason stays a fixed enum");
});

test("user creates a chat inside a ChatGPT Project | Given the Project route and a workspace-shadowed but matching account identity | When registration runs through the real adapter | Then exactly one h2w_register carries the user id and no sidebar catalog wait", async () => {
  const harness = registrationHarness(PROJECT_KEY, {
    site: "chatgpt",
    accountObservation: identityObservation({
      // Shape 1 from #847: the session's top-level id is the workspace id and
      // shadows the matching user id.
      "/backend-api/me": { id: "user-abc", account: { id: "ws-workspace" } },
      "/api/auth/session": {
        id: "ws-workspace",
        user: { id: "user-abc" },
        account: { id: "ws-workspace" },
      },
    }),
  });
  const registration = harness.register("identity-recovery");
  // The real adapter awaits two authenticated reads per observation and
  // registration observes twice (pre-publish fence), so allow the longer chain.
  await flush(60);

  assert.deepEqual(harness.sends.map((send) => send.payload.type), ["h2w_register"],
    "a Project route must publish its scope from the observed identity alone");
  assert.equal(harness.sends[0].payload.convKey, PROJECT_KEY);
  assert.equal(harness.sends[0].payload.accountNativeIdentity, "user-abc",
    "the user-namespace id reaches h2w_register, not the workspace id");
  assert.equal(harness.sends[0].payload.browserSessionReservationRef, null);
  assert.equal(harness.identityShape(), null,
    "the redacted shape is a refusal diagnostic; an accepted registration records none");

  harness.sends[0].resolve({
    browser_session_ref: "br_project",
    browser_account_ref: "br_account_project",
    browser_generation: 7,
    bound: false,
  });
  const result = await registration;
  assert.equal(result?.browser_session_ref, "br_project");
  assert.equal(harness.status(), "registry_observed");
});

test("user refuses an unprovable Project identity namespace | Given a session that names only its workspace and a /me that exposes no account id | When registration runs through the real adapter | Then nothing is registered and the refusal reports id_namespace_unconfirmed with the shape", async () => {
  const harness = registrationHarness(PROJECT_KEY, {
    site: "chatgpt",
    accountObservation: identityObservation({
      // Shape 2 from #847 without an account-id agreement: the endpoints share
      // no namespace, so /me's user id must never be published on its own.
      "/backend-api/me": { id: "old-user" },
      "/api/auth/session": { account: { id: "new-workspace" } },
    }),
  });
  const registration = harness.register("identity-recovery");
  await flush();

  assert.equal(await registration, null);
  assert.deepEqual(harness.sends.map((send) => send.payload.type), ["h2w_clear_scope"],
    "an unprovable namespace must clear the tab scope instead of publishing an identity");
  assert.equal(harness.status(), "id_namespace_unconfirmed");
  assert.deepEqual(
    { ...harness.identityShape() },
    {
      me_user_id: "me_user_id_present",
      session_user_id: "session_user_id_absent",
      session_top_id: "session_top_id_absent",
      id_comparison: "single_user_id_present",
      me_account_id: "me_account_id_absent",
    },
    "the shape codes tell the operator which body refused registration",
  );
});

test("user still refuses a genuine Project identity mismatch | Given the Project route and two different session user ids | When registration runs through the real adapter | Then nothing is registered, the scope is cleared and the shape names the mismatch", async () => {
  const harness = registrationHarness(PROJECT_KEY, {
    site: "chatgpt",
    accountObservation: identityObservation({
      "/backend-api/me": { id: "user-abc" },
      "/api/auth/session": {
        id: "ws-workspace",
        user: { id: "user-other" },
        account: { id: "ws-workspace" },
      },
    }),
  });
  const registration = harness.register("identity-recovery");
  await flush();

  assert.equal(await registration, null);
  assert.deepEqual(harness.sends.map((send) => send.payload.type), ["h2w_clear_scope"],
    "a real identity mismatch must never publish a scope, so no create can submit");
  assert.equal(harness.status(), "id_conflict_unverified_email",
    "the refusal keeps a precise conflict reason instead of a handshake-delay guess");
  assert.equal(harness.identityShape().id_comparison, "user_ids_differ");
  assert.equal(harness.identityShape().session_top_id, "session_top_id_equals_account");
});

test("user clears a scope it cannot re-verify | Given a ChatGPT tab without an authenticated identity | When registration runs | Then nothing is published and the tab scope is cleared", async () => {
  const harness = registrationHarness(KEY_A, { site: "chatgpt" });
  const registration = harness.register("startup");
  harness.releaseAccount(null);
  await flush();
  const result = await registration;
  assert.equal(result, null);
  assert.deepEqual(harness.sends.map((send) => send.payload.type), ["h2w_clear_scope"],
    "an unauthenticated ChatGPT tab must not keep its scope");
  assert.equal(harness.status(), "identity_unavailable");
});

test("user refreshes registration observation without cancelling the in-flight run | Given one slow in-flight registration | When an identity-recovery handshake requests refreshObservation | Then the in-flight run still lands and a fresh registration follows it", async () => {
  const harness = registrationHarness(KEY_A);
  const first = harness.register("startup");
  const refresh = harness.register("identity-recovery", { refreshObservation: true });
  harness.releasePreWork();
  await flush();
  assert.equal(harness.sends.length, 1);
  harness.sends[0].resolve({ browser_session_ref: "br_first", browser_generation: 3, bound: true });
  const firstResult = await first;
  assert.equal(firstResult?.browser_session_ref, "br_first", "the in-flight run must not be cancelled");
  assert.equal(harness.state().sessionRef, "br_first");
  await flush();
  assert.equal(harness.sends.length, 2, "refreshObservation must chain one fresh registration");
  assert.equal(harness.sends[1].payload.convKey, KEY_A);
  harness.sends[1].resolve({ browser_session_ref: "br_second", browser_generation: 4, bound: true });
  const refreshResult = await refresh;
  assert.equal(refreshResult?.browser_session_ref, "br_second");
  assert.equal(harness.state().sessionRef, "br_second");
  assert.equal(harness.state().attempt, 2);
});

test("user skips the chained refresh when the route moved on | Given a refreshObservation chained behind conversation A's in-flight registration | When the route changes to B before A settles | Then no redundant registration runs for the new route", async () => {
  const harness = registrationHarness(KEY_A);
  const first = harness.register("startup");
  const refresh = harness.register("identity-recovery", { refreshObservation: true });
  harness.releasePreWork();
  await flush();
  assert.equal(harness.sends.length, 1);
  harness.setRoute(KEY_B);
  harness.sends[0].resolve({ browser_session_ref: "br_a", browser_generation: 1, bound: true });
  await first;
  const refreshResult = await refresh;
  assert.equal(refreshResult, null, "the chained refresh must be skipped for a changed route");
  assert.equal(harness.sends.length, 1, "no redundant registration may start for the new route");
});

test("user supersedes an in-flight registration on route change | Given registration in flight for conversation A | When the route changes to B and registration restarts | Then B registers and A's late response is discarded", async () => {
  const harness = registrationHarness(KEY_A);
  const oldRun = harness.register("startup");
  harness.releasePreWork();
  await flush();
  assert.equal(harness.sends.length, 1);
  harness.setRoute(KEY_B);
  const bRun = harness.register("poll");
  await flush();
  assert.equal(harness.sends.length, 2);
  assert.equal(harness.sends[0].payload.convKey, KEY_A);
  assert.equal(harness.sends[1].payload.convKey, KEY_B);
  harness.sends[1].resolve({ browser_session_ref: "br_b", browser_generation: 5, bound: true });
  await bRun;
  assert.equal(harness.state().convKey, KEY_B);
  assert.equal(harness.state().sessionRef, "br_b");
  harness.sends[0].resolve({ browser_session_ref: "br_a_late", browser_generation: 4, bound: true });
  const oldResult = await oldRun;
  assert.equal(oldResult, null, "a superseded run must not apply its late response");
  assert.equal(harness.state().sessionRef, "br_b");
  assert.equal(harness.state().generation, 5);
});

test("user never advertises the previous conversation identity while a new route registers | Given conversation A registered | When the route changes to B and B's registration is in flight | Then the advertised refs are cleared before B lands", async () => {
  const harness = registrationHarness(KEY_A);
  const aRun = harness.register("startup");
  harness.releasePreWork();
  await flush();
  harness.sends[0].resolve({ browser_session_ref: "br_a", browser_generation: 2, bound: true });
  await aRun;
  assert.equal(harness.state().sessionRef, "br_a");
  harness.setRoute(KEY_B);
  const bRun = harness.register("poll");
  assert.equal(harness.state().sessionRef, null, "route change must clear the previous identity immediately");
  assert.equal(harness.state().generation, null);
  await flush();
  harness.sends[1].resolve({ browser_session_ref: "br_b", browser_generation: 6, bound: true });
  await bRun;
  assert.equal(harness.state().convKey, KEY_B);
  assert.equal(harness.state().sessionRef, "br_b");
});

test("user keeps the visible route poll from stacking registrations | Given the visible-tab 1s poll with a registration in flight | When the poll fires again for the same conversation | Then no second attempt starts until the first settles", async () => {
  const harness = routeWatchHarness({ convKey: KEY_A, registeredConvKey: null, hidden: false });
  harness.start();
  harness.tick();
  harness.tick();
  harness.tick();
  assert.equal(harness.registrationReasons.length, 1, "poll must not stack attempts for the same conversation");
  harness.settleRegistration();
  await flush();
  harness.tick();
  assert.equal(harness.registrationReasons.length, 2, "poll may register again after the previous run settles");
  // Once the settled registration commits its identity, registeredConvKey is
  // a live cell: the poll must now stay quiet for the registered conversation.
  harness.commitRegistration(KEY_A);
  harness.tick();
  harness.tick();
  assert.equal(harness.registrationReasons.length, 2, "poll must stay quiet once the conversation is registered");
  // A different conversation key may still register while the old one is in flight.
  harness.setConvKey(KEY_B);
  harness.tick();
  assert.equal(harness.registrationReasons.length, 3);
  assert.equal(harness.registrationReasons[2], "poll");
});

test("user cannot hang registration on a stuck sidebar catalog fetch | Given the ChatGPT project-catalog fetch never responds | When the abort signal fires | Then the catalog read fails fast and returns no projects", async () => {
  const harness = catalogHarness();
  const result = harness.catalog("opaque-account");
  await abortFirstFetch(harness);
  assert.deepEqual(await result, []);
  assert.ok(harness.fetches.length >= 1, "sidebar fetch must be attempted");
  assert.match(wakeSource, /signal:\s*AbortSignal\.timeout\(3000\)/, "the shipped source must arm the 3s abort timeout");
});

test("user does not cache an aborted catalog read | Given a fresh cache and a sidebar fetch that aborts | When the catalog is read again after the fetch recovers | Then the catalog refetches instead of serving the poisoned empty cache", async () => {
  const okPage = {
    ok: true,
    json: async () => ({
      items: [{ gizmo: { gizmo: { id: "g-p-herdr", display: { name: "herdr" } } } }],
      cursor: null,
    }),
  };
  const harness = catalogHarness([null, () => Promise.resolve(okPage)]);
  // First read: the fetch hangs, then the abort signal fires (as the 3s
  // AbortSignal.timeout would in production).
  const first = harness.catalog("opaque-account");
  await abortFirstFetch(harness);
  assert.deepEqual(await first, []);
  // The aborted read must not have refreshed the 5-minute cache with []:
  // the retry fetches again and returns the real projects.
  const second = await harness.catalog("opaque-account");
  assert.equal(harness.fetches.length, 2, "an aborted read must not be cached as fresh");
  assert.deepEqual(second, [{ id: "g-p-herdr", name: "herdr" }]);
  // A completed read is cached normally: the next read does not refetch.
  const third = await harness.catalog("opaque-account");
  assert.equal(harness.fetches.length, 2, "a completed read must be cached");
  assert.deepEqual(third, [{ id: "g-p-herdr", name: "herdr" }]);
});

test("user ships a version-consistent extension bundle | Given the manifest and script version constants | When the extension is assembled | Then all version markers agree", () => {
  const manifest = JSON.parse(readFileSync(new URL("../extension/manifest.json", import.meta.url), "utf8"));
  const background = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
  assert.match(background, /const H2W_SCRIPT_VERSION = "([0-9]+\.[0-9]+\.[0-9]+)"/);
  const backgroundVersion = background.match(/const H2W_SCRIPT_VERSION = "([0-9]+\.[0-9]+\.[0-9]+)"/)[1];
  const contentVersion = wakeSource.match(/const H2W_CONTENT_VERSION = "([0-9]+\.[0-9]+\.[0-9]+)"/)[1];
  assert.equal(backgroundVersion, manifest.version);
  assert.equal(contentVersion, manifest.version);
});

function bfcacheRegistrationHarness(initialConvKey = KEY_A, { site = "claude" } = {}) {
  const sends = [];
  const runtimeMessages = [];
  const windowListeners = new Map();
  const ticks = [];
  let observationValue = { nativeIdentity: "acct-A", email: null };
  const api = new Function(
    "sends",
    "runtimeMessages",
    "windowListeners",
    "ticks",
    "getObservation",
    `
    let currentConvKey = ${JSON.stringify(initialConvKey)};
    let currentUrl = currentConvKey;
    let registeredConvKey = null;
    let registeredBrowserSessionRef = null;
    let registeredBrowserGeneration = null;
    let registeredHerdrAppKeyword = null;
    let registeredConversationBound = false;
    let browserRegistrationAttempt = 0;
    const H2W_CONTENT_VERSION = "0.1.258";
    const pending = sends;
    const ADAPTER = {
      name: ${JSON.stringify(site)},
      getConversationKey: () => currentConvKey,
      resolveProjectIdentity: async () => null,
      getAccountObservation: () => getObservation(),
    };
    const location = { get href() { return currentUrl; } };
    const runtimeAlive = () => true;
    const browserAccountNativeIdentity = async () => null;
    const chatGptProjectCatalog = async () => [];
    const currentChatGptProjectFromCatalog = () => null;
    const sendBg = async (payload) => new Promise((resolve) => pending.push({ payload, resolve }));
    const ensureConversationHealth = async () => {};
    const chatGptConversationId = () => null;
    const refreshQueuedInsertStatus = () => {};
    const backfillCurrentChatGptContinuity = () => {};
    const restoreBrowserResultAssignment = () => {};
    const armBrowserPendingDispatchRefresh = () => {};
    const clearBrowserPendingDispatchRefresh = () => {};
    const acceptedDispatchAssignments = new Map();
    const observeBrowserResultSettlement = async () => {};
    const maybeRefreshBrowserPendingDispatchAssignment = () => {};
    let browserResultProbeState = null;
    let conversationHealth = null;
    let contextPressureRecord = null;
    const CONTEXT_PRESSURE = false;
    const loadContextPressure = async () => null;
    const updateContextPressure = async () => null;
    const paintPageHud = () => {};
    let queuedInsertCount = 0;
    const removeQueuedInsertButton = () => {};
    const ensureQueuedInsertButton = () => {};
    const latestTurnForRole = () => null;
    const usesOperationalHud = () => false;
    const refreshPageHud = () => {};
    const permObs = null;
    const permScheduler = null;
    const permissionTryClick = () => {};
    const mountHiddenIdleInterval = (fn) => { ticks.push(fn); return null; };
    const document = { hidden: false, addEventListener: () => {} };
    const window = {
      addEventListener: (name, fn) => {
        if (!windowListeners.has(name)) windowListeners.set(name, []);
        windowListeners.get(name).push(fn);
      },
    };
    const chrome = {
      runtime: {
        sendMessage: (payload) => { runtimeMessages.push(payload); },
      },
    };
    ${registrationSource}
    ${routeWatchSource}
    return {
      register: registerCurrentConversation,
      startWatch: startConversationRouteWatch,
      setRoute(value) { currentConvKey = value; currentUrl = value; },
      status() { return lastBrowserRegistrationStatus; },
      state() {
        return {
          convKey: registeredConvKey,
          sessionRef: registeredBrowserSessionRef,
          generation: registeredBrowserGeneration,
          bound: registeredConversationBound,
          attempt: browserRegistrationAttempt,
        };
      },
    };
    `,
  )(
    sends,
    runtimeMessages,
    windowListeners,
    ticks,
    () => (typeof observationValue === "function" ? observationValue() : observationValue),
  );
  return {
    ...api,
    sends,
    runtimeMessages,
    ticks,
    setObservation(value) { observationValue = value; },
    emitWindow(name, event = {}) {
      for (const fn of windowListeners.get(name) || []) fn(event);
    },
  };
}

test(
  "user clears previous account session immediately when switching accounts before second identity read settles | Given account A is registered on a route | When refresh runs after switching to account B and the second identity read stays pending | Then A's local session is cleared immediately instead of returning A",
  { timeout: 10_000 },
  async () => {
    let readCount = 0;
    let releaseSecondRead;
    const harness = registrationHarness(KEY_A, {
      site: "claude",
      accountObservation: () => ({ nativeIdentity: "acct-A", email: null }),
    });
    harness.releaseCatalog();
    const first = harness.register("startup");
    await flush(20);
    assert.equal(harness.sends.length, 1);
    harness.sends[0].resolve({
      browser_session_ref: "br_acct_A",
      browser_account_ref: "bra_acct_A",
      browser_generation: 1,
      bound: true,
    });
    await first;
    assert.equal(harness.state().sessionRef, "br_acct_A");

    // Switch to account B: first observation returns B, second stays pending.
    harness.setAccountObservation(() => {
      readCount += 1;
      if (readCount === 1) return Promise.resolve({ nativeIdentity: "acct-B", email: null });
      return new Promise((resolve) => { releaseSecondRead = resolve; });
    });
    const refresh = harness.register("identity-recovery", { refreshObservation: true });
    await flush(20);

    // While the second read is still pending, A's sessionRef/generation MUST already be cleared!
    assert.equal(harness.state().sessionRef, null, "old account A sessionRef must be cleared as soon as B is observed");
    assert.equal(harness.state().generation, null, "old account A generation must be cleared immediately");
    assert.equal(harness.sends.some((s) => s.payload.type === "h2w_clear_scope"), true,
      "prior account A scope must be cleared in background when B is observed");

    releaseSecondRead({ nativeIdentity: "acct-B", email: null });
    await flush(20);
    const registerB = harness.sends.find((s) => s.payload.type === "h2w_register" && s.payload.accountNativeIdentity === "acct-B");
    assert.ok(registerB, "B must proceed to h2w_register");
    registerB.resolve({
      browser_session_ref: "br_acct_B",
      browser_account_ref: "bra_acct_B",
      browser_generation: 2,
      bound: false,
    });
    const res = await refresh;
    assert.equal(res?.browser_session_ref, "br_acct_B");
    assert.equal(harness.state().sessionRef, "br_acct_B");
  },
);

test(
  "user recovers cleanly from B->A->B route switch while A is in flight | Given route B registered and a switch to route A whose registration is still pending | When the user switches back to B and A resolves late | Then route B re-registers immediately and A's late reply leaves B intact",
  { timeout: 10_000 },
  async () => {
    const harness = registrationHarness(KEY_B, {
      site: "claude",
      accountObservation: () => ({ nativeIdentity: "acct-1", email: null }),
    });
    harness.releaseCatalog();
    const initB = harness.register("startup");
    await flush(20);
    harness.sends[0].resolve({
      browser_session_ref: "br_B_1",
      browser_account_ref: "bra_acct_1",
      browser_generation: 1,
      bound: false,
    });
    await initB;
    assert.equal(harness.state().convKey, KEY_B);

    // Switch to A; A's h2w_register stays in flight.
    harness.setRoute(KEY_A);
    const regA = harness.register("poll");
    await flush(20);
    assert.equal(harness.sends.length, 2);
    assert.equal(harness.sends[1].payload.convKey, KEY_A);
    assert.equal(harness.state().convKey, null, "leaving B for A must clear registeredConvKey so B->A->B re-registers");

    // Switch back to B before A resolves.
    harness.setRoute(KEY_B);
    const regB2 = harness.register("poll");
    await flush(20);
    assert.equal(harness.sends.length, 3, "switching back to B must start a new registration for B");
    assert.equal(harness.sends[2].payload.convKey, KEY_B);
    harness.sends[2].resolve({
      browser_session_ref: "br_B_2",
      browser_account_ref: "bra_acct_1",
      browser_generation: 2,
      bound: false,
    });
    await regB2;
    assert.equal(harness.state().convKey, KEY_B);
    assert.equal(harness.state().sessionRef, "br_B_2");
    assert.equal(harness.status(), "registry_observed");

    // Late A reply arrives last: must be discarded without overwriting status or state.
    harness.sends[1].resolve(null);
    const lateAResult = await regA;
    assert.equal(lateAResult, null);
    assert.equal(harness.state().convKey, KEY_B);
    assert.equal(harness.state().sessionRef, "br_B_2");
    assert.equal(harness.status(), "registry_observed", "late null reply from A must not overwrite B's registry_observed status");
  },
);

test(
  "user drops out-of-order A->B->A late replies on same URL | Given attempt 1 for A and attempt 2 for B on the same URL while attempt 3 for A completes first | When attempts 1 and 2 resolve later | Then attempt 3 stays authoritative",
  { timeout: 10_000 },
  async () => {
    let currentAcct = "acct-A";
    const harness = registrationHarness(KEY_A, {
      site: "claude",
      accountObservation: () => ({ nativeIdentity: currentAcct, email: null }),
    });
    harness.releaseCatalog();

    const p1 = harness.register("startup");
    await flush(20);
    currentAcct = "acct-B";
    const p2 = harness.register("identity-recovery", { refreshObservation: true });
    // Force a new attempt by bumping via route or direct second account switch after A resolves/supersedes:
    // Simulate B starting directly on route change and back, or A->B->A with route/refresh.
    // Here switch route briefly or start attempt 2 via setRoute to exercise true concurrent attempts:
    harness.setRoute(KEY_B);
    const p2b = harness.register("poll");
    await flush(20);
    currentAcct = "acct-A";
    harness.setRoute(KEY_A);
    const p3 = harness.register("poll");
    await flush(20);

    const send3 = harness.sends.find((s) => s.payload.type === "h2w_register" && s.payload.registrationAttempt === 3);
    assert.ok(send3, "attempt 3 must carry registrationAttempt=3");
    send3.resolve({
      browser_session_ref: "br_A_3",
      browser_account_ref: "bra_acct_A",
      browser_generation: 3,
      bound: true,
    });
    await p3;
    assert.equal(harness.state().sessionRef, "br_A_3");
    assert.equal(harness.state().generation, 3);

    // Resolve earlier sends (attempt 1 and attempt 2) out of order.
    for (const s of harness.sends) {
      if (s !== send3) {
        s.resolve({
          browser_session_ref: "br_stale",
          browser_account_ref: "bra_stale",
          browser_generation: 99,
          bound: false,
        });
      }
    }
    await Promise.all([p1, p2, p2b]);
    assert.equal(harness.state().sessionRef, "br_A_3");
    assert.equal(harness.state().generation, 3);
    assert.equal(harness.state().bound, true);
  },
);

test(
  "user bumps document generation on BFCache pageshow and clears on pagehide | Given a registered page that goes into BFCache via pagehide | When pageshow fires with persisted true | Then documentGeneration increments, h2w_hello carries restoredFromBfcache, and re-registration succeeds",
  { timeout: 10_000 },
  async () => {
    const h = bfcacheRegistrationHarness(KEY_A, { site: "claude" });
    h.startWatch();
    const p1 = h.register("startup");
    await flush(20);
    assert.equal(h.sends[0].payload.documentGeneration, 1);
    const initialInstanceId = h.sends[0].payload.registrationInstanceId;
    assert.ok(typeof initialInstanceId === "string" && initialInstanceId.length > 0,
      "h2w_register must carry a registrationInstanceId");
    h.sends[0].resolve({
      browser_session_ref: "br_doc_1",
      browser_account_ref: "bra_acct_A",
      browser_generation: 1,
      bound: false,
    });
    await p1;
    assert.equal(h.state().sessionRef, "br_doc_1");

    // Simulate pagehide -> local registration cleared and h2w_clear_scope sent.
    h.emitWindow("pagehide");
    assert.equal(h.state().sessionRef, null, "pagehide must clear cached sessionRef");
    assert.equal(h.sends.some((s) => s.payload.type === "h2w_clear_scope"), true,
      "pagehide must notify background to clear tab scope");

    // Simulate BFCache restore via pageshow(persisted: true).
    h.emitWindow("pageshow", { persisted: true });
    await flush(20);
    const bfHello = h.runtimeMessages.find((m) => m.type === "h2w_hello" && m.restoredFromBfcache === true);
    assert.ok(bfHello, "pageshow(persisted:true) must send h2w_hello with restoredFromBfcache:true");
    assert.equal(bfHello.documentGeneration, 2);
    assert.equal(bfHello.registrationInstanceId, initialInstanceId);
    const bfRegister = h.sends.find((s) => s.payload.type === "h2w_register" && s.payload.documentGeneration === 2);
    assert.ok(bfRegister, "pageshow(persisted:true) must re-register with bumped documentGeneration=2");
    bfRegister.resolve({
      browser_session_ref: "br_doc_2",
      browser_account_ref: "bra_acct_A",
      browser_generation: 2,
      bound: false,
    });
    await flush(20);
    assert.equal(h.state().sessionRef, "br_doc_2");
  },
);

test(
  "user clears previous account scope on same-document route and account switch | Given account A is registered on route A | When the route changes to B and account switches to B while the second identity read stays pending | Then h2w_clear_scope is sent immediately for account A's prior attempt",
  { timeout: 10_000 },
  async () => {
    let readCount = 0;
    let releaseSecondRead;
    const harness = registrationHarness(KEY_A, {
      site: "claude",
      accountObservation: () => ({ nativeIdentity: "acct-A", email: null }),
    });
    harness.releaseCatalog();
    const first = harness.register("startup");
    await flush(20);
    assert.equal(harness.sends.length, 1);
    harness.sends[0].resolve({
      browser_session_ref: "br_acct_A",
      browser_account_ref: "bra_acct_A",
      browser_generation: 1,
      bound: true,
    });
    await first;
    assert.equal(harness.state().sessionRef, "br_acct_A");

    // Switch BOTH route and account in the same document: second read for B hangs.
    harness.setRoute(KEY_B);
    harness.setAccountObservation(() => {
      readCount += 1;
      if (readCount === 1) return Promise.resolve({ nativeIdentity: "acct-B", email: null });
      return new Promise((resolve) => { releaseSecondRead = resolve; });
    });
    const switchRun = harness.register("poll");
    await flush(20);

    const clearSend = harness.sends.find((s) => s.payload.type === "h2w_clear_scope");
    assert.ok(clearSend, "route+account switch must immediately send h2w_clear_scope for A");
    assert.equal(clearSend.payload.registrationAttempt, 1, "clear must carry A's prior attempt");

    releaseSecondRead({ nativeIdentity: "acct-B", email: null });
    await flush(20);
    const regB = harness.sends.find((s) => s.payload.type === "h2w_register" && s.payload.convKey === KEY_B);
    assert.ok(regB, "B must proceed to h2w_register");
    regB.resolve({
      browser_session_ref: "br_acct_B",
      browser_account_ref: "bra_acct_B",
      browser_generation: 2,
      bound: false,
    });
    await switchRun;
    assert.equal(harness.state().sessionRef, "br_acct_B");
  },
);

test(
  "user prevents a late ChatGPT provider readback failure from clearing a newer conversation | Given attempt 1 for old route is blocked in provider readback while attempt 2 registers the current route | When attempt 1's readback fails | Then attempt 1 is ignored without sending h2w_clear_scope or overwriting current status",
  { timeout: 10_000 },
  async () => {
    const CONV_OLD = "https://chatgpt.com/c/11111111-1111-4111-8111-111111111111";
    const CONV_CUR = "https://chatgpt.com/c/22222222-2222-4222-8222-222222222222";
    let releaseOldSnapshot;
    let snapshotCall = 0;
    const harness = registrationHarness(CONV_OLD, {
      site: "chatgpt",
      accountObservation: () => ({ nativeIdentity: "acct-A", email: null }),
      chatGptConversationId: () => (snapshotCall === 0 ? "11111111-1111-4111-8111-111111111111" : "22222222-2222-4222-8222-222222222222"),
      fetchChatGptConversationSnapshot: () => {
        snapshotCall += 1;
        if (snapshotCall === 1) {
          return new Promise((resolve) => { releaseOldSnapshot = resolve; });
        }
        return Promise.resolve({ ok: true, userMessageId: "user-msg-cur" });
      },
      fetchChatGptConversation: async () => ({ ok: false }),
    });
    harness.releaseCatalog();

    const oldRun = harness.register("startup");
    await flush(30);
    assert.ok(releaseOldSnapshot, "attempt 1 must pause in fetchChatGptConversationSnapshot");

    // User switches to CONV_CUR and attempt 2 succeeds.
    harness.setRoute(CONV_CUR);
    const curRun = harness.register("poll");
    await flush(30);
    const curSend = harness.sends.find((s) => s.payload.type === "h2w_register" && s.payload.convKey === CONV_CUR);
    assert.ok(curSend, "attempt 2 must send h2w_register for CONV_CUR");
    assert.equal(curSend.payload.registrationAttempt, 2);
    curSend.resolve({
      browser_session_ref: "br_cur",
      browser_account_ref: "bra_acct_A",
      browser_generation: 2,
      bound: true,
    });
    await curRun;
    assert.equal(harness.state().convKey, CONV_CUR);
    assert.equal(harness.state().sessionRef, "br_cur");
    assert.equal(harness.status(), "registry_observed");

    // Now attempt 1's late readback fails.
    releaseOldSnapshot({ ok: false });
    await oldRun;
    assert.equal(
      harness.sends.some((s) => s.payload.type === "h2w_clear_scope"),
      false,
      "late attempt 1 readback failure must not send h2w_clear_scope for newer attempt 2",
    );
    assert.equal(harness.status(), "registry_observed", "late failure must not overwrite current registrationStatus");
    assert.equal(harness.state().convKey, CONV_CUR);
    assert.equal(harness.state().sessionRef, "br_cur");
  },
);

test(
  "user installs BFCache pageshow and pagehide listeners before slow startup registration awaits | Given wake.js startup IIFE | When startup pauses on refreshAutomationState before registerCurrentConversation completes | Then pageshow and pagehide listeners are already active and handle early BFCache transitions",
  { timeout: 10_000 },
  async () => {
    const startupStart = wakeSource.indexOf("  (async () => {\n    if (!runtimeAlive()) return;");
    const startupEnd = wakeSource.indexOf("\n  })();", startupStart);
    assert.ok(startupStart >= 0 && startupEnd > startupStart, "startup IIFE must remain extractable");
    const startupBlock = wakeSource.slice(startupStart, startupEnd + 7);
    const windowListeners = new Map();
    const sends = [];
    const runtimeMessages = [];
    let releaseAutomation;
    new Function(
      "windowListeners",
      "sends",
      "runtimeMessages",
      "setReleaseAutomation",
      `
      let registeredConvKey = "https://claude.ai/chat/early";
      let registeredBrowserSessionRef = "br_early";
      let registeredBrowserGeneration = 1;
      let registeredHerdrAppKeyword = null;
      let registeredConversationBound = false;
      let browserRegistrationAttempt = 0;
      const H2W_CONTENT_VERSION = "0.1.259";
      const ADAPTER = { name: "claude", getConversationKey: () => "https://claude.ai/chat/early", resolveProjectIdentity: async () => null };
      const location = { href: "https://claude.ai/chat/early" };
      const runtimeAlive = () => true;
      const browserAccountNativeIdentity = async () => "acct-early";
      const chatGptProjectCatalog = async () => [];
      const currentChatGptProjectFromCatalog = () => null;
      const sendBg = async (payload) => new Promise((resolve) => sends.push({ payload, resolve }));
      const ensureConversationHealth = async () => {};
      const chatGptConversationId = () => null;
      const refreshQueuedInsertStatus = () => {};
      const backfillCurrentChatGptContinuity = () => {};
      const restoreBrowserResultAssignment = () => {};
      const armBrowserPendingDispatchRefresh = () => {};
      const clearBrowserPendingDispatchRefresh = () => {};
      const acceptedDispatchAssignments = new Map();
      const observeBrowserResultSettlement = async () => {};
      const maybeRefreshBrowserPendingDispatchAssignment = () => {};
      let browserResultProbeState = null;
      let conversationHealth = null;
      let contextPressureRecord = null;
      const CONTEXT_PRESSURE = false;
      const loadContextPressure = async () => null;
      const updateContextPressure = async () => null;
      const paintPageHud = () => {};
      let queuedInsertCount = 0;
      const removeQueuedInsertButton = () => {};
      const ensureQueuedInsertButton = () => {};
      const latestTurnForRole = () => null;
      const usesOperationalHud = () => false;
      const refreshPageHud = () => {};
      const permObs = null;
      const permScheduler = null;
      const permissionTryClick = () => {};
      const mountHiddenIdleInterval = () => null;
      const document = { hidden: false, addEventListener: () => {} };
      const window = {
        addEventListener: (name, fn) => {
          if (!windowListeners.has(name)) windowListeners.set(name, []);
          windowListeners.get(name).push(fn);
        },
      };
      const chrome = { runtime: { sendMessage: (payload) => { runtimeMessages.push(payload); } } };
      const refreshAutomationState = () => new Promise((resolve) => { setReleaseAutomation(resolve); });
      const reconcileConversationHealthAfterLoad = async () => {};
      const syncAutomationPermissionWatch = () => {};
      const startIdleNudgeWatch = () => {};
      const startConversationHealthWatch = () => {};
      const startPageHud = () => {};
      const isTurnInProgress = () => false;
      const readPendingSelfArchives = () => [];
      ${registrationSource}
      ${routeWatchSource}
      ${startupBlock}
      `,
    )(windowListeners, sends, runtimeMessages, (fn) => { releaseAutomation = fn; });

    await flush(5);
    assert.ok(releaseAutomation, "startup must be paused on refreshAutomationState");
    assert.ok((windowListeners.get("pageshow") || []).length >= 1,
      "pageshow listener must be mounted before slow startup awaits");
    assert.ok((windowListeners.get("pagehide") || []).length >= 1,
      "pagehide listener must be mounted before slow startup awaits");
    for (const fn of windowListeners.get("pageshow") || []) fn({ persisted: true });
    assert.equal(
      runtimeMessages.some((m) => m.type === "h2w_hello" && m.restoredFromBfcache === true && m.documentGeneration === 2),
      true,
      "early pageshow(persisted) during slow startup must bump documentGeneration and send h2w_hello",
    );
    releaseAutomation();
    await flush(10);
  },
);

test(
  "user blocks cross-account snapshot turn reads and turn-ended emissions in wake.js | Given wake.js registered to account A on conv A | When live account switches to account B or expectedSessionRef mismatches during h2w_snapshot_turn or reportTurnEnded | Then h2w_snapshot_turn fails closed with empty content without settling and reportTurnEnded emits zero h2w_turn_ended",
  { timeout: 10_000 },
  async () => {
    const snapshotStart = wakeSource.indexOf('      if (msg?.type === "h2w_snapshot_turn") {');
    const snapshotEnd = wakeSource.indexOf('      if (msg?.type === "h2w_handoff_prompt") {', snapshotStart);
    assert.ok(snapshotStart >= 0 && snapshotEnd > snapshotStart, "h2w_snapshot_turn must remain extractable");
    const snapshotBlock = wakeSource.slice(snapshotStart, snapshotEnd);

    const settlementSource = sliceSource(
      "  function settlementRequiresAccountIdentity()",
      "\n  // Recover only an existing proven assignment",
      "settlement verification",
    );

    const reportTurnEndedStart = wakeSource.indexOf("    const reportTurnEnded = (");
    const reportTurnEndedEnd = wakeSource.indexOf("\n    const serverSnapshotMatchesPendingTurn =", reportTurnEndedStart);
    assert.ok(reportTurnEndedStart >= 0 && reportTurnEndedEnd > reportTurnEndedStart, "reportTurnEnded must remain extractable");
    const reportTurnEndedBlock = wakeSource.slice(reportTurnEndedStart, reportTurnEndedEnd);

    const buildWakeHarness = (initialLiveAccount = "acct-A") => {
      let liveAccount = initialLiveAccount;
      const sent = [];
      const settlements = [];
      const resets = [];
      const api = new Function(
        "getLiveAccount",
        "sent",
        "settlements",
        "resets",
        `
        let registeredConvKey = "https://chatgpt.com/c/conv-wake-acc7";
        let registeredBrowserSessionRef = "br_sess_A";
        let registeredBrowserGeneration = 7;
        let registeredAccountNativeIdentity = "acct-A";
        let startedAt = 1000;
        let lastReportedTurnKey = "";
        let lastReportedEnd = 0;
        let hudPending = false;
        const CONTEXT_PRESSURE = false;
        const ADAPTER = {
          name: "chatgpt",
          getConversationKey: () => "https://chatgpt.com/c/conv-wake-acc7",
          getAccountObservation: async () => ({ nativeIdentity: getLiveAccount() }),
          getAccountNativeIdentity: async () => getLiveAccount(),
        };
        const resetRegistrationOnAccountSwitch = (next) => {
          resets.push(next);
          registeredBrowserSessionRef = null;
          registeredBrowserGeneration = null;
          registeredAccountNativeIdentity = null;
          registeredConvKey = null;
        };
        const isExperimentalSiteActive = () => true;
        const lastMessageByRole = (role) => (role === "assistant" ? "secret assistant text" : "secret user text");
        const isComposerGenerating = () => false;
        const isTurnInProgress = () => false;
        const fetchChatGptConversationSnapshot = async () => ({
          ok: true,
          currentNodeRole: "assistant",
          finished: true,
          userText: "secret user text",
          text: "secret assistant text",
          messageId: "m-assistant-1",
          transcript: [{ role: "assistant", text: "secret assistant text" }],
        });
        const updateContextPressure = async () => null;
        const visibleConversationLimitSignal = () => false;
        const reportBrowserResultSettlement = async (s) => { settlements.push(s); return true; };
        const looksLikeSubstantiveReply = (t) => Boolean(String(t || "").trim());
        const domConversationTranscript = () => [{ role: "assistant", text: "secret assistant text" }];
        const hasPendingReply = () => true;
        const syncPendingSubmitAnchor = () => 1000;
        const assistantSignature = (t) => String(t || "").slice(0, 20);
        const markObservedTurnEnded = () => {};
        const normText = (t) => String(t || "").trim();
        const pendingUserTextHint = () => "secret user text";
        const updateContextPressureFromSettledTurns = async () => null;
        const latestTurnForRole = () => null;
        const paintPageHud = () => {};
        const maybeCaptureChatGptTurnImages = async () => {};
        const refreshPageHud = async () => {};
        const sendBg = async (payload) => { sent.push(payload); return { ok: true }; };
        ${settlementSource}
        ${reportTurnEndedBlock}
        async function runSnapshotTurn(msg = { type: "h2w_snapshot_turn" }) {
          let out = null;
          let done;
          const p = new Promise((r) => { done = r; });
          const sendResponse = (res) => { out = res; done(res); };
          (() => {
            ${snapshotBlock}
          })();
          await p;
          return out;
        }
        return {
          runSnapshotTurn,
          reportTurnEnded,
          setSessionRef(v) { registeredBrowserSessionRef = v; },
        };
        `,
      )(() => liveAccount, sent, settlements, resets);
      return {
        api,
        sent,
        settlements,
        resets,
        setLiveAccount(v) { liveAccount = v; },
      };
    };

    // 1. Account B on h2w_snapshot_turn must fail closed with empty content and zero settlement.
    const hB = buildWakeHarness("acct-B");
    const snapB = await hB.api.runSnapshotTurn({ type: "h2w_snapshot_turn", expectedSessionRef: "br_sess_A" });
    assert.equal(snapB?.ok, false, "account B h2w_snapshot_turn must fail closed");
    assert.equal(snapB?.blocked, true);
    assert.equal(snapB?.assistantText, "", "blocked snapshot must not leak assistantText");
    assert.equal(snapB?.userText, "", "blocked snapshot must not leak userText");
    assert.equal(hB.settlements.length, 0);

    // 2. Account A with mismatched expectedSessionRef must fail closed.
    const hMismatch = buildWakeHarness("acct-A");
    const snapMismatch = await hMismatch.api.runSnapshotTurn({
      type: "h2w_snapshot_turn",
      expectedSessionRef: "br_sess_OTHER",
    });
    assert.equal(snapMismatch?.ok, false);
    assert.equal(snapMismatch?.blocked, true);
    assert.equal(snapMismatch?.assistantText, "");

    // 3. Account A matching session succeeds and tags session_ref.
    const hA = buildWakeHarness("acct-A");
    const snapA = await hA.api.runSnapshotTurn({ type: "h2w_snapshot_turn", expectedSessionRef: "br_sess_A" });
    assert.equal(snapA?.ok, true);
    assert.equal(snapA?.assistantText, "secret assistant text");
    assert.equal(snapA?.session_ref, "br_sess_A");

    // 4. Account B on reportTurnEnded must not emit h2w_turn_ended.
    const hTurnB = buildWakeHarness("acct-B");
    hTurnB.api.reportTurnEnded("account B final reply", 5000, { userText: "prompt" });
    await flush(20);
    assert.equal(hTurnB.sent.filter((m) => m?.type === "h2w_turn_ended").length, 0,
      "reportTurnEnded under account B must not emit h2w_turn_ended");
  },
);