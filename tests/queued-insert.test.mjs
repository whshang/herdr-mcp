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

test("user ignores forged tabId in queue handlers so account B cannot read or flush account A queue | Given account A queues an insert on tab A while account B is active on tab B | When account B sends h2w_queue_status, h2w_queue_flush, h2w_queue_insert, h2w_queue_clear, or h2w_turn_ended with msg.tabId set to tab A | Then account B gets zero count, zero delivery to tab A or tab B, and account A queue remains intact", { timeout: 5000 }, async () => {
  const h = createQueuedInsertHarness();
  const tabA = 610;
  const tabB = 620;
  const senderA = { tab: { id: tabA, url: CONV } };
  const senderB = { tab: { id: tabB, url: CONV } };

  h.bg.browserTabScopes.set(tabA, { provider: "chatgpt", accountRef: "ba_acct_a", observationGeneration: 1 });
  h.bg.markTabIdentityStatus(tabA, "verified", { accountNativeIdentity: "acct-a" });
  h.bg.browserTabScopes.set(tabB, { provider: "chatgpt", accountRef: "ba_acct_b", observationGeneration: 1 });
  h.bg.markTabIdentityStatus(tabB, "verified", { accountNativeIdentity: "acct-b" });

  const enqA = await h.bg.dispatchMessage({ type: "h2w_queue_insert", convKey: CONV, text: "secret A message" }, senderA);
  assert.equal(enqA.ok, true);
  assert.equal(enqA.status.count, 1);

  // Account B forges msg.tabId = tabA across every queue handler and h2w_turn_ended.
  const forgedStatus = await h.bg.dispatchMessage({ type: "h2w_queue_status", convKey: CONV, tabId: tabA }, senderB);
  assert.equal(forgedStatus.ok, true);
  assert.equal(forgedStatus.status.count, 0, "forged tabId must not expose A's queue count to B");

  const forgedFlush = await h.bg.dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, tabId: tabA, reason: "manual" }, senderB);
  assert.equal(forgedFlush.delivered, false);
  assert.equal(h.deliveries.length, 0, "forged tabId must not deliver to A's or B's tab");

  const forgedClear = await h.bg.dispatchMessage({ type: "h2w_queue_clear", convKey: CONV, tabId: tabA }, senderB);
  assert.equal(forgedClear.ok, true);
  assert.equal(forgedClear.status.count, 0);

  const forgedInsert = await h.bg.dispatchMessage({ type: "h2w_queue_insert", convKey: CONV, tabId: tabA, text: "B forged insert" }, senderB);
  assert.equal(forgedInsert.ok, true);
  assert.equal(forgedInsert.status.count, 1);

  await h.bg.dispatchMessage({ type: "h2w_turn_ended", convKey: CONV, tabId: tabA, assistantText: "done" }, senderB);
  assert.equal(h.deliveries.filter((d) => d.tabId === tabA).length, 0, "forged tabId in turn_ended must never deliver to tab A");
  assert.equal(h.deliveries.filter((d) => d.tabId === tabB).length, 1, "turn_ended delivers only B's own queued item to sender tab B");
  assert.equal(h.deliveries[0].msg.text, "B forged insert");

  // Missing sender.tab.id with forged msg.tabId must fail closed and never touch tab A.
  const noSenderStatus = await h.bg.dispatchMessage({ type: "h2w_queue_status", convKey: CONV, tabId: tabA }, {});
  assert.equal(noSenderStatus.status.count, 0);
  const noSenderFlush = await h.bg.dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, tabId: tabA, reason: "manual" }, {});
  assert.equal(noSenderFlush.ok, false);
  assert.equal(noSenderFlush.error, "tab-unavailable");
  assert.equal(h.deliveries.filter((d) => d.tabId === tabA).length, 0);

  // Account A's queued message is still intact and owned by A.
  const statusA = await h.bg.dispatchMessage({ type: "h2w_queue_status", convKey: CONV }, senderA);
  assert.equal(statusA.status.count, 1);
  const flushA = await h.bg.dispatchMessage({ type: "h2w_queue_flush", convKey: CONV, reason: "manual" }, senderA);
  assert.equal(flushA.ok, true);
  assert.equal(flushA.delivered, true);
  assert.equal(h.deliveries.at(-1).tabId, tabA);
  assert.equal(h.deliveries.at(-1).msg.text, "secret A message");
});

test("user refuses handoff binding rebind and queued insert move onto another account tab | Given account A owns a bound conversation and a queued insert on source URL while target URL is open on account B tab | When commitHandoffTransfer or moveQueuedInsertForHandoff runs targeting account B tab | Then handoff refuses with target_account_mismatch, account A binding stays on source without rebinding to account B tab, and account A queued items stay on source while same-account A and legacy unscoped handoffs still succeed", { timeout: 5000 }, async () => {
  const backgroundSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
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
    "queued insert helpers",
  );
  const commitHandoffSource = sliceSource(
    backgroundSource,
    "async function commitHandoffTransfer(",
    "\nfunction handoffSeedFailureIsDeliveryUncertain(",
    "commitHandoffTransfer",
  );

  const SOURCE_CONV = "https://chatgpt.com/c/source-handoff-1";
  const TARGET_CONV = "https://chatgpt.com/c/target-handoff-2";
  const LEGACY_SOURCE = "https://chatgpt.com/c/legacy-source-1";
  const LEGACY_TARGET = "https://chatgpt.com/c/legacy-target-2";

  const storageData = {
    herdrWakeBindings: {
      [`${SOURCE_CONV}::ws1`]: {
        convKey: SOURCE_CONV,
        workspace_id: "ws1",
        site: "chatgpt",
        tabId: 710,
        tabUrl: SOURCE_CONV,
        continuity_id: "cont_a",
        browser_account_ref: "ba_acct_a",
        revision: 1,
      },
      [`${LEGACY_SOURCE}::ws_legacy`]: {
        convKey: LEGACY_SOURCE,
        workspace_id: "ws_legacy",
        site: "chatgpt",
        tabId: 740,
        tabUrl: LEGACY_SOURCE,
        continuity_id: "cont_legacy",
        revision: 1,
      },
    },
    herdrConversationTransfers: {
      t_acct_a: {
        id: "t_acct_a",
        site: "chatgpt",
        status: "seed_submitting",
        source_conv_key: SOURCE_CONV,
        source_tab_id: 710,
        source_account_ref: "ba_acct_a",
        continuity_id: "cont_a",
        project_id: "g-p-proj1",
        source_bindings: [{ workspace_id: "ws1", revision: 1 }],
      },
      t_legacy: {
        id: "t_legacy",
        site: "chatgpt",
        status: "seed_submitting",
        source_conv_key: LEGACY_SOURCE,
        source_tab_id: 740,
        continuity_id: "cont_legacy",
        project_id: "g-p-proj-legacy",
        source_bindings: [{ workspace_id: "ws_legacy", revision: 1 }],
      },
    },
    [QUEUED_INSERT_STORAGE_KEY]: {
      version: 1,
      conversations: {
        [SOURCE_CONV]: [{ id: "qi_a1", text: "queued by A", created_at: BASE + 1, account_ref: "ba_acct_a" }],
        [LEGACY_SOURCE]: [{ id: "qi_leg1", text: "legacy queued", created_at: BASE + 2 }],
      },
    },
  };

  const notifications = [];
  const chrome = {
    storage: {
      local: {
        async get(key) {
          if (typeof key === "string") return { [key]: structuredClone(storageData[key]) };
          return structuredClone(storageData);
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
        notifications.push({ tabId, msg });
        return { ok: true };
      },
    },
  };

  const api = new Function(
    "chrome",
    "core",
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
    const loadBindings = async () => structuredClone((await chrome.storage.local.get("herdrWakeBindings")).herdrWakeBindings || {});
    const loadHandoffTransfers = async () => structuredClone((await chrome.storage.local.get("herdrConversationTransfers")).herdrConversationTransfers || {});
    const markTransfer = async (id, patch) => {
      const transfers = await loadHandoffTransfers();
      transfers[id] = { ...(transfers[id] || {}), ...patch };
      await chrome.storage.local.set({ herdrConversationTransfers: transfers });
      return transfers[id];
    };
    const handoffTargetInfoForTransfer = (transfer, targetConvKey, targetUrl) => ({
      ok: true,
      info: { convKey: targetConvKey, url: targetUrl || targetConvKey, project_id: transfer.project_id },
    });
    const handoffView = (row) => row;
    const sameWorkspaceSet = (a, b) => JSON.stringify([...a].sort()) === JSON.stringify([...b].sort());
    const bindingsForTransferSource = (bindings, transfer) => Object.entries(bindings || {}).filter(([, b]) => b?.convKey === transfer?.source_conv_key).map(([storeKey, b]) => ({ storeKey, ...b }));
    const bindingsForConv = (bindings, convKey) => Object.entries(bindings || {}).filter(([, b]) => b?.convKey === convKey).map(([storeKey, b]) => ({ storeKey, ...b }));
    const isProjectScopedBinding = () => false;
    const bindingRevision = (b) => b?.revision || 1;
    const bindingStoreKey = (convKey, ws) => convKey + "::" + ws;
    const normalizeWorkspaceId = (b) => b?.workspace_id || null;
    const clearProgressTimer = () => {};
    const inheritedAutomationStorageForTransfer = () => ({ updates: {} });
    const ensurePushStream = () => {};
    const reconcileProgressTimers = () => {};
    const notifyAutomationChanged = async () => {};
    const bestEffortDiscardRetiredSourceTab = async () => {};
    const protectBoundTab = async () => null;
    const conversationInfoForTab = async () => null;
    ${ownershipSource}
    ${queuedHelpersSource}
    ${commitHandoffSource}
    return {
      browserTabScopes,
      commitHandoffTransfer,
      moveQueuedInsertForHandoff,
      queuedInsertStateForConversation,
    };
    `,
  )(chrome, {
    QUEUED_INSERT_STORAGE_KEY,
    ackQueuedInsertBatch,
    clearQueuedInserts,
    enqueueQueuedInsert,
    moveQueuedInserts,
    normalizeQueuedInsertState,
    queuedInsertBatch,
    queuedInsertStatus,
  });

  // Case A: Account B has target URL open on tab 720. Handoff for Account A must fail closed.
  api.browserTabScopes.set(720, { provider: "chatgpt", accountRef: "ba_acct_b", observationGeneration: 1 });
  const crossAcctCommit = await api.commitHandoffTransfer("t_acct_a", TARGET_CONV, 720, TARGET_CONV);
  assert.equal(crossAcctCommit.ok, false);
  assert.equal(crossAcctCommit.error, "target_account_mismatch");
  assert.equal(storageData.herdrWakeBindings[`${SOURCE_CONV}::ws1`]?.tabId, 710, "A binding must stay on source tab 710");
  assert.equal(storageData.herdrWakeBindings[`${TARGET_CONV}::ws1`], undefined, "A binding must never rebind onto B target");
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[SOURCE_CONV]?.length, 1, "A queued item must stay on source");
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[TARGET_CONV], undefined, "A queued item must not move to B target");

  // Case B: Direct moveQueuedInsertForHandoff onto Account B tab 720 or unobserved tab 725 also refuses.
  const directCrossMove = await api.moveQueuedInsertForHandoff(SOURCE_CONV, TARGET_CONV, 720, { sourceAccountRef: "ba_acct_a" });
  assert.equal(directCrossMove.ok, false);
  assert.equal(directCrossMove.moved_count, 0);
  const directUnobsMove = await api.moveQueuedInsertForHandoff(SOURCE_CONV, TARGET_CONV, 725, { sourceAccountRef: "ba_acct_a" });
  assert.equal(directUnobsMove.ok, false);
  assert.equal(directUnobsMove.moved_count, 0);
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[SOURCE_CONV]?.length, 1);

  // Case C: Same-account A target tab 730 succeeds cleanly and moves A's binding + queued item.
  storageData.herdrConversationTransfers.t_acct_a.status = "seed_submitting";
  storageData.herdrConversationTransfers.t_acct_a.error = null;
  api.browserTabScopes.set(730, { provider: "chatgpt", accountRef: "ba_acct_a", observationGeneration: 1 });
  const sameAcctCommit = await api.commitHandoffTransfer("t_acct_a", TARGET_CONV, 730, TARGET_CONV);
  assert.equal(sameAcctCommit.ok, true);
  assert.equal(storageData.herdrWakeBindings[`${TARGET_CONV}::ws1`]?.tabId, 730);
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[SOURCE_CONV], undefined);
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[TARGET_CONV]?.length, 1);
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[TARGET_CONV]?.[0]?.account_ref, "ba_acct_a");

  // Case D: Legacy unscoped source + unscoped target tab 740 stays legal.
  const legacyCommit = await api.commitHandoffTransfer("t_legacy", LEGACY_TARGET, 740, LEGACY_TARGET);
  assert.equal(legacyCommit.ok, true);
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[LEGACY_SOURCE], undefined);
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[LEGACY_TARGET]?.length, 1);
  assert.equal(storageData[QUEUED_INSERT_STORAGE_KEY].conversations[LEGACY_TARGET]?.[0]?.text, "legacy queued");
});
