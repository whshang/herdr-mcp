import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const rootDir = resolve(import.meta.dirname, "..");
const wakeSource = readFileSync(resolve(rootDir, "extension/content/wake.js"), "utf8");
const backgroundSource = readFileSync(resolve(rootDir, "extension/background.js"), "utf8");

function sliceBetween(src, startMarker, endMarker) {
  const start = src.indexOf(startMarker);
  assert.ok(start >= 0, `missing start marker: ${startMarker}`);
  const end = src.indexOf(endMarker, start);
  assert.ok(end > start, `missing end marker: ${endMarker}`);
  return src.slice(start, end);
}

function buildSharedWakeHarness(opts = {}) {
  const composerFnSlice = sliceBetween(
    wakeSource,
    "function composerHasSameWake(text) {",
    "async function clearComposer(",
  );
  const performWakeSlice = sliceBetween(
    wakeSource,
    "async function performWake(data) {",
    "\n  // ---- Delivery confirmation",
  );
  const actuationSlice = sliceBetween(
    wakeSource,
    "async function performBrowserActuationCommand(command) {",
    "\n    evidence.command_accepted = true;",
  );
  const ensureCommittedSlice = opts.useRealEnsureCommitted
    ? sliceBetween(
        wakeSource,
        "function mainWorldCommitted(text) {",
        "\n  function isHerdrWakeComposerText(",
      )
    : "";
  const preClearStart = actuationSlice.indexOf("if (ADAPTER.policy?.exactComposerMatch !== true");
  assert.ok(preClearStart >= 0, "missing pre-clear start in performBrowserActuationCommand");

  const state = {
    inputText: opts.initialText ?? "",
    textNodeData: opts.initialText ?? "",
    clearComposerCalls: 0,
    clearDraftCalls: 0,
    ensureCommittedCalls: 0,
    insertMainWorldCalls: 0,
    submitCalls: 0,
    lastWakeNorm: "",
    lastWakeAt: 0,
    lastFailedWakeNorm: opts.lastFailedWakeNorm ?? "",
    lastUncertainNorm: "",
    lastUncertainAt: 0,
    wakeInFlight: false,
    activeWakeSiteEpoch: null,
  };

  const factory = new Function(
    "state",
    `
    const normText = (s) => String(s || "").replace(/[\\u00a0\\ufeff\\u200b-\\u200d\\u2060]/g, " ").replace(/\\s+/g, " ").trim();
    const canonicalAcceptanceText = normText;
    const isHerdrWakeComposerText = (s) => normText(s).startsWith("[herdr-wake]");
    const wait = async () => {};
    const document = { hidden: false };
    const textNode = {
      nodeType: 3,
      get data() { return state.textNodeData; },
      remove() { state.textNodeData = ""; state.inputText = ""; },
    };
    const inputEl = {
      get childNodes() { return state.textNodeData ? [textNode] : []; },
      get innerText() { return state.inputText; },
      get textContent() { return state.inputText; },
      style: { opacity: "" },
    };
    const ADAPTER = {
      name: "chatgpt",
      needsMainWorldInsert: ${opts.needsMainWorldInsert !== false},
      policy: { boundedSingleShotSubmit: true },
      getInputEl: () => inputEl,
      getConversationKey: () => "https://chatgpt.com/c/shared-test",
      getComposerTextWithoutAppPills: () => state.inputText,
      inputHasContent: () => normText(state.inputText) !== "",
      fillInput: (t) => { state.inputText = t; state.textNodeData = t; },
    };
    const composerTextRaw = () => state.inputText;
    const composerNorm = () => normText(composerTextRaw());
    let lastWakeNorm = state.lastWakeNorm;
    let lastWakeAt = state.lastWakeAt;
    let lastFailedWakeNorm = state.lastFailedWakeNorm;
    let uncertainSubmitWakeNorm = "";
    let wakeInFlight = false;
    let activeWakeSiteEpoch = null;
    const isWakeCurrent = () => true;
    const runtimeAlive = () => true;
    const currentHerdrRequiredApps = () => [];
    const hadActuationGuard = false;
    const previousActuationGuard = undefined;
    const isTurnInProgress = () => false;
    const isComposerGenerating = () => false;
    const composerBusyReason = () => null;
    const findSendButton = () => null;
    const waitForComposerIdle = async () => true;
    const startPermissionWatch = () => {};
    const noteWakeResult = (n, ok) => { if (ok) lastFailedWakeNorm = ""; else if (n) lastFailedWakeNorm = n; };
    const hasRecentUncertainSubmit = () => false;
    const noteUncertainSubmit = () => {};
    const clearUncertainSubmit = () => {};
    const extractDomNodeTextWithHttpLinks = (el) => el?.innerText || el?.textContent || "";
    const verifyActiveActuationGuard = async () => ({ ok: true });
    const isWakeSiteRequestCurrent = () => true;
    const insertMainWorld = async (text) => {
      state.insertMainWorldCalls += 1;
      if (${opts.commitFails === true}) return { ok: false };
      state.inputText = text;
      state.textNodeData = text;
      return { ok: true };
    };
    const clearComposer = async () => {
      state.clearComposerCalls += 1;
      state.inputText = "";
      state.textNodeData = "";
    };
    const clearAutomationDraft = async () => {
      state.clearDraftCalls += 1;
      if (${opts.clearDraftReturns !== undefined}) {
        return ${JSON.stringify(opts.clearDraftReturns ?? "cleared")};
      }
      state.inputText = "";
      state.textNodeData = "";
      return "cleared";
    };
    ${opts.useRealEnsureCommitted ? ensureCommittedSlice : `const mainWorldCommitted = () => false;
    const ensureCommitted = async (text) => {
      state.ensureCommittedCalls += 1;
      if (${opts.commitFails === true}) {
        if (${Boolean(opts.onCommitFailText)}) {
          state.textNodeData = ${JSON.stringify(opts.onCommitFailText ?? "")};
          state.inputText = state.textNodeData;
        }
        return false;
      }
      state.inputText = text;
      state.textNodeData = text;
      return true;
    };`}
    const submitChatGptOnce = async () => {
      state.submitCalls += 1;
      return { ok: false, attempted: false, error: "send-button-missing" };
    };
    const submit = async () => {
      state.submitCalls += 1;
      return false;
    };
    const providerAcceptanceDigests = async (text) => ({
      accepted_user_text_sha256: "raw:" + normText(text),
      accepted_user_text_canonical_sha256: "canon:" + normText(text),
    });
    const fetchChatGptConversationSnapshot = async () => ({
      ok: true,
      userMessageId: "user-1",
      userText: "prior",
    });
    const chatGptDispatchBaselineRejectionReason = () => "missing-baseline";
    const providerMessageSnapshot = () => ({ messageId: "user-1", count: 1 });
    const browserRejectedEvidence = (ev, code) => ({ ...ev, rejected: true, result: { error: code } });
    const browserUnavailableEvidence = (ev, code) => ({ ...ev, resource_available: false, result: { error: code } });
    const composerBusyProbe = () => ({ busy: true });
    const makeUncertainIdentityEvidence = (err) => ({ command_accepted: true, resource_available: true, rejected: false, result: { error: err } });
    const providerCanonicalConversationObserved = () => true;
    const observeBrowserResultSettlement = async () => true;
    const isActuationCurrent = () => true;
    const recheckActuationIdentity = async () => ({ ok: true });
    const actuationGuard = {
      verify: async () => ({ ok: true }),
      identityInvalidated: false,
      failureKind: null,
    };
    const readBrowserCommandEnvelope = (cmd) => ({
      message: cmd.params.message,
      requiredApps: [],
      expectedGeneration: cmd.expected_generation,
      creatingSession: false,
      reasonPrefix: "browser_dispatch",
      evidence: { command_accepted: false, resource_available: true, rejected: false, result: {} },
    });
    ${composerFnSlice}
    ${performWakeSlice}
    return {
      composerHasSameWake,
      isExtensionStaleComposer,
      performWake,
      ensureCommitted,
      runActuation: async (message) => {
        const params = { message, recoverable_automation_draft_sha256s: [] };
        const command = { operation: "herdr_mcp.browser_dispatch.submit", expected_generation: 1, params };
        const siteEpoch = 1;
        const { requiredApps, expectedGeneration, creatingSession, reasonPrefix, evidence } = readBrowserCommandEnvelope(command);
        ${actuationSlice.slice(actuationSlice.indexOf("let result;"))}
      },
      runFullActuation: async (message) => {
        const params = { message, recoverable_automation_draft_sha256s: [] };
        const command = { operation: "herdr_mcp.browser_dispatch.submit", expected_generation: 1, params };
        const siteEpoch = 1;
        const { requiredApps, expectedGeneration, creatingSession, reasonPrefix, evidence } = readBrowserCommandEnvelope(command);
        const composerBusyProbe = () => ({ busy: true });
        ${actuationSlice.slice(preClearStart)}
      },
    };
    `,
  );

  return { state, api: factory(state) };
}

test("user keeps partial draft intact when insert fails on shared adapters | Given a ChatGPT-like composer holding user text containing the outgoing text as a substring | When MAIN-world insert fails with !committedOk | Then zero substring text nodes are removed and inserted is false", async () => {
  const { state, api } = buildSharedWakeHarness({
    initialText: "",
    commitFails: true,
    onCommitFailText: "keep my prefix retry me suffix",
  });
  const res = await api.performWake({ template: "retry me", browserActuation: false });
  assert.equal(res.ok, false);
  assert.equal(res.error, "insert-failed");
  assert.equal(res.inserted, false);
  assert.equal(state.textNodeData, "keep my prefix retry me suffix");
});

test("user rejects substring matches in composerHasSameWake and isExtensionStaleComposer | Given shared wake helpers with a partial or extended composer draft | When checking exact wake or stale failed draft equality | Then substring overlaps return false and only exact canonical matches return true", () => {
  const { state, api } = buildSharedWakeHarness({
    initialText: "hello world extra user notes",
    lastFailedWakeNorm: "hello world",
  });
  assert.equal(api.composerHasSameWake("hello world"), false);
  assert.equal(api.isExtensionStaleComposer("hello world extra user notes"), false);

  state.inputText = "  hello   world  ";
  assert.equal(api.composerHasSameWake("hello world"), true);
  assert.equal(api.isExtensionStaleComposer("hello world"), true);
});

test("user does not clear matching user draft during bounded browser actuation | Given non-Gemini browser_dispatch.submit where the user already typed the same message | When performWake and performBrowserActuationCommand run | Then performWake blocks user-typing with zero clears and clearAutomationDraft is not called", async () => {
  const { state, api } = buildSharedWakeHarness({ initialText: "same human draft" });
  const wakeRes = await api.performWake({ template: "same human draft", browserActuation: true });
  assert.equal(wakeRes.ok, false);
  assert.equal(wakeRes.blocked, "user-typing");
  assert.equal(wakeRes.inserted, undefined);
  assert.equal(state.clearComposerCalls, 0);
  assert.equal(state.submitCalls, 0);
  assert.equal(state.inputText, "same human draft");
});

test("user still clears failed automation draft after real insertion on shared adapters | Given non-Gemini performWake inserts the message and then fails submit | When performBrowserActuationCommand handles the failed submit | Then inserted is true and clearAutomationDraft runs", async () => {
  const { state, api } = buildSharedWakeHarness({ initialText: "" });
  const ev = await api.runActuation("fresh automation message");
  assert.equal(ev.rejected, true);
  assert.equal(ev.result?.error, "browser_dispatch_submit_failed");
  assert.equal(state.ensureCommittedCalls, 1);
  assert.equal(state.submitCalls, 1);
  assert.equal(state.clearDraftCalls, 1);
});

test("user keeps matching draft when prior dispatch failed before insertion on shared adapters | Given two consecutive dispatches where dispatch one fails insert before performWake commits | When dispatch two runs while the user holds matching text | Then last automation draft stays null and dispatch two rejects composer_busy with zero clears", async () => {
  globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
  const { state, api } = buildSharedWakeHarness({
    initialText: "",
    commitFails: true,
    onCommitFailText: "",
  });
  const first = await api.runFullActuation("user planned prompt");
  assert.equal(first.rejected, true);
  assert.equal(first.result?.error, "browser_dispatch_submit_failed");
  assert.equal(globalThis.__H2W_LAST_AUTOMATION_DRAFT__, null);
  assert.equal(state.clearDraftCalls, 0);

  state.inputText = "user planned prompt";
  state.textNodeData = "user planned prompt";
  const second = await api.runFullActuation("user planned prompt");
  assert.equal(second.rejected, true);
  assert.equal(second.result?.error, "browser_dispatch_composer_busy");
  assert.equal(state.clearComposerCalls, 0);
  assert.equal(state.inputText, "user planned prompt");
  globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
});

test("user never treats pre-existing substring text as inserted in shared ensureCommitted | Given shared adapter composer already containing user text with target as substring | When ensureCommitted runs with rejectPreExisting or performWake browserActuation | Then ensureCommitted returns false and insertMainWorld is never called", async () => {
  const { state, api } = buildSharedWakeHarness({
    initialText: "keep prefix retry me suffix",
    useRealEnsureCommitted: true,
  });
  const commitMeta = { inserted: null };
  const ok = await api.ensureCommitted("retry me", 1, { rejectPreExisting: true, commitMeta });
  assert.equal(ok, false);
  assert.equal(commitMeta.inserted, false);
  assert.equal(state.insertMainWorldCalls, 0);
  assert.equal(state.inputText, "keep prefix retry me suffix");
});

test("user verifies expectedDraftText in MAIN world before clearing shared adapters | Given background identity fence and h2wMainWorldInsertText for chatgpt | When live composer text changed before want empty clear runs | Then composer-not-empty is returned and modified draft stays intact", async () => {
  const fenceSlice = sliceBetween(
    backgroundSource,
    "function buildMainWorldIdentityFence(msg, tabId) {",
    "\n// Must remain self-contained",
  );
  const mainWorldSlice = sliceBetween(
    backgroundSource,
    "async function h2wMainWorldInsertText(text, selector, append) {",
    "\n// Commit a contenteditable fill",
  );

  const buildFenceOnly = new Function(
    `
    const tabRegistrationStates = new Map([[1, { activeAccountNativeIdentity: "acct-1" }]]);
    const browserTabScopes = new Map([[1, { provider: "chatgpt" }]]);
    ${fenceSlice}
    return buildMainWorldIdentityFence({
      site: "chatgpt",
      expectedConvKey: "https://chatgpt.com/c/shared-test",
      expectedDraftText: "automation draft",
    }, 1);
    `,
  );
  const fence = buildFenceOnly();
  assert.equal(fence.expectedDraftText, "automation draft");

  const evalMainWorld = new Function(
    "liveText",
    "identityFence",
    `
    let cleared = false;
    const el = {
      innerText: liveText,
      textContent: liveText,
      offsetParent: {},
      isConnected: true,
      focus() {},
      dispatchEvent() { return true; },
    };
    class InputEvent {
      constructor(type, init) {
        this.type = type;
        Object.assign(this, init || {});
      }
    }
    const document = {
      querySelectorAll: () => [el],
      createRange: () => ({ selectNodeContents() {}, deleteContents() {}, insertNode() {} }),
      createTextNode: (s) => ({ textContent: s }),
      execCommand: () => {
        cleared = true;
        el.innerText = "";
        el.textContent = "";
        return true;
      },
    };
    const window = { getSelection: () => ({ removeAllRanges() {}, addRange() {} }) };
    const location = { href: "https://chatgpt.com/c/shared-test" };
    ${mainWorldSlice}
    return h2wMainWorldInsertText("", "#prompt-textarea", false, identityFence).then((res) => ({ res, cleared }));
    `,
  );

  const mismatch = await evalMainWorld("user edited draft", { site: "chatgpt", expectedDraftText: "automation draft" });
  assert.equal(mismatch.res.ok, false);
  assert.equal(mismatch.res.error, "composer-not-empty");
  assert.equal(mismatch.cleared, false);

  const matched = await evalMainWorld("  automation   draft ", { site: "chatgpt", expectedDraftText: "automation draft" });
  assert.equal(matched.res.ok, true);
  assert.equal(matched.cleared, true);
});
