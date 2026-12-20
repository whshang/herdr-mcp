import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  HANDOFF_TAB_RESUME_TTL_MS,
  chatGptConversationInfo,
  handoffSourceNavigationBlock,
  handoffStatusIsActive,
} from "../extension/continuity-core.js";

const bgSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");

function sliceFrom(source, startMarker, endMarker, what) {
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
  return source.slice(start, end);
}

const PROJECT_ID = "g-p-0123456789abcdef0123456789abcdef";
const OTHER_PROJECT_ID = "g-p-ffffffffffffffffffffffffffffffff";
const PROJECT_HOME = `https://chatgpt.com/g/${PROJECT_ID}/project`;
const PROJECT_KEY = `https://chatgpt.com/g/${PROJECT_ID}`;
const SOURCE_CONV = `https://chatgpt.com/g/${PROJECT_ID}/c/source-conv-1`;
const TARGET_CONV = `https://chatgpt.com/g/${PROJECT_ID}/c/target-conv-2`;
const OTHER_CONV = `https://chatgpt.com/g/${PROJECT_ID}/c/other-conv-3`;
const FOREIGN_CONV = `https://chatgpt.com/g/${OTHER_PROJECT_ID}/c/foreign-conv-4`;

function makeWakeHandoffEnv(overrides = {}) {
  const guardUtilsSource = sliceFrom(
    wakeSource,
    "  function activeActuationGuard() {",
    "\n  function mainWorldCommitted(",
    "activeActuationGuardUtils",
  );
  const baselineHelperStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  const actuationCmdStart = wakeSource.indexOf("  async function performBrowserActuationCommand(", baselineHelperStart);
  assert.ok(baselineHelperStart >= 0 && actuationCmdStart > baselineHelperStart);
  const sharedGuardSlice = wakeSource.slice(baselineHelperStart, actuationCmdStart);
  const waitForTargetSource = sliceFrom(
    wakeSource,
    "  async function waitForHandoffTarget(",
    "\n  function explicitStopControl(",
    "waitForHandoffTarget",
  );
  const acceptanceStart = wakeSource.indexOf("  // The exact Unicode White_Space set Rust");
  const acceptanceEnd = wakeSource.indexOf(
    "  // sha256 digests of the exact accepted provider user text",
    acceptanceStart,
  );
  assert.ok(acceptanceStart >= 0 && acceptanceEnd > acceptanceStart, "acceptance helpers must remain extractable");
  const acceptanceSlice = wakeSource.slice(acceptanceStart, acceptanceEnd);
  const submitSlice = sliceFrom(
    wakeSource,
    "  function captureSubmitAckBaseline(",
    "\n  // ---- Delivery confirmation on SpeaksJSON sites ----",
    "submit+performWake",
  );
  const handoffPromptBranch = sliceFrom(
    wakeSource,
    '      if (msg?.type === "h2w_handoff_prompt") {',
    '\n      if (msg?.type === "h2w_handoff_seed") {',
    "h2w_handoff_prompt",
  );
  const handoffSeedBranch = sliceFrom(
    wakeSource,
    '      if (msg?.type === "h2w_handoff_seed") {',
    '\n      if (msg?.type === "h2w_handoff_probe") {',
    "h2w_handoff_seed",
  );
  const handoffProbeBranch = sliceFrom(
    wakeSource,
    '      if (msg?.type === "h2w_handoff_probe") {',
    '\n      if (msg?.type === "h2w_handoff_committed"',
    "h2w_handoff_probe",
  );

  const state = {
    now: 1_000_000,
    convKey: PROJECT_KEY,
    href: PROJECT_HOME,
    liveIdentity: "acctA",
    registeredAccountRef: "bra_acctA",
    registeredNative: "acctA",
    registerResult: { accountRef: "bra_acctA", nativeIdentity: "acctA" },
    userTurns: [],
    composerText: "",
    composerReady: true,
    insertMainCalls: [],
    submitCalls: 0,
    enterSubmits: 0,
    registerCalls: [],
    onWait: null,
    onEnterSubmit: null,
    ...overrides,
  };

  const api = new Function(
    "state",
    "chatGptConversationInfo",
    `
    const ADAPTER = {
      name: "chatgpt",
      needsMainWorldInsert: true,
      policy: { submitAckTimeoutMs: 4000 },
      getConversationKey: () => (typeof state.convKey === "function" ? state.convKey() : state.convKey),
      getWatchMainWorldSelector: () => "div[contenteditable='true']",
      getInputEl: () => (state.composerReady ? { style: {}, innerText: state.composerText || "", textContent: state.composerText || "" } : null),
      inputHasContent: () => false,
      getSelectedComposerApps: () => [],
      composerHasOnlyAppPills: () => false,
      getAccountObservation: async () => ({
        nativeIdentity: typeof state.liveIdentity === "function" ? state.liveIdentity() : state.liveIdentity,
      }),
    };
    const location = {
      get href() {
        return typeof state.href === "function" ? state.href() : state.href;
      },
    };
    const chrome = {
      runtime: {
        lastError: null,
        sendMessage(msg, cb) {
          if (msg?.type === "h2w_insert_main") {
            state.insertMainCalls.push(msg);
            state.composerText = msg.text || "";
          }
          cb?.({ ok: true });
        },
      },
    };
    let registeredBrowserAccountRef = state.registeredAccountRef;
    let registeredAccountNativeIdentity = state.registeredNative;
    let registeredBrowserSessionRef = null;
    let registeredBrowserGeneration = 1;
    let wakeInFlightStub = false;
    let activeWakeSiteEpoch = null;
    let conversationHealth = {};
    const SPEAKS = { enabled: false, getLatestReply: () => "", getReplyBlockCount: () => 0 };
    const CONVERSATION_HEALTH = { markReplyWaiting: (c) => c };
    const markConversationState = () => {};
    const currentExperimentalSiteEpoch = () => 1;
    const runtimeAlive = () => true;
    const isExperimentalSiteEpochCurrent = (ep) => ep === 1;
    const isWakeSiteRequestCurrent = () => true;
    const ensureConversationHealth = async () => {};
    const currentHerdrRequiredApps = () => [];
    const normalizeHerdrMentionAlias = (a) => String(a || "");
    const normText = (s) => String(s || "").replace(/\\s+/g, " ").trim();
    const composerNorm = () => normText(state.composerText || "");
    const composerHasSameWake = () => false;
    const isExtensionStaleComposer = () => false;
    const elementVisible = (el) => Boolean(el);
    const wait = async (ms = 0) => {
      state.now += Math.max(1, ms || 1);
      if (typeof state.onWait === "function") await state.onWait(ms, state);
    };
    const waitForComposerIdle = async () => {
      state.now += 10;
      if (typeof state.onWait === "function") await state.onWait(10, state);
      return true;
    };
    const isComposerGenerating = () => false;
    const composerBusyReason = () => null;
    const findSendButton = () => ({ disabled: false });
    const isSendButton = (b) => Boolean(b && !b.disabled);
    const dispatchEnterSubmit = () => {
      state.enterSubmits += 1;
      state.submitCalls += 1;
      if (typeof state.onEnterSubmit === "function") state.onEnterSubmit(state);
    };
    const latestTurnForRole = (role) => {
      if (role !== "user") return null;
      const turns = typeof state.userTurns === "function" ? state.userTurns() : state.userTurns;
      return Array.isArray(turns) && turns.length ? turns[turns.length - 1] : null;
    };
    const lastMessageByRole = (role) => {
      const turn = latestTurnForRole(role);
      return turn ? String(turn.innerText || turn.textContent || "") : "";
    };
    const document = { hidden: false };
    const MutationObserver = class { observe() {} disconnect() {} };
    const BROWSER_PERFORMANCE = null;
    const window = {
      __H2W_PERMISSION__: {
        createPermissionClicker: () => ({ tryClick: () => ({ handled: false }) }),
      },
    };
    const Date = { now: () => state.now };
    const setTimeout = () => 0;
    const clearTimeout = () => {};
    const ensureCommitted = async (text) => {
      const check = await verifyActiveActuationGuard();
      if (!check.ok) return false;
      const r = await insertMainWorld(text, ADAPTER.getWatchMainWorldSelector());
      return Boolean(r?.ok);
    };
    const clearComposer = async () => {};
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    const ensureTextAfterComposerAppSelection = async () => true;
    const waitForStableAssistantReply = async () => ({ ok: true });
    const visibleConversationLimitSignal = () => false;
    const resetRegistrationOnAccountSwitch = (nextIdentity) => {
      registeredBrowserAccountRef = null;
      registeredAccountNativeIdentity = null;
      if (typeof state.liveIdentity !== "function") {
        state.liveIdentity = nextIdentity ?? state.liveIdentity;
      }
    };
    const registerCurrentConversation = async (reason, options) => {
      state.registerCalls.push({ reason, options: options || null });
      if (state.registerResult) {
        registeredBrowserAccountRef = state.registerResult.accountRef;
        registeredAccountNativeIdentity = state.registerResult.nativeIdentity;
      } else {
        registeredBrowserAccountRef = null;
        registeredAccountNativeIdentity = null;
      }
      return state.registerResult || null;
    };
    const hasHandoffTransferMarker = (text, transferId) => {
      const id = String(transferId || "").trim();
      const body = String(text || "");
      return Boolean(id) && (
        body.includes("[HERDR_CONTINUITY_TRANSFER id=" + id + "]")
        || body.includes("[HERDR_CONTINUITY_REF id=" + id + " ")
      );
    };
    ${acceptanceSlice}
    ${guardUtilsSource}
    ${sharedGuardSlice}
    ${waitForTargetSource}
    ${submitSlice}
    async function dispatchPrompt(msg) {
      return await new Promise((sendResponse) => {
        ${handoffPromptBranch}
      });
    }
    async function dispatchSeed(msg) {
      return await new Promise((sendResponse) => {
        ${handoffSeedBranch}
      });
    }
    async function dispatchProbe(msg) {
      return await new Promise((sendResponse) => {
        ${handoffProbeBranch}
      });
    }
    return {
      dispatchPrompt,
      dispatchSeed,
      dispatchProbe,
      waitForHandoffTarget,
      setRegistered(ref, nativeId) {
        registeredBrowserAccountRef = ref;
        registeredAccountNativeIdentity = nativeId;
      },
    };
    `,
  )(state, chatGptConversationInfo);

  return { api, state };
}

test("user avoids unverified tab reload during handoff probes and sends | Given a ChatGPT handoff probe or seed encounters a missing content-script receiver | When sendHandoffTabMessage runs | Then chrome.tabs.reload is never called and the call fails closed after bounded retries", async () => {
  const sendChatGptSource = sliceFrom(
    bgSource,
    "async function sendChatGptTabMessage(",
    "\nasync function sendBrowserActuationTabMessage(",
    "sendChatGptTabMessage",
  );
  const sendHandoffSource = sliceFrom(
    bgSource,
    "async function sendHandoffTabMessage(",
    "\n// ---- SSE push client",
    "sendHandoffTabMessage",
  );
  const missingErrSource = sliceFrom(
    bgSource,
    "function missingReceiverError(",
    "\nasync function sendTabMessageWithTimeout(",
    "missingReceiverError+sendTabMessageWithTimeout",
  );

  const stats = { reloads: 0, sendAttempts: 0 };
  const api = new Function(
    "stats",
    `
    const chrome = {
      tabs: {
        reload: async () => { stats.reloads += 1; },
        sendMessage: async () => {
          stats.sendAttempts += 1;
          throw new Error("Could not establish connection. Receiving end does not exist.");
        },
        get: async (id) => ({ id, status: "complete" }),
      },
    };
    const sleep = async () => {};
    const waitForTabComplete = async () => ({ status: "complete" });
    const getProviderEntry = () => ({ tier: "core" });
    const experimentalSiteEnabled = () => true;
    const handoffMessageWithRequiredApps = async (_site, msg) => msg;
    ${missingErrSource}
    ${sendChatGptSource}
    ${sendHandoffSource}
    return { sendHandoffTabMessage };
    `,
  )(stats);

  await assert.rejects(
    () => api.sendHandoffTabMessage(101, "chatgpt", { type: "h2w_handoff_probe", transferId: "ht_1" }),
    /Receiving end does not exist/i,
  );
  assert.equal(stats.reloads, 0, "sendHandoffTabMessage must never call chrome.tabs.reload on ChatGPT");
  assert.ok(stats.sendAttempts >= 1 && stats.sendAttempts <= 3, `expected bounded probe retries, got ${stats.sendAttempts}`);
});

test("user keeps account A handoff intact when account B clicks handoff on the same tab | Given account A owns an active manual Project transfer on tab 7 | When account B invokes resumeHandoffForCurrentTab or startHandoffForTab on tab 7 | Then account A transfer is neither failed nor resumed onto account B", async () => {
  const transferLookupSource = sliceFrom(
    bgSource,
    "function latestTransferForConversation(",
    "\nfunction handoffView(",
    "transferLookups",
  );
  const resumeSource = sliceFrom(
    bgSource,
    "// A seed can only be present in the page",
    "\nasync function startHandoffForTab(",
    "resumeHandoffForCurrentTab",
  );
  const startSource = sliceFrom(
    bgSource,
    "async function startHandoffForTab(",
    "\nasync function handleHandoffTurnEnded(",
    "startHandoffForTab",
  );

  const transfers = {
    ht_a: {
      id: "ht_a",
      version: 1,
      site: "chatgpt",
      trigger: "manual",
      status: "seed_uncertain",
      source_conv_key: SOURCE_CONV,
      source_tab_id: 7,
      target_tab_id: 7,
      source_account_ref: "bra_acctA",
      project_id: PROJECT_ID,
      source_bindings: [{ workspace_id: "ws1", revision: 1 }],
      created_at: Date.now() - 1000,
      updated_at: Date.now() - 1000,
    },
  };
  const stats = { marks: [], resumed: [], launched: 0, probes: 0 };
  const api = new Function(
    "transfers",
    "stats",
    "chatGptConversationInfo",
    "handoffSourceNavigationBlock",
    "handoffStatusIsActive",
    `
    const configReady = Promise.resolve();
    const chrome = {
      tabs: {
        get: async () => ({ id: 7, url: OTHER_CONV_URL, status: "complete" }),
        sendMessage: async () => { stats.probes += 1; return { ok: true, seedConfirmed: false }; },
      },
    };
    const OTHER_CONV_URL = ${JSON.stringify(OTHER_CONV)};
    const siteRequiresAccountIdentity = () => true;
    const queuedInsertActorAccountRef = () => ({ accountRef: "bra_acctB", identityStatus: "observed" });
    const loadHandoffTransfers = async () => transfers;
    const saveHandoffTransfers = async () => {};
    const markTransfer = async (id, patch) => {
      stats.marks.push({ id, ...patch });
      Object.assign(transfers[id], patch);
      return transfers[id];
    };
    const tabStillExists = async () => true;
    const handoffView = (row) => row;
    const resumeUncertainHandoff = async (row) => { stats.resumed.push(row.id); return { ok: true }; };
    const resumeSummaryRequested = async () => ({ ok: true });
    const seedHandoffIntoTarget = async () => ({ ok: true });
    const manualChatGptProjectHandoff = (t) => t?.trigger === "manual" && t?.site === "chatgpt" && Boolean(t?.project_id);
    const launchHandoffTarget = async () => { stats.launched += 1; return { ok: true }; };
    const conversationInfoForTab = async () => ({ site: "chatgpt", url: ${JSON.stringify(SOURCE_CONV)}, convKey: ${JSON.stringify(SOURCE_CONV)} });
    const handoffConversationInfo = () => ({
      site: "chatgpt",
      convKey: ${JSON.stringify(SOURCE_CONV)},
      conversation_id: "source-conv-1",
      project_id: ${JSON.stringify(PROJECT_ID)},
      project_key: ${JSON.stringify(PROJECT_KEY)},
      project_launch_url: ${JSON.stringify(PROJECT_HOME)},
      handoff_launch_url: ${JSON.stringify(PROJECT_HOME)},
      manual_handoff_available: true,
    });
    const automationScopeForConversation = () => ({ enabled: false });
    const automationRuntimeGate = async () => ({ ok: true });
    const loadBindings = async () => ({});
    const bindingsForConv = () => [{ workspace_id: "ws1", browser_account_ref: "bra_acctB", continuity_id: "hc_b", revision: 1 }];
    const continuityBackfillScopeCheck = () => ({
      ok: true,
      ownedSession: [{ workspace_id: "ws1", browser_account_ref: "bra_acctB", continuity_id: "hc_b", revision: 1 }],
      actorAccountRef: "bra_acctB",
      actorSessionRef: "br_b",
      actorSpaceRef: ${JSON.stringify(PROJECT_ID)},
      actorProvider: "chatgpt",
    });
    const isProjectScopedBinding = () => false;
    const workingPaneMap = () => ({});
    const fetchState = async () => ({ ok: true, agents: [] });
    const normalizeWorkspaceId = (b) => b.workspace_id;
    const bindingOwningAccountRef = (b) => b.browser_account_ref;
    const newTransferId = () => "ht_b";
    const newContinuityId = () => "hc_b";
    const durableChainWindow = async () => ({ durable: true, turn_count: 2 });
    const durableChainForConversation = async () => null;
    const prepareCanonicalBrowserHandoff = async () => ({ ok: true, handoff: { message: "seed B" } });
    const transferSourceSnapshot = (s) => s.map((b) => ({ workspace_id: b.workspace_id, revision: b.revision }));
    const Date = { now: () => state.now };
    const setTimeout = () => 0;
    ${transferLookupSource}
    ${resumeSource}
    ${startSource}
    return { resumeHandoffForCurrentTab, startHandoffForTab };
    `,
  )(transfers, stats, chatGptConversationInfo, handoffSourceNavigationBlock, handoffStatusIsActive);

  const resumed = await api.resumeHandoffForCurrentTab(7);
  assert.equal(resumed, null, "Account B must not adopt Account A's transfer");
  assert.equal(transfers.ht_a.status, "seed_uncertain", "Account A's transfer must stay intact");
  assert.equal(stats.marks.length, 0, "Account B must not mark Account A's transfer failed");
  assert.equal(stats.probes, 0, "Account B must not probe Account A's transfer");
});

test("user preserves an active same-account handoff when target seed probe sees account registration pending | Given account A owns a seed_uncertain manual Project transfer on tab 7 whose live URL is a target conversation and h2w_handoff_probe stays accountPending after bounded non-reloading refresh | When resumeHandoffForCurrentTab evaluates tab ownership | Then the transfer stays non-terminal without being marked failed and returns handoff_account_unavailable", async () => {
  const transferLookupSource = sliceFrom(
    bgSource,
    "function latestTransferForConversation(",
    "\nfunction handoffView(",
    "transferLookups",
  );
  const resumeSource = sliceFrom(
    bgSource,
    "// A seed can only be present in the page",
    "\nasync function startHandoffForTab(",
    "resumeHandoffForCurrentTab",
  );
  const transfers = {
    ht_a: {
      id: "ht_a",
      version: 1,
      site: "chatgpt",
      trigger: "manual",
      status: "seed_uncertain",
      source_conv_key: SOURCE_CONV,
      source_tab_id: 7,
      target_tab_id: 7,
      source_account_ref: "bra_acctA",
      project_id: PROJECT_ID,
      source_bindings: [{ workspace_id: "ws1", revision: 1 }],
      created_at: Date.now() - 1000,
      updated_at: Date.now() - 1000,
    },
  };
  const stats = { marks: [], refreshCalls: [], probeMsgs: [] };
  const api = new Function(
    "transfers",
    "stats",
    "handoffSourceNavigationBlock",
    "handoffStatusIsActive",
    `
    const chrome = {
      tabs: {
        get: async () => ({ id: 7, url: ${JSON.stringify(TARGET_CONV)}, status: "complete" }),
        sendMessage: async (_tabId, msg) => {
          stats.probeMsgs.push(msg);
          return {
            ok: true,
            accountPending: true,
            targetConvKey: ${JSON.stringify(TARGET_CONV)},
            targetUrl: ${JSON.stringify(TARGET_CONV)},
            seedConfirmed: false,
            composerReady: false,
          };
        },
      },
    };
    const siteRequiresAccountIdentity = () => true;
    const queuedInsertActorAccountRef = () => ({ accountRef: "bra_acctA", identityStatus: "observed" });
    const conversationInfoForTab = async (tabId, opts) => {
      stats.refreshCalls.push({ tabId, opts });
      return { convKey: ${JSON.stringify(TARGET_CONV)}, url: ${JSON.stringify(TARGET_CONV)} };
    };
    const loadHandoffTransfers = async () => transfers;
    const markTransfer = async (id, patch) => {
      stats.marks.push({ id, ...patch });
      Object.assign(transfers[id], patch);
      return transfers[id];
    };
    const tabStillExists = async () => true;
    const handoffView = (row) => row;
    const resumeUncertainHandoff = async () => ({ ok: true });
    const resumeSummaryRequested = async () => ({ ok: true });
    const seedHandoffIntoTarget = async () => ({ ok: true });
    const manualChatGptProjectHandoff = (t) => t?.trigger === "manual" && t?.site === "chatgpt" && Boolean(t?.project_id);
    const launchHandoffTarget = async () => ({ ok: true });
    ${transferLookupSource}
    ${resumeSource}
    return { resumeHandoffForCurrentTab, handoffTabCarriesTransferSeed };
    `,
  )(transfers, stats, handoffSourceNavigationBlock, handoffStatusIsActive);

  const result = await api.resumeHandoffForCurrentTab(7);
  assert.equal(result?.ok, false);
  assert.equal(result?.error, "handoff_account_unavailable");
  assert.equal(transfers.ht_a.status, "seed_uncertain", "accountPending must never mark transfer failed");
  assert.equal(stats.marks.length, 0);
  assert.equal(stats.refreshCalls.length, 1);
  assert.equal(stats.refreshCalls[0]?.opts?.allowReload, false);
  assert.equal(stats.refreshCalls[0]?.opts?.failOnTimeout, true);
  assert.equal(stats.probeMsgs.length, 2, "initial probe + one post-refresh re-probe");
});

test("user avoids reloading an active handoff tab when current tab account observation is unavailable | Given account A owns an active scoped manual Project transfer on tab 7 and tab account resolution yields null accountRef | When startHandoffForTab runs manual handoff on tab 7 | Then resumeHandoffForCurrentTab returns handoff_account_unavailable directly without falling through to conversationInfoForTab reload while confirmed account B still returns null", async () => {
  const transferLookupSource = sliceFrom(
    bgSource,
    "function latestTransferForConversation(",
    "\nfunction handoffView(",
    "transferLookups",
  );
  const resumeSource = sliceFrom(
    bgSource,
    "// A seed can only be present in the page",
    "\nasync function startHandoffForTab(",
    "resumeHandoffForCurrentTab",
  );
  const startSource = sliceFrom(
    bgSource,
    "async function startHandoffForTab(",
    "\nasync function handleHandoffTurnEnded(",
    "startHandoffForTab",
  );
  const transfers = {
    ht_a: {
      id: "ht_a",
      version: 1,
      site: "chatgpt",
      trigger: "manual",
      status: "seed_uncertain",
      source_conv_key: SOURCE_CONV,
      source_tab_id: 7,
      target_tab_id: 7,
      source_account_ref: "bra_acctA",
      project_id: PROJECT_ID,
      source_bindings: [{ workspace_id: "ws1", revision: 1 }],
      created_at: Date.now() - 1000,
      updated_at: Date.now() - 1000,
    },
  };
  const stats = { infoCalls: [], marks: [] };
  const api = new Function(
    "transfers",
    "stats",
    "chatGptConversationInfo",
    "handoffSourceNavigationBlock",
    "handoffStatusIsActive",
    `
    const configReady = Promise.resolve();
    const chrome = {
      tabs: {
        get: async () => ({ id: 7, url: ${JSON.stringify(PROJECT_HOME)}, status: "complete" }),
        sendMessage: async () => ({ ok: true, seedConfirmed: false }),
      },
    };
    const siteRequiresAccountIdentity = () => true;
    const queuedInsertActorAccountRef = () => ({ accountRef: null, identityStatus: "unobserved" });
    const conversationInfoForTab = async (tabId, opts) => {
      stats.infoCalls.push({ tabId, opts: opts || null });
      return null;
    };
    const loadHandoffTransfers = async () => transfers;
    const saveHandoffTransfers = async () => {};
    const markTransfer = async (id, patch) => {
      stats.marks.push({ id, ...patch });
      Object.assign(transfers[id], patch);
      return transfers[id];
    };
    const tabStillExists = async () => true;
    const handoffView = (row) => row;
    const resumeUncertainHandoff = async () => ({ ok: true });
    const resumeSummaryRequested = async () => ({ ok: true });
    const seedHandoffIntoTarget = async () => ({ ok: true });
    const manualChatGptProjectHandoff = (t) => t?.trigger === "manual" && t?.site === "chatgpt" && Boolean(t?.project_id);
    const launchHandoffTarget = async () => ({ ok: true });
    const handoffConversationInfo = () => null;
    ${transferLookupSource}
    ${resumeSource}
    ${startSource}
    return { startHandoffForTab };
    `,
  )(transfers, stats, chatGptConversationInfo, handoffSourceNavigationBlock, handoffStatusIsActive);

  const res = await api.startHandoffForTab(7, "manual");
  assert.equal(res?.ok, false);
  assert.equal(res?.error, "handoff_account_unavailable");
  assert.equal(transfers.ht_a.status, "seed_uncertain");
  assert.equal(stats.marks.length, 0);
  assert.ok(
    stats.infoCalls.every((c) => c.opts?.allowReload === false),
    `must never fall through to default allowReload: true conversationInfoForTab: ${JSON.stringify(stats.infoCalls)}`,
  );
});

test("user refuses manual Project tab navigation when the tab switches accounts before tabs.update | Given a manual Project transfer owned by account A on source tab 7 | When account switches to account B either before launch or during markTransfer before chrome.tabs.update | Then chrome.tabs.update is never called and the transfer fails closed", async () => {
  const manualSource = sliceFrom(
    bgSource,
    "function manualChatGptProjectHandoff(",
    "\nasync function launchHandoffTarget(",
    "manualChatGptProjectHandoff",
  );
  const launchSource = sliceFrom(
    bgSource,
    "async function launchHandoffTarget(",
    "\nasync function resumeUncertainHandoff(",
    "launchHandoffTarget",
  );

  const transfers = {
    ht_gap: {
      id: "ht_gap",
      version: 1,
      site: "chatgpt",
      trigger: "manual",
      status: "summary_ready",
      source_conv_key: SOURCE_CONV,
      source_tab_id: 7,
      source_account_ref: "bra_acctA",
      source_url: SOURCE_CONV,
      project_id: PROJECT_ID,
      project_key: PROJECT_KEY,
      project_launch_url: PROJECT_HOME,
      handoff_launch_url: PROJECT_HOME,
      handoff_text: "<<<HERDR_HANDOFF_V1 id=ht_gap>>>\nstate\n<<<END_HERDR_HANDOFF_V1>>>",
      continuity_id: "hc_gap",
      created_at: Date.now(),
      updated_at: Date.now(),
    },
  };
  const state = { actorRef: "bra_acctA", navigations: [], marks: [] };
  const api = new Function(
    "transfers",
    "state",
    "handoffSourceNavigationBlock",
    `
    const chrome = {
      tabs: {
        get: async () => ({ id: 7, url: ${JSON.stringify(SOURCE_CONV)}, status: "complete" }),
        update: async (id, patch) => { state.navigations.push({ id, ...patch }); return { id }; },
        create: async () => ({ id: 99 }),
      },
    };
    const queuedInsertActorAccountRef = () => ({ accountRef: state.actorRef, identityStatus: "observed" });
    const conversationInfoForTab = async () => null;
    const loadHandoffTransfers = async () => transfers;
    const durableChainWindow = async () => ({ durable: true, turn_count: 2 });
    const automationRuntimeGate = async () => ({ ok: true });
    const markTransfer = async (id, patch) => {
      state.marks.push({ id, ...patch });
      Object.assign(transfers[id], patch);
      if (patch.status === "target_opening") {
        // Simulate account switch during async markTransfer gap right before tabs.update.
        state.actorRef = "bra_acctB";
      }
      return transfers[id];
    };
    const tabStillExists = async () => true;
    const waitForManualProjectHome = async () => null;
    const waitForTabComplete = async () => null;
    const sleep = async () => {};
    const seedHandoffIntoTarget = async () => ({ ok: true });
    ${manualSource}
    ${launchSource}
    return { launchHandoffTarget };
    `,
  )(transfers, state, handoffSourceNavigationBlock);

  const res = await api.launchHandoffTarget("ht_gap");
  assert.equal(res?.ok, false);
  assert.equal(res?.error, "handoff_account_mismatch");
  assert.equal(state.navigations.length, 0, "chrome.tabs.update must never fire after account switch");
  assert.equal(transfers.ht_gap.status, "failed");
});

test("user refuses summary prompt submission after account switch or conversation drift | Given a legacy handoff summary prompt targeting account A on source conversation | When account switches to B or the page drifts off expectedConvKey before submit | Then zero composer insert or submit runs and the prompt fails closed pre-attempt", async () => {
  const { api, state } = makeWakeHandoffEnv({
    convKey: SOURCE_CONV,
    href: SOURCE_CONV,
    liveIdentity: "acctB",
    registeredAccountRef: "bra_acctB",
    registeredNative: "acctB",
  });

  const resMismatch = await api.dispatchPrompt({
    type: "h2w_handoff_prompt",
    transferId: "ht_prompt_1",
    template: "summarize",
    expectedAccountRef: "bra_acctA",
    expectedConvKey: SOURCE_CONV,
  });
  assert.equal(resMismatch?.ok, false);
  assert.equal(resMismatch?.attempted, false);
  assert.equal(resMismatch?.identityInvalidated, true);
  assert.equal(state.insertMainCalls.length, 0);
  assert.equal(state.enterSubmits, 0);

  const resumeSummarySource = sliceFrom(
    bgSource,
    "async function resumeSummaryRequested(",
    "\n// A seed can only be present in the page",
    "resumeSummaryRequested",
  );
  assert.match(resumeSummarySource, /expectedAccountRef/, "resumeSummaryRequested must pass expectedAccountRef");
  assert.match(resumeSummarySource, /expectedConvKey/, "resumeSummaryRequested must pass expectedConvKey");
});

test("user never replays an uncertain handoff seed after a failed or cross-account probe | Given a seed_uncertain transfer on tab 7 | When h2w_handoff_probe throws, reports account mismatch, or shows a drifted non-home conversation | Then resumeUncertainHandoff keeps seed_uncertain without re-sending while same-account registration pending does not prematurely fail composer readiness", async () => {
  const resumeUncertainSource = sliceFrom(
    bgSource,
    "async function resumeUncertainHandoff(",
    "\nfunction handoffRequestTemplateForSite(",
    "resumeUncertainHandoff",
  );
  const manualSource = sliceFrom(
    bgSource,
    "function manualChatGptProjectHandoff(",
    "\nasync function launchHandoffTarget(",
    "manualChatGptProjectHandoff",
  );

  const makeTransfer = () => ({
    id: "ht_unc",
    site: "chatgpt",
    trigger: "manual",
    status: "seed_uncertain",
    source_conv_key: SOURCE_CONV,
    source_tab_id: 7,
    target_tab_id: 7,
    source_account_ref: "bra_acctA",
    project_id: PROJECT_ID,
  });

  const runProbeScenario = async (probeFn) => {
    const transfers = { ht_unc: makeTransfer() };
    const stats = { seeded: 0, committed: 0, launched: 0 };
    const api = new Function(
      "transfers",
      "stats",
      "probeFn",
      "chatGptConversationInfo",
      `
      const tabStillExists = async () => true;
      const sendHandoffTabMessage = async (_tabId, _site, msg) => await probeFn(msg);
      const conversationInfoForTab = async () => null;
      const markTransfer = async (id, patch) => { Object.assign(transfers[id], patch); return transfers[id]; };
      const commitHandoffTransfer = async () => { stats.committed += 1; return { ok: true }; };
      const seedHandoffIntoTarget = async () => { stats.seeded += 1; return { ok: true }; };
      const launchHandoffTarget = async () => { stats.launched += 1; return { ok: true }; };
      ${manualSource}
      ${resumeUncertainSource}
      return { resumeUncertainHandoff };
      `,
    )(transfers, stats, probeFn, chatGptConversationInfo);
    const res = await api.resumeUncertainHandoff(transfers.ht_unc);
    return { res, transfer: transfers.ht_unc, stats };
  };

  const thrown = await runProbeScenario(async () => { throw new Error("no-receiver"); });
  assert.equal(thrown.res?.ok, false);
  assert.equal(thrown.transfer.status, "seed_uncertain");
  assert.equal(thrown.stats.seeded, 0);

  const mismatch = await runProbeScenario(async () => ({ ok: false, identityInvalidated: true, error: "handoff_account_mismatch" }));
  assert.equal(mismatch.res?.ok, false);
  assert.equal(mismatch.transfer.status, "seed_uncertain");
  assert.equal(mismatch.stats.seeded, 0);

  const drifted = await runProbeScenario(async () => ({ ok: true, seedConfirmed: false, targetConvKey: OTHER_CONV, targetUrl: OTHER_CONV }));
  assert.equal(drifted.res?.ok, false);
  assert.equal(drifted.res?.error, "target_route_mismatch");
  assert.equal(drifted.transfer.status, "seed_uncertain");
  assert.equal(drifted.stats.seeded, 0);

  // Content-side h2w_handoff_probe: confirmed Account B fails closed; transient null registration reports accountPending.
  const wakeB = makeWakeHandoffEnv({
    liveIdentity: "acctB",
    registeredAccountRef: "bra_acctB",
    registeredNative: "acctB",
  });
  const probeB = await wakeB.api.dispatchProbe({ type: "h2w_handoff_probe", transferId: "ht_unc", expectedAccountRef: "bra_acctA" });
  assert.equal(probeB?.ok, false);
  assert.equal(probeB?.identityInvalidated, true);
  assert.equal(probeB?.error, "handoff_account_mismatch");

  const wakePending = makeWakeHandoffEnv({
    liveIdentity: "acctA",
    registeredAccountRef: null,
    registeredNative: null,
  });
  const probePending = await wakePending.api.dispatchProbe({ type: "h2w_handoff_probe", transferId: "ht_unc", expectedAccountRef: "bra_acctA" });
  assert.equal(probePending?.ok, true);
  assert.equal(probePending?.accountPending, true);
  assert.equal(probePending?.seedConfirmed, false);
});

test("user shares one identity guard builder across browser actuation and handoff without breaking archive slice invariants | Given extension/content/wake.js source | When inspecting performBrowserActuationCommand, h2w_handoff_seed, and h2w_handoff_prompt | Then all three construct their guards via buildIdentityActuationGuard and the pre-actuation helper slice stays free of forbidden tokens and global side effects", () => {
  const archiveStart = wakeSource.indexOf("  const PENDING_SELF_ARCHIVE_STORAGE_KEY");
  const baselineStart = wakeSource.indexOf("  function chatGptDispatchBaselineRejectionReason(");
  const actuationStart = wakeSource.indexOf("  async function performBrowserActuationCommand(");
  const actuationEnd = wakeSource.indexOf("  async function reportBrowserResultSettlement(", actuationStart);
  assert.ok(archiveStart >= 0 && baselineStart > archiveStart && actuationStart > baselineStart && actuationEnd > actuationStart);

  const preActuationSlice = wakeSource.slice(archiveStart, actuationStart);
  assert.doesNotMatch(preActuationSlice, /performWake|dispatchEnterSubmit|findSendButton|delete/);

  const baselineToActuation = wakeSource.slice(baselineStart, actuationStart);
  assert.match(baselineToActuation, /function buildIdentityActuationGuard\(/);
  assert.match(baselineToActuation, /async function prepareHandoffActuationGuard\(/);
  assert.doesNotThrow(() => {
    const fn = new Function(`${baselineToActuation}\nreturn typeof buildIdentityActuationGuard;`);
    assert.equal(fn(), "function");
  });

  const actuationSource = wakeSource.slice(actuationStart, actuationEnd);
  assert.match(actuationSource, /buildIdentityActuationGuard\(/);

  const promptBranch = sliceFrom(wakeSource, '      if (msg?.type === "h2w_handoff_prompt") {', '\n      if (msg?.type === "h2w_handoff_seed") {', "prompt");
  const seedBranch = sliceFrom(wakeSource, '      if (msg?.type === "h2w_handoff_seed") {', '\n      if (msg?.type === "h2w_handoff_probe") {', "seed");
  assert.match(promptBranch, /prepareHandoffActuationGuard\(/);
  assert.match(seedBranch, /prepareHandoffActuationGuard\(/);
});

test("user allows same-account Project home to conversation transition after handoff submit while still blocking prompt and non-create dispatch route drift | Given submitBrowserActuationOnce runs postEnterCheck with allowRouteChange false after noteAttempted | When h2w_handoff_seed transitions from /project to /c/<new> under account A versus h2w_handoff_prompt drifting off sourceConvKey | Then h2w_handoff_seed succeeds on /project to /c/<new> while h2w_handoff_prompt fails closed", async () => {
  let activeConv = PROJECT_KEY;
  let activeHref = PROJECT_HOME;
  let turns = [];
  const seedEnv = makeWakeHandoffEnv({
    convKey: () => activeConv,
    href: () => activeHref,
    userTurns: () => turns,
    onEnterSubmit: () => {
      activeConv = TARGET_CONV;
      activeHref = TARGET_CONV;
      turns = [{ innerText: "[HERDR_CONTINUITY_REF id=ht_b2_1 continuity_id=hc_1]" }];
    },
  });

  const seedRes = await seedEnv.api.dispatchSeed({
    type: "h2w_handoff_seed",
    transferId: "ht_b2_1",
    template: "[HERDR_CONTINUITY_REF id=ht_b2_1 continuity_id=hc_1]",
    expectedAccountRef: "bra_acctA",
    expectedProjectId: PROJECT_ID,
    expectedProjectHome: true,
    sourceConvKey: SOURCE_CONV,
  });
  assert.equal(seedRes?.ok, true, `same-account /project -> /c/<new> must succeed, got: ${JSON.stringify(seedRes)}`);
  assert.equal(seedRes?.seedConfirmed, true);
  assert.equal(seedRes?.targetConvKey, TARGET_CONV);

  let promptConv = SOURCE_CONV;
  let promptHref = SOURCE_CONV;
  const promptEnv = makeWakeHandoffEnv({
    convKey: () => promptConv,
    href: () => promptHref,
    onEnterSubmit: () => {
      promptConv = OTHER_CONV;
      promptHref = OTHER_CONV;
    },
  });
  const promptRes = await promptEnv.api.dispatchPrompt({
    type: "h2w_handoff_prompt",
    transferId: "ht_b2_2",
    template: "summarize",
    expectedAccountRef: "bra_acctA",
    expectedConvKey: SOURCE_CONV,
  });
  assert.equal(promptRes?.ok, false, "h2w_handoff_prompt must reject route drift even post-attempt");
  assert.equal(promptRes?.identityInvalidated, true);
});

test("user keeps an unconfirmed single-shot handoff submit uncertain instead of opening copy prompt | Given ChatGPT performWake returns attempted true, uncertain true, error submit-unconfirmed | When seedHandoffIntoTarget processes the response | Then the transfer stays seed_uncertain rather than failed", async () => {
  const uncertainHelper = sliceFrom(
    bgSource,
    "function handoffSeedFailureIsDeliveryUncertain(",
    "\nasync function probeHandoffTargetSeed(",
    "handoffSeedFailureIsDeliveryUncertain",
  );
  const seedHandoffSource = sliceFrom(
    bgSource,
    "async function seedHandoffIntoTarget(",
    "\nfunction manualChatGptProjectHandoff(",
    "seedHandoffIntoTarget",
  );
  const transfers = {
    ht_sr1: {
      id: "ht_sr1",
      site: "chatgpt",
      trigger: "automatic",
      source_account_ref: "bra_acctA",
      handoff_text: "body",
      status: "target_opening",
    },
  };
  let nextResp = { ok: false, attempted: true, uncertain: true, error: "submit-unconfirmed" };
  const api = new Function(
    "transfers",
    "getResp",
    `
    const loadHandoffTransfers = async () => transfers;
    const markTransfer = async (id, patch) => { Object.assign(transfers[id], patch); return transfers[id]; };
    const durableChainWindow = async () => ({ durable: false, turn_count: 0 });
    const prepareCanonicalBrowserHandoff = async () => ({ ok: false });
    const buildHandoffSeed = ({ packet }) => packet;
    const localizedText = () => "{handoff}";
    const automationRuntimeGate = async () => ({ ok: true });
    const manualChatGptProjectHandoff = () => false;
    const probeHandoffTargetSeed = async () => null;
    const commitHandoffTransfer = async () => ({ ok: true });
    const sendHandoffTabMessage = async () => getResp();
    ${uncertainHelper}
    ${seedHandoffSource}
    return { seedHandoffIntoTarget };
    `,
  )(transfers, () => nextResp);

  const r1 = await api.seedHandoffIntoTarget("ht_sr1", 501);
  assert.equal(r1?.ok, false);
  assert.equal(r1?.error, "seed_delivery_uncertain");
  assert.equal(transfers.ht_sr1.status, "seed_uncertain");

  transfers.ht_sr1.status = "target_opening";
  nextResp = { ok: false, blocked: "submit-uncertain", uncertain: true, attempted: true, error: "submit-unconfirmed" };
  const r2 = await api.seedHandoffIntoTarget("ht_sr1", 501);
  assert.equal(r2?.ok, false);
  assert.equal(r2?.error, "seed_delivery_uncertain");
  assert.equal(transfers.ht_sr1.status, "seed_uncertain");
});

test("user refuses seeding a handoff after same-account drift without falsely failing pending probes | Given a Project handoff seed whose tab navigates off Project home before insert or whose pre-send concrete-conversation probe reports accountPending, identityInvalidated, or positively absent seed | When seedHandoffIntoTarget and h2w_handoff_seed run | Then zero insert or submit runs, only positively absent probes mark target_route_mismatch, identityInvalidated preserves its account error code, and accountPending or probe failure stays seed_uncertain", async () => {
  // 1. Wake-side same-account route drift during waitForComposerIdle.
  let curConv = PROJECT_KEY;
  let curHref = PROJECT_HOME;
  const env = makeWakeHandoffEnv({
    convKey: () => curConv,
    href: () => curHref,
    onWait: () => {
      curConv = OTHER_CONV;
      curHref = OTHER_CONV;
    },
  });
  const wakeDrift = await env.api.dispatchSeed({
    type: "h2w_handoff_seed",
    transferId: "ht_sr2_wake",
    template: "seed body",
    expectedAccountRef: "bra_acctA",
    expectedProjectId: PROJECT_ID,
    expectedProjectHome: true,
    sourceConvKey: SOURCE_CONV,
  });
  assert.equal(wakeDrift?.ok, false);
  assert.equal(wakeDrift?.attempted, false);
  assert.equal(wakeDrift?.error, "handoff_route_mismatch");
  assert.equal(env.state.insertMainCalls.length, 0);
  assert.equal(env.state.enterSubmits, 0);

  // 2. Background-side pre-send probe branching (B-3).
  const seedHandoffSource = sliceFrom(
    bgSource,
    "async function seedHandoffIntoTarget(",
    "\nfunction manualChatGptProjectHandoff(",
    "seedHandoffIntoTarget",
  );
  const runBgPreSend = async (probeFn) => {
    const transfers = {
      ht_sr2_bg: {
        id: "ht_sr2_bg",
        site: "chatgpt",
        trigger: "automatic",
        project_id: PROJECT_ID,
        source_conv_key: SOURCE_CONV,
        source_account_ref: "bra_acctA",
        handoff_text: "body",
        status: "target_opening",
      },
    };
    let seedMsgSent = 0;
    const api = new Function(
      "transfers",
      "probeFn",
      "chatGptConversationInfo",
      "incSeed",
      `
      const chrome = {
        tabs: { get: async () => ({ id: 7, url: ${JSON.stringify(OTHER_CONV)}, status: "complete" }) },
      };
      const loadHandoffTransfers = async () => transfers;
      const markTransfer = async (id, patch) => { Object.assign(transfers[id], patch); return transfers[id]; };
      const durableChainWindow = async () => ({ durable: false, turn_count: 0 });
      const prepareCanonicalBrowserHandoff = async () => ({ ok: false });
      const buildHandoffSeed = ({ packet }) => packet;
      const localizedText = () => "{handoff}";
      const automationRuntimeGate = async () => ({ ok: true });
      const manualChatGptProjectHandoff = () => false;
      const probeHandoffTargetSeed = async () => null;
      const handoffSeedFailureIsDeliveryUncertain = () => false;
      const commitHandoffTransfer = async () => ({ ok: true });
      const sendHandoffTabMessage = async (_tabId, _site, msg) => {
        if (msg?.type === "h2w_handoff_probe") return await probeFn(msg);
        incSeed();
        return { ok: true };
      };
      ${seedHandoffSource}
      return { seedHandoffIntoTarget };
      `,
    )(transfers, probeFn, chatGptConversationInfo, () => { seedMsgSent += 1; });
    const res = await api.seedHandoffIntoTarget("ht_sr2_bg", 7);
    return { res, transfer: transfers.ht_sr2_bg, seedMsgSent };
  };

  const pendingCase = await runBgPreSend(async () => ({ ok: true, accountPending: true, seedConfirmed: false }));
  assert.equal(pendingCase.seedMsgSent, 0);
  assert.equal(pendingCase.transfer.status, "seed_uncertain", "accountPending must stay seed_uncertain");

  const thrownCase = await runBgPreSend(async () => { throw new Error("probe-err"); });
  assert.equal(thrownCase.seedMsgSent, 0);
  assert.equal(thrownCase.transfer.status, "seed_uncertain", "probe failure must stay seed_uncertain");

  const mismatchAcct = await runBgPreSend(async () => ({ ok: false, identityInvalidated: true, error: "handoff_account_mismatch" }));
  assert.equal(mismatchAcct.seedMsgSent, 0);
  assert.equal(mismatchAcct.transfer.status, "failed");
  assert.equal(mismatchAcct.transfer.error, "handoff_account_mismatch");

  const absentRoute = await runBgPreSend(async () => ({ ok: true, accountVerified: true, seedConfirmed: false, targetConvKey: OTHER_CONV }));
  assert.equal(absentRoute.seedMsgSent, 0);
  assert.equal(absentRoute.transfer.status, "failed");
  assert.equal(absentRoute.transfer.error, "target_route_mismatch");
});

test("user preserves known target conversation key when an unconfirmed seed reports a foreign conversation | Given a transfer with an existing target_conv_key or null | When h2w_handoff_seed returns seedConfirmed false with another project's convKey | Then seedHandoffIntoTarget records seed_uncertain without overwriting target_conv_key", async () => {
  const seedHandoffSource = sliceFrom(
    bgSource,
    "async function seedHandoffIntoTarget(",
    "\nfunction manualChatGptProjectHandoff(",
    "seedHandoffIntoTarget",
  );
  const transfers = {
    ht_sr3: {
      id: "ht_sr3",
      site: "chatgpt",
      trigger: "automatic",
      source_account_ref: "bra_acctA",
      target_conv_key: TARGET_CONV,
      handoff_text: "body",
      status: "target_opening",
    },
  };
  const api = new Function(
    "transfers",
    `
    const loadHandoffTransfers = async () => transfers;
    const markTransfer = async (id, patch) => { Object.assign(transfers[id], patch); return transfers[id]; };
    const durableChainWindow = async () => ({ durable: false, turn_count: 0 });
    const prepareCanonicalBrowserHandoff = async () => ({ ok: false });
    const buildHandoffSeed = ({ packet }) => packet;
    const localizedText = () => "{handoff}";
    const automationRuntimeGate = async () => ({ ok: true });
    const manualChatGptProjectHandoff = () => false;
    const probeHandoffTargetSeed = async () => null;
    const handoffSeedFailureIsDeliveryUncertain = () => false;
    const commitHandoffTransfer = async () => ({ ok: true });
    const sendHandoffTabMessage = async () => ({
      ok: true,
      seedConfirmed: false,
      targetConvKey: ${JSON.stringify(FOREIGN_CONV)},
    });
    ${seedHandoffSource}
    return { seedHandoffIntoTarget };
    `,
  )(transfers);

  const res = await api.seedHandoffIntoTarget("ht_sr3", 601);
  assert.equal(res?.ok, false);
  assert.equal(res?.error, "seed_submit_unconfirmed");
  assert.equal(transfers.ht_sr3.status, "seed_uncertain");
  assert.equal(transfers.ht_sr3.target_conv_key, TARGET_CONV, "unconfirmed foreign key must never clobber target_conv_key");
});

test("user keeps an already-seeded handoff resumable during transient target account observation timeout | Given a seeded Project target whose account observation transiently times out in commitHandoffTransfer | When commitHandoffTransfer runs | Then status stays seed_uncertain instead of terminal failed while confirmed account B mismatch remains failed", async () => {
  const commitSource = sliceFrom(
    bgSource,
    "async function commitHandoffTransfer(",
    "\nfunction handoffSeedFailureIsDeliveryUncertain(",
    "commitHandoffTransfer",
  );
  const targetInfoSource = sliceFrom(
    bgSource,
    "function handoffTargetInfoForTransfer(",
    "\nasync function bestEffortDiscardRetiredSourceTab(",
    "handoffTargetInfoForTransfer",
  );

  const transfers = {
    ht_sr4_unobs: {
      id: "ht_sr4_unobs",
      site: "chatgpt",
      status: "seed_submitting",
      source_conv_key: SOURCE_CONV,
      source_tab_id: 710,
      source_account_ref: "bra_acctA",
      continuity_id: "hc_sr4",
      project_id: PROJECT_ID,
      source_bindings: [{ workspace_id: "ws1", revision: 1 }],
    },
    ht_sr4_mismatch: {
      id: "ht_sr4_mismatch",
      site: "chatgpt",
      status: "seed_submitting",
      source_conv_key: SOURCE_CONV,
      source_tab_id: 710,
      source_account_ref: "bra_acctA",
      continuity_id: "hc_sr4",
      project_id: PROJECT_ID,
      source_bindings: [{ workspace_id: "ws1", revision: 1 }],
    },
  };
  const state = {
    actorByTab: {
      720: { accountRef: null, identityStatus: "unobserved" },
      721: { accountRef: "bra_acctB", identityStatus: "observed" },
    },
  };
  const api = new Function(
    "transfers",
    "state",
    "chatGptConversationInfo",
    `
    const loadHandoffTransfers = async () => transfers;
    const markTransfer = async (id, patch) => { Object.assign(transfers[id], patch); return transfers[id]; };
    const loadBindings = async () => ({});
    const bindingsForTransferSource = () => [{ workspace_id: "ws1", browser_account_ref: "bra_acctA", revision: 1 }];
    const bindingsForConv = () => [];
    const bindingOwningAccountRef = (b) => b.browser_account_ref;
    const queuedInsertActorAccountRef = (tabId) => state.actorByTab[tabId] || { accountRef: null, identityStatus: "unobserved" };
    const conversationInfoForTab = async () => ({ recoveryTimedOut: true });
    ${targetInfoSource}
    ${commitSource}
    return { commitHandoffTransfer };
    `,
  )(transfers, state, chatGptConversationInfo);

  const unobs = await api.commitHandoffTransfer("ht_sr4_unobs", TARGET_CONV, 720, TARGET_CONV);
  assert.equal(unobs?.ok, false);
  assert.equal(unobs?.error, "target_account_unobserved");
  assert.equal(transfers.ht_sr4_unobs.status, "seed_uncertain", "transient unobserved must stay resumable as seed_uncertain");

  const mismatch = await api.commitHandoffTransfer("ht_sr4_mismatch", TARGET_CONV, 721, TARGET_CONV);
  assert.equal(mismatch?.ok, false);
  assert.equal(mismatch?.error, "target_account_mismatch");
  assert.equal(transfers.ht_sr4_mismatch.status, "failed", "confirmed Account B mismatch stays terminal failed");
});

test("user rejects ChatGPT Project home and verifies account on both normal and timeout exits of waitForHandoffTarget | Given a ChatGPT Project handoff whose user bubble appears on bare Project home before /c/<id> navigation or whose account switches before waitForHandoffTarget times out | When waitForHandoffTarget and handoffTargetInfoForTransfer evaluate the target | Then bare Project home returns target_conversation_invalid or seedConfirmed false with null targetConvKey and timeout account switch returns identityInvalidated uncertain failure", async () => {
  // 1. Background handoffTargetInfoForTransfer rejects bare Project home.
  const targetInfoSource = sliceFrom(
    bgSource,
    "function handoffTargetInfoForTransfer(",
    "\nasync function bestEffortDiscardRetiredSourceTab(",
    "handoffTargetInfoForTransfer",
  );
  const bgApi = new Function(
    "chatGptConversationInfo",
    `${targetInfoSource}\nreturn { handoffTargetInfoForTransfer };`,
  )(chatGptConversationInfo);

  const homeRes = bgApi.handoffTargetInfoForTransfer({ site: "chatgpt", project_id: PROJECT_ID }, PROJECT_KEY, PROJECT_HOME);
  assert.equal(homeRes.ok, false);
  assert.equal(homeRes.error, "target_conversation_invalid");

  // 2. waitForHandoffTarget normal path rejects bare Project home until concrete /c/<id> is reached.
  let pollCount = 0;
  const envNormal = makeWakeHandoffEnv({
    convKey: () => (pollCount >= 2 ? TARGET_CONV : PROJECT_KEY),
    href: () => (pollCount >= 2 ? TARGET_CONV : PROJECT_HOME),
    userTurns: [{ innerText: "[HERDR_CONTINUITY_REF id=ht_sr5 continuity_id=hc_5]" }],
    onWait: () => { pollCount += 1; },
  });
  const normalWait = await envNormal.api.waitForHandoffTarget("ht_sr5", 5000, {
    expectedProjectId: PROJECT_ID,
    sourceConvKey: SOURCE_CONV,
  });
  assert.equal(normalWait?.ok, true);
  assert.equal(normalWait?.seedConfirmed, true);
  assert.equal(normalWait?.targetConvKey, TARGET_CONV);
  assert.ok(pollCount >= 2, "must not exit early on bare Project home");

  // 3. waitForHandoffTarget timeout exit on bare Project home returns seedConfirmed: false, targetConvKey: null.
  const envTimeoutHome = makeWakeHandoffEnv({
    convKey: PROJECT_KEY,
    href: PROJECT_HOME,
    userTurns: [{ innerText: "[HERDR_CONTINUITY_REF id=ht_sr5_to continuity_id=hc_5]" }],
  });
  const timeoutHome = await envTimeoutHome.api.waitForHandoffTarget("ht_sr5_to", 1, {
    expectedProjectId: PROJECT_ID,
    sourceConvKey: SOURCE_CONV,
  });
  assert.equal(timeoutHome?.seedConfirmed, false);
  assert.equal(timeoutHome?.targetConvKey, null);

  // 4. waitForHandoffTarget timeout exit with account switch runs actuationGuard.verify({ allowRouteChange: true }).
  let verifyCalls = [];
  const envTimeoutSwitch = makeWakeHandoffEnv({
    convKey: TARGET_CONV,
    href: TARGET_CONV,
    userTurns: [{ innerText: "[HERDR_CONTINUITY_REF id=ht_sr5_sw continuity_id=hc_5]" }],
  });
  const timeoutSwitch = await envTimeoutSwitch.api.waitForHandoffTarget("ht_sr5_sw", 1, {
    expectedProjectId: PROJECT_ID,
    sourceConvKey: SOURCE_CONV,
    actuationGuard: {
      async verify(opts) {
        verifyCalls.push(opts);
        return { ok: false, kind: "mismatch", reason: "handoff_account_mismatch" };
      },
    },
  });
  assert.equal(verifyCalls.length, 1);
  assert.equal(verifyCalls[0]?.allowRouteChange, true);
  assert.equal(timeoutSwitch?.ok, false);
  assert.equal(timeoutSwitch?.identityInvalidated, true);
  assert.equal(timeoutSwitch?.attempted, true);
  assert.equal(timeoutSwitch?.uncertain, true);
  assert.equal(timeoutSwitch?.error, "handoff_account_mismatch");
});
