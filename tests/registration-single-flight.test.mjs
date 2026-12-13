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
import { webcrypto } from "node:crypto";
import vm from "node:vm";

const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
const chatgptAdapterSource = readFileSync(
  new URL("../extension/content/injector/chatgpt.js", import.meta.url),
  "utf8",
);
const claudeAdapterSource = readFileSync(
  new URL("../extension/content/injector/claude.js", import.meta.url),
  "utf8",
);
const grokAdapterSource = readFileSync(
  new URL("../extension/content/injector/grok.js", import.meta.url),
  "utf8",
);

const KEY_A = "https://claude.ai/chat/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const KEY_B = "https://claude.ai/chat/bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
// The Project-scoped new-chat surface from #847: a `/g/g-p-…` route whose
// registration gate must publish a scope before any create may submit.
const PROJECT_KEY = "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978";

// The shipped provider adapters, so registration tests exercise the real
// identity extraction instead of hand-written observation objects.
function loadProviderAdapter(site, fetchImpl, urlOverride = null) {
  let adapter = null;
  class BaseAdapter {
    elementVisible() { return true; }
  }
  const sourceBySite = {
    chatgpt: { src: chatgptAdapterSource, filename: "chatgpt.js", url: "https://chatgpt.com/g/g-p-6a89c078669481918c8eb70fdfd3d978/project" },
    claude: { src: claudeAdapterSource, filename: "claude.js", url: KEY_A },
    grok: { src: grokAdapterSource, filename: "grok.js", url: "https://grok.com/c/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa" },
  };
  const spec = sourceBySite[site];
  const parsedUrl = new URL(urlOverride || spec.url);
  const context = vm.createContext({
    BaseAdapter,
    registerH2WAdapter: (registered) => { adapter = registered; },
    document: { querySelector: () => null, querySelectorAll: () => [] },
    location: parsedUrl,
    URL,
    TextEncoder,
    Uint8Array,
    crypto: webcrypto,
    CSS: { escape: (v) => String(v) },
    localStorage: { getItem: () => null },
    AbortController,
    setTimeout,
    clearTimeout,
    fetch: fetchImpl,
  });
  context.globalThis = context;
  vm.runInContext(spec.src, context, { filename: spec.filename });
  return adapter;
}

function loadChatGptAdapter(fetchImpl) {
  return loadProviderAdapter("chatgpt", fetchImpl);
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

async function flushCrypto() {
  for (let i = 0; i < 4; i += 1) {
    await new Promise((resolve) => setImmediate(resolve));
    await flush(20);
  }
}

function createVirtualClock() {
  let now = 0;
  let nextId = 1;
  const timers = new Map();
  return {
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

function registrationHarness(initialConvKey = KEY_A, { site = "claude", projectSequence = null, accountObservation = null, clock = null } = {}) {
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
  const activeClock = clock || { setTimeout, clearTimeout };
  const api = new Function(
    "accountBox",
    "catalogBox",
    "sends",
    "observationBox",
    "setTimeout",
    "clearTimeout",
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
    const chatGptConversationId = () => null;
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
  )(accountBox, catalogBox, sends, observationBox, activeClock.setTimeout, activeClock.clearTimeout);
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

test("user refuses a late same-URL registration reply after switching accounts | Given an in-flight h2w_register for account A on a conversation URL | When the page switches to account B before the reply returns | Then account A is not cached locally, status becomes account_changed, and h2w_clear_scope is sent", async () => {
  const cases = [
    { site: "claude", convKey: KEY_A },
    { site: "chatgpt", convKey: "https://chatgpt.com/c/11111111-1111-1111-1111-111111111111" },
    { site: "grok", convKey: "https://grok.com/c/11111111-1111-1111-1111-111111111111" },
  ];
  for (const { site, convKey } of cases) {
    let activeAccount = "account-A";
    const harness = registrationHarness(convKey, {
      site,
      accountObservation: () => ({ nativeIdentity: activeAccount, email: `${activeAccount}@example.com` }),
    });
    harness.releaseCatalog();

    const registration = harness.register("startup");
    await flush(30);
    assert.equal(harness.sends.length, 1, `${site}: must send h2w_register`);
    assert.equal(harness.sends[0].payload.type, "h2w_register");

    activeAccount = "account-B";
    harness.sends[0].resolve({
      browser_session_ref: `br_${site}_a`,
      browser_account_ref: `br_acct_${site}_a`,
      browser_generation: 4,
      bound: true,
    });
    const result = await registration;
    assert.equal(result, null, `${site}: late A reply after switching to B must be refused`);
    assert.equal(harness.state().sessionRef, null);
    assert.equal(harness.state().generation, null);
    assert.equal(harness.state().bound, false);
    assert.equal(harness.status(), "account_changed");
    assert.equal(harness.sends[1]?.payload?.type, "h2w_clear_scope");
  }
});

test("user discards late A-B-A registration replies without polluting content state | Given registration A in flight while the tab moves A to B to A or a refresh supersedes a hung attempt | When the older A reply arrives last | Then content caches keep only the newest session and status", async () => {
  // Sub-case 1: Route A -> B -> A where A1's h2w_register settles after A2.
  {
    const harness = registrationHarness(KEY_A);
    harness.releaseAccount("account-A");
    harness.releaseCatalog();

    const a1Run = harness.register("startup");
    await flush(30);
    assert.equal(harness.sends.length, 1);
    assert.equal(harness.sends[0].payload.convKey, KEY_A);

    harness.setRoute(KEY_B);
    const bRun = harness.register("poll");
    await flush(30);
    assert.equal(harness.sends.length, 2);
    harness.sends[1].resolve({
      browser_session_ref: "br_b",
      browser_account_ref: "br_acct_b",
      browser_generation: 2,
      bound: true,
    });
    await bRun;
    assert.equal(harness.state().sessionRef, "br_b");

    harness.setRoute(KEY_A);
    const a2Run = harness.register("poll");
    await flush(30);
    assert.equal(harness.sends.length, 3);
    harness.sends[2].resolve({
      browser_session_ref: "br_a_new",
      browser_account_ref: "br_acct_a",
      browser_generation: 3,
      bound: true,
    });
    await a2Run;
    assert.equal(harness.state().sessionRef, "br_a_new");
    assert.equal(harness.state().generation, 3);
    assert.equal(harness.status(), "registry_observed");

    // Late A1 reply (both non-null and null) must not overwrite A2's caches or status.
    harness.sends[0].resolve({
      browser_session_ref: "br_a_old",
      browser_account_ref: "br_acct_a_old",
      browser_generation: 1,
      bound: false,
    });
    assert.equal(await a1Run, null);
    assert.deepEqual(harness.state(), {
      convKey: KEY_A,
      sessionRef: "br_a_new",
      generation: 3,
      bound: true,
      attempt: 3,
    });
    assert.equal(harness.status(), "registry_observed");
  }

  // Sub-case 2: Same-URL A -> B -> A where hung A1 times out via virtual clock on refreshObservation.
  {
    const clock = createVirtualClock();
    const harness = registrationHarness(KEY_A, { clock });
    harness.releaseAccount("account-A");
    harness.releaseCatalog();

    const a1Run = harness.register("startup");
    await flush(30);
    assert.equal(harness.sends.length, 1);

    // Refresh arrives while A1's background IPC is hung, then bounded wait expires.
    const refreshRun = harness.register("identity-recovery", { refreshObservation: true });
    await flush(20);
    assert.equal(harness.sends.length, 1, "refresh waits boundedly for in-flight run first");

    harness.changeAccount("account-B");
    await clock.advance(15000);
    await flush(40);
    assert.equal(harness.sends.length, 3, "bounded wait expiry must clear stale scope and allow B refresh to send h2w_register");
    assert.equal(harness.sends[1].payload.type, "h2w_clear_scope");
    assert.equal(harness.sends[2].payload.type, "h2w_register");
    harness.sends[2].resolve({
      browser_session_ref: "br_b_same_url",
      browser_account_ref: "br_acct_b",
      browser_generation: 2,
      bound: true,
    });
    const bRes = await refreshRun;
    assert.equal(bRes?.browser_session_ref, "br_b_same_url");
    assert.equal(harness.state().sessionRef, "br_b_same_url");

    // Switch back to account A and register A2.
    harness.changeAccount("account-A");
    const a2Run = harness.register("identity-recovery", { refreshObservation: true });
    await flush(40);
    assert.equal(harness.sends.length, 4);
    harness.sends[3].resolve({
      browser_session_ref: "br_a2_same_url",
      browser_account_ref: "br_acct_a",
      browser_generation: 3,
      bound: true,
    });
    await a2Run;
    assert.equal(harness.state().sessionRef, "br_a2_same_url");
    assert.equal(harness.status(), "registry_observed");

    // Finally resolve the hung A1 IPC late.
    harness.sends[0].resolve({
      browser_session_ref: "br_a1_hung",
      browser_account_ref: "br_acct_a",
      browser_generation: 1,
      bound: false,
    });
    assert.equal(await a1Run, null);
    assert.equal(harness.state().sessionRef, "br_a2_same_url");
    assert.equal(harness.state().generation, 3);
    assert.equal(harness.status(), "registry_observed");
  }
});

test("user keeps normal ChatGPT, Claude, and Grok registration behavior unchanged | Given a stable logged-in account across ChatGPT, Claude, and Grok | When ordinary registration and refreshObservation run | Then each provider sends one h2w_register per run and commits its session ref and generation", async () => {
  const providers = [
    {
      site: "chatgpt",
      convKey: "https://chatgpt.com/c/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
      accountObservation: identityObservation({
        "/backend-api/me": { id: "user-normal", account: { id: "ws-normal" } },
        "/api/auth/session": { id: "ws-normal", user: { id: "user-normal" }, account: { id: "ws-normal" } },
      }),
      expectedIdentity: "user-normal",
    },
    {
      site: "claude",
      convKey: KEY_A,
      expectedIdentity: "opaque-account",
    },
    {
      site: "grok",
      convKey: "https://grok.com/c/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
      expectedIdentity: "opaque-account",
    },
  ];

  for (const spec of providers) {
    const harness = registrationHarness(spec.convKey, {
      site: spec.site,
      accountObservation: spec.accountObservation || null,
    });
    harness.releasePreWork();

    const first = harness.register("startup");
    await flush(60);
    assert.equal(harness.sends.length, 1, `${spec.site}: initial run sends one h2w_register`);
    assert.equal(harness.sends[0].payload.type, "h2w_register");
    assert.equal(harness.sends[0].payload.accountNativeIdentity, spec.expectedIdentity);
    harness.sends[0].resolve({
      browser_session_ref: `br_${spec.site}_1`,
      browser_account_ref: `br_acct_${spec.site}`,
      browser_generation: 10,
      bound: true,
    });
    const r1 = await first;
    assert.equal(r1?.browser_session_ref, `br_${spec.site}_1`);
    assert.equal(harness.state().sessionRef, `br_${spec.site}_1`);
    assert.equal(harness.state().generation, 10);
    assert.equal(harness.status(), "registry_observed");

    const second = harness.register("identity-recovery", { refreshObservation: true });
    await flush(60);
    assert.equal(harness.sends.length, 2, `${spec.site}: refreshObservation sends one fresh h2w_register`);
    harness.sends[1].resolve({
      browser_session_ref: `br_${spec.site}_2`,
      browser_account_ref: `br_acct_${spec.site}`,
      browser_generation: 11,
      bound: true,
    });
    const r2 = await second;
    assert.equal(r2?.browser_session_ref, `br_${spec.site}_2`);
    assert.equal(harness.state().sessionRef, `br_${spec.site}_2`);
    assert.equal(harness.state().generation, 11);
    assert.equal(harness.status(), "registry_observed");
  }
});

test("user bounds a hung post-reply identity verification read without committing unverified state | Given real Claude and Grok adapters whose first two identity reads succeed and whose third post-reply read stays pending | When h2w_register returns and the virtual clock advances | Then the registration settles boundedly as unverified without committing, clears background scope, leaves zero leaked timers, and never blocks handshakes", async () => {
  const cases = [
    {
      site: "claude",
      convKey: KEY_A,
      payload: { account: { email_address: "user@example.com" } },
    },
    {
      site: "grok",
      convKey: "https://grok.com/c/aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
      payload: { status: "authenticated", session: { userId: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee" } },
    },
  ];
  for (const spec of cases) {
    let fetchCount = 0;
    const adapter = loadProviderAdapter(
      spec.site,
      async () => {
        fetchCount += 1;
        if (fetchCount <= 2) {
          return { ok: true, json: async () => spec.payload };
        }
        return await new Promise(() => {});
      },
      spec.convKey,
    );
    const clock = createVirtualClock();
    const harness = registrationHarness(spec.convKey, {
      site: spec.site,
      accountObservation: () => adapter.getAccountObservation(),
      clock,
    });
    harness.releaseCatalog();

    let startupSettled = false;
    let handshakeSettled = false;
    const startup = harness.register("startup").then((res) => { startupSettled = true; return res; });
    const handshake = harness.register("identity-recovery").then((res) => { handshakeSettled = true; return res; });
    await flushCrypto();

    assert.equal(harness.sends.length, 1, `${spec.site}: sends one h2w_register`);
    assert.equal(harness.sends[0].payload.type, "h2w_register");
    harness.sends[0].resolve({
      browser_session_ref: `br_${spec.site}_unverified`,
      browser_account_ref: `br_acct_${spec.site}`,
      browser_generation: 9,
      bound: true,
    });
    await flushCrypto();
    assert.equal(fetchCount, 3, `${spec.site}: third post-reply identity read started`);
    assert.equal(startupSettled, false, `${spec.site}: awaiting bounded post-reply verification`);

    await clock.advance(5000);
    await flush(40);

    assert.equal(startupSettled, true, `${spec.site}: startup registration must settle within verification bound`);
    assert.equal(handshakeSettled, true, `${spec.site}: overlapping handshake must not stay blocked`);
    assert.equal(await startup, null, `${spec.site}: unverified reply must not commit`);
    assert.equal(await handshake, null);
    assert.equal(harness.state().sessionRef, null, `${spec.site}: sessionRef must remain null`);
    assert.equal(harness.state().generation, null, `${spec.site}: generation must remain null`);
    assert.equal(harness.status(), "identity_verification_timed_out");
    assert.equal(harness.sends[1]?.payload?.type, "h2w_clear_scope");
    assert.equal(clock.pendingCount(), 0, `${spec.site}: zero leaked timers`);
  }
});