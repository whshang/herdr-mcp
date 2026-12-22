// wake.js — core wake-up content script
// Direction: herdr → web. On h2w_wake, fill and submit the current page's composer.
// - textarea sites (z.ai/deepseek): native React setter plus Enter
// - contenteditable sites (claude/chatgpt): MAIN-world execCommand("insertText"),
//   followed by a send-button click because isolated-world insertion does not commit the editor model
// - SpeaksJSON sites: wait for a changed reply area after submission and report delivery confirmation
// - permission dialogs: conservatively auto-click Allow on in-page permission cards
//   Herdr Connector cards are watched continuously and independently of the Auto
//   continue/handoff switches; other sites are watched during wake-up.
// Status feedback uses the toolbar badge rather than an ambiguous in-page dot.
// Keep this version aligned with H2W_SCRIPT_VERSION in background.js.
const H2W_CONTENT_VERSION = "0.1.271";

function normalizeHerdrMentionAlias(value) {
  return String(value ?? "").trim().replace(/^@+/, "").replace(/\s+/g, " ");
}
(async function () {
  // Store and unpacked Dev builds can be installed at the same time. Only the
  // Native Messaging origin selected by herdr-mcp may own page-side control.
  // Gate before reading adapter state, claiming shared DOM markers, registering
  // listeners, or creating HUD/Queue surfaces so an inactive sibling build is
  // completely inert on this page.
  const OWNER_STATUS_ATTEMPTS = 6;
  async function probeOwnerAllowsPageControl() {
    for (let attempt = 0; attempt < OWNER_STATUS_ATTEMPTS; attempt += 1) {
      const status = await new Promise((resolve) => {
        try {
          chrome.runtime.sendMessage({ type: "h2w_extension_owner_status" }, (response) => {
            if (chrome.runtime.lastError || response === undefined) {
              resolve(null);
              return;
            }
            resolve(response);
          });
        } catch (_) {
          resolve(null);
        }
      });
      if (status !== null) {
        // Old/offline Native Hosts can return a structured non-owner-probe
        // error. Only Chromium's explicit admission denial maps to active=false.
        return !(status?.ok === true && status.active === false);
      }
      if (attempt + 1 < OWNER_STATUS_ATTEMPTS) {
        await new Promise((resolve) => setTimeout(resolve, 60 * (attempt + 1)));
      }
    }
    // A 0.1.76 content script with no responsive 0.1.76 background must not
    // claim shared page state. A later page refresh can retry after MV3 recovers.
    return false;
  }
  const ownerAllowsPageControl = await probeOwnerAllowsPageControl();
  if (!ownerAllowsPageControl) {
    console.log("[h2w] extension standby; skipping page control");
    return;
  }

  const ADAPTER = window.__H2W_ADAPTER__;
  const CORE = window.HerdrChatGptArtifactCore;
  if (!ADAPTER) { console.warn("[h2w] no adapter; skipping"); return; }
  const experimentalFlag = ADAPTER.policy?.experimentalStorageFlag || null;
  let experimentalSiteActive = !experimentalFlag;
  let experimentalSiteEpoch = experimentalFlag ? 1 : 0;
  let activeWakeSiteEpoch = null;
  let wakeBodyInitialized = false;
  let wakeStartupCompleted = false;
  let wakeStartupInFlightEpoch = null;
  let wakeStartupRunSeq = 0;
  let wakeWatchersMounted = false;
  let sawExperimentalStorageChange = false;

  function isExperimentalSiteActive() {
    return !experimentalFlag || experimentalSiteActive === true;
  }

  function currentExperimentalSiteEpoch() {
    return experimentalFlag ? experimentalSiteEpoch : 0;
  }

  function isExperimentalSiteEpochCurrent(epoch) {
    if (!experimentalFlag) return true;
    if (!experimentalSiteActive) return false;
    return epoch == null ? true : experimentalSiteEpoch === epoch;
  }

  function isWakeSiteRequestCurrent() {
    return isExperimentalSiteEpochCurrent(activeWakeSiteEpoch);
  }

  function applyExperimentalSiteState(nextEnabled) {
    if (!experimentalFlag) return false;
    const enabled = nextEnabled === true;
    try { ADAPTER.setSiteControlEnabled?.(enabled); } catch (_) {}
    if (enabled === experimentalSiteActive) return false;
    experimentalSiteActive = enabled;
    experimentalSiteEpoch += 1;
    if (!enabled) {
      try {
        if (typeof browserRegistrationAttempt === "number") browserRegistrationAttempt += 1;
      } catch (_) {}
      try { registrationInFlight.clear(); } catch (_) {}
      try { invalidateLocalRegistration({ clearConvKey: true }); } catch (_) {}
      try {
        lastCommittedConvKey = null;
        lastPublishedAccountNativeIdentity = null;
        lastPublishedAttempt = 0;
      } catch (_) {}
      try { acceptedDispatchAssignments.clear(); } catch (_) {}
      try { permissionStop(); } catch (_) {}
      try { if (usesOperationalHud()) clearUnreadyPageHud(); } catch (_) {}
      return false;
    }
    if (!wakeBodyInitialized) return false;
    if (!wakeStartupCompleted) {
      if (wakeStartupInFlightEpoch !== experimentalSiteEpoch) {
        void runDeferredExperimentalWakeStartup(experimentalSiteEpoch);
        return true;
      }
      return false;
    }
    if (!wakeWatchersMounted) ensureWakeWatchersMounted();
    const convKey = typeof ADAPTER.getConversationKey === "function"
      ? ADAPTER.getConversationKey()
      : null;
    if (convKey && registeredConvKey !== convKey && !registrationInFlight.has(convKey)) {
      void registerCurrentConversation("re-enable");
    }
    return false;
  }

  async function syncExperimentalSiteStateFromStorage() {
    if (!experimentalFlag) return true;
    try {
      const cfg = await chrome.storage.local.get([experimentalFlag]);
      applyExperimentalSiteState(cfg?.[experimentalFlag] === true);
    } catch (_) {
      applyExperimentalSiteState(false);
    }
    return isExperimentalSiteActive();
  }

  if (experimentalFlag) {
    try {
      chrome.storage?.onChanged?.addListener((changes, areaName) => {
        if (areaName !== "local" || !changes) return;
        if (!Object.prototype.hasOwnProperty.call(changes, experimentalFlag)) return;
        sawExperimentalStorageChange = true;
        applyExperimentalSiteState(changes[experimentalFlag]?.newValue === true);
      });
    } catch (_) {}
    let initialEnabled = false;
    try {
      const cfg = await chrome.storage.local.get([experimentalFlag]);
      initialEnabled = cfg?.[experimentalFlag] === true;
    } catch (_) {
      initialEnabled = false;
    }
    if (!sawExperimentalStorageChange) {
      experimentalSiteActive = initialEnabled;
      try { ADAPTER.setSiteControlEnabled?.(experimentalSiteActive); } catch (_) {}
      if (!experimentalSiteActive) {
        console.log(`[h2w] ${ADAPTER.name} integration is experimental and disabled`);
      }
    }
  }
  const SPEAKS = window.__H2W_SPEAKS_JSON__ || null;
  const CONTEXT_PRESSURE = globalThis.H2W_CONTEXT_PRESSURE || null;
  const CONVERSATION_HEALTH = globalThis.H2W_CONVERSATION_HEALTH || null;
  const RECOVERY_CONTROLLER = globalThis.H2W_RECOVERY_CONTROLLER || null;
  const BROWSER_PERFORMANCE = globalThis.H2W_BROWSER_PERFORMANCE || null;
  // Bounded, informational UI-pressure meter over the round watchers. Keeps
  // only per-window counters and never influences correctness decisions.
  let uiPressure = BROWSER_PERFORMANCE?.createUiPressureMeter
    ? BROWSER_PERFORMANCE.createUiPressureMeter()
    : null;
  const UI_TICK_DRIFT_FLOOR_MS = 150;
  let conversationHealth = null;
  let contextPressureRecord = null;
  let lastFreshnessProbeAt = 0;
  let lastPageHealthProbeAt = 0;
  const pageHealthStartedAt = Date.now();
  // Fail closed until background confirms the master automation state. The
  // read-only HUD/workspace observers do not depend on these flags.
  let automationEnabled = false;
  // Herdr tool permission cards are decoupled from the Auto continue/handoff
  // switches: whenever the page-side controller is owned and the fail-closed card
  // detector can run, a supported, explicit Herdr tool permission card is accepted
  // automatically. Manual wake/continuation policy must not suppress tool consent.
  let automationRuntimeAvailable = false;
  let hudLabels = {};
  let queuedInsertCount = 0;
  let queuedInsertActionBusy = false;
  let queuedInsertButton = null;
  const QUEUED_INSERT_BUTTON_ID = "h2w-queued-insert-button";
  const QUEUED_INSERT_STYLE_ID = "h2w-queued-insert-style";
  const QUEUED_INSERT_LAST_BATCH_KEY = "h2wQueuedInsertLastBatchV1";
  const QUEUED_INSERT_OWNER_ATTR = "data-h2w-queue-owner";
  const queuedInsertOwnerId = `${H2W_CONTENT_VERSION}:${Date.now().toString(36)}:${Math.random().toString(36).slice(2)}`;
  const HEALTH_STORAGE_KEY = "h2wConversationHealthByConv";
  const CONTEXT_PRESSURE_STORAGE_KEY = "h2wContextPressureByConv";

  if (ADAPTER.name === "chatgpt" || isExperimentalSiteActive()) {
    try { document.documentElement?.setAttribute(QUEUED_INSERT_OWNER_ATTR, queuedInsertOwnerId); } catch (_) {}
  }

  function ownsQueuedInsertSurface() {
    try { return document.documentElement?.getAttribute(QUEUED_INSERT_OWNER_ATTR) === queuedInsertOwnerId; }
    catch (_) { return false; }
  }

  function conversationHasPendingReply() {
    const submitAt = Number(conversationHealth?.last_user_submit_at || 0);
    const endedAt = Number(conversationHealth?.last_turn_end_at || 0);
    return submitAt > 0 && submitAt > endedAt;
  }

  function runtimeAlive() {
    try { return !!chrome.runtime?.id; } catch { return false; }
  }
  function usesOperationalHud() {
    return ADAPTER.policy?.operationalHud === true;
  }
  function sendBg(msg) {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(msg, (resp) => {
          if (chrome.runtime.lastError || resp === undefined) resolve(null);
          else resolve(resp);
        });
      } catch (e) { resolve(null); }
    });
  }

  function classifyBgMessageFailure(message = "") {
    const text = String(message || "").toLowerCase();
    if (!runtimeAlive() || text.includes("extension context invalidated")) {
      return "extension-context-invalidated";
    }
    if (text.includes("receiving end does not exist")
      || text.includes("message port closed")
      || text.includes("could not establish connection")) {
      return "background-unavailable";
    }
    return "background-message-failed";
  }

  // Queue mutations need structured transport failures. Keep sendBg()'s older
  // null-on-failure contract for recovery/register callers that depend on it.
  function sendBgResult(msg) {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(msg, (resp) => {
          const lastError = chrome.runtime.lastError;
          if (lastError) {
            resolve({ ok: false, error: classifyBgMessageFailure(lastError.message) });
            return;
          }
          if (resp === undefined) {
            resolve({ ok: false, error: "background-no-response" });
            return;
          }
          resolve(resp);
        });
      } catch (error) {
        resolve({ ok: false, error: classifyBgMessageFailure(error?.message) });
      }
    });
  }
  async function refreshAutomationState() {
    const state = await sendBg({ type: "h2w_automation_state", convKey: ADAPTER.getConversationKey() });
    if (!state?.ok) {
      automationEnabled = false;
      automationRuntimeAvailable = false;
      return false;
    }
    automationRuntimeAvailable = state.runtime_available !== false;
    automationEnabled = state.enabled === true;
    hudLabels = state.labels || hudLabels;
    updateQueuedInsertButton();
    return automationEnabled;
  }
  const wait = (ms) => new Promise((r) => {
    let settled = false;
    const done = () => { if (!settled) { settled = true; r(); } };
    setTimeout(done, ms);
    if (typeof document !== "undefined" && document.hidden && runtimeAlive()) {
      try {
        chrome.runtime.sendMessage(
          { type: "h2w_sleep", ms: Math.min(Math.max(0, Number(ms) || 0), 10000) },
          (resp) => {
            void chrome.runtime?.lastError;
            if (resp?.slept === true) done();
          },
        );
      } catch (_) {}
    }
  });
  const normText = (s) => String(s || "").replace(/\s+/g, " ").trim();

  function markConversationState(record) {
    conversationHealth = record;
    if (record?.convKey) void persistConversationHealth(record);
    return record;
  }

  function markAssistantProgressIfActive(at = Date.now()) {
    if (!conversationHealth || !CONVERSATION_HEALTH) return;
    const currentTurnOpen = Number(conversationHealth.last_user_submit_at || 0) > 0
      && Number(conversationHealth.last_turn_end_at || 0) < Number(conversationHealth.last_user_submit_at || 0);
    if (currentTurnOpen || [
      CONVERSATION_HEALTH.CONVERSATION_STATES.REPLY_WAITING,
      CONVERSATION_HEALTH.CONVERSATION_STATES.REPLY_SUSPECT,
      CONVERSATION_HEALTH.CONVERSATION_STATES.RECOVERY_MESSAGE_SENT,
    ].includes(conversationHealth.state)) {
      markConversationState(CONVERSATION_HEALTH.markAssistantProgress(conversationHealth, at));
    }
  }

  function markObservedTurnEnded(at = Date.now()) {
    if (!conversationHealth || !CONVERSATION_HEALTH) return;
    markConversationState(CONVERSATION_HEALTH.markTurnEnded(conversationHealth, at));
  }

  async function loadConversationHealth(convKey) {
    if (!CONVERSATION_HEALTH || !convKey) return null;
    try {
      const stored = await chrome.storage.local.get([HEALTH_STORAGE_KEY]);
      const map = stored?.[HEALTH_STORAGE_KEY] || {};
      const existing = map?.[convKey];
      if (existing && existing.convKey === convKey) return existing;
    } catch (_) { /* fresh record below */ }
    return CONVERSATION_HEALTH.createConversationHealth(convKey);
  }

  let conversationHealthPersistChain = Promise.resolve();

  async function persistConversationHealth(record) {
    if (!record?.convKey || !runtimeAlive()) return false;
    const snapshot = { ...record };
    const write = async () => {
      try {
        const stored = await chrome.storage.local.get([HEALTH_STORAGE_KEY]);
        const map = { ...(stored?.[HEALTH_STORAGE_KEY] || {}), [snapshot.convKey]: snapshot };
        const entries = Object.entries(map);
        if (entries.length > 20) {
          entries.sort((a, b) => {
            const at = a[1]?.last_turn_end_at || a[1]?.last_user_submit_at || a[1]?.last_reload_at || 0;
            const bt = b[1]?.last_turn_end_at || b[1]?.last_user_submit_at || b[1]?.last_reload_at || 0;
            return bt - at;
          });
          for (const [key] of entries.slice(20)) delete map[key];
        }
        await chrome.storage.local.set({ [HEALTH_STORAGE_KEY]: map });
        return true;
      } catch (_) {
        return false;
      }
    };
    const queued = conversationHealthPersistChain.then(write, write);
    conversationHealthPersistChain = queued.then(() => undefined, () => undefined);
    return queued;
  }

  async function reloadAfterPersistingConversationState() {
    // Recovery budgets must survive the reload that consumes them. The normal
    // state writer remains fire-and-forget for hot-path updates, but its writes
    // are serialized so this final barrier cannot be overwritten by an older
    // record after navigation starts.
    if (!conversationHealth?.convKey || !RECOVERY_CONTROLLER?.runAfterDurablePersistence) return false;
    return RECOVERY_CONTROLLER.runAfterDurablePersistence({
      persist: () => persistConversationHealth(conversationHealth),
      action: () => location.reload(),
      waitMs: 150,
      waitFn: wait,
    });
  }

  async function ensureConversationHealth(convKey = ADAPTER.getConversationKey()) {
    if (!CONVERSATION_HEALTH || !convKey) return null;
    if (conversationHealth?.convKey === convKey) return conversationHealth;
    return markConversationState(await loadConversationHealth(convKey));
  }

  async function loadContextPressure(convKey) {
    if (!CONTEXT_PRESSURE || !convKey) return null;
    try {
      const stored = await chrome.storage.local.get([CONTEXT_PRESSURE_STORAGE_KEY]);
      const existing = stored?.[CONTEXT_PRESSURE_STORAGE_KEY]?.[convKey];
      if (existing?.convKey === convKey) return existing;
    } catch (_) {}
    return CONTEXT_PRESSURE.emptyContextRecord(convKey);
  }

  async function persistContextPressure(record) {
    if (!record?.convKey || !runtimeAlive() || !CONTEXT_PRESSURE) return;
    try {
      const stored = await chrome.storage.local.get([CONTEXT_PRESSURE_STORAGE_KEY]);
      const map = { ...(stored?.[CONTEXT_PRESSURE_STORAGE_KEY] || {}), [record.convKey]: record };
      const entries = Object.entries(map);
      if (entries.length > 20) {
        entries.sort((a, b) => Number(b[1]?.updated_at || 0) - Number(a[1]?.updated_at || 0));
        for (const [key] of entries.slice(20)) delete map[key];
      }
      await chrome.storage.local.set({ [CONTEXT_PRESSURE_STORAGE_KEY]: map });
    } catch (_) {}
  }

  // ---- ChatGPT user-turn selectors ----
  // ChatGPT (2026-10) stopped rendering [data-message-author-role="user"]; a
  // user turn is now div[data-user-message-bubble="true"] whose text lives in
  // an inner .whitespace-pre-wrap node. The legacy attribute stays the primary
  // selector; a bubble only counts as a user turn when no legacy author-role
  // node already covers it, so mixed DOMs never double-count a turn.
  const LEGACY_USER_TURN_SELECTOR = '[data-message-author-role="user"]';
  const USER_BUBBLE_SELECTOR = '[data-user-message-bubble="true"]';
  const USER_BUBBLE_TEXT_SELECTOR = ".whitespace-pre-wrap";
  function userBubbleCoveredByLegacyRole(el) {
    try {
      return Boolean(el?.closest?.("[data-message-author-role]") || el?.querySelector?.(LEGACY_USER_TURN_SELECTOR));
    } catch (_) {
      return false;
    }
  }
  function conversationTurnRole(el) {
    const authored = el?.getAttribute?.("data-message-author-role");
    if (authored) return authored;
    if (el?.matches?.(USER_BUBBLE_SELECTOR) && !userBubbleCoveredByLegacyRole(el)) return "user";
    return null;
  }
  function userTurnTextRoot(el) {
    if (!el?.matches?.(USER_BUBBLE_SELECTOR)) return el;
    return el.querySelector?.(USER_BUBBLE_TEXT_SELECTOR) || el;
  }
  function conversationTurnNodesForRole(role) {
    if (role !== "user") return [...document.querySelectorAll(`[data-message-author-role="${role}"]`)];
    return [...document.querySelectorAll(`${LEGACY_USER_TURN_SELECTOR}, ${USER_BUBBLE_SELECTOR}`)]
      .filter((el) => conversationTurnRole(el) === "user");
  }

  function observedConversationTurns() {
    if (!CONTEXT_PRESSURE) return [];
    const observations = [];
    const nodes = [...document.querySelectorAll(
      `[data-message-author-role="user"], [data-message-author-role="assistant"], ${USER_BUBBLE_SELECTOR}`,
    )];
    for (const el of nodes) {
      const role = conversationTurnRole(el);
      const textRoot = userTurnTextRoot(el);
      const text = String(textRoot?.innerText || textRoot?.textContent || "").trim();
      if (!text || (role !== "user" && role !== "assistant")) continue;
      const turn = el.closest("[data-turn-id]");
      const message = el.closest("[data-message-id]");
      const stableId = turn?.getAttribute("data-turn-id")
        || el.getAttribute("data-turn-id")
        || message?.getAttribute("data-message-id")
        || el.getAttribute("data-message-id")
        || `observed:${CONTEXT_PRESSURE.textFingerprint(text)}`;
      observations.push({ id: `${stableId}:${role}`, role, text });
    }
    return observations;
  }

  function observedConversationMessageFloor() {
    if (ADAPTER.name !== "chatgpt") return 0;
    let floor = 0;
    for (const el of document.querySelectorAll('[data-testid^="conversation-turn-"]')) {
      const value = String(el.getAttribute("data-testid") || "");
      const match = /^conversation-turn-(\d+)$/.exec(value);
      if (!match) continue;
      floor = Math.max(floor, Number(match[1]) + 1);
    }
    return floor;
  }

  // ---- Settled-turn helpers: reuse the just-settled user/assistant turn for
  // context pressure instead of rescanning the full conversation DOM. ----
  function settledTurnIdForElement(el) {
    if (!el) return null;
    try {
      const turn = el.closest("[data-turn-id]");
      const message = el.closest("[data-message-id]");
      const virtualTurn = el.closest('[data-testid^="conversation-turn-"]');
      return turn?.getAttribute("data-turn-id")
        || el.getAttribute("data-turn-id")
        || message?.getAttribute("data-message-id")
        || el.getAttribute("data-message-id")
        || virtualTurn?.getAttribute("data-testid")
        || null;
    } catch (_) { return null; }
  }
  function settledTurnObservation(role, text, el) {
    const normalized = String(text || "").trim();
    if (role !== "user" && role !== "assistant") return null;
    if (!normalized) return null;
    const stableId = settledTurnIdForElement(el)
      || `settled:${CONTEXT_PRESSURE.textFingerprint(normalized)}`;
    return { id: `${stableId}:${role}`, role, text: normalized };
  }
  function settledTurnVirtualFloor(el) {
    if (!el || ADAPTER.name !== "chatgpt") return 0;
    try {
      const container = el.closest('[data-testid^="conversation-turn-"]') || el;
      const match = /^conversation-turn-(\d+)$/.exec(String(container.getAttribute("data-testid") || ""));
      return match ? Number(match[1]) + 1 : 0;
    } catch (_) { return 0; }
  }
  async function updateContextPressureFromSettledTurns(userText, assistantText, { userEl, assistantEl } = {}) {
    if (!CONTEXT_PRESSURE) return null;
    const convKey = ADAPTER.getConversationKey();
    if (!convKey) return null;
    if (contextPressureRecord?.convKey !== convKey) {
      contextPressureRecord = await loadContextPressure(convKey);
    }
    const observations = [
      settledTurnObservation("user", userText, userEl),
      settledTurnObservation("assistant", assistantText, assistantEl),
    ].filter(Boolean);
    const floor = settledTurnVirtualFloor(assistantEl) || settledTurnVirtualFloor(userEl);
    if (observations.length || floor > 0) {
      contextPressureRecord = CONTEXT_PRESSURE.mergeSettledTurns(
        contextPressureRecord,
        observations,
        floor,
      );
    }
    await persistContextPressure(contextPressureRecord);
    return CONTEXT_PRESSURE.summarizeContextRecord(contextPressureRecord);
  }

  async function updateContextPressure() {
    if (!CONTEXT_PRESSURE) return null;
    const convKey = ADAPTER.getConversationKey();
    if (!convKey) return null;
    if (contextPressureRecord?.convKey !== convKey) {
      contextPressureRecord = await loadContextPressure(convKey);
    }
    contextPressureRecord = CONTEXT_PRESSURE.mergeObservedTurns(contextPressureRecord, observedConversationTurns());
    const messageFloor = observedConversationMessageFloor();
    if (messageFloor > 0) {
      contextPressureRecord = CONTEXT_PRESSURE.mergeMessageCountFloor(
        contextPressureRecord,
        messageFloor,
        "chatgpt_virtual_turn_index",
      );
    }
    await persistContextPressure(contextPressureRecord);
    return CONTEXT_PRESSURE.summarizeContextRecord(contextPressureRecord);
  }

  // ---- MAIN-world insertion for contenteditable sites ----
  function activeActuationGuard() {
    return typeof globalThis !== "undefined"
      ? (globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ || null)
      : null;
  }
  async function verifyActiveActuationGuard(options = null) {
    const guard = activeActuationGuard();
    if (!guard) return { ok: true, guard: null };
    if (guard.identityInvalidated) {
      return {
        ok: false,
        guard,
        kind: guard.failureKind || "mismatch",
        reason: guard.failureReason || "browser_dispatch_account_mismatch",
      };
    }
    if (typeof guard.verify === "function") {
      const check = await guard.verify(options);
      if (!check?.ok) return { ...check, guard };
    }
    return { ok: true, guard };
  }
  function activeActuationScopePayload(guard) {
    if (!guard) return {};
    const expectedAccountNativeIdentity = typeof guard.getExpectedAccountNativeIdentity === "function"
      ? guard.getExpectedAccountNativeIdentity()
      : (typeof guard.expectedAccountNativeIdentity === "string" ? guard.expectedAccountNativeIdentity : "");
    return {
      ...(guard.expectedSessionRef ? { expectedSessionRef: guard.expectedSessionRef } : {}),
      ...(guard.expectedAccountRef ? { expectedAccountRef: guard.expectedAccountRef } : {}),
      ...(guard.expectedGeneration ? { expectedGeneration: guard.expectedGeneration } : {}),
      ...(guard.expectedConvKey ? { expectedConvKey: guard.expectedConvKey } : {}),
      ...(expectedAccountNativeIdentity ? { expectedAccountNativeIdentity } : {}),
    };
  }
  function noteMainWorldIdentityFailure(guard, errorCode) {
    if (!guard || typeof guard.noteFailure !== "function") return;
    if (errorCode === "account-identity-unavailable") {
      guard.noteFailure({ kind: "unavailable", reason: "browser_dispatch_account_unavailable" });
    } else if (errorCode === "account-identity-mismatch"
        || errorCode === "session-identity-mismatch"
        || errorCode === "stale-capability-generation") {
      guard.noteFailure({
        kind: "mismatch",
        reason: errorCode === "stale-capability-generation"
          ? "browser_dispatch_generation_mismatch"
          : "browser_dispatch_account_mismatch",
      });
    }
  }
  async function insertMainWorld(text, selector, append = false, extraOptions = null) {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) {
      return { ok: false, error: "experimental-site-disabled" };
    }
    const guardCheck = await verifyActiveActuationGuard();
    if (!guardCheck.ok) {
      return { ok: false, error: guardCheck.reason || "account-identity-mismatch" };
    }
    const resp = await new Promise((resolve) => {
      try {
        const msgPayload = {
          type: "h2w_insert_main",
          site: ADAPTER.name,
          convKey: typeof ADAPTER.getConversationKey === "function" ? ADAPTER.getConversationKey() : null,
          text,
          selector,
          append,
          ...activeActuationScopePayload(guardCheck.guard),
        };
        if (extraOptions && typeof extraOptions === "object") {
          if (typeof extraOptions.expectedDraftText === "string") {
            msgPayload.expectedDraftText = extraOptions.expectedDraftText;
          }
          if (typeof extraOptions.expectedConvKey === "string"
              && extraOptions.expectedConvKey
              && !msgPayload.expectedConvKey) {
            msgPayload.expectedConvKey = extraOptions.expectedConvKey;
          }
        }
        chrome.runtime.sendMessage(msgPayload, (resp) => {
          if (chrome.runtime.lastError || !resp) resolve({ ok: false, error: "no-response" });
          else resolve(resp);
        });
      } catch (e) { resolve({ ok: false, error: String(e) }); }
    });
    if (resp?.ok !== true) noteMainWorldIdentityFailure(guardCheck.guard, resp?.error);
    return resp;
  }
  async function submitMainWorld(selector) {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) {
      return { ok: false, error: "experimental-site-disabled" };
    }
    const guardCheck = await verifyActiveActuationGuard();
    if (!guardCheck.ok) {
      return { ok: false, error: guardCheck.reason || "account-identity-mismatch" };
    }
    const resp = await new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage({
          type: "h2w_submit_main",
          site: ADAPTER.name,
          convKey: typeof ADAPTER.getConversationKey === "function" ? ADAPTER.getConversationKey() : null,
          selector,
          ...activeActuationScopePayload(guardCheck.guard),
        }, (resp) => {
          if (chrome.runtime.lastError || !resp) resolve({ ok: false, error: "no-response" });
          else resolve(resp);
        });
      } catch (e) { resolve({ ok: false, error: String(e) }); }
    });
    if (resp?.ok !== true) noteMainWorldIdentityFailure(guardCheck.guard, resp?.error);
    return resp;
  }
  function mainWorldCommitted(text) {
    const el = ADAPTER.getInputEl();
    if (!el) return false;
    if (ADAPTER.policy?.exactComposerMatch === true) {
      const canonical = typeof canonicalAcceptanceText === "function" ? canonicalAcceptanceText : normText;
      const wanted = canonical(text);
      return Boolean(wanted) && canonical(el.innerText || el.textContent || "") === wanted;
    }
    // ProseMirror splits newlines into paragraphs, so compare normalized text.
    const target = normText(text);
    if (normText(el.innerText || el.textContent).includes(target)) return true;
    return normText(extractDomNodeTextWithHttpLinks(el)).includes(target);
  }
  async function ensureCommitted(text, maxAttempts = 3, insertOptions = null) {
    for (let attempt = 0; attempt < maxAttempts; attempt++) {
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!(await verifyActiveActuationGuard()).ok) return false;
      if (ADAPTER.policy?.exactComposerMatch === true && attempt === 0) {
        if (ADAPTER.inputHasContent()) {
          if (insertOptions?.commitMeta) insertOptions.commitMeta.inserted = false;
          return false;
        }
      } else if (attempt === 0 && insertOptions?.rejectPreExisting === true) {
        const hasPreExisting = typeof ADAPTER.getComposerTextWithoutAppPills === "function"
          ? ADAPTER.getComposerTextWithoutAppPills() !== ""
          : ADAPTER.inputHasContent();
        if (hasPreExisting) {
          if (insertOptions?.commitMeta) insertOptions.commitMeta.inserted = false;
          return false;
        }
      } else if (mainWorldCommitted(text)) {
        if (attempt === 0 && insertOptions?.commitMeta) {
          insertOptions.commitMeta.inserted = false;
        }
        return true;
      }
      if (attempt > 0) console.warn(`[h2w] insertion attempt ${attempt + 1}: "${text.slice(0, 30)}..."`);
      const selector = ADAPTER.getWatchMainWorldSelector();
      if (!selector) return false;
      const r = await insertMainWorld(text, selector, false, insertOptions);
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!(await verifyActiveActuationGuard()).ok) return false;
      if (!r.ok) return false;
      if (insertOptions?.commitMeta) insertOptions.commitMeta.inserted = true;
      for (let i = 0; i < 10; i++) {
        await wait(200);
        if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
        if (!(await verifyActiveActuationGuard()).ok) return false;
        if (mainWorldCommitted(text)) return true;
      }
    }
    return mainWorldCommitted(text);
  }

  async function ensureAppendedCommitted(text) {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (!(await verifyActiveActuationGuard()).ok) return false;
    if (mainWorldCommitted(text)) return true;
    const selector = ADAPTER.getWatchMainWorldSelector();
    if (!selector) return false;
    const result = await insertMainWorld(text, selector, true);
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (!(await verifyActiveActuationGuard()).ok) return false;
    if (!result.ok) return false;
    for (let i = 0; i < 10; i += 1) {
      await wait(100);
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!(await verifyActiveActuationGuard()).ok) return false;
      if (mainWorldCommitted(text)) return true;
    }
    return mainWorldCommitted(text);
  }

  async function ensureTextAfterComposerAppSelection(text) {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (!(await verifyActiveActuationGuard()).ok) return false;
    const selector = ADAPTER.getWatchMainWorldSelector();
    if (!selector) return false;
    // Keep the provider-owned app pill. Replacing the composer value after
    // selection removes the pill, so append through the editor path.
    const result = await insertMainWorld(` ${text}`, selector, true);
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (!(await verifyActiveActuationGuard()).ok) return false;
    if (!result.ok) return false;
    for (let i = 0; i < 10; i += 1) {
      await wait(100);
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!(await verifyActiveActuationGuard()).ok) return false;
      if (mainWorldCommitted(text)) return true;
    }
    return mainWorldCommitted(text);
  }

  function isHerdrWakeComposerText(text) {
    const t = normText(text);
    return t.length > 0 && /^herdr workspace\b/i.test(t);
  }
  function composerTextRaw() {
    const el = ADAPTER.getInputEl();
    if (!el) return "";
    if (el.value != null && el.tagName !== "DIV") return String(el.value);
    return String(el.innerText || el.textContent || "");
  }
  function composerModelVisibleSample() {
    const el = ADAPTER.getInputEl();
    if (!el) return { text: "", mentions: [] };
    if (ADAPTER.name === "chatgpt" && BROWSER_PERFORMANCE?.sampleChatGptModelMessageText) {
      const sample = BROWSER_PERFORMANCE.sampleChatGptModelMessageText(el);
      return {
        text: String(sample?.text || "").trim(),
        mentions: Array.isArray(sample?.app_mentions) ? sample.app_mentions : [],
      };
    }
    return { text: composerTextRaw().trim(), mentions: [] };
  }
  function composerModelVisibleText() {
    return composerModelVisibleSample().text;
  }
  // A Herdr App mention (by provider name or the chip's own label) is dropped
  // from the source-turn text sent to the Runtime: the Runtime digest drops
  // `@herdr` / `@herdr-mcp` / `@herdr_mcp` anyway, while a chip rendered under
  // another name or label would otherwise never match current_user_message
  // (#754). Other Apps keep their `@name` form.
  function isHerdrAppMention(mention) {
    const names = new Set(["herdr", "herdr-mcp", "herdr_mcp"]);
    let registered = "";
    try { registered = normalizeHerdrMentionAlias(registeredHerdrAppKeyword || "").toLowerCase(); } catch (_) {}
    if (registered) names.add(registered);
    return [mention?.name, mention?.label].some((value) => names.has(
      normalizeHerdrMentionAlias(value || "").toLowerCase(),
    ));
  }
  function composerNorm() { return normText(composerTextRaw()); }
  function composerHasSameWake(text) {
    const curRaw = typeof ADAPTER.getComposerTextWithoutAppPills === "function"
      ? ADAPTER.getComposerTextWithoutAppPills()
      : composerTextRaw();
    const canonical = typeof canonicalAcceptanceText === "function" ? canonicalAcceptanceText : normText;
    const cur = canonical(curRaw);
    const n = canonical(text);
    if (!cur || !n) return false;
    return cur === n;
  }
  function isExtensionStaleComposer(curNorm) {
    if (!curNorm) return false;
    if (isHerdrWakeComposerText(curNorm)) return true;
    if (lastFailedWakeNorm && curNorm === lastFailedWakeNorm) return true;
    return false;
  }
  async function clearComposer(expectedDraftText = null) {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return;
    if (!(await verifyActiveActuationGuard()).ok) return;
    if (ADAPTER.needsMainWorldInsert) {
      const selector = ADAPTER.getWatchMainWorldSelector();
      const extraOptions = typeof expectedDraftText === "string" && expectedDraftText.trim() !== ""
        ? { expectedDraftText }
        : null;
      if (selector) await insertMainWorld("", selector, false, extraOptions);
      return;
    }
    const el = ADAPTER.getInputEl();
    if (!el) return;
    if (el.tagName === "TEXTAREA" || el.tagName === "INPUT") {
      const proto = el.tagName === "TEXTAREA" ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
      const setter = Object.getOwnPropertyDescriptor(proto, "value").set;
      setter.call(el, "");
      el.dispatchEvent(new Event("input", { bubbles: true }));
    }
  }

  function removeQueuedInsertButton() {
    if (queuedInsertButton?.isConnected) queuedInsertButton.remove();
    queuedInsertButton = null;
  }

  function removeStaleQueuedInsertButtons() {
    for (const button of document.querySelectorAll(`#${QUEUED_INSERT_BUTTON_ID}`)) {
      if (button !== queuedInsertButton) button.remove();
    }
  }

  function ensureQueuedInsertStyle() {
    if (document.getElementById(QUEUED_INSERT_STYLE_ID)) return;
    const style = document.createElement("style");
    style.id = QUEUED_INSERT_STYLE_ID;
    style.textContent = `
      #${QUEUED_INSERT_BUTTON_ID} {
        align-items: center;
        background: color-mix(in srgb, currentColor 8%, transparent);
        border: 0;
        border-radius: 999px;
        color: inherit;
        cursor: pointer;
        display: inline-flex;
        flex: 0 0 auto;
        font: inherit;
        font-size: 12px;
        font-weight: 600;
        height: 32px;
        justify-content: center;
        line-height: 1;
        margin-inline-end: 6px;
        min-width: 42px;
        opacity: .78;
        padding: 0 9px;
        white-space: nowrap;
      }
      #${QUEUED_INSERT_BUTTON_ID}:hover { opacity: 1; }
      #${QUEUED_INSERT_BUTTON_ID}[data-count]:not([data-count="0"]) {
        box-shadow: inset 0 0 0 1px color-mix(in srgb, currentColor 22%, transparent);
        opacity: 1;
      }
      #${QUEUED_INSERT_BUTTON_ID}[aria-disabled="true"] { cursor: wait; opacity: .45; }
    `;
    (document.head || document.documentElement).appendChild(style);
  }

  function updateQueuedInsertButton() {
    const button = queuedInsertButton;
    if (!button) return;
    const base = hudText("queue_insert", null, "Queue");
    button.textContent = queuedInsertCount > 0
      ? hudText("queue_insert_count", { count: queuedInsertCount }, `${base} · ${queuedInsertCount}`)
      : base;
    button.dataset.count = String(queuedInsertCount);
    button.disabled = queuedInsertActionBusy;
    button.setAttribute("aria-disabled", String(queuedInsertActionBusy));
    button.setAttribute("aria-label", hudText("queue_insert_hint", null,
      "Queue this message without interrupting the current reply."));
    button.title = hudText("queue_insert_hint", null,
      "Queue this message without interrupting the current reply. Right-click to clear the queue.");
  }

  function queuedInsertFailureText(error) {
    const code = String(error || "background-no-response");
    if (code === "extension-context-invalidated") {
      return hudText("queue_extension_reloaded", null,
        "Herdr was updated. Reload this ChatGPT tab before queueing another message.");
    }
    if (["background-unavailable", "background-no-response", "background-message-failed"].includes(code)) {
      return hudText("queue_background_unavailable", null,
        "Herdr background is unavailable. Reload this ChatGPT tab and try again.");
    }
    if (code === "queue-storage-unavailable") {
      return hudText("queue_storage_unavailable", null,
        "Queue storage is temporarily unavailable. The message was not queued; try again.");
    }
    return hudText("queue_failed", { error: code }, `Queue failed: ${code}`);
  }

  async function refreshQueuedInsertStatus() {
    if (ADAPTER.name !== "chatgpt" || !chatGptConversationId()) {
      queuedInsertCount = 0;
      removeQueuedInsertButton();
      return null;
    }
    const convKey = ADAPTER.getConversationKey();
    const response = await sendBgResult({ type: "h2w_queue_status", convKey });
    if (convKey !== ADAPTER.getConversationKey()) return response;
    if (response?.ok) queuedInsertCount = Math.max(0, Number(response.status?.count) || 0);
    if (response?.error === "extension-context-invalidated") {
      removeQueuedInsertButton();
      return response;
    }
    ensureQueuedInsertButton();
    updateQueuedInsertButton();
    return response;
  }

  async function queueCurrentComposerMessage() {
    if (queuedInsertActionBusy || ADAPTER.name !== "chatgpt") return;
    const convKey = ADAPTER.getConversationKey();
    if (!chatGptConversationId() || !convKey) return;
    const text = String(
      typeof ADAPTER.getComposerTextWithoutAppPills === "function"
        ? ADAPTER.getComposerTextWithoutAppPills()
        : composerTextRaw(),
    ).trim();
    if (!text) {
      if (queuedInsertCount <= 0) {
        showHudToast(hudText("queue_need_message", null, "Type a message before queueing it."));
        return;
      }
      queuedInsertActionBusy = true;
      updateQueuedInsertButton();
      try {
        const result = await sendBgResult({ type: "h2w_queue_flush", convKey, reason: "button-retry" });
        if (result?.delivered) {
          queuedInsertCount = Math.max(0, Number(result.status?.count) || 0);
          showHudToast(hudText("queue_sent", null, "Queued message sent."), "ok");
        } else if (result?.ok === false && result?.error) {
          showHudToast(queuedInsertFailureText(result.error), "err");
        } else {
          showHudToast(hudText("queue_waiting", { count: queuedInsertCount }, `Queued: ${queuedInsertCount}`));
        }
      } finally {
        queuedInsertActionBusy = false;
        updateQueuedInsertButton();
      }
      return;
    }

    const selectedAppsBeforeQueue = typeof ADAPTER.getSelectedComposerApps === "function"
      ? ADAPTER.getSelectedComposerApps()
      : [];
    queuedInsertActionBusy = true;
    updateQueuedInsertButton();
    try {
      const queued = await sendBgResult({ type: "h2w_queue_insert", convKey, text });
      if (!queued?.ok) {
        const key = queued?.error === "queue-full" ? "queue_full" : "queue_failed";
        if (key === "queue_full") showHudToast(hudText(key), "err");
        else showHudToast(queuedInsertFailureText(queued?.error), "err");
        if (queued?.error === "extension-context-invalidated") removeQueuedInsertButton();
        return;
      }
      queuedInsertCount = Math.max(0, Number(queued.status?.count) || queuedInsertCount + 1);
      updateQueuedInsertButton();

      // Persistence succeeds before clearing the composer. App pills are
      // provider-owned attachment state, not draft text, so exclude them from
      // the draft race check and restore the exact selected apps after clearing.
      const queuedDraftText = typeof ADAPTER.getComposerTextWithoutAppPills === "function"
        ? normText(ADAPTER.getComposerTextWithoutAppPills())
        : composerNorm();
      if (queuedDraftText !== normText(text)) {
        showHudToast(hudText("queue_added_draft_changed", { count: queuedInsertCount },
          `Queued (${queuedInsertCount}); the composer changed, so it was left untouched.`), "ok");
        return;
      }
      await clearComposer();
      const queuedComposerTextCleared = () => {
        if (typeof ADAPTER.getComposerTextWithoutAppPills === "function") {
          return normText(ADAPTER.getComposerTextWithoutAppPills()) === "";
        }
        return composerNorm() === "";
      };
      for (let i = 0; i < 8 && !queuedComposerTextCleared(); i += 1) await wait(75);
      if (!queuedComposerTextCleared()) {
        showHudToast(hudText("queue_added_clear_failed", { count: queuedInsertCount },
          `Queued (${queuedInsertCount}), but the composer could not be cleared.`), "err");
        return;
      }
      if (selectedAppsBeforeQueue.length > 0) {
        const restoredApps = await ensureRequiredComposerApps(selectedAppsBeforeQueue);
        if (!restoredApps.ok) {
          showHudToast(hudText("queue_app_restore_failed", { count: queuedInsertCount },
            `Queued (${queuedInsertCount}), but the selected ChatGPT App could not be restored.`), "err");
          return;
        }
      }

      if (isTurnInProgress()) {
        showHudToast(hudText("queue_added", { count: queuedInsertCount }, `Queued: ${queuedInsertCount}`), "ok");
        return;
      }
      const flushed = await sendBgResult({ type: "h2w_queue_flush", convKey, reason: "enqueue-idle" });
      if (flushed?.delivered) {
        queuedInsertCount = Math.max(0, Number(flushed.status?.count) || 0);
        showHudToast(hudText("queue_sent", null, "Queued message sent."), "ok");
      } else {
        showHudToast(hudText("queue_added", { count: queuedInsertCount }, `Queued: ${queuedInsertCount}`), "ok");
      }
    } finally {
      queuedInsertActionBusy = false;
      updateQueuedInsertButton();
    }
  }

  async function clearQueuedInsertMessages() {
    if (queuedInsertActionBusy || queuedInsertCount <= 0) return;
    const convKey = ADAPTER.getConversationKey();
    const question = hudText("queue_clear_confirm", { count: queuedInsertCount },
      `Clear ${queuedInsertCount} queued message(s)?`);
    if (!globalThis.confirm(question)) return;
    queuedInsertActionBusy = true;
    updateQueuedInsertButton();
    try {
      const response = await sendBgResult({ type: "h2w_queue_clear", convKey });
      if (response?.ok) {
        queuedInsertCount = 0;
        showHudToast(hudText("queue_cleared", null, "Queue cleared."), "ok");
      } else {
        showHudToast(queuedInsertFailureText(response?.error), "err");
        if (response?.error === "extension-context-invalidated") removeQueuedInsertButton();
      }
    } finally {
      queuedInsertActionBusy = false;
      updateQueuedInsertButton();
    }
  }

  function ensureQueuedInsertButton() {
    // A newly injected content script owns the Queue surface. Older contexts
    // left alive by an extension reload may still have timers, but they must
    // only remove their own stale node and must never create a second button.
    if (!runtimeAlive() || !ownsQueuedInsertSurface()) {
      removeQueuedInsertButton();
      return null;
    }
    if (ADAPTER.name !== "chatgpt" || !chatGptConversationId()) {
      removeQueuedInsertButton();
      return null;
    }
    ensureQueuedInsertStyle();
    const anchor = typeof ADAPTER.getComposerActionAnchor === "function"
      ? ADAPTER.getComposerActionAnchor()
      : findSendButton();
    const parent = anchor?.parentElement;
    if (!anchor || !parent) return queuedInsertButton;
    if (!queuedInsertButton || !queuedInsertButton.isConnected) {
      removeStaleQueuedInsertButtons();
      queuedInsertButton = document.createElement("button");
      queuedInsertButton.id = QUEUED_INSERT_BUTTON_ID;
      queuedInsertButton.dataset.h2wQueueOwner = queuedInsertOwnerId;
      queuedInsertButton.type = "button";
      queuedInsertButton.addEventListener("click", (event) => {
        event.preventDefault();
        event.stopPropagation();
        void queueCurrentComposerMessage();
      });
      queuedInsertButton.addEventListener("contextmenu", (event) => {
        event.preventDefault();
        event.stopPropagation();
        void clearQueuedInsertMessages();
      });
    } else {
      removeStaleQueuedInsertButtons();
    }
    if (queuedInsertButton.parentElement !== parent || queuedInsertButton.nextSibling !== anchor) {
      parent.insertBefore(queuedInsertButton, anchor);
    }
    updateQueuedInsertButton();
    return queuedInsertButton;
  }

  function queuedInsertBatchWasDelivered(convKey, batchId) {
    try {
      const row = JSON.parse(sessionStorage.getItem(QUEUED_INSERT_LAST_BATCH_KEY) || "null");
      return row?.convKey === convKey && row?.batch_id === batchId;
    } catch (_) {
      return false;
    }
  }

  function rememberQueuedInsertBatch(convKey, batchId) {
    try {
      sessionStorage.setItem(QUEUED_INSERT_LAST_BATCH_KEY, JSON.stringify({ convKey, batch_id: batchId, at: Date.now() }));
    } catch (_) {}
  }

  function elementVisible(el) {
    if (typeof ADAPTER.elementVisible === "function") return ADAPTER.elementVisible(el);
    return !!(el && el.offsetParent);
  }

  function sendButtonReady(btn) {
    if (!btn || !elementVisible(btn)) return false;
    if (btn.disabled) return false;
    if (btn.getAttribute("aria-disabled") === "true") return false;
    if (btn.getAttribute("data-disabled") === "true") return false;
    return true;
  }

  function isSendButton(btn) {
    if (!sendButtonReady(btn)) return false;
    const blob = [
      btn.getAttribute("data-testid") || "",
      btn.getAttribute("aria-label") || "",
      btn.innerText || "",
      btn.getAttribute("type") || "",
    ].filter(Boolean).join(" ");
    if (/stop|interrupt|停止|中断|中斷|中止|generating|生成中|streaming|cancel|voice/i.test(blob)) return false;
    if (ADAPTER.policy?.boundedSubmitPrimitive === "click" && typeof ADAPTER.isSendButton === "function") {
      return Boolean(ADAPTER.isSendButton(btn));
    }
    return /send|发送|傳送|發送|submit|提交|prompt/i.test(blob)
      || /send-button|chat-input-send|composer-send|chat-submit/i.test(blob);
  }

  function findSendButton() {
    const list = typeof ADAPTER.getSendButtonCandidates === "function"
      ? ADAPTER.getSendButtonCandidates()
      : [];
    if (!list.length && typeof ADAPTER.getSendButton === "function") {
      const one = ADAPTER.getSendButton();
      if (one) list.push(one);
    }
    for (const btn of list) {
      if (isSendButton(btn)) return btn;
    }
    return null;
  }

  function dispatchEnterSubmit(el) {
    if (!el) return;
    el.focus();
    for (const type of ["keydown", "keypress", "keyup"]) {
      el.dispatchEvent(new KeyboardEvent(type, {
        key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true,
      }));
    }
  }

  async function waitForComposerIdle(maxMs = 12000) {
    const t0 = Date.now();
    while (Date.now() - t0 < maxMs) {
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!isComposerGenerating()) return true;
      await wait(300);
    }
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    return !isComposerGenerating();
  }

  // Remove only the `@<app>` search text this automation typed, and wait until
  // the editor model is empty so ChatGPT does not persist it as a Project draft.
  async function clearAutomationSearch(app) {
    const guard = typeof globalThis !== "undefined" ? (globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ || null) : null;
    if (guard?.identityInvalidated) return;
    if (guard && typeof guard.verify === "function") {
      const check = await guard.verify();
      if (!check?.ok) return;
    }
    // The composer was verified empty before typing, so `@<app>` (search) or
    // `<app>` (a consumed suggestion without a recognised pill) is ours.
    const ours = () => {
      const text = ADAPTER.getComposerTextWithoutAppPills().toLowerCase();
      return text === `@${app}` || text === app;
    };
    if (ours()) {
      const expectedNative = guard
        ? (typeof guard.getExpectedAccountNativeIdentity === "function"
          ? guard.getExpectedAccountNativeIdentity()
          : (guard.expectedAccountNativeIdentity || null))
        : null;
      await new Promise((resolve) => {
        try {
          chrome.runtime.sendMessage({
            type: 'h2w_type_trusted_mention',
            site: ADAPTER.name,
            convKey: typeof ADAPTER.getConversationKey === "function" ? ADAPTER.getConversationKey() : null,
            keyword: app,
            mode: 'clear',
            ...(guard?.expectedSessionRef ? { expectedSessionRef: guard.expectedSessionRef } : {}),
            ...(guard?.expectedAccountRef ? { expectedAccountRef: guard.expectedAccountRef } : {}),
            ...(guard?.expectedGeneration ? { expectedGeneration: guard.expectedGeneration } : {}),
            ...(guard?.expectedConvKey ? { expectedConvKey: guard.expectedConvKey } : {}),
            ...(expectedNative ? { expectedAccountNativeIdentity: expectedNative } : {}),
          }, () => {
            void chrome.runtime.lastError;
            resolve();
          });
        } catch (_) { resolve(); }
      });
    }
    if (guard && typeof guard.verify === "function" && !(await guard.verify())?.ok) return;
    if (ADAPTER.getComposerTextWithoutAppPills() !== '' && ours()) await clearComposer();
    const deadline = Date.now() + 1500;
    while (ADAPTER.getComposerTextWithoutAppPills() !== '' && Date.now() < deadline) {
      await wait(100);
      if (guard && typeof guard.verify === "function" && !(await guard.verify())?.ok) return;
    }
    // Give the provider a moment to persist the cleared draft before teardown.
    await wait(300);
  }

  // After a failed submit, clear the composer only when it still holds exactly
  // the message this automation inserted (whitespace-canonical, App pills
  // ignored), so ChatGPT does not persist it as a Project new-chat draft.
  // A user-authored or different draft is never touched.
  async function clearAutomationDraft(message) {
    const guard = typeof globalThis !== "undefined" ? (globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ || null) : null;
    if (guard?.identityInvalidated) return "identity_invalidated";
    if (guard && typeof guard.verify === "function") {
      const check = await guard.verify();
      if (!check?.ok) return "identity_invalidated";
    }
    const canonical = canonicalAcceptanceText;
    const expected = canonical(message);
    const currentText = () => typeof ADAPTER.getComposerTextWithoutAppPills === "function"
      ? ADAPTER.getComposerTextWithoutAppPills()
      : composerTextRaw().trim();
    const ours = () => expected !== "" && canonical(currentText()) === expected;
    if (!ours()) return currentText() === "" ? "empty" : "not_ours";
    const expectedLiveText = ADAPTER.policy?.exactComposerMatch === true ? message : currentText();
    await clearComposer(expectedLiveText);
    const deadline = Date.now() + 1500;
    while (currentText() !== "" && Date.now() < deadline) {
      await wait(100);
      if (guard && typeof guard.verify === "function" && !(await guard.verify())?.ok) {
        return "identity_invalidated";
      }
    }
    await wait(300);
    return currentText() === "" ? "cleared" : "clear_failed";
  }

  async function ensureRequiredComposerApps(requiredApps) {
    const requested = [...new Set((Array.isArray(requiredApps) ? requiredApps : [])
      .map((app) => String(app || '').trim().toLowerCase())
      .filter(Boolean))];
    if (!requested.length) return { ok: true, apps: [] };
    if (ADAPTER.name !== 'chatgpt'
        || typeof ADAPTER.getSelectedComposerApps !== 'function'
        || typeof ADAPTER.getComposerAppCandidates !== 'function'
        || typeof ADAPTER.getComposerTextWithoutAppPills !== 'function'
        || typeof ADAPTER.getWatchMainWorldSelector !== 'function'
        || !ADAPTER.needsMainWorldInsert) {
      return { ok: false, error: 'required-apps-unsupported' };
    }
    const guard = typeof globalThis !== "undefined" ? (globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ || null) : null;
    const verifyAppGuard = async () => {
      if (!guard) return { ok: true };
      if (guard.identityInvalidated) {
        return { ok: false, reason: guard.failureReason || 'browser_dispatch_account_mismatch' };
      }
      return typeof guard.verify === "function" ? guard.verify() : { ok: true };
    };
    const expectedNative = guard
      ? (typeof guard.getExpectedAccountNativeIdentity === "function"
        ? guard.getExpectedAccountNativeIdentity()
        : (guard.expectedAccountNativeIdentity || null))
      : null;
    const scopePayload = guard ? {
      site: ADAPTER.name,
      convKey: typeof ADAPTER.getConversationKey === 'function' ? ADAPTER.getConversationKey() : null,
      ...(guard.expectedSessionRef ? { expectedSessionRef: guard.expectedSessionRef } : {}),
      ...(guard.expectedAccountRef ? { expectedAccountRef: guard.expectedAccountRef } : {}),
      ...(guard.expectedGeneration ? { expectedGeneration: guard.expectedGeneration } : {}),
      ...(guard.expectedConvKey ? { expectedConvKey: guard.expectedConvKey } : {}),
      ...(expectedNative ? { expectedAccountNativeIdentity: expectedNative } : {}),
    } : {};
    for (const app of requested) {
      const preAppCheck = await verifyAppGuard();
      if (!preAppCheck.ok) return { ok: false, error: preAppCheck.reason || 'browser_dispatch_account_mismatch' };
      if (ADAPTER.getSelectedComposerApps().includes(app)) continue;
      // The provider's native @ mention autocomplete is the sole App picker.
      // Preserve existing pills but never overwrite a real composer draft.
      if (ADAPTER.getComposerTextWithoutAppPills() !== '') {
        return { ok: false, error: 'required-app-not-found' };
      }
      let searchInserted = false;
      // ChatGPT only opens native mention suggestions for a focused editor in a
      // focused document. Live 0.1.176 evidence: `@herdr` committed but no
      // suggestion root of any kind appeared. Bring this task tab's window to
      // the foreground once before typing; no other tab is touched.
      if (typeof document.hasFocus === 'function' && !document.hasFocus()) {
        await new Promise((resolve) => {
          try {
            chrome.runtime.sendMessage({ type: 'h2w_focus_own_tab', ...scopePayload }, () => {
              void chrome.runtime.lastError;
              resolve();
            });
          } catch (_) { resolve(); }
        });
        const focusDeadline = Date.now() + 1500;
        while (!document.hasFocus() && Date.now() < focusDeadline) {
          await wait(100);
          const focusCheck = await verifyAppGuard();
          if (!focusCheck.ok) return { ok: false, error: focusCheck.reason || 'browser_dispatch_account_mismatch' };
        }
      }
      const beforeInputFocusCheck = await verifyAppGuard();
      if (!beforeInputFocusCheck.ok) {
        return { ok: false, error: beforeInputFocusCheck.reason || 'browser_dispatch_account_mismatch' };
      }
      try { ADAPTER.getInputEl()?.focus(); } catch (_) {}
      const selector = ADAPTER.getWatchMainWorldSelector();
      // Insert @ then the keyword as separate editor events so ChatGPT can
      // activate and filter its native mention suggestions.
      // Buttons that already match before typing are never suggestion rows.
      const suggestionBaseline = new Set(typeof ADAPTER.getComposerAppSuggestionButtons === 'function'
        ? ADAPTER.getComposerAppSuggestionButtons(app)
        : []);
      // Prefer trusted keystrokes (DEV only): ChatGPT opens its native mention
      // picker only for real key input. Fall back to editor insertion when the
      // trusted path is unavailable (store builds).
      const trusted = selector && ADAPTER.getSelectedComposerApps().length === 0
        ? await new Promise((resolve) => {
          try {
            chrome.runtime.sendMessage({ type: 'h2w_type_trusted_mention', keyword: app, ...scopePayload }, (resp) => {
              if (chrome.runtime.lastError || !resp) resolve({ ok: false, error: 'no-response' });
              else resolve(resp);
            });
          } catch (_) { resolve({ ok: false, error: 'no-response' }); }
        })
        : { ok: false, error: 'trusted-input-skipped' };
      const afterTrustedCheck = await verifyAppGuard();
      if (!afterTrustedCheck.ok) {
        return { ok: false, error: afterTrustedCheck.reason || 'browser_dispatch_account_mismatch' };
      }
      if (!trusted?.ok && trusted?.error && typeof noteMainWorldIdentityFailure === "function" && guard) {
        noteMainWorldIdentityFailure(guard, trusted.error);
        if (guard.identityInvalidated) {
          return { ok: false, error: guard.failureReason || 'browser_dispatch_account_mismatch' };
        }
      }
      if (trusted.ok) {
        searchInserted = true;
      } else {
        if (ADAPTER.getComposerTextWithoutAppPills() !== '') {
          // A failed trusted attempt may have typed part of the search text.
          await clearComposer();
          const afterClearCheck = await verifyAppGuard();
          if (!afterClearCheck.ok) {
            return { ok: false, error: afterClearCheck.reason || 'browser_dispatch_account_mismatch' };
          }
        }
        const prefix = selector ? await insertMainWorld('@', selector, ADAPTER.getSelectedComposerApps().length > 0) : null;
        const afterPrefixCheck = await verifyAppGuard();
        if (!afterPrefixCheck.ok) {
          return { ok: false, error: afterPrefixCheck.reason || 'browser_dispatch_account_mismatch' };
        }
        if (!prefix?.ok) return { ok: false, error: 'required-app-not-found' };
        searchInserted = true;
        await wait(100);
        const beforeSearchCheck = await verifyAppGuard();
        if (!beforeSearchCheck.ok) {
          return { ok: false, error: beforeSearchCheck.reason || 'browser_dispatch_account_mismatch' };
        }
        const search = await insertMainWorld(app, selector, true);
        const afterSearchCheck = await verifyAppGuard();
        if (!afterSearchCheck.ok) {
          return { ok: false, error: afterSearchCheck.reason || 'browser_dispatch_account_mismatch' };
        }
        if (!search?.ok) {
          await clearComposer();
          return { ok: false, error: 'required-app-not-found' };
        }
      }
      let candidates = [];
      const searchDeadline = Date.now() + 3000;
      do {
        await wait(100);
        const waitCandidateCheck = await verifyAppGuard();
        if (!waitCandidateCheck.ok) {
          return { ok: false, error: waitCandidateCheck.reason || 'browser_dispatch_account_mismatch' };
        }
        candidates = ADAPTER.getComposerAppCandidates(app);
        if (!candidates.length && typeof ADAPTER.getComposerAppSuggestionButtons === 'function') {
          candidates = ADAPTER.getComposerAppSuggestionButtons(app)
            .filter((button) => !suggestionBaseline.has(button));
        }
        if (candidates.length) break;
      } while (Date.now() < searchDeadline);
      // Capture fixed-shape DOM diagnostics before any cleanup so a rejection
      // carries evidence of why the native suggestion was not usable.
      const probeAppSearch = () => (typeof ADAPTER.describeComposerAppSearch === 'function'
        ? ADAPTER.describeComposerAppSearch(app)
        : null);
      if (candidates.length !== 1) {
        const probe = probeAppSearch();
        if (searchInserted) await clearAutomationSearch(app);
        return {
          ok: false,
          error: candidates.length ? 'required-app-ambiguous' : 'required-app-not-found',
          app_selection_probe: probe ? {
            ...probe,
            // Fixed-vocabulary outcome of the trusted key path.
            trusted_input: trusted.ok ? 'ok' : String(trusted.error || 'unknown').slice(0, 120),
          } : probe,
        };
      }
      const beforeSelectClickCheck = await verifyAppGuard();
      if (!beforeSelectClickCheck.ok) {
        return { ok: false, error: beforeSelectClickCheck.reason || 'browser_dispatch_account_mismatch' };
      }
      {
        // Suggestion rows may act on mousedown (to keep editor focus), so emit
        // the full pointer sequence on the single verified candidate.
        const target = candidates[0];
        const opts = { bubbles: true, cancelable: true, view: window, button: 0 };
        try {
          target.dispatchEvent(new PointerEvent('pointerdown', opts));
          target.dispatchEvent(new MouseEvent('mousedown', opts));
          target.dispatchEvent(new PointerEvent('pointerup', opts));
          target.dispatchEvent(new MouseEvent('mouseup', opts));
        } catch (_) {}
        if (target.isConnected) target.click();
      }
      const selectedDeadline = Date.now() + 4000;
      while (Date.now() < selectedDeadline) {
        if (ADAPTER.getSelectedComposerApps().includes(app)) break;
        await wait(100);
        const waitSelectedCheck = await verifyAppGuard();
        if (!waitSelectedCheck.ok) {
          return { ok: false, error: waitSelectedCheck.reason || 'browser_dispatch_account_mismatch' };
        }
      }
      if (!ADAPTER.getSelectedComposerApps().includes(app)
          || ADAPTER.getComposerTextWithoutAppPills() !== '') {
        const probe = probeAppSearch();
        if (searchInserted) await clearAutomationSearch(app);
        return { ok: false, error: 'required-app-selection-not-observed', app_selection_probe: probe };
      }
    }
    const finalAppCheck = await verifyAppGuard();
    if (!finalAppCheck.ok) {
      return { ok: false, error: finalAppCheck.reason || 'browser_dispatch_account_mismatch' };
    }
    const selected = ADAPTER.getSelectedComposerApps();
    return { ok: requested.every((app) => selected.includes(app)), apps: selected };
  }

  function captureSubmitAckBaseline(sendButton = null, options = {}) {
    const chatGpt = ADAPTER.name === "chatgpt";
    const exactTurnRef = !chatGpt && ADAPTER.policy?.exactTurnReference === true;
    const composer = composerNorm();
    const messageText = chatGpt && typeof ADAPTER.getComposerTextWithoutAppPills === "function"
      ? normText(ADAPTER.getComposerTextWithoutAppPills())
      : (exactTurnRef && typeof options.expectedMessage === "string" && options.expectedMessage
        ? normText(options.expectedMessage)
        : "");
    const selectedApps = chatGpt && typeof ADAPTER.getSelectedComposerApps === "function"
      ? ADAPTER.getSelectedComposerApps()
      : [];
    const requiredApps = (Array.isArray(options.requiredApps) ? options.requiredApps : [])
      .map((app) => String(app || "").trim().toLowerCase())
      .filter(Boolean);
    if (exactTurnRef && typeof ADAPTER.captureSubmitBaseline === "function") {
      ADAPTER.captureSubmitBaseline(options.actuationGuard?.submitIdentity);
    }
    const beforeUserMessageId = exactTurnRef && typeof providerMessageSnapshot === "function"
      ? (providerMessageSnapshot("user")?.messageId || null)
      : null;
    return {
      composer,
      messageText: messageText || composer,
      selectedApps: [...new Set([...selectedApps, ...requiredApps])],
      sendButton,
      convKey: (chatGpt || exactTurnRef) ? ADAPTER.getConversationKey() : null,
      creatingSession: options.creatingSession === true,
      expectedConvKey: typeof options.expectedConvKey === "string" ? options.expectedConvKey : null,
      userTurn: chatGpt ? latestTurnForRole("user") : null,
      beforeUserMessageId,
    };
  }

  function submitWasAccepted(baseline) {
    if (ADAPTER.name !== "chatgpt" && ADAPTER.policy?.exactTurnReference === true) {
      const afterDom = typeof providerMessageSnapshot === "function"
        ? providerMessageSnapshot("user")
        : null;
      if (afterDom?.exactMessageId !== true
          || typeof afterDom.messageId !== "string"
          || !afterDom.messageId
          || afterDom.messageId === baseline?.beforeUserMessageId) {
        return false;
      }
      if (!providerUserTextMatchesSubmitted(afterDom.text, baseline)) return false;
      const convKey = ADAPTER.getConversationKey();
      if (baseline?.expectedConvKey) return convKey === baseline.expectedConvKey;
      if (baseline?.creatingSession) return Boolean(convKey) && convKey !== baseline.convKey;
      return true;
    }
    if (ADAPTER.name !== "chatgpt") return !ADAPTER.inputHasContent();
    // ChatGPT may transiently clear and restore the composer while a submit is
    // still rejected upstream, so empty input alone is not provider acceptance.
    // React may also replace the Send button while the composer is rerendering;
    // that node transition alone is not provider acceptance, and neither is a
    // URL change by itself: navigation only counts when the landed conversation
    // holds exactly the turn this submit inserted.
    const latestUser = latestTurnForRole("user");
    if (!latestUser || latestUser === baseline?.userTurn) return false;
    const latestText = normText(extractDomNodeTextWithHttpLinks(latestUser));
    if (!providerUserTextMatchesSubmitted(latestText, baseline)) return false;
    const convKey = ADAPTER.getConversationKey();
    if (baseline?.expectedConvKey) {
      // A runtime-targeted dispatch must still be on the conversation it named.
      return convKey === baseline.expectedConvKey;
    }
    if (baseline?.creatingSession) {
      // A create leaves its launcher for a brand-new conversation by design.
      return Boolean(convKey) && convKey !== baseline.convKey;
    }
    return true;
  }

  async function waitForSubmitAck(baseline, timeoutMs) {
    const t0 = Date.now();
    while (Date.now() - t0 < timeoutMs) {
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      await wait(200);
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (submitWasAccepted(baseline)) return true;
    }
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    return submitWasAccepted(baseline);
  }

  async function submitBrowserActuationOnce(options = {}) {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) {
      return { ok: false, attempted: false, error: "experimental-site-disabled" };
    }
    const actuationGuard = options?.actuationGuard
      || (typeof globalThis !== "undefined" ? (globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ || null) : null);
    const verifyOnceGuard = async (verifyOpts = null) => {
      if (!actuationGuard) return { ok: true };
      if (actuationGuard.identityInvalidated) {
        return {
          ok: false,
          kind: actuationGuard.failureKind || "mismatch",
          reason: actuationGuard.failureReason || "browser_dispatch_account_mismatch",
        };
      }
      if (typeof actuationGuard.verify === "function") {
        return actuationGuard.verify(verifyOpts);
      }
      return { ok: true };
    };
    const initialCheck = await verifyOnceGuard();
    if (!initialCheck.ok) {
      return {
        ok: false,
        attempted: false,
        identityInvalidated: true,
        error: initialCheck.reason || "browser_dispatch_account_mismatch",
      };
    }
    if (isComposerGenerating()) {
      return { ok: false, attempted: false, error: "composer-busy" };
    }
    const postInsertMs = Math.min(
      800,
      300 + Math.floor((ADAPTER.getInputEl()?.innerText?.length || 0) / 40) * 40,
    );
    await wait(postInsertMs);
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) {
      return { ok: false, attempted: false, error: "experimental-site-disabled" };
    }
    const afterWaitCheck = await verifyOnceGuard();
    if (!afterWaitCheck.ok) {
      return {
        ok: false,
        attempted: false,
        identityInvalidated: true,
        error: afterWaitCheck.reason || "browser_dispatch_account_mismatch",
      };
    }
    const buttonDeadline = Date.now() + 1200;
    let btn = null;
    do {
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) {
        return { ok: false, attempted: false, error: "experimental-site-disabled" };
      }
      const loopCheck = await verifyOnceGuard();
      if (!loopCheck.ok) {
        return {
          ok: false,
          attempted: false,
          identityInvalidated: true,
          error: loopCheck.reason || "browser_dispatch_account_mismatch",
        };
      }
      btn = findSendButton();
      if (isSendButton(btn)) break;
      await wait(100);
    } while (Date.now() < buttonDeadline);
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) {
      return { ok: false, attempted: false, error: "experimental-site-disabled" };
    }
    const preEnterCheck = await verifyOnceGuard();
    if (!preEnterCheck.ok) {
      return {
        ok: false,
        attempted: false,
        identityInvalidated: true,
        error: preEnterCheck.reason || "browser_dispatch_account_mismatch",
      };
    }
    if (!isSendButton(btn)) {
      return { ok: false, attempted: false, error: "submit-unavailable" };
    }
    if (ADAPTER.policy?.exactTurnReference === true
        && options.expectedConvKey
        && ADAPTER.getConversationKey() !== options.expectedConvKey) {
      return { ok: false, attempted: false, error: "session-identity-mismatch" };
    }
    if (ADAPTER.policy?.exactComposerMatch === true
        && typeof options.expectedMessage === "string"
        && options.expectedMessage) {
      const canonical = typeof canonicalAcceptanceText === "function" ? canonicalAcceptanceText : normText;
      const curComposer = typeof composerTextRaw === "function"
        ? composerTextRaw()
        : String(ADAPTER.getInputEl()?.innerText || ADAPTER.getInputEl()?.textContent || "");
      if (canonical(curComposer) !== canonical(options.expectedMessage)) {
        return { ok: false, attempted: false, error: "composer-draft-changed" };
      }
    }
    if (ADAPTER.policy?.exactTurnReference === true
        && typeof ADAPTER.isSubmitBaselineReady === "function"
        && !ADAPTER.isSubmitBaselineReady()) {
      return { ok: false, attempted: false, error: "baseline-unhydrated" };
    }
    const baseline = captureSubmitAckBaseline(btn, options);
    const input = ADAPTER.getInputEl();
    if (!input) {
      return { ok: false, attempted: false, error: "submit-input-unavailable" };
    }
    try {
      if (ADAPTER.policy?.boundedSubmitPrimitive === "click") {
        if (!isSendButton(btn)) {
          return { ok: false, attempted: false, error: "submit-unavailable" };
        }
        actuationGuard?.noteAttempted?.();
        btn.click();
      } else {
        actuationGuard?.noteAttempted?.();
        dispatchEnterSubmit(input);
      }
    } catch (_) {
      return {
        ok: false,
        attempted: false,
        error: ADAPTER.policy?.boundedSubmitPrimitive === "click" ? "submit-click-failed" : "submit-enter-failed",
      };
    }
    const acked = await waitForSubmitAck(baseline, 5000);
    const postEnterCheck = await verifyOnceGuard({ allowRouteChange: options.creatingSession === true });
    if (!postEnterCheck.ok) {
      return {
        ok: false,
        attempted: true,
        uncertain: true,
        identityInvalidated: true,
        error: postEnterCheck.reason || "browser_dispatch_account_mismatch",
      };
    }
    if (acked) {
      return { ok: true, attempted: true };
    }
    return {
      ok: false,
      attempted: true,
      uncertain: true,
      error: "submit-unconfirmed",
    };
  }

  // ChatGPT must dispatch at most one provider mutation per wake invocation.
  // `submitBrowserActuationOnce` performs exactly one Enter submit and reports
  // `attempted`/`uncertain`, so every ChatGPT caller (MCP dispatch, handoff,
  // queue, recovery, generic wake) can keep an unproven acknowledgement honest
  // instead of retrying it into a duplicate provider user message. `submit()`, 
  // `submitTextarea()`, and `submitAfterPermissionClick()` keep their bounded
  // retry loop only for non-ChatGPT adapters.
  async function submitChatGptOnce(options = {}) {
    await waitForComposerIdle(4000);
    return submitBrowserActuationOnce(options);
  }

  // ---- Submission ----
  // For contenteditable sites, wait for an enabled send button because ProseMirror
  // often consumes synthetic keyboard events. ChatGPT success requires durable
  // conversation navigation or a matching new user turn, not transient composer UI.
  //
  // A permission click may already have submitted the turn. The single Send click
  // below is the only dispatch; there is deliberately no Enter fallback, because a
  // second submit primitive after an unproven acknowledgement can create a
  // duplicate provider user message. An unconfirmed click stays unconfirmed.
  function resolveActiveSubmitGuard() {
    return typeof globalThis !== "undefined" ? (globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ || null) : null;
  }
  async function verifySubmitGuard(guard) {
    if (!guard) return true;
    if (guard.identityInvalidated) return false;
    if (typeof guard.verify === "function") {
      const check = await guard.verify();
      return Boolean(check?.ok);
    }
    return true;
  }
  async function submitAfterPermissionClick() {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    const actuationGuard = resolveActiveSubmitGuard();
    if (!(await verifySubmitGuard(actuationGuard))) return false;
    if (!lastPermClickAt || Date.now() - lastPermClickAt > 6000) return false;
    await wait(1200);
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (!(await verifySubmitGuard(actuationGuard))) return false;
    await waitForComposerIdle(4000);
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (!(await verifySubmitGuard(actuationGuard))) return false;
    const btn = findSendButton();
    if (isSendButton(btn)) {
      const baseline = captureSubmitAckBaseline(btn);
      if (!(await verifySubmitGuard(actuationGuard))) return false;
      actuationGuard?.noteAttempted?.();
      btn.click();
      const acked = await waitForSubmitAck(baseline, ADAPTER.policy?.submitAckTimeoutMs ?? 4000);
      if (!(await verifySubmitGuard(actuationGuard))) return false;
      if (acked) return true;
    }
    return false;
  }

  async function submitTextarea() {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (ADAPTER.name === "chatgpt" || ADAPTER.policy?.boundedSingleShotSubmit === true) {
      return (await submitChatGptOnce()).ok === true;
    }
    const actuationGuard = resolveActiveSubmitGuard();
    if (!(await verifySubmitGuard(actuationGuard))) return false;
    await waitForComposerIdle();
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    if (!(await verifySubmitGuard(actuationGuard))) return false;
    await wait(420);
    for (let attempt = 0; attempt < 3; attempt++) {
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!(await verifySubmitGuard(actuationGuard))) return false;
      const btn = findSendButton();
      if (isSendButton(btn)) {
        const baseline = captureSubmitAckBaseline(btn);
        if (!(await verifySubmitGuard(actuationGuard))) return false;
        actuationGuard?.noteAttempted?.();
        btn.click();
        const acked = await waitForSubmitAck(baseline, ADAPTER.policy?.submitAckTimeoutMs ?? 4000);
        if (!(await verifySubmitGuard(actuationGuard))) return false;
        if (acked) return true;
      }
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!(await verifySubmitGuard(actuationGuard))) return false;
      const enterBaseline = captureSubmitAckBaseline(findSendButton());
      actuationGuard?.noteAttempted?.();
      dispatchEnterSubmit(ADAPTER.getInputEl());
      const enterAcked = await waitForSubmitAck(enterBaseline, 3000);
      if (!(await verifySubmitGuard(actuationGuard))) return false;
      if (enterAcked) return true;
      if (attempt < 2) {
        if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
        console.warn(`[h2w] textarea submit attempt ${attempt + 1} failed; retrying`);
        await wait(800);
        if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
        if (!(await verifySubmitGuard(actuationGuard))) return false;
        await waitForComposerIdle(4000);
      }
    }
    if (!(await verifySubmitGuard(actuationGuard))) return false;
    return submitAfterPermissionClick();
  }

  async function submit() {
    if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
    // ChatGPT and bounded-submit adapters are single-shot: exactly one dispatch primitive per invocation.
    if (ADAPTER.name === "chatgpt" || ADAPTER.policy?.boundedSingleShotSubmit === true) {
      return (await submitChatGptOnce()).ok === true;
    }
    const actuationGuard = resolveActiveSubmitGuard();
    if (!(await verifySubmitGuard(actuationGuard))) return false;
    if (ADAPTER.needsMainWorldInsert) {
      await waitForComposerIdle(2500);
      if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
      if (!(await verifySubmitGuard(actuationGuard))) return false;
      const postInsertMs = Math.min(1200, 350 + Math.floor((ADAPTER.getInputEl()?.innerText?.length || 0) / 40) * 50);
      await wait(postInsertMs);
      for (let attempt = 0; attempt < 2; attempt++) {
        if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
        if (!(await verifySubmitGuard(actuationGuard))) return false;
        for (let i = 0; i < 16; i++) {
          if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
          if (!(await verifySubmitGuard(actuationGuard))) return false;
          const btn = findSendButton();
          if (isSendButton(btn)) {
            if (ADAPTER.name === "chatgpt" && ADAPTER.inputHasContent()) {
              const selector = ADAPTER.getWatchMainWorldSelector();
              const mainBaseline = captureSubmitAckBaseline(btn);
              actuationGuard?.noteAttempted?.();
              const mainSubmit = selector ? await submitMainWorld(selector) : null;
              if (mainSubmit?.ok && await waitForSubmitAck(mainBaseline, 4000)) {
                if (!(await verifySubmitGuard(actuationGuard))) break;
                return true;
              }
              if (actuationGuard?.identityInvalidated) break;
            }
            const baseline = captureSubmitAckBaseline(btn);
            if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
            if (!(await verifySubmitGuard(actuationGuard))) return false;
            actuationGuard?.noteAttempted?.();
            btn.click();
            const btnAcked = await waitForSubmitAck(baseline, 4000);
            if (!(await verifySubmitGuard(actuationGuard))) return false;
            if (btnAcked) return true;
            console.warn("[h2w] composer still has content after Send click; retrying");
            break;
          }
          await wait(150);
        }
        if (actuationGuard?.identityInvalidated) return false;
        if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
        if (!(await verifySubmitGuard(actuationGuard))) return false;
        const el = ADAPTER.getInputEl();
        const enterBaseline = captureSubmitAckBaseline(findSendButton());
        actuationGuard?.noteAttempted?.();
        dispatchEnterSubmit(el);
        const enterAcked = await waitForSubmitAck(enterBaseline, 3000);
        if (!(await verifySubmitGuard(actuationGuard))) return false;
        if (enterAcked) return true;
        if (attempt < 1) {
          if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
          console.warn(`[h2w] submit attempt ${attempt + 1} failed; retrying`);
          await wait(800);
          if (typeof isWakeSiteRequestCurrent === "function" && !isWakeSiteRequestCurrent()) return false;
          if (!(await verifySubmitGuard(actuationGuard))) return false;
          await waitForComposerIdle(2000);
        }
      }
      if (!(await verifySubmitGuard(actuationGuard))) return false;
      const afterPerm = await submitAfterPermissionClick();
      if (afterPerm) return true;
      return false;
    }
    return submitTextarea();
  }

  // ---- Auto-allow in-page permission dialogs and tool cards ----
  // Reuse fail-closed logic from base.js: click only a visible, enabled, explicit
  // Allow action whose smallest card has permission text and an explicit deny action.
  // A WeakSet prevents duplicate clicks across repeated mutations.
  const PERM = window.__H2W_PERMISSION__;
  let permClicker = null;
  let permObs = null;
  let permScheduler = null;
  let permDeadline = 0;
  let lastPermClickAt = 0;
  let permVerifyInFlight = false;
  let permVerifyPending = false;
  function permissionTryClick() {
    if ((typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive())
        || !runtimeAlive()
        || Date.now() > permDeadline
        || !permClicker) {
      permissionStop();
      return;
    }
    // Fast-exit with zero identity read when no unclicked Allow button exists.
    if (typeof PERM?.findAllowAction === "function") {
      const candidate = PERM.findAllowAction(document);
      if (!candidate || permClicker.isClicked(candidate.button)) return;
    }
    if (permVerifyInFlight) {
      permVerifyPending = true;
      return;
    }
    permVerifyInFlight = true;
    void (async () => {
      try {
        const guard = typeof activeActuationGuard === "function" ? activeActuationGuard() : null;
        const expectedConvKey = typeof ADAPTER?.getConversationKey === "function"
          ? ADAPTER.getConversationKey()
          : null;
        const expectedSession = typeof registeredBrowserSessionRef !== "undefined"
          ? registeredBrowserSessionRef
          : null;
        const expectedGen = typeof registeredBrowserGeneration !== "undefined"
          ? registeredBrowserGeneration
          : null;
        const expectedAccount = typeof registeredAccountNativeIdentity !== "undefined"
          ? registeredAccountNativeIdentity
          : null;

        if (guard) {
          const check = typeof verifyActiveActuationGuard === "function"
            ? await verifyActiveActuationGuard()
            : { ok: true };
          if (!check?.ok) return;
          if ((typeof activeActuationGuard === "function" ? activeActuationGuard() : null) !== guard) return;
          if (guard.identityInvalidated) return;
        } else if (typeof ADAPTER?.getAccountObservation === "function"
            || typeof ADAPTER?.getAccountNativeIdentity === "function") {
          if (typeof registeredAccountNativeIdentity !== "undefined" && !expectedAccount) return;
          let timer = null;
          const hasTimers = typeof setTimeout === "function" && typeof clearTimeout === "function";
          let liveIdentity = null;
          try {
            const readTask = (async () => {
              if (typeof ADAPTER.getAccountObservation === "function") {
                const observed = await ADAPTER.getAccountObservation(1500);
                return typeof observed?.nativeIdentity === "string" && observed.nativeIdentity.trim()
                  ? observed.nativeIdentity.trim()
                  : null;
              }
              const value = await ADAPTER.getAccountNativeIdentity(1500);
              return typeof value === "string" && value.trim() ? value.trim() : null;
            })().catch(() => null);
            liveIdentity = hasTimers
              ? await Promise.race([
                  readTask,
                  new Promise((resolve) => { timer = setTimeout(() => resolve(null), 1500); }),
                ])
              : await readTask;
          } finally {
            if (timer !== null) clearTimeout(timer);
          }
          if (!liveIdentity) {
            if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
            return;
          }
          if (expectedAccount && liveIdentity !== expectedAccount) {
            if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(liveIdentity);
            return;
          }
          if (typeof registeredAccountNativeIdentity !== "undefined") {
            if (!registeredAccountNativeIdentity || registeredAccountNativeIdentity !== liveIdentity) {
              if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(liveIdentity);
              return;
            }
          }
        }

        if ((typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive())
            || !runtimeAlive()
            || Date.now() > permDeadline
            || !permClicker) {
          return;
        }
        const currentGuard = typeof activeActuationGuard === "function" ? activeActuationGuard() : null;
        if (currentGuard?.identityInvalidated) return;
        if (expectedConvKey && typeof ADAPTER?.getConversationKey === "function"
            && ADAPTER.getConversationKey() !== expectedConvKey) {
          return;
        }
        if (expectedSession && typeof registeredBrowserSessionRef !== "undefined"
            && registeredBrowserSessionRef !== expectedSession) {
          return;
        }
        if (expectedGen != null && typeof registeredBrowserGeneration !== "undefined"
            && registeredBrowserGeneration !== expectedGen) {
          return;
        }

        const r = permClicker.tryClick(document);
        if (r.handled) {
          lastPermClickAt = Date.now();
          currentGuard?.noteAttempted?.();
          console.log(`[h2w] auto-clicked permission action "${(r.button.innerText || r.button.textContent || "?").trim()}"`);
        }
      } finally {
        permVerifyInFlight = false;
        if (permVerifyPending) {
          permVerifyPending = false;
          permissionTryClick();
        }
      }
    })();
  }
  function permissionStop() {
    if (permObs) { try { permObs.disconnect(); } catch (e) {} permObs = null; }
    if (permScheduler) { try { permScheduler.cancel(); } catch (_) {} permScheduler = null; }
  }
  function startPermissionWatch(durationMs = 90000) {
    const persistent = !Number.isFinite(durationMs);
    // A persistent observer already covers later finite watch requests.
    if (permObs && (persistent || permDeadline === Number.POSITIVE_INFINITY)) {
      if (persistent) permDeadline = Number.POSITIVE_INFINITY;
      permissionTryClick();
      return;
    }
    if (permObs) permissionStop();
    permDeadline = persistent ? Number.POSITIVE_INFINITY : (Date.now() + durationMs);
    // Mark only after a button is found and clicked so late-mounted buttons are not missed.
    permClicker = PERM.createPermissionClicker();
    permissionTryClick();
    permScheduler = BROWSER_PERFORMANCE?.createCoalescedScheduler
      ? BROWSER_PERFORMANCE.createCoalescedScheduler(permissionTryClick, {
          minIntervalMs: BROWSER_PERFORMANCE.DEFAULT_PERMISSION_COALESCE_MS,
          isSuspended: () => document.hidden,
        })
      : null;
    permObs = new MutationObserver(() => {
      if (document.hidden) return;
      uiPressure?.recordMutation();
      if (permScheduler) permScheduler.schedule();
      else permissionTryClick();
    });
    // childList catches late mounts; attributes catches buttons that later become enabled.
    try {
      permObs.observe(document.body, {
        childList: true, subtree: true,
        attributes: true, attributeFilter: ["disabled", "hidden", "aria-disabled", "aria-hidden"],
      });
    } catch (e) {}
    if (!persistent) setTimeout(permissionStop, durationMs + 5000);
  }

  function syncAutomationPermissionWatch() {
    if (ADAPTER.name !== "chatgpt" || !PERM) return;
    // Always-on watcher: Herdr tool permission cards are accepted independently of
    // the Auto continue/handoff switches, so this no longer stops with Auto off.
    startPermissionWatch(Number.POSITIVE_INFINITY);
  }

  // ---- Perform one wake-up ----
  let wakeInFlight = false;
  let lastWakeNorm = "";
  let lastWakeAt = 0;
  let lastFailedWakeNorm = "";
  // One ChatGPT submit that provably dispatched a provider mutation but could
  // not be confirmed may already have created the user turn. Retrying that exact
  // text would create a duplicate, so the uncertainty is terminal for this
  // document until the page state is rebuilt (reload/navigation) or the turn is
  // observed. The latch is the cross-caller guard for handoff, queue, recovery,
  // and generic wake; an uncertain ack is never re-sent.
  let uncertainSubmitWakeNorm = "";
  function noteWakeResult(textNorm, sent) {
    if (sent) {
      lastWakeNorm = textNorm;
      lastWakeAt = Date.now();
      lastFailedWakeNorm = "";
    } else if (textNorm) {
      lastFailedWakeNorm = textNorm;
    }
  }
  function noteUncertainSubmit(textNorm) {
    if (textNorm) uncertainSubmitWakeNorm = textNorm;
  }
  function clearUncertainSubmit(textNorm) {
    if (!textNorm || uncertainSubmitWakeNorm === textNorm) uncertainSubmitWakeNorm = "";
  }
  async function performWake(data) {
    if (!runtimeAlive()) return { ok: false, error: "context-invalidated" };
    const siteEpoch = data?._siteEpoch ?? (
      typeof currentExperimentalSiteEpoch === "function" ? currentExperimentalSiteEpoch() : 0
    );
    const isWakeCurrent = () => (
      typeof isExperimentalSiteEpochCurrent === "function"
        ? isExperimentalSiteEpochCurrent(siteEpoch)
        : true
    );
    if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
    if (wakeInFlight) return { ok: false, blocked: "wake-in-flight" };
    const text = (data.template || "").trim();
    if (!text) return { ok: false, error: "empty-template" };
    const n = normText(text);
    const boundedSingleShot = ADAPTER.name === "chatgpt" || ADAPTER.policy?.boundedSingleShotSubmit === true;
    const boundedBrowserActuation = data.browserActuation === true && boundedSingleShot;
    const pinnedGeminiConvKey = ADAPTER.policy?.exactTurnReference === true && data.browserSessionCreate !== true
      ? (data.expectedConvKey || ADAPTER.getConversationKey() || null)
      : null;
    const actuationGuard = data?.actuationGuard
      || (typeof globalThis !== "undefined" ? (globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ || null) : null);
    const verifyWakeGuard = async (verifyOpts = null) => {
      if (!actuationGuard) return { ok: true };
      if (actuationGuard.identityInvalidated) {
        return {
          ok: false,
          kind: actuationGuard.failureKind || "mismatch",
          reason: actuationGuard.failureReason || "browser_dispatch_account_mismatch",
        };
      }
      if (typeof actuationGuard.verify === "function") {
        return actuationGuard.verify(verifyOpts);
      }
      return { ok: true };
    };
    const wakePreCheck = await verifyWakeGuard();
    if (!wakePreCheck.ok) {
      return {
        ok: false,
        attempted: false,
        identityInvalidated: true,
        site: ADAPTER.name,
        error: wakePreCheck.reason || "browser_dispatch_account_mismatch",
      };
    }
    const observedComposerApps = ADAPTER.name === "chatgpt"
      && typeof ADAPTER.getSelectedComposerApps === "function"
      ? ADAPTER.getSelectedComposerApps()
      : [];
    const learnedHerdrApps = ADAPTER.name === "chatgpt" ? currentHerdrRequiredApps() : [];
    const explicitRequiredApps = Array.isArray(data.requiredApps) && data.requiredApps.length > 0
      ? data.requiredApps
      : null;
    const requiredAppInput = explicitRequiredApps
      || (learnedHerdrApps.length > 0 ? learnedHerdrApps : observedComposerApps);
    const requiredApps = [...new Set(requiredAppInput
      .map((app) => normalizeHerdrMentionAlias(app).toLowerCase())
      .filter(Boolean))];
    // Short-window deduplication prevents repeated insertion from retries or duplicate timers.
    if (boundedSingleShot && uncertainSubmitWakeNorm && uncertainSubmitWakeNorm === n) {
      // An earlier submit for this exact text dispatched without confirmation.
      // Report the same uncertainty instead of sending a second provider turn.
      return {
        ok: false,
        blocked: "submit-uncertain",
        uncertain: true,
        attempted: true,
        committed: true,
        site: ADAPTER.name,
        error: "submit-unconfirmed",
      };
    }
    if (!data.queueInsert && n && n === lastWakeNorm && Date.now() - lastWakeAt < 8000) {
      return { ok: false, blocked: "dedupe" };
    }
    let resumeOnly = false;
    let clearBeforeInsert = false;
    const requiredAppsOnly = requiredApps.length > 0
      && typeof ADAPTER.composerHasOnlyAppPills === 'function'
      && ADAPTER.composerHasOnlyAppPills(requiredApps);
    if (ADAPTER.inputHasContent() && !data.llmNudge && !requiredAppsOnly) {
      if (ADAPTER.policy?.exactComposerMatch === true || boundedBrowserActuation) {
        return { ok: false, blocked: "user-typing" };
      }
      if (composerHasSameWake(text)) {
        resumeOnly = true;
      } else if (isExtensionStaleComposer(composerNorm())) {
        clearBeforeInsert = true;
      } else {
        return { ok: false, blocked: "user-typing" };
      }
    }
    wakeInFlight = true;
    if (typeof activeWakeSiteEpoch !== "undefined") activeWakeSiteEpoch = siteEpoch;
    const hadGlobalGuard = typeof globalThis !== "undefined" && Boolean(data?.actuationGuard);
    const previousGlobalGuard = hadGlobalGuard ? globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ : undefined;
    if (hadGlobalGuard) globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ = actuationGuard;
    try {
      if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
      const insideTryCheck = await verifyWakeGuard();
      if (!insideTryCheck.ok) {
        return {
          ok: false,
          attempted: false,
          identityInvalidated: true,
          site: ADAPTER.name,
          error: insideTryCheck.reason || "browser_dispatch_account_mismatch",
        };
      }
      // Permission-card acceptance is an independent safety-bounded capability.
      // `autoAllow:false` controls wake/continuation automation only; it must never
      // leave a Herdr tool invocation waiting for a manual Allow click.
      startPermissionWatch();

      // Route every ChatGPT submission through the single-shot path and return its
      // honest outcome: `attempted` records that a provider mutation was
      // dispatched and `uncertain` that it could not be confirmed. Non-ChatGPT
      // adapters keep their bounded retry loop. An uncertain ChatGPT submit is
      // latched so this exact text is never re-sent; handoff, queue, recovery, and
      // generic wake all observe the same guard.
      const submitWakeText = async () => {
        if (!isWakeCurrent()) {
          return { ok: false, committed: false, site: ADAPTER.name, error: "experimental-site-disabled" };
        }
        const preSubmitCheck = await verifyWakeGuard();
        if (!preSubmitCheck.ok) {
          return {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            committed: true,
            site: ADAPTER.name,
            error: preSubmitCheck.reason || "browser_dispatch_account_mismatch",
          };
        }
        if (boundedSingleShot) {
          const outcome = await submitChatGptOnce({
            creatingSession: data.browserSessionCreate === true,
            expectedConvKey: data.expectedConvKey ?? pinnedGeminiConvKey ?? null,
            expectedMessage: text,
            requiredApps,
            actuationGuard,
          });
          if (outcome.identityInvalidated === true) {
            if (outcome.attempted === true) noteUncertainSubmit(n);
            return { ...outcome, committed: true, site: ADAPTER.name };
          }
          noteWakeResult(n, outcome.ok);
          if (outcome.ok) {
            clearUncertainSubmit(n);
            return { ok: true, committed: true, site: ADAPTER.name };
          }
          if (outcome.attempted === true) {
            noteUncertainSubmit(n);
            return { ...outcome, uncertain: true, committed: true, site: ADAPTER.name };
          }
          return { ...outcome, committed: true, site: ADAPTER.name };
        }
        const sent = await submit();
        if (!isWakeCurrent()) {
          return { ok: false, committed: false, site: ADAPTER.name, error: "experimental-site-disabled" };
        }
        if (actuationGuard?.identityInvalidated) {
          const attempted = actuationGuard.attempted === true;
          if (attempted) noteUncertainSubmit(n);
          return {
            ok: false,
            attempted,
            ...(attempted ? { uncertain: true } : {}),
            identityInvalidated: true,
            committed: true,
            site: ADAPTER.name,
            error: actuationGuard.failureReason || "browser_dispatch_account_mismatch",
          };
        }
        if (sent) {
          const postSubmitCheck = await verifyWakeGuard();
          if (!postSubmitCheck.ok) {
            const attempted = actuationGuard?.attempted === true;
            if (attempted) noteUncertainSubmit(n);
            return {
              ok: false,
              attempted,
              ...(attempted ? { uncertain: true } : {}),
              identityInvalidated: true,
              committed: true,
              site: ADAPTER.name,
              error: postSubmitCheck.reason || "browser_dispatch_account_mismatch",
            };
          }
        }
        noteWakeResult(n, sent);
        return { ok: sent, committed: true, site: ADAPTER.name, error: sent ? undefined : "submit-failed" };
      };

      // z.ai/DeepSeek JSON bridge intentionally intercepts normal user submits
      // so it can add the Herdr tool protocol. Handoff prompts and seeds are
      // continuity-control messages, not agent tasks; send them through the
      // bridge's raw channel so they are not rewritten into a coding prompt.
      const jsonBridge = globalThis.__H2W_JSON_BRIDGE__ || null;
      if (data.handoff === true && typeof jsonBridge?.sendRaw === "function") {
        if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
        const preBridgeCheck = await verifyWakeGuard();
        if (!preBridgeCheck.ok) {
          return {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: preBridgeCheck.reason || "browser_dispatch_account_mismatch",
          };
        }
        const sent = await jsonBridge.sendRaw(text);
        if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
        noteWakeResult(n, sent);
        return { ok: sent, committed: sent, site: ADAPTER.name, raw: true, error: sent ? undefined : "submit-failed" };
      }

      if (resumeOnly) {
        if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
        if (requiredApps.length > 0) {
          const preResumeAppCheck = await verifyWakeGuard();
          if (!preResumeAppCheck.ok) {
            return {
              ok: false,
              attempted: false,
              identityInvalidated: true,
              site: ADAPTER.name,
              error: preResumeAppCheck.reason || "browser_dispatch_account_mismatch",
            };
          }
          const appSelection = await ensureRequiredComposerApps(requiredApps);
          if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
          const postResumeAppCheck = await verifyWakeGuard();
          if (!postResumeAppCheck.ok) {
            return {
              ok: false,
              attempted: false,
              identityInvalidated: true,
              site: ADAPTER.name,
              error: postResumeAppCheck.reason || "browser_dispatch_account_mismatch",
            };
          }
          if (!appSelection.ok) {
            return {
              ok: false,
              error: appSelection.error || "required-app-selection-unavailable",
              requiredApps,
              selectedApps: appSelection.apps || [],
            };
          }
        }
        if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
        return { ...(await submitWakeText()), resumed: true };
      }

      if (clearBeforeInsert && !isExtensionStaleComposer(composerNorm())) {
        return { ok: false, blocked: "user-typing" };
      }
      if (clearBeforeInsert) await clearComposer();
      if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };

      if (ADAPTER.needsMainWorldInsert) {
        const idle = await waitForComposerIdle(
          data.manual === true ? 1200 : (boundedBrowserActuation ? 1500 : 15000),
        );
        if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
        const postIdleCheck = await verifyWakeGuard();
        if (!postIdleCheck.ok) {
          return {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: postIdleCheck.reason || "browser_dispatch_account_mismatch",
          };
        }
        if (!idle) {
          return {
            ok: false,
            error: "composer-busy",
            blocked: "generating",
            busy_reason: composerBusyReason() || "unknown",
          };
        }
      }

      let appSelection = { ok: true, apps: [] };
      if (requiredApps.length > 0) {
        const preAppCheck = await verifyWakeGuard();
        if (!preAppCheck.ok) {
          return {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: preAppCheck.reason || "browser_dispatch_account_mismatch",
          };
        }
        appSelection = await ensureRequiredComposerApps(requiredApps);
        if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
        const postAppCheck = await verifyWakeGuard();
        if (!postAppCheck.ok) {
          return {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: postAppCheck.reason || "browser_dispatch_account_mismatch",
          };
        }
        if (!appSelection.ok) {
          return { ok: false, error: appSelection.error || "required-app-selection-unavailable" };
        }
      }
      let committedOk = false;
      if (ADAPTER.needsMainWorldInsert) {
        const preInsertCheck = await verifyWakeGuard();
        if (!preInsertCheck.ok) {
          return {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: preInsertCheck.reason || "browser_dispatch_account_mismatch",
          };
        }
        if (pinnedGeminiConvKey && ADAPTER.getConversationKey() !== pinnedGeminiConvKey) {
          return {
            ok: false,
            attempted: false,
            site: ADAPTER.name,
            error: "session-identity-mismatch",
          };
        }
        const commitMeta = { inserted: null };
        const commitOptions = {
          ...(pinnedGeminiConvKey ? { expectedConvKey: pinnedGeminiConvKey } : {}),
          ...(boundedBrowserActuation || data?.browserSessionCreate === true ? { rejectPreExisting: true } : {}),
          commitMeta,
        };
        committedOk = requiredApps.length > 0
          ? await ensureTextAfterComposerAppSelection(text)
          : await ensureCommitted(
              text,
              boundedBrowserActuation ? 1 : 3,
              commitOptions,
            );
        if (!isWakeCurrent()) {
          return { ok: false, error: "experimental-site-disabled" };
        }
        const postInsertCheck = await verifyWakeGuard();
        if (!postInsertCheck.ok) {
          return {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: postInsertCheck.reason || "browser_dispatch_account_mismatch",
          };
        }
        if (!committedOk) {
          return {
            ok: false,
            inserted: false,
            error: "insert-failed",
            requiredApps,
            selectedApps: appSelection.apps || [],
          };
        }
        const submitOutcome = await submitWakeText();
        const actuallyInserted = requiredApps.length > 0 ? true : commitMeta.inserted !== false;
        return { ...submitOutcome, inserted: actuallyInserted };
      }

      if (!isWakeCurrent()) return { ok: false, error: "experimental-site-disabled" };
      const preFillCheck = await verifyWakeGuard();
      if (!preFillCheck.ok) {
        return {
          ok: false,
          attempted: false,
          identityInvalidated: true,
          site: ADAPTER.name,
          error: preFillCheck.reason || "browser_dispatch_account_mismatch",
        };
      }
      const el = ADAPTER.getInputEl();
      if (!el) return { ok: false, error: "no-input" };
      const oldOpacity = el.style.opacity;
      el.style.opacity = "0";
      ADAPTER.fillInput(text);
      await wait(420); // React-controlled inputs commit value asynchronously.
      if (!isWakeCurrent()) {
        try { el.style.opacity = oldOpacity ?? ""; } catch (_) {}
        return { ok: false, error: "experimental-site-disabled" };
      }
      const postFillCheck = await verifyWakeGuard();
      if (!postFillCheck.ok) {
        try { el.style.opacity = oldOpacity ?? ""; } catch (_) {}
        return {
          ok: false,
          attempted: false,
          identityInvalidated: true,
          site: ADAPTER.name,
          error: postFillCheck.reason || "browser_dispatch_account_mismatch",
        };
      }
      const submission = await submitWakeText();
      if (!isWakeCurrent()) {
        try { el.style.opacity = oldOpacity ?? ""; } catch (_) {}
        return { ok: false, error: "experimental-site-disabled" };
      }
      setTimeout(() => { if (el) el.style.opacity = oldOpacity ?? ""; }, 600);
      return { ...submission, inserted: true };
    } finally {
      if (hadGlobalGuard) globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ = previousGlobalGuard;
      if (typeof activeWakeSiteEpoch !== "undefined") activeWakeSiteEpoch = null;
      wakeInFlight = false;
    }
  }

  // ---- Delivery confirmation on SpeaksJSON sites ----
  async function confirmReplyStarted(timeoutMs = 30000) {
    if (!SPEAKS || !SPEAKS.enabled) return { monitored: false };
    const beforeText = SPEAKS.getLatestReply();
    const beforeCount = SPEAKS.getReplyBlockCount();
    const started = Date.now();
    while (Date.now() - started < timeoutMs) {
      if (!runtimeAlive()) return { monitored: true, replyStarted: false, error: "context-invalidated" };
      const cur = SPEAKS.getLatestReply();
      const count = SPEAKS.getReplyBlockCount();
      if (cur && (cur !== beforeText || count > beforeCount)) return { monitored: true, replyStarted: true };
      await wait(1000);
    }
    return { monitored: true, replyStarted: false };
  }

  // ---- Idle nudge helpers (shared with snapshot + turn watch) ----
  // ---- Latest-turn cache (ChatGPT turn watcher) ----
  // Structural mutations only mark the cache dirty; the next read performs
  // exactly one rediscovery for both roles. Non-structural sampling (streaming
  // text) reads the cached element's live innerText without rescanning the
  // full conversation history on every 800ms tick.
  const latestTurns = { user: null, assistant: null, userCount: 0, assistantCount: 0 };
  let latestTurnsDirty = true;
  let latestTurnCacheActive = false;
  function markLatestTurnsDirty() { latestTurnsDirty = true; }
  function rediscoverLatestTurns() {
    const nodes = document.querySelectorAll(
      '[data-message-author-role="user"], [data-message-author-role="assistant"], '
        + USER_BUBBLE_SELECTOR,
    );
    let user = null;
    let assistant = null;
    let userCount = 0;
    let assistantCount = 0;
    for (const node of nodes) {
      const role = conversationTurnRole(node);
      if (role === "user") { user = node; userCount += 1; }
      else if (role === "assistant") { assistant = node; assistantCount += 1; }
    }
    latestTurns.user = user;
    latestTurns.assistant = assistant;
    latestTurns.userCount = userCount;
    latestTurns.assistantCount = assistantCount;
    latestTurnsDirty = false;
    return latestTurns;
  }
  function latestTurnForRole(role) {
    if (!latestTurnCacheActive) {
      const nodes = conversationTurnNodesForRole(role);
      return nodes[nodes.length - 1] || null;
    }
    if (latestTurnsDirty) rediscoverLatestTurns();
    return role === "user" ? latestTurns.user : latestTurns.assistant;
  }

  function sampleLatestMessageText(el, { modelVisibleUser = false, omitAppMention = null } = {}) {
    if (!el) return { text: "", total_chars: 0, truncated: false };
    el = userTurnTextRoot(el);
    if (modelVisibleUser && BROWSER_PERFORMANCE?.sampleChatGptModelMessageText) {
      return BROWSER_PERFORMANCE.sampleChatGptModelMessageText(el, { omitAppMention });
    }
    if (BROWSER_PERFORMANCE?.sampleBoundedMessageText) {
      return BROWSER_PERFORMANCE.sampleBoundedMessageText(el);
    }
    const text = String(el.textContent || "").trim();
    return { text, total_chars: text.length, truncated: false };
  }

  function lastMessageByRole(role) {
    try {
      if (typeof ADAPTER.getLastMessageText === "function") {
        const text = String(ADAPTER.getLastMessageText(role) || "").trim();
        if (text) return text;
      }
    } catch (_) {}
    const el = latestTurnForRole(role);
    return sampleLatestMessageText(el, { modelVisibleUser: role === "user" }).text;
  }

  async function waitForStableAssistantReply(beforeText = "", beforeCount = 0, timeoutMs = 120000) {
    if (!SPEAKS?.enabled) return { ok: false, error: "reply-monitor-unavailable" };
    const deadline = Date.now() + timeoutMs;
    let latest = "";
    let stableTicks = 0;
    while (Date.now() < deadline) {
      if (!runtimeAlive()) return { ok: false, error: "context-invalidated" };
      const text = String(SPEAKS.getLatestReply() || "").trim();
      const count = Number(SPEAKS.getReplyBlockCount() || 0);
      const changed = Boolean(text) && (text !== beforeText || count > beforeCount);
      if (changed) {
        if (text !== latest) {
          latest = text;
          stableTicks = 0;
        } else {
          stableTicks += 1;
        }
        if (stableTicks >= 3 && SPEAKS.isReplyDone()) {
          return { ok: true, assistantText: text };
        }
      }
      await wait(500);
    }
    const text = String(SPEAKS.getLatestReply() || "").trim();
    return text && text !== beforeText
      ? { ok: true, assistantText: text, timedOut: true }
      : { ok: false, error: "reply-timeout" };
  }

  function hasHandoffTransferMarker(text, transferId) {
    const id = String(transferId || "").trim();
    if (!id) return false;
    const body = String(text || "");
    // Only the NEW-conversation seed wrapper proves target delivery. The
    // source handoff request itself contains the raw HERDR_HANDOFF_V1 packet,
    // so accepting that marker here can misclassify the source conversation as
    // an already-seeded target during same-tab navigation. The compact durable
    // continuity-reference wrapper is the second valid NEW-conversation form.
    return body.includes(`[HERDR_CONTINUITY_TRANSFER id=${id}]`)
      || body.includes(`[HERDR_CONTINUITY_REF id=${id} `);
  }

  async function waitForHandoffTarget(transferId, timeoutMs = 25000, options = null) {
    const expectedProjectId = typeof options?.expectedProjectId === "string" && options.expectedProjectId.trim()
      ? options.expectedProjectId.trim().toLowerCase()
      : null;
    const sourceConvKey = typeof options?.sourceConvKey === "string" && options.sourceConvKey.trim()
      ? options.sourceConvKey.trim()
      : null;
    const actuationGuard = options?.actuationGuard || null;
    const isCurrent = typeof options?.isCurrent === "function" ? options.isCurrent : null;
    const isConcreteTarget = (convKey) => {
      if (!convKey) return false;
      if (sourceConvKey && convKey === sourceConvKey) return false;
      if (expectedProjectId) {
        const match = String(convKey).match(/\/g\/(g-p-[0-9a-f]{32})\/c\/[^/]+$/i);
        return Boolean(match && match[1].toLowerCase() === expectedProjectId);
      }
      return true;
    };
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      if (!runtimeAlive()) return { ok: false, error: "context-invalidated" };
      if (isCurrent && !isCurrent()) return { ok: false, error: "experimental-site-disabled" };
      const targetConvKey = ADAPTER.getConversationKey();
      const lastUser = lastMessageByRole("user");
      if (isConcreteTarget(targetConvKey) && hasHandoffTransferMarker(lastUser, transferId)) {
        if (actuationGuard && typeof actuationGuard.verify === "function") {
          const check = await actuationGuard.verify({ allowRouteChange: true });
          if (!check?.ok) {
            return {
              ok: false,
              attempted: true,
              uncertain: true,
              identityInvalidated: true,
              error: check?.reason || "handoff_account_mismatch",
            };
          }
        }
        return {
          ok: true,
          targetConvKey,
          targetUrl: typeof location !== "undefined" ? location.href : null,
          seedConfirmed: true,
        };
      }
      await wait(250);
    }
    if (!runtimeAlive()) return { ok: false, error: "context-invalidated" };
    if (isCurrent && !isCurrent()) return { ok: false, error: "experimental-site-disabled" };
    if (actuationGuard && typeof actuationGuard.verify === "function") {
      const check = await actuationGuard.verify({ allowRouteChange: true });
      if (!check?.ok) {
        return {
          ok: false,
          attempted: true,
          uncertain: true,
          identityInvalidated: true,
          error: check?.reason || "handoff_account_mismatch",
        };
      }
    }
    const finalConvKey = ADAPTER.getConversationKey();
    const finalUrl = typeof location !== "undefined" ? location.href : null;
    if (!isConcreteTarget(finalConvKey)) {
      return {
        ok: true,
        targetConvKey: null,
        targetUrl: finalUrl,
        seedConfirmed: false,
      };
    }
    return {
      ok: true,
      targetConvKey: finalConvKey,
      targetUrl: finalUrl,
      seedConfirmed: hasHandoffTransferMarker(lastMessageByRole("user"), transferId),
    };
  }
  function explicitStopControl(el) {
    if (!el || !elementVisible(el)) return false;
    const testId = String(el.getAttribute("data-testid") || "").trim().toLowerCase();
    if (/^(?:stop|stop-button|chat-input-stop|chat-stop|chat-stop-button|composer-stop|composer-stop-button|stop-generation|stop-generation-button|stop-response|stop-response-button|stop-streaming|stop-streaming-button)$/.test(testId)) {
      return true;
    }
    const values = [el.getAttribute("aria-label"), el.getAttribute("title"), el.innerText, el.textContent]
      .map((value) => String(value || "").trim().replace(/\s+/g, " "))
      .filter(Boolean);
    return values.some((value) => /^(?:stop|stop generating|stop streaming|stop response|stop output|stop reply|interrupt|interrupt response|停止|停止回应|停止响应|停止生成|停止流式|停止流式传输|停止回答|停止输出|停止回复|停止回應|停止響應|停止產生|停止輸出|停止回覆|中断|中断回应|中断响应|中断回答|中断生成|中斷|中斷回應|中斷產生|中止|中止回应|中止生成)$/i.test(value));
  }

  function stopButtons() {
    if (typeof ADAPTER.getStopButtonCandidates === "function") {
      return ADAPTER.getStopButtonCandidates().filter(explicitStopControl);
    }
    const input = ADAPTER.getInputEl?.();
    const scope = input?.closest?.("form") || input?.parentElement?.parentElement || document;
    return [...scope.querySelectorAll("button, [role=button]")].filter(explicitStopControl);
  }
  function assistantStreaming() {
    try {
      if (typeof ADAPTER.isGenerationInProgress === "function" && ADAPTER.isGenerationInProgress()) {
        return true;
      }
    } catch (_) {}
    const nodes = [...document.querySelectorAll(
      '[data-message-author-role="assistant"], section[data-turn="assistant"]',
    )];
    const last = nodes[nodes.length - 1];
    if (!last) return false;
    if (last.getAttribute("data-is-streaming") === "true") return true;
    if (last.querySelector('[data-is-streaming="true"]')) return true;
    return false;
  }
  function composerBusyReason() {
    if (stopButtons().length > 0) return "stop-control";
    if (assistantStreaming()) return "assistant-streaming";
    return null;
  }
  function isComposerGenerating() {
    return composerBusyReason() !== null;
  }

  /** Mid-turn: streaming, stop button, or visible tool/MCP invocation still running. */
  function assistantToolsInProgress() {
    const nodes = [...document.querySelectorAll(
      '[data-message-author-role="assistant"], section[data-turn="assistant"]',
    )];
    const last = nodes[nodes.length - 1];
    if (!last) return false;
    if (last.querySelector('[aria-busy="true"]')) return true;
    for (const el of last.querySelectorAll('[class*="animate-spin"], [class*="animate-pulse"], svg.animate-spin')) {
      if (el.offsetParent) return true;
    }
    for (const el of last.querySelectorAll("[data-testid], [aria-label]")) {
      if (!el.offsetParent) continue;
      const blob = [
        el.getAttribute("data-testid") || "",
        el.getAttribute("aria-label") || "",
        String(el.className || "").slice(0, 80),
        String(el.textContent || "").slice(0, 100),
      ].join(" ");
      if (/tool|mcp|connector|plugin|herdr/i.test(blob)
        && /running|loading|pending|in.?progress|executing|calling|searching|fetching|working/i.test(blob)) {
        return true;
      }
    }
    return false;
  }

  function isTurnInProgress() {
    return isComposerGenerating() || assistantToolsInProgress();
  }

  // Keep aligned with binding-core.js looksLikeSubstantiveReply
  function looksLikeSubstantiveReply(text) {
    const t = String(text || "").replace(/\s+/g, " ").trim();
    if (t.length < 60) return false;
    if (/^(?:calling|called|running|searching|fetching|executing|using|invoking|waiting)\b/i.test(t) && t.length < 160) {
      return false;
    }
    if (/^herdr_[a-z_]+\b/i.test(t) && t.length < 140) return false;
    const stripped = t.replace(/\{"tool"[^}]*\}/gi, "").trim();
    if (stripped.length < 50) return false;
    return true;
  }

  function browserActuationEvidence(expectedGeneration) {
    let canonicalUrlObserved = false;
    try {
      canonicalUrlObserved = typeof ADAPTER.getCanonicalConversationUrl === "function"
        ? Boolean(ADAPTER.getCanonicalConversationUrl())
        : Boolean(chatGptConversationId());
    } catch (_) {}
    return {
      observed_generation: expectedGeneration,
      command_accepted: false,
      browser_online: true,
      resource_available: true,
      rejected: false,
      stable_resource_ref_observed: true,
      lifecycle_observed: true,
      canonical_url_observed: canonicalUrlObserved,
      accepted_message_observed: false,
      message_baseline_advanced: false,
      reasoning_effort_readback: null,
      required_apps_readback: [],
      generation_owner: null,
      generation_status_observed: false,
      generation_stopped: false,
    };
  }

  function adapterSupports(capability) {
    if (typeof ADAPTER.supportsCapability === "function") {
      return ADAPTER.supportsCapability(capability);
    }
    return ADAPTER.capabilities?.[String(capability || "")] === true;
  }

  function browserUnavailableEvidence(evidence, reason) {
    const safeReason = typeof reason === "string" && /^[a-z][a-z0-9_]{0,95}$/.test(reason)
      ? reason
      : "browser_actuation_reason_invalid";
    return {
      ...evidence,
      resource_available: false,
      result: { error: safeReason },
    };
  }

  // Fixed-shape, non-sensitive busy diagnostics: booleans and lengths only,
  // never composer or page text.
  function composerBusyProbe() {
    try {
      const input = ADAPTER.getInputEl();
      const raw = input ? String(input.innerText || input.textContent || "").replace(/\u200b/g, "").trim() : "";
      const placeholder = input
        ? String(input.querySelector("[data-placeholder]")?.getAttribute("data-placeholder")
          || input.getAttribute("aria-placeholder") || input.getAttribute("placeholder") || "").trim()
        : "";
      return {
        input_mounted: Boolean(input),
        input_has_content: Boolean(ADAPTER.inputHasContent()),
        input_text_length: Math.min(raw.length, 10000),
        input_text_equals_placeholder: Boolean(placeholder) && raw === placeholder,
        input_has_placeholder_node: Boolean(input?.querySelector?.(".placeholder, [data-placeholder]")),
        app_pill_count: Math.min(input ? input.querySelectorAll("[data-inline-selection-pill]").length : 0, 50),
        stop_control: stopButtons().length > 0,
        assistant_streaming: Boolean(assistantStreaming()),
        assistant_tools_in_progress: Boolean(assistantToolsInProgress()),
        busy_reason: composerBusyReason(),
        stop_candidate_raw_count: typeof ADAPTER.getStopButtonCandidates === "function"
          ? Math.min(ADAPTER.getStopButtonCandidates().length, 50) : null,
        ...(typeof ADAPTER.composerBusyProbeDetail === "function" ? ADAPTER.composerBusyProbeDetail() : {}),
      };
    } catch (_) {
      return { probe_failed: true };
    }
  }

  function browserRejectedEvidence(evidence, reason) {
    const safeReason = typeof reason === "string" && /^[a-z][a-z0-9_]{0,95}$/.test(reason)
      ? reason
      : "browser_actuation_reason_invalid";
    return {
      ...evidence,
      rejected: true,
      result: { error: safeReason },
    };
  }

  function providerMessageSnapshot(role) {
    try {
      if (typeof ADAPTER.getMessageSnapshot === "function") {
        const snapshot = ADAPTER.getMessageSnapshot(role) || {};
        return {
          messageId: typeof snapshot.messageId === "string" && snapshot.messageId ? snapshot.messageId : null,
          ...(ADAPTER.policy?.exactTurnReference === true && snapshot.exactMessageId === true
            ? { exactMessageId: true }
            : {}),
          text: String(snapshot.text || "").replace(/\s+/g, " ").trim(),
          count: Number.isSafeInteger(snapshot.count) && snapshot.count >= 0 ? snapshot.count : 0,
        };
      }
    } catch (_) {}
    const snapshot = latestDomMessageSnapshot(role);
    return {
      ...snapshot,
      count: conversationTurnNodesForRole(role).length,
    };
  }

  // The exact Unicode White_Space set Rust `str::trim()` / `split_whitespace()`
  // use. It is written out because JS `String.prototype.trim()` and `\s` differ
  // from Rust: JS trims U+FEFF but not U+0085 (NEL); Rust does the opposite.
  // Keeping the two languages on one explicit class is what makes the reported
  // acceptance digests comparable to the runtime's own hashes.
  const ACCEPTANCE_WHITESPACE = "\\t\\n\\v\\f\\r \\u0085\\u00a0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
  const ACCEPTANCE_WHITESPACE_CLASS = `[${ACCEPTANCE_WHITESPACE}]`;
  const ACCEPTANCE_TRIM_RE = new RegExp(`^${ACCEPTANCE_WHITESPACE_CLASS}+|${ACCEPTANCE_WHITESPACE_CLASS}+$`, "g");
  const ACCEPTANCE_SPLIT_RE = new RegExp(`${ACCEPTANCE_WHITESPACE_CLASS}+`, "gu");

  // Acceptance trim. Mirrors Rust `str::trim()` exactly (see above); never use
  // `String.prototype.trim()` for text whose digest must equal the runtime's.
  function acceptanceTrim(text) {
    return String(text ?? "").replace(ACCEPTANCE_TRIM_RE, "");
  }

  // Whitespace-canonical comparison form for exact submit acceptance. Mirrors
  // the runtime `browser_readback_text_canonical` (crates/herdr-mcp/src/mcp.rs):
  // NBSP/BOM become spaces and every Unicode White_Space run collapses to one
  // space, using the same class Rust `split_whitespace()` uses.
  function canonicalAcceptanceText(text) {
    return String(text || "").replace(/[\u00a0\ufeff]/g, " ")
      .split(ACCEPTANCE_SPLIT_RE).filter(Boolean).join(" ");
  }

  // A selected App reaches an accepted user turn as an inline chip whose text
  // form depends on the provider build: `@herdr-mcp`, `herdr-mcp`,
  // `$herdr-mcp` (the chip's prompt-link label), the same name under another
  // separator (`Herdr MCP`, `herdr_mcp`), and zero-width characters next to the
  // chip. Names are therefore compared as separator-delimited tokens: the token
  // sequence `herdr` + `mcp` is the App `herdr-mcp`, while a different provider
  // App id such as `herdrmcp` is not.
  const APP_MENTION_TOKEN_CHAR_RE = /[a-z0-9]/;
  // Separators allowed *between* the tokens of one App mention.
  const APP_MENTION_TOKEN_SEPARATOR_RE = new RegExp(
    `(?:${ACCEPTANCE_WHITESPACE_CLASS}|[@$_\\-]|[\\u200b-\\u200d\\u2060\\ufeff])`,
  );
  // Separators allowed *between* the App mention token and the body. Dashes and
  // underscores are deliberately excluded: a body may legitimately start with
  // `- ` and must not be swallowed by the pill normalization, and an empty
  // separator is never a boundary, so `@herdrmcp hello` is not a mention of the
  // App `herdr`.
  const APP_MENTION_BODY_SEPARATOR_RE = new RegExp(
    `(?:${ACCEPTANCE_WHITESPACE_CLASS}|[\\u200b-\\u200d\\u2060\\ufeff])`,
  );

  // Separator-delimited tokens of an App name, lowercased.
  function appMentionTokens(value) {
    return String(value ?? "").toLowerCase().split(/[^a-z0-9]+/).filter(Boolean);
  }

  // Consumed length of a leading App mention token for `tokens`, or 0 when the
  // text does not start with that App's mention. A mention starts the text, may
  // carry an `@`/`$` prefix, is separated from the body by a real separator (or
  // the end of the text), and its own tokens are delimiter-matched: a missing or
  // empty separator falls through to 0 instead of gluing the body onto the pill.
  function leadingAppMentionTokenLength(text, tokens) {
    if (!tokens.length) return 0;
    let index = text[0] === "@" || text[0] === "$" ? 1 : 0;
    for (let tokenIndex = 0; tokenIndex < tokens.length; tokenIndex += 1) {
      if (tokenIndex > 0) {
        const before = index;
        while (index < text.length && APP_MENTION_TOKEN_SEPARATOR_RE.test(text[index])) index += 1;
        if (index === before) return 0;
      }
      const token = tokens[tokenIndex];
      for (let characterIndex = 0; characterIndex < token.length; characterIndex += 1) {
        const character = String(text[index + characterIndex] ?? "").toLowerCase();
        if (character !== token[characterIndex]) return 0;
      }
      index += token.length;
    }
    const next = text[index];
    if (next !== undefined && !APP_MENTION_BODY_SEPARATOR_RE.test(next)) return 0;
    while (index < text.length && APP_MENTION_BODY_SEPARATOR_RE.test(text[index])) index += 1;
    return index;
  }

  // Strip only the leading App mention tokens the caller named, in every
  // provider rendering. This is the extension half of the pill-normalized
  // acceptance contract; the runtime accepts exactly these forms as an explicit
  // "App pill + text" expectation (browser_expected_acceptance_digests in
  // crates/herdr-mcp/src/mcp.rs), and the shared parity fixture
  // (tests/fixtures/browser-acceptance-digest-parity.json) pins both halves.
  // Only the App names the caller explicitly requested may ever be stripped, and
  // the longest one is tried first so a shorter App name that prefixes a longer
  // one can never eat part of the longer pill.
  function stripLeadingAppMentionTokens(text, apps) {
    const names = [...new Set((Array.isArray(apps) ? apps : [])
      .map((app) => appMentionTokens(app).join(" "))
      .filter(Boolean))]
      .sort((left, right) => right.length - left.length)
      .map((name) => name.split(" "));
    let body = acceptanceTrim(String(text || ""));
    if (!names.length) return body;
    for (let changed = true; changed;) {
      changed = false;
      for (const tokens of names) {
        const length = leadingAppMentionTokenLength(body, tokens);
        if (length > 0) {
          body = acceptanceTrim(body.slice(length));
          changed = true;
        }
      }
    }
    return body;
  }

  // Exact submit acceptance. The provider user text must equal what was
  // submitted on the whitespace-canonical form; a short prefix overlap is never
  // enough because a foreign turn can occur inside the outgoing prompt.
  function unwrapProseMirrorHttpLinks(text) {
    const raw = String(text || "");
    if (!raw.includes("http://") && !raw.includes("https://")) return raw;
    return raw
      .replace(/[\u200b-\u200d\u2060]+(?=(?:https?:\/\/|\[))/gi, "")
      .replace(/(https?:\/\/\S+?)[\u200b-\u200d\u2060]+/gi, "$1")
      .replace(/\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)/gi, (full, label, href) => {
        const cleanLabel = String(label || "").replace(/[\u200b-\u200d\u2060\ufeff]/g, "").trim();
        const cleanHref = String(href || "").replace(/[\u200b-\u200d\u2060\ufeff]/g, "").trim();
        const bareLabel = cleanLabel.replace(/^https?:\/\//i, "").replace(/\/+$/, "");
        const bareHref = cleanHref.replace(/^https?:\/\//i, "").replace(/\/+$/, "");
        if (cleanLabel === cleanHref || (bareLabel && bareLabel === bareHref)) {
          return cleanHref;
        }
        return full;
      });
  }

  function extractDomNodeTextWithHttpLinks(root) {
    if (!root) return "";
    if (typeof root.cloneNode !== "function" || typeof root.querySelectorAll !== "function") {
      return unwrapProseMirrorHttpLinks(String(root.innerText || root.textContent || ""));
    }
    try {
      const clone = root.cloneNode(true);
      for (const node of clone.querySelectorAll(
        'a[href^="http://"], a[href^="https://"], [data-prompt-link-href^="http://"], [data-prompt-link-href^="https://"], [data-inline-selection-pill]',
      )) {
        if (node.getAttribute?.("data-symbol") === "ecosystemMention" || node.hasAttribute?.("data-keyword")) {
          continue;
        }
        const href = String(
          node.getAttribute?.("data-prompt-link-href")
          || node.getAttribute?.("href")
          || node.getAttribute?.("data-url")
          || node.querySelector?.('a[href^="http://"], a[href^="https://"]')?.getAttribute?.("href")
          || "",
        ).trim();
        if (!/^https?:\/\/\S+$/i.test(href)) continue;
        const visible = String(node.textContent || "").replace(/[\u200b-\u200d\u2060\ufeff]/g, "").trim();
        if (visible !== href) {
          node.textContent = href;
        }
      }
      return unwrapProseMirrorHttpLinks(String(clone.innerText || clone.textContent || ""));
    } catch (_) {
      return unwrapProseMirrorHttpLinks(String(root.innerText || root.textContent || ""));
    }
  }

  function normalizeBareUrlsAgainstSubmitted(observed, submitted) {
    const rawObserved = String(observed || "");
    const rawSubmitted = String(submitted || "");
    if (!rawObserved || !rawSubmitted || !/https?:\/\/\S+/i.test(rawSubmitted)) return rawObserved;
    let next = unwrapProseMirrorHttpLinks(rawObserved);
    const urls = rawSubmitted.match(/https?:\/\/\S+/gi) || [];
    for (const rawUrl of urls) {
      const cleanUrl = rawUrl.replace(/[),.;!?]+$/, "");
      const bare = cleanUrl.replace(/^https?:\/\//i, "").replace(/\/+$/, "");
      if (!bare) continue;
      if (!next.includes(cleanUrl)) {
        const withSlash = `${cleanUrl.replace(/\/+$/, "")}/`;
        if (next.includes(withSlash)) {
          next = next.split(withSlash).join(cleanUrl);
        } else if (next.includes(bare)) {
          next = next.split(bare).join(cleanUrl);
        }
      }
    }
    return next;
  }

  function providerUserTextMatchesSubmitted(observedText, baseline) {
    if (!baseline) return false;
    const observed = canonicalAcceptanceText(observedText);
    if (!observed) return false;
    const submitted = canonicalAcceptanceText(baseline.messageText);
    const composer = canonicalAcceptanceText(baseline.composer);
    if (submitted && observed === submitted) return true;
    if (composer && observed === composer) return true;
    if (!submitted) return false;
    const stripped = stripLeadingAppMentionTokens(observedText, baseline.selectedApps);
    if (canonicalAcceptanceText(stripLeadingAppMentionTokens(observedText, baseline.selectedApps)) === submitted) return true;
    return canonicalAcceptanceText(normalizeBareUrlsAgainstSubmitted(stripped, submitted)) === submitted;
  }

  // sha256 digests of the exact accepted provider user text so the runtime can
  // re-verify acceptance instead of trusting this content script's detection.
  // Any failure returns no digests, and the runtime then stays uncertain.
  async function providerAcceptanceDigests(observedText, apps) {
    try {
      const hex = async (text) => [...new Uint8Array(await crypto.subtle.digest(
        "SHA-256",
        new TextEncoder().encode(text),
      ))].map((byte) => byte.toString(16).padStart(2, "0")).join("");
      const full = acceptanceTrim(observedText);
      const body = acceptanceTrim(stripLeadingAppMentionTokens(full, apps));
      if (!full || !body) return {};
      return {
        accepted_user_text_sha256: await hex(full),
        accepted_user_body_sha256: await hex(body),
        accepted_user_text_canonical_sha256: await hex(canonicalAcceptanceText(full)),
        accepted_user_body_canonical_sha256: await hex(canonicalAcceptanceText(body)),
        accepted_user_text_length: full.length,
        accepted_user_body_length: body.length,
      };
    } catch (_) {
      return {};
    }
  }

  function exactDomAcceptedUserMessageRef(beforeDom, afterDom, message, requiredApps = []) {
    if (afterDom?.exactMessageId !== true
        || typeof afterDom.messageId !== "string"
        || !afterDom.messageId
        || afterDom.messageId === beforeDom?.messageId) {
      return null;
    }
    const matches = providerUserTextMatchesSubmitted(afterDom.text, {
      messageText: message,
      composer: "",
      selectedApps: requiredApps,
    });
    return matches ? afterDom.messageId : null;
  }

  function providerCanonicalConversationObserved() {
    try {
      if (typeof ADAPTER.getCanonicalConversationUrl === "function") {
        return Boolean(ADAPTER.getCanonicalConversationUrl());
      }
    } catch (_) {}
    return Boolean(chatGptConversationId());
  }

  function visibleChatGptArchiveMenuItem() {
    const labels = /^(归档|Archive|アーカイブ)$/i;
    return [...document.querySelectorAll('[role="menuitem"]')].find((item) => (
      ADAPTER.elementVisible(item)
      && labels.test(normText(item.innerText || item.textContent || ""))
    )) || null;
  }

  // Radix dropdown triggers open on pointerdown, not on a bare click() (live
  // 0.1.177 evidence: header `更多` click() left the menu closed). Send the
  // pointer sequence a real primary-button press produces, then click.
  function pressMenuTrigger(button) {
    const init = { bubbles: true, cancelable: true, button: 0, buttons: 1, pointerType: "mouse", isPrimary: true };
    try { button.dispatchEvent(new PointerEvent("pointerdown", init)); } catch (_) {}
    try { button.dispatchEvent(new MouseEvent("mousedown", init)); } catch (_) {}
    try { button.dispatchEvent(new PointerEvent("pointerup", { ...init, buttons: 0 })); } catch (_) {}
    try { button.dispatchEvent(new MouseEvent("mouseup", { ...init, buttons: 0 })); } catch (_) {}
    if (button.getAttribute("aria-expanded") !== "true") button.click();
  }

  async function openChatGptArchiveMenu(verifyIdentity = null) {
    const stillAllowed = async () => {
      if (typeof verifyIdentity === "function") {
        return Boolean((await verifyIdentity())?.ok);
      }
      if (typeof verifyActiveActuationGuard === "function") {
        return Boolean((await verifyActiveActuationGuard())?.ok);
      }
      return true;
    };
    const moreLabels = /^(更多|More|その他)$/i;
    const buttons = [...document.querySelectorAll('button[aria-haspopup="menu"], button[aria-label]')];
    const headerMore = buttons.find((button) => (
      ADAPTER.elementVisible(button)
      && moreLabels.test(normText(button.getAttribute("aria-label") || button.textContent || ""))
    ));
    if (headerMore) {
      if (!(await stillAllowed())) return null;
      pressMenuTrigger(headerMore);
      const deadline = Date.now() + 1500;
      do {
        const item = visibleChatGptArchiveMenuItem();
        if (item) return item;
        await wait(50);
        if (!(await stillAllowed())) return null;
      } while (Date.now() < deadline);
    }

    const anchor = chatGptCurrentConversationAnchor();
    const row = anchor?.closest?.("li") || anchor?.parentElement || null;
    const options = [...(row?.querySelectorAll?.('button[aria-label]') || [])].find((button) => {
      const label = normText(button.getAttribute("aria-label") || "");
      return ADAPTER.elementVisible(button)
        && /(?:对话选项|conversation options|chat options|チャット.*オプション)/i.test(label);
    });
    if (!options) return null;
    if (!(await stillAllowed())) return null;
    pressMenuTrigger(options);
    const deadline = Date.now() + 1500;
    do {
      const item = visibleChatGptArchiveMenuItem();
      if (item) return item;
      await wait(50);
      if (!(await stillAllowed())) return null;
    } while (Date.now() < deadline);
    return null;
  }

  // ---- Deferred self-archive ----
  // A ChatGPT assistant that calls browser_session.archive during its own
  // response turn cannot archive mid-turn: the provider archive menu is not
  // safe to actuate while the source turn is still generating, and the model is
  // blocked on this very tool result. Persist the exact self-archive intent and
  // execute it once the turn settles. The durable intent is keyed by the exact
  // idempotency key so a duplicate request cannot double-actuate, and a stale
  // session/generation drops the intent instead of guessing.
  const PENDING_SELF_ARCHIVE_STORAGE_KEY = "herdrPendingSelfArchiveV1";
  const PENDING_SELF_ARCHIVE_POLL_MS = 1000;
  const PENDING_SELF_ARCHIVE_MAX_WAIT_MS = 10 * 60 * 1000;

  function readPendingSelfArchives() {
    try {
      const raw = sessionStorage.getItem(PENDING_SELF_ARCHIVE_STORAGE_KEY);
      const parsed = raw ? JSON.parse(raw) : null;
      const list = Array.isArray(parsed) ? parsed : [];
      return list.filter((item) => (
        item
        && typeof item.idempotencyKey === "string" && item.idempotencyKey
        && typeof item.sessionRef === "string" && item.sessionRef
        && Number.isSafeInteger(item.generation) && item.generation > 0
        && typeof item.conversationId === "string" && item.conversationId
        && typeof item.requestedAt === "number"
      ));
    } catch (_) {
      return [];
    }
  }

  function writePendingSelfArchives(list) {
    try {
      if (list.length === 0) sessionStorage.removeItem(PENDING_SELF_ARCHIVE_STORAGE_KEY);
      else sessionStorage.setItem(PENDING_SELF_ARCHIVE_STORAGE_KEY, JSON.stringify(list));
    } catch (_) {
      // Fail closed: an unpersisted intent must never be treated as durable.
      return false;
    }
    return true;
  }

  function enqueuePendingSelfArchive(params, sessionRef, generation, conversationId) {
    const idempotencyKey = typeof params.idempotency_key === "string" ? params.idempotency_key : "";
    if (!idempotencyKey) return false;
    const accountNativeIdentity = typeof registeredAccountNativeIdentity === "string"
        && registeredAccountNativeIdentity
      ? registeredAccountNativeIdentity
      : null;
    const list = readPendingSelfArchives();
    const existing = list.find((item) => item.idempotencyKey === idempotencyKey);
    if (existing) {
      // Same logical archive: refresh the still-authoritative identity, but do
      // not enqueue or actuate a second archive.
      existing.sessionRef = sessionRef;
      existing.generation = generation;
      existing.conversationId = conversationId;
      if (accountNativeIdentity) existing.accountNativeIdentity = accountNativeIdentity;
      return writePendingSelfArchives(list);
    }
    list.push({
      idempotencyKey,
      sessionRef,
      generation,
      conversationId,
      ...(accountNativeIdentity ? { accountNativeIdentity } : {}),
      requestedAt: Date.now(),
    });
    return writePendingSelfArchives(list);
  }

  function removePendingSelfArchive(idempotencyKey) {
    const list = readPendingSelfArchives().filter((item) => item.idempotencyKey !== idempotencyKey);
    writePendingSelfArchives(list);
  }

  function pendingSelfArchiveAlreadyClicked(idempotencyKey) {
    if (!idempotencyKey) return false;
    return readPendingSelfArchives().some((item) => (
      item.idempotencyKey === idempotencyKey && item.deliveryAttempted === true
    ));
  }

  // Claims the one-shot delivery for an intent and returns whether this call
  // newly claimed it. A claim must be persisted and verified before the archive
  // click is dispatched, and an already-claimed key returns false so a
  // concurrent same-key call cannot click a second time.
  function markPendingSelfArchiveClicked(idempotencyKey, sessionRef, generation, conversationId) {
    if (!idempotencyKey) return false;
    const list = readPendingSelfArchives();
    const existing = list.find((item) => item.idempotencyKey === idempotencyKey);
    if (existing) {
      if (existing.deliveryAttempted === true) return false;
      existing.sessionRef = sessionRef;
      existing.generation = generation;
      existing.conversationId = conversationId;
      existing.deliveryAttempted = true;
    } else {
      list.push({
        idempotencyKey,
        sessionRef,
        generation,
        conversationId,
        requestedAt: Date.now(),
        deliveryAttempted: true,
      });
    }
    return writePendingSelfArchives(list) && pendingSelfArchiveAlreadyClicked(idempotencyKey);
  }

  // A clicked intent is terminal: the provider readback may be inconclusive, but
  // the archive click has already been dispatched, so only an intent that is
  // still clearly undelivered may keep a retry alive.
  function hasRetryablePendingSelfArchive() {
    return readPendingSelfArchives().some((item) => item.deliveryAttempted !== true);
  }

  let pendingSelfArchiveDrainTimer = null;
  let pendingSelfArchiveDraining = false;
  function schedulePendingSelfArchiveDrain() {
    if (pendingSelfArchiveDrainTimer || pendingSelfArchiveDraining) return;
    pendingSelfArchiveDrainTimer = setTimeout(() => {
      pendingSelfArchiveDrainTimer = null;
      void drainPendingSelfArchives();
    }, PENDING_SELF_ARCHIVE_POLL_MS);
  }

  async function verifyArchiveActuationIdentity(guard = null, expected = null, reasonPrefix = "browser_archive") {
    const resolvedGuard = guard
      || (typeof activeActuationGuard === "function" ? activeActuationGuard() : null);
    if (resolvedGuard) {
      if (resolvedGuard.identityInvalidated) {
        return {
          ok: false,
          reason: resolvedGuard.failureReason || `${reasonPrefix}_account_mismatch`,
        };
      }
      if (typeof resolvedGuard.verify === "function") {
        const check = await resolvedGuard.verify();
        if (!check?.ok) {
          return {
            ok: false,
            reason: check?.reason || `${reasonPrefix}_account_mismatch`,
          };
        }
      }
    }
    const expectedSession = typeof expected?.sessionRef === "string" ? expected.sessionRef : "";
    if (expectedSession && typeof registeredBrowserSessionRef !== "undefined"
        && registeredBrowserSessionRef !== expectedSession) {
      return { ok: false, reason: `${reasonPrefix}_account_mismatch` };
    }
    const expectedGen = expected?.generation;
    if (Number.isSafeInteger(expectedGen) && typeof registeredBrowserGeneration !== "undefined"
        && registeredBrowserGeneration !== expectedGen) {
      return { ok: false, reason: `${reasonPrefix}_generation_mismatch` };
    }
    const expectedConvId = typeof expected?.conversationId === "string" ? expected.conversationId : "";
    if (expectedConvId && chatGptConversationId() !== expectedConvId) {
      return { ok: false, reason: `${reasonPrefix}_identity_mismatch` };
    }
    if (!resolvedGuard && (typeof ADAPTER?.getAccountObservation === "function"
        || typeof ADAPTER?.getAccountNativeIdentity === "function")) {
      const trackedAcct = typeof registeredAccountNativeIdentity !== "undefined"
        ? registeredAccountNativeIdentity
        : null;
      const expectedAcct = (typeof expected?.accountNativeIdentity === "string"
          && expected.accountNativeIdentity)
        ? expected.accountNativeIdentity
        : trackedAcct;
      if (!expectedAcct) {
        return { ok: false, reason: `${reasonPrefix}_account_unavailable` };
      }
      const hasTimers = typeof setTimeout === "function" && typeof clearTimeout === "function";
      let timer = null;
      let liveIdentity = null;
      try {
        const readTask = (async () => {
          if (typeof ADAPTER.getAccountObservation === "function") {
            const observed = await ADAPTER.getAccountObservation(1500);
            return typeof observed?.nativeIdentity === "string" && observed.nativeIdentity.trim()
              ? observed.nativeIdentity.trim()
              : null;
          }
          const value = await ADAPTER.getAccountNativeIdentity(1500);
          return typeof value === "string" && value.trim() ? value.trim() : null;
        })().catch(() => null);
        liveIdentity = hasTimers
          ? await Promise.race([
              readTask,
              new Promise((resolve) => { timer = setTimeout(() => resolve(null), 1500); }),
            ])
          : await readTask;
      } finally {
        if (timer !== null) clearTimeout(timer);
      }
      if (!liveIdentity) {
        if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
        return { ok: false, reason: `${reasonPrefix}_account_unavailable` };
      }
      if (liveIdentity !== expectedAcct) {
        if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(liveIdentity);
        return { ok: false, reason: `${reasonPrefix}_account_mismatch` };
      }
      if (expectedSession && typeof registeredBrowserSessionRef !== "undefined"
          && registeredBrowserSessionRef !== expectedSession) {
        return { ok: false, reason: `${reasonPrefix}_account_mismatch` };
      }
      if (Number.isSafeInteger(expectedGen) && typeof registeredBrowserGeneration !== "undefined"
          && registeredBrowserGeneration !== expectedGen) {
        return { ok: false, reason: `${reasonPrefix}_generation_mismatch` };
      }
      if (expectedConvId && chatGptConversationId() !== expectedConvId) {
        return { ok: false, reason: `${reasonPrefix}_identity_mismatch` };
      }
    }
    return { ok: true };
  }

  async function actuateChatGptArchive(conversationId, identity, { durableAuthority = false, actuationGuard = null } = {}) {
    const idempotencyKey = typeof identity?.idempotencyKey === "string" ? identity.idempotencyKey : "";
    if (!durableAuthority && pendingSelfArchiveAlreadyClicked(idempotencyKey)) {
      // This exact key already dispatched an archive click whose readback was
      // inconclusive. Never click a second time; stay honest about uncertainty.
      return { outcome: "uncertain", delivered: true };
    }
    const expectedIdentity = {
      sessionRef: identity?.sessionRef,
      generation: identity?.generation,
      conversationId,
      accountNativeIdentity: identity?.accountNativeIdentity,
    };
    const preReadCheck = await verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive");
    if (!preReadCheck.ok) {
      return { outcome: "unavailable", delivered: false, reason: preReadCheck.reason };
    }
    const existing = await fetchChatGptConversation({
      conversationId,
      timeoutMs: 2500,
    }).catch(() => ({ ok: false }));
    const postPreflightCheck = await verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive");
    if (!postPreflightCheck.ok) {
      return { outcome: "unavailable", delivered: false, reason: postPreflightCheck.reason };
    }
    if (existing?.ok && existing?.body?.is_archived === true) {
      return { outcome: "applied", delivered: false, alreadyArchived: true };
    }
    // A rate-limited preflight read is not evidence of current state, so the
    // archive must not proceed to a mutation it could not verify afterwards.
    // Reject before the one-shot claim is taken; nothing was mutated.
    if (existing?.status === 429 || existing?.reason === "http-429") {
      return { outcome: "rejected", delivered: false, rateLimited: true };
    }
    // Some conversations (live: uncertain-create workers J1/K1/A1) never expose
    // the header options menu. Fall back to ChatGPT's own conversation PATCH
    // (the same endpoint title projection uses), under the same one-shot claim.
    const archive = await openChatGptArchiveMenu(
      () => verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive"),
    );
    const postMenuCheck = await verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive");
    if (!postMenuCheck.ok) {
      return { outcome: "unavailable", delivered: false, reason: postMenuCheck.reason };
    }
    const viaApi = !archive;
    let apiToken = null;
    if (viaApi) {
      apiToken = typeof readChatGptAccessToken === "function"
        ? String(await readChatGptAccessToken(4000).catch(() => null) || "")
        : "";
      const postTokenCheck = await verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive");
      if (!postTokenCheck.ok) {
        return { outcome: "unavailable", delivered: false, reason: postTokenCheck.reason };
      }
      if (!apiToken) {
        return { outcome: "rejected", delivered: false };
      }
    }
    // Converge the one-shot rule here, before the real click: persist and verify
    // the delivery claim first, so a reload or same-key re-entry inside the
    // click/poll window cannot replay it and an unpersistable claim never
    // mutates the provider.
    if (!durableAuthority
        && !markPendingSelfArchiveClicked(idempotencyKey, identity?.sessionRef, identity?.generation, conversationId)) {
      // Synchronous re-check after the menu await: a concurrent same-key call
      // may have claimed the delivery while this call waited. An already-claimed
      // key stays uncertain/delivered; otherwise the claim could not be
      // persisted and this call must fail closed without mutating.
      return pendingSelfArchiveAlreadyClicked(idempotencyKey)
        ? { outcome: "uncertain", delivered: true }
        : { outcome: "rejected", delivered: false };
    }
    try {
      if (viaApi) {
        if (!apiToken || apiToken.length > 4096) return { outcome: "uncertain", delivered: true };
        actuationGuard?.noteAttempted?.();
        let response = null;
        try {
          response = await fetch(`/backend-api/conversation/${encodeURIComponent(conversationId)}`, {
            method: "PATCH",
            credentials: "include",
            cache: "no-store",
            redirect: "error",
            headers: { accept: "application/json", "content-type": "application/json", authorization: `Bearer ${apiToken}` },
            body: JSON.stringify({ is_archived: true }),
          });
        } catch (_) {
          // The request may have reached the provider before the transport
          // failed; the one-shot claim is already persisted, so stay uncertain
          // and never re-mutate.
          return { outcome: "uncertain", delivered: true };
        }
        const postPatchCheck = await verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive");
        if (!postPatchCheck.ok) {
          return { outcome: "uncertain", delivered: true, reason: postPatchCheck.reason };
        }
        if (response?.ok !== true) {
          const status = Number(response?.status || 0);
          // 429 and 5xx mean the provider may have applied the archive before
          // throttling or failing the response: delivered but unproven. The
          // one-shot claim keeps this terminal, so it is never re-mutated.
          if (status === 429 || status >= 500 || status === 0) {
            return { outcome: "uncertain", delivered: true };
          }
          // A definitive non-429 4xx rejection was not applied. The claim is
          // already persisted, so the same logical archive is not replayed.
          return { outcome: "rejected", delivered: true, rejectedStatus: status };
        }
      } else {
        actuationGuard?.noteAttempted?.();
        archive.click();
      }
    } catch (_) {
      return { outcome: "uncertain", delivered: true };
    }
    const deadline = Date.now() + 6000;
    do {
      const archived = await fetchChatGptConversation({ conversationId, timeoutMs: 2500 }).catch(() => ({ ok: false }));
      const postReadbackCheck = await verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive");
      if (!postReadbackCheck.ok) {
        return { outcome: "uncertain", delivered: true, reason: postReadbackCheck.reason };
      }
      if (archived?.ok && archived.body?.is_archived === true) return { outcome: "applied", delivered: true };
      await wait(200);
      const postWaitCheck = await verifyArchiveActuationIdentity(actuationGuard, expectedIdentity, "browser_archive");
      if (!postWaitCheck.ok) {
        return { outcome: "uncertain", delivered: true, reason: postWaitCheck.reason };
      }
    } while (Date.now() < deadline);
    return { outcome: "uncertain", delivered: true };
  }

  async function drainPendingSelfArchives() {
    if (pendingSelfArchiveDraining) return;
    pendingSelfArchiveDraining = true;
    try {
      const pending = readPendingSelfArchives();
      if (pending.length === 0) return;
      if (isTurnInProgress()
          || !registeredBrowserSessionRef
          || !Number.isSafeInteger(registeredBrowserGeneration)) {
        // Still the assistant's own turn, or the page route has not registered
        // its exact identity yet (e.g. after a reload): keep the intent
        // persisted and retry instead of dropping it.
        if (hasRetryablePendingSelfArchive()) schedulePendingSelfArchiveDrain();
        return;
      }
      for (const record of pending) {
        const accountMatches = !record.accountNativeIdentity
          || typeof registeredAccountNativeIdentity === "undefined"
          || record.accountNativeIdentity === registeredAccountNativeIdentity;
        const stillCurrent = record.sessionRef === registeredBrowserSessionRef
          && record.generation === registeredBrowserGeneration
          && record.conversationId === chatGptConversationId()
          && accountMatches;
        if (!stillCurrent || Date.now() - record.requestedAt > PENDING_SELF_ARCHIVE_MAX_WAIT_MS) {
          // Fail closed: never actuate an archive for a superseded identity.
          removePendingSelfArchive(record.idempotencyKey);
          continue;
        }
        if (record.deliveryAttempted === true) {
          // A previous drain already dispatched this archive click and the
          // provider readback stayed inconclusive. Keep the intent terminal:
          // replaying it could archive a conversation twice.
          continue;
        }
        const attempt = await actuateChatGptArchive(record.conversationId, record);
        // A verified archive drops the intent. An uncertain or rejected attempt
        // is not applied: any delivery claim was persisted before the click, so
        // nothing here may report it as applied or replay it.
        if (attempt.outcome === "applied") {
          removePendingSelfArchive(record.idempotencyKey);
        }
      }
    } finally {
      pendingSelfArchiveDraining = false;
      // A record may have been enqueued while this drain was running, or an
      // attempt may still be clearly undelivered; retry only those until the
      // bounded wait expires. A clicked/unverified intent never keeps a timer.
      if (hasRetryablePendingSelfArchive()) schedulePendingSelfArchiveDrain();
    }
  }

  async function performChatGptSessionArchive(command, evidence, actuationGuard = null) {
    // Capability gate, not a provider-name gate: the adapter that declares
    // `sessionArchive` owns the implementation below.
    if (!adapterSupports("sessionArchive")) {
      return browserUnavailableEvidence(evidence, "browser_archive_provider_unavailable");
    }
    const params = command?.params && typeof command.params === "object" ? command.params : {};
    const sessionRef = typeof params.session_ref === "string" ? params.session_ref : "";
    const conversationId = chatGptConversationId();
    if (!sessionRef || sessionRef !== registeredBrowserSessionRef || !conversationId) {
      return browserUnavailableEvidence(evidence, "browser_archive_session_unavailable");
    }
    if (evidence.observed_generation !== registeredBrowserGeneration) {
      return browserUnavailableEvidence(evidence, "browser_archive_generation_unavailable");
    }
    const preCheck = await verifyArchiveActuationIdentity(actuationGuard, {
      sessionRef,
      generation: registeredBrowserGeneration,
      conversationId,
    }, "browser_archive");
    if (!preCheck.ok) {
      return browserUnavailableEvidence(evidence, preCheck.reason);
    }
    const idempotencyKey = typeof params.idempotency_key === "string" ? params.idempotency_key : "";
    const durableAuthority = command?.durable_archive === true;
    if (isTurnInProgress()) {
      if (durableAuthority) {
        // Runtime SQLite already owns this intent. Never copy a durable claim
        // into page-local sessionStorage: tell the runtime no provider actuation
        // occurred so it can return the intent to pending and re-arm after idle.
        return {
          ...browserRejectedEvidence(evidence, "browser_archive_turn_in_progress"),
          command_accepted: false,
          stable_resource_ref_observed: true,
          lifecycle_observed: false,
        };
      }
      // The authoritative self-archive request is accepted and persisted now;
      // it executes once the source turn is no longer in progress.
      if (!enqueuePendingSelfArchive(params, sessionRef, registeredBrowserGeneration, conversationId)) {
        return browserRejectedEvidence(evidence, "browser_archive_intent_storage_unavailable");
      }
      schedulePendingSelfArchiveDrain();
      evidence.command_accepted = true;
      evidence.stable_resource_ref_observed = true;
      evidence.lifecycle_observed = false;
      return evidence;
    }
    const attempt = await actuateChatGptArchive(conversationId, {
      idempotencyKey,
      sessionRef,
      generation: registeredBrowserGeneration,
    }, { durableAuthority, actuationGuard });
    if (attempt.outcome === "unavailable") {
      return browserUnavailableEvidence(evidence, attempt.reason || "browser_archive_account_mismatch");
    }
    if (attempt.outcome === "rejected") {
      return browserRejectedEvidence(
        evidence,
        attempt.rateLimited === true ? "rate_limited" : "browser_archive_control_unavailable",
      );
    }
    evidence.command_accepted = true;
    evidence.resource_available = true;
    evidence.stable_resource_ref_observed = true;
    if (attempt.outcome === "applied") {
      evidence.lifecycle_observed = true;
      if (attempt.alreadyArchived === true) {
        evidence.result = { is_archived: true, already_archived: true };
      }
    } else {
      evidence.lifecycle_observed = false;
      if (attempt.reason) evidence.result = { error: attempt.reason };
    }
    return evidence;
  }

  async function performChatGptSessionArchiveStatus(command, evidence, actuationGuard = null) {
    if (!adapterSupports("sessionArchiveStatus")) {
      return browserUnavailableEvidence(evidence, "browser_archive_status_provider_unavailable");
    }
    const params = command?.params && typeof command.params === "object" ? command.params : {};
    const sessionRef = typeof params.session_ref === "string" ? params.session_ref : "";
    const conversationId = chatGptConversationId();
    if (!sessionRef || sessionRef !== registeredBrowserSessionRef || !conversationId) {
      return browserUnavailableEvidence(evidence, "browser_archive_status_session_unavailable");
    }
    if (evidence.observed_generation !== registeredBrowserGeneration) {
      return browserUnavailableEvidence(evidence, "browser_archive_status_generation_unavailable");
    }
    const statusExpected = {
      sessionRef,
      generation: registeredBrowserGeneration,
      conversationId,
    };
    const preStatusCheck = await verifyArchiveActuationIdentity(actuationGuard, statusExpected, "browser_archive_status");
    if (!preStatusCheck.ok) {
      return browserUnavailableEvidence(evidence, preStatusCheck.reason);
    }
    evidence.command_accepted = true;
    evidence.stable_resource_ref_observed = true;
    // Late-acceptance readback runs right after a slow create, while the
    // conversation may still be streaming; give it a longer bounded window
    // and one retry. Plain archive-status keeps its short budget.
    const lateReadback = params.readback_accepted === true;
    let readback = null;
    for (let attempt = 0; attempt < (lateReadback ? 2 : 1); attempt += 1) {
      readback = await fetchChatGptConversation({
        conversationId,
        timeoutMs: lateReadback ? 10000 : 2500,
      }).catch(() => ({ ok: false }));
      const postAttemptCheck = await verifyArchiveActuationIdentity(actuationGuard, statusExpected, "browser_archive_status");
      if (!postAttemptCheck.ok) {
        return browserUnavailableEvidence({ ...evidence, command_accepted: false, lifecycle_observed: false }, postAttemptCheck.reason);
      }
      if (readback?.ok) break;
    }
    if (readback?.ok && typeof readback?.body?.is_archived === "boolean") {
      evidence.lifecycle_observed = true;
      evidence.result = {
        is_archived: readback.body.is_archived,
        archive_state: readback.body.is_archived ? "archived" : "active",
        readback_source: "conversation",
      };
      if (params.readback_accepted === true) {
        // Late-acceptance readback for an uncertain session.create: report the
        // conversation's only user message id plus a digest of its text, so
        // the runtime can match it to the exact create message without resend.
        // More than one user message means the identity is ambiguous: omit.
        // Live H1: ChatGPT also stores hidden user-role context nodes (for the
        // selected App) next to the typed message, so count only visible text
        // user messages, and hash only their string parts.
        // The archive readback above is the conversations *list* item (no
        // mapping). Fetch the conversation detail once for the user turn.
        const detail = await fetchChatGptConversationDetail({ conversationId, timeoutMs: 10000 })
          .catch(() => ({ ok: false }));
        const postDetailCheck = await verifyArchiveActuationIdentity(actuationGuard, statusExpected, "browser_archive_status");
        if (!postDetailCheck.ok) {
          return browserUnavailableEvidence({ ...evidence, command_accepted: false, lifecycle_observed: false }, postDetailCheck.reason);
        }
        if (!detail?.ok) {
          const detailError = String(detail?.reason || detail?.error || "");
          evidence.result.readback_detail_error = /^[a-z0-9_-]{1,48}$/.test(detailError) ? detailError : "unavailable";
        }
        const allUsers = Object.values((detail?.ok && detail.body?.mapping) || {})
          .map((node) => node?.message)
          .filter((message) => message?.author?.role === "user" && typeof message?.id === "string");
        const users = allUsers.filter((message) => message?.metadata?.is_visually_hidden_from_conversation !== true
          && (message?.content?.content_type === "text" || message?.content?.content_type === "multimodal_text")
          && Array.isArray(message?.content?.parts)
          && message.content.parts.some((part) => typeof part === "string" && part.trim()));
        evidence.result.readback_user_counts = { all: allUsers.length, visible: users.length };
        const parts = users.length === 1 ? users[0].content.parts.filter((part) => typeof part === "string") : null;
        if (parts && parts.length) {
          try {
            const hex = async (text) => [...new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text)))]
              .map((byte) => byte.toString(16).padStart(2, "0")).join("");
            evidence.result.accepted_user_message_ref = users[0].id;
            // App identity for late acceptance must come from the same accepted
            // provider message as the ref and the digests above, and only from
            // provider-owned inline mentions with a non-empty path. When it
            // cannot be proven, the runtime keeps the reservation Uncertain
            // rather than accepting an unverified App.
            const acceptedApps = (typeof ADAPTER.getAcceptedUserAppIdentity === "function")
              ? ADAPTER.getAcceptedUserAppIdentity(users[0].id)
              : [];
            evidence.required_apps_readback = Array.isArray(acceptedApps)
              ? acceptedApps.map((app) => app.name)
              : [];
            if (acceptedApps.length) evidence.result.accepted_user_apps = acceptedApps;
            // The stored text can carry the selected App mention as a leading
            // token (live E1: `herdr` pill before the body). Only the App names
            // the caller *explicitly requested* may be stripped: a pill for any
            // other App must keep its body different from the create message, so
            // a create without `--required-app` can never be promoted from an
            // unrelated App's turn. String parts are joined with a real
            // separator (the same way the transcript is sampled) so a separate
            // pill part can never glue itself onto the body.
            const requestedApps = Array.isArray(params.required_apps) ? params.required_apps : [];
            const full = acceptanceTrim(parts.join("\n"));
            const body = acceptanceTrim(stripLeadingAppMentionTokens(full, requestedApps));
            evidence.result.accepted_user_text_sha256 = await hex(full);
            evidence.result.accepted_user_body_sha256 = await hex(body);
            // Whitespace-canonical digests: ChatGPT re-renders composer line
            // breaks when storing the turn. Mirrors the runtime's
            // browser_readback_text_canonical through the same shared helpers
            // used for the submit acceptance digests.
            evidence.result.accepted_user_text_canonical_sha256 = await hex(canonicalAcceptanceText(full));
            evidence.result.accepted_user_body_canonical_sha256 = await hex(canonicalAcceptanceText(body));
            evidence.result.accepted_user_text_length = full.length;
            evidence.result.accepted_user_body_length = body.length;
          } catch (_) {}
        }
      }
      return evidence;
    }
    const archivedList = await fetchChatGptArchivedConversationList({
      timeoutMs: 3000,
    }).catch(() => ({ ok: false }));
    const postListCheck = await verifyArchiveActuationIdentity(actuationGuard, statusExpected, "browser_archive_status");
    if (!postListCheck.ok) {
      return browserUnavailableEvidence({ ...evidence, command_accepted: false, lifecycle_observed: false }, postListCheck.reason);
    }
    const archived = archivedList?.ok
      && Array.isArray(archivedList.items)
      && archivedList.items.some((item) => {
        const id = String(item?.id || item?.conversation_id || "");
        return id === conversationId;
      });
    if (archived) {
      evidence.lifecycle_observed = true;
      evidence.result = {
        is_archived: true,
        archive_state: "archived",
        readback_source: "archive_list",
      };
      return evidence;
    }
    evidence.lifecycle_observed = false;
    evidence.result = { error: "browser_archive_status_readback_unavailable" };
    const readbackError = String(readback?.reason || readback?.error || "");
    if (/^[a-z0-9_-]{1,48}$/.test(readbackError)) evidence.result.readback_error = readbackError;
    if (Number.isSafeInteger(readback?.retryAfterS)) evidence.result.readback_retry_after_s = readback.retryAfterS;
    return evidence;
  }

  function chatGptDispatchBaselineRejectionReason(snapshot) {
    // The returned error is a fixed enum: never forward URLs, status bodies,
    // user messages, or raw Provider errors. This remains a pre-send refusal.
    if (snapshot?.ok && !snapshot.userMessageId) return "browser_dispatch_baseline_user_id_missing";
    const reason = String(snapshot?.reason || "");
    if (reason === "http-429") return "browser_dispatch_baseline_http429";
    if (reason === "auth" || reason === "http-401") return "browser_dispatch_baseline_auth";
    if (reason === "http-403") return "browser_dispatch_baseline_forbidden";
    if (reason === "http-404") return "browser_dispatch_baseline_not_found";
    if (reason === "timeout") return "browser_dispatch_baseline_timeout";
    if (reason === "fetch-failed") return "browser_dispatch_baseline_network";
    if (/^http-5[0-9][0-9]$/.test(reason)) return "browser_dispatch_baseline_server";
    return "browser_dispatch_baseline_unavailable";
  }

  async function readLiveAccountIdentityBounded(timeoutMs = 1500) {
    const hasIdentity = typeof ADAPTER !== "undefined"
      && (typeof ADAPTER.getAccountObservation === "function"
        || typeof ADAPTER.getAccountNativeIdentity === "function");
    if (!hasIdentity) return { supported: false, nativeIdentity: null, timedOut: false };
    const boundedMs = Number.isFinite(timeoutMs) && timeoutMs > 0 ? timeoutMs : 1500;
    const hasTimers = typeof setTimeout === "function" && typeof clearTimeout === "function";
    let timer = null;
    let timedOut = false;
    const readTask = (async () => {
      if (typeof ADAPTER.getAccountObservation === "function") {
        const observed = await ADAPTER.getAccountObservation(boundedMs);
        return typeof observed?.nativeIdentity === "string" && observed.nativeIdentity.trim()
          ? observed.nativeIdentity.trim()
          : null;
      }
      const value = await ADAPTER.getAccountNativeIdentity(boundedMs);
      return typeof value === "string" && value.trim() ? value.trim() : null;
    })().catch(() => null);
    try {
      const nativeIdentity = hasTimers
        ? await Promise.race([
            readTask,
            new Promise((resolve) => {
              timer = setTimeout(() => {
                timedOut = true;
                resolve(null);
              }, boundedMs);
              timer?.unref?.();
            }),
          ])
        : await readTask;
      return { supported: true, nativeIdentity, timedOut };
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
  }

  function verifyHandoffTargetRoute({
    expectedProjectId = null,
    expectedProjectHome = false,
    expectedConvKey = null,
    sourceConvKey = null,
    allowRouteChange = false,
    currentConvKey = null,
    currentHref = "",
  } = {}) {
    const convKey = typeof currentConvKey === "string" && currentConvKey.trim()
      ? currentConvKey.trim()
      : null;
    const href = typeof currentHref === "string" && currentHref.trim()
      ? currentHref.trim()
      : "";
    if (sourceConvKey && convKey && convKey === sourceConvKey) {
      return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
    }
    if (expectedConvKey) {
      if (convKey !== expectedConvKey) {
        return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
      }
      return { ok: true };
    }
    if (expectedProjectId) {
      const wantedId = String(expectedProjectId).trim().toLowerCase();
      let hrefPath = "";
      if (href) {
        try {
          const u = new URL(href);
          if (u.hostname !== "chatgpt.com" && u.hostname !== "chat.openai.com") {
            return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
          }
          hrefPath = u.pathname.replace(/\/+$/, "") || "/";
        } catch (_) {
          return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
        }
      }
      const keyMatch = convKey
        ? convKey.match(/^https:\/\/chat(?:gpt\.com|\.openai\.com)\/g\/(g-p-[0-9a-f]{32})(?:\/c\/([^/]+))?$/i)
        : null;
      if (!keyMatch || keyMatch[1].toLowerCase() !== wantedId) {
        return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
      }
      const hasConvSegmentInKey = Boolean(keyMatch[2]);
      if (!allowRouteChange && expectedProjectHome) {
        if (hasConvSegmentInKey) {
          return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
        }
        if (hrefPath) {
          const homeMatch = hrefPath.match(/^\/g\/(g-p-[0-9a-f]{32})(?:-[^/]*)?(?:\/project)?$/i);
          if (!homeMatch || homeMatch[1].toLowerCase() !== wantedId) {
            return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
          }
        }
      } else if (hrefPath) {
        const projMatch = hrefPath.match(/^\/g\/(g-p-[0-9a-f]{32})(?:-[^/]*)?(?:\/(?:project|c\/[^/]+))?$/i);
        if (!projMatch || projMatch[1].toLowerCase() !== wantedId) {
          return { ok: false, kind: "mismatch", reason: "handoff_route_mismatch" };
        }
      }
    }
    return { ok: true };
  }

  function buildIdentityActuationGuard(config = {}) {
    const {
      expectedSessionRef = null,
      expectedAccountRef = null,
      expectedGeneration = null,
      expectedConvKey = null,
      submitIdentity = null,
      reasonPrefix = "browser_dispatch",
      disabledReason = "experimental_site_disabled",
      allowPostAttemptRouteChange = false,
      requireAccountIdentity = true,
      isCurrent = () => true,
      getBaselineNativeIdentity = () => null,
      verifyBeforeLive = null,
      verifyAfterLive = null,
      verifyRoute = null,
      onAccountSwitch = null,
    } = config;
    const guard = {
      ...(submitIdentity ? { submitIdentity } : {}),
      expectedSessionRef,
      expectedAccountRef,
      expectedGeneration,
      expectedConvKey,
      getExpectedAccountNativeIdentity() {
        return getBaselineNativeIdentity() || null;
      },
      attempted: false,
      identityInvalidated: false,
      failureKind: null,
      failureReason: null,
      noteAttempted() { this.attempted = true; },
      noteFailure(check) {
        this.identityInvalidated = true;
        this.failureKind = check?.kind || "mismatch";
        this.failureReason = check?.reason || `${reasonPrefix}_account_mismatch`;
      },
      async check(verifyOpts = null) {
        const effectiveAllowRouteChange = Boolean(verifyOpts?.allowRouteChange)
          || (allowPostAttemptRouteChange === true && this.attempted === true);
        if (!isCurrent()) {
          return { ok: false, kind: "disabled", reason: disabledReason };
        }
        if (typeof verifyRoute === "function") {
          const routeCheck = verifyRoute({
            allowRouteChange: effectiveAllowRouteChange,
            attempted: this.attempted,
          });
          if (routeCheck && !routeCheck.ok) return routeCheck;
        }
        if (typeof verifyBeforeLive === "function") {
          const preCheck = verifyBeforeLive({
            allowRouteChange: effectiveAllowRouteChange,
            attempted: this.attempted,
          });
          if (preCheck && !preCheck.ok) return preCheck;
        }
        if (!requireAccountIdentity) {
          return { ok: true, nativeIdentity: null };
        }
        const live = await readLiveAccountIdentityBounded(1500);
        if (!isCurrent()) {
          return { ok: false, kind: "disabled", reason: disabledReason };
        }
        if (typeof verifyRoute === "function") {
          const postRouteCheck = verifyRoute({
            allowRouteChange: effectiveAllowRouteChange,
            attempted: this.attempted,
          });
          if (postRouteCheck && !postRouteCheck.ok) return postRouteCheck;
        }
        if (!live.nativeIdentity) {
          if (!effectiveAllowRouteChange && typeof onAccountSwitch === "function") {
            onAccountSwitch(null);
          }
          return { ok: false, kind: "unavailable", reason: `${reasonPrefix}_account_unavailable` };
        }
        const baseline = getBaselineNativeIdentity();
        if (baseline && live.nativeIdentity !== baseline) {
          if (typeof onAccountSwitch === "function") onAccountSwitch(live.nativeIdentity);
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_account_mismatch` };
        }
        if (typeof verifyAfterLive === "function") {
          const postCheck = verifyAfterLive({
            allowRouteChange: effectiveAllowRouteChange,
            attempted: this.attempted,
            liveIdentity: live.nativeIdentity,
            baseline,
          });
          if (postCheck && !postCheck.ok) return postCheck;
        }
        return { ok: true, nativeIdentity: live.nativeIdentity };
      },
      async verify(verifyOpts = null) {
        if (this.identityInvalidated) {
          return {
            ok: false,
            kind: this.failureKind || "mismatch",
            reason: this.failureReason || `${reasonPrefix}_account_mismatch`,
          };
        }
        const outcome = await this.check(verifyOpts);
        if (!outcome.ok) this.noteFailure(outcome);
        return outcome;
      },
    };
    return guard;
  }

  async function prepareHandoffActuationGuard({
    expectedAccountRef = null,
    expectedProjectId = null,
    expectedProjectHome = false,
    expectedConvKey = null,
    sourceConvKey = null,
    allowPostAttemptRouteChange = false,
    isCurrent = () => true,
  } = {}) {
    const hasAdapterIdentity = typeof ADAPTER.getAccountObservation === "function"
      || typeof ADAPTER.getAccountNativeIdentity === "function";
    const hasRouteConstraints = Boolean(expectedProjectId || expectedConvKey || sourceConvKey);
    const enforceAccount = Boolean(expectedAccountRef && hasAdapterIdentity);
    if (!enforceAccount && !hasRouteConstraints) {
      return { ok: true, guard: null };
    }

    const currentHref = () => (typeof location !== "undefined" && typeof location.href === "string"
      ? location.href
      : "");
    const routeCheck = ({ allowRouteChange }) => verifyHandoffTargetRoute({
      expectedProjectId,
      expectedProjectHome,
      expectedConvKey,
      sourceConvKey,
      allowRouteChange,
      currentConvKey: ADAPTER.getConversationKey(),
      currentHref: currentHref(),
    });
    const preRoute = routeCheck({ allowRouteChange: false });
    if (!preRoute.ok) {
      return {
        ok: false,
        response: {
          ok: false,
          attempted: false,
          identityInvalidated: true,
          site: ADAPTER.name,
          error: preRoute.reason || "handoff_route_mismatch",
        },
      };
    }

    let handoffBaselineAccount = null;
    if (enforceAccount) {
      const runBoundedHandoffRegister = async (timeoutMs = 4000) => {
        if (typeof registerCurrentConversation !== "function" || !ADAPTER.getConversationKey()) return null;
        let timer = null;
        try {
          return await Promise.race([
            registerCurrentConversation("handoff-identity-check", { refreshObservation: true }).catch(() => null),
            new Promise((resolve) => {
              timer = setTimeout(() => resolve(null), timeoutMs);
              timer?.unref?.();
            }),
          ]);
        } finally {
          if (timer !== null) clearTimeout(timer);
        }
      };

      if (registeredBrowserAccountRef && registeredBrowserAccountRef !== expectedAccountRef) {
        const liveProbe = await readLiveAccountIdentityBounded(1500);
        if (!isCurrent()) {
          return { ok: false, response: { ok: false, error: "experimental-site-disabled" } };
        }
        if (!liveProbe.nativeIdentity) {
          if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
          return {
            ok: false,
            response: {
              ok: false,
              attempted: false,
              identityInvalidated: true,
              site: ADAPTER.name,
              error: "handoff_account_unavailable",
            },
          };
        }
        if (registeredAccountNativeIdentity && liveProbe.nativeIdentity === registeredAccountNativeIdentity) {
          return {
            ok: false,
            response: {
              ok: false,
              attempted: false,
              identityInvalidated: true,
              site: ADAPTER.name,
              error: "handoff_account_mismatch",
            },
          };
        }
        if (typeof resetRegistrationOnAccountSwitch === "function") {
          resetRegistrationOnAccountSwitch(liveProbe.nativeIdentity);
        }
        await runBoundedHandoffRegister();
      } else {
        await runBoundedHandoffRegister();
      }
      if (!isCurrent()) {
        return { ok: false, response: { ok: false, error: "experimental-site-disabled" } };
      }
      if (!registeredBrowserAccountRef || !registeredAccountNativeIdentity) {
        return {
          ok: false,
          response: {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: "handoff_account_unavailable",
          },
        };
      }
      if (registeredBrowserAccountRef !== expectedAccountRef) {
        return {
          ok: false,
          response: {
            ok: false,
            attempted: false,
            identityInvalidated: true,
            site: ADAPTER.name,
            error: "handoff_account_mismatch",
          },
        };
      }
      handoffBaselineAccount = registeredAccountNativeIdentity;
    }

    const guard = buildIdentityActuationGuard({
      expectedAccountRef,
      expectedConvKey,
      reasonPrefix: "handoff",
      disabledReason: "experimental-site-disabled",
      allowPostAttemptRouteChange,
      requireAccountIdentity: enforceAccount,
      isCurrent,
      getBaselineNativeIdentity: () => handoffBaselineAccount || registeredAccountNativeIdentity || null,
      verifyRoute: routeCheck,
      verifyBeforeLive: enforceAccount
        ? () => {
            if (!handoffBaselineAccount) {
              return { ok: false, kind: "unavailable", reason: "handoff_account_unavailable" };
            }
            if (registeredBrowserAccountRef && registeredBrowserAccountRef !== expectedAccountRef) {
              return { ok: false, kind: "mismatch", reason: "handoff_account_mismatch" };
            }
            if (registeredAccountNativeIdentity && registeredAccountNativeIdentity !== handoffBaselineAccount) {
              return { ok: false, kind: "mismatch", reason: "handoff_account_mismatch" };
            }
            return { ok: true };
          }
        : null,
      verifyAfterLive: enforceAccount
        ? ({ liveIdentity }) => {
            if (registeredBrowserAccountRef && registeredBrowserAccountRef !== expectedAccountRef) {
              return { ok: false, kind: "mismatch", reason: "handoff_account_mismatch" };
            }
            if (registeredAccountNativeIdentity && registeredAccountNativeIdentity !== liveIdentity) {
              if (typeof resetRegistrationOnAccountSwitch === "function") {
                resetRegistrationOnAccountSwitch(liveIdentity);
              }
              return { ok: false, kind: "mismatch", reason: "handoff_account_mismatch" };
            }
            return { ok: true };
          }
        : null,
      onAccountSwitch: (nextIdentity) => {
        if (typeof resetRegistrationOnAccountSwitch === "function") {
          resetRegistrationOnAccountSwitch(nextIdentity);
        }
      },
    });
    const preCheck = await guard.verify();
    if (!isCurrent()) {
      return { ok: false, response: { ok: false, error: "experimental-site-disabled" } };
    }
    if (!preCheck.ok) {
      return {
        ok: false,
        response: {
          ok: false,
          attempted: false,
          identityInvalidated: true,
          site: ADAPTER.name,
          error: preCheck.reason || "handoff_account_mismatch",
        },
      };
    }
    return { ok: true, guard };
  }

  async function performBrowserActuationCommand(command) {
    const dispatchId = typeof command?.dispatch_id === "string" ? command.dispatch_id : "";
    const expectedGeneration = Number(command?.expected_generation || 0);
    const evidence = browserActuationEvidence(expectedGeneration);
    const creatingSession = command?.operation === "herdr_mcp.browser_session.create";
    const operation = String(command?.operation || "");
    const siteEpoch = typeof currentExperimentalSiteEpoch === "function" ? currentExperimentalSiteEpoch() : 0;
    const isActuationCurrent = () => (
      typeof isExperimentalSiteEpochCurrent === "function"
        ? isExperimentalSiteEpochCurrent(siteEpoch)
        : true
    );
    if (!isActuationCurrent()) {
      return browserUnavailableEvidence(evidence, "experimental_site_disabled");
    }
    if (!adapterSupports("browserActuation")
        || !Number.isSafeInteger(expectedGeneration)
        || expectedGeneration < 1) {
      return browserUnavailableEvidence(evidence, "browser_actuation_context_unavailable");
    }
    if (command?.expectedConvKey && command.expectedConvKey !== ADAPTER.getConversationKey()) {
      return browserUnavailableEvidence(evidence, "browser_session_identity_mismatch");
    }

    const commandParams = command?.params && typeof command.params === "object" ? command.params : {};
    const expectedSessionRef = typeof command?.expectedSessionRef === "string" && command.expectedSessionRef
      ? command.expectedSessionRef
      : (typeof commandParams.session_ref === "string" ? commandParams.session_ref : "");
    const expectedAccountRef = typeof command?.expectedAccountRef === "string"
      ? command.expectedAccountRef
      : "";
    const reasonPrefix = operation === "herdr_mcp.browser_session.open"
      ? "browser_open"
      : (operation === "herdr_mcp.browser_session.archive"
        ? "browser_archive"
        : (operation === "herdr_mcp.browser_session.archive_status"
          ? "browser_archive_status"
          : (operation === "herdr_mcp.browser_dispatch.stop"
            ? "browser_stop"
            : (operation === "herdr_mcp.browser_dispatch.reconcile"
              ? "browser_reconcile"
              : (creatingSession ? "browser_create" : "browser_dispatch")))));
    const adapterHasAccountIdentity = typeof ADAPTER.getAccountObservation === "function"
      || typeof ADAPTER.getAccountNativeIdentity === "function";
    const hasRegisteredAccountTracking = typeof registeredAccountNativeIdentity !== "undefined";
    let baselineAccountNativeIdentity = null;
    const expectedRouteConvKey = command?.expectedConvKey || ADAPTER.getConversationKey() || null;

    const readLiveAccountIdentity = async (timeoutMs = 1500) => readLiveAccountIdentityBounded(timeoutMs);

    const raceBoundedPromise = async (promise, timeoutMs = 4000) => {
      const hasTimers = typeof setTimeout === "function" && typeof clearTimeout === "function";
      let timer = null;
      try {
        return hasTimers
          ? await Promise.race([
              promise,
              new Promise((resolve) => {
                timer = setTimeout(() => resolve(null), timeoutMs);
              }),
            ])
          : await promise;
      } finally {
        if (timer !== null) clearTimeout(timer);
      }
    };
    const runBoundedActuationRegister = async (reason = "actuation-identity-check", timeoutMs = 4000) => {
      if (typeof registerCurrentConversation !== "function") return null;
      return raceBoundedPromise(registerCurrentConversation(reason).catch(() => null), timeoutMs);
    };

    const makeUncertainIdentityEvidence = (reason) => {
      const safeReason = typeof reason === "string" && /^[a-z][a-z0-9_]{0,95}$/.test(reason)
        ? reason
        : `${reasonPrefix}_account_mismatch`;
      return {
        ...evidence,
        command_accepted: true,
        resource_available: true,
        rejected: false,
        accepted_message_observed: false,
        message_baseline_advanced: false,
        generation_status_observed: false,
        generation_stopped: false,
        generation_owner: null,
        ...(creatingSession ? { stable_resource_ref_observed: false, lifecycle_observed: false } : {}),
        result: { error: safeReason },
      };
    };

    const ensureInitialActuationIdentity = async () => {
      if (!isActuationCurrent()) {
        return { ok: false, kind: "disabled", reason: "experimental_site_disabled" };
      }
      if (command?.expectedConvKey && command.expectedConvKey !== ADAPTER.getConversationKey()) {
        return { ok: false, kind: "mismatch", reason: "browser_session_identity_mismatch" };
      }
      if (!adapterHasAccountIdentity) {
        return { ok: true, nativeIdentity: null };
      }
      const currentRouteConvKey = ADAPTER.getConversationKey();
      const missingAccount = hasRegisteredAccountTracking && !registeredAccountNativeIdentity;
      const missingSession = !creatingSession && Boolean(expectedSessionRef) && !registeredBrowserSessionRef;
      const missingGeneration = !registeredBrowserGeneration;
      const missingRouteMatch = !creatingSession && Boolean(currentRouteConvKey) && registeredConvKey !== currentRouteConvKey;
      const wrongSessionRegistered = !creatingSession
        && Boolean(expectedSessionRef)
        && Boolean(registeredBrowserSessionRef)
        && registeredBrowserSessionRef !== expectedSessionRef;

      if (wrongSessionRegistered) {
        const probe = await readLiveAccountIdentity(1500);
        if (!isActuationCurrent()) {
          return { ok: false, kind: "disabled", reason: "experimental_site_disabled" };
        }
        if (!probe.nativeIdentity) {
          if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
          return { ok: false, kind: "unavailable", reason: `${reasonPrefix}_account_unavailable` };
        }
        if (hasRegisteredAccountTracking
            && registeredAccountNativeIdentity
            && probe.nativeIdentity === registeredAccountNativeIdentity) {
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_account_mismatch` };
        }
        if (typeof resetRegistrationOnAccountSwitch === "function") {
          resetRegistrationOnAccountSwitch(probe.nativeIdentity);
        }
        if (currentRouteConvKey) {
          await runBoundedActuationRegister("actuation-identity-check");
        }
      } else if (missingAccount || missingSession || missingGeneration || missingRouteMatch) {
        if (currentRouteConvKey) {
          await runBoundedActuationRegister("actuation-identity-check");
        }
      }

      if (!isActuationCurrent()) {
        return { ok: false, kind: "disabled", reason: "experimental_site_disabled" };
      }
      const postRouteConvKey = ADAPTER.getConversationKey();
      if (expectedRouteConvKey && postRouteConvKey !== expectedRouteConvKey) {
        return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_identity_mismatch` };
      }
      if (!creatingSession && expectedSessionRef) {
        if (!registeredBrowserSessionRef) {
          const liveFallback = await readLiveAccountIdentity(1500);
          return liveFallback.nativeIdentity
            ? { ok: false, kind: "unavailable", reason: `${reasonPrefix}_account_unavailable` }
            : { ok: false, kind: "unavailable", reason: `${reasonPrefix}_account_unavailable` };
        }
        if (registeredBrowserSessionRef !== expectedSessionRef) {
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_account_mismatch` };
        }
      }
      if (registeredBrowserGeneration == null) {
        return { ok: false, kind: "unavailable", reason: `${reasonPrefix}_account_unavailable` };
      }
      if (registeredBrowserGeneration !== expectedGeneration) {
        return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_generation_mismatch` };
      }
      if (!creatingSession && postRouteConvKey && registeredConvKey && registeredConvKey !== postRouteConvKey) {
        return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_identity_mismatch` };
      }

      const live = await readLiveAccountIdentity(1500);
      if (!isActuationCurrent()) {
        return { ok: false, kind: "disabled", reason: "experimental_site_disabled" };
      }
      if (expectedRouteConvKey && ADAPTER.getConversationKey() !== expectedRouteConvKey) {
        return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_identity_mismatch` };
      }
      if (!live.nativeIdentity) {
        if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
        return { ok: false, kind: "unavailable", reason: `${reasonPrefix}_account_unavailable` };
      }
      if (hasRegisteredAccountTracking) {
        if (!registeredAccountNativeIdentity) {
          return { ok: false, kind: "unavailable", reason: `${reasonPrefix}_account_unavailable` };
        }
        if (registeredAccountNativeIdentity !== live.nativeIdentity) {
          if (typeof resetRegistrationOnAccountSwitch === "function") {
            resetRegistrationOnAccountSwitch(live.nativeIdentity);
          }
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_account_mismatch` };
        }
      }
      baselineAccountNativeIdentity = live.nativeIdentity;
      return { ok: true, nativeIdentity: live.nativeIdentity };
    };

    const actuationGuard = buildIdentityActuationGuard({
      ...(ADAPTER.policy?.exactTurnReference === true ? {
        submitIdentity: { dispatchId, generation: expectedGeneration, sessionRef: expectedSessionRef || registeredBrowserSessionRef },
      } : {}),
      expectedSessionRef,
      expectedAccountRef,
      expectedGeneration,
      expectedConvKey: expectedRouteConvKey,
      reasonPrefix,
      disabledReason: "experimental_site_disabled",
      allowPostAttemptRouteChange: false,
      requireAccountIdentity: adapterHasAccountIdentity,
      isCurrent: isActuationCurrent,
      getBaselineNativeIdentity: () => baselineAccountNativeIdentity
        || (hasRegisteredAccountTracking ? registeredAccountNativeIdentity : null)
        || null,
      verifyBeforeLive: ({ allowRouteChange }) => {
        if (allowRouteChange) return { ok: true };
        if (expectedRouteConvKey && ADAPTER.getConversationKey() !== expectedRouteConvKey) {
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_identity_mismatch` };
        }
        if (!creatingSession && expectedSessionRef && registeredBrowserSessionRef
            && registeredBrowserSessionRef !== expectedSessionRef) {
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_account_mismatch` };
        }
        if (typeof registeredBrowserGeneration === "number"
            && registeredBrowserGeneration !== null
            && registeredBrowserGeneration !== expectedGeneration) {
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_generation_mismatch` };
        }
        return { ok: true };
      },
      verifyRoute: ({ allowRouteChange }) => {
        if (!allowRouteChange && expectedRouteConvKey && ADAPTER.getConversationKey() !== expectedRouteConvKey) {
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_identity_mismatch` };
        }
        return { ok: true };
      },
      verifyAfterLive: ({ allowRouteChange, liveIdentity }) => {
        if (!allowRouteChange
            && hasRegisteredAccountTracking
            && registeredAccountNativeIdentity
            && registeredAccountNativeIdentity !== liveIdentity) {
          if (typeof resetRegistrationOnAccountSwitch === "function") {
            resetRegistrationOnAccountSwitch(liveIdentity);
          }
          return { ok: false, kind: "mismatch", reason: `${reasonPrefix}_account_mismatch` };
        }
        return { ok: true };
      },
      onAccountSwitch: (nextIdentity) => {
        if (typeof resetRegistrationOnAccountSwitch === "function") {
          resetRegistrationOnAccountSwitch(nextIdentity);
        }
      },
    });
    const recheckActuationIdentity = async ({ allowRouteChange = false } = {}) => actuationGuard.check({ allowRouteChange });

    if (creatingSession) {
      const reservationRef = typeof commandParams.reservation_ref === "string"
        ? commandParams.reservation_ref
        : "";
      if (!adapterSupports("sessionCreate") || !/^bsr_[0-9a-f]{64}$/.test(reservationRef)) {
        return browserUnavailableEvidence(evidence, "browser_create_reservation_invalid");
      }
      const initialCreateCheck = await ensureInitialActuationIdentity();
      if (!initialCreateCheck.ok) {
        return browserUnavailableEvidence(evidence, initialCreateCheck.reason);
      }
      try {
        sessionStorage.setItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY, reservationRef);
      } catch (_) {
        return browserUnavailableEvidence(evidence, "browser_create_reservation_storage_unavailable");
      }
      evidence.stable_resource_ref_observed = false;
      evidence.lifecycle_observed = false;
      evidence.canonical_url_observed = false;
    }
    if (command?.operation === "herdr_mcp.browser_session.open") {
      if (!adapterSupports("sessionOpen")) {
        return browserUnavailableEvidence(evidence, "browser_open_provider_unavailable");
      }
      const params = commandParams;
      const sessionRef = typeof params.session_ref === "string" ? params.session_ref : "";
      if (!sessionRef || sessionRef !== registeredBrowserSessionRef) {
        return browserUnavailableEvidence(evidence, "browser_open_session_unavailable");
      }
      if (expectedGeneration !== registeredBrowserGeneration) {
        return browserUnavailableEvidence(evidence, "browser_open_generation_unavailable");
      }
      const currentConvKey = ADAPTER.getConversationKey();
      if (!currentConvKey || currentConvKey !== registeredConvKey) {
        return browserUnavailableEvidence(evidence, "browser_open_conversation_unavailable");
      }
      if (!providerCanonicalConversationObserved()) {
        return browserUnavailableEvidence(evidence, "browser_open_canonical_url_unavailable");
      }
      if (document.hidden) {
        return browserUnavailableEvidence(evidence, "browser_open_page_hidden");
      }
      const openCheck = await ensureInitialActuationIdentity();
      if (!openCheck.ok) {
        return browserUnavailableEvidence(evidence, openCheck.reason);
      }
      evidence.command_accepted = true;
      evidence.resource_available = true;
      evidence.stable_resource_ref_observed = true;
      evidence.lifecycle_observed = true;
      evidence.canonical_url_observed = true;
      evidence.observed_generation = expectedGeneration;
      return evidence;
    }
    if (command?.operation === "herdr_mcp.browser_session.archive_status") {
      if (!adapterSupports("sessionArchiveStatus")) {
        return browserUnavailableEvidence(evidence, "browser_archive_status_provider_unavailable");
      }
      const statusInitCheck = await ensureInitialActuationIdentity();
      if (!statusInitCheck.ok) {
        return browserUnavailableEvidence(evidence, statusInitCheck.reason);
      }
      return performChatGptSessionArchiveStatus(command, evidence, actuationGuard);
    }
    if (command?.operation === "herdr_mcp.browser_session.archive") {
      if (!adapterSupports("sessionArchive")) {
        return browserUnavailableEvidence(evidence, "browser_archive_provider_unavailable");
      }
      const archiveInitCheck = await ensureInitialActuationIdentity();
      if (!archiveInitCheck.ok) {
        return browserUnavailableEvidence(evidence, archiveInitCheck.reason);
      }
      const hadArchiveGuard = typeof globalThis !== "undefined";
      const prevArchiveGuard = hadArchiveGuard ? globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ : undefined;
      if (hadArchiveGuard) globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ = actuationGuard;
      try {
        return await performChatGptSessionArchive(command, evidence, actuationGuard);
      } finally {
        if (hadArchiveGuard) {
          if (prevArchiveGuard === undefined) delete globalThis.__H2W_ACTIVE_ACTUATION_GUARD__;
          else globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ = prevArchiveGuard;
        }
      }
    }
    if (command?.operation === "herdr_mcp.browser_dispatch.stop") {
      if (!adapterSupports("stopGeneration")) {
        return browserRejectedEvidence(evidence, "browser_stop_control_unavailable");
      }
      const stopPreCheck = await ensureInitialActuationIdentity();
      if (!stopPreCheck.ok) {
        return browserUnavailableEvidence(evidence, stopPreCheck.reason);
      }
      const candidates = typeof ADAPTER.getStopButtonCandidates === "function"
        ? ADAPTER.getStopButtonCandidates()
        : [];
      const stopButton = candidates.find((button) => {
        if (!ADAPTER.elementVisible(button) || button?.disabled === true) return false;
        return button?.getAttribute?.("aria-disabled") !== "true";
      });
      if (!stopButton) {
        return browserRejectedEvidence(evidence, "browser_stop_control_unavailable");
      }
      const stopClickCheck = await recheckActuationIdentity();
      if (!stopClickCheck.ok) {
        return browserUnavailableEvidence(evidence, stopClickCheck.reason);
      }
      stopButton.click();
      evidence.command_accepted = true;
      evidence.generation_owner = expectedGeneration;
      const deadline = Date.now() + 6000;
      do {
        const remaining = typeof ADAPTER.getStopButtonCandidates === "function"
          ? ADAPTER.getStopButtonCandidates().some((button) => ADAPTER.elementVisible(button))
          : false;
        if (ADAPTER.policy?.exactTurnReference === true
            && typeof ADAPTER.observeGenerationStopState === "function") {
          const stopState = !remaining ? ADAPTER.observeGenerationStopState() : "in_progress";
          if (stopState === "stopped" || stopState === "completed") {
            const stopSettleCheck = await recheckActuationIdentity();
            if (!stopSettleCheck.ok) {
              return makeUncertainIdentityEvidence(stopSettleCheck.reason);
            }
            evidence.generation_status_observed = true;
            evidence.generation_stopped = stopState === "stopped";
            if (stopState === "stopped") {
              const activeRef = typeof acceptedDispatchAssignments !== "undefined" && registeredBrowserSessionRef
                ? (acceptedDispatchAssignments.get(registeredBrowserSessionRef)?.acceptedUserMessageRef || null)
                : null;
              try { ADAPTER.noteStoppedTurn?.(activeRef); } catch (_) {}
              if (typeof acceptedDispatchAssignments !== "undefined" && registeredBrowserSessionRef) {
                acceptedDispatchAssignments.delete(registeredBrowserSessionRef);
              }
            }
            return evidence;
          }
        } else if (!remaining && !isTurnInProgress()) {
          const stopSettleCheck = await recheckActuationIdentity();
          if (!stopSettleCheck.ok) {
            return makeUncertainIdentityEvidence(stopSettleCheck.reason);
          }
          evidence.generation_status_observed = true;
          evidence.generation_stopped = true;
          return evidence;
        }
        await wait(200);
        const stopWaitCheck = await recheckActuationIdentity();
        if (!stopWaitCheck.ok) {
          return makeUncertainIdentityEvidence(stopWaitCheck.reason);
        }
      } while (Date.now() < deadline);
      return evidence;
    }
    if (command?.operation === "herdr_mcp.browser_dispatch.reconcile") {
      const reconcileInitialCheck = await ensureInitialActuationIdentity();
      if (!reconcileInitialCheck.ok) {
        return browserUnavailableEvidence(evidence, reconcileInitialCheck.reason);
      }
      const params = commandParams;
      const sessionRef = typeof params.session_ref === "string" ? params.session_ref : "";
      if (!sessionRef || sessionRef !== registeredBrowserSessionRef) {
        return browserUnavailableEvidence(evidence, "browser_reconcile_session_unavailable");
      }
      const currentConvKey = ADAPTER.getConversationKey();
      if (!currentConvKey || currentConvKey !== registeredConvKey) {
        return browserUnavailableEvidence(evidence, "browser_reconcile_conversation_unavailable");
      }
      if (!providerCanonicalConversationObserved()) {
        return browserUnavailableEvidence(evidence, "browser_reconcile_canonical_url_unavailable");
      }
      const reconcileDispatchId = typeof command?.dispatch_id === "string" && command.dispatch_id
        ? command.dispatch_id
        : (typeof params.dispatch_id === "string" ? params.dispatch_id : "");
      const dispatchGeneration = Number.isSafeInteger(params.dispatch_generation)
        && params.dispatch_generation >= 1
        ? params.dispatch_generation
        : expectedGeneration;
      if (params.settle_result === true) {
        const settlePreCheck = await recheckActuationIdentity();
        if (!settlePreCheck.ok) {
          return browserUnavailableEvidence(evidence, settlePreCheck.reason);
        }
        evidence.command_accepted = true;
        evidence.resource_available = true;
        evidence.stable_resource_ref_observed = true;
        evidence.lifecycle_observed = true;
        evidence.canonical_url_observed = true;
        const acceptedRef = typeof params.accepted_user_message_ref === "string"
          ? params.accepted_user_message_ref
          : "";
        if (acceptedRef && /^bd_[0-9a-f]{64}$/.test(reconcileDispatchId)) {
          const current = acceptedDispatchAssignments.get(registeredBrowserSessionRef);
          if (!current || current.dispatchId === reconcileDispatchId || !current.dispatchId) {
            acceptedDispatchAssignments.set(sessionRef, {
              dispatchId: reconcileDispatchId,
              generation: dispatchGeneration,
              acceptedUserMessageRef: acceptedRef,
              reportedAssistantRef: current?.dispatchId === reconcileDispatchId
                ? (current.reportedAssistantRef || null)
                : null,
              unmatchedGraceUntil: null,
            });
          }
        }
        if (typeof observeBrowserResultSettlement === "function") {
          await observeBrowserResultSettlement({ immediate: true }).catch(() => false);
          if (registeredBrowserSessionRef
              && !acceptedDispatchAssignments.get(registeredBrowserSessionRef)?.reportedAssistantRef) {
            await wait(1050);
            const postWaitSettleCheck = await recheckActuationIdentity();
            if (!postWaitSettleCheck.ok) {
              return browserUnavailableEvidence(evidence, postWaitSettleCheck.reason);
            }
            await observeBrowserResultSettlement({ immediate: true }).catch(() => false);
          }
        }
        return evidence;
      }
      const wantRawSha = typeof params.message_sha256 === "string" ? params.message_sha256 : "";
      const wantCanonicalSha = typeof params.message_canonical_sha256 === "string"
        ? params.message_canonical_sha256
        : "";
      const requiredApps = Array.isArray(params.required_apps) ? params.required_apps : [];
      const afterServer = ADAPTER.name === "chatgpt"
        ? await fetchChatGptConversationSnapshot(3000).catch(() => ({ ok: false }))
        : { ok: false };
      const postSnapshotReconcileCheck = await recheckActuationIdentity();
      if (!postSnapshotReconcileCheck.ok) {
        return browserUnavailableEvidence(evidence, postSnapshotReconcileCheck.reason);
      }
      const afterDom = providerMessageSnapshot("user");
      const afterAssistant = providerMessageSnapshot("assistant");
      const serverRef = afterServer?.ok
        && typeof afterServer.userMessageId === "string" && afterServer.userMessageId
        ? afterServer.userMessageId : null;
      const domRef = afterDom?.exactMessageId === true
        && typeof afterDom.messageId === "string" && afterDom.messageId
        ? afterDom.messageId : null;
      const candidateRef = serverRef || domRef;
      const candidateText = serverRef ? afterServer.userText : (domRef ? afterDom.text : "");
      if (candidateRef && typeof candidateText === "string" && candidateText.trim()) {
        const digests = await providerAcceptanceDigests(candidateText, requiredApps);
        const postDigestReconcileCheck = await recheckActuationIdentity();
        if (!postDigestReconcileCheck.ok) {
          return browserUnavailableEvidence(evidence, postDigestReconcileCheck.reason);
        }
        const rawMatches = Boolean(wantRawSha && digests.accepted_user_text_sha256 === wantRawSha);
        const canonicalMatches = Boolean(
          wantCanonicalSha && digests.accepted_user_text_canonical_sha256 === wantCanonicalSha,
        );
        // Identical prompts can belong to different dispatches. Match the
        // original submission, not just the text or the live page generation.
        const sameSubmit = ADAPTER.policy?.exactTurnReference !== true || (
          (params.dispatch_id == null || params.dispatch_id === reconcileDispatchId)
          && (params.dispatch_generation == null || params.dispatch_generation === dispatchGeneration)
          && ADAPTER.matchesSubmitBaseline?.(reconcileDispatchId, dispatchGeneration, sessionRef) === true
        );
        if ((rawMatches || canonicalMatches) && sameSubmit) {
          globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
          if (ADAPTER.policy?.exactTurnReference === true
              && typeof clearUncertainSubmit === "function"
              && typeof normText === "function") {
            clearUncertainSubmit(normText(candidateText));
          }
          const acceptedApps = (ADAPTER.name === "chatgpt"
            && typeof ADAPTER.getAcceptedUserAppIdentity === "function")
            ? ADAPTER.getAcceptedUserAppIdentity(candidateRef)
            : [];
          evidence.accepted_message_observed = true;
          evidence.message_baseline_advanced = true;
          evidence.required_apps_readback = acceptedApps.map((app) => app.name);
          evidence.result = {
            accepted_user_message_ref: candidateRef,
            ...(acceptedApps.length ? { accepted_user_apps: acceptedApps } : {}),
            ...digests,
          };
          const assistantSettled = typeof ADAPTER.getResultSettlementSnapshot === "function"
            ? Boolean(ADAPTER.getResultSettlementSnapshot(candidateRef)?.ok)
            : false;
          evidence.generation_status_observed = Boolean(
            isTurnInProgress()
            || assistantSettled
            || (afterAssistant?.messageId && afterAssistant.count > 0)
            || (afterServer?.ok && typeof afterServer.messageId === "string" && afterServer.messageId),
          );
          if (evidence.generation_status_observed) {
            evidence.generation_owner = expectedGeneration;
          }
          if (/^bd_[0-9a-f]{64}$/.test(reconcileDispatchId) && registeredBrowserSessionRef) {
            const current = acceptedDispatchAssignments.get(registeredBrowserSessionRef);
            const reportedAssistantRef = current?.dispatchId === reconcileDispatchId
              && current?.acceptedUserMessageRef === candidateRef
              ? (current.reportedAssistantRef || null)
              : null;
            acceptedDispatchAssignments.set(sessionRef, {
              dispatchId: reconcileDispatchId,
              generation: dispatchGeneration,
              acceptedUserMessageRef: candidateRef,
              reportedAssistantRef,
              unmatchedGraceUntil: null,
            });
          }
        }
      }
      evidence.command_accepted = true;
      evidence.resource_available = true;
      evidence.stable_resource_ref_observed = true;
      evidence.lifecycle_observed = true;
      evidence.canonical_url_observed = true;
      return evidence;
    }
    if (!creatingSession && command?.operation !== "herdr_mcp.browser_dispatch.submit") {
      return browserRejectedEvidence(evidence, "browser_operation_unavailable");
    }
    const params = commandParams;
    const message = typeof params.message === "string" ? params.message.trim() : "";
    const reasoning = params.reasoning_effort;
    const requestedApps = Array.isArray(params.required_apps) ? params.required_apps : [];
    const observedHerdrApps = ADAPTER.name === "chatgpt" ? currentHerdrRequiredApps() : [];
    const requiredApps = ADAPTER.name === "chatgpt"
      ? [...new Set([...observedHerdrApps, ...requestedApps])]
      : requestedApps;
    if (!message || reasoning != null) {
      if (creatingSession) {
        try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
      }
      return browserRejectedEvidence(
        evidence,
        creatingSession ? "browser_create_params_invalid" : "browser_dispatch_params_invalid",
      );
    }
    if (!creatingSession) {
      const dispatchInitialCheck = await ensureInitialActuationIdentity();
      if (!dispatchInitialCheck.ok) {
        return browserUnavailableEvidence(evidence, dispatchInitialCheck.reason);
      }
    }
    if (adapterSupports("chatModeGuard")) {
      const beforeModeCheck = await recheckActuationIdentity();
      if (!beforeModeCheck.ok) {
        if (creatingSession) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return browserUnavailableEvidence(evidence, beforeModeCheck.reason);
      }
      const ready = await ADAPTER.prepareBrowserActuation();
      const afterModeCheck = await recheckActuationIdentity();
      if (!afterModeCheck.ok) {
        if (creatingSession) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return browserUnavailableEvidence(evidence, afterModeCheck.reason);
      }
      if (!ready?.ok) {
        if (creatingSession) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return { ...evidence, rejected: true, result: { error: ready?.error || "browser_adapter_not_ready" } };
      }
    }
    if (creatingSession) {
      // Browser Registry scope registration can beat ChatGPT's Project-home
      // composer hydration. Existing-session dispatches must still fail closed
      // on the current page state, but a freshly created tab gets one bounded
      // readiness window for the composer to mount and become idle/empty.
      // This is still the same create actuation: no second submit is scheduled.
      const composerReadyDeadline = Date.now() + 20000;
      let freshCreateStableIdleSamples = 0;
      while (Date.now() < composerReadyDeadline) {
        const inputMounted = Boolean(ADAPTER.getInputEl());
        const idleAndEmpty = inputMounted
          && !isTurnInProgress()
          && !ADAPTER.inputHasContent();
        if (idleAndEmpty) {
          freshCreateStableIdleSamples += 1;
          if (freshCreateStableIdleSamples >= 3) break;
        } else {
          freshCreateStableIdleSamples = 0;
        }
        if (!runtimeAlive()) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
          return {
            ...evidence,
            resource_available: false,
            result: { error: "browser_create_runtime_unavailable" },
          };
        }
        await wait(200);
        const createWaitCheck = await recheckActuationIdentity();
        if (!createWaitCheck.ok) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
          return browserUnavailableEvidence(evidence, createWaitCheck.reason);
        }
      }
      const postReadyCheck = await recheckActuationIdentity();
      if (!postReadyCheck.ok) {
        try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        return browserUnavailableEvidence(evidence, postReadyCheck.reason);
      }
      if (!ADAPTER.getInputEl()) {
        try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        return browserRejectedEvidence(evidence, "browser_create_composer_unavailable");
      }
      if (freshCreateStableIdleSamples < 3) {
        try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        const busy = browserRejectedEvidence(evidence, "browser_create_composer_busy");
        busy.result.composer_busy_probe = composerBusyProbe();
        return busy;
      }
    }
    if (ADAPTER.policy?.exactComposerMatch !== true
        && !creatingSession && !isTurnInProgress() && ADAPTER.inputHasContent()
        && typeof clearComposer === "function") {
      const rawDraft = (typeof ADAPTER.getComposerTextWithoutAppPills === "function"
        ? ADAPTER.getComposerTextWithoutAppPills()
        : (typeof composerTextRaw === "function"
          ? composerTextRaw()
          : String(ADAPTER.getInputEl()?.innerText || ADAPTER.getInputEl()?.textContent || ""))).trim();
      if (rawDraft) {
        const draftDigests = await providerAcceptanceDigests(rawDraft, requiredApps);
        const beforeDraftClearCheck = await recheckActuationIdentity();
        if (!beforeDraftClearCheck.ok) {
          return browserUnavailableEvidence(evidence, beforeDraftClearCheck.reason);
        }
        const recoverableRaw = new Set(
          Array.isArray(params.recoverable_automation_draft_sha256s)
            ? params.recoverable_automation_draft_sha256s
            : [],
        );
        const recoverableCanonical = new Set(
          Array.isArray(params.recoverable_automation_draft_canonical_sha256s)
            ? params.recoverable_automation_draft_canonical_sha256s
            : [],
        );
        try {
          const stored = globalThis.__H2W_LAST_AUTOMATION_DRAFT__;
          if (stored && stored.convKey === ADAPTER.getConversationKey()) {
            if (typeof stored.raw_sha256 === "string") recoverableRaw.add(stored.raw_sha256);
            if (typeof stored.canonical_sha256 === "string") recoverableCanonical.add(stored.canonical_sha256);
          }
        } catch (_) {}
        if (recoverableRaw.has(draftDigests.accepted_user_text_sha256)
            || recoverableCanonical.has(draftDigests.accepted_user_text_canonical_sha256)) {
          const clearCheck = await recheckActuationIdentity();
          if (!clearCheck.ok) {
            return browserUnavailableEvidence(evidence, clearCheck.reason);
          }
          try { await clearComposer(rawDraft); } catch (_) {}
          const clearDeadline = Date.now() + 1500;
          while (ADAPTER.inputHasContent() && Date.now() < clearDeadline) {
            await wait(100);
            const clearWaitCheck = await recheckActuationIdentity();
            if (!clearWaitCheck.ok) {
              return browserUnavailableEvidence(evidence, clearWaitCheck.reason);
            }
          }
          if (!ADAPTER.inputHasContent()) {
            globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
          }
        }
      }
    }
    if ((!creatingSession && isTurnInProgress()) || ADAPTER.inputHasContent()) {
      if (creatingSession) {
        try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
      }
      const busy = browserRejectedEvidence(
        evidence,
        creatingSession ? "browser_create_composer_busy" : "browser_dispatch_composer_busy",
      );
      busy.result.composer_busy_probe = composerBusyProbe();
      return busy;
    }

    const hadActuationGuard = typeof globalThis !== "undefined";
    const previousActuationGuard = hadActuationGuard
      ? globalThis.__H2W_ACTIVE_ACTUATION_GUARD__
      : undefined;
    if (hadActuationGuard) globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ = actuationGuard;
    let result;
    let beforeServer;
    let beforeDom;
    let beforeAssistant;
    let entryConvKey;
    let exactChatGptDispatchIdentity;
    let boundedChatGptSubmit;
    let snapshotTimeoutMs;
    try {
      if (requiredApps.length > 0) {
        const beforeAppsCheck = await actuationGuard.verify();
        if (!beforeAppsCheck.ok) {
          if (creatingSession) {
            try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
          }
          return browserUnavailableEvidence(evidence, beforeAppsCheck.reason);
        }
        const appSelection = await ensureRequiredComposerApps(requiredApps);
        const afterAppsCheck = await actuationGuard.verify();
        if (!afterAppsCheck.ok) {
          if (creatingSession) {
            try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
          }
          return browserUnavailableEvidence(evidence, afterAppsCheck.reason);
        }
        if (!appSelection.ok) {
          if (creatingSession) {
            try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
          }
          return {
            ...evidence,
            rejected: true,
            result: { error: appSelection.error, app_selection_probe: appSelection.app_selection_probe || null },
          };
        }
        // The selected-composer readback is intentionally not reported as
        // delivery evidence: the App identity that satisfies the runtime must come
        // from the accepted provider user message below, not from a pre-submit
        // composer pill that may never have landed in the turn.
      }

      exactChatGptDispatchIdentity = ADAPTER.name === "chatgpt"
        && !creatingSession
        && command?.operation === "herdr_mcp.browser_dispatch.submit";
      boundedChatGptSubmit = exactChatGptDispatchIdentity || (
        ADAPTER.name === "chatgpt" && creatingSession
      ) || (
        !creatingSession
        && command?.operation === "herdr_mcp.browser_dispatch.submit"
        && ADAPTER.policy?.boundedSingleShotSubmit === true
      );
      snapshotTimeoutMs = 6000;
      if (creatingSession) snapshotTimeoutMs = 1200;
      if (exactChatGptDispatchIdentity) snapshotTimeoutMs = 3000;
      beforeServer = ADAPTER.name === "chatgpt"
        ? await fetchChatGptConversationSnapshot(snapshotTimeoutMs).catch(() => ({ ok: false }))
        : { ok: false };
      const afterBeforeServerCheck = await actuationGuard.verify();
      if (!afterBeforeServerCheck.ok) {
        if (creatingSession) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return browserUnavailableEvidence(evidence, afterBeforeServerCheck.reason);
      }
      beforeDom = providerMessageSnapshot("user");
      beforeAssistant = providerMessageSnapshot("assistant");
      // Dispatch needs a provider-owned pre-submit user ID to prove advancement.
      // Refuse before touching the composer when that baseline is unavailable.
      if (exactChatGptDispatchIdentity && (!beforeServer?.ok || !beforeServer.userMessageId)) {
        return browserRejectedEvidence(evidence, chatGptDispatchBaselineRejectionReason(beforeServer));
      }
      entryConvKey = ADAPTER.name === "chatgpt" ? ADAPTER.getConversationKey() : null;
      let pendingAutomationDraft = null;
      if (!creatingSession && ADAPTER.policy?.exactComposerMatch !== true) {
        try {
          const outgoingDigests = await providerAcceptanceDigests(message, requiredApps);
          const afterOutgoingDigestCheck = await actuationGuard.verify();
          if (!afterOutgoingDigestCheck.ok) {
            return browserUnavailableEvidence(evidence, afterOutgoingDigestCheck.reason);
          }
          pendingAutomationDraft = {
            convKey: ADAPTER.getConversationKey(),
            raw_sha256: outgoingDigests.accepted_user_text_sha256,
            canonical_sha256: outgoingDigests.accepted_user_text_canonical_sha256,
          };
        } catch (_) {}
      }
      const beforeWakeCheck = await actuationGuard.verify();
      if (!beforeWakeCheck.ok) {
        if (creatingSession) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return browserUnavailableEvidence(evidence, beforeWakeCheck.reason);
      }
      result = await performWake({
        template: message,
        autoAllow: false,
        browserActuation: boundedChatGptSubmit,
        browserSessionCreate: creatingSession,
        expectedConvKey: command?.expectedConvKey ?? null,
        requiredApps,
        _siteEpoch: siteEpoch,
        actuationGuard,
      });
      if (!isActuationCurrent()) {
        return browserUnavailableEvidence(evidence, "experimental_site_disabled");
      }
      if (result?.identityInvalidated === true) {
        if (result?.attempted !== true) {
          if (creatingSession) {
            try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
          }
          return browserUnavailableEvidence(evidence, result.error || `${reasonPrefix}_account_mismatch`);
        }
        if (creatingSession && actuationGuard.failureKind === "mismatch") {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return makeUncertainIdentityEvidence(result.error || `${reasonPrefix}_account_mismatch`);
      }
      // A previously latched uncertain submit cannot be attributed to this
      // dispatch. Preserve uncertainty without attempting another provider send.
      if (boundedChatGptSubmit && result?.blocked === "submit-uncertain") {
        evidence.command_accepted = true;
        evidence.resource_available = true;
        evidence.canonical_url_observed = providerCanonicalConversationObserved();
        return evidence;
      }
      // A one-shot send may succeed after its immediate UI acknowledgement
      // expires. Use existing bounded exact-message readback without resubmitting.
      const submitUnconfirmed = boundedChatGptSubmit && result?.uncertain === true;
      if (!result?.ok && !submitUnconfirmed) {
        if (creatingSession) {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        let draftCleanup = null;
        const draftCheck = await actuationGuard.verify({ allowRouteChange: creatingSession });
        const shouldCleanAutomationDraft = result?.inserted === true;
        if (shouldCleanAutomationDraft && draftCheck.ok && typeof clearAutomationDraft === "function") {
          try { draftCleanup = await clearAutomationDraft(message); } catch (_) { draftCleanup = "clear_failed"; }
        }
        if (draftCleanup === "cleared" || draftCleanup === "empty") {
          globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
        } else if (shouldCleanAutomationDraft && pendingAutomationDraft) {
          globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = pendingAutomationDraft;
        }
        const submitStage = typeof result?.error === "string"
          ? result.error
          : (typeof result?.blocked === "string" ? result.blocked : "submit-unconfirmed");
        const rejectedEvidence = browserRejectedEvidence(
          evidence,
          creatingSession ? "browser_create_submit_failed" : "browser_dispatch_submit_failed",
        );
        if (draftCleanup) rejectedEvidence.result.automation_draft_cleanup = draftCleanup;
        rejectedEvidence.result.submit_diagnostics = {
          submission_surface: creatingSession ? "create_with_message" : "existing_session_send",
          submit_stage: submitStage,
          submit_attempted: result?.attempted === true,
          baseline_server_ok: beforeServer?.ok === true,
          baseline_user_count: Math.min(
            Number.isSafeInteger(beforeDom?.count) && beforeDom.count >= 0 ? beforeDom.count : 0,
            500,
          ),
          send_button_visible: typeof findSendButton === "function" ? Boolean(findSendButton()) : false,
          composer_busy: typeof isComposerGenerating === "function"
            ? Boolean(isComposerGenerating())
            : (typeof isTurnInProgress === "function" ? Boolean(isTurnInProgress()) : false),
          document_hidden: Boolean(typeof document !== "undefined" && document?.hidden),
          has_bare_http_url: /https?:\/\/\S+/i.test(String(message || "")),
        };
        return rejectedEvidence;
      }
    } finally {
      if (hadActuationGuard) globalThis.__H2W_ACTIVE_ACTUATION_GUARD__ = previousActuationGuard;
    }
    evidence.command_accepted = true;

    // session.create waits longer for the exact accepted user-message ref: the
    // first provider snapshot of a brand-new conversation can lag (live Phase 2
    // A1 returned uncertain at 6s and was never promoted). The runtime create
    // actuation timeout (80s) bounds this; a response after the caller's budget
    // becomes a late completion that a same-key replay reconciles to applied.
    const deadline = Date.now() + (creatingSession ? 20000 : 6000);
    do {
      const afterServer = ADAPTER.name === "chatgpt"
        ? await fetchChatGptConversationSnapshot(snapshotTimeoutMs).catch(() => ({ ok: false }))
        : { ok: false };
      const postSnapshotCheck = await recheckActuationIdentity({ allowRouteChange: creatingSession });
      if (!postSnapshotCheck.ok) {
        if (creatingSession && postSnapshotCheck.kind === "mismatch") {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return makeUncertainIdentityEvidence(postSnapshotCheck.reason);
      }
      const afterDom = providerMessageSnapshot("user");
      const afterAssistant = providerMessageSnapshot("assistant");
      const currentConvKey = ADAPTER.getConversationKey();
      // A dispatch must still be in the conversation the runtime targeted. A
      // create leaves its launcher for a brand-new conversation by design, so it
      // instead requires that new canonical conversation to be open.
      const conversationStillExpected = command?.expectedConvKey
        ? currentConvKey === command.expectedConvKey
        : (!creatingSession
          || (Boolean(currentConvKey)
            && currentConvKey !== entryConvKey
            && providerCanonicalConversationObserved()));
      // Acceptance is exact provider-user-text equality with the submitted
      // message (whitespace-canonical, named App mention tokens stripped). A URL
      // change, a newer message id, or a larger message count is never proof on
      // its own.
      const acceptanceBaseline = { messageText: message, composer: "", selectedApps: requiredApps };
      const serverAfterUserMessageId = afterServer?.ok
        && typeof afterServer.userMessageId === "string" && afterServer.userMessageId
        ? afterServer.userMessageId : null;
      const serverBeforeUserMessageId = beforeServer?.ok
        && typeof beforeServer.userMessageId === "string" && beforeServer.userMessageId
        ? beforeServer.userMessageId : null;
      // A missing or failed before-snapshot is missing evidence, not
      // advancement: a dispatch with no pre-submit provider id has no server
      // proof of a new turn, and only a create accepts the first user turn of a
      // conversation that did not exist before the submit.
      const serverAdvanced = Boolean(
        serverAfterUserMessageId
        && providerUserTextMatchesSubmitted(afterServer.userText, acceptanceBaseline)
        && (serverBeforeUserMessageId
          ? serverAfterUserMessageId !== serverBeforeUserMessageId
          : creatingSession),
      );
      const exactDomUserMessageRef = (ADAPTER.name === "chatgpt" || ADAPTER.policy?.exactTurnReference === true)
        ? exactDomAcceptedUserMessageRef(beforeDom, afterDom, message, requiredApps)
        : null;
      const domTurnChanged = Boolean(
        (afterDom?.messageId && afterDom.messageId !== beforeDom?.messageId)
        || Number(afterDom?.count || 0) > Number(beforeDom?.count || 0),
      );
      const domAdvanced = (ADAPTER.name === "chatgpt" || ADAPTER.policy?.exactTurnReference === true)
        ? Boolean(exactDomUserMessageRef)
        : Boolean(domTurnChanged && providerUserTextMatchesSubmitted(afterDom?.text, acceptanceBaseline));
      evidence.accepted_message_observed = Boolean(
        conversationStillExpected && (serverAdvanced || domAdvanced),
      );
      evidence.message_baseline_advanced = Boolean(conversationStillExpected && domAdvanced);
      evidence.canonical_url_observed = providerCanonicalConversationObserved();
      const acceptedUserMessageRef = !evidence.accepted_message_observed
        ? null
        : (serverAdvanced
          ? afterServer.userMessageId
          : (exactDomUserMessageRef || afterDom?.messageId || null));
      if (typeof acceptedUserMessageRef === "string" && acceptedUserMessageRef) {
        if (ADAPTER.policy?.exactTurnReference === true
            && typeof clearUncertainSubmit === "function"
            && typeof normText === "function") {
          clearUncertainSubmit(normText(message));
        }
        const acceptanceDigests = await providerAcceptanceDigests(
          typeof normalizeBareUrlsAgainstSubmitted === "function"
            ? normalizeBareUrlsAgainstSubmitted(
                serverAdvanced ? afterServer.userText : afterDom.text,
                message,
              )
            : (serverAdvanced ? afterServer.userText : afterDom.text),
          requiredApps,
        );
        const postDigestCheck = await recheckActuationIdentity({ allowRouteChange: creatingSession });
        if (!postDigestCheck.ok) {
          if (creatingSession && postDigestCheck.kind === "mismatch") {
            try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
          }
          return makeUncertainIdentityEvidence(postDigestCheck.reason);
        }
        globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
        // The existing actuation evidence.result object carries the exact
        // provider user-message identity, the App identity of that same
        // provider message, and the digests of the accepted provider text, so
        // the runtime re-verifies acceptance instead of trusting this content
        // script. No new top-level field is added and no message text leaves the
        // page.
        const acceptedApps = (ADAPTER.name === "chatgpt"
          && typeof ADAPTER.getAcceptedUserAppIdentity === "function")
          ? ADAPTER.getAcceptedUserAppIdentity(acceptedUserMessageRef)
          : [];
        // A requested App is satisfied only by the identity of the accepted
        // provider message; plain text and unlanded composer pills do not count.
        evidence.required_apps_readback = acceptedApps.map((app) => app.name);
        evidence.result = {
          accepted_user_message_ref: acceptedUserMessageRef,
          ...(acceptedApps.length ? { accepted_user_apps: acceptedApps } : {}),
          ...acceptanceDigests,
        };
      }
      // Register the new conversation only once the accepted turn is exactly
      // this create's message; otherwise a create that landed on an unrelated
      // conversation would materialize it as the new session.
      if (creatingSession && evidence.canonical_url_observed && evidence.accepted_message_observed) {
        if (currentConvKey && (registeredConvKey !== currentConvKey || !registeredBrowserSessionRef)) {
          await raceBoundedPromise(
            registerCurrentConversation("browser-session-create").catch(() => null),
            4000,
          );
          const postCreateRegCheck = await recheckActuationIdentity({ allowRouteChange: true });
          if (!postCreateRegCheck.ok
              || (hasRegisteredAccountTracking
                && baselineAccountNativeIdentity
                && registeredAccountNativeIdentity
                && registeredAccountNativeIdentity !== baselineAccountNativeIdentity)) {
            if (postCreateRegCheck.kind === "mismatch"
                || (hasRegisteredAccountTracking && registeredAccountNativeIdentity !== baselineAccountNativeIdentity)) {
              try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
            }
            return makeUncertainIdentityEvidence(
              postCreateRegCheck.ok ? `${reasonPrefix}_account_mismatch` : postCreateRegCheck.reason,
            );
          }
        }
        evidence.stable_resource_ref_observed = Boolean(
          registeredBrowserSessionRef
          && registeredConvKey === ADAPTER.getConversationKey()
          && registeredBrowserGeneration === expectedGeneration
          && (!hasRegisteredAccountTracking
            || !baselineAccountNativeIdentity
            || registeredAccountNativeIdentity === baselineAccountNativeIdentity),
        );
        evidence.lifecycle_observed = evidence.stable_resource_ref_observed;
      }
      // session.create can learn the exact accepted provider user-message ID
      // before the reservation has finished registering the new session_ref.
      // Record the settlement assignment only after that registration window,
      // otherwise this same iteration can return successful actuation evidence
      // with no assignment for the route watcher to settle later.
      if (typeof acceptedUserMessageRef === "string" && acceptedUserMessageRef
          && registeredBrowserSessionRef) {
        const currentAssignment = acceptedDispatchAssignments.get(registeredBrowserSessionRef);
        const reportedAssistantRef = currentAssignment?.generation === expectedGeneration
          && currentAssignment?.acceptedUserMessageRef === acceptedUserMessageRef
          ? (currentAssignment.reportedAssistantRef || null)
          : null;
        acceptedDispatchAssignments.set(registeredBrowserSessionRef, {
          dispatchId: /^bd_[0-9a-f]{64}$/.test(dispatchId) ? dispatchId : null,
          generation: expectedGeneration,
          acceptedUserMessageRef,
          reportedAssistantRef,
          unmatchedGraceUntil: creatingSession
            ? Date.now() + BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS
            : null,
        });
      }
      const assistantAdvanced = Boolean(
        afterAssistant?.messageId
        && afterAssistant.messageId !== beforeAssistant?.messageId,
      ) || Boolean(
        afterAssistant.count > beforeAssistant.count,
      ) || Boolean(
        afterAssistant.text
        && afterAssistant.text !== beforeAssistant.text,
      );
      const providerAssistantAdvanced = Boolean(
        conversationStillExpected && serverAdvanced
        && typeof beforeServer?.messageId === "string" && beforeServer.messageId
        && typeof afterServer?.messageId === "string" && afterServer.messageId
        && afterServer.messageId !== beforeServer.messageId,
      );
      evidence.generation_status_observed = Boolean(
        isTurnInProgress()
        || assistantAdvanced
        || providerAssistantAdvanced,
      );
      if (evidence.accepted_message_observed
          && (creatingSession || evidence.generation_status_observed)
          && (!exactChatGptDispatchIdentity || Boolean(acceptedUserMessageRef))
          && (!creatingSession || (evidence.stable_resource_ref_observed && evidence.canonical_url_observed))) {
        evidence.generation_owner = expectedGeneration;
        if (creatingSession) {
          // A new conversation owns a new projection: never reuse a previous
          // conversation's result or reapply state, and never inherit its
          // auto-title baseline.
          if (typeof chatGptTitleProjectionTarget !== "undefined") chatGptTitleProjectionTarget = null;
          if (typeof chatGptTitleProjectionResult !== "undefined") chatGptTitleProjectionResult = null;
          if (typeof chatGptTitleProjectionReapplied !== "undefined") chatGptTitleProjectionReapplied = false;
          const titleProjection = adapterSupports("titleProjection")
            ? await projectChatGptConversationTitle(params.display_label)
            : {
                status: "unsupported",
                changed: null,
                provider: ADAPTER.name,
                readback_verified: false,
                reason: "title_projection_unsupported",
              };
          // Only the projection itself records a target, and only with a
          // concrete conversation id and pre-projection baseline. A projection
          // that stopped before that point leaves no target, so the
          // post-settlement reapply can never write to whatever page is open.
          if (typeof chatGptTitleProjectionResult !== "undefined") {
            chatGptTitleProjectionResult = titleProjection;
          }
          evidence.result = {
            ...(evidence.result && typeof evidence.result === "object" && !Array.isArray(evidence.result)
              ? evidence.result
              : {}),
            title_projection: titleProjection,
          };
        }
        return evidence;
      }
      await wait(200);
      const postLoopWaitCheck = await recheckActuationIdentity({ allowRouteChange: creatingSession });
      if (!postLoopWaitCheck.ok) {
        if (creatingSession && postLoopWaitCheck.kind === "mismatch") {
          try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
        }
        return makeUncertainIdentityEvidence(postLoopWaitCheck.reason);
      }
    } while (Date.now() < deadline);
    return evidence;
  }

  // Report one finalized worker assistant turn with the exact provider/session/
  // generation/user-message/assistant-message identity. Missing exact IDs skip
  // instead of guessing; the runtime then matches the already-applied dispatch
  // and fails closed on anything unknown or unbound. No physical tab focus is
  // required: the identities come from the provider snapshot, not tab activity.
  async function reportBrowserResultSettlement(serverSnapshot, onRejected = () => {}) {
    const sessionRef = registeredBrowserSessionRef;
    const registrationGeneration = registeredBrowserGeneration;
    if (!sessionRef || !Number.isSafeInteger(registrationGeneration)) {
      return false;
    }
    if (!serverSnapshot?.ok || serverSnapshot.finished !== true || !serverSnapshot.messageId) {
      return false;
    }
    const pending = acceptedDispatchAssignments.get(sessionRef);
    const acceptedUserMessageRef = (typeof serverSnapshot.userMessageId === "string" && serverSnapshot.userMessageId)
      || pending?.acceptedUserMessageRef
      || null;
    if (!acceptedUserMessageRef) return false;
    if (pending?.acceptedUserMessageRef && acceptedUserMessageRef !== pending.acceptedUserMessageRef) {
      return false;
    }
    const generation = pending?.acceptedUserMessageRef === acceptedUserMessageRef
      ? pending.generation : registrationGeneration;
    const assistantMessageRef = String(serverSnapshot.messageId);
    const assistantText = String(serverSnapshot.text || "").trim();
    if (!assistantText) return false;
    if (!/^bd_[0-9a-f]{64}$/.test(String(pending?.dispatchId || ""))) return false;

    const expectedConvKey = typeof registeredConvKey !== "undefined" ? registeredConvKey : null;
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
      return false;
    }
    if (expectedConvKey && typeof ADAPTER?.getConversationKey === "function"
        && ADAPTER.getConversationKey() !== expectedConvKey) {
      return false;
    }
    if (settlementRequiresAccountIdentity()) {
      const accountCheck = await verifyBrowserSettlementAccount({
        sessionRef,
        registrationGeneration,
        convKey: expectedConvKey,
      });
      if (!accountCheck.ok) {
        return false;
      }
    }
    const livePending = acceptedDispatchAssignments.get(sessionRef);
    if (!livePending
        || livePending.dispatchId !== pending.dispatchId
        || (livePending.acceptedUserMessageRef && livePending.acceptedUserMessageRef !== acceptedUserMessageRef)) {
      return false;
    }
    if (livePending.reportedAssistantRef === assistantMessageRef
        && livePending.acceptedUserMessageRef === acceptedUserMessageRef) {
      return true;
    }
    const response = await sendBg({
      type: "h2w_browser_result",
      dispatch_id: livePending.dispatchId,
      provider: ADAPTER.name,
      session_ref: sessionRef,
      generation,
      accepted_user_message_ref: String(acceptedUserMessageRef),
      assistant_message_ref: assistantMessageRef,
      assistant_text: assistantText,
    });
    const accountRejected = [
      "browser_result_account_mismatch",
      "browser_result_account_unavailable",
      "browser_result_session_mismatch",
      "browser_dispatch_result_account_mismatch",
      "experimental_site_disabled",
    ].includes(response?.error);
    // #624/#421: the provider auto-title lands with the first assistant reply,
    // so the projected title is re-applied once after that turn settled. This
    // is armed from the observed settlement itself, not from the ACK result:
    // an uncertain/rejected ACK must not leave the provider auto-title in
    // place. It stays off the ACK critical path.
    if (!accountRejected && typeof reapplyChatGptConversationTitleAfterSettlement === "function") {
      void reapplyChatGptConversationTitleAfterSettlement().catch(() => {});
    }
    if (response?.ok === true) {
      const current = acceptedDispatchAssignments.get(sessionRef);
      // A newer accepted assignment may arrive while the previous ACK is in
      // flight. Preserve it so its result still gets observed on the next tick.
      if (!current || (current.generation === generation
          && current.acceptedUserMessageRef === acceptedUserMessageRef)) {
        acceptedDispatchAssignments.set(sessionRef, {
          dispatchId: livePending.dispatchId,
          generation,
          acceptedUserMessageRef: String(acceptedUserMessageRef),
          reportedAssistantRef: assistantMessageRef,
        });
      }
      return true;
    }
    onRejected(response?.error || null);
    return false;
  }

  function settlementRequiresAccountIdentity() {
    const site = String(ADAPTER?.name || "").trim().toLowerCase();
    if (site === "z.ai" || site === "deepseek") return false;
    if (typeof ADAPTER?.getAccountObservation === "function") return true;
    if (typeof ADAPTER?.getAccountNativeIdentity === "function"
        && (typeof BaseAdapter === "undefined"
          || ADAPTER.getAccountNativeIdentity !== BaseAdapter.prototype?.getAccountNativeIdentity)) {
      return true;
    }
    return typeof registeredAccountNativeIdentity !== "undefined";
  }

  async function verifyBrowserSettlementAccount({
    sessionRef,
    registrationGeneration,
    convKey = null,
    timeoutMs = 1500,
    requireSessionRef = true,
  } = {}) {
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
      return { ok: false, reason: "experimental_site_disabled" };
    }
    if (requireSessionRef) {
      if (!sessionRef || registeredBrowserSessionRef !== sessionRef
          || !Number.isSafeInteger(registrationGeneration)
          || registeredBrowserGeneration !== registrationGeneration) {
        return { ok: false, reason: "browser_result_session_mismatch" };
      }
    } else if ((sessionRef && registeredBrowserSessionRef !== sessionRef)
        || (Number.isSafeInteger(registrationGeneration)
          && registeredBrowserGeneration !== registrationGeneration)) {
      return { ok: false, reason: "browser_result_session_mismatch" };
    }
    const expectedConvKey = convKey || (typeof registeredConvKey !== "undefined" ? registeredConvKey : null);
    if (expectedConvKey && typeof ADAPTER?.getConversationKey === "function"
        && ADAPTER.getConversationKey() !== expectedConvKey) {
      return { ok: false, reason: "browser_result_identity_mismatch" };
    }
    if (!settlementRequiresAccountIdentity()) {
      return { ok: true, nativeIdentity: null };
    }
    const hasRegisteredAccountTracking = typeof registeredAccountNativeIdentity !== "undefined";
    const expectedAccount = hasRegisteredAccountTracking ? registeredAccountNativeIdentity : null;
    if (hasRegisteredAccountTracking && !expectedAccount) {
      return { ok: false, reason: "browser_result_account_unavailable" };
    }
    const hasObservationReader = typeof ADAPTER?.getAccountObservation === "function";
    const hasIdentityReader = typeof ADAPTER?.getAccountNativeIdentity === "function";
    if (!hasObservationReader && !hasIdentityReader) {
      return { ok: false, reason: "browser_result_account_unavailable" };
    }
    const boundedMs = Number.isFinite(timeoutMs) && timeoutMs > 0 ? timeoutMs : 1500;
    const hasTimers = typeof setTimeout === "function" && typeof clearTimeout === "function";
    let timer = null;
    let liveIdentity = null;
    try {
      const readTask = (async () => {
        if (hasObservationReader) {
          const observed = await ADAPTER.getAccountObservation(boundedMs);
          return typeof observed?.nativeIdentity === "string" && observed.nativeIdentity.trim()
            ? observed.nativeIdentity.trim()
            : null;
        }
        const value = await ADAPTER.getAccountNativeIdentity(boundedMs);
        return typeof value === "string" && value.trim() ? value.trim() : null;
      })().catch(() => null);
      liveIdentity = hasTimers
        ? await Promise.race([
            readTask,
            new Promise((resolve) => {
              timer = setTimeout(() => resolve(null), boundedMs);
            }),
          ])
        : await readTask;
    } finally {
      if (timer !== null) clearTimeout(timer);
    }
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
      return { ok: false, reason: "experimental_site_disabled" };
    }
    if (!liveIdentity) {
      if (typeof resetRegistrationOnAccountSwitch === "function") {
        resetRegistrationOnAccountSwitch(null);
      }
      return { ok: false, reason: "browser_result_account_unavailable" };
    }
    if ((expectedAccount && liveIdentity !== expectedAccount)
        || (hasRegisteredAccountTracking && registeredAccountNativeIdentity !== liveIdentity)) {
      if (typeof resetRegistrationOnAccountSwitch === "function") {
        resetRegistrationOnAccountSwitch(liveIdentity);
      }
      return { ok: false, reason: "browser_result_account_mismatch" };
    }
    if (requireSessionRef
        ? (registeredBrowserSessionRef !== sessionRef
          || registeredBrowserGeneration !== registrationGeneration)
        : ((sessionRef && registeredBrowserSessionRef !== sessionRef)
          || (Number.isSafeInteger(registrationGeneration)
            && registeredBrowserGeneration !== registrationGeneration))) {
      return { ok: false, reason: "browser_result_session_mismatch" };
    }
    if (expectedConvKey && typeof ADAPTER?.getConversationKey === "function"
        && ADAPTER.getConversationKey() !== expectedConvKey) {
      return { ok: false, reason: "browser_result_identity_mismatch" };
    }
    return { ok: true, nativeIdentity: liveIdentity };
  }

  // Recover only an existing proven assignment, including its original
  // generation. A browser reload must not relabel it with a new generation.
  function restoreBrowserResultAssignment(pending) {
    if (!registeredBrowserSessionRef || !/^bd_[0-9a-f]{64}$/.test(String(pending?.dispatch_id || ""))
        || !Number.isSafeInteger(pending?.generation)
        || pending.generation < 1 || typeof pending.accepted_user_message_ref !== "string"
        || !pending.accepted_user_message_ref) return;
    const current = acceptedDispatchAssignments.get(registeredBrowserSessionRef);
    // session.create records its assignment before the runtime synthesizes the
    // dispatch, so dispatchId is still null. Adopt the runtime dispatch only
    // when the accepted user message and generation match exactly.
    if (current && !current.dispatchId
        && current.acceptedUserMessageRef === pending.accepted_user_message_ref
        && current.generation === pending.generation) {
      acceptedDispatchAssignments.set(registeredBrowserSessionRef, { ...current, dispatchId: pending.dispatch_id });
      return;
    }
    if (!current) {
      acceptedDispatchAssignments.set(registeredBrowserSessionRef, {
        dispatchId: pending.dispatch_id,
        generation: pending.generation,
        acceptedUserMessageRef: pending.accepted_user_message_ref,
        reportedAssistantRef: null,
      });
    }
  }

  // ChatGPT may rate-limit the authenticated conversation snapshot endpoint
  // while the signed-in page already exposes exact provider turn IDs. This is
  // intentionally stricter than treating visible assistant text as settled: the
  // latest DOM user turn must equal the accepted dispatch identity, the assistant
  // needs its own exact provider turn ID and non-empty text, and generation/tool
  // execution must have stopped. The observer below additionally requires the
  // same candidate on two probes before durable settlement.
  function chatGptDomResultCandidate(pending) {
    if (ADAPTER.name !== "chatgpt" || !pending?.acceptedUserMessageRef || isTurnInProgress()) {
      return null;
    }
    const turns = chatGptDomTurnSequence();
    let latestUserIndex = -1;
    for (let index = turns.length - 1; index >= 0; index -= 1) {
      if (turns[index]?.role === "user") {
        latestUserIndex = index;
        break;
      }
    }
    const user = latestUserIndex >= 0 ? turns[latestUserIndex] : null;
    if (!user || user.messageId !== pending.acceptedUserMessageRef) {
      return null;
    }
    let assistant = null;
    for (let index = latestUserIndex + 1; index < turns.length; index += 1) {
      if (turns[index]?.role === "assistant" && turns[index]?.messageId && turns[index]?.text) {
        assistant = turns[index];
      }
    }
    if (!assistant) {
      return null;
    }
    return {
      ok: true,
      currentNodeRole: "assistant",
      finished: true,
      messageId: assistant.messageId,
      userMessageId: user.messageId,
      text: assistant.text,
    };
  }

  function providerDomResultCandidate(pending) {
    if (ADAPTER.name === "chatgpt") return chatGptDomResultCandidate(pending);
    if (!pending?.acceptedUserMessageRef
        || isTurnInProgress()
        || typeof ADAPTER.getResultSettlementSnapshot !== "function") {
      return null;
    }
    try {
      const candidate = ADAPTER.getResultSettlementSnapshot(pending.acceptedUserMessageRef);
      if (!candidate?.ok
          || candidate.finished !== true
          || candidate.userMessageId !== pending.acceptedUserMessageRef
          || typeof candidate.messageId !== "string"
          || !candidate.messageId
          || typeof candidate.text !== "string"
          || !candidate.text.trim()) {
        return null;
      }
      return candidate;
    } catch (_) {
      return null;
    }
  }

  // Browser workers need no native pane binding, automation, or tab focus.
  // The existing route timer probes only a proven assignment. Transient errors
  // back off without dropping it. A newly-created session gets a bounded grace
  // period while its synthesized dispatch is persisted; after that, three
  // explicit identity rejections stop probes until a new assignment.
  let browserResultProbeState = null;
  async function observeBrowserResultSettlement(options = {}) {
    const immediate = options?.immediate === true;
    const convKey = ADAPTER.getConversationKey();
    const sessionRef = registeredBrowserSessionRef;
    const registrationGeneration = registeredBrowserGeneration;
    const pending = acceptedDispatchAssignments.get(sessionRef);
    const usesChatGptSnapshot = ADAPTER.name === "chatgpt";
    const supportsDomSettlement = typeof ADAPTER.getResultSettlementSnapshot === "function";
    if ((!usesChatGptSnapshot && !supportsDomSettlement)
        || !sessionRef || !registrationGeneration
        || !convKey || convKey !== registeredConvKey || !pending || pending.reportedAssistantRef) return false;
    if (!browserResultProbeState || browserResultProbeState.pending !== pending
        || browserResultProbeState.sessionRef !== sessionRef) {
      browserResultProbeState = { sessionRef, pending, nextAt: 0, inFlight: false, rejected: 0, retryMs: 5000 };
    }
    const probe = browserResultProbeState;
    if (probe.rejected >= 3 || probe.inFlight || (!immediate && Date.now() < probe.nextAt)) return false;
    probe.inFlight = true;
    probe.nextAt = Date.now() + probe.retryMs;
    try {
      const preCheck = await verifyBrowserSettlementAccount({
        sessionRef,
        registrationGeneration,
        convKey,
      });
      if (!preCheck.ok || acceptedDispatchAssignments.get(sessionRef) !== pending) return false;
      const server = usesChatGptSnapshot ? await fetchChatGptConversationSnapshot() : null;
      if (ADAPTER.getConversationKey() !== convKey || registeredConvKey !== convKey
          || registeredBrowserSessionRef !== sessionRef || registeredBrowserGeneration !== registrationGeneration
          || acceptedDispatchAssignments.get(sessionRef) !== pending) return false;
      let settledSnapshot = server;
      if (!usesChatGptSnapshot || !server?.ok) {
        if (usesChatGptSnapshot) {
          const fallbackCheck = await verifyBrowserSettlementAccount({
            sessionRef,
            registrationGeneration,
            convKey,
          });
          if (!fallbackCheck.ok || acceptedDispatchAssignments.get(sessionRef) !== pending) return false;
        }
        const domCandidate = providerDomResultCandidate(pending);
        if (!domCandidate) {
          probe.domCandidate = null;
          probe.retryMs = Math.min(probe.retryMs * 2, 60000);
          return false;
        }
        const signature = JSON.stringify([
          domCandidate.userMessageId,
          domCandidate.messageId,
          domCandidate.text,
        ]);
        if (!probe.domCandidate || probe.domCandidate.signature !== signature) {
          probe.domCandidate = { signature, firstSeenAt: Date.now() };
          probe.retryMs = 1000;
          return false;
        }
        if (Date.now() - probe.domCandidate.firstSeenAt < 1000) {
          probe.retryMs = 1000;
          return false;
        }
        settledSnapshot = domCandidate;
      } else {
        probe.domCandidate = null;
        if (server.finished !== true || !server.messageId) return false;
      }
      if (settledSnapshot.userMessageId !== pending.acceptedUserMessageRef) {
        probe.rejected += 1;
        return false;
      }
      const settled = await reportBrowserResultSettlement(settledSnapshot, (error) => {
        if (error === "browser_dispatch_result_conflict"
            || (error === "browser_dispatch_result_unmatched"
              && (!Number.isFinite(pending.unmatchedGraceUntil)
                || Date.now() >= pending.unmatchedGraceUntil))) {
          probe.rejected += 1;
        }
      });
      if (settled
          && ADAPTER.policy?.exactTurnReference === true
          && typeof ADAPTER.clearSubmitBaseline === "function") {
        ADAPTER.clearSubmitBaseline();
      }
      probe.retryMs = settled ? 5000 : Math.min(probe.retryMs * 2, 60000);
      return settled;
    } finally {
      probe.nextAt = Date.now() + probe.retryMs;
      probe.inFlight = false;
    }
  }

  // Browser Registry identity cached by the page script survives MV3
  // service-worker suspension. It contains only Herdr opaque refs/generation,
  // never the provider account's raw native identity.
  let registeredConvKey = null;
  let registeredBrowserSessionRef = null;
  let registeredBrowserAccountRef = null;
  // #624: ChatGPT generates its auto-title after the first assistant reply, so
  // the title projected during session creation gets overwritten. Keep the
  // projected target and the outcome of the single bounded reapply so the
  // final state can be reported with the session evidence.
  let chatGptTitleProjectionTarget = null;
  let chatGptTitleProjectionResult = null;
  let chatGptTitleProjectionReapplied = false;
  let chatGptTitleProjectionReapplying = false;
  let registeredBrowserGeneration = null;
  let registeredHerdrAppKeyword = null;
  let registeredConversationBound = false;
  let browserRegistrationAttempt = 0;
  let chatGptProjectCatalogCache = { accountNativeIdentity: null, fetchedAt: 0, projects: [] };
  const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
  const BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS = 5 * 60 * 1000;
  let browserPendingDispatchRefresh = null;
  // Exact accepted provider user-message identity reported by the last proven
  // browser_dispatch.submit. Used as the settlement fallback only when a live
  // provider snapshot omits the user message id; it never invents an identity.
  const acceptedDispatchAssignments = new Map();
  let durableArchiveRetryTimer = null;

  function clearBrowserPendingDispatchRefresh(removeStoredReservation = false) {
    browserPendingDispatchRefresh = null;
    if (removeStoredReservation) {
      try { sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY); } catch (_) {}
    }
  }

  function armBrowserPendingDispatchRefresh(reservationRef) {
    if (!/^bsr_[0-9a-f]{64}$/.test(String(reservationRef || ""))) return;
    if (browserPendingDispatchRefresh?.reservationRef === reservationRef) return;
    browserPendingDispatchRefresh = {
      reservationRef,
      until: Date.now() + BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS,
      nextAt: Date.now() + 1000,
      retryMs: 1000,
      inFlight: false,
    };
  }

  function maybeRefreshBrowserPendingDispatchAssignment() {
    const refresh = browserPendingDispatchRefresh;
    if (!refresh) return;
    // Satisfied only once the assignment carries the runtime dispatch identity.
    if (registeredBrowserSessionRef
        && /^bd_[0-9a-f]{64}$/.test(String(acceptedDispatchAssignments.get(registeredBrowserSessionRef)?.dispatchId || ""))) {
      clearBrowserPendingDispatchRefresh(true);
      return;
    }
    if (Date.now() >= refresh.until) {
      clearBrowserPendingDispatchRefresh(true);
      return;
    }
    // Worker tabs created by session.create are background tabs by design, so
    // this bounded (5 min, backoff to 30s) refresh must not wait for visibility;
    // otherwise the result observer never learns its dispatch identity.
    if (refresh.inFlight || Date.now() < refresh.nextAt) return;
    refresh.inFlight = true;
    refresh.nextAt = Date.now() + refresh.retryMs;
    refresh.retryMs = Math.min(refresh.retryMs * 2, 30000);
    void registerCurrentConversation("session-create-pending-dispatch")
      .finally(() => {
        if (browserPendingDispatchRefresh === refresh) refresh.inFlight = false;
      });
  }

  function scheduleDurableArchiveRetryWake(convKey, delayMs) {
    const targetConvKey = String(convKey || "").trim();
    if (!targetConvKey) return false;
    if (durableArchiveRetryTimer) clearTimeout(durableArchiveRetryTimer);
    durableArchiveRetryTimer = setTimeout(() => {
      durableArchiveRetryTimer = null;
      if (!runtimeAlive() || isTurnInProgress()) return;
      const currentConvKey = ADAPTER.getConversationKey();
      if (!currentConvKey || currentConvKey !== targetConvKey) return;
      try {
        chrome.runtime.sendMessage({
          type: "h2w_durable_archive_ready",
          convKey: currentConvKey,
          trigger: "bounded-retry",
        });
      } catch (_) {}
    }, Math.max(0, Math.min(60000, Number(delayMs) || 0)));
    return true;
  }

  // ---- Hidden-tab idle timer suspension (#1039) ----
  // Idle hidden AI tabs (no unsettled dispatch, no pending refresh or
  // registration, no fresh submit anchor, stable route key) suspend the
  // route-watch and turn-watch intervals so the renderer can sleep. Any wake
  // signal re-arms them; the next tick lands within one period, which is the
  // same worst-case latency as the always-on timers.
  const HIDDEN_TIMER_ACTIVITY_GRACE_MS = 15000;
  const HIDDEN_TIMER_SUBMIT_ANCHOR_MS = 30000;
  const hiddenIdleIntervals = [];
  let hiddenTimerActivityUntil = 0;

  function hasUnsettledBrowserDispatch() {
    for (const assignment of acceptedDispatchAssignments.values()) {
      if (!assignment || assignment.reportedAssistantRef) continue;
      // A probe that exhausted its rejections never retries; it must not pin
      // the tab awake forever.
      if (browserResultProbeState?.pending === assignment && browserResultProbeState.rejected >= 3) continue;
      return true;
    }
    return false;
  }

  function shouldKeepHiddenTimersActive() {
    if (!document.hidden) return true;
    const now = Date.now();
    if (now < hiddenTimerActivityUntil) return true;
    if (browserPendingDispatchRefresh || registrationInFlight.size > 0) return true;
    if (hasUnsettledBrowserDispatch()) return true;
    const submitAt = Number(conversationHealth?.last_user_submit_at || 0);
    if (submitAt > 0 && now - submitAt <= HIDDEN_TIMER_SUBMIT_ANCHOR_MS) return true;
    // A hidden session.create worker moves from the new-chat route to /c/<id>
    // without a history event; an unregistered key keeps the poll alive.
    return (ADAPTER.getConversationKey() || null) !== (registeredConvKey || null);
  }

  function noteHiddenTimerActivity() {
    hiddenTimerActivityUntil = Date.now() + HIDDEN_TIMER_ACTIVITY_GRACE_MS;
    for (const interval of hiddenIdleIntervals) interval.rearm();
  }

  function mountHiddenIdleInterval(run, intervalMs, { onResume } = {}) {
    if (!BROWSER_PERFORMANCE?.createSuspendableInterval) {
      setInterval(run, intervalMs);
      return null;
    }
    const interval = BROWSER_PERFORMANCE.createSuspendableInterval(run, {
      intervalMs,
      keepActive: shouldKeepHiddenTimersActive,
      onResume,
    });
    hiddenIdleIntervals.push(interval);
    interval.start();
    return interval;
  }

  try {
    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) noteHiddenTimerActivity();
    });
    window.addEventListener("popstate", () => { noteHiddenTimerActivity(); });
    window.addEventListener("hashchange", () => { noteHiddenTimerActivity(); });
    // Every background command (dispatch, actuation, handshake, control) is a
    // wake signal. Returning undefined leaves the response channel to the
    // command listener below.
    chrome.runtime.onMessage.addListener(() => { noteHiddenTimerActivity(); });
  } catch (_) { /* timers then simply stay armed */ }

  // ---- Message listener ----
  try {
    chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
      if (msg?.type === "h2w_schedule_durable_archive_retry") {
        sendResponse({ ok: scheduleDurableArchiveRetryWake(msg?.convKey, msg?.delay_ms) });
        return;
      }
      if (msg?.type === "h2w_sync_project_instructions") {
        void performChatGptProjectInstructionsSync(msg)
          .then((result) => sendResponse(result))
          .catch(() => sendResponse({ ok: false, error: "project-instructions-sync-failed" }));
        return true;
      }
      if (msg?.type === "h2w_browser_actuation") {
        void performBrowserActuationCommand(msg.command || {})
          .then((evidence) => sendResponse({ ok: true, evidence }))
          .catch(() => sendResponse({
            ok: false,
            evidence: {
              ...browserActuationEvidence(Number(msg?.command?.expected_generation || 0)),
              command_accepted: true,
            },
          }));
        return true;
      }
      if (msg?.type === "h2w_get_convkey") {
        void (async () => {
          if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
            sendResponse({
              convKey: null,
              url: location.href,
              site: ADAPTER.name,
              disabled: true,
              browserProjectId: null,
              browserProjectName: null,
              browserSessionRef: null,
              browserGeneration: null,
              registrationStatus: "experimental_site_disabled",
            });
            return;
          }
          let convKey = ADAPTER.getConversationKey();
          // An explicit refresh re-runs the ordinary content registration even
          // when this route already holds a registration from an older extension
          // generation; without it the handshake stays a pure read and returns
          // the previously registered opaque refs.
          const refreshObservation = msg?.refreshObservation === true;
          const rawWaitTimeoutMs = Number(msg?.waitTimeoutMs);
          const waitTimeoutMs = Number.isFinite(rawWaitTimeoutMs) && rawWaitTimeoutMs > 0
            ? rawWaitTimeoutMs
            : 0;
          let registrationTimedOut = false;
          if (convKey && (refreshObservation
              || registeredConvKey !== convKey
              || !registeredBrowserSessionRef || !registeredBrowserGeneration)) {
            // This read handshake stays opaque: it carries no account identity.
            // The lazy recovery below runs the ordinary content registration,
            // which is the single identity source and publishes provider /
            // account / space / session facts through the existing h2w_register
            // path. Callers that need those facts trigger this handshake rather
            // than receiving raw account identity here.
            const regPromise = registerCurrentConversation("identity-recovery", { refreshObservation })
              .catch(() => null);
            if (waitTimeoutMs > 0) {
              const TIMEOUT_SENTINEL = Symbol("convkey-wait-timeout");
              let timer = null;
              try {
                const outcome = await Promise.race([
                  regPromise,
                  new Promise((resolve) => {
                    timer = setTimeout(() => resolve(TIMEOUT_SENTINEL), waitTimeoutMs);
                    timer?.unref?.();
                  }),
                ]);
                if (outcome === TIMEOUT_SENTINEL) registrationTimedOut = true;
              } finally {
                if (timer !== null) clearTimeout(timer);
              }
            } else {
              await regPromise;
            }
            convKey = ADAPTER.getConversationKey();
          }
          const identityMatchesRoute = Boolean(convKey && registeredConvKey === convKey);
          const exposeRegisteredRefs = identityMatchesRoute && !(refreshObservation && registrationTimedOut);
          const project = ADAPTER.name === "chatgpt"
            ? currentChatGptProjectFromCatalog(chatGptProjectCatalogCache.projects)
            : (typeof ADAPTER.getProjectIdentity === "function" ? ADAPTER.getProjectIdentity() : null);
          sendResponse({
            convKey,
            url: location.href,
            site: ADAPTER.name,
            browserProjectId: project?.id || null,
            browserProjectName: project?.name || null,
            browserSessionRef: exposeRegisteredRefs ? registeredBrowserSessionRef : null,
            browserGeneration: exposeRegisteredRefs ? registeredBrowserGeneration : null,
            registrationStatus: registrationTimedOut ? "registration_pending" : lastBrowserRegistrationStatus,
            registrationPending: registrationTimedOut === true,
            recoveryTimedOut: registrationTimedOut === true,
            identityRelation: lastBrowserIdentityRelation,
            contactProof: lastBrowserContactProof,
            bearerRelation: lastBrowserBearerRelation,
            identityShape: lastBrowserIdentityShape,
          });
        })();
        return true;
      }
      if (msg?.type === "h2w_snapshot_turn") {
        void (async () => {
          const currentConvKey = typeof ADAPTER?.getConversationKey === "function"
            ? ADAPTER.getConversationKey()
            : null;
          const blockedSnapshot = (error) => ({
            ok: false,
            blocked: true,
            error: error || "snapshot_account_mismatch",
            convKey: currentConvKey,
            userText: "",
            assistantText: "",
            generating: false,
            turnInProgress: false,
            substantive: false,
            endedAt: Date.now(),
            serverOk: false,
            serverFinished: null,
            serverMessageId: null,
            serverCurrentNodeRole: "",
            transcript: "",
            pressureState: null,
            handoffBlocked: false,
            handoffBlockReason: null,
          });
          const verifySnapshotScope = async () => {
            if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
              return { ok: false, reason: "experimental_site_disabled" };
            }
            const expectedConvKey = typeof msg?.expectedConvKey === "string" && msg.expectedConvKey.trim()
              ? msg.expectedConvKey.trim()
              : null;
            if (expectedConvKey && currentConvKey !== expectedConvKey) {
              return { ok: false, reason: "snapshot_conversation_mismatch" };
            }
            const expectedSessionRef = typeof msg?.expectedSessionRef === "string" && msg.expectedSessionRef.trim()
              ? msg.expectedSessionRef.trim()
              : null;
            const currentSessionRef = typeof registeredBrowserSessionRef === "string" && registeredBrowserSessionRef
              ? registeredBrowserSessionRef
              : null;
            if (expectedSessionRef && currentSessionRef !== expectedSessionRef) {
              return { ok: false, reason: "snapshot_session_mismatch" };
            }
            const hasIdentityReader = typeof ADAPTER?.getAccountObservation === "function"
              || typeof ADAPTER?.getAccountNativeIdentity === "function";
            const shouldVerifyAccount = typeof verifyBrowserSettlementAccount === "function"
              && hasIdentityReader
              && (Boolean(expectedSessionRef)
                || Boolean(msg?.expectedAccountRef)
                || Boolean(currentSessionRef)
                || (typeof registeredAccountNativeIdentity !== "undefined" && Boolean(registeredAccountNativeIdentity)));
            if (shouldVerifyAccount) {
              const check = await verifyBrowserSettlementAccount({
                sessionRef: expectedSessionRef || currentSessionRef,
                registrationGeneration: Number.isSafeInteger(registeredBrowserGeneration)
                  ? registeredBrowserGeneration
                  : null,
                convKey: expectedConvKey || currentConvKey,
                requireSessionRef: Boolean(expectedSessionRef),
              });
              if (!check.ok) return check;
            }
            return { ok: true };
          };
          const preScope = await verifySnapshotScope();
          if (!preScope.ok) {
            sendResponse(blockedSnapshot(preScope.reason));
            return;
          }
          const domAssistantText = lastMessageByRole("assistant");
          const domUserText = lastMessageByRole("user");
          const domGenerating = isComposerGenerating();
          const domTurnInProgress = isTurnInProgress();
          const server = ADAPTER.name === "chatgpt"
            ? await fetchChatGptConversationSnapshot()
            : { ok: false };
          const pressure = CONTEXT_PRESSURE ? await updateContextPressure() : null;
          const postScope = await verifySnapshotScope();
          if (!postScope.ok) {
            sendResponse(blockedSnapshot(postScope.reason));
            return;
          }
          const visibleLimit = visibleConversationLimitSignal();
          const serverAssistantCurrent = Boolean(server?.ok && server.currentNodeRole === "assistant");
          const serverUserCurrent = Boolean(server?.ok && server.currentNodeRole === "user");
          const serverSettled = serverAssistantCurrent && server.finished === true;
          const serverOpen = serverAssistantCurrent && server.finished === false;
          if (serverSettled && (typeof isExperimentalSiteActive !== "function" || isExperimentalSiteActive())) {
            void reportBrowserResultSettlement(server).catch(() => {});
          }
          const assistantText = serverAssistantCurrent && server.text
            ? String(server.text)
            : (serverUserCurrent ? "" : domAssistantText);
          const userText = server?.ok && server.userText
            ? String(server.userText)
            : domUserText;
          sendResponse({
            ok: true,
            session_ref: typeof registeredBrowserSessionRef === "string" && registeredBrowserSessionRef
              ? registeredBrowserSessionRef
              : null,
            convKey: ADAPTER.getConversationKey(),
            userText,
            assistantText,
            generating: serverSettled ? false : (serverOpen ? true : domGenerating),
            turnInProgress: serverSettled ? false : (serverOpen ? true : domTurnInProgress),
            substantive: looksLikeSubstantiveReply(assistantText),
            endedAt: Date.now(),
            serverOk: server?.ok === true,
            serverFinished: serverAssistantCurrent ? server.finished : null,
            serverMessageId: serverAssistantCurrent ? server.messageId || null : null,
            serverCurrentNodeRole: server?.ok ? server.currentNodeRole || "" : "",
            transcript: server?.ok && server.transcript ? server.transcript : domConversationTranscript(),
            pressureState: pressure?.state || null,
            handoffBlocked: Boolean(visibleLimit),
            handoffBlockReason: visibleLimit ? "conversation_limit_ui" : null,
          });
        })();
        return true;
      }
      if (msg?.type === "h2w_handoff_prompt") {
        (async () => {
          const siteEpoch = typeof currentExperimentalSiteEpoch === "function" ? currentExperimentalSiteEpoch() : 0;
          const isCurrent = () => (typeof isExperimentalSiteEpochCurrent === "function"
            ? isExperimentalSiteEpochCurrent(siteEpoch)
            : true);
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          const expectedAccountRef = typeof msg?.expectedAccountRef === "string" && msg.expectedAccountRef.trim()
            ? msg.expectedAccountRef.trim()
            : null;
          const expectedConvKey = typeof msg?.expectedConvKey === "string" && msg.expectedConvKey.trim()
            ? msg.expectedConvKey.trim()
            : null;
          const preparedGuard = await prepareHandoffActuationGuard({
            expectedAccountRef,
            expectedConvKey,
            allowPostAttemptRouteChange: false,
            isCurrent,
          });
          if (!preparedGuard.ok) {
            sendResponse(preparedGuard.response);
            return;
          }
          const handoffGuard = preparedGuard.guard;
          await ensureConversationHealth();
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          const beforeText = SPEAKS?.enabled ? SPEAKS.getLatestReply() : "";
          const beforeCount = SPEAKS?.enabled ? SPEAKS.getReplyBlockCount() : 0;
          const result = await performWake({
            template: msg.template || "",
            autoAllow: false,
            handoff: true,
            ...(handoffGuard ? { actuationGuard: handoffGuard } : {}),
            requiredApps: Array.isArray(msg.requiredApps) ? msg.requiredApps : currentHerdrRequiredApps(),
            _siteEpoch: siteEpoch,
          });
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          if (result?.ok && ADAPTER.name === "chatgpt" && CONVERSATION_HEALTH && conversationHealth) {
            markConversationState(CONVERSATION_HEALTH.markReplyWaiting(conversationHealth));
          }
          if (!result?.ok || ADAPTER.name === "chatgpt") {
            if (result?.ok && ADAPTER.name === "chatgpt") {
              // A hard conversation cap can surface only after Send is accepted.
              // Give the page a short window to expose that terminal UI signal
              // so background can switch immediately to the fallback summarizer.
              await wait(1200);
              const visibleLimit = visibleConversationLimitSignal();
              sendResponse({
                ...result,
                handoffBlocked: Boolean(visibleLimit),
                handoffBlockReason: visibleLimit ? "conversation_limit_ui" : null,
              });
              return;
            }
            sendResponse(result);
            return;
          }
          const reply = await waitForStableAssistantReply(beforeText, beforeCount);
          sendResponse({ ...result, ...reply });
        })();
        return true;
      }
      if (msg?.type === "h2w_handoff_seed") {
        (async () => {
          const siteEpoch = typeof currentExperimentalSiteEpoch === "function" ? currentExperimentalSiteEpoch() : 0;
          const isCurrent = () => (typeof isExperimentalSiteEpochCurrent === "function"
            ? isExperimentalSiteEpochCurrent(siteEpoch)
            : true);
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          const expectedAccountRef = typeof msg?.expectedAccountRef === "string" && msg.expectedAccountRef.trim()
            ? msg.expectedAccountRef.trim()
            : null;
          const expectedProjectId = typeof msg?.expectedProjectId === "string" && msg.expectedProjectId.trim()
            ? msg.expectedProjectId.trim()
            : null;
          const expectedProjectHome = msg?.expectedProjectHome === true;
          const sourceConvKey = typeof msg?.sourceConvKey === "string" && msg.sourceConvKey.trim()
            ? msg.sourceConvKey.trim()
            : null;
          const preparedGuard = await prepareHandoffActuationGuard({
            expectedAccountRef,
            expectedProjectId,
            expectedProjectHome,
            sourceConvKey,
            allowPostAttemptRouteChange: true,
            isCurrent,
          });
          if (!preparedGuard.ok) {
            sendResponse(preparedGuard.response);
            return;
          }
          const handoffGuard = preparedGuard.guard;
          await ensureConversationHealth();
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          const result = await performWake({
            template: msg.template || "",
            autoAllow: false,
            handoff: true,
            ...(handoffGuard ? { actuationGuard: handoffGuard } : {}),
            requiredApps: Array.isArray(msg.requiredApps) ? msg.requiredApps : currentHerdrRequiredApps(),
            _siteEpoch: siteEpoch,
          });
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          if (!result?.ok) { sendResponse(result); return; }
          if (ADAPTER.name === "chatgpt" && CONVERSATION_HEALTH && conversationHealth) {
            markConversationState(CONVERSATION_HEALTH.markReplyWaiting(conversationHealth));
          }
          const confirmed = await waitForHandoffTarget(msg.transferId, 25000, {
            expectedProjectId,
            sourceConvKey,
            actuationGuard: handoffGuard,
            isCurrent,
          });
          sendResponse({ ...result, ...confirmed });
        })();
        return true;
      }
      if (msg?.type === "h2w_handoff_probe") {
        (async () => {
          const expectedAccountRef = typeof msg?.expectedAccountRef === "string" && msg.expectedAccountRef.trim()
            ? msg.expectedAccountRef.trim()
            : null;
          const hasAdapterIdentity = typeof ADAPTER.getAccountObservation === "function"
            || typeof ADAPTER.getAccountNativeIdentity === "function";
          const targetConvKey = ADAPTER.getConversationKey();
          const targetUrl = typeof location !== "undefined" ? location.href : null;
          const inputEl = ADAPTER.getInputEl();
          const seedConfirmed = hasHandoffTransferMarker(lastMessageByRole("user"), msg.transferId);
          // A ChatGPT Project-home navigation can report tab load complete before
          // the SPA mounts its composer. Background waits on this bounded signal
          // before it injects a handoff seed.
          const composerReady = Boolean(inputEl && elementVisible(inputEl));
          if (expectedAccountRef && hasAdapterIdentity) {
            if (registeredBrowserAccountRef && registeredBrowserAccountRef !== expectedAccountRef) {
              const liveProbe = await readLiveAccountIdentityBounded(1500);
              if (!liveProbe.nativeIdentity) {
                if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
                sendResponse({
                  ok: false,
                  identityInvalidated: true,
                  error: "handoff_account_unavailable",
                  seedConfirmed: false,
                  composerReady: false,
                });
                return;
              }
              if (registeredAccountNativeIdentity && liveProbe.nativeIdentity === registeredAccountNativeIdentity) {
                sendResponse({
                  ok: false,
                  identityInvalidated: true,
                  error: "handoff_account_mismatch",
                  seedConfirmed: false,
                  composerReady: false,
                });
                return;
              }
              if (typeof resetRegistrationOnAccountSwitch === "function") {
                resetRegistrationOnAccountSwitch(liveProbe.nativeIdentity);
              }
              sendResponse({
                ok: true,
                accountPending: true,
                targetConvKey,
                targetUrl,
                seedConfirmed: false,
                composerReady: false,
              });
              return;
            }
            if (!registeredBrowserAccountRef) {
              sendResponse({
                ok: true,
                accountPending: true,
                targetConvKey,
                targetUrl,
                seedConfirmed: false,
                composerReady: false,
              });
              return;
            }
            sendResponse({
              ok: true,
              accountVerified: true,
              targetConvKey,
              targetUrl,
              seedConfirmed,
              composerReady,
            });
            return;
          }
          sendResponse({
            ok: true,
            targetConvKey,
            targetUrl,
            seedConfirmed,
            composerReady,
          });
        })();
        return true;
      }
      if (msg?.type === "h2w_handoff_committed" || msg?.type === "h2w_handoff_moved") {
        if (usesOperationalHud()) void refreshPageHud();
        sendResponse({ ok: true });
        return;
      }
      if (msg?.type === "h2w_bound" || msg?.type === "h2w_unbound") {
        if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) return;
        console.log(`[h2w] ${msg.type === "h2w_bound" ? "bound " + msg.pane : "unbound"}`);
        void registerCurrentConversation("binding-changed");
        if (usesOperationalHud()) void refreshPageHud();
        return;
      }
      if (msg?.type === "h2w_automation_changed") {
        if (experimentalFlag) {
          if (msg?.experimentalSites && Object.prototype.hasOwnProperty.call(msg.experimentalSites, ADAPTER.name)) {
            const startedDeferredStartup = applyExperimentalSiteState(
              msg.experimentalSites[ADAPTER.name] === true,
            );
            if (!isExperimentalSiteActive()) {
              sendResponse({ ok: true, disabled: true });
              return;
            }
            if (startedDeferredStartup) {
              sendResponse({ ok: true });
              return;
            }
          } else {
            const prevStartupRunSeq = wakeStartupRunSeq;
            void syncExperimentalSiteStateFromStorage().then((active) => {
              if (!active || wakeStartupRunSeq !== prevStartupRunSeq) return;
              void refreshAutomationState().then(() => {
                syncAutomationPermissionWatch();
                if (usesOperationalHud()) void refreshPageHud();
              });
            });
            sendResponse({ ok: true });
            return;
          }
        }
        void refreshAutomationState().then(() => {
          syncAutomationPermissionWatch();
          if (ADAPTER.name === "chatgpt" || (experimentalFlag && usesOperationalHud())) void refreshPageHud();
        });
        sendResponse({ ok: true });
        return;
      }
      if (msg?.type === "h2w_queue_state") {
        if (ADAPTER.name === "chatgpt" && msg.convKey === ADAPTER.getConversationKey()) {
          queuedInsertCount = Math.max(0, Number(msg.status?.count) || 0);
          ensureQueuedInsertButton();
          updateQueuedInsertButton();
        }
        sendResponse({ ok: true });
        return;
      }
      if (msg?.type === "h2w_queue_deliver") {
        (async () => {
          if (ADAPTER.name !== "chatgpt") {
            sendResponse({ ok: false, error: "unsupported-site" });
            return;
          }
          const convKey = String(msg.convKey || "");
          const batchId = String(msg.batch_id || "");
          const text = String(msg.text || "").trim();
          if (!convKey || convKey !== ADAPTER.getConversationKey()) {
            sendResponse({ ok: false, blocked: "conversation-changed" });
            return;
          }
          if (!batchId || !text) {
            sendResponse({ ok: false, error: "queue-payload-invalid" });
            return;
          }
          if (queuedInsertBatchWasDelivered(convKey, batchId)) {
            sendResponse({ ok: true, deduped: true, queued_insert: true });
            return;
          }
          const expectedQueueSessionRef = typeof msg?.expectedSessionRef === "string" && msg.expectedSessionRef.trim()
            ? msg.expectedSessionRef.trim()
            : null;
          const enforceQueueAccount = Boolean(msg?.expectedAccountRef || expectedQueueSessionRef)
            || (typeof registeredAccountNativeIdentity === "string" && Boolean(registeredAccountNativeIdentity));
          const hasAdapterIdentity = typeof ADAPTER.getAccountObservation === "function"
            || typeof ADAPTER.getAccountNativeIdentity === "function";
          const queueBaselineAccount = typeof registeredAccountNativeIdentity === "string"
            && registeredAccountNativeIdentity
            ? registeredAccountNativeIdentity
            : null;
          const queueGuard = enforceQueueAccount && hasAdapterIdentity ? {
            attempted: false,
            identityInvalidated: false,
            failureKind: null,
            failureReason: null,
            noteAttempted() { this.attempted = true; },
            noteFailure(check) {
              this.identityInvalidated = true;
              this.failureKind = check?.kind || "mismatch";
              this.failureReason = check?.reason || "queue_account_mismatch";
            },
            async verify() {
              if (this.identityInvalidated) {
                return { ok: false, kind: this.failureKind || "mismatch", reason: this.failureReason || "queue_account_mismatch" };
              }
              if (ADAPTER.getConversationKey() !== convKey) {
                const fail = { ok: false, kind: "mismatch", reason: "queue_identity_mismatch" };
                this.noteFailure(fail);
                return fail;
              }
              if (expectedQueueSessionRef && typeof registeredBrowserSessionRef !== "undefined"
                  && registeredBrowserSessionRef && registeredBrowserSessionRef !== expectedQueueSessionRef) {
                const fail = { ok: false, kind: "mismatch", reason: "queue_account_mismatch" };
                this.noteFailure(fail);
                return fail;
              }
              if (typeof registeredAccountNativeIdentity !== "undefined" && !queueBaselineAccount) {
                const fail = { ok: false, kind: "unavailable", reason: "queue_account_unavailable" };
                this.noteFailure(fail);
                return fail;
              }
              let liveIdentity = null;
              let timer = null;
              try {
                const readPromise = typeof ADAPTER.getAccountObservation === "function"
                  ? Promise.resolve(ADAPTER.getAccountObservation()).then((obs) => (
                    typeof obs?.nativeIdentity === "string" && obs.nativeIdentity.trim()
                      ? obs.nativeIdentity.trim()
                      : null
                  ))
                  : Promise.resolve(ADAPTER.getAccountNativeIdentity()).then((val) => (
                    typeof val === "string" && val.trim() ? val.trim() : null
                  ));
                liveIdentity = await Promise.race([
                  readPromise.catch(() => null),
                  new Promise((resolve) => {
                    timer = setTimeout(() => resolve(null), 1500);
                    timer?.unref?.();
                  }),
                ]);
              } finally {
                if (timer !== null) clearTimeout(timer);
              }
              if (!liveIdentity) {
                if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
                const fail = { ok: false, kind: "unavailable", reason: "queue_account_unavailable" };
                this.noteFailure(fail);
                return fail;
              }
              if (queueBaselineAccount && liveIdentity !== queueBaselineAccount) {
                if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(liveIdentity);
                const fail = { ok: false, kind: "mismatch", reason: "queue_account_mismatch" };
                this.noteFailure(fail);
                return fail;
              }
              return { ok: true, nativeIdentity: liveIdentity };
            },
          } : null;
          if (queueGuard) {
            const preQueueIdentity = await queueGuard.verify();
            if (!preQueueIdentity.ok) {
              sendResponse({
                ok: false,
                attempted: false,
                identityInvalidated: true,
                error: preQueueIdentity.reason || "queue_account_mismatch",
                queued_insert: true,
                batch_id: batchId,
              });
              return;
            }
          }
          // The queued path never interrupts a live assistant turn and never
          // overwrites a draft the user started after queueing the message.
          if (isTurnInProgress()) {
            sendResponse({ ok: false, blocked: "turn-in-progress" });
            return;
          }
          const queuedSelectedApps = typeof ADAPTER.getSelectedComposerApps === "function"
            ? ADAPTER.getSelectedComposerApps()
            : [];
          const composerHasOnlyQueuedApps = queuedSelectedApps.length > 0
            && typeof ADAPTER.composerHasOnlyAppPills === "function"
            && ADAPTER.composerHasOnlyAppPills(queuedSelectedApps);
          if (ADAPTER.inputHasContent() && !composerHasOnlyQueuedApps) {
            sendResponse({ ok: false, blocked: "user-typing" });
            return;
          }
          await ensureConversationHealth();
          const result = await performWake({
            template: text,
            autoAllow: false,
            queueInsert: true,
            ...(queueGuard ? { actuationGuard: queueGuard } : {}),
            requiredApps: queuedSelectedApps.length > 0 ? queuedSelectedApps : currentHerdrRequiredApps(),
          });
          if ((result.ok || result.uncertain === true) && !(result.identityInvalidated && !result.attempted)) {
            // An uncertain single-shot submit is terminal for this batch: the
            // provider mutation was already dispatched, so remember the batch
            // instead of letting a redelivery send a duplicate turn.
            rememberQueuedInsertBatch(convKey, batchId);
            if (CONVERSATION_HEALTH) {
              markConversationState(CONVERSATION_HEALTH.markReplyWaiting(conversationHealth));
            }
          }
          sendResponse({ ...result, queued_insert: true, batch_id: batchId });
        })();
        return true;
      }
      if (msg?.type === "h2w_wake") {
        (async () => {
          const siteEpoch = typeof currentExperimentalSiteEpoch === "function" ? currentExperimentalSiteEpoch() : 0;
          const isCurrent = () => (typeof isExperimentalSiteEpochCurrent === "function"
            ? isExperimentalSiteEpochCurrent(siteEpoch)
            : true);
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          const automationActive = await refreshAutomationState();
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          // A task this conversation dispatched itself is its own durable work,
          // so its terminal wake is not an Auto continuation: only the Auto
          // on/off preference is bypassed, the runtime must still be available,
          // and every pane-level wake keeps requiring Auto.
          const ownTaskAllowed = msg?.data?.own_task === true && automationRuntimeAvailable;
          if (msg?.data?.manual !== true && !automationActive && !ownTaskAllowed) {
            sendResponse({
              ok: false,
              blocked: automationRuntimeAvailable ? "automation-disabled" : "local-runtime-unavailable",
            });
            return;
          }
          const expectedWakeSessionRef = typeof msg?.data?.expectedSessionRef === "string"
            && msg.data.expectedSessionRef.trim()
            ? msg.data.expectedSessionRef.trim()
            : null;
          const expectedWakeConvKey = typeof msg?.data?.expectedConvKey === "string"
            && msg.data.expectedConvKey.trim()
            ? msg.data.expectedConvKey.trim()
            : null;
          const enforceWakeAccount = (msg?.data?.requireAccountIdentity === true || Boolean(expectedWakeSessionRef))
            && (typeof ADAPTER.getAccountObservation === "function"
              || typeof ADAPTER.getAccountNativeIdentity === "function");
          const wakeBaselineAccount = typeof registeredAccountNativeIdentity === "string"
            && registeredAccountNativeIdentity
            ? registeredAccountNativeIdentity
            : null;
          const wakeGuard = enforceWakeAccount ? {
            attempted: false,
            identityInvalidated: false,
            failureKind: null,
            failureReason: null,
            noteAttempted() { this.attempted = true; },
            noteFailure(check) {
              this.identityInvalidated = true;
              this.failureKind = check?.kind || "mismatch";
              this.failureReason = check?.reason || "wake_account_mismatch";
            },
            async verify() {
              if (this.identityInvalidated) {
                return { ok: false, kind: this.failureKind || "mismatch", reason: this.failureReason || "wake_account_mismatch" };
              }
              if (expectedWakeConvKey && ADAPTER.getConversationKey() !== expectedWakeConvKey) {
                const fail = { ok: false, kind: "mismatch", reason: "wake_identity_mismatch" };
                this.noteFailure(fail);
                return fail;
              }
              if (expectedWakeSessionRef && typeof registeredBrowserSessionRef !== "undefined"
                  && registeredBrowserSessionRef && registeredBrowserSessionRef !== expectedWakeSessionRef) {
                const fail = { ok: false, kind: "mismatch", reason: "wake_account_mismatch" };
                this.noteFailure(fail);
                return fail;
              }
              if (typeof registeredAccountNativeIdentity !== "undefined" && !wakeBaselineAccount) {
                const fail = { ok: false, kind: "unavailable", reason: "wake_account_unavailable" };
                this.noteFailure(fail);
                return fail;
              }
              let liveIdentity = null;
              let timer = null;
              try {
                const readPromise = typeof ADAPTER.getAccountObservation === "function"
                  ? Promise.resolve(ADAPTER.getAccountObservation()).then((obs) => (
                    typeof obs?.nativeIdentity === "string" && obs.nativeIdentity.trim()
                      ? obs.nativeIdentity.trim()
                      : null
                  ))
                  : Promise.resolve(ADAPTER.getAccountNativeIdentity()).then((val) => (
                    typeof val === "string" && val.trim() ? val.trim() : null
                  ));
                liveIdentity = await Promise.race([
                  readPromise.catch(() => null),
                  new Promise((resolve) => {
                    timer = setTimeout(() => resolve(null), 1500);
                    timer?.unref?.();
                  }),
                ]);
              } finally {
                if (timer !== null) clearTimeout(timer);
              }
              if (!liveIdentity) {
                if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(null);
                const fail = { ok: false, kind: "unavailable", reason: "wake_account_unavailable" };
                this.noteFailure(fail);
                return fail;
              }
              if (wakeBaselineAccount && liveIdentity !== wakeBaselineAccount) {
                if (typeof resetRegistrationOnAccountSwitch === "function") resetRegistrationOnAccountSwitch(liveIdentity);
                const fail = { ok: false, kind: "mismatch", reason: "wake_account_mismatch" };
                this.noteFailure(fail);
                return fail;
              }
              return { ok: true, nativeIdentity: liveIdentity };
            },
          } : null;
          if (wakeGuard) {
            const preWakeIdentity = await wakeGuard.verify();
            if (!preWakeIdentity.ok) {
              sendResponse({
                ok: false,
                attempted: false,
                identityInvalidated: true,
                error: preWakeIdentity.reason || "wake_account_mismatch",
              });
              return;
            }
          }
          await ensureConversationHealth();
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          const result = await performWake({
            ...(msg.data || {}),
            ...(wakeGuard ? { actuationGuard: wakeGuard } : {}),
            _siteEpoch: siteEpoch,
          });
          if (!isCurrent()) {
            sendResponse({ ok: false, error: "experimental-site-disabled" });
            return;
          }
          if (result.ok && CONVERSATION_HEALTH) {
            markConversationState(CONVERSATION_HEALTH.markReplyWaiting(conversationHealth));
          }
          // Submission success is the response contract. Reply-start monitoring is
          // health evidence and must not hold a manual button for up to 30 seconds.
          sendResponse(result);
          void (async () => {
            const confirm = result.ok ? await confirmReplyStarted() : { monitored: false };
            if (confirm?.replyStarted && CONVERSATION_HEALTH && conversationHealth) {
              markConversationState(CONVERSATION_HEALTH.markReplyStarted(conversationHealth));
            }
            void sendBg({ type: "h2w_wake_ack", convKey: ADAPTER.getConversationKey(), result, confirm });
          })().catch(() => {});
        })().catch((error) => {
          sendResponse({
            ok: false,
            error: "wake-handler-failed",
            delivery_unknown: true,
            detail: String(error?.message || error || "unknown"),
          });
        });
        return true;
      }
      // Generic Web Page Assist owns this message. Do not consume the
      // asynchronous response before its independent listener handles it.
      if (msg?.type === "h2w_page_assist") return false;
      sendResponse({});
    });
  } catch (e) { console.warn("[h2w] failed to register onMessage:", e.message); }

  // ---- Registration: report version and conversation identity ----
  // ChatGPT (and the other supported sites) use client-side navigation. Content
  // scripts survive those route changes, so startup registration alone can leave
  // background state attached to the previous conversation. Poll the canonical
  // conversation key instead of monkey-patching history.pushState: content scripts
  // run in an isolated world and cannot reliably intercept the page's History API.
  const continuityBackfillInFlight = new Set();

  async function backfillCurrentChatGptContinuity(convKey, reason = "register") {
    if (ADAPTER.name !== "chatgpt") return null;
    const conversationId = chatGptConversationId();
    if (!conversationId || !convKey || continuityBackfillInFlight.has(convKey)) return null;
    continuityBackfillInFlight.add(convKey);

    // Project-home -> /c/<id> materialization happens after the trusted Enter
    // event. At Project home there is no concrete conversation health record, so
    // the first accepted user message can otherwise become the new DOM baseline.
    // Prefer ChatGPT's server mapping when it is readable, but never depend on the
    // private backend: some logged-in surfaces return conversation_inaccessible
    // while the same conversation is already rendered with stable message ids.
    const hasRegisteredAccountTracking = typeof registeredAccountNativeIdentity !== "undefined";
    const baselineAccount = hasRegisteredAccountTracking ? registeredAccountNativeIdentity : null;
    const baselineSessionRef = typeof registeredBrowserSessionRef !== "undefined"
      ? registeredBrowserSessionRef
      : null;
    const baselineGeneration = typeof registeredBrowserGeneration !== "undefined"
      ? registeredBrowserGeneration
      : null;
    const requireSessionRef = Boolean(baselineSessionRef && Number.isSafeInteger(baselineGeneration));

    const verifyBackfillAccount = async () => {
      if (chatGptConversationId() !== conversationId) return false;
      if (hasRegisteredAccountTracking
          && (!baselineAccount || registeredAccountNativeIdentity !== baselineAccount)) {
        return false;
      }
      const check = await verifyBrowserSettlementAccount({
        sessionRef: baselineSessionRef,
        registrationGeneration: baselineGeneration,
        convKey,
        requireSessionRef,
      });
      if (!check.ok) return false;
      if (chatGptConversationId() !== conversationId) return false;
      if (hasRegisteredAccountTracking && registeredAccountNativeIdentity !== baselineAccount) {
        return false;
      }
      return true;
    };

    let server = null;
    try {
      if (!await verifyBackfillAccount()) return null;
      server = await fetchChatGptConversationSnapshot();
      if (!await verifyBackfillAccount()) return null;
      for (const delayMs of [0, 250, 750, 2000, 5000]) {
        if (delayMs > 0) await wait(delayMs);
        if (!await verifyBackfillAccount()) return null;

        const domUser = latestDomMessageSnapshot("user");
        const domAssistant = latestDomMessageSnapshot("assistant");
        const userText = normText(server?.ok && server.userText ? server.userText : domUser.text);
        if (!userText) continue;

        const assistantRunning = isTurnInProgress();
        const assistantFinished = server?.ok && server.finished === true
          ? true
          : (!assistantRunning && Boolean(domAssistant.text));
        if (assistantFinished && server?.ok && server.finished === true) {
          // A closed/reopened physical tab re-derives the same provider server
          // snapshot, so the durable result still reaches the runtime.
          await reportBrowserResultSettlement(server).catch(() => false);
          if (!await verifyBackfillAccount()) return null;
        }
        const submitAt = Number(
          (server?.ok ? server.userCreatedAt : null)
          || domUser.messageAt
          || Date.now(),
        );
        if (CONVERSATION_HEALTH && conversationHealth && !assistantFinished) {
          const currentSubmitAt = Number(conversationHealth.last_user_submit_at || 0);
          if (currentSubmitAt < submitAt) {
            markConversationState(CONVERSATION_HEALTH.markReplyWaiting(conversationHealth, submitAt));
          }
        }

        const result = await sendBg({
          type: "h2w_continuity_backfill",
          convKey,
          conversation_id: conversationId,
          ...(baselineSessionRef ? { session_ref: baselineSessionRef } : {}),
          userMessageId: (server?.ok ? server.userMessageId : null) || domUser.messageId || null,
          userText,
          userCreatedAt: (server?.ok ? server.userCreatedAt : null) || domUser.messageAt || submitAt,
          messageId: assistantFinished
            ? ((server?.ok && server.finished === true ? server.messageId : null) || domAssistant.messageId || null)
            : null,
          assistantText: assistantFinished
            ? normText((server?.ok && server.finished === true ? server.text : "") || domAssistant.text)
            : "",
          assistantUpdatedAt: assistantFinished
            ? ((server?.ok && server.finished === true
              ? (server.updatedAt || server.createdAt)
              : domAssistant.messageAt) || Date.now())
            : null,
        });
        if (result?.ok) {
          const source = server?.ok ? "server" : "dom";
          console.log(`[h2w] continuity backfill durable (${reason}/${source}): ${convKey}`);
          return result;
        }
      }
      return null;
    } finally {
      continuityBackfillInFlight.delete(convKey);
    }
  }

  async function browserAccountNativeIdentity() {
    try {
      const value = await ADAPTER.getAccountNativeIdentity();
      return typeof value === "string" && value.trim() ? value.trim() : null;
    } catch (_) {
      return null;
    }
  }

  async function chatGptProjectCatalog(accountNativeIdentity) {
    if (ADAPTER.name !== "chatgpt" || !accountNativeIdentity) return [];
    const now = Date.now();
    if (chatGptProjectCatalogCache.accountNativeIdentity === accountNativeIdentity
        && now - chatGptProjectCatalogCache.fetchedAt < 5 * 60 * 1000) {
      return chatGptProjectCatalogCache.projects;
    }
    const accessToken = await readChatGptAccessToken();
    if (!accessToken) return [];
    const projects = [];
    const seen = new Set();
    let cursor = null;
    let fetchFailed = false;
    for (let page = 0; page < 5; page += 1) {
      const query = new URLSearchParams({
        owned_only: "true",
        conversations_per_gizmo: "5",
        limit: "20",
      });
      if (cursor != null && String(cursor)) query.set("cursor", String(cursor));
      let response;
      try {
        response = await fetch(`/backend-api/gizmos/snorlax/sidebar?${query}`, {
          credentials: "include",
          cache: "no-store",
          redirect: "error",
          headers: { accept: "application/json", authorization: `Bearer ${accessToken}` },
          // A hung sidebar response must not stall conversation registration
          // forever (registry_handshake_delay): give up after 3 seconds.
          signal: AbortSignal.timeout(3000),
        });
      } catch (_) {
        fetchFailed = true;
        break;
      }
      if (!response.ok) { fetchFailed = true; break; }
      let body;
      try { body = await response.json(); } catch (_) { fetchFailed = true; break; }
      for (const item of Array.isArray(body?.items) ? body.items : []) {
        const project = item?.gizmo?.gizmo;
        const id = typeof project?.id === "string" ? project.id.trim() : "";
        const name = typeof project?.display?.name === "string" ? project.display.name.trim() : "";
        if (!/^g-p-[A-Za-z0-9_-]+$/.test(id) || !name || seen.has(id) || project?.is_archived === true) continue;
        seen.add(id);
        projects.push({ id, name });
      }
      cursor = body?.cursor ?? null;
      if (cursor == null || String(cursor) === "") break;
    }
    // Only a completed catalog read may refresh the cache: an aborted or
    // errored sidebar fetch must not poison the catalog with [] for the
    // next 5 minutes (a slow-but-valid response would otherwise drop the
    // conversation's Project until a route change or app-identity trigger).
    if (!fetchFailed) {
      chatGptProjectCatalogCache = { accountNativeIdentity, fetchedAt: now, projects };
    }
    return projects;
  }

  // #740: the current conversation's Project is only ever taken from an exact
  // project id: the page route (/g/g-p-<id>[-slug]/c/<conv>) or the sidebar
  // anchor's own href for this conversation. The sidebar label (aria-label)
  // is never substring-matched against project names: a Project named e.g.
  // "herdr-mcp" would otherwise claim any account-level /c/<id> chat whose
  // title or label happens to contain that text, and the same conversation
  // would be observed under two parents in one generation.
  function currentChatGptProjectFromCatalog(projects) {
    const projectSegmentFromPath = (pathname) => {
      const match = String(pathname || "").match(/^\/g\/(g-p-[^/]+)(?:\/|$)/i);
      return match ? match[1] : null;
    };
    const projectForSegment = (segment) => {
      if (!segment) return null;
      return (projects || []).find((project) => {
        const id = typeof project?.id === "string" ? project.id : "";
        return /^g-p-[A-Za-z0-9_-]+$/.test(id)
          && (segment === id || segment.startsWith(`${id}-`));
      }) || null;
    };
    let routeSegment = null;
    try { routeSegment = projectSegmentFromPath(new URL(location.href).pathname); } catch (_) {}
    if (routeSegment) return projectForSegment(routeSegment);
    const anchor = chatGptCurrentConversationAnchor();
    if (!anchor) return null;
    let anchorSegment = null;
    try {
      anchorSegment = projectSegmentFromPath(new URL(anchor.getAttribute?.("href") || anchor.href, location.href).pathname);
    } catch (_) {}
    return projectForSegment(anchorSegment);
  }

  function currentHerdrRequiredApps() {
    if (!registeredHerdrAppKeyword) return [];
    return [normalizeHerdrMentionAlias(registeredHerdrAppKeyword).toLowerCase()];
  }

  async function currentAdapterProjectIdentity(convKey) {
    return ADAPTER.resolveProjectIdentity(convKey);
  }

  const registrationInFlight = new Map();
  const registrationInstanceId = (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function")
    ? crypto.randomUUID()
    : `inst-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
  let registrationDocumentGeneration = 1;
  let registeredAccountNativeIdentity = null;
  let registeredAttempt = 0;
  let lastCommittedConvKey = null;
  let lastPublishedAccountNativeIdentity = null;
  let lastPublishedAttempt = 0;
  let bfcacheLifecycleListenersInstalled = false;

  function invalidateLocalRegistration({ clearConvKey = true } = {}) {
    if (clearConvKey) registeredConvKey = null;
    registeredBrowserSessionRef = null;
    registeredBrowserAccountRef = null;
    registeredBrowserGeneration = null;
    registeredHerdrAppKeyword = null;
    registeredConversationBound = false;
    registeredAccountNativeIdentity = null;
    registeredAttempt = 0;
  }
  // Privacy-preserving registration diagnostics: finite states only, never IDs.
  let lastBrowserRegistrationStatus = "not_observed";
  let lastBrowserIdentityRelation = "not_observed";
  let lastBrowserContactProof = "not_observed";
  let lastBrowserBearerRelation = "not_observed";
  // #847: redacted identity payload shape (presence/equality codes only, never an
  // id or email). A refused registration carries it so the next provider-side
  // UAT can name the exact /me vs session shape instead of guessing from enums
  // that three different payload bodies can produce.
  let lastBrowserIdentityShape = null;
  const BROWSER_IDENTITY_SHAPE_CODES = Object.freeze({
    me_user_id: ["me_user_id_present", "me_user_id_absent"],
    session_user_id: ["session_user_id_present", "session_user_id_absent"],
    session_top_id: [
      "session_top_id_absent", "session_top_id_equals_account",
      "session_top_id_differs_from_account",
    ],
    id_comparison: [
      "user_ids_match", "user_ids_differ", "single_user_id_present", "no_user_id_present",
    ],
    me_account_id: ["me_account_id_present", "me_account_id_absent"],
  });

  function browserIdentityShape(observed) {
    if (!observed || typeof observed !== "object" || Array.isArray(observed)) return null;
    const shape = {};
    for (const [key, allowed] of Object.entries(BROWSER_IDENTITY_SHAPE_CODES)) {
      const value = observed[key];
      if (typeof value === "string" && allowed.includes(value)) shape[key] = value;
    }
    return Object.keys(shape).length ? shape : null;
  }

  // Authenticated account observation for registration. The adapter may expose
  // a bounded observation (identity + display email + fixed conflict codes);
  // otherwise only the native identity is read. Nothing else crosses this
  // boundary - never a raw payload, token, or provider identifier. The display
  // email is the display-only platform-account label the background accepts
  // (never an identity source).
  async function browserAccountObservation() {
    try {
      if (typeof ADAPTER.getAccountObservation === "function") {
        const observed = await ADAPTER.getAccountObservation();
        const nativeIdentity = typeof observed?.nativeIdentity === "string" && observed.nativeIdentity.trim()
          ? observed.nativeIdentity.trim()
          : null;
        const email = typeof observed?.email === "string" ? observed.email.trim().toLowerCase() : "";
        return {
          nativeIdentity,
          email: /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,24}$/.test(email) ? email : null,
          idShape: browserIdentityShape(observed?.idShape),
          reason: [
            "native_id_conflict_matching_email",
            "native_id_conflict_different_email",
            "native_id_conflict_unverified_email",
            "native_id_unconfirmed_namespace",
            "email_conflict",
          ].includes(observed?.reason) ? observed.reason : null,
          idRelation: [
            "me_matches_session_account_id",
            "me_differs_session_user_and_account_id",
            "me_differs_session_user_without_account_id",
            "unclassified",
          ].includes(observed?.idRelation) ? observed.idRelation : null,
          emailProof: [
            "emails_match", "emails_differ", "session_email_missing",
            "me_email_missing", "both_emails_missing",
          ].includes(observed?.emailProof) ? observed.emailProof : null,
          bearerRelation: [
            "bearer_token_unavailable", "bearer_not_authorized",
            "bearer_rate_limited", "bearer_response_unavailable",
            "bearer_identity_missing", "bearer_matches_session_user",
            "bearer_matches_session_account", "bearer_matches_cookie_me",
            "bearer_differs_from_session", "bearer_network_unavailable",
          ].includes(observed?.bearerRelation) ? observed.bearerRelation : null,
        };
      }
    } catch (_) {}
    return { nativeIdentity: await browserAccountNativeIdentity(), email: null };
  }

  // A refused registration must not leave the background's tab scope / session
  // target association in place: the tab is no longer proven to be the account
  // or project the association was created for. The scope is keyed by the sender
  // tab, so the content script asks the background to drop it explicitly (the
  // same clear h2w_register performs when no authenticated identity is present).
  // Fire-and-forget: a refused registration never blocks on this.
  function clearBrowserRegistrationScope(attempt = browserRegistrationAttempt, { staleOnly = false } = {}) {
    if (typeof attempt === "number" && attempt >= lastPublishedAttempt) {
      lastPublishedAccountNativeIdentity = null;
      lastPublishedAttempt = 0;
    }
    void sendBg({
      type: "h2w_clear_scope",
      registrationInstanceId,
      documentGeneration: registrationDocumentGeneration,
      registrationAttempt: attempt,
      ...(staleOnly ? { staleOnly: true } : {}),
    });
  }

  function resetRegistrationOnAccountSwitch(accountNativeIdentity, registrationAttempt = browserRegistrationAttempt) {
    if (typeof registrationAttempt === "number" && registrationAttempt < browserRegistrationAttempt) {
      return;
    }
    const priorAccount = registeredAccountNativeIdentity || lastPublishedAccountNativeIdentity;
    const priorAttempt = registeredAttempt || lastPublishedAttempt;
    const accountChanged = Boolean(
      priorAccount && accountNativeIdentity !== priorAccount,
    );
    const identityLost = Boolean(
      !accountNativeIdentity && (registeredBrowserSessionRef || registeredBrowserGeneration || priorAccount),
    );
    if (!accountChanged && !identityLost) return;
    invalidateLocalRegistration({ clearConvKey: true });
    lastPublishedAccountNativeIdentity = null;
    lastPublishedAttempt = 0;
    if (!(ADAPTER.name === "chatgpt" && !accountNativeIdentity)) {
      // Immediately revoke the prior account's cached scope without waiting
      // for the pre-publish fence; stamp the prior attempt so a newer
      // in-flight registration on the same tab cannot be cleared out of order.
      clearBrowserRegistrationScope(
        priorAttempt || (typeof registrationAttempt === "number" ? Math.max(0, registrationAttempt - 1) : 0),
      );
    }
  }

  async function runConversationRegistration(reason, convKey, registrationAttempt, siteEpoch = null) {
    // A provider with the richer account-observation hook records a display-only
    // platform-account label beside the native identity. Providers without it
    // keep the original single-hop identity read.
    const accountObservation = typeof ADAPTER.getAccountObservation === "function"
      ? await browserAccountObservation()
      : { nativeIdentity: await browserAccountNativeIdentity(), email: null };
    const accountNativeIdentity = accountObservation.nativeIdentity;
    const conflictStatuses = {
      native_id_conflict_matching_email: "id_conflict_matching_email",
      native_id_conflict_different_email: "id_conflict_different_email",
      native_id_conflict_unverified_email: "id_conflict_unverified_email",
      native_id_unconfirmed_namespace: "id_namespace_unconfirmed",
      email_conflict: "email_conflict",
    };
    // A throttled bearer verification means the identity is unknown, not
    // conflicting: report the bounded rate-limit state instead.
    const throttledStatus = accountObservation?.bearerRelation === "bearer_rate_limited"
      ? "identity_rate_limited" : null;
    lastBrowserRegistrationStatus = accountNativeIdentity ? "identity_observed"
      : conflictStatuses[accountObservation?.reason] || throttledStatus || "identity_unavailable";
    lastBrowserIdentityRelation = accountObservation?.idRelation || "not_observed";
    lastBrowserContactProof = accountObservation?.emailProof || "not_observed";
    lastBrowserBearerRelation = accountObservation?.bearerRelation || "not_observed";
    lastBrowserIdentityShape = accountObservation?.idShape || lastBrowserIdentityShape;
    if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) return null;
    resetRegistrationOnAccountSwitch(accountNativeIdentity, registrationAttempt);
    // Never attempt to associate a ChatGPT route when no authenticated
    // identity is available. A fresh tab can have conflicting login endpoints
    // during an account switch; report only a bounded diagnostic state.
    if ((ADAPTER.name === "chatgpt" || ADAPTER?.policy?.requireHydratedConversationForRegistration === true)
        && !accountNativeIdentity) {
      if (registrationAttempt < browserRegistrationAttempt || ADAPTER.getConversationKey() !== convKey) {
        return null;
      }
      invalidateLocalRegistration({ clearConvKey: true });
      clearBrowserRegistrationScope(registrationAttempt);
      return null;
    }
    let chatGptProjectRoute = false;
    if (ADAPTER.name === "chatgpt") {
      try {
        const route = new URL(convKey, location.origin);
        chatGptProjectRoute = /^\/g\/g-p-[^/]+(?:\/c\/[^/]+)?$/i.test(route.pathname);
      } catch (_) {}
    }
    const browserProjects = chatGptProjectRoute ? [] : await chatGptProjectCatalog(accountNativeIdentity);
    if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) return null;
    const adapterProject = await currentAdapterProjectIdentity(convKey);
    if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) return null;
    const browserCurrentProject = chatGptProjectRoute
      ? null
      : (ADAPTER.name === "chatgpt"
        ? currentChatGptProjectFromCatalog(browserProjects)
        : adapterProject);
    if (registrationAttempt !== browserRegistrationAttempt || ADAPTER.getConversationKey() !== convKey) {
      if (registeredConvKey === convKey && ADAPTER.getConversationKey() !== convKey) {
        invalidateLocalRegistration({ clearConvKey: false });
      }
      return null;
    }
    let browserSessionReservationRef = null;
    try {
      const stored = sessionStorage.getItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY);
      browserSessionReservationRef = /^bsr_[0-9a-f]{64}$/.test(String(stored || "")) ? stored : null;
      // A tab that already materialized a session and then moved (SPA) to a
      // different conversation must not carry that create reservation onto the
      // new conversation (live: G1's tab on E1 never rebound to E1).
      if (browserSessionReservationRef && (registeredBrowserSessionRef || lastCommittedConvKey)
          && lastCommittedConvKey !== null && lastCommittedConvKey !== convKey) {
        sessionStorage.removeItem(BROWSER_SESSION_RESERVATION_STORAGE_KEY);
        browserSessionReservationRef = null;
      }
    } catch (_) {}
    // A previous account's tab can retain its old DOM after account switching.
    // Verify this exact conversation is readable in the current signed-in
    // provider session before publishing any account/session association.
    if (ADAPTER.name === "chatgpt" && chatGptConversationId()) {
      const isProofAttemptStale = () => (
        (typeof registrationAttempt === "number"
          && typeof browserRegistrationAttempt === "number"
          && (registrationAttempt < browserRegistrationAttempt || registrationAttempt > browserRegistrationAttempt))
        || (typeof ADAPTER.getConversationKey === "function" && ADAPTER.getConversationKey() !== convKey)
      );
      const proof = await fetchChatGptConversationSnapshot().catch(() => ({ ok: false }));
      if (isProofAttemptStale()) return null;
      // #623: an archived conversation exposes no user turn any more, so a
      // `userMessageId`-only proof rejects it and the session can never be
      // registered again. Accept a provider readback that proves the same
      // conversation is archived as an equally valid ownership proof.
      let proofArchived = false;
      if (!proof?.ok || typeof proof.userMessageId !== "string" || !proof.userMessageId.trim()) {
        const archivedProof = await fetchChatGptConversation({
          conversationId: chatGptConversationId(),
          timeoutMs: 4000,
        }).catch(() => ({ ok: false }));
        if (isProofAttemptStale()) return null;
        proofArchived = archivedProof?.ok === true && archivedProof?.body?.is_archived === true;
      }
      if ((!proof?.ok || typeof proof.userMessageId !== "string" || !proof.userMessageId.trim())
          && !proofArchived) {
        if (isProofAttemptStale()) return null;
        lastBrowserRegistrationStatus = "provider_readback_unavailable";
        if (registeredConvKey === convKey) {
          registeredConvKey = null;
          registeredBrowserSessionRef = null;
          registeredBrowserAccountRef = null;
          registeredBrowserGeneration = null;
          registeredHerdrAppKeyword = null;
          registeredConversationBound = false;
          if (typeof registeredAccountNativeIdentity !== "undefined") registeredAccountNativeIdentity = null;
        }
        if (typeof registrationAttempt === "number") clearBrowserRegistrationScope(registrationAttempt);
        else clearBrowserRegistrationScope();
        return null;
      }
    }
    const browserAppKeywords = ADAPTER.name === "chatgpt"
      && typeof ADAPTER.getLatestUserAppKeywords === "function"
      ? ADAPTER.getLatestUserAppKeywords(latestTurnForRole("user"))
      : [];
    // Async project discovery can outlive an account or project switch, so the
    // registration is fenced against the current page immediately before it is
    // published. A superseded attempt or route stays a silent no-op; a changed
    // account or project is a refusal that also drops the background's stale
    // tab scope (see clearBrowserRegistrationScope).
    const currentAccount = await browserAccountObservation();
    if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) return null;
    // ChatGPT's adapter has no DOM project identity method, so its current
    // project is re-derived from the live conversation anchor against the same
    // catalog the association was resolved with. A Project route carries its
    // project in the URL, which the route fence below already proves.
    const currentProject = typeof ADAPTER.getProjectIdentity === "function"
      ? ADAPTER.getProjectIdentity()
      : (ADAPTER.name === "chatgpt" && !chatGptProjectRoute
        ? currentChatGptProjectFromCatalog(browserProjects)
        : browserCurrentProject);
    if (registrationAttempt !== browserRegistrationAttempt
        || ADAPTER.getConversationKey() !== convKey) {
      if (registeredConvKey === convKey && ADAPTER.getConversationKey() !== convKey) {
        invalidateLocalRegistration({ clearConvKey: false });
      }
      return null;
    }
    if (currentAccount.nativeIdentity !== accountNativeIdentity) {
      lastBrowserRegistrationStatus = "account_changed";
      invalidateLocalRegistration({ clearConvKey: true });
      clearBrowserRegistrationScope(registrationAttempt);
      return null;
    }
    if ((currentProject?.id || null) !== (browserCurrentProject?.id || null)) {
      lastBrowserRegistrationStatus = "project_changed";
      invalidateLocalRegistration({ clearConvKey: true });
      clearBrowserRegistrationScope(registrationAttempt);
      return null;
    }
    if (ADAPTER?.policy?.requireHydratedConversationForRegistration === true
        && typeof ADAPTER.isConversationReadyForRegistration === "function"
        && !ADAPTER.isConversationReadyForRegistration()) {
      lastBrowserRegistrationStatus = "provider_readback_unavailable";
      if (registeredConvKey === convKey) {
        invalidateLocalRegistration({ clearConvKey: true });
      }
      if (typeof registrationAttempt === "number") clearBrowserRegistrationScope(registrationAttempt);
      else clearBrowserRegistrationScope();
      return null;
    }
    const response = await sendBg({
      type: "h2w_register",
      convKey,
      url: location.href,
      site: ADAPTER.name,
      accountNativeIdentity,
      accountDisplayEmail: accountObservation.email,
      browserProjects,
      browserAppKeywords,
      browserCurrentProjectId: browserCurrentProject?.id || null,
      browserCurrentProjectName: browserCurrentProject?.name || null,
      browserSessionReservationRef,
      registrationInstanceId,
      documentGeneration: registrationDocumentGeneration,
      registrationAttempt,
    });
    if ((typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch))
        || registrationAttempt !== browserRegistrationAttempt || ADAPTER.getConversationKey() !== convKey
        || response?.stale === true
        || response?.ok === false) {
      if (registeredConvKey === convKey && ADAPTER.getConversationKey() !== convKey) {
        invalidateLocalRegistration({ clearConvKey: true });
      }
      return null;
    }
    lastBrowserRegistrationStatus = response === null ? "background_unavailable"
      : Number.isSafeInteger(response?.browser_generation) && response.browser_generation > 0
        && typeof response?.browser_account_ref === "string" && response.browser_account_ref
        ? "registry_observed" : "registry_unobserved";
    if (response !== null) {
      const changed = lastCommittedConvKey !== null && lastCommittedConvKey !== convKey;
      registeredConvKey = convKey;
      lastCommittedConvKey = convKey;
      registeredAccountNativeIdentity = accountNativeIdentity || null;
      registeredAttempt = registrationAttempt;
      lastPublishedAccountNativeIdentity = accountNativeIdentity || null;
      lastPublishedAttempt = registrationAttempt;
      registeredBrowserSessionRef = typeof response?.browser_session_ref === "string"
        && response.browser_session_ref
        ? response.browser_session_ref
        : null;
      registeredBrowserAccountRef = typeof response?.browser_account_ref === "string"
        && response.browser_account_ref
        ? response.browser_account_ref
        : null;
      registeredBrowserGeneration = Number.isSafeInteger(response?.browser_generation)
        && response.browser_generation > 0
        ? response.browser_generation
        : null;
      registeredHerdrAppKeyword = typeof response?.herdr_app_keyword === "string"
        && response.herdr_app_keyword.trim()
        ? response.herdr_app_keyword.trim().toLowerCase()
        : null;
      registeredConversationBound = response?.bound === true;
      restoreBrowserResultAssignment(response?.browser_pending_dispatch);
      if (changed) {
        // A route change (SPA navigation away and back, or a reopened tab) starts
        // a fresh result probe: an earlier backoff or rejection count from the
        // other route must not keep a still-pending dispatch from settling.
        browserResultProbeState = null;
        void observeBrowserResultSettlement().catch(() => {});
      }
      if (browserSessionReservationRef && registeredBrowserSessionRef) {
        if (response?.browser_pending_dispatch
            || /^bd_[0-9a-f]{64}$/.test(String(acceptedDispatchAssignments.get(registeredBrowserSessionRef)?.dispatchId || ""))) {
          clearBrowserPendingDispatchRefresh(true);
        } else {
          armBrowserPendingDispatchRefresh(browserSessionReservationRef);
        }
      }
      const concreteChat = ADAPTER.name !== "chatgpt" || Boolean(chatGptConversationId());
      if (concreteChat) {
        await ensureConversationHealth(convKey);
        if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) return null;
        if (ADAPTER.name === "chatgpt") {
          void refreshQueuedInsertStatus();
          if (response?.bound === true) void backfillCurrentChatGptContinuity(convKey, reason);
        }
        if (CONTEXT_PRESSURE) {
          contextPressureRecord = await loadContextPressure(convKey);
          if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) return null;
          void updateContextPressure().then((pressure) => {
            if (pressure && ADAPTER.name === "chatgpt") paintPageHud({ continuity: pressure });
          });
        }
      } else {
        conversationHealth = null;
        contextPressureRecord = null;
        if (ADAPTER.name === "chatgpt") {
          queuedInsertCount = 0;
          removeQueuedInsertButton();
        }
      }
      if (changed) {
        console.log(`[h2w] conversation route changed (${reason}): ${convKey}`);
        if (usesOperationalHud()) void refreshPageHud();
      }
    }
    return response;
  }

  async function registerCurrentConversation(reason = "startup", options = null) {
    if (!runtimeAlive()) return null;
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) return null;
    const siteEpoch = typeof currentExperimentalSiteEpoch === "function"
      ? currentExperimentalSiteEpoch()
      : null;
    const convKey = ADAPTER.getConversationKey();
    if (!convKey) return null;
    if (registeredConvKey !== null && registeredConvKey !== convKey) {
      // Never let a route change advertise the previous conversation's stable
      // Browser Registry target while the new route is still registering, and
      // clear registeredConvKey so a rapid B->A->B bounce re-registers B.
      invalidateLocalRegistration({ clearConvKey: true });
    }
    // One registration in flight per conversation key: later callers for the
    // same conversation share it instead of cancelling it, so repeated
    // h2w_get_convkey handshake probes and the 1s route poll cannot starve
    // the h2w_register send (registry_handshake_delay).
    const inFlight = registrationInFlight.get(convKey);
    if (inFlight && inFlight.attempt === browserRegistrationAttempt) {
      if (options?.refreshObservation === true) {
        if (!inFlight.refreshQueued) {
          // A refreshObservation request chains one fresh run after the
          // current one; it never cancels the in-flight registration. The
          // chained run belongs to the conversation that requested it: if
          // the route moved on while the current run was in flight, skip
          // the refresh instead of registering a redundant new key.
          inFlight.refreshQueued = true;
          const chainedRefresh = () => (
            ADAPTER.getConversationKey() === convKey && inFlight.attempt === browserRegistrationAttempt
              ? registerCurrentConversation(reason)
              : null
          );
          inFlight.refreshChain = inFlight.promise.then(chainedRefresh, chainedRefresh);
        }
        return inFlight.refreshChain;
      }
      return inFlight.promise;
    }
    // A registration for a different conversation key still supersedes older
    // in-flight ones: newest attempt wins across route changes, and the
    // route-drift fences in runConversationRegistration stay authoritative.
    const registrationAttempt = ++browserRegistrationAttempt;
    const entry = { attempt: registrationAttempt, promise: null, refreshQueued: false, refreshChain: null };
    entry.promise = runConversationRegistration(reason, convKey, registrationAttempt, siteEpoch);
    registrationInFlight.set(convKey, entry);
    entry.promise.then(
      () => { if (registrationInFlight.get(convKey) === entry) registrationInFlight.delete(convKey); },
      () => { if (registrationInFlight.get(convKey) === entry) registrationInFlight.delete(convKey); },
    );
    return entry.promise;
  }

  function installBfcacheLifecycleListeners() {
    if (bfcacheLifecycleListenersInstalled) return;
    try {
      window.addEventListener("pageshow", (event) => {
        if (!event?.persisted) return;
        if (typeof registrationDocumentGeneration === "number") registrationDocumentGeneration += 1;
        if (typeof invalidateLocalRegistration === "function") invalidateLocalRegistration({ clearConvKey: true });
        try {
          if (typeof chrome !== "undefined" && chrome?.runtime?.sendMessage) {
            chrome.runtime.sendMessage({
              type: "h2w_hello",
              version: typeof H2W_CONTENT_VERSION === "string" ? H2W_CONTENT_VERSION : "",
              registrationInstanceId: typeof registrationInstanceId === "string" ? registrationInstanceId : undefined,
              documentGeneration: typeof registrationDocumentGeneration === "number" ? registrationDocumentGeneration : undefined,
              restoredFromBfcache: true,
            });
          }
        } catch (_) {}
        void registerCurrentConversation("pageshow-bfcache");
      });
      window.addEventListener("pagehide", () => {
        if (typeof browserRegistrationAttempt === "number") browserRegistrationAttempt += 1;
        if (typeof invalidateLocalRegistration === "function") invalidateLocalRegistration({ clearConvKey: true });
        if (typeof clearBrowserRegistrationScope === "function") clearBrowserRegistrationScope(browserRegistrationAttempt);
      });
      bfcacheLifecycleListenersInstalled = true;
    } catch (_) {}
  }

  function startConversationRouteWatch() {
    let hiddenRouteRegistrationInFlight = false;
    let visibleRouteRegistrationKey = null;
    // One second is fast enough for UI binding while keeping route detection
    // negligible compared with the existing 5s HUD reconciliation interval.
    // Suspends while the tab is hidden and idle (#1039).
    mountHiddenIdleInterval(() => {
      if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) return;
      void observeBrowserResultSettlement().catch(() => {});
      maybeRefreshBrowserPendingDispatchAssignment();
      if (document.hidden) {
        // A session.create worker is a background tab whose URL moves from the
        // new-chat route to /c/<id> after submit. Re-register on that route
        // change even while hidden, or the result observer stays bound to the
        // stale key and the dispatch never settles. One registration at a time.
        const hiddenKey = ADAPTER.getConversationKey();
        if (hiddenKey && hiddenKey !== registeredConvKey && !hiddenRouteRegistrationInFlight) {
          hiddenRouteRegistrationInFlight = true;
          void registerCurrentConversation("poll-hidden")
            .catch(() => {})
            .finally(() => { hiddenRouteRegistrationInFlight = false; });
        }
        return;
      }
      const convKey = ADAPTER.getConversationKey();
      const observedApps = ADAPTER.name === "chatgpt"
        && registeredConversationBound
        && !registeredHerdrAppKeyword
        && typeof ADAPTER.getLatestUserAppKeywords === "function"
        ? ADAPTER.getLatestUserAppKeywords(latestTurnForRole("user"))
        : [];
      const shouldLearnAppIdentity = convKey === registeredConvKey && observedApps.length === 1;
      if (convKey && (convKey !== registeredConvKey || shouldLearnAppIdentity)) {
        // One registration at a time per conversation key: the visible poll
        // must not stack attempts (and cancel the in-flight one) while the
        // pre-h2w_register work is still running. A different conversation
        // key may still register immediately (route-change supersede).
        if (visibleRouteRegistrationKey !== convKey) {
          visibleRouteRegistrationKey = convKey;
          void registerCurrentConversation(shouldLearnAppIdentity ? "app-identity" : "poll")
            .catch(() => {})
            .finally(() => { if (visibleRouteRegistrationKey === convKey) visibleRouteRegistrationKey = null; });
        }
      }
      if (ADAPTER.name === "chatgpt") ensureQueuedInsertButton();
    }, 1000);
    try {
      window.addEventListener("popstate", () => { void registerCurrentConversation("popstate"); });
      window.addEventListener("hashchange", () => { void registerCurrentConversation("hashchange"); });
      installBfcacheLifecycleListeners();
      document.addEventListener("visibilitychange", () => {
        if (document.hidden) return;
        void registerCurrentConversation("visible");
        if (ADAPTER.name === "chatgpt") ensureQueuedInsertButton();
        if (permObs) {
          if (permScheduler) permScheduler.flush();
          else permissionTryClick();
        }
      });
    } catch (_) { /* polling remains authoritative */ }
  }

  function assistantSignature(text) {
    const value = String(text || "");
    let hash = 2166136261;
    for (let i = 0; i < value.length; i += 1) {
      hash ^= value.charCodeAt(i);
      hash = Math.imul(hash, 16777619);
    }
    return `${value.length}:${hash >>> 0}`;
  }

  function chatGptConversationId() {
    const value = String(ADAPTER.getConversationKey() || location.href || "");
    const match = value.match(/\/c\/([^/?#]+)/);
    const id = match ? decodeURIComponent(match[1]) : null;
    return id && !/^local-chatgpt:/i.test(id) ? id : null;
  }

  function chatGptCurrentConversationAnchor(conversationId = chatGptConversationId()) {
    if (!conversationId || ADAPTER.name !== "chatgpt") return null;
    const anchors = [...document.querySelectorAll('a[href*="/c/"]')];
    const matchesConversation = (anchor) => {
      try {
        const url = new URL(anchor.href, location.href);
        const match = url.pathname.match(/\/c\/([^/?#]+)/);
        return match && decodeURIComponent(match[1]) === conversationId;
      } catch (_) {
        return false;
      }
    };
    return anchors.find((anchor) => matchesConversation(anchor) && anchor.getAttribute("aria-label"))
      || anchors.find((anchor) => matchesConversation(anchor))
      || null;
  }

  function chatGptDomConversationTitle() {
    const anchor = chatGptCurrentConversationAnchor();
    if (!anchor) return "";
    const title = normText(anchor.innerText || anchor.textContent || "");
    if (!title || title.length > 160) return "";
    if (/^(跳至内容|skip to content|コンテンツへスキップ)$/i.test(title)) return "";
    return title;
  }

  function chatGptDomProjectTitle() {
    const anchor = chatGptCurrentConversationAnchor();
    const aria = normText(anchor?.getAttribute?.("aria-label") || "");
    const zh = aria.match(/[—–-]\s*项目\s+(.+?)\s+中的聊天\s*$/);
    if (zh?.[1]) return normText(zh[1]);
    return "";
  }

  function domMessageSnapshotFromElement(el, role) {
    if (!el || (role !== "user" && role !== "assistant")) {
      return { messageId: null, text: "", messageAt: null, turnId: null };
    }
    const authored = (el.matches?.(`[data-message-author-role="${role}"]`) ? el : null)
      || el.querySelector?.(`[data-message-author-role="${role}"]`)
      || (role === "user" && conversationTurnRole(el) === "user" ? el : null)
      || (role === "user" ? el.querySelector?.(USER_BUBBLE_SELECTOR) : null)
      || null;
    const exactMessageId = authored?.getAttribute?.("data-message-id")
      || authored?.closest?.("[data-message-id]")?.getAttribute?.("data-message-id")
      || el.getAttribute?.("data-message-id")
      || null;
    const turnContainer = el.matches?.("section[data-turn]") ? el : el.closest?.("section[data-turn]");
    const turnId = turnContainer?.getAttribute?.("data-turn-id") || el.getAttribute?.("data-turn-id") || null;
    // Live ChatGPT currently exposes assistant section[data-turn-id] values that
    // differ from the provider data-message-id nested inside the same turn. Keep
    // assistant settlement fail-closed on the exact provider message identity;
    // a user turn-id is usable only because the candidate path later requires it
    // to equal the already accepted provider user-message identity.
    const messageId = exactMessageId || (role === "user" ? turnId : null);
    const textRoot = userTurnTextRoot(authored)
      || (role === "assistant"
        ? (el.querySelector?.("[data-message-content]") || el.querySelector?.(".markdown") || null)
        : el);
    const timeRoot = authored?.closest?.("[data-message-id]") || turnContainer || el;
    const timeNode = timeRoot?.querySelector?.("time[datetime]") || null;
    const parsedTime = timeNode?.getAttribute?.("datetime") ? Date.parse(timeNode.getAttribute("datetime")) : NaN;
    return {
      messageId,
      exactMessageId: Boolean(exactMessageId),
      text: (role === "user" && typeof extractDomNodeTextWithHttpLinks === "function"
        ? extractDomNodeTextWithHttpLinks(textRoot)
        : String(textRoot?.innerText || textRoot?.textContent || "")
      ).replace(/\s+/g, " ").trim(),
      messageAt: Number.isFinite(parsedTime) ? parsedTime : null,
      turnId,
    };
  }

  function chatGptDomTurnSequence() {
    const nodes = [...document.querySelectorAll(
      '[data-message-author-role="user"], section[data-turn="user"], '
        + '[data-message-author-role="assistant"], section[data-turn="assistant"], '
        + USER_BUBBLE_SELECTOR,
    )];
    const seen = new Set();
    const turns = [];
    for (const el of nodes) {
      const role = conversationTurnRole(el) || el.getAttribute?.("data-turn") || null;
      if (role !== "user" && role !== "assistant") continue;
      const snapshot = domMessageSnapshotFromElement(el, role);
      const structuralId = snapshot.messageId || snapshot.turnId;
      if (!structuralId) continue;
      const key = `${role}:${structuralId}`;
      if (seen.has(key)) continue;
      seen.add(key);
      turns.push({ role, ...snapshot });
    }
    return turns;
  }

  function latestDomMessageSnapshot(role) {
    if (role !== "user" && role !== "assistant") {
      return { messageId: null, text: "", messageAt: null };
    }
    const turns = chatGptDomTurnSequence().filter((turn) => turn.role === role);
    const last = turns[turns.length - 1] || null;
    return last || { messageId: null, text: "", messageAt: null };
  }

  function latestDomAssistantSnapshot() {
    return {
      ...latestDomMessageSnapshot("assistant"),
      changedAt: Number(conversationHealth?.last_assistant_progress_at || conversationHealth?.last_turn_end_at || 0) || null,
    };
  }

  function serverMessageText(message) {
    const parts = message?.content?.parts;
    if (!Array.isArray(parts)) return "";
    const joined = parts.map((part) => typeof part === "string" ? part : (part?.text || "")).join("\n");
    return (typeof unwrapProseMirrorHttpLinks === "function" ? unwrapProseMirrorHttpLinks(joined) : joined)
      .replace(/\s+/g, " ")
      .trim();
  }

  function boundedHandoffTranscript(rows, maxChars = 70000) {
    const normalized = (rows || [])
      .map((row) => ({ role: String(row?.role || "").trim(), text: String(row?.text || "").trim() }))
      .filter((row) => ["user", "assistant"].includes(row.role) && row.text);
    const render = (items) => items.map((row) => `[${row.role}]\n${row.text}`).join("\n\n");
    const full = render(normalized);
    if (full.length <= maxChars) return full;

    const head = [];
    let headChars = 0;
    for (const row of normalized) {
      const next = `[${row.role}]\n${row.text}`;
      if (head.length >= 12 || headChars + next.length > 12000) break;
      head.push(row);
      headChars += next.length + 2;
    }
    const tail = [];
    let tailChars = 0;
    for (let i = normalized.length - 1; i >= head.length; i -= 1) {
      const row = normalized[i];
      const next = `[${row.role}]\n${row.text}`;
      if (tail.length >= 120 || tailChars + next.length > 54000) break;
      tail.unshift(row);
      tailChars += next.length + 2;
    }
    return `${render(head)}\n\n[... middle of conversation omitted by Herdr fallback ...]\n\n${render(tail)}`.slice(0, maxChars);
  }

  function chatGptConversationTranscript(body) {
    const mapping = body?.mapping || {};
    const rows = [];
    let nodeId = body?.current_node || null;
    for (let i = 0; nodeId && i < 240; i += 1) {
      const node = mapping?.[nodeId];
      const message = node?.message;
      const role = String(message?.author?.role || "");
      const text = serverMessageText(message);
      if ((role === "user" || role === "assistant") && text) rows.push({ role, text });
      nodeId = node?.parent || null;
    }
    rows.reverse();
    return boundedHandoffTranscript(rows);
  }

  function domConversationTranscript() {
    return boundedHandoffTranscript(observedConversationTurns());
  }

  function visibleConversationLimitSignal() {
    const candidates = [
      ...document.querySelectorAll('[role="alert"], [aria-live="assertive"], [data-testid*="error"], [data-testid*="limit"]'),
    ];
    const pattern = /maximum length for this conversation|conversation (?:has )?reached (?:its )?(?:maximum|limit)|conversation is too long|start (?:a )?new chat|continue in (?:a )?new chat|对话.{0,18}(?:达到|已达|超过).{0,18}(?:上限|最大)|(?:当前)?对话.{0,12}(?:过长|已满)|新建.{0,8}(?:聊天|对话)|会話.{0,12}(?:上限|長すぎ)/i;
    for (const el of candidates) {
      if (!el || el.offsetParent === null) continue;
      const text = normText(el.innerText || el.textContent || "");
      if (text && pattern.test(text)) return text.slice(0, 240);
    }
    return "";
  }

  function chatGptPluralConversationSnapshot(body) {
    const turn = CORE.latestTurnMessages(body);
    if (!turn) return null;
    const { messages, currentRole: currentNodeRole, assistant, user } = turn;
    const imageFileIds = CORE.imageFileIdsFromConversation(body);
    const transcript = boundedHandoffTranscript(messages.map((message) => ({
      role: String(message?.author?.role || ""),
      text: serverMessageText(message),
    })).filter((row) => (row.role === "user" || row.role === "assistant") && row.text));
    if (!assistant?.id) {
      return {
        ok: true,
        currentNodeRole,
        messageId: null,
        text: "",
        finished: null,
        userMessageId: user?.id ? String(user.id) : null,
        userText: serverMessageText(user),
        userCreatedAt: Number(user?.create_time || 0) > 0 ? Number(user.create_time) * 1000 : null,
        imageFileIds,
        transcript,
      };
    }
    const finishType = String(assistant?.metadata?.finish_details?.type || "");
    const status = String(assistant?.status || "");
    const completed = assistant?.end_turn === true
      || status === "finished_successfully"
      || ["stop", "max_tokens", "length"].includes(finishType);
    const explicitlyOpen = assistant?.end_turn === false || ["in_progress", "streaming"].includes(status);
    const finished = completed ? true : (explicitlyOpen ? false : null);
    const updateSeconds = Number(assistant?.update_time || assistant?.create_time || body?.update_time || 0);
    return {
      ok: true,
      currentNodeRole,
      messageId: String(assistant.id),
      text: serverMessageText(assistant),
      status,
      finished,
      createdAt: Number(assistant?.create_time || 0) > 0 ? Number(assistant.create_time) * 1000 : null,
      updatedAt: updateSeconds > 0 ? updateSeconds * 1000 : null,
      userMessageId: user?.id ? String(user.id) : null,
      userText: serverMessageText(user),
      userCreatedAt: Number(user?.create_time || 0) > 0 ? Number(user.create_time) * 1000 : null,
      imageFileIds,
      transcript,
    };
  }

  async function fetchChatGptConversationSnapshot(timeoutMs = 6000) {
    const conversationId = chatGptConversationId();
    if (!conversationId || ADAPTER.name !== "chatgpt") return { ok: false, reason: "not-chatgpt-conversation" };
    const conversation = await fetchChatGptConversation({ conversationId, timeoutMs });
    if (!conversation.ok) return { ok: false, reason: conversation.reason || "conversation-failed" };
    const body = conversation.body;
    const pluralSnapshot = chatGptPluralConversationSnapshot(body);
    if (pluralSnapshot) return pluralSnapshot;
    const mapping = body?.mapping || {};
    const imageFileIds = CORE.imageFileIdsFromConversation(body);
    const transcript = chatGptConversationTranscript(body);
    const currentMessage = mapping?.[body?.current_node]?.message || null;
    const currentNodeRole = String(currentMessage?.author?.role || "");
    let nodeId = body?.current_node || null;
    let assistant = null;
    let assistantNodeId = null;
    for (let i = 0; nodeId && i < 40; i += 1) {
      const node = mapping?.[nodeId];
      const message = node?.message;
      if (message?.author?.role === "assistant") {
        assistant = message;
        assistantNodeId = nodeId;
        break;
      }
      nodeId = node?.parent || null;
    }
    let user = currentNodeRole === "user" ? currentMessage : null;
    if (!user) {
      nodeId = assistantNodeId ? mapping?.[assistantNodeId]?.parent || null : null;
      for (let i = 0; nodeId && i < 40; i += 1) {
        const node = mapping?.[nodeId];
        const message = node?.message;
        if (message?.author?.role === "user") { user = message; break; }
        nodeId = node?.parent || null;
      }
    }
    if (!assistant?.id) {
      return {
        ok: true,
        currentNodeRole,
        messageId: null,
        text: "",
        finished: null,
        userMessageId: user?.id ? String(user.id) : null,
        userText: serverMessageText(user),
        userCreatedAt: Number(user?.create_time || 0) > 0 ? Number(user.create_time) * 1000 : null,
        imageFileIds,
        transcript,
      };
    }
    const finishType = String(assistant?.metadata?.finish_details?.type || "");
    const status = String(assistant?.status || "");
    const completed = assistant?.end_turn === true
      || status === "finished_successfully"
      || ["stop", "max_tokens", "length"].includes(finishType);
    const explicitlyOpen = assistant?.end_turn === false || ["in_progress", "streaming"].includes(status);
    const finished = completed ? true : (explicitlyOpen ? false : null);
    const updateSeconds = Number(assistant?.update_time || assistant?.create_time || body?.update_time || 0);
    return {
      ok: true,
      currentNodeRole,
      messageId: String(assistant.id),
      text: serverMessageText(assistant),
      status,
      finished,
      createdAt: Number(assistant?.create_time || 0) > 0 ? Number(assistant.create_time) * 1000 : null,
      updatedAt: updateSeconds > 0 ? updateSeconds * 1000 : null,
      userMessageId: user?.id ? String(user.id) : null,
      userText: serverMessageText(user),
      userCreatedAt: Number(user?.create_time || 0) > 0 ? Number(user.create_time) * 1000 : null,
      imageFileIds,
      transcript,
    };
  }

  // Shared authenticated ChatGPT conversation fetch. Gets a short access token
  // from /api/auth/session (kept strictly in page memory) and calls the plural
  // /backend-api/conversations/<id> endpoint with a Bearer header. Any
  // 401/404/timeout fails closed and returns an error payload only; the token
  // never leaves this function scope and is never logged/stored.
  // A provider 429 must stop all authenticated conversation reads, including
  // the extra /api/auth/session preflight. Keep the cooldown local to this tab.
  let chatGptReadRateLimitUntil = 0;
  let chatGptReadRateLimitCount = 0;

  function chatGptReadRateLimit() {
    const remaining = chatGptReadRateLimitUntil - Date.now();
    return remaining > 0
      ? { ok: false, error: "conversation-http", reason: "http-429", status: 429,
          retryAfterS: Math.ceil(remaining / 1000) }
      : null;
  }

  function noteChatGptRead429(response) {
    const rawSeconds = Number.parseInt(response.headers?.get?.("retry-after") || "", 10);
    const retryAfterMs = Number.isSafeInteger(rawSeconds) && rawSeconds >= 0 && rawSeconds <= 86400
      ? rawSeconds * 1000 : 0;
    chatGptReadRateLimitCount = Math.min(8, chatGptReadRateLimitCount + 1);
    const policyMs = BROWSER_PERFORMANCE?.rateLimitBackoffMs?.(chatGptReadRateLimitCount) || 30000;
    chatGptReadRateLimitUntil = Math.max(
      chatGptReadRateLimitUntil,
      Date.now() + Math.max(30000, policyMs, retryAfterMs),
    );
    noteChatGptRateLimit(Date.now(), "authenticated_conversation");
  }

  async function fetchChatGptConversationDetail({
    conversationId,
    timeoutMs = 6000,
    sessionToken: cachedSessionToken = null,
  } = {}) {
    if (!conversationId || ADAPTER.name !== "chatgpt") return { ok: false, error: "not-chatgpt-conversation" };
    const cooldown = chatGptReadRateLimit();
    if (cooldown) return cooldown;
    // Title projection reads the same resource several times inside one bounded
    // window; reuse the one short-lived token instead of re-reading
    // /api/auth/session on every poll.
    const accessToken = cachedSessionToken || await readChatGptAccessToken(4000);
    const sessionToken = String(accessToken || "");
    if (!sessionToken || sessionToken.length > 4096) {
      return chatGptReadRateLimit() || { ok: false, reason: "auth" };
    }
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const response = await fetch(`/backend-api/conversation/${encodeURIComponent(conversationId)}`, {
        credentials: "include",
        cache: "no-store",
        redirect: "error",
        headers: { accept: "application/json", authorization: `Bearer ${sessionToken}` },
        signal: controller.signal,
      });
      if (!response.ok) {
        if (response.status === 429) noteChatGptRead429(response);
        return { ok: false, reason: `http-${response.status}` };
      }
      chatGptReadRateLimitCount = 0;
      return { ok: true, body: await response.json() };
    } catch (error) {
      return { ok: false, reason: error?.name === "AbortError" ? "timeout" : "fetch-failed" };
    } finally {
      clearTimeout(timer);
    }
  }

  async function fetchChatGptConversation({
    conversationId,
    timeoutMs = 6000,
    authTimeoutMs = 4000,
    sessionToken: cachedSessionToken = null,
  } = {}) {
    if (!conversationId || ADAPTER.name !== "chatgpt") {
      return { ok: false, error: "not-chatgpt-conversation" };
    }
    const cooldown = chatGptReadRateLimit();
    if (cooldown) return cooldown;
    const accessToken = cachedSessionToken || await readChatGptAccessToken(authTimeoutMs);
    if (!accessToken) {
      return chatGptReadRateLimit()
        || { ok: false, error: "session-missing", reason: "auth", status: 401 };
    }
    const sessionToken = String(accessToken);
    if (sessionToken.length === 0 || sessionToken.length > 4096) {
      return { ok: false, error: "session-missing", reason: "auth" };
    }
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const url = CORE.conversationsUrl(conversationId, 40);
      const response = await fetch(url, {
        credentials: "include",
        cache: "no-store",
        redirect: "error",
        headers: { accept: "application/json", authorization: `Bearer ${sessionToken}` },
        signal: controller.signal,
      });
      if (!response.ok) {
        if (response.status === 429) noteChatGptRead429(response);
        const retryAfter = Number.parseInt(response.headers?.get?.("retry-after") || "", 10);
        return {
          ok: false, error: "conversation-http", reason: `http-${response.status}`, status: response.status,
          retryAfterS: Number.isSafeInteger(retryAfter) && retryAfter >= 0 && retryAfter <= 86400 ? retryAfter : null,
        };
      }
      const body = await response.json();
      chatGptReadRateLimitCount = 0;
      return { ok: true, body };
    } catch (error) {
      return { ok: false, error: "conversation-failed", reason: error?.name === "AbortError" ? "timeout" : "fetch-failed" };
    } finally {
      clearTimeout(timer);
    }
  }

  // #421 title projection budgets. Each phase is bounded on its own instead of
  // sharing one deadline: the pre-PATCH phase (token + baseline read), the
  // single provider PATCH, and the readback window. A single shared 3 s deadline
  // used to be consumed by the token/baseline reads, so the PATCH was aborted
  // after ~1 ms and an applied rename was reported as
  // `title_projection_timeout` (rc.11/rc.13 UAT). The worst case here stays far
  // below the content-script budget of one browser actuation.
  const CHATGPT_TITLE_AUTH_TIMEOUT_MS = 2500;
  const CHATGPT_TITLE_READ_TIMEOUT_MS = 2500;
  const CHATGPT_TITLE_PRE_PATCH_BUDGET_MS = 12000;
  const CHATGPT_TITLE_PATCH_TIMEOUT_MS = 5000;
  const CHATGPT_TITLE_READBACK_WINDOW_MS = 5000;
  const CHATGPT_TITLE_POLL_INTERVAL_MS = 300;
  const CHATGPT_TITLE_AUTO_TITLE_WINDOW_MS = 8000;

  // #421: provider-owned title evidence. Read the singular conversation
  // resource (the plural 40-turn read is heavy and unnecessary for a title) and
  // the provider-rendered sidebar entry for this exact conversation. Both are
  // provider-owned; the conversation response can still be cached, so a stable
  // sidebar match counts as evidence too. `document.title` is never a source:
  // Herdr rewrites it for its own HUD.
  async function readChatGptProviderTitle(conversationId, { sessionToken = null, timeoutMs = 2500 } = {}) {
    const detail = await fetchChatGptConversationDetail({ conversationId, timeoutMs, sessionToken });
    if (!detail?.ok) {
      return { ok: false, status: detail?.status || null, reason: detail?.reason || detail?.error || null };
    }
    const title = normText(detail.body?.title || "");
    if (title) return { ok: true, title };
    // Some provider shapes omit the title on the singular resource; the plural
    // conversation read is the same record with turn slicing and is the
    // previously proven readback source.
    const plural = await fetchChatGptConversation({
      conversationId,
      sessionToken,
      timeoutMs,
      authTimeoutMs: timeoutMs,
    });
    if (!plural?.ok) return { ok: false, status: plural?.status || null, reason: plural?.reason || null };
    return { ok: true, title: normText(plural.body?.title || "") || null };
  }

  function readChatGptSidebarTitle(conversationId) {
    const anchor = chatGptCurrentConversationAnchor(conversationId);
    if (!anchor) return null;
    // The provider aria-label may carry the Project suffix the sidebar hides.
    const aria = normText(anchor.getAttribute?.("aria-label") || "")
      .replace(/[—–-]\s*(?:项目\s+.*?\s+中的聊天|in project\s+.*?)\s*$/i, "");
    const value = normText(anchor.innerText || anchor.textContent || "") || aria;
    if (!value || value.length > 256) return null;
    if (/^(跳至内容|skip to content|コンテンツへスキップ)$/i.test(value)) return null;
    return value;
  }

  // #624: ChatGPT writes its own auto-title after the first assistant reply, so
  // a title projected during session.create gets overwritten. Wait (bounded) for
  // that auto-title, then re-apply the Herdr label exactly once and verify it
  // with the same rules as the first projection. This runs off the settlement
  // ACK path so a rejected ACK (uncertain delivery) cannot leave the provider
  // auto-title in place, and it never overwrites a title the provider did not
  // write itself: a user rename is left alone.
  async function reapplyChatGptConversationTitleAfterSettlement() {
    const target = typeof chatGptTitleProjectionTarget === "undefined"
      ? null
      : chatGptTitleProjectionTarget;
    if (!target?.title) return null;
    if (ADAPTER.name !== "chatgpt" || !adapterSupports("titleProjection")) return null;
    // The scope must be the exact conversation the label was projected into.
    // A target without a concrete conversation id can never authorize a write:
    // resolving the live page id here would PATCH whatever is open now.
    const conversationId = typeof target.conversationId === "string" && target.conversationId
      ? target.conversationId
      : null;
    if (!conversationId || chatGptConversationId() !== conversationId) return null;
    const currentResult = () => (typeof chatGptTitleProjectionResult === "undefined"
      ? null
      : chatGptTitleProjectionResult);
    if (typeof chatGptTitleProjectionReapplied !== "undefined" && chatGptTitleProjectionReapplied) {
      return currentResult();
    }
    if (typeof chatGptTitleProjectionReapplying !== "undefined" && chatGptTitleProjectionReapplying) {
      return currentResult();
    }
    if (typeof chatGptTitleProjectionReapplying !== "undefined") chatGptTitleProjectionReapplying = true;
    try {
      // Without the provider title that existed before the projection there is
      // no way to tell the provider auto-title from a user rename, so nothing is
      // overwritten and the watch is spent.
      const baselineTitle = normText(target.baselineTitle || "") || null;
      if (!baselineTitle) {
        if (typeof chatGptTitleProjectionReapplied !== "undefined") chatGptTitleProjectionReapplied = true;
        return currentResult();
      }
      // One short-lived token for the whole watch window: the auto-title poll
      // must not re-read /api/auth/session on every sample.
      const accessToken = await readChatGptAccessToken(CHATGPT_TITLE_AUTH_TIMEOUT_MS).catch(() => null);
      const sessionToken = typeof accessToken === "string" && accessToken.length <= 4096 ? accessToken : null;
      const deadline = Date.now() + CHATGPT_TITLE_AUTO_TITLE_WINDOW_MS;
      let autoTitle = null;
      while (Date.now() < deadline) {
        // A page move ends the watch without spending it: the projected
        // conversation is no longer the one being observed.
        if (chatGptConversationId() !== conversationId) return currentResult();
        const read = await readChatGptProviderTitle(conversationId, {
          sessionToken,
          timeoutMs: CHATGPT_TITLE_READ_TIMEOUT_MS,
        });
        const observed = read.ok ? read.title : null;
        // Only a title that is neither the pre-projection baseline nor our own
        // label can be the provider auto-title.
        if (observed && observed !== target.title && observed !== baselineTitle) {
          autoTitle = observed;
          break;
        }
        // A throttled provider read stops the watch instead of spinning on the
        // cooldown for the rest of the window.
        if (read.status === 429) break;
        if (Date.now() < deadline) await wait(CHATGPT_TITLE_POLL_INTERVAL_MS);
      }
      if (!autoTitle) {
        // No provider auto-title within the bounded window: keep the first
        // projection result and stop watching this conversation.
        if (chatGptConversationId() !== conversationId) return currentResult();
        if (typeof chatGptTitleProjectionReapplied !== "undefined") chatGptTitleProjectionReapplied = true;
        return currentResult();
      }
      // Re-read immediately before the single re-apply. Only the auto-title just
      // observed (or the pre-projection baseline) may be overwritten; any other
      // title is a user rename and is never fought. A missing confirmation read
      // or a missing sidebar entry is missing evidence, not permission: it is
      // never treated as provider-owned.
      const live = await readChatGptProviderTitle(conversationId, {
        sessionToken,
        timeoutMs: CHATGPT_TITLE_READ_TIMEOUT_MS,
      });
      const liveTitle = live.ok ? live.title : null;
      const sidebarTitle = readChatGptSidebarTitle(conversationId);
      const providerOwned = (value) => Boolean(value) && (value === autoTitle || value === baselineTitle);
      if (!providerOwned(liveTitle) || !providerOwned(sidebarTitle)) {
        if (typeof chatGptTitleProjectionReapplied !== "undefined") chatGptTitleProjectionReapplied = true;
        return currentResult();
      }
      // The page may have moved while the auto-title was being watched. The
      // write stays scoped to the projected conversation and is skipped (with
      // the watch left unspent) when the live page is no longer that one.
      if (chatGptConversationId() !== conversationId) return currentResult();
      const reapplied = await projectChatGptConversationTitle(target.title, {
        conversationId,
        expectedTitles: [autoTitle, baselineTitle],
        recordTarget: false,
      });
      // Publish the reapply state only while the page and the target are still
      // the ones this watch owns.
      if (chatGptConversationId() !== conversationId) return currentResult();
      if (typeof chatGptTitleProjectionTarget !== "undefined" && chatGptTitleProjectionTarget !== target) {
        return currentResult();
      }
      if (typeof chatGptTitleProjectionReapplied !== "undefined") chatGptTitleProjectionReapplied = true;
      if (typeof chatGptTitleProjectionResult !== "undefined") chatGptTitleProjectionResult = reapplied;
      return reapplied;
    } finally {
      if (typeof chatGptTitleProjectionReapplying !== "undefined") chatGptTitleProjectionReapplying = false;
    }
  }

  // #421: project the Herdr display label into the provider-owned ChatGPT
  // conversation title with exactly one authenticated PATCH, then verify the
  // provider's own title. The step is bounded and its failure is evidence only:
  // it never fails an otherwise successful create.
  //
  // `conversationId` scopes the whole step. Callers that are not the create that
  // just landed on this route (the post-settlement reapply) must pass it so the
  // PATCH can never follow the live page id into another conversation.
  async function projectChatGptConversationTitle(rawTitle, {
    conversationId: scopedConversationId = null,
    expectedTitles = null,
    recordTarget = true,
  } = {}) {
    const provider = "chatgpt";
    const title = normText(rawTitle);
    const unsupported = (reason) => ({
      status: "unsupported",
      changed: null,
      provider,
      readback_verified: false,
      reason,
    });
    const failed = (reason) => ({
      status: "failed",
      changed: null,
      provider,
      readback_verified: false,
      reason,
    });
    const verified = (changed) => ({
      status: "verified",
      changed,
      provider,
      readback_verified: true,
      reason: null,
    });
    if (ADAPTER.name !== "chatgpt" || !adapterSupports("titleProjection")) {
      return unsupported("title_projection_unsupported");
    }
    const conversationId = (typeof scopedConversationId === "string" && scopedConversationId)
      ? scopedConversationId
      : chatGptConversationId();
    if (!conversationId || !title || title.length > 256) {
      return failed("title_projection_params_invalid");
    }
    // A scoped projection is only valid while the page still shows that exact
    // conversation; otherwise it must not read, PATCH or record a target.
    const conversationStillOpen = () => chatGptConversationId() === conversationId;
    if (!conversationStillOpen()) return failed("title_projection_conversation_changed");
    // The target that belongs to the caller. A concurrent create may install a
    // newer one while this step awaits; that newer target is never replaced.
    const priorTarget = typeof chatGptTitleProjectionTarget === "undefined"
      ? null
      : chatGptTitleProjectionTarget;

    const phaseDeadline = Date.now() + CHATGPT_TITLE_PRE_PATCH_BUDGET_MS;
    const remainingPhase = (ceiling) => Math.max(1, Math.min(ceiling, phaseDeadline - Date.now()));
    // One short-lived token for the baseline read, the PATCH and the readback.
    const accessToken = await readChatGptAccessToken(remainingPhase(CHATGPT_TITLE_AUTH_TIMEOUT_MS));
    const sessionToken = typeof accessToken === "string" ? accessToken : "";
    if (!sessionToken || sessionToken.length > 4096) {
      return failed("title_projection_auth_unavailable");
    }
    if (Date.now() >= phaseDeadline) return failed("title_projection_timeout");

    const current = await readChatGptProviderTitle(conversationId, {
      sessionToken,
      timeoutMs: remainingPhase(CHATGPT_TITLE_READ_TIMEOUT_MS),
    });
    const baselineTitle = current.ok ? current.title : null;
    // Nothing may be recorded or written unless the page is still this exact
    // conversation and no newer target replaced the caller's while this read was
    // in flight. A moved page must leave the previous target and its baseline
    // untouched, otherwise the unspent watch could never recover.
    if (!conversationStillOpen()) return failed("title_projection_conversation_changed");
    if (typeof chatGptTitleProjectionTarget !== "undefined" && chatGptTitleProjectionTarget !== priorTarget) {
      return failed("title_projection_superseded");
    }
    // The post-settlement reapply names the only titles it may overwrite: the
    // auto-title it observed and the pre-projection baseline. Anything else on
    // this fresh read is a user rename and is never overwritten.
    const overwritableTitles = Array.isArray(expectedTitles)
      ? expectedTitles.filter((value) => typeof value === "string" && value)
      : null;
    if (overwritableTitles) {
      if (!baselineTitle) return failed("title_projection_readback_unverified");
      if (baselineTitle !== title && !overwritableTitles.includes(baselineTitle)) {
        return failed("title_projection_title_changed");
      }
    }
    if (recordTarget && typeof chatGptTitleProjectionTarget !== "undefined") {
      // An already-matching title has no distinct provider baseline: storing the
      // label as the baseline would make a later user rename look like the
      // provider auto-title, so only the scope is recorded.
      chatGptTitleProjectionTarget = {
        title,
        conversationId,
        baselineTitle: baselineTitle === title ? null : baselineTitle,
      };
    }
    if (baselineTitle === title) return verified(false);
    if (Date.now() >= phaseDeadline) return failed("title_projection_timeout");

    // Exactly one provider mutation. An aborted request is ambiguous, not a
    // failure: the provider may already have applied it, so the readback below
    // decides the outcome instead of reporting a timeout from the client abort.
    // Re-check the scope immediately before the single write.
    if (!conversationStillOpen()) return failed("title_projection_conversation_changed");
    let patchAmbiguous = false;
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), CHATGPT_TITLE_PATCH_TIMEOUT_MS);
    try {
      const response = await fetch(`/backend-api/conversation/${encodeURIComponent(conversationId)}`, {
        method: "PATCH",
        credentials: "include",
        cache: "no-store",
        redirect: "error",
        headers: {
          accept: "application/json",
          "content-type": "application/json",
          authorization: `Bearer ${sessionToken}`,
        },
        body: JSON.stringify({ title }),
        signal: controller.signal,
      });
      if (!response.ok) return failed("title_projection_provider_rejected");
    } catch (error) {
      if (error?.name !== "AbortError") return failed("title_projection_request_failed");
      patchAmbiguous = true;
    } finally {
      clearTimeout(timer);
    }

    const readbackDeadline = Date.now() + CHATGPT_TITLE_READBACK_WINDOW_MS;
    let sidebarMatches = 0;
    while (Date.now() < readbackDeadline) {
      const observed = await readChatGptProviderTitle(conversationId, {
        sessionToken,
        timeoutMs: Math.max(1, Math.min(CHATGPT_TITLE_READ_TIMEOUT_MS, readbackDeadline - Date.now())),
      });
      if (observed.ok && observed.title === title) return verified(true);
      const sidebarTitle = readChatGptSidebarTitle(conversationId);
      if (sidebarTitle === title) {
        // Two consecutive samples rule out a transient optimistic render.
        sidebarMatches += 1;
        if (sidebarMatches >= 2 || observed.status === 429) return verified(true);
      } else {
        sidebarMatches = 0;
      }
      // A throttled readback is not a transient miss: stop the provider poll
      // instead of hammering the cooldown for the rest of the window.
      if (observed.status === 429) break;
      if (Date.now() < readbackDeadline) await wait(CHATGPT_TITLE_POLL_INTERVAL_MS);
    }
    if (patchAmbiguous) return failed("title_projection_timeout");
    return failed("title_projection_readback_unverified");
  }

  async function fetchChatGptArchivedConversationList({ timeoutMs = 3000 } = {}) {
    if (ADAPTER.name !== "chatgpt") {
      return { ok: false, error: "not-chatgpt-conversation" };
    }
    const accessToken = await readChatGptAccessToken();
    if (!accessToken) return { ok: false, error: "session-missing", reason: "auth", status: 401 };
    const sessionToken = String(accessToken);
    if (sessionToken.length === 0 || sessionToken.length > 4096) {
      return { ok: false, error: "session-missing", reason: "auth" };
    }
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const query = new URLSearchParams({
        offset: "0",
        limit: "100",
        order: "updated",
        is_archived: "true",
        is_starred: "false",
      });
      const response = await fetch(`/backend-api/conversations?${query.toString()}`, {
        credentials: "include",
        cache: "no-store",
        redirect: "error",
        headers: { accept: "application/json", authorization: `Bearer ${sessionToken}` },
        signal: controller.signal,
      });
      if (!response.ok) {
        return {
          ok: false,
          error: "archive-list-http",
          reason: `http-${response.status}`,
          status: response.status,
        };
      }
      const body = await response.json();
      const items = Array.isArray(body)
        ? body
        : Array.isArray(body?.items)
          ? body.items
          : Array.isArray(body?.conversations)
            ? body.conversations
            : null;
      return Array.isArray(items)
        ? { ok: true, items }
        : { ok: false, error: "archive-list-shape" };
    } catch (error) {
      return {
        ok: false,
        error: "archive-list-failed",
        reason: error?.name === "AbortError" ? "timeout" : "fetch-failed",
      };
    } finally {
      clearTimeout(timer);
    }
  }

  async function readChatGptAccessToken(timeoutMs = 4000) {
    if (chatGptReadRateLimit()) return null;
    try {
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), timeoutMs);
      try {
        const response = await fetch("/api/auth/session", {
          credentials: "include",
          cache: "no-store",
          redirect: "error",
          headers: { accept: "application/json" },
          signal: controller.signal,
        });
        if (!response.ok) {
          if (response.status === 429) noteChatGptRead429(response);
          return null;
        }
        const body = await response.json();
        return String(body?.accessToken || "") || null;
      } finally {
        clearTimeout(timer);
      }
    } catch (_) {
      return null;
    }
  }

  const HERDR_PROJECT_CONTEXT_START = "[HERDR_PROJECT_CONTEXT_START]";
  const HERDR_PROJECT_CONTEXT_END = "[HERDR_PROJECT_CONTEXT_END]";

  function mergeHerdrProjectContext(existing, managedBlock) {
    const current = String(existing || "");
    const block = String(managedBlock || "").trim();
    if (!block.startsWith(HERDR_PROJECT_CONTEXT_START) || !block.endsWith(HERDR_PROJECT_CONTEXT_END)) {
      return { ok: false, error: "project-context-block-invalid" };
    }
    const start = current.indexOf(HERDR_PROJECT_CONTEXT_START);
    const end = start >= 0 ? current.indexOf(HERDR_PROJECT_CONTEXT_END, start) : -1;
    if ((start >= 0) !== (end >= 0)) return { ok: false, error: "project-context-block-malformed" };
    if (start >= 0) {
      const next = `${current.slice(0, start)}${block}${current.slice(end + HERDR_PROJECT_CONTEXT_END.length)}`;
      return { ok: true, value: next, changed: next !== current };
    }
    const prefix = current.trimEnd();
    const next = prefix ? `${prefix}\n\n${block}` : block;
    return { ok: true, value: next, changed: next !== current };
  }

  function projectInstructionsFromPayload(body) {
    const candidates = [
      body?.gizmo?.gizmo?.instructions,
      body?.gizmo?.instructions,
      body?.instructions,
    ];
    return candidates.find((value) => typeof value === "string") ?? null;
  }

  async function fetchChatGptProjectInstructions(projectId, timeoutMs = 4000) {
    if (ADAPTER.name !== "chatgpt" || !/^g-p-[A-Za-z0-9_-]+$/.test(String(projectId || ""))) {
      return { ok: false, error: "project-id-invalid" };
    }
    const accessToken = await readChatGptAccessToken();
    if (!accessToken) return { ok: false, error: "session-missing" };
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const response = await fetch(`/backend-api/gizmos/${encodeURIComponent(projectId)}`, {
        credentials: "include",
        cache: "no-store",
        redirect: "error",
        headers: { accept: "application/json", authorization: `Bearer ${String(accessToken)}` },
        signal: controller.signal,
      });
      if (!response.ok) return { ok: false, error: `project-http-${response.status}` };
      const body = await response.json();
      return { ok: true, instructions: projectInstructionsFromPayload(body) };
    } catch (error) {
      return { ok: false, error: error?.name === "AbortError" ? "project-read-timeout" : "project-read-failed" };
    } finally {
      clearTimeout(timer);
    }
  }

  function visibleChatGptProjectOptionsButton(projectName) {
    const name = normText(projectName);
    if (!name) return null;
    return [...document.querySelectorAll('button[aria-label]')].find((button) => {
      const label = normText(button.getAttribute("aria-label") || "");
      return ADAPTER.elementVisible(button)
        && label.includes(name)
        && /(?:项目选项|project options|プロジェクト.*オプション)/i.test(label);
    }) || null;
  }

  async function openChatGptProjectInstructions(projectName) {
    let options = visibleChatGptProjectOptionsButton(projectName);
    if (!options) {
      const sidebarButton = [...document.querySelectorAll('button[aria-label]')].find((button) => (
        ADAPTER.elementVisible(button)
        && /^(?:打开侧边栏|Open sidebar|サイドバーを開く)$/i.test(normText(button.getAttribute("aria-label") || ""))
      ));
      if (sidebarButton) {
        sidebarButton.click();
        const deadline = Date.now() + 1500;
        do {
          options = visibleChatGptProjectOptionsButton(projectName);
          if (options) break;
          await wait(50);
        } while (Date.now() < deadline);
      }
    }
    if (!options) return null;
    pressMenuTrigger(options);
    let settings = null;
    const menuDeadline = Date.now() + 1500;
    do {
      settings = [...document.querySelectorAll('[role="menuitem"]')].find((item) => (
        ADAPTER.elementVisible(item)
        && /^(?:项目设置|Project settings|プロジェクト設定)$/i.test(normText(item.innerText || item.textContent || ""))
      )) || null;
      if (settings) break;
      await wait(50);
    } while (Date.now() < menuDeadline);
    if (!settings) return null;
    settings.click();
    const fieldDeadline = Date.now() + 2000;
    do {
      const field = [...document.querySelectorAll("textarea")].find((textarea) => {
        const label = normText(textarea.getAttribute("aria-label") || "");
        return ADAPTER.elementVisible(textarea) && /^(?:指令|Instructions|指示)$/i.test(label);
      });
      if (field) return field;
      await wait(50);
    } while (Date.now() < fieldDeadline);
    return null;
  }

  function closeChatGptProjectSettings() {
    const close = [...document.querySelectorAll('button[aria-label]')].find((button) => (
      ADAPTER.elementVisible(button)
      && /^(?:关闭|Close|閉じる)$/i.test(normText(button.getAttribute("aria-label") || ""))
    ));
    if (close) close.click();
  }

  async function performChatGptProjectInstructionsSync(msg) {
    if (ADAPTER.name !== "chatgpt") return { ok: false, error: "project-sync-chatgpt-only" };
    const projectId = String(msg?.project_id || "").trim();
    const managedBlock = String(msg?.managed_block || "").trim();
    if (!/^g-p-[A-Za-z0-9_-]+$/.test(projectId) || managedBlock.length < 1 || managedBlock.length > 12000) {
      return { ok: false, error: "project-sync-params-invalid" };
    }
    const catalogProject = chatGptProjectCatalogCache.projects.find((project) => project?.id === projectId) || null;
    const currentProject = currentChatGptProjectFromCatalog(chatGptProjectCatalogCache.projects);
    if (!currentProject || currentProject.id !== projectId) return { ok: false, error: "project-sync-target-mismatch" };
    const projectName = normText(catalogProject?.name || msg?.project_name || "");
    if (!projectName) return { ok: false, error: "project-sync-project-name-missing" };

    const existingServer = await fetchChatGptProjectInstructions(projectId);
    if (existingServer.ok && typeof existingServer.instructions === "string") {
      const mergedServer = mergeHerdrProjectContext(existingServer.instructions, managedBlock);
      if (mergedServer.ok && !mergedServer.changed) return { ok: true, changed: false, verified: true };
    }

    const textarea = await openChatGptProjectInstructions(projectName);
    if (!textarea) return { ok: false, error: "project-settings-unavailable" };
    try {
      const merged = mergeHerdrProjectContext(textarea.value, managedBlock);
      if (!merged.ok) return merged;
      if (merged.changed) {
        const setter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
        if (typeof setter !== "function") return { ok: false, error: "project-instructions-setter-unavailable" };
        textarea.focus();
        setter.call(textarea, merged.value);
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
        textarea.dispatchEvent(new Event("change", { bubbles: true }));
        textarea.blur();
      }
      const deadline = Date.now() + 8000;
      do {
        const observed = await fetchChatGptProjectInstructions(projectId, 2500);
        if (observed.ok && typeof observed.instructions === "string") {
          const verified = mergeHerdrProjectContext(observed.instructions, managedBlock);
          if (verified.ok && !verified.changed) return { ok: true, changed: merged.changed, verified: true };
        }
        await wait(300);
      } while (Date.now() < deadline);
      return { ok: false, error: "project-instructions-not-verified" };
    } finally {
      closeChatGptProjectSettings();
    }
  }

  // Only file ids that have not already been captured for THIS conversation in
  // this content-script lifetime. Bounded to MAX_FILES_PER_TURN; native cache
  // dedup keeps cross-reload/idempotency safe, so this is just a fast path.
  const capturedFileIds = new Set();
  const artifactCaptureSequences = new Map();
  const ARTIFACT_CAPTURE_RETRY_DELAYS_MS = [0, 1200, 3000];
  function markFileIdCaptured(conversationId, fileId) {
    // Bounded memory: key by conversation to avoid unbounded growth.
    const key = `${conversationId}:${fileId}`;
    if (capturedFileIds.size >= 256) capturedFileIds.clear();
    capturedFileIds.add(key);
  }
  function alreadyCapturedFileId(conversationId, fileId) {
    return capturedFileIds.has(`${conversationId}:${fileId}`);
  }

  async function captureChatGptTurnImages(conversationId, fileIdsHint = null) {
    if (ADAPTER.name !== "chatgpt" || !conversationId) return { ok: false, reason: "not-eligible" };
    let fileIds = Array.isArray(fileIdsHint)
      ? fileIdsHint.filter((fileId) => typeof fileId === "string").slice(0, CORE.MAX_FILES_PER_TURN)
      : null;
    if (!fileIds) {
      // DOM/text settlement does not carry the server snapshot, so fetch once
      // and freeze the current-turn ids before downloading. Server-settled
      // image-only turns pass their already-confirmed ids directly.
      const conversation = await fetchChatGptConversation({ conversationId, timeoutMs: 8000 });
      if (!conversation.ok) return { ok: false, reason: conversation.reason || conversation.error };
      fileIds = CORE.imageFileIdsFromConversation(conversation.body);
    }
    if (!fileIds.length) return { ok: false, reason: "no-image-assets" };
    let captured = 0;
    let alreadyCaptured = 0;
    let failed = 0;
    for (const fileId of fileIds.slice(0, CORE.MAX_FILES_PER_TURN)) {
      if (alreadyCapturedFileId(conversationId, fileId)) {
        alreadyCaptured += 1;
        continue;
      }
      const artifact = await downloadCaptureChatGptImage(conversationId, fileId);
      if (!artifact) {
        failed += 1;
        continue;
      }
      // Native Messaging starts a host process per message. Serialize captures
      // here so cache bounds/dedup remain deterministic across multi-image turns,
      // and only suppress retries after the native host confirms persistence.
      const result = await sendBg({ type: "h2w_artifact_capture", artifact });
      if (!result?.ok) {
        failed += 1;
        continue;
      }
      markFileIdCaptured(conversationId, fileId);
      captured += 1;
    }
    const complete = failed === 0 && captured + alreadyCaptured === fileIds.length;
    if (!captured && !complete) {
      return { ok: false, reason: "none-captured", count: 0, complete: false };
    }
    return { ok: true, count: captured, complete };
  }

  function captureChatGptTurnImagesWithRetry(conversationId, fileIdsHint = null) {
    if (!conversationId || ADAPTER.name !== "chatgpt") {
      return Promise.resolve({ ok: false, reason: "not-eligible" });
    }
    const frozenFileIds = Array.isArray(fileIdsHint)
      ? fileIdsHint.filter((fileId) => typeof fileId === "string").slice(0, CORE.MAX_FILES_PER_TURN)
      : null;
    const sequenceKey = frozenFileIds?.length
      ? `${conversationId}:${frozenFileIds.join(",")}`
      : conversationId;
    const existing = artifactCaptureSequences.get(sequenceKey);
    if (existing) return existing;
    const sequence = (async () => {
      let lastResult = { ok: false, reason: "not-attempted" };
      for (const delayMs of ARTIFACT_CAPTURE_RETRY_DELAYS_MS) {
        if (delayMs > 0) await wait(delayMs);
        lastResult = await captureChatGptTurnImages(conversationId, frozenFileIds);
        if (lastResult?.ok && lastResult?.complete !== false) return lastResult;
      }
      return lastResult;
    })().finally(() => {
      artifactCaptureSequences.delete(sequenceKey);
    });
    artifactCaptureSequences.set(sequenceKey, sequence);
    return sequence;
  }

  async function downloadCaptureChatGptImage(conversationId, fileId) {
    const accessToken = await readChatGptAccessToken();
    if (!accessToken) return null;
    const sessionToken = String(accessToken);
    if (!sessionToken) return null;
    try {
      const headers = { accept: "application/json", authorization: `Bearer ${sessionToken}` };
      const downloadController = new AbortController();
      const downloadTimer = setTimeout(() => downloadController.abort(), 8000);
      let download;
      try {
        const downloadResponse = await fetch(CORE.fileDownloadUrl(fileId, conversationId), {
          credentials: "include",
          cache: "no-store",
          redirect: "error",
          headers,
          signal: downloadController.signal,
        });
        if (!downloadResponse.ok) return null;
        download = await downloadResponse.json();
      } finally {
        clearTimeout(downloadTimer);
      }
      const downloadUrl = String(download?.download_url || "");
      const declaredMime = String(download?.mime_type ? CORE.baseMime(download.mime_type) : (download?.file_metadata?.mime_type ? CORE.baseMime(download.file_metadata.mime_type) : ""));
      if (!downloadUrl || !CORE.isChatGptDownloadUrl(downloadUrl)) return null;
      const sizeHint = Number(download?.file_size_bytes || download?.file_metadata?.size || 0);
      if (sizeHint > 0 && sizeHint > CORE.RAW_LIMIT_BYTES) return null;

      const bytesController = new AbortController();
      const bytesTimer = setTimeout(() => bytesController.abort(), 15000);
      let raw;
      try {
        const bytesResponse = await fetch(downloadUrl, {
          credentials: "include",
          cache: "no-store",
          redirect: "error",
          headers: { accept: "*/*", authorization: `Bearer ${sessionToken}` },
          signal: bytesController.signal,
        });
        if (!bytesResponse.ok) return null;
        const contentType = String(bytesResponse.headers.get("content-type") || "");
        const sizeBytes = Number(bytesResponse.headers.get("content-length") || 0);
        const buffer = await bytesResponse.arrayBuffer();
        raw = new Uint8Array(buffer);
        if (!raw || raw.length === 0 || raw.length > CORE.RAW_LIMIT_BYTES) return null;
        if (sizeBytes > 0 && sizeBytes !== raw.length) return null;
        const mime = CORE.resolvedImageMime(contentType || declaredMime, raw);
        if (!mime) return null;
        const bytes_b64 = CORE.bytesToBase64(raw);
        const sha256 = await CORE.sha256Hex(raw);
        const message = CORE.nativeArtifactMessage({
          conversation_id: conversationId,
          file_id: fileId,
          mime,
          bytes_b64,
          sha256,
        });
        return message;
      } finally {
        clearTimeout(bytesTimer);
      }
    } catch (_) {
      return null;
    }
  }

  function maybeCaptureChatGptTurnImages() {
    const conversationId = chatGptConversationId();
    if (!conversationId || ADAPTER.name !== "chatgpt" || document.hidden) return;
    void captureChatGptTurnImagesWithRetry(conversationId);
  }

  function explicitChatGptThreadError() {
    if (ADAPTER.name !== "chatgpt") return null;
    const retry = document.querySelector('button[data-testid="regenerate-thread-error-button"]');
    if (!retry) return null;
    const container = retry.closest('[class*="text-token-text-error"]') || retry.parentElement;
    return {
      retry,
      text: String(container?.innerText || container?.textContent || "").replace(/\s+/g, " ").trim(),
    };
  }

  function explicitChatGptRecoverySignal() {
    if (ADAPTER.name !== "chatgpt") return null;
    const threadError = explicitChatGptThreadError();
    const threadText = String(threadError?.text || "").replace(/\s+/g, " ").trim();
    if (threadText && /(?:消息发送超时，请重试。?|message (?:send )?timed out[,.;:]? please retry)/i.test(threadText)) {
      return { kind: "send_timeout", text: threadText };
    }
    const assistantText = String(lastMessageByRole("assistant") || "").replace(/\s+/g, " ").trim();
    if (!assistantText) return null;
    if (!/(?:连接已中断。?正在等待完整回复|connection (?:was )?(?:interrupted|lost).*waiting for (?:the )?full response)/i.test(assistantText)) {
      return null;
    }
    return { kind: "disconnected_reply", text: assistantText };
  }

  function browserMemorySnapshot() {
    try {
      const memory = globalThis.performance?.memory;
      if (!memory) return {};
      return {
        usedJSHeapSize: Number(memory.usedJSHeapSize || 0) || 0,
        totalJSHeapSize: Number(memory.totalJSHeapSize || 0) || 0,
        jsHeapSizeLimit: Number(memory.jsHeapSizeLimit || 0) || 0,
      };
    } catch (_) {
      return {};
    }
  }

  function explicitChatGptRateLimitError() {
    if (ADAPTER.name !== "chatgpt") return false;
    const selectors = '[role="alert"], [class*="text-token-text-error"], [data-testid*="error"], [data-testid*="attachment"]';
    let nodes = [];
    try { nodes = [...document.querySelectorAll(selectors)].slice(-20); } catch (_) { return false; }
    return nodes.some((node) => {
      const text = String(node?.innerText || node?.textContent || "").replace(/\s+/g, " ").trim();
      return /(?:\b429\b|too many requests|rate[ -]?limit|请求过多|请求过于频繁|请求频率|速率限制)/i.test(text);
    });
  }

  function noteChatGptRateLimit(at = Date.now(), source = "resource") {
    if (!conversationHealth || !BROWSER_PERFORMANCE?.rateLimitBackoffMs) return false;
    const lastSeenAt = Number(conversationHealth.network_429_last_seen_at || 0);
    // A persistent error card can be sampled many times. Count one event per
    // ten seconds so a single 429 cannot instantly run the backoff to its cap.
    if (lastSeenAt && at - lastSeenAt < 10000) return false;
    const previousCount = lastSeenAt && at - lastSeenAt < 5 * 60 * 1000
      ? Number(conversationHealth.network_429_count || 0)
      : 0;
    const count = Math.min(8, previousCount + 1);
    const backoffMs = BROWSER_PERFORMANCE.rateLimitBackoffMs(count);
    markConversationState({
      ...conversationHealth,
      page_health_state: "rate_limited",
      page_health_checked_at: at,
      page_health_high_since: null,
      page_health_reason: "http_429_backoff",
      network_429_count: count,
      network_429_last_seen_at: at,
      network_429_source: source,
      network_backoff_until: at + backoffMs,
    });
    return true;
  }

  async function maybeRecoverPageHealth() {
    if (!automationEnabled || ADAPTER.name !== "chatgpt" || !conversationHealth
      || !BROWSER_PERFORMANCE?.classifyPageHealth || !RECOVERY_CONTROLLER) return false;
    const now = Date.now();
    const ui = uiPressure?.evaluate?.(now) || {};
    const resource429At = Number(ui.last_http_429_at || 0);
    if (resource429At > Number(conversationHealth.network_429_last_seen_at || 0)) {
      noteChatGptRateLimit(resource429At, "resource_timing");
    } else if (explicitChatGptRateLimitError()) {
      noteChatGptRateLimit(now, "visible_error");
    }
    if (Number(conversationHealth.network_backoff_until || 0) > now) {
      if (conversationHealth.page_health_state !== "rate_limited") {
        markConversationState({
          ...conversationHealth,
          page_health_state: "rate_limited",
          page_health_checked_at: now,
          page_health_high_since: null,
          page_health_reason: "http_429_backoff",
        });
      }
      // 429 never causes a retry/reload. Suppress the rest of this automatic
      // recovery cycle until the bounded backoff expires.
      return true;
    }

    const policy = BROWSER_PERFORMANCE.DEFAULT_PAGE_HEALTH_POLICY;
    if (!policy || now - lastPageHealthProbeAt < policy.minSampleWindowMs) return false;
    lastPageHealthProbeAt = now;

    const lastUserSubmitAt = Number(conversationHealth.last_user_submit_at || 0);
    const lastTurnEndAt = Number(conversationHealth.last_turn_end_at || 0);
    const lastAssistantProgressAt = Number(conversationHealth.last_assistant_progress_at || 0);
    const activeTurn = lastUserSubmitAt > 0 && lastTurnEndAt < lastUserSubmitAt;
    const lastActivityAt = Math.max(lastUserSubmitAt, lastTurnEndAt, lastAssistantProgressAt);
    const quiescentMs = Math.max(0, now - (lastActivityAt || pageHealthStartedAt));
    const stallBase = Math.max(lastAssistantProgressAt, lastUserSubmitAt);
    const stallMs = activeTurn && stallBase ? Math.max(0, now - stallBase) : 0;
    const uiReadyHigh = ui?.level === "high"
      && Number(ui.window_elapsed_ms || 0) >= policy.minSampleWindowMs;

    let serverSettled = false;
    if (activeTurn && stallMs >= policy.activeTurnStallMs && uiReadyHigh) {
      const server = await fetchChatGptConversationSnapshot();
      serverSettled = Boolean(server?.ok
        && server?.currentNodeRole === "assistant"
        && server?.finished === true);
    }

    const input = {
      ui,
      memory: browserMemorySnapshot(),
      activeTurn,
      serverSettled,
      stallMs,
      quiescentMs,
      highSince: Number(conversationHealth.page_health_high_since || 0),
      backoffUntil: Number(conversationHealth.network_backoff_until || 0),
      now,
    };
    let health = BROWSER_PERFORMANCE.classifyPageHealth(input, policy);
    let highSince = Number(conversationHealth.page_health_high_since || 0) || null;
    if (health.candidate && !highSince) {
      highSince = now;
      health = BROWSER_PERFORMANCE.classifyPageHealth({ ...input, highSince }, policy);
    } else if (!health.candidate) {
      highSince = null;
    }
    markConversationState({
      ...conversationHealth,
      page_health_state: health.state,
      page_health_checked_at: now,
      page_health_high_since: highSince,
      page_health_reason: health.reason || null,
    });
    if (health.action !== "reload") return false;

    const safety = recoverySafetySnapshot();
    // A server-settled assistant can leave a stale Stop button in the page.
    // Ignore that stale streaming bit only after the same-origin server probe
    // proves the assistant turn is already finished.
    const effectiveSafety = serverSettled ? { ...safety, streaming: false } : safety;
    const reloadReason = `page_health_${health.reason || "pressure"}`;
    if (RECOVERY_CONTROLLER.canReloadSafely(effectiveSafety)) {
      markConversationState({
        ...conversationHealth,
        reload_attempt: Number(conversationHealth.reload_attempt || 0) + 1,
        last_reload_at: now,
        reload_reason: reloadReason,
        page_health_state: "reload_pending",
        page_health_checked_at: now,
      });
      await reloadAfterPersistingConversationState();
      return true;
    }

    const lastReloadAt = Number(conversationHealth.last_reload_at || 0);
    const primaryReloadSpent = Number(conversationHealth.reload_attempt || 0)
      >= RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.maxReloadAttempts;
    // Level two is an escalation, never an alternative first action. If level
    // one was blocked for a live-safety reason, stay put rather than asking the
    // background worker to bypass that decision.
    if (!primaryReloadSpent || !lastReloadAt) return false;
    if (lastReloadAt && now - lastReloadAt < policy.backgroundEscalationDelayMs) return true;
    if (RECOVERY_CONTROLLER.canForceTabReloadSafely?.({
      ...effectiveSafety,
      backgroundReloadAttempts: Number(conversationHealth.page_health_background_reload_attempt || 0),
      lastBackgroundReloadAt: conversationHealth.page_health_last_background_reload_at || null,
      now,
    })) {
      markConversationState({
        ...conversationHealth,
        page_health_background_reload_attempt: Number(conversationHealth.page_health_background_reload_attempt || 0) + 1,
        page_health_last_background_reload_at: now,
        page_health_state: "background_reload_pending",
        page_health_checked_at: now,
        reload_reason: reloadReason,
      });
      // Consume the second-level reload budget durably before asking the MV3
      // service worker to reload this exact sender tab.
      if (!(await persistConversationHealth(conversationHealth))) return true;
      const forced = await sendBg({
        type: "h2w_force_tab_reload",
        convKey: ADAPTER.getConversationKey(),
        reason: reloadReason,
      });
      if (!forced?.ok) {
        markConversationState({
          ...conversationHealth,
          page_health_state: "background_reload_failed",
          page_health_checked_at: Date.now(),
        });
      }
      return true;
    }

    if (Number(conversationHealth.reload_attempt || 0) >= RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.maxReloadAttempts
      && Number(conversationHealth.page_health_background_reload_attempt || 0)
        >= RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.maxBackgroundReloadAttempts) {
      let exhausted = {
        ...conversationHealth,
        page_health_state: "exhausted",
        page_health_checked_at: now,
      };
      if (CONVERSATION_HEALTH?.markRolloverRecommended) {
        exhausted = CONVERSATION_HEALTH.markRolloverRecommended(exhausted, now);
      }
      markConversationState(exhausted);
      paintPageHud({});
    }
    return false;
  }

  async function maybeRecoverExplicitChatGptFailure() {
    if (!automationEnabled || ADAPTER.name !== "chatgpt" || !conversationHealth || !RECOVERY_CONTROLLER || !CONVERSATION_HEALTH) return false;
    const failure = explicitChatGptRecoverySignal();
    if (!failure) return false;

    const now = Date.now();
    if (lastWakeNorm === normText("继续") && now - lastWakeAt < 15000) return true;
    const turnAt = Number(
      conversationHealth.last_user_submit_at
      || conversationHealth.reply_started_at
      || 0,
    );
    const sameTurn = Number(conversationHealth.explicit_error_turn_at || 0) === turnAt
      && conversationHealth.explicit_error_kind === failure.kind;
    if (!sameTurn) {
      markConversationState({
        ...conversationHealth,
        explicit_error_kind: failure.kind,
        explicit_error_turn_at: turnAt,
        explicit_error_reload_attempt: 0,
        explicit_error_continue_attempt: 0,
        explicit_error_last_seen_at: now,
      });
    } else {
      markConversationState({ ...conversationHealth, explicit_error_last_seen_at: now });
    }

    const safety = recoverySafetySnapshot();
    if (safety.composerHasHumanText || safety.toolRunning || safety.permissionCardActive) return true;
    const reloadAttempts = Number(conversationHealth.explicit_error_reload_attempt || 0);
    if (reloadAttempts < 1) {
      // These banners are terminal transport states. Ignore only the stale
      // streaming/Stop affordance, but never overwrite a human draft or race a
      // live tool/permission action. The dedicated persisted budget bounds the
      // refresh to once for this exact failed turn.
      markConversationState(CONVERSATION_HEALTH.markReplySuspect(
        conversationHealth,
        failure.kind === "send_timeout" ? "chatgpt_send_timeout" : "chatgpt_disconnected",
      ));
      markConversationState({
        ...CONVERSATION_HEALTH.markReloadPending(conversationHealth),
        explicit_error_kind: failure.kind,
        explicit_error_turn_at: turnAt,
        explicit_error_reload_attempt: 1,
        explicit_error_last_seen_at: now,
        reload_reason: failure.kind === "send_timeout" ? "chatgpt_send_timeout" : "chatgpt_disconnected",
      });
      await wait(100);
      const reloading = RECOVERY_CONTROLLER.markReloaded(conversationHealth);
      markConversationState({
        ...reloading,
        explicit_error_kind: failure.kind,
        explicit_error_turn_at: turnAt,
        explicit_error_reload_attempt: 1,
        explicit_error_last_seen_at: now,
        reload_reason: failure.kind === "send_timeout" ? "chatgpt_send_timeout" : "chatgpt_disconnected",
      });
      await reloadAfterPersistingConversationState();
      return true;
    }

    if (Number(conversationHealth.explicit_error_continue_attempt || 0) >= 1) return true;
    if (safety.composerBusy || safety.streaming) return true;
    const armed = markConversationState({
      ...conversationHealth,
      explicit_error_continue_attempt: 1,
      explicit_error_last_seen_at: now,
    });
    if (!(await persistConversationHealth(armed))) {
      markConversationState({ ...conversationHealth, explicit_error_continue_attempt: 0 });
      return true;
    }
    const result = await performWake({
      template: "继续",
      autoAllow: false,
      recovery: true,
      requiredApps: currentHerdrRequiredApps(),
    });
    if (!result?.ok && result?.uncertain !== true) {
      markConversationState({ ...conversationHealth, explicit_error_continue_attempt: 0 });
      return true;
    }
    return true;
  }

  async function maybeRecoverExplicitThreadError() {
    if (!automationEnabled || ADAPTER.name !== "chatgpt" || !conversationHealth || !RECOVERY_CONTROLLER || !CONVERSATION_HEALTH) return false;
    const threadError = explicitChatGptThreadError();
    if (!threadError) return false;
    const safety = recoverySafetySnapshot();
    if (safety.composerBusy || safety.streaming || safety.toolRunning || safety.permissionCardActive) return true;

    const now = Date.now();
    const retryAttempts = Number(conversationHealth.thread_error_retry_attempt || 0);
    const refreshAttempts = Number(conversationHealth.thread_error_reload_attempt || 0);
    const server = await fetchChatGptConversationSnapshot();
    const serverHasCurrentAssistant = Boolean(server?.ok && server?.currentNodeRole === "assistant");
    markConversationState({ ...conversationHealth, thread_error_last_seen_at: now });

    // If the server already has assistant work for this turn, retrying can
    // duplicate tool work. Reload the page to reconcile the local view.
    if (serverHasCurrentAssistant) {
      if (refreshAttempts >= 1) return true;
      if (!RECOVERY_CONTROLLER.canReloadSafely(safety)) return true;
      markConversationState(CONVERSATION_HEALTH.markReloadPending({
        ...conversationHealth,
        thread_error_reload_attempt: refreshAttempts + 1,
        reload_reason: "thread_error_server_ahead",
      }));
      await wait(100);
      const reloading = RECOVERY_CONTROLLER.markReloaded(conversationHealth);
      markConversationState({
        ...reloading,
        thread_error_reload_attempt: refreshAttempts + 1,
        reload_reason: "thread_error_server_ahead",
      });
      await reloadAfterPersistingConversationState();
      return true;
    }

    // A successful snapshot with no assistant newer than the user submit is
    // enough evidence to use ChatGPT's own one-shot Retry button.
    if (server?.ok && retryAttempts < 1 && !threadError.retry.disabled) {
      markConversationState({
        ...conversationHealth,
        thread_error_retry_attempt: retryAttempts + 1,
        thread_error_last_seen_at: now,
      });
      // Persist the consumed Retry budget before invoking ChatGPT's native
      // action. A storage failure leaves the explicit error authoritative and
      // prevents a crash/reload from making a second Retry eligible.
      const retryStarted = await RECOVERY_CONTROLLER.runAfterDurablePersistence({
        persist: () => persistConversationHealth(conversationHealth),
        action: () => threadError.retry.click(),
        waitMs: 0,
      });
      if (!retryStarted) return true;
      const confirm = await confirmReplyStarted(RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.replyTimeoutMs);
      if (confirm?.replyStarted) {
        markConversationState(CONVERSATION_HEALTH.markReplyStarted(conversationHealth));
        return true;
      }
      const afterRetrySafety = recoverySafetySnapshot();
      if (refreshAttempts < 1 && RECOVERY_CONTROLLER.canReloadSafely(afterRetrySafety)) {
        markConversationState(CONVERSATION_HEALTH.markReloadPending({
          ...conversationHealth,
          thread_error_reload_attempt: refreshAttempts + 1,
          reload_reason: "thread_error_retry_timeout",
        }));
        await wait(100);
        const reloading = RECOVERY_CONTROLLER.markReloaded(conversationHealth);
        markConversationState({
          ...reloading,
          thread_error_reload_attempt: refreshAttempts + 1,
          reload_reason: "thread_error_retry_timeout",
        });
        await reloadAfterPersistingConversationState();
      }
      return true;
    }

    // If delivery cannot be verified, or Retry already failed once, a single
    // safety-gated reload is safer than blindly submitting a second user turn.
    if (refreshAttempts < 1 && RECOVERY_CONTROLLER.canReloadSafely(safety)) {
      const reloadReason = server?.ok ? "thread_error_retry_failed" : "thread_error_delivery_unknown";
      markConversationState(CONVERSATION_HEALTH.markReloadPending({
        ...conversationHealth,
        thread_error_reload_attempt: refreshAttempts + 1,
        reload_reason: reloadReason,
      }));
      await wait(100);
      const reloading = RECOVERY_CONTROLLER.markReloaded(conversationHealth);
      markConversationState({
        ...reloading,
        thread_error_reload_attempt: refreshAttempts + 1,
        reload_reason: reloadReason,
      });
      await reloadAfterPersistingConversationState();
      return true;
    }

    // Keep the explicit error authoritative. Do not fall through to a generic
    // recovery message that could create a second user turn.
    if (refreshAttempts >= 1
      && Date.now() - Number(conversationHealth.last_reload_at || 0) >= 10000) {
      markConversationState(CONVERSATION_HEALTH.markRolloverRecommended(conversationHealth));
      paintPageHud({});
    }
    return true;
  }

  async function maybeRefreshStaleView() {
    if (!automationEnabled || ADAPTER.name !== "chatgpt" || !conversationHealth || !RECOVERY_CONTROLLER) return false;
    const now = Date.now();
    if (now - lastFreshnessProbeAt < RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.freshnessProbeIntervalMs) return false;
    const lastConversationActivity = Math.max(
      Number(conversationHealth.last_user_submit_at || 0),
      Number(conversationHealth.last_assistant_progress_at || 0),
      Number(conversationHealth.last_turn_end_at || 0),
    );
    if (!lastConversationActivity || now - lastConversationActivity < RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.assistantStallMs) return false;
    if (!conversationHealth.last_user_submit_at || now - Number(conversationHealth.last_user_submit_at) > 10 * 60 * 1000) return false;
    lastFreshnessProbeAt = now;

    const dom = latestDomAssistantSnapshot();
    const server = await fetchChatGptConversationSnapshot();
    const freshness = RECOVERY_CONTROLLER.classifyViewFreshness({ dom, server, now });
    if (CONVERSATION_HEALTH?.markFreshness) {
      markConversationState(CONVERSATION_HEALTH.markFreshness(conversationHealth, {
        ...freshness,
        serverMessageId: server?.messageId || null,
        pageMessageId: dom?.messageId || null,
      }, now));
    }
    if (!["server_ahead", "server_stalled"].includes(freshness.state)) return false;
    const safety = recoverySafetySnapshot();
    if (safety.composerBusy || safety.toolRunning || safety.permissionCardActive) return false;
    if (freshness.state === "server_stalled" && safety.streaming
      && now - lastConversationActivity < RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.serverStallMs + 30000) return false;
    if (Number(conversationHealth.stale_refresh_attempt || 0) >= 1) return false;
    if (!RECOVERY_CONTROLLER.canReloadSafely({ ...safety, streaming: false })) return false;

    const signature = assistantSignature(dom.text);
    const pending = CONVERSATION_HEALTH.markReloadPending({
      ...conversationHealth,
      stale_refresh_attempt: Number(conversationHealth.stale_refresh_attempt || 0) + 1,
      reload_reason: "stale_view",
      assistant_signature_before_reload: signature,
    });
    markConversationState(pending);
    const reloading = RECOVERY_CONTROLLER.markReloaded(conversationHealth);
    markConversationState({ ...reloading, reload_reason: "stale_view", assistant_signature_before_reload: signature });
    await reloadAfterPersistingConversationState();
    return true;
  }

  function recoverySafetySnapshot() {
    const composerText = composerNorm();
    let permissionCardActive = false;
    try { permissionCardActive = Boolean(PERM?.findAllowAction?.(document)); } catch (_) {}
    return {
      composerBusy: wakeInFlight || Boolean(composerText),
      composerHasHumanText: Boolean(composerText && !isExtensionStaleComposer(composerText)),
      streaming: isComposerGenerating(),
      toolRunning: assistantToolsInProgress(),
      permissionCardActive,
      deliveryUnknown: false,
      mutationDeliveryUncertain: false,
      reloadAttempts: Number(conversationHealth?.reload_attempt || 0),
      lastReloadAt: conversationHealth?.last_reload_at || null,
      now: Date.now(),
    };
  }

  // Recovery probe authorization evidence. A probe is a new user turn, so the
  // policy only escalates on a proven terminal provider fact. A busy page, an
  // unreadable provider snapshot, and a still-open turn all fail closed here.
  async function observeRecoveryEvidence(record = conversationHealth) {
    if (typeof RECOVERY_CONTROLLER?.recoveryProbeAllowed !== "function") return null;
    // Gate the authenticated provider fetch before it happens. The 5s health
    // watch and the post-load reconcile both land here, and last_user_submit_at
    // survives markTurnEnded(), so a settled conversation used to keep fetching
    // the provider snapshot indefinitely. Only a pending, evidence-due reply is
    // fetched; an ended, Auto-off, or not-yet-due conversation stops here.
    if (typeof RECOVERY_CONTROLLER.shouldObserveRecoveryEvidence !== "function"
      || !RECOVERY_CONTROLLER.shouldObserveRecoveryEvidence(record, { automationEnabled, now: Date.now() })) {
      return null;
    }
    const safety = recoverySafetySnapshot();
    const dom = {
      streaming: safety.streaming,
      toolRunning: safety.toolRunning,
      composerBusy: safety.composerBusy,
      permissionCardActive: safety.permissionCardActive,
      assistantText: lastMessageByRole("assistant"),
    };
    if (safety.streaming || safety.toolRunning || safety.composerBusy || safety.permissionCardActive) {
      return { dom };
    }
    const server = await fetchChatGptConversationSnapshot().catch(() => ({ ok: false }));
    return { dom, server };
  }

  async function maybeSendRecoveryProbe(evidence = null) {
    if (!conversationHealth || !RECOVERY_CONTROLLER) return false;
    if (!automationEnabled) return false;
    if (!RECOVERY_CONTROLLER.shouldSendRecovery(
      conversationHealth,
      RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY,
      Date.now(),
      evidence,
    )) return false;
    const safety = recoverySafetySnapshot();
    if (safety.composerBusy || safety.streaming || safety.toolRunning || safety.permissionCardActive) return false;
    // Re-verify immediately before submitting. Other watchers (stale-view
    // refresh, explicit-error handling) run between the polling tick and this
    // point, and a probe is a new user turn that must never race live work.
    const live = await observeRecoveryEvidence(conversationHealth);
    if (!RECOVERY_CONTROLLER.recoveryProbeAllowed(live, conversationHealth.last_user_submit_at)) return false;
    const result = await performWake({
      template: hudLabels.recovery_probe_template,
      autoAllow: false,
      recovery: true,
      requiredApps: currentHerdrRequiredApps(),
    });
    if (!result?.ok) {
      if (result?.uncertain === true) {
        // The single submit already dispatched and could not be confirmed. Never
        // resend the same probe: treat it as sent so the reply/health watcher
        // decides the next step instead of creating a duplicate provider turn.
        markConversationState(RECOVERY_CONTROLLER.markRecoverySent(conversationHealth));
        paintPageHud({});
        return true;
      }
      return false;
    }
    markConversationState(RECOVERY_CONTROLLER.markRecoverySent(conversationHealth));
    paintPageHud({});
    const confirm = await confirmReplyStarted(RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.replyTimeoutMs);
    if (confirm?.replyStarted && CONVERSATION_HEALTH) {
      markConversationState(CONVERSATION_HEALTH.markReplyStarted(conversationHealth));
      paintPageHud({});
    }
    return true;
  }

  async function maybeReloadForRecovery() {
    if (!conversationHealth || !RECOVERY_CONTROLLER || !CONVERSATION_HEALTH) return false;
    if (!automationEnabled) return false;
    if (conversationHealth.state !== CONVERSATION_HEALTH.CONVERSATION_STATES.REPLY_SUSPECT) return false;
    if ((conversationHealth.recovery_attempt || 0) < RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.maxRecoveryAttempts) return false;
    const safety = recoverySafetySnapshot();
    if (!RECOVERY_CONTROLLER.canReloadSafely(safety)) return false;
    const signature = assistantSignature(lastMessageByRole("assistant"));
    markConversationState(CONVERSATION_HEALTH.markReloadPending(conversationHealth));
    await wait(100);
    const reloading = RECOVERY_CONTROLLER.markReloaded(conversationHealth);
    markConversationState({ ...reloading, assistant_signature_before_reload: signature });
    await reloadAfterPersistingConversationState();
    return true;
  }

  async function maybeEscalateContextRollover() {
    if (!CONTEXT_PRESSURE || !contextPressureRecord) return false;
    if (!automationEnabled) return false;
    const pressure = CONTEXT_PRESSURE.summarizeContextRecord(contextPressureRecord);
    const hud = await sendBg({ type: "h2w_page_hud", convKey: ADAPTER.getConversationKey() });
    if (!hud?.ok) return false;
    const safety = recoverySafetySnapshot();
    const should = CONTEXT_PRESSURE.shouldAutoRollover({
      pressure,
      runtimeHealth: safety.streaming || safety.toolRunning ? "working" : "healthy",
      canHandoff: hud.can_handoff,
      projectConversation: Boolean(hud.can_handoff),
      quiescent: !safety.composerBusy && !safety.streaming && !safety.toolRunning && !safety.permissionCardActive,
      deliveryUncertain: hud.handoff?.status === "seed_uncertain",
      mutationPending: hud.handoff?.status === "seed_submitting",
      handoffStatus: hud.handoff?.status,
      lastAutoAttemptAt: contextPressureRecord.last_auto_attempt_at,
    });
    if (!should) return false;
    contextPressureRecord = CONTEXT_PRESSURE.markAutoAttempt(contextPressureRecord, null, "context_pressure");
    await persistContextPressure(contextPressureRecord);
    const result = await sendBg({ type: "h2w_handoff_start", trigger: "context_pressure" });
    if (result?.ok) {
      contextPressureRecord = CONTEXT_PRESSURE.markRolloverCommitted(contextPressureRecord, result?.handoff?.id || null);
      await persistContextPressure(contextPressureRecord);
      paintPageHud({ hud, continuity: pressure });
      return true;
    }
    return false;
  }

  async function maybeEscalateRecoveryRollover() {
    if (!conversationHealth || !RECOVERY_CONTROLLER || !CONVERSATION_HEALTH) return false;
    if (!automationEnabled) return false;
    const exhaustedSuspect = conversationHealth.state === CONVERSATION_HEALTH.CONVERSATION_STATES.REPLY_SUSPECT
      && Number(conversationHealth.recovery_attempt || 0) >= RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.maxRecoveryAttempts
      && Number(conversationHealth.reload_attempt || 0) >= RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.maxReloadAttempts;
    if (conversationHealth.state !== CONVERSATION_HEALTH.CONVERSATION_STATES.RECOVERING && !exhaustedSuspect) return false;
    if (Date.now() - Number(conversationHealth.last_reload_at || 0) < 10000) return false;

    const assistantText = lastMessageByRole("assistant");
    const currentSignature = assistantSignature(assistantText);
    if (!isTurnInProgress() && assistantText && looksLikeSubstantiveReply(assistantText)
      && currentSignature !== conversationHealth.assistant_signature_before_reload) {
      markConversationState(CONVERSATION_HEALTH.markTurnEnded(conversationHealth));
      paintPageHud({});
      return true;
    }
    if (String(conversationHealth.reload_reason || "").startsWith("thread_error_")) {
      markConversationState(CONVERSATION_HEALTH.markRolloverRecommended(conversationHealth));
      paintPageHud({});
      return true;
    }
    if (conversationHealth.reload_reason === "stale_view" && Number(conversationHealth.stale_activation_attempt || 0) < 1) {
      const safety = recoverySafetySnapshot();
      if (safety.composerBusy || safety.streaming || safety.toolRunning || safety.permissionCardActive) return false;
      const result = await performWake({
        template: hudLabels.stale_view_activation_template,
        autoAllow: false,
        recovery: true,
        requiredApps: currentHerdrRequiredApps(),
      });
      if (!result?.ok && result?.uncertain !== true) return false;
      markConversationState(RECOVERY_CONTROLLER.markRecoverySent({
        ...conversationHealth,
        stale_activation_attempt: 1,
      }));
      paintPageHud({});
      const confirm = await confirmReplyStarted(RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.replyTimeoutMs);
      if (confirm?.replyStarted) {
        markConversationState(CONVERSATION_HEALTH.markReplyStarted(conversationHealth));
        paintPageHud({});
      }
      return true;
    }
    const safety = recoverySafetySnapshot();
    const hud = await sendBg({ type: "h2w_page_hud", convKey: ADAPTER.getConversationKey() });
    const tabReachable = Array.isArray(hud?.bindings)
      ? hud.bindings.every((binding) => binding?.execution_state?.reachable !== false)
      : true;
    if (!RECOVERY_CONTROLLER.canRolloverSafely(conversationHealth, { ...safety, tabReachable })) return false;
    if (!hud?.ok || !hud?.can_handoff) {
      markConversationState(CONVERSATION_HEALTH.markRolloverRecommended(conversationHealth));
      paintPageHud({ hud: hud?.ok ? hud : null });
      return false;
    }

    markConversationState(CONVERSATION_HEALTH.markRolloverRequired(conversationHealth));
    paintPageHud({ hud });
    const result = await sendBg({ type: "h2w_handoff_start", trigger: "recovery_exhausted" });
    if (!result?.ok) {
      markConversationState(CONVERSATION_HEALTH.markRolloverRecommended(conversationHealth));
      paintPageHud({ hud });
      return false;
    }
    return true;
  }

  async function reconcileConversationHealthAfterLoad() {
    if (ADAPTER.name === "chatgpt" && !chatGptConversationId()) return;
    const record = await ensureConversationHealth();
    if (!record || !RECOVERY_CONTROLLER) return;
    const evidence = await observeRecoveryEvidence(record);
    const suspect = RECOVERY_CONTROLLER.classifyReplyTimeout(
      record,
      Date.now(),
      RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.replyTimeoutMs,
      evidence,
    );
    if (suspect !== record) markConversationState(suspect);
    await maybeEscalateRecoveryRollover();
  }

  function startConversationHealthWatch() {
    let healthCheckInFlight = false;
    setInterval(() => {
      if (document.hidden) return;
      if (ADAPTER.name === "chatgpt" && !chatGptConversationId()) return;
      if (healthCheckInFlight || !conversationHealth || !RECOVERY_CONTROLLER) return;
      healthCheckInFlight = true;
      void (async () => {
        // Refresh the effective automation state before every recovery cycle.
        // A saved Auto-on preference must fail closed as soon as the local
        // Herdr runtime becomes unreachable.
        await refreshAutomationState();
        if (await maybeRecoverPageHealth()) return;
        if (await maybeRecoverExplicitChatGptFailure()) return;
        if (await maybeRecoverExplicitThreadError()) return;
        const evidence = await observeRecoveryEvidence();
        const next = RECOVERY_CONTROLLER.classifyReplyTimeout(
          conversationHealth,
          Date.now(),
          RECOVERY_CONTROLLER.DEFAULT_RECOVERY_POLICY.replyTimeoutMs,
          evidence,
        );
        if (next !== conversationHealth) markConversationState(next);
        if (await maybeRefreshStaleView()) return;
        if (await maybeSendRecoveryProbe(evidence)) return;
        if (await maybeReloadForRecovery()) return;
        if (await maybeEscalateContextRollover()) return;
        await maybeEscalateRecoveryRollover();
      })().finally(() => { healthCheckInFlight = false; });
    }, 5000);
  }

  function ensureWakeWatchersMounted() {
    if (wakeWatchersMounted) return;
    wakeWatchersMounted = true;
    startConversationRouteWatch();
    // ChatGPT Connector permission cards can appear outside wake-up, so watch continuously.
    syncAutomationPermissionWatch();
    // The operational HUD is shared by ChatGPT and the JSON-bridge sites.
    // ChatGPT-only idle/recovery watchers remain scoped to ChatGPT below.
    if (usesOperationalHud()) {
      startPageHud();
    }
  }

  async function runDeferredExperimentalWakeStartup(siteEpoch) {
    if (!runtimeAlive() || wakeStartupCompleted || wakeStartupInFlightEpoch === siteEpoch || !isExperimentalSiteEpochCurrent(siteEpoch)) {
      return;
    }
    wakeStartupInFlightEpoch = siteEpoch;
    wakeStartupRunSeq += 1;
    try {
      try { document.documentElement?.setAttribute(QUEUED_INSERT_OWNER_ATTR, queuedInsertOwnerId); } catch (_) {}
      try {
        chrome.runtime.sendMessage({
          type: "h2w_hello",
          version: H2W_CONTENT_VERSION,
          registrationInstanceId,
          documentGeneration: registrationDocumentGeneration,
        });
      } catch (e) {}
      installBfcacheLifecycleListeners();
      await refreshAutomationState();
      if (!isExperimentalSiteEpochCurrent(siteEpoch)) return;
      await registerCurrentConversation("startup");
      if (!isExperimentalSiteEpochCurrent(siteEpoch)) return;
      await reconcileConversationHealthAfterLoad();
      if (!isExperimentalSiteEpochCurrent(siteEpoch)) return;
      wakeStartupCompleted = true;
      ensureWakeWatchersMounted();
    } finally {
      if (wakeStartupInFlightEpoch === siteEpoch) {
        wakeStartupInFlightEpoch = null;
      }
    }
  }

  wakeBodyInitialized = true;

  (async () => {
    if (!runtimeAlive()) return;
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) return;
    const startupEpoch = typeof currentExperimentalSiteEpoch === "function"
      ? currentExperimentalSiteEpoch()
      : null;
    if (typeof wakeStartupCompleted !== "undefined" && wakeStartupCompleted) return;
    if (typeof wakeStartupInFlightEpoch !== "undefined") {
      if (wakeStartupInFlightEpoch === startupEpoch) return;
      wakeStartupInFlightEpoch = startupEpoch;
    }
    if (typeof wakeStartupRunSeq === "number") wakeStartupRunSeq += 1;
    try {
      try {
        chrome.runtime.sendMessage({
          type: "h2w_hello",
          version: H2W_CONTENT_VERSION,
          registrationInstanceId,
          documentGeneration: registrationDocumentGeneration,
        });
      } catch (e) {}
      installBfcacheLifecycleListeners();
      await refreshAutomationState();
      if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(startupEpoch)) return;
      await registerCurrentConversation("startup");
      if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(startupEpoch)) return;
      await reconcileConversationHealthAfterLoad();
      if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(startupEpoch)) return;
      if (typeof wakeStartupCompleted !== "undefined") wakeStartupCompleted = true;
      if (typeof wakeWatchersMounted !== "undefined") wakeWatchersMounted = true;
      startConversationRouteWatch();
      // ChatGPT Connector permission cards can appear outside wake-up, so watch continuously.
      syncAutomationPermissionWatch();
      // The operational HUD is shared by ChatGPT and the JSON-bridge sites.
      // ChatGPT-only idle/recovery watchers remain scoped to ChatGPT below.
      if (usesOperationalHud()) {
        startPageHud();
      }
      // Talk-without-tools: watch turn boundaries and ask background to check MCP activity.
      if (ADAPTER.name === "chatgpt") {
        startIdleNudgeWatch();
        startConversationHealthWatch();
        if (!isTurnInProgress()) {
          try {
            chrome.runtime.sendMessage({
              type: "h2w_durable_archive_ready",
              convKey: ADAPTER.getConversationKey(),
              trigger: "startup-idle",
            });
          } catch (_) {}
        }
        // Resume a self-archive persisted before a page reload.
        if (readPendingSelfArchives().length > 0) schedulePendingSelfArchiveDrain();
      }
    } finally {
      if (typeof wakeStartupInFlightEpoch !== "undefined" && wakeStartupInFlightEpoch === startupEpoch) {
        wakeStartupInFlightEpoch = null;
      }
    }
  })();

  // ---- Idle nudge: zero openai-mcp tools/call on an action/claim turn ----
  function startIdleNudgeWatch() {
    let generating = false;
    let sawGrowth = false;
    let startedAt = 0;
    let userTextAtStart = "";
    let userMentionsAtStart = [];
    // Module-level latest-turn cache is authoritative while this watcher runs.
    latestTurnCacheActive = true;
    const roleSnapshot = (role) => {
      const el = latestTurnForRole(role);
      const sample = sampleLatestMessageText(el, { modelVisibleUser: role === "user" });
      const appMentions = Array.isArray(sample.app_mentions) ? sample.app_mentions : [];
      let sourceTurnText = "";
      if (role === "user" && appMentions.some(isHerdrAppMention)) {
        sourceTurnText = String(sampleLatestMessageText(el, {
          modelVisibleUser: true,
          omitAppMention: isHerdrAppMention,
        }).text || "").trim();
      }
      return {
        count: role === "user" ? latestTurns.userCount : latestTurns.assistantCount,
        text: sample.text,
        totalChars: sample.total_chars,
        truncated: sample.truncated,
        appMentions,
        sourceTurnText,
      };
    };
    const initialUser = roleSnapshot("user");
    const initialAssistant = roleSnapshot("assistant");
    let lastUserSignature = assistantSignature(initialUser.text);
    let lastUserCount = initialUser.count;
    let settleTimer = null;
    let lastReportedEnd = 0;
    let lastReportedTurnKey = "";
    const artifactCaptureTurnKeys = new Set();
    let lastStartedJournalKey = "";
    let lastNoBubbleLoggedSubmitAt = 0;
    let lastAsstLen = initialAssistant.totalChars;
    let lastAsstSignature = assistantSignature(initialAssistant.text);
    let lastAsstCount = initialAssistant.count;
    let stableRounds = 0;
    let observedSubmitAt = Number(conversationHealth?.last_user_submit_at || 0);
    let serverSettleInFlight = false;
    let lastServerSettleProbeAt = 0;
    let wasStopping = false;
    const serverSettleFallbackMs = Number(
      RECOVERY_CONTROLLER?.DEFAULT_RECOVERY_POLICY?.freshnessProbeIntervalMs || 15000,
    );

    const hasPendingReply = conversationHasPendingReply;

    const syncPendingSubmitAnchor = () => {
      const submitAt = Number(conversationHealth?.last_user_submit_at || 0);
      if (submitAt > observedSubmitAt) {
        observedSubmitAt = submitAt;
        startedAt = submitAt;
        userTextAtStart = "";
        userMentionsAtStart = [];
        lastReportedTurnKey = "";
      }
      return submitAt;
    };

    const pendingUserTextHint = () => {
      const submitAt = syncPendingSubmitAnchor();
      if (userTextAtStart) return normText(userTextAtStart);
      if (lastWakeNorm && submitAt > 0 && Math.abs(Number(lastWakeAt || 0) - submitAt) <= 10000) {
        return normText(lastWakeNorm);
      }
      return "";
    };

    const scheduleServerSettledImageCapture = (server) => {
      const conversationId = chatGptConversationId();
      const submitAt = syncPendingSubmitAnchor();
      const key = CORE.settledImageCaptureKey({
        adapterName: ADAPTER.name,
        conversationId,
        pending: hasPendingReply(),
        submitAt,
        server,
      });
      if (!key || artifactCaptureTurnKeys.has(key)) return false;
      if (artifactCaptureTurnKeys.size >= 64) artifactCaptureTurnKeys.clear();
      artifactCaptureTurnKeys.add(key);
      void captureChatGptTurnImagesWithRetry(conversationId, server.imageFileIds).then((result) => {
        if (result?.ok) console.log("[h2w] captured ChatGPT image artifact for settled turn");
      });
      return true;
    };

    // Whether the latest user bubble is the message just submitted (#754).
    // The composer chip and the accepted bubble chip can render one App
    // mention differently (`@<app-mention-name>` vs the chip label), so the
    // check also accepts both texts once every App mention seen on either
    // side is removed. Plain text keeps the exact 160-char containment check.
    const pendingUserTextMatches = (expectedUser, bubbleText, bubbleMentions = []) => {
      const mentions = [...userMentionsAtStart, ...(Array.isArray(bubbleMentions) ? bubbleMentions : [])];
      if (typeof BROWSER_PERFORMANCE?.sourceTurnTextConfirmsPending === "function") {
        return BROWSER_PERFORMANCE.sourceTurnTextConfirmsPending(expectedUser, bubbleText, mentions);
      }
      return Boolean(expectedUser && bubbleText)
        && (bubbleText.includes(expectedUser.slice(0, 160)) || expectedUser.includes(bubbleText.slice(0, 160)));
    };

    const noteTrustedManualSubmit = () => {
      const composerSample = composerModelVisibleSample();
      const text = composerSample.text;
      if (!text || !CONVERSATION_HEALTH || !conversationHealth) {
        const reason = !text ? "empty composer text"
          : (!CONVERSATION_HEALTH ? "conversation health unavailable" : "empty conversationHealth");
        console.debug(`[h2w] source turn capture skipped: ${reason}`);
        return;
      }
      const at = Date.now();
      markConversationState(CONVERSATION_HEALTH.markReplyWaiting(conversationHealth, at));
      observedSubmitAt = at;
      startedAt = at;
      userTextAtStart = text;
      userMentionsAtStart = composerSample.mentions.slice(0, 16);
      lastReportedTurnKey = "";
    };

    document.addEventListener("click", (event) => {
      if (!event.isTrusted) return;
      const button = event.target?.closest?.("button, [role=button]");
      if (button && isSendButton(button)) noteTrustedManualSubmit();
    }, true);
    document.addEventListener("keydown", (event) => {
      if (!event.isTrusted || event.key !== "Enter" || event.shiftKey || event.isComposing) return;
      const input = ADAPTER.getInputEl();
      if (!input) {
        console.debug("[h2w] source turn capture skipped: no input el");
        return;
      }
      const target = event.target;
      if (target !== input && !input.contains?.(target)) return;
      noteTrustedManualSubmit();
    }, true);

    const reportTurnEnded = (assistantText, endedAt, { userText = "", serverConfirmed = false } = {}) => {
      const normalizedAssistant = String(assistantText || "").trim();
      if (!hasPendingReply()) return false;
      const submitAt = syncPendingSubmitAnchor();
      if (!normalizedAssistant || !looksLikeSubstantiveReply(normalizedAssistant)) return false;
      const turnKey = `${submitAt || startedAt || 0}:${assistantSignature(normalizedAssistant)}`;
      if (turnKey === lastReportedTurnKey) return false;
      if (!serverConfirmed && endedAt - lastReportedEnd < 3000) return false;
      if (!serverConfirmed && isTurnInProgress()) return false;
      const baselineSessionRef = typeof registeredBrowserSessionRef === "string" && registeredBrowserSessionRef
        ? registeredBrowserSessionRef
        : null;
      const baselineGeneration = Number.isSafeInteger(registeredBrowserGeneration)
        ? registeredBrowserGeneration
        : null;
      const baselineConvKey = typeof ADAPTER?.getConversationKey === "function"
        ? ADAPTER.getConversationKey()
        : null;
      const baselineConversationId = typeof chatGptConversationId === "function"
        ? (chatGptConversationId() || null)
        : null;
      lastReportedEnd = endedAt;
      lastReportedTurnKey = turnKey;
      markObservedTurnEnded(endedAt);
      const effectiveUserText = normText(userText || pendingUserTextHint() || lastMessageByRole("user"));
      const payload = {
        type: "h2w_turn_ended",
        convKey: baselineConvKey,
        ...(baselineConversationId ? { conversation_id: baselineConversationId } : {}),
        ...(baselineSessionRef ? { session_ref: baselineSessionRef } : {}),
        startedAt: startedAt || submitAt,
        endedAt,
        userText: effectiveUserText,
        assistantText: normalizedAssistant,
      };
      void (async function dispatchVerifiedTurnEnded() {
        if (typeof verifyBrowserSettlementAccount === "function"
            && (baselineSessionRef || (typeof registeredAccountNativeIdentity !== "undefined" && registeredAccountNativeIdentity))
            && (typeof ADAPTER?.getAccountObservation === "function" || typeof ADAPTER?.getAccountNativeIdentity === "function")) {
          const check = await verifyBrowserSettlementAccount({
            sessionRef: baselineSessionRef,
            registrationGeneration: baselineGeneration,
            convKey: baselineConvKey,
            requireSessionRef: Boolean(baselineSessionRef),
          });
          if (!check.ok) {
            hudPending = false;
            return;
          }
        }
        console.log("[h2w] turn ended; updating continuity pressure and asking idle-nudge check");
        // Reuse the just-settled user/assistant turn instead of rescanning the
        // full conversation DOM; the full-history scan still runs on route change.
        void updateContextPressureFromSettledTurns(
          effectiveUserText,
          normalizedAssistant,
          serverConfirmed
            ? { userEl: null, assistantEl: null }
            : { userEl: latestTurnForRole("user"), assistantEl: latestTurnForRole("assistant") },
        ).then((pressure) => {
          if (pressure) paintPageHud({ continuity: pressure });
        });
        paintPageHud({ pending: true });
        void maybeCaptureChatGptTurnImages();
        sendBg(payload).then((r) => {
          console.log("[h2w] idle-nudge result:", r);
          hudPending = false;
          void refreshPageHud();
        });
      })();
      return true;
    };

    const serverSnapshotMatchesPendingTurn = (server) => {
      if (!hasPendingReply() || !server?.ok) return false;
      if (server.finished !== true || !server.messageId) return false;
      const submitAt = syncPendingSubmitAnchor();
      const expectedUser = pendingUserTextHint();
      const serverUser = normText(server.userText || "");
      if (expectedUser && serverUser) {
        const expectedPrefix = expectedUser.slice(0, 160);
        const serverPrefix = serverUser.slice(0, 160);
        if (!serverUser.includes(expectedPrefix) && !expectedUser.includes(serverPrefix)) return false;
      }
      const userCreatedAt = Number(server.userCreatedAt || 0);
      const assistantCreatedAt = Number(server.createdAt || server.updatedAt || 0);
      const clockSkewMs = 15000;
      if (userCreatedAt > 0 && userCreatedAt < submitAt - clockSkewMs) return false;
      if (!expectedUser && userCreatedAt <= 0 && assistantCreatedAt > 0
        && assistantCreatedAt < submitAt - clockSkewMs) return false;
      if (!expectedUser && !serverUser && userCreatedAt <= 0 && assistantCreatedAt <= 0) return false;
      return true;
    };

    const maybeReportServerSettledTurn = async (reason, { force = false } = {}) => {
      if (!automationEnabled || document.hidden || !hasPendingReply()) {
        return { checked: false, reported: false };
      }
      const now = Date.now();
      if (serverSettleInFlight) return { checked: false, reported: false };
      if (!force && now - lastServerSettleProbeAt < serverSettleFallbackMs) {
        return { checked: false, reported: false };
      }
      serverSettleInFlight = true;
      lastServerSettleProbeAt = now;
      try {
        const server = await fetchChatGptConversationSnapshot();
        if (!server?.ok) return { checked: false, reported: false };
        if (!serverSnapshotMatchesPendingTurn(server)) return { checked: true, reported: false };
        const endedAt = Date.now();
        const captureScheduled = scheduleServerSettledImageCapture(server);
        const reported = reportTurnEnded(server.text, endedAt, {
          userText: server.userText || "",
          serverConfirmed: true,
        });
        if (reported) console.log(`[h2w] turn ended from ChatGPT server snapshot (${reason})`);
        if (!reported && captureScheduled) {
          // Image-only turns have no substantive assistant text, so they must
          // not emit h2w_turn_ended / continuity / idle-nudge side effects.
          // The server-confirmed finished image turn is nevertheless complete
          // for recovery health, while its bounded capture sequence continues.
          markObservedTurnEnded(endedAt);
          hudPending = false;
          void refreshPageHud();
          console.log(`[h2w] image-only turn settled from ChatGPT server snapshot (${reason})`);
        }
        return { checked: true, reported, captureScheduled };
      } finally {
        serverSettleInFlight = false;
      }
    };

    // #846: capture the confirmed source turn for the message this tab just
    // submitted. Extracted from the visible sampler so a background/owned tab
    // (hidden document, no visible ticks) can still record the exact turn herdr
    // submitted for it. Acceptance is unchanged and still fail-closed: the
    // latest user bubble must match the fresh pending-submit anchor's exact
    // text, and one submit anchor is reported at most once.
    const maybeCaptureSourceTurn = () => {
      if (!chatGptConversationId()) return false;
      syncPendingSubmitAnchor();
      const currentUser = roleSnapshot("user");
      const currentUserText = currentUser.text;
      const currentUserSignature = assistantSignature(currentUserText);
      const currentUserCount = currentUser.count;
      if (!currentUserText) {
        const pendingSubmitAt = Number(conversationHealth?.last_user_submit_at || 0);
        if (pendingSubmitAt > 0 && Date.now() - pendingSubmitAt <= 30000
          && pendingSubmitAt !== lastNoBubbleLoggedSubmitAt) {
          lastNoBubbleLoggedSubmitAt = pendingSubmitAt;
          console.debug(`[h2w] source turn capture skipped: no user bubble (count=${currentUserCount})`);
        }
      }
      const userChanged = currentUserText && (currentUserSignature !== lastUserSignature || currentUserCount > lastUserCount);
      if (!userChanged) return false;
      // ChatGPT virtualizes old turns while scrolling. A mounted user node
      // changing is not sufficient evidence by itself. Pair it with the fresh
      // pending-submit anchor and exact composer/extension text before
      // persisting the user intent. The accepted user message may already have
      // finished generating before this watcher tick, so reply-pending is not
      // part of the acceptance proof.
      const submitAt = syncPendingSubmitAnchor();
      const expectedUser = pendingUserTextHint();
      const comparableCurrentUser = normText(currentUserText);
      const confirmedPendingUser = submitAt > 0
        && Date.now() - submitAt <= 30000
        && expectedUser
        && pendingUserTextMatches(expectedUser, comparableCurrentUser, currentUser.appMentions);
      const journalKey = `${submitAt}`;
      if (!confirmedPendingUser && submitAt > 0 && journalKey !== lastStartedJournalKey) {
        const reason = Date.now() - submitAt > 30000 ? "stale submit anchor"
          : (!expectedUser ? "no expected user text" : "text mismatch");
        console.debug(`[h2w] source turn capture skipped: ${reason} (expected_len=${expectedUser.length}, bubble_len=${comparableCurrentUser.length})`);
      }
      if (confirmedPendingUser && journalKey !== lastStartedJournalKey) {
        lastStartedJournalKey = journalKey;
        const sessionRef = typeof registeredBrowserSessionRef === "string" && registeredBrowserSessionRef
          ? registeredBrowserSessionRef
          : null;
        void sendBg({
          type: "h2w_turn_started",
          convKey: ADAPTER.getConversationKey(),
          ...(sessionRef ? { session_ref: sessionRef } : {}),
          startedAt: submitAt,
          userText: currentUser.sourceTurnText || currentUserText,
        });
      }
      lastUserSignature = currentUserSignature;
      lastUserCount = currentUserCount;
      return confirmedPendingUser;
    };

    // #846: hidden tabs are how herdr opens and drives its own conversations
    // (created worker tabs, owned background tabs), so their first submitted
    // turn used to be invisible to the runtime: no `h2w_turn_started`, no
    // `source_turn.observe`, and a WebChat dispatch of that conversation stayed
    // `source_turn_not_found`. Capture only the confirmed source turn, and only
    // while one fresh pending-submit anchor exists: the hidden MutationObserver
    // never marks the latest-turn cache dirty, so re-discover it here, and do no
    // DOM work at all when there is no fresh anchor or the anchor was already
    // reported. Assistant growth, settle detection, HUD, images and idle nudges
    // remain visible-only.
    const maybeCaptureHiddenSourceTurn = () => {
      const submitAt = Number(conversationHealth?.last_user_submit_at || 0);
      if (!(submitAt > 0) || Date.now() - submitAt > 30000) return false;
      if (`${submitAt}` === lastStartedJournalKey) return false;
      markLatestTurnsDirty();
      return maybeCaptureSourceTurn();
    };

    const onTick = () => {
      if (document.hidden) return;
      uiPressure?.recordTick();
      if (!chatGptConversationId()) {
        generating = false;
        sawGrowth = false;
        stableRounds = 0;
        // Rehydrate when an SPA route changes into a conversation.
        markLatestTurnsDirty();
        if (settleTimer) { clearInterval(settleTimer); settleTimer = null; }
        return;
      }
      maybeCaptureSourceTurn();
      const stopping = isComposerGenerating();
      const stoppingEnded = wasStopping && !stopping;
      wasStopping = stopping;
      const currentAssistant = roleSnapshot("assistant");
      const assistantText = currentAssistant.text;
      const curLen = currentAssistant.totalChars;
      const curSignature = assistantSignature(assistantText);
      const curCount = currentAssistant.count;
      const assistantChanged = curLen > 0 && (curSignature !== lastAsstSignature || curCount > lastAsstCount);
      const pendingReply = hasPendingReply();

      if (stoppingEnded && pendingReply) {
        void maybeReportServerSettledTurn("composer_stopped", { force: true });
      } else if (pendingReply && !stopping
        && Date.now() - lastServerSettleProbeAt >= serverSettleFallbackMs) {
        // This bounded fallback covers virtualized/off-viewport latest turns
        // even when ChatGPT's Stop button transition was missed.
        void maybeReportServerSettledTurn("pending_fallback");
      }

      if (stopping || (pendingReply && (assistantChanged || curLen > lastAsstLen))) {
        if (pendingReply && curLen > 0 && (assistantChanged || curLen > lastAsstLen)) markAssistantProgressIfActive();
        if (!generating) {
          generating = true;
          sawGrowth = assistantChanged || curLen > lastAsstLen || stopping;
          if (!startedAt) startedAt = Number(conversationHealth?.last_user_submit_at || Date.now());
          if (settleTimer) { clearInterval(settleTimer); settleTimer = null; }
          stableRounds = 0;
          console.log("[h2w] turn start (streaming/stop/growth)");
        }
        if (curLen > lastAsstLen) sawGrowth = true;
        stableRounds = 0;
        lastAsstLen = curLen;
        lastAsstSignature = curSignature;
        lastAsstCount = curCount;
        return;
      }

      if (generating && sawGrowth && curLen > 0) {
        if (curLen === lastAsstLen) stableRounds += 1;
        else { stableRounds = 0; lastAsstLen = curLen; }
        if (stableRounds < 2) return; // ~1.6s stable after growth
        generating = false;
        sawGrowth = false;
        stableRounds = 0;
        if (settleTimer) { clearInterval(settleTimer); settleTimer = null; }
        // Extra debounce for DOM settle
        settleTimer = setInterval(() => {
          if (isTurnInProgress()) {
            clearInterval(settleTimer);
            settleTimer = null;
            generating = true;
            sawGrowth = true;
            stableRounds = 0;
            return;
          }
          const cur = roleSnapshot("assistant");
          if (cur.totalChars === lastAsstLen) stableRounds += 1;
          else { lastAsstLen = cur.totalChars; stableRounds = 0; }
          if (stableRounds < 2) return;
          clearInterval(settleTimer);
          settleTimer = null;
          void maybeReportServerSettledTurn("dom_stable", { force: true });
        }, 800);
      }
      lastAsstLen = curLen;
      lastAsstSignature = curSignature;
      lastAsstCount = curCount;
    };

    const tickScheduler = BROWSER_PERFORMANCE?.createCoalescedScheduler
      ? BROWSER_PERFORMANCE.createCoalescedScheduler(onTick, {
          minIntervalMs: BROWSER_PERFORMANCE.DEFAULT_MUTATION_COALESCE_MS,
          isSuspended: () => document.hidden,
        })
      : null;
    let lastIntervalAt = Date.now();
    // Suspends while the tab is hidden and idle (#1039); a resumed interval
    // restarts the drift baseline so the suspension gap is not read as drift.
    mountHiddenIdleInterval(() => {
      const scheduledAt = Date.now();
      if (document.hidden) {
        lastIntervalAt = scheduledAt;
        maybeCaptureHiddenSourceTurn();
        return;
      }
      const driftMs = scheduledAt - lastIntervalAt - 800;
      lastIntervalAt = scheduledAt;
      // Timer drift is the sampler-fidelity fallback signal (throttled timers,
      // contended main thread); the floor ignores natural scheduling jitter.
      if (driftMs >= UI_TICK_DRIFT_FLOOR_MS) uiPressure?.recordTimerDrift(driftMs);
      if (tickScheduler) tickScheduler.schedule();
      else onTick();
    }, 800, { onResume: () => { lastIntervalAt = Date.now(); } });
    try {
      const mo = new MutationObserver((records) => {
        if (document.hidden) return;
        uiPressure?.recordMutation();
        const ignoredChurn = BROWSER_PERFORMANCE?.mutationRecordsAreIgnoredChurn
          ? BROWSER_PERFORMANCE.mutationRecordsAreIgnoredChurn(records)
          : false;
        if (ignoredChurn) return;
        const turnCacheMayBeStale = BROWSER_PERFORMANCE?.mutationTouchesConversationTurns
          ? BROWSER_PERFORMANCE.mutationTouchesConversationTurns(records)
          : true;
        if (turnCacheMayBeStale) markLatestTurnsDirty();
        if (tickScheduler) tickScheduler.schedule();
        else onTick();
      });
      // Structural changes are enough for low-latency turn detection and mark
      // the latest-turn cache dirty (one rediscovery on the next tick). Streaming
      // character updates are sampled by the bounded scheduler instead of
      // synchronously rescanning the full conversation on every token.
      mo.observe(document.documentElement, { childList: true, subtree: true });
      document.addEventListener("visibilitychange", () => {
        if (document.hidden) return;
        // The page can mutate while hidden; rehydrate the latest-turn cache on
        // the first visible tick instead of trusting stale element references.
        markLatestTurnsDirty();
        if (tickScheduler) tickScheduler.flush();
        else onTick();
      });
      // Optional Long Tasks observation feeds the meter's informational fields
      // only; nothing in the watcher depends on it.
      if (typeof PerformanceObserver === "function" && uiPressure) {
        const longTasks = new PerformanceObserver((list) => {
          if (document.hidden) return;
          for (const entry of list.getEntries()) uiPressure.recordLongTask(entry.duration);
        });
        longTasks.observe({ type: "longtask", buffered: false });
        const resources = new PerformanceObserver((list) => {
          if (document.hidden) return;
          for (const entry of list.getEntries()) {
            if (Number(entry?.responseStatus || 0) === 429) {
              uiPressure.recordHttpStatus(429, Date.now());
            }
          }
        });
        resources.observe({ type: "resource", buffered: false });
      }
    } catch (e) {}
  }

  // ---- Compact in-page HUD ----
  // The HUD is intentionally a single high-frequency status/action bar.
  // Binding and workstation detail live only in the Side Panel; timing/model
  // configuration lives only in Options. Do not reintroduce a HUD drawer.
  const HUD_ID = "h2w-page-hud";
  let hudPending = false;
  let hudCache = null;
  let hudEls = null;
  let hudActionBusy = false;
  let lastAutoFeedbackKey = "";
  let nativeConversationTitle = "";
  let renderedHerdrTitle = "";
  let titleSnapshot = null;
  let titleObserver = null;
  const HERDR_STATUS_FAVICON_ATTR = "data-herdr-status-favicon";

  function cleanConversationTitle(value) {
    return normText(value)
      .replace(/\s+[-–—|]\s+(ChatGPT|Claude|DeepSeek|Z\.AI)$/i, "")
      .trim();
  }

  function captureNativeConversationTitle() {
    const current = normText(document.title);
    if (!current || current === renderedHerdrTitle) return;
    nativeConversationTitle = cleanConversationTitle(current) || current;
  }

  function tabStatusEmoji(hud, state) {
    const health = String(conversationHealth?.state || "");
    const continuity = String(hud?.continuity?.state || "");
    const handoff = String(hud?.handoff?.status || "");
    const bindings = Array.isArray(hud?.bindings) ? hud.bindings : [];
    const workspaceWorking = state === "working"
      || bindings.some((binding) => binding?.status === "working" || Number(binding?.working_count) > 0);

    // The favicon answers a human question: "what needs my attention here?"
    // It deliberately does not expose the internal state-machine labels.
    if (isComposerGenerating() || health === "reply_waiting") return "⏳";
    if (state === "offline" || state === "failed" || health === "failed" || handoff === "failed") return "🔴";
    if (workspaceWorking) return "⚙️";
    if (["summary_requested", "summary_ready", "target_opening", "seed_submitting"].includes(handoff)
      || ["recovery_message_sent", "reload_pending", "recovering"].includes(health)
      || continuity === "handoff_prepare") return "🔄";
    if (health === "rollover_required" || ["high_risk", "rollover_required"].includes(continuity)) return "🚨";
    if (continuity === "context_warning") return "🧠";
    if (state === "blocked" || ["reply_suspect", "rollover_recommended"].includes(health)
      || continuity === "rollover_recommended" || handoff === "seed_uncertain") return "⚠️";
    if (ADAPTER.name === "chatgpt" && !chatGptConversationId()) return "🆕";
    if (state === "done") return "👀";
    if (state === "idle") return "💤";
    return "⚪";
  }

  function statusFaviconHref(status) {
    const emoji = normText(status) || "⚪";
    const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><text x="16" y="24" text-anchor="middle" font-size="24">${emoji}</text></svg>`;
    return `data:image/svg+xml,${encodeURIComponent(svg)}`;
  }

  function syncDocumentFavicon(hud, state) {
    const head = document.head || document.documentElement;
    if (!head) return;
    let icon = head.querySelector(`link[${HERDR_STATUS_FAVICON_ATTR}="true"]`);
    if (!icon) {
      icon = document.createElement("link");
      icon.setAttribute("rel", "icon");
      icon.setAttribute("type", "image/svg+xml");
      icon.setAttribute(HERDR_STATUS_FAVICON_ATTR, "true");
      head.appendChild(icon);
    }
    const href = statusFaviconHref(tabStatusEmoji(hud, state));
    if (icon.getAttribute("href") !== href) icon.setAttribute("href", href);
  }

  function syncDocumentTitle(hud, state) {
    captureNativeConversationTitle();
    const bound = hud?.bound === true;
    titleSnapshot = bound ? { hud, state } : null;
    syncDocumentFavicon(hud, state);
    if (!bound) {
      const wasHerdrTitle = Boolean(renderedHerdrTitle) && normText(document.title) === renderedHerdrTitle;
      const originalTitle = nativeConversationTitle;
      renderedHerdrTitle = "";
      if (wasHerdrTitle && originalTitle && document.title !== originalTitle) {
        document.title = originalTitle;
      }
      return;
    }
    const project = chatGptDomProjectTitle()
      || hud?.active_workspace_label
      || hud?.workspace_label
      || hud?.workspace_id
      || "Herdr";
    const conversation = chatGptDomConversationTitle() || nativeConversationTitle || ADAPTER.name || "conversation";
    const next = [project, conversation].map((value) => normText(value)).filter(Boolean).join("：");
    if (!next || document.title === next) {
      renderedHerdrTitle = next;
      return;
    }
    renderedHerdrTitle = next;
    document.title = next;
  }

  function startDocumentTitleSync() {
    captureNativeConversationTitle();
    if (titleObserver || typeof MutationObserver !== "function") return;
    const target = document.head || document.documentElement;
    if (!target) return;
    titleObserver = new MutationObserver(() => {
      const current = normText(document.title);
      if (!current || current === renderedHerdrTitle) return;
      nativeConversationTitle = cleanConversationTitle(current) || current;
      if (titleSnapshot) syncDocumentTitle(titleSnapshot.hud, titleSnapshot.state);
    });
    titleObserver.observe(target, { subtree: true, childList: true, characterData: true });
  }

  function hudBoundRuntimeState(hud) {
    if (hud?.runtime_available === false) return "offline";
    const bindings = Array.isArray(hud?.bindings) ? hud.bindings : [];
    if (!hud?.bound || !bindings.length) return hud?.bound ? "bound" : "unbound";
    if (bindings.some((b) => b?.status === "working" || Number(b?.working_count) > 0)) return "working";
    if (bindings.some((b) => b?.status === "blocked")) return "blocked";
    const statuses = bindings.map((b) => String(b?.status || "").trim()).filter(Boolean);
    if (statuses.includes("done")) return "done";
    if (statuses.includes("idle")) return "idle";
    return statuses[0] || "bound";
  }

  function setHudActionBusy(busy) {
    hudActionBusy = Boolean(busy);
    if (!hudEls) return;
    hudEls.quick.disabled = hudActionBusy;
    syncHudManualButtons();
  }

  function syncHudManualButtons() {
    if (!hudEls) return;
    const chatGptConversationActionsAvailable = ADAPTER.name !== "chatgpt" || Boolean(chatGptConversationId());
    const locked = hudActionBusy || hudCache?.enabled === true || !chatGptConversationActionsAvailable;
    const manualHints = [hudLabels?.manual_continue_hint, hudLabels?.manual_status_hint, hudLabels?.manual_judge_hint];
    for (let i = 0; i < (hudEls.manualButtons || []).length; i += 1) {
      const button = hudEls.manualButtons[i];
      const unavailable = i === 2 && hudCache?.llmConfigured !== true;
      button.hidden = !chatGptConversationActionsAvailable || unavailable;
      button.classList.toggle("locked", locked);
      button.disabled = locked || unavailable;
      button.setAttribute("aria-disabled", String(locked || unavailable));
      button.title = locked
        ? (hudActionBusy ? hudText("manual_disabled_busy") : hudText("manual_disabled_auto"))
        : (manualHints[i] || "");
    }

    const handoffStatus = String(hudCache?.handoff?.status || "");
    const transferBusy = ["summary_requested", "summary_ready", "target_opening", "seed_submitting"].includes(handoffStatus)
      && hudCache?.handoff?.can_resume !== true;
    const handoffAvailable = hudCache?.manual_handoff_available === true;
    const copyPromptReady = handoffStatus === "failed"
      && typeof hudCache?.handoff?.copy_prompt === "string"
      && Boolean(hudCache.handoff.copy_prompt.trim());
    const workingCount = Number(hudCache?.bound_working_count || 0);
    const handoffLocked = hudActionBusy
      || (!copyPromptReady && (
        hudCache?.can_handoff !== true
        || workingCount > 0
        || transferBusy
      ));
    hudEls.handoff.hidden = !handoffAvailable;
    hudEls.handoff.classList.toggle("locked", handoffLocked);
    hudEls.handoff.disabled = handoffLocked;
    hudEls.handoff.setAttribute("aria-disabled", String(handoffLocked));
    hudEls.handoff.title = copyPromptReady
      ? hudText("handoff_copy_prompt_hint")
      : hudActionBusy
      ? hudText("handoff_blocked_action_busy")
      : workingCount > 0
        ? hudText("handoff_blocked_working", { count: workingCount })
        : transferBusy
          ? hudText("handoff_blocked_transfer_busy")
          : hudCache?.can_handoff !== true
            ? (hudCache?.handoff_unavailable_reason === "continuity_unavailable"
              ? hudText("handoff_continuity_unavailable")
              : hudText("handoff_blocked_unavailable"))
            : hudText("handoff_hint");
  }

  function showHudToast(text, kind = "") {
    // A toast must never be the path that creates an untranslated HUD shell.
    if (!hudLabelsReady(hudLabels)) return;
    const ui = ensurePageHud();
    ui.toast.textContent = String(text || "");
    ui.toast.className = `toast${kind ? ` ${kind}` : ""}`;
    ui.toast.hidden = !text;
    if (text) setTimeout(() => {
      if (ui.toast.textContent === String(text)) ui.toast.hidden = true;
    }, 3500);
  }

  function hudText(key, vars = null, fallback = "") {
    let text = String(hudLabels?.[key] || fallback || "");
    if (vars) {
      for (const [name, value] of Object.entries(vars)) {
        text = text.replaceAll(`{${name}}`, String(value));
      }
    }
    return text;
  }

  function autoDecisionFeedback(last) {
    const reason = String(last?.reason || "").trim();
    const marker = {
      llm_done: ["✓", "ok"],
      llm_continue: ["→", "ok"],
      llm_ambiguous: ["?", "warn"],
      fallback_continue: ["→", "warn"],
      fallback_complete: ["✓", "warn"],
      wake_failed: ["!", "error"],
      llm_timeout: ["!", "error"],
      llm_http: ["!", "error"],
      llm_network: ["!", "error"],
      llm_permission: ["!", "error"],
      llm_bad_response: ["!", "error"],
    }[reason];
    if (!marker) return null;
    const result = hudText(`reason_${reason}`, null, reason);
    const cause = String(last?.cause || "").trim();
    const causeLabel = cause ? hudText(`reason_${cause}`, null, cause) : "";
    const retry = reason === "llm_ambiguous" || reason === "wake_failed";
    const message = retry
      ? hudText("auto_result_retry", { result }, `Auto: ${result}; no message sent, will retry.`)
      : causeLabel && cause !== reason
        ? hudText("auto_result_with_cause", { result, cause: causeLabel }, `Auto: ${result} (${causeLabel})`)
        : hudText("auto_result", { result }, `Auto: ${result}`);
    const turnKey = String(last?.assistant_fp || last?.at || "");
    return {
      symbol: marker[0],
      tone: marker[1],
      reason,
      message,
      key: `${turnKey}:${reason}`,
      at: Number(last?.at || 0),
    };
  }

  function hudLabelsReady(labels) {
    const required = [
      "web_state", "scope_binding_count", "scope_binding_hint", "scope_unbound",
      "manual_continue", "manual_status", "manual_judge", "handoff", "handoff_hint",
      "handoff_resume", "handoff_working", "handoff_starting", "handoff_started", "handoff_fallback", "handoff_failed", "handoff_llm_required",
      "handoff_continuity_unavailable",
      "handoff_copy_prompt", "handoff_copy_prompt_hint", "handoff_prompt_copied", "handoff_prompt_copy_failed",
      "automation_on", "automation_off", "aria_toggle_automation",
      "auto_judging", "auto_result", "auto_result_retry", "auto_result_with_cause",
    ];
    return Boolean(
      labels
      && required.every((key) => typeof labels[key] === "string" && labels[key].trim())
      && labels.states
      && typeof labels.states.idle === "string"
      && labels.states.idle.trim()
      && typeof labels.states.done === "string"
      && labels.states.done.trim()
    );
  }

  function clearLegacyComposerLift() {
    try {
      const ta = document.querySelector("#prompt-textarea");
      const form = ta?.closest("form");
      form?.style?.removeProperty("padding-bottom");
    } catch (_) {}
    try { document.documentElement.style.removeProperty("padding-bottom"); } catch (_) {}
  }

  function clearUnreadyPageHud() {
    try { document.getElementById(HUD_ID)?.remove(); } catch (_) {}
    hudEls = null;
    clearLegacyComposerLift();
  }

  async function setHudProjectAutomation(enabled) {
    if (hudActionBusy) return;
    const projectScope = Boolean(hudCache?.project_id);
    const projectMode = hudCache?.project_automation_available === true && projectScope;
    const conversationMode = hudCache?.conversation_automation_available === true;
    if (!projectScope && !conversationMode) return;
    setHudActionBusy(true);
    try {
      const on = Boolean(enabled);
      const result = await sendBg({
        type: "h2w_set_project_automation",
        project_id: projectScope ? hudCache.project_id : null,
        site: ADAPTER.name,
        convKey: ADAPTER.getConversationKey(),
        enabled: on,
        enable_project_gate: projectScope && !projectMode && on,
      });
      if (result?.ok) {
        automationEnabled = on && hudCache?.runtime_available === true;
        hudCache = {
          ...(hudCache || {}),
          enabled: on,
          effective_enabled: automationEnabled,
          idleNudgeEnabled: automationEnabled,
          project_automation_available: projectScope ? true : hudCache?.project_automation_available,
          project_automation_enabled: projectScope ? on : hudCache?.project_automation_enabled,
          conversation_automation_enabled: conversationMode ? on : hudCache?.conversation_automation_enabled,
        };
        syncAutomationPermissionWatch();
        paintPageHud({ hud: hudCache });
        await refreshPageHud();
        showHudToast(on ? hudText("automation_enabled") : hudText("automation_disabled"), "ok");
      } else {
        showHudToast(hudText("automation_update_failed"), "err");
      }
    } catch (_) {
      showHudToast(hudText("automation_update_failed"), "err");
    } finally {
      setHudActionBusy(false);
    }
  }

  async function manualContinueAction(action) {
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
      return { ok: false, error: "experimental-site-disabled" };
    }
    if (hudActionBusy) return { ok: false, error: "action-busy" };
    if (hudCache?.enabled === true) return { ok: false, error: "automation_enabled" };
    if (action === "judge" && isTurnInProgress()) {
      const result = { ok: false, error: "turn-in-progress" };
      showHudToast(hudText("judge_turn_in_progress", null, "Wait for the current reply to finish before LLM decide."), "err");
      return result;
    }
    const siteEpoch = typeof currentExperimentalSiteEpoch === "function" ? currentExperimentalSiteEpoch() : 0;
    setHudActionBusy(true);
    try {
      const result = await sendBg({
        type: "h2w_manual_continue",
        action,
        site: ADAPTER.name,
        convKey: ADAPTER.getConversationKey(),
        userText: lastMessageByRole("user"),
        assistantText: lastMessageByRole("assistant"),
      });
      if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) {
        return { ok: false, error: "experimental-site-disabled" };
      }
      if (action === "status" && result?.ok && result?.checked === true) {
        showHudToast(hudText("herdr_status_checked", {
          workspaces: Number(result.workspace_count || 0),
          agents: Number(result.agent_count || 0),
          working: Number(result.working_count || 0),
        }, `Herdr checked: ${Number(result.workspace_count || 0)} workspace(s), ${Number(result.agent_count || 0)} agent(s), ${Number(result.working_count || 0)} working.`), "ok");
      } else if (result?.ok && result?.nudged === false && result?.continued === false) {
        showHudToast(hudText("judge_no_continue"), "ok");
      } else if (result?.ok) {
        showHudToast(hudText("continue_sent"), "ok");
      } else {
        const error = result?.error === "composer-busy" && result?.busy_reason
          ? `${result.error}:${result.busy_reason}`
          : (result?.error || result?.blocked || result?.reason || "manual-continue-failed");
        showHudToast(hudText("continue_failed", { error }), "err");
      }
      return result;
    } finally {
      setHudActionBusy(false);
    }
  }

  async function manualHandoffAction() {
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
      return { ok: false, error: "experimental-site-disabled" };
    }
    if (hudActionBusy) return { ok: false, error: "action-busy" };
    const copyPrompt = hudCache?.handoff?.status === "failed"
      ? String(hudCache?.handoff?.copy_prompt || "").trim()
      : "";
    if (copyPrompt) {
      setHudActionBusy(true);
      try {
        let copied = false;
        try {
          await navigator.clipboard?.writeText?.(copyPrompt);
          copied = true;
        } catch (_) {}
        if (!copied) {
          const textarea = document.createElement("textarea");
          textarea.value = copyPrompt;
          textarea.setAttribute("readonly", "");
          textarea.style.position = "fixed";
          textarea.style.opacity = "0";
          document.body.appendChild(textarea);
          textarea.select();
          copied = document.execCommand("copy") === true;
          textarea.remove();
        }
        showHudToast(
          copied ? hudText("handoff_prompt_copied") : hudText("handoff_prompt_copy_failed"),
          copied ? "ok" : "err",
        );
        return { ok: copied, fallback: true, copy_prompt: copyPrompt, copied };
      } finally {
        setHudActionBusy(false);
      }
    }
    if (hudCache?.manual_handoff_available !== true || hudCache?.can_handoff !== true) {
      return { ok: false, error: "handoff_unavailable" };
    }
    setHudActionBusy(true);
    showHudToast(hudText("handoff_starting"));
    try {
      const result = await sendBg({ type: "h2w_handoff_start", trigger: "manual" });
      if (result?.ok) {
        showHudToast(result?.fallback === true ? hudText("handoff_fallback") : hudText("handoff_started"), "ok");
      } else {
        const error = String(result?.error || "unknown");
        showHudToast(
          error === "handoff_fallback_llm_not_configured"
            ? hudText("handoff_llm_required")
            : error === "continuity_unavailable"
              ? hudText("handoff_continuity_unavailable")
              : result?.source_preserved === true
                ? hudText("handoff_failed_source_preserved", { error })
              : hudText("handoff_failed", { error }),
          "err",
        );
      }
      await refreshPageHud();
      return result;
    } finally {
      setHudActionBusy(false);
    }
  }

  const HUD_HOVER_CLOSE_DELAY_MS = 150;

  function ensurePageHud() {
    clearLegacyComposerLift();
    if (hudEls?.host?.isConnected) return hudEls;
    let host = document.getElementById(HUD_ID);
    if (!host) {
      host = document.createElement("div");
      host.id = HUD_ID;
      (document.documentElement || document.body).appendChild(host);
    }
    const shadow = host.shadowRoot || host.attachShadow({ mode: "open" });
    shadow.innerHTML = `
      <style>
        :host { all: initial; }
        .dock {
          position: fixed; z-index: 2147483645; right: max(8px, env(safe-area-inset-right));
          top: 24dvh; transform: translateY(-50%);
          display: flex; flex-direction: row-reverse; align-items: center; gap: 6px;
          font: 12px/1.35 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;
          --accent: #88919d;
        }
        .handle, .bar {
          box-sizing: border-box; color: #252525; background: rgba(255,255,255,.98);
          border: 1px solid #dedede; border-radius: 13px; box-shadow: 0 4px 18px rgba(0,0,0,.11);
        }
        .handle {
          position: relative; width: 36px; height: 36px; flex: none; padding: 0;
          display: grid; place-items: center; cursor: pointer;
        }
        .handle::after {
          content: ""; position: absolute; right: -1px; bottom: -1px;
          width: 8px; height: 8px; border: 2px solid white; border-radius: 50%; background: var(--accent);
        }
        .dock:has(.automation-on, .done) { --accent: #16a36d; }
        .dock:has(.working, .waiting) { --accent: #3882ee; }
        .dock:has(.blocked, .recovering) { --accent: #d97706; }
        .dock:has(.failed) { --accent: #dc4545; }
        .bar {
          width: min(260px, calc(100vw - 60px)); max-height: 36dvh; overflow: auto;
          display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 6px; padding: 9px;
        }
        [hidden] { display: none !important; }
        .bar.automation-on { color: #14532d; background: rgba(240,253,244,.97); border-color: #86d49f; }
        .summary {
          grid-column: 1 / -1; display: flex; align-items: center; flex-wrap: wrap;
          gap: 3px 7px; padding: 2px 3px 5px; overflow-wrap: anywhere; cursor: pointer;
        }
        .web-status, .status { font-weight: 600; }
        .scope-counts { color: #686868; font-size: 11px; }
        .divider { color: #aaa; }
        button { font: inherit; color: inherit; }
        button:focus-visible { outline: 2px solid #4386e7; outline-offset: 1px; }
        .quick, .manual {
          min-width: 0; min-height: 31px; border: 1px solid #dedede; background: #fafafa;
          border-radius: 8px; cursor: pointer; padding: 4px 6px; overflow-wrap: anywhere;
        }
        .manual-handoff:not([hidden]) + .quick { grid-column: 1 / -1; }
        button:enabled:hover { border-color: #8a98ad; }
        .quick.on { color: #166534; background: #f0fdf4; border-color: #bbf7d0; }
        .quick.off { color: #6b7280; background: #f5f5f5; }
        .quick.decision-warn { color: #92400e; border-color: #f0c36d; }
        .quick.decision-error { color: #991b1b; border-color: #e49a9a; }
        .manual.locked { opacity: .45; cursor: not-allowed; }
        .toast {
          position: fixed; z-index: 2147483646; right: 8px; top: 8px; pointer-events: none;
          max-width: min(420px, calc(100vw - 40px)); overflow-wrap: anywhere; padding: 6px 9px; border: 1px solid #d7d7d7;
          border-radius: 8px; background: rgba(255,255,255,.98); color: #333;
          box-shadow: 0 4px 16px rgba(0,0,0,.12); font: 11px/1.35 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;
        }
        .toast.ok { border-color: #86d49f; }
        .toast.warn { border-color: #f0c36d; color: #92400e; }
        .toast.err { border-color: #e49a9a; color: #991b1b; }
        @media (prefers-color-scheme: dark) {
          .bar, .handle { color: #eee; background: rgba(30,30,30,.98); border-color: #454545; box-shadow: 0 4px 18px rgba(0,0,0,.32); }
          .handle::after { border-color: #1e1e1e; }
          .bar.automation-on { color: #b8efc8; background: rgba(29,64,43,.96); border-color: #477b59; }
          .scope-counts { color: #aaa; }
          .divider { color: #666; }
          .quick, .manual { background: #292929; border-color: #454545; }
          .quick.on { color: #bbf7d0; background: #1d5130; border-color: #5aa773; }
          .quick.off { color: #bbb; background: #292929; }
          .quick.decision-warn { color: #fde68a; border-color: #a16207; }
          .quick.decision-error { color: #fecaca; border-color: #7f1d1d; }
          .toast { color: #eee; background: rgba(30,30,30,.98); border-color: #555; }
          .toast.warn { color: #fde68a; border-color: #a16207; }
          .toast.err { color: #fecaca; border-color: #7f1d1d; }
        }
      </style>
      <div class="toast" role="status" hidden></div>
      <div class="dock">
        <button type="button" class="handle" aria-expanded="false" aria-controls="actions" aria-label="Herdr">
          <svg aria-hidden="true" width="20" height="20" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round">
            <path d="M4 3.5v13M16 3.5v13M4 10h12"/>
          </svg>
        </button>
        <div class="bar" id="actions" part="bar" hidden>
          <div class="summary" aria-live="polite">
            <span class="web-status"></span><span class="divider">·</span>
            <span class="status"></span><span class="scope-counts"></span>
          </div>
          <button type="button" class="manual manual-continue"></button>
          <button type="button" class="manual manual-status"></button>
          <button type="button" class="manual manual-judge"></button>
          <button type="button" class="manual manual-handoff"></button>
          <button type="button" class="quick" aria-label=""></button>
        </div>
      </div>
    `;
    hudEls = {
      host,
      dock: shadow.querySelector(".dock"),
      handle: shadow.querySelector(".handle"),
      bar: shadow.querySelector(".bar"),
      webStatus: shadow.querySelector(".web-status"),
      status: shadow.querySelector(".status"),
      scopeCounts: shadow.querySelector(".scope-counts"),
      quick: shadow.querySelector(".quick"),
      handoff: shadow.querySelector(".manual-handoff"),
      manualButtons: [
        shadow.querySelector(".manual-continue"),
        shadow.querySelector(".manual-status"),
        shadow.querySelector(".manual-judge"),
      ],
      toast: shadow.querySelector(".toast"),
    };
    const { dock, handle, bar } = hudEls;
    let hoverCloseTimer = null;
    const cancelHoverClose = () => {
      if (hoverCloseTimer !== null) {
        clearTimeout(hoverCloseTimer);
        hoverCloseTimer = null;
      }
    };
    const setOpen = (open) => {
      cancelHoverClose();
      bar.hidden = !open;
      handle.setAttribute("aria-expanded", String(open));
    };
    dock.addEventListener("pointerenter", (event) => {
      if (event.pointerType === "mouse") setOpen(true);
    });
    dock.addEventListener("pointerleave", (event) => {
      if (event.pointerType !== "mouse") return;
      cancelHoverClose();
      hoverCloseTimer = setTimeout(() => {
        hoverCloseTimer = null;
        if (!dock.querySelector(":focus-visible")) setOpen(false);
      }, HUD_HOVER_CLOSE_DELAY_MS);
    });
    handle.addEventListener("focus", () => {
      if (handle.matches(":focus-visible")) setOpen(true);
    });
    handle.addEventListener("click", () => setOpen(bar.hidden));
    dock.addEventListener("focusout", (event) => {
      if (!dock.contains(event.relatedTarget)) setOpen(false);
    });
    dock.addEventListener("keydown", (event) => {
      if (event.key !== "Escape" || bar.hidden) return;
      event.stopPropagation();
      handle.focus({ preventScroll: true });
      setOpen(false);
    });
    hudEls.quick.addEventListener("click", () => {
      void setHudProjectAutomation(!(hudCache?.enabled === true));
    });
    hudEls.bar.addEventListener("click", (event) => {
      if (event.target?.closest?.("button")) return;
      void sendBg({ type: "h2w_toggle_control_center" }).then((result) => {
        if (!result?.ok) showHudToast(hudText("control_center_open_failed", null, "Could not open Control Center."), "err");
      });
    });
    hudEls.manualButtons.forEach((button, index) => {
      const actions = ["direct", "status", "judge"];
      button.addEventListener("click", () => {
        if (hudActionBusy || hudCache?.enabled === true) return;
        void manualContinueAction(actions[index]);
      });
    });
    hudEls.handoff.addEventListener("click", () => { void manualHandoffAction(); });
    return hudEls;
  }

  function recoveryLabel(hud) {
    const healthState = String(conversationHealth?.state || "");
    if (["reply_suspect", "recovery_message_sent", "reload_pending", "recovering", "rollover_recommended", "rollover_required"].includes(healthState)) {
      return healthState;
    }
    return String(hud?.handoff?.status || "none");
  }

  function hudVisualClass(state) {
    if (["working", "idle", "done", "blocked"].includes(state)) return state;
    if (state === "offline") return "failed";
    if (state === "reply_waiting") return "waiting";
    if (["reply_suspect", "recovery_message_sent", "reload_pending", "recovering", "rollover_recommended", "rollover_required"].includes(state)) {
      return "recovering";
    }
    if (state === "failed") return "failed";
    return "";
  }

  function hudSiteLabel() {
    if (ADAPTER.name === "chatgpt") return "ChatGPT";
    if (ADAPTER.name === "claude") return "Claude";
    if (ADAPTER.name === "z.ai") return "z.ai";
    if (ADAPTER.name === "deepseek") return "DeepSeek";
    return ADAPTER.name || "Web";
  }

  function hudWebActivityLabel() {
    const healthState = String(conversationHealth?.state || "");
    let stateKey = conversationHasPendingReply() ? "reply_waiting" : "idle";
    if (["reply_suspect", "recovery_message_sent", "reload_pending", "recovering", "rollover_recommended", "rollover_required"].includes(healthState)) {
      stateKey = healthState;
    }
    const stateLabel = hudLabels?.states?.[stateKey] || stateKey;
    return hudText("web_state", { site: hudSiteLabel(), state: stateLabel }, `${hudSiteLabel()} ● ${stateLabel}`);
  }

  function paintPageHud(view = {}) {
    if (view.hud) hudCache = view.hud;
    if (view.continuity) hudCache = { ...(hudCache || {}), continuity: view.continuity };
    const hud = view.hud || hudCache || null;
    hudLabels = hud?.labels || hudLabels;
    // Queue is a separate conversation affordance and must not depend on HUD
    // localization becoming ready.
    updateQueuedInsertButton();
    // Never leave a half-initialized HUD in the page. In particular, MV3
    // worker cold start or an extension reload can briefly leave content code
    // without the localized label payload. Hide/remove the stale host until a
    // complete payload arrives instead of rendering empty action buttons.
    if (!hudLabelsReady(hudLabels)) {
      clearUnreadyPageHud();
      return;
    }
    const ui = ensurePageHud();
    if (view.pending === true) hudPending = true;
    if (view.pending === false) hudPending = false;

    // The bar reports the bound Herdr workspace runtime state independently
    // from whether automatic wake/nudge is enabled. Recovery remains visible
    // in the tooltip through the separate recovery field below.
    const runtimeState = hudBoundRuntimeState(hud);
    const continuity = hud?.continuity || null;
    const state = hud?.runtime_available === false
      ? "offline"
      : continuity?.state && continuity.state !== "healthy"
        ? continuity.state
        : runtimeState;
    const lastEvent = hud?.last?.reason
      ? `${hudText(`reason_${hud.last.reason}`, null, hud.last.reason)}${hud.last.at ? ` @ ${new Date(hud.last.at).toLocaleTimeString()}` : ""}`
      : null;
    const input = {
      workspace: null,
      agent: null,
      conversation: null,
      state,
      recovery: recoveryLabel(hud),
      lastEvent,
      tasks: hud?.task_summary || null,
    };
    if (globalThis.H2W_HUD?.updateReadonlyHud) {
      globalThis.H2W_HUD.updateReadonlyHud(ui.status, { ...input, labels: hudLabels });
    } else {
      ui.status.textContent = `Herdr ● ${hudLabels?.states?.[state] || state}`;
    }
    const preferenceEnabled = hud?.enabled === true;
    const effectiveEnabled = hud?.effective_enabled === true;
    automationEnabled = effectiveEnabled;
    syncAutomationPermissionWatch();
    syncDocumentTitle(hud, state);
    ui.webStatus.textContent = hudWebActivityLabel();
    ui.handle.setAttribute("aria-label", ui.status.textContent);
    const boundWorkspaceCount = Number(hud?.bound_workspace_count ?? hud?.binding_count ?? 0);
    ui.scopeCounts.textContent = hud?.bound
      ? hudText("scope_binding_count", { count: boundWorkspaceCount }, `🔗${boundWorkspaceCount}`)
      : hudText("scope_unbound");
    ui.scopeCounts.title = hud?.bound
      ? hudText("scope_binding_hint", { count: boundWorkspaceCount })
      : hudText("scope_unbound");
    ui.scopeCounts.setAttribute("aria-label", ui.scopeCounts.title || ui.scopeCounts.textContent || "");
    const manualLabels = [
      [hudLabels.manual_continue, hudLabels.manual_continue_hint],
      [hudLabels.manual_status, hudLabels.manual_status_hint],
      [hudLabels.manual_judge, hudLabels.manual_judge_hint],
    ];
    for (let i = 0; i < (ui.manualButtons || []).length; i += 1) {
      const [text, title] = manualLabels[i] || [];
      ui.manualButtons[i].textContent = text || "";
      ui.manualButtons[i].title = title || "";
    }
    const handoffStatus = String(hud?.handoff?.status || "");
    const handoffBusy = ["summary_requested", "summary_ready", "target_opening", "seed_submitting"].includes(handoffStatus)
      && hud?.handoff?.can_resume !== true;
    const copyPromptReady = handoffStatus === "failed"
      && typeof hud?.handoff?.copy_prompt === "string"
      && Boolean(hud.handoff.copy_prompt.trim());
    ui.handoff.textContent = copyPromptReady
      ? hudText("handoff_copy_prompt")
      : handoffBusy
        ? hudText("handoff_working")
        : (hud?.handoff?.can_resume === true ? hudText("handoff_resume") : hudText("handoff"));
    ui.handoff.title = copyPromptReady ? hudText("handoff_copy_prompt_hint") : hudText("handoff_hint");
    syncHudManualButtons();
    ui.quick.hidden = !hud?.project_id
      && hud?.conversation_automation_available !== true;
    const autoJudging = effectiveEnabled && hudPending;
    const autoFeedback = effectiveEnabled && !autoJudging && !isTurnInProgress()
      ? autoDecisionFeedback(hud?.last)
      : null;
    ui.quick.textContent = preferenceEnabled
      ? `${hudText("automation_on", null, "Auto on")}${autoJudging ? " …" : (autoFeedback ? ` ${autoFeedback.symbol}` : "")}`
      : hudText("automation_off", null, "Auto off");
    ui.quick.className = `quick ${preferenceEnabled ? "on" : "off"}${autoFeedback ? ` decision-${autoFeedback.tone}` : ""}`;
    ui.quick.setAttribute("aria-pressed", String(preferenceEnabled));
    ui.quick.setAttribute("aria-label", hudText("aria_toggle_automation"));
    const conversationAutomation = hud?.conversation_automation_available === true && !hud?.project_id;
    const autoHint = conversationAutomation
      ? (preferenceEnabled ? hudText("conversation_automation_on_hint") : hudText("conversation_automation_off_hint"))
      : (preferenceEnabled ? hudText("automation_on_hint") : hudText("automation_off_hint"));
    const autoStatusHint = autoJudging
      ? hudText("auto_judging", null, "Auto: deciding whether to continue…")
      : autoFeedback?.message || "";
    ui.quick.title = autoStatusHint ? `${autoHint}\n${autoStatusHint}` : autoHint;
    if (autoFeedback?.key && autoFeedback.key !== lastAutoFeedbackKey) {
      lastAutoFeedbackKey = autoFeedback.key;
      if (!autoFeedback.at || Date.now() - autoFeedback.at <= 30_000) {
        showHudToast(autoFeedback.message, autoFeedback.tone === "error" ? "err" : autoFeedback.tone);
      }
    }
    const visual = hudVisualClass(state);
    ui.bar.className = `bar${effectiveEnabled ? " automation-on" : ""}${visual ? ` ${visual}` : ""}`;
  }

  async function refreshPageHud() {
    if (!runtimeAlive()) return;
    if (typeof isExperimentalSiteActive === "function" && !isExperimentalSiteActive()) {
      clearUnreadyPageHud();
      return;
    }
    const siteEpoch = typeof currentExperimentalSiteEpoch === "function" ? currentExperimentalSiteEpoch() : 0;
    const hud = await sendBg({ type: "h2w_page_hud", convKey: ADAPTER.getConversationKey() });
    if (typeof isExperimentalSiteEpochCurrent === "function" && !isExperimentalSiteEpochCurrent(siteEpoch)) {
      clearUnreadyPageHud();
      return;
    }
    paintPageHud({ hud: hud && hud.ok ? hud : null });
  }

  function startPageHud() {
    startDocumentTitleSync();
    void refreshPageHud();
    setInterval(() => {
      if (!document.hidden) void refreshPageHud();
    }, 5000);
    try {
      document.addEventListener("visibilitychange", () => {
        if (!document.hidden) void refreshPageHud();
      });
    } catch (_) {}
  }

})();
