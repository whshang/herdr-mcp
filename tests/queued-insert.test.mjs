import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  QUEUED_INSERT_MAX_ITEMS,
  QUEUED_INSERT_STORAGE_KEY,
  ackQueuedInsertBatch,
  clearQueuedInserts,
  enqueueQueuedInsert,
  moveQueuedInserts,
  normalizeQueuedInsertState,
  queuedInsertBatch,
  queuedInsertStatus,
} from "../extension/queued-insert-core.js";

const CONV = "https://chatgpt.com/c/example";
const BASE = Date.now();

function enqueue(state, text, index) {
  return enqueueQueuedInsert(state, CONV, text, { now: BASE + index, id: `q${index}` });
}

test("queued inserts preserve order and merge into one next-turn message", () => {
  let state = normalizeQueuedInsertState({});
  for (const [index, text] of ["check the API", "also run the smoke test", "do not publish yet"].entries()) {
    const result = enqueue(state, text, index);
    assert.equal(result.ok, true);
    state = result.state;
  }
  const batch = queuedInsertBatch(state, CONV);
  assert.deepEqual(batch.entry_ids, ["q0", "q1", "q2"]);
  assert.equal(batch.text, "check the API\n\nalso run the smoke test\n\ndo not publish yet");
  assert.equal(batch.count, 3);
});

test("ack removes only the delivered batch so concurrent enqueues survive", () => {
  let state = enqueue(normalizeQueuedInsertState({}), "first", 0).state;
  const batch = queuedInsertBatch(state, CONV);
  state = enqueue(state, "arrived while sending", 1).state;
  state = ackQueuedInsertBatch(state, CONV, batch.entry_ids);
  const next = queuedInsertBatch(state, CONV);
  assert.equal(next.count, 1);
  assert.equal(next.text, "arrived while sending");
});

test("queue is bounded and rejects overflow without dropping existing messages", () => {
  let state = normalizeQueuedInsertState({});
  for (let i = 0; i < QUEUED_INSERT_MAX_ITEMS; i += 1) {
    const result = enqueue(state, `message ${i}`, i);
    assert.equal(result.ok, true);
    state = result.state;
  }
  const rejected = enqueue(state, "one too many", 99);
  assert.equal(rejected.ok, false);
  assert.equal(rejected.error, "queue-full");
  assert.equal(queuedInsertStatus(rejected.state, CONV).count, QUEUED_INSERT_MAX_ITEMS);
});

test("normalization prunes malformed, duplicate, and expired rows", () => {
  const now = 2_000_000_000_000;
  const state = normalizeQueuedInsertState({
    conversations: {
      [CONV]: [
        { id: "good", text: "keep", created_at: now - 1000 },
        { id: "good", text: "duplicate", created_at: now - 900 },
        { id: "old", text: "expired", created_at: now - 8 * 24 * 60 * 60 * 1000 },
        { id: "", text: "bad", created_at: now },
      ],
    },
  }, now);
  assert.deepEqual(state.conversations[CONV], [{ id: "good", text: "keep", created_at: now - 1000 }]);
});

test("clear removes one conversation queue", () => {
  let state = enqueue(normalizeQueuedInsertState({}), "first", 0).state;
  state = clearQueuedInserts(state, CONV);
  assert.equal(queuedInsertStatus(state, CONV).count, 0);
  assert.equal(queuedInsertBatch(state, CONV), null);
});

test("handoff migration moves source queue to the target without changing order", () => {
  const target = "https://chatgpt.com/c/target";
  let state = enqueue(normalizeQueuedInsertState({}), "source first", 0).state;
  state = enqueue(state, "source second", 1).state;
  const targetInsert = enqueueQueuedInsert(state, target, "target later", { now: BASE + 2, id: "target-1" });
  assert.equal(targetInsert.ok, true);
  const moved = moveQueuedInserts(targetInsert.state, CONV, target);
  assert.equal(moved.ok, true);
  assert.equal(moved.moved_count, 2);
  assert.equal(queuedInsertBatch(moved.state, CONV), null);
  assert.equal(queuedInsertBatch(moved.state, target).text, "source first\n\nsource second\n\ntarget later");
});

function sliceSource(source, startMarker, endMarker, what) {
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
  return source.slice(start, end);
}

function createQueuedInsertHarness() {
  const backgroundSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
  const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
  const ownershipSource = sliceSource(
    backgroundSource,
    "// ---- WebChat registration ownership and document generation (begin) ----",
    "// ---- WebChat registration ownership and document generation (end) ----",
    "ownership helpers",
  );
  const queuedHelpersSource = sliceSource(
    backgroundSource,
    "let queuedInsertMutationTail = Promise.resolve();",
    "\nasync function migrateZaiRootConversationState(",
    "queued insert background helpers",
  );
  const queueHandlersSource = sliceSource(
    backgroundSource,
    '  if (msg?.type === "h2w_queue_status") {',
    '\n  if (msg?.type === "h2w_durable_archive_ready") {',
    "queued insert message handlers",
  );
  const turnEndedQueueBlock = sliceSource(
    backgroundSource,
    '  if (msg?.type === "h2w_turn_ended") {',
    '\n  if (msg?.type === "h2w_handoff_start") {',
    "h2w_turn_ended queue path",
  );
  const wakeQueueDeliverSource = sliceSource(
    wakeSource,
    '      if (msg?.type === "h2w_queue_deliver") {',
    '\n      if (msg?.type === "h2w_wake") {',
    "wake h2w_queue_deliver",
  );
  const performWakeSource = sliceSource(
    wakeSource,
    "  async function performWake(data) {",
    "\n  // ---- Delivery confirmation",
    "performWake",
  );

  const storageData = {};
  const notifications = [];
  const deliveries = [];
  const composerMutations = [];
  const tabHandlers = new Map();

  const chrome = {
    storage: {
      local: {
        async get(key) {
          return { [key]: structuredClone(storageData[key]) };
        },
        async set(patch) {
          for (const [k, v] of Object.entries(patch || {})) {
            storageData[k] = structuredClone(v);
          }
        },
      },
    },
    tabs: {
      async sendMessage(tabId, msg) {
        if (msg?.type === "h2w_queue_state") {
          notifications.push({ tabId, msg });
          return { ok: true };
        }
        if (msg?.type === "h2w_queue_deliver") {
          deliveries.push({ tabId, msg });
          const handler = tabHandlers.get(tabId);
          if (handler) return handler(msg);
        }
        return { ok: true };
      },
    },
  };

  const bg = new Function(
    "chrome",
    "core",
    "chatGptConversationInfo",
    `
    const {
      QUEUED_INSERT_STORAGE_KEY,
      ackQueuedInsertBatch,
      clearQueuedInserts,
      enqueueQueuedInsert,
      moveQueuedInserts,
      normalizeQueuedInsertState,
      queuedInsertBatch,
      queuedInsertStatus,
    } = core;
    const browserTabScopes = new Map();
    const browserSessionTargets = new Map();
    const callLog = () => {};
    const drainDurableSelfArchive = async () => {};
    const handleHandoffTurnEnded = async () => ({ handled: false });
    const loadBindings = async () => ({});
    const bindingsForConv = () => [];
    const normalizeWorkspaceId = () => null;
    const resolveJournalContinuityId = async () => "";
    const journalAppendFinalizedTurn = async () => {};
    const browserConversationInfoFromSupportedUrl = () => ({ site: "chatgpt" });
    const maybeIdleNudge = async () => ({ nudged: false, reason: "idle_stub" });
    ${ownershipSource}
    ${queuedHelpersSource}
    async function dispatchMessage(msg, sender = {}) {
      return await new Promise((resolve) => {
        let settled = false;
        const sendResponse = (resp) => {
          if (!settled) { settled = true; resolve(resp); }
        };
        ${queueHandlersSource}
        ${turnEndedQueueBlock}
        sendResponse({ ok: false, error: "unhandled" });
      });
    }
    return {
      browserTabScopes,
      browserSessionTargets,
      markTabIdentityStatus,
      flushQueuedInsert,
      dispatchMessage,
    };
    `,
  )(
    chrome,
    {
      QUEUED_INSERT_STORAGE_KEY,
      ackQueuedInsertBatch,
      clearQueuedInserts,
      enqueueQueuedInsert,
      moveQueuedInserts,
      normalizeQueuedInsertState,
      queuedInsertBatch,
      queuedInsertStatus,
    },
    (rawUrl) => {
      const m = String(rawUrl || "").match(/^https:\/\/chatgpt\.com\/c\/([^/?#]+)/);
      return m ? { site: "chatgpt", conversation_id: m[1], convKey: `https://chatgpt.com/c/${m[1]}` } : null;
    },
  );

  function mountWakeQueueDeliver({ convKey = CONV, liveAccount = "acct-a", sessionRef = "bs_a", accountRef = "ba_acct_a" } = {}) {
    let currentAccount = liveAccount;
    let currentSessionRef = sessionRef;
    let beforePerformWakeHook = null;
    const deliveredBatches = new Set();
    const api = new Function(
      "composerMutations",
      "deliveredBatches",
      "getCurrentAccount",
      "getCurrentSessionRef",
      "getBeforePerformWake",
      `
      let registeredConvKey = ${JSON.stringify(convKey)};
      let registeredAccountNativeIdentity = ${JSON.stringify(liveAccount)};
      let registeredBrowserSessionRef = ${JSON.stringify(sessionRef)};
      let wakeInFlight = false;
      let lastWakeNorm = "";
      let lastWakeAt = 0;
      let lastFailedWakeNorm = "";
      let uncertainSubmitWakeNorm = "";
      const noteWakeResult = (textNorm, sent) => {
        if (sent) { lastWakeNorm = textNorm; lastWakeAt = Date.now(); lastFailedWakeNorm = ""; }
        else if (textNorm) lastFailedWakeNorm = textNorm;
      };
      const noteUncertainSubmit = (textNorm) => { if (textNorm) uncertainSubmitWakeNorm = textNorm; };
      const clearUncertainSubmit = (textNorm) => { if (!textNorm || uncertainSubmitWakeNorm === textNorm) uncertainSubmitWakeNorm = ""; };
      let activeWakeSiteEpoch = 0;
      let conversationHealth = null;
      const CONVERSATION_HEALTH = null;
      const ADAPTER = {
        name: "chatgpt",
        needsMainWorldInsert: true,
        getConversationKey: () => ${JSON.stringify(convKey)},
        getSelectedComposerApps: () => [],
        composerHasOnlyAppPills: () => false,
        inputHasContent: () => false,
        getAccountObservation: async () => ({ nativeIdentity: getCurrentAccount(), email: null }),
        getAccountNativeIdentity: async () => getCurrentAccount(),
        getInputEl: () => ({ style: {}, childNodes: [] }),
      };
      const runtimeAlive = () => true;
      const normText = (s) => String(s || "").replace(/\\s+/g, " ").trim();
      const composerNorm = () => "";
      const isExtensionStaleComposer = () => false;
      const composerHasSameWake = () => false;
      const composerBusyReason = () => "";
      const currentHerdrRequiredApps = () => [];
      const normalizeHerdrMentionAlias = (a) => String(a || "");
      const startPermissionWatch = () => {};
      const waitForComposerIdle = async () => true;
      const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
      const ensureTextAfterComposerAppSelection = async () => true;
      const ensureCommitted = async (text) => {
        composerMutations.push({ type: "insert", text, account: getCurrentAccount() });
        return true;
      };
      const submitChatGptOnce = async () => {
        composerMutations.push({ type: "submit", account: getCurrentAccount() });
        return { ok: true, attempted: true };
      };
      const submit = async () => true;
      const clearComposer = async () => {};
      const wait = async () => {};
      const ensureConversationHealth = async () => {};
      const markConversationState = () => {};
      const isTurnInProgress = () => false;
      const queuedInsertBatchWasDelivered = (ck, id) => deliveredBatches.has(ck + "::" + id);
      const rememberQueuedInsertBatch = (ck, id) => deliveredBatches.add(ck + "::" + id);
      const resetRegistrationOnAccountSwitch = (nextAcct) => {
        if (nextAcct !== registeredAccountNativeIdentity) {
          registeredAccountNativeIdentity = null;
          registeredBrowserSessionRef = null;
        }
      };
      ${performWakeSource}
      const wrappedPerformWake = async (data) => {
        const hook = getBeforePerformWake();
        if (hook) await hook();
        return performWake(data);
      };
      async function handleQueueDeliver(msg) {
        const performWake = wrappedPerformWake;
        return await new Promise((resolve) => {
          const sendResponse = (resp) => resolve(resp);
          ${wakeQueueDeliverSource}
        });
      }
      return {
        handleQueueDeliver,
        setRegistered(acct, sref) {
          registeredAccountNativeIdentity = acct;
          registeredBrowserSessionRef = sref;
        },
      };
      `,
    )(
      composerMutations,
      deliveredBatches,
      () => currentAccount,
      () => currentSessionRef,
      () => beforePerformWakeHook,
    );
    return {
      api,
      setLiveAccount(nextAcct, nextSessionRef = null) {
        currentAccount = nextAcct;
        if (nextSessionRef !== null) currentSessionRef = nextSessionRef;
      },
      setBeforePerformWake(fn) {
        beforePerformWakeHook = fn;
      },
    };
  }

  return { bg, storageData, notifications, deliveries, composerMutations, tabHandlers, mountWakeQueueDeliver };
}

test("user isolates queued inserts across accounts on the same conversation | Given account A queues messages on a conversation URL | When account B or an unobserved actor checks status, fetches a batch, acks, clears, or moves the queue | Then account A queued entries stay hidden and intact while account A still consumes its own batch", { timeout: 5000 }, async () => {
  const target = "https://chatgpt.com/c/target-isolated";
  let state = normalizeQueuedInsertState({});
  const firstA = enqueueQueuedInsert(state, CONV, "account A first", { now: BASE + 1, id: "qa1", accountRef: "ba_acct_a" });
  assert.equal(firstA.ok, true);
  assert.equal(firstA.status.count, 1);
  state = enqueueQueuedInsert(firstA.state, CONV, "account A second", { now: BASE + 2, id: "qa2", accountRef: "ba_acct_a" }).state;

  // Account B and unobserved actors must neither see nor mutate Account A's queue.
  assert.equal(queuedInsertStatus(state, CONV, { accountRef: "ba_acct_b" }).count, 0);
  assert.equal(queuedInsertBatch(state, CONV, { accountRef: "ba_acct_b" }), null);
  assert.equal(queuedInsertStatus(state, CONV, { accountRef: null }).count, 0);
  assert.equal(queuedInsertBatch(state, CONV, { accountRef: null }), null);

  state = ackQueuedInsertBatch(state, CONV, ["qa1", "qa2"], { accountRef: "ba_acct_b" });
  assert.equal(queuedInsertStatus(state, CONV, { accountRef: "ba_acct_a" }).count, 2);

  state = clearQueuedInserts(state, CONV, { accountRef: "ba_acct_b" });
  assert.equal(queuedInsertStatus(state, CONV, { accountRef: "ba_acct_a" }).count, 2);

  const deniedMove = moveQueuedInserts(state, CONV, target, { accountRef: "ba_acct_b" });
  assert.equal(deniedMove.ok, true);
  assert.equal(deniedMove.moved_count, 0);
  state = deniedMove.state;
  assert.equal(queuedInsertStatus(state, CONV, { accountRef: "ba_acct_a" }).count, 2);

  // Account B can still queue and consume its own separate queue on the same URL.
  state = enqueueQueuedInsert(state, CONV, "account B own", { now: BASE + 3, id: "qb1", accountRef: "ba_acct_b" }).state;
  assert.equal(queuedInsertBatch(state, CONV, { accountRef: "ba_acct_a" }).text, "account A first\n\naccount A second");
  assert.equal(queuedInsertBatch(state, CONV, { accountRef: "ba_acct_b" }).text, "account B own");

  const movedA = moveQueuedInserts(state, CONV, target, { accountRef: "ba_acct_a" });
  assert.equal(movedA.ok, true);
  assert.equal(movedA.moved_count, 2);
  state = movedA.state;
  assert.equal(queuedInsertStatus(state, CONV, { accountRef: "ba_acct_a" }).count, 0);
  assert.equal(queuedInsertBatch(state, CONV, { accountRef: "ba_acct_b" }).text, "account B own");
  assert.equal(queuedInsertBatch(state, target, { accountRef: "ba_acct_a" }).text, "account A first\n\naccount A second");

  const batchA = queuedInsertBatch(state, target, { accountRef: "ba_acct_a" });
  state = ackQueuedInsertBatch(state, target, batchA.entry_ids, { accountRef: "ba_acct_a" });
  assert.equal(queuedInsertStatus(state, target, { accountRef: "ba_acct_a" }).count, 0);
  assert.equal(queuedInsertStatus(state, CONV, { accountRef: "ba_acct_b" }).count, 1);
});

test("user prevents account B from consuming account A queued inserts on turn end or flush | Given account A queues an insert on a registered ChatGPT tab | When the tab switches to account B or unobserved state and triggers turn-ended, queue-flush, or queue-clear, or switches mid-deliver before composer submit | Then account B gets zero delivery and zero composer mutation, account A queue remains persisted, and account A delivers and acks it after switching back", { timeout: 5000 }, async () => {
  const h = createQueuedInsertHarness();
  const tabId = 510;
  const sender = { tab: { id: tabId, url: CONV } };

  // Account A registers scope and queues a message.
  h.bg.browserTabScopes.set(tabId, {
    provider: "chatgpt",
    accountRef: "ba_acct_a",
    observationGeneration: 1,
  });
  h.bg.markTabIdentityStatus(tabId, "verified", { accountNativeIdentity: "acct-a" });
  const enq = await h.bg.dispatchMessage({ type: "h2w_queue_insert", convKey: CONV, text: "only for account A" }, sender);
  assert.equal(enq.ok, true);
  assert.equal(enq.status.count, 1);

  // Switch tab scope to Account B: status, flush, clear, and turn-ended must not expose or consume A's queue.
  h.bg.browserTabScopes.set(tabId, {
    provider: "chatgpt",
    accountRef: "ba_acct_b",
    observationGeneration: 1,
  });
  h.bg.markTabIdentityStatus(tabId, "verified", { accountNativeIdentity: "acct-b" });

  const statusB = await h.bg.dispatchMessage({ type: "h2w_queue_status", convKey: CONV }, sender);
  assert.equal(statusB.ok, true);
  assert.equal(statusB.status.count, 0);

  const flushB = await h.bg.dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, reason: "manual" }, sender);
  assert.equal(flushB.delivered, false);
  assert.equal(h.deliveries.length, 0);

  const clearB = await h.bg.dispatchMessage({ type: "h2w_queue_clear", convKey: CONV }, sender);
  assert.equal(clearB.ok, true);
  assert.equal(clearB.status.count, 0);

  const turnEndB = await h.bg.dispatchMessage({ type: "h2w_turn_ended", convKey: CONV, assistantText: "done" }, sender);
  assert.equal(h.deliveries.length, 0);
  assert.equal(turnEndB.queued_insert, undefined);

  // Unobserved/missing identity state must fail closed on enqueue and flush too.
  h.bg.browserTabScopes.delete(tabId);
  h.bg.markTabIdentityStatus(tabId, "missing", { accountNativeIdentity: null });
  const unobsInsert = await h.bg.dispatchMessage({ type: "h2w_queue_insert", convKey: CONV, text: "missing identity" }, sender);
  assert.equal(unobsInsert.ok, false);
  const unobsFlush = await h.bg.dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, reason: "manual" }, sender);
  assert.equal(unobsFlush.ok, false);
  assert.equal(h.deliveries.length, 0);

  // Restore Account A scope in background, but flip live content account to B right before performWake.
  h.bg.browserTabScopes.set(tabId, {
    provider: "chatgpt",
    accountRef: "ba_acct_a",
    observationGeneration: 1,
  });
  h.bg.markTabIdentityStatus(tabId, "verified", { accountNativeIdentity: "acct-a" });
  h.bg.browserSessionTargets.set("bs_a", {
    provider: "chatgpt",
    tabId,
    convKey: CONV,
    accountRef: "ba_acct_a",
    observationGeneration: 1,
  });
  const wakeQueue = h.mountWakeQueueDeliver({ convKey: CONV, liveAccount: "acct-a", sessionRef: "bs_a", accountRef: "ba_acct_a" });
  wakeQueue.setBeforePerformWake(() => {
    wakeQueue.setLiveAccount("acct-b", "bs_b");
  });
  h.tabHandlers.set(tabId, (msg) => wakeQueue.api.handleQueueDeliver(msg));

  const midSwitchFlush = await h.bg.dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, reason: "enqueue-idle" }, sender);
  assert.equal(midSwitchFlush.ok, false);
  assert.equal(h.composerMutations.length, 0, "mid-deliver switch to B must cause zero composer mutations");
  const statusAfterReject = await h.bg.dispatchMessage({ type: "h2w_queue_status", convKey: CONV }, sender);
  assert.equal(statusAfterReject.status.count, 1, "rejected mid-switch delivery must preserve A's queued entry");

  // Switch back to Account A and flush cleanly.
  wakeQueue.setLiveAccount("acct-a", "bs_a");
  wakeQueue.api.setRegistered("acct-a", "bs_a");
  wakeQueue.setBeforePerformWake(null);
  const finalFlush = await h.bg.dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, reason: "button-retry" }, sender);
  assert.equal(finalFlush.ok, true);
  assert.equal(finalFlush.delivered, true);
  assert.equal(h.composerMutations.length, 2);
  assert.equal(h.composerMutations[0].account, "acct-a");
  assert.equal(h.composerMutations[1].account, "acct-a");
  const statusAfterDeliver = await h.bg.dispatchMessage({ type: "h2w_queue_status", convKey: CONV }, sender);
  assert.equal(statusAfterDeliver.status.count, 0);
});
