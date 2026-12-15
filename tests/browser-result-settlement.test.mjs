import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const backgroundSource = readFileSync(path.join(__dirname, "..", "extension", "background.js"), "utf8");
const wakeSource = readFileSync(path.join(__dirname, "..", "extension", "content", "wake.js"), "utf8");

const settlementStart = wakeSource.indexOf("  async function reportBrowserResultSettlement(serverSnapshot,");
const settlementEnd = wakeSource.indexOf("  // Browser Registry identity cached by the page script", settlementStart);
assert.ok(settlementStart >= 0 && settlementEnd > settlementStart, "settlement helper must remain extractable");
const settlementSource = wakeSource.slice(settlementStart, settlementEnd);

const postStart = backgroundSource.indexOf("async function postBrowserDispatchResult({");
const postEnd = backgroundSource.indexOf("\nasync function observeBrowserConversation({", postStart);
assert.ok(postStart >= 0 && postEnd > postStart, "background settlement post must remain extractable");
const postSource = backgroundSource.slice(postStart, postEnd);
const TEST_DISPATCH_ID = `bd_${"a".repeat(64)}`;

function settlementHarness({
  sessionRef = "br_session_1",
  generation = 7,
  accepted = null,
  sends = [],
  reapply = undefined,
} = {}) {
  const acceptedDispatchAssignments = new Map();
  if (accepted) {
    acceptedDispatchAssignments.set(sessionRef, {
      dispatchId: TEST_DISPATCH_ID,
      generation,
      acceptedUserMessageRef: accepted,
      reportedAssistantRef: null,
    });
  }
  const sent = [];
  const sendBg = async (payload) => {
    sent.push(payload);
    const next = sends.shift();
    if (typeof next === "function") return next(payload);
    return next || { ok: true };
  };
  const report = new Function(
    "registeredBrowserSessionRef",
    "registeredBrowserGeneration",
    "acceptedDispatchAssignments",
    "sendBg",
    "ADAPTER",
    "reapplyChatGptConversationTitleAfterSettlement",
    `${settlementSource}; return reportBrowserResultSettlement;`,
  )(sessionRef, generation, acceptedDispatchAssignments, sendBg, { name: "chatgpt" }, reapply);
  return { report, sent, acceptedDispatchAssignments };
}

test("finalized turn reports exact provider/session/generation/user/assistant identity and text", async () => {
  const { report, sent } = settlementHarness({ sessionRef: "br_abc", generation: 7, accepted: "user-msg-1" });
  const ok = await report({
    ok: true,
    finished: true,
    messageId: "assistant-msg-1",
    userMessageId: "user-msg-1",
    text: "  final worker answer  ",
  });
  assert.equal(ok, true);
  assert.deepEqual(sent, [{
    type: "h2w_browser_result",
    dispatch_id: TEST_DISPATCH_ID,
    provider: "chatgpt",
    session_ref: "br_abc",
    generation: 7,
    accepted_user_message_ref: "user-msg-1",
    assistant_message_ref: "assistant-msg-1",
    assistant_text: "final worker answer",
  }]);
});

test("settlement skips instead of guessing when exact identity is missing", async () => {
  const noUser = settlementHarness({ sessionRef: "br_abc", generation: 7 });
  assert.equal(await noUser.report({ ok: true, finished: true, messageId: "assistant-1" }), false);
  assert.equal(noUser.sent.length, 0);

  const noAssistant = settlementHarness({ sessionRef: "br_abc", generation: 7 });
  assert.equal(await noAssistant.report({ ok: true, finished: true, userMessageId: "user-1" }), false);
  assert.equal(noAssistant.sent.length, 0);

  const unsettled = settlementHarness({ sessionRef: "br_abc", generation: 7 });
  assert.equal(await unsettled.report({
    ok: true,
    finished: false,
    messageId: "assistant-1",
    userMessageId: "user-1",
    text: "still generating",
  }), false);
  assert.equal(unsettled.sent.length, 0);

  const unbound = settlementHarness({ sessionRef: null, generation: 7 });
  assert.equal(await unbound.report({
    ok: true,
    finished: true,
    messageId: "assistant-1",
    userMessageId: "user-1",
    text: "no registered session",
  }), false);
  assert.equal(unbound.sent.length, 0);
});

test("accepted dispatch identity is the fallback when a snapshot omits the user message id", async () => {
  const { report, sent } = settlementHarness({
    sessionRef: "br_abc",
    generation: 7,
    accepted: "accepted-user-1",
  });
  const ok = await report({
    ok: true,
    finished: true,
    messageId: "assistant-1",
    text: "worker answer",
  });
  assert.equal(ok, true);
  assert.equal(sent[0].accepted_user_message_ref, "accepted-user-1");
});

test("repeated settlement for one assistant message is locally idempotent", async () => {
  const { report, sent } = settlementHarness({ sessionRef: "br_abc", generation: 7, accepted: "user-1" });
  const snapshot = {
    ok: true,
    finished: true,
    messageId: "assistant-1",
    userMessageId: "user-1",
    text: "worker answer",
  };
  assert.equal(await report(snapshot), true);
  assert.equal(await report(snapshot), true);
  assert.equal(sent.length, 1);
});

test("user keeps the projected title when the result ACK is rejected | Given an uncertain create delivery | When the first assistant turn settles | Then the bounded title re-apply still runs off the ACK path", async () => {
  const reapplyCalls = [];
  const rejected = settlementHarness({
    sessionRef: "br_abc",
    generation: 7,
    accepted: "user-1",
    sends: [{ ok: false, error: "browser_dispatch_result_unmatched" }],
    reapply: () => {
      reapplyCalls.push("reapply");
      return Promise.resolve(null);
    },
  });
  const ok = await rejected.report({
    ok: true,
    finished: true,
    messageId: "assistant-1",
    userMessageId: "user-1",
    text: "worker answer",
  });
  await new Promise(setImmediate);
  assert.equal(ok, false, "the rejected ACK still fails the settlement");
  assert.deepEqual(reapplyCalls, ["reapply"], "the provider auto-title must still be replaced");

  const skippedCalls = [];
  const skipped = settlementHarness({
    sessionRef: "br_abc",
    generation: 7,
    accepted: "user-1",
    reapply: () => {
      skippedCalls.push("reapply");
      return Promise.resolve(null);
    },
  });
  assert.equal(await skipped.report({ ok: true, finished: true, messageId: "assistant-1" }), false);
  await new Promise(setImmediate);
  assert.deepEqual(skippedCalls, [], "an unprovable settlement never arms a provider title write");
});

test("settlement has no physical tab focus dependency", () => {
  assert.doesNotMatch(settlementSource, /document\.hidden|tabs\.update|tabs\.get|active:\s*true|chrome\.tabs/);
  assert.match(settlementSource, /sendBg\(\{/);
});

test("background posts trusted result settlement through the existing registry IPC", async () => {
  const calls = [];
  const postBrowserRegistry = async (payload) => {
    calls.push(payload);
    return { ok: true, result_settled: true, replayed: false };
  };
  const post = new Function(
    "postBrowserRegistry",
    `${postSource}; return postBrowserDispatchResult;`,
  )(postBrowserRegistry);
  const result = await post({
    dispatch_id: TEST_DISPATCH_ID,
    provider: "chatgpt",
    session_ref: "br_abc",
    expected_generation: 7,
    accepted_user_message_ref: "user-1",
    assistant_message_ref: "assistant-1",
    assistant_text: "worker answer",
  });
  assert.deepEqual(calls, [{
    operation: "dispatch.result",
    dispatch_id: TEST_DISPATCH_ID,
    provider: "chatgpt",
    session_ref: "br_abc",
    expected_generation: 7,
    accepted_user_message_ref: "user-1",
    assistant_message_ref: "assistant-1",
    assistant_text: "worker answer",
  }]);
  assert.equal(result.ok, true);
  assert.equal(result.result_settled, true);
});

test("background handles h2w_browser_result and never blocks on tab focus", () => {
  assert.match(backgroundSource, /msg\?\.type === "h2w_browser_result"/);
  const handlerStart = backgroundSource.indexOf('msg?.type === "h2w_browser_result"');
  const handlerEnd = backgroundSource.indexOf('if (msg?.type === "h2w_turn_ended")', handlerStart);
  assert.ok(handlerStart >= 0 && handlerEnd > handlerStart, "result handler must remain extractable");
  const handler = backgroundSource.slice(handlerStart, handlerEnd);
  assert.match(handler, /postBrowserDispatchResult\(/);
  assert.match(handler, /browser_result_fields_incomplete/);
  assert.doesNotMatch(handler, /document\.hidden|chrome\.tabs/);
});

function observationHarness({
  accepted = true,
  recovered = null,
  snapshots = [],
  sends = [],
  domCandidates = [],
  unmatchedGraceMs = 0,
} = {}) {
  let now = 10000;
  let route = "chatgpt:/c/worker";
  let probes = 0;
  let callback;
  let currentDomCandidate = null;
  const sent = [];
  const assignments = new Map();
  if (accepted) assignments.set("br_worker", {
    dispatchId: TEST_DISPATCH_ID,
    generation: 7,
    acceptedUserMessageRef: "user-1",
    reportedAssistantRef: null,
    unmatchedGraceUntil: unmatchedGraceMs > 0 ? now + unmatchedGraceMs : null,
  });
  const routeStart = wakeSource.indexOf("  function startConversationRouteWatch() {");
  const routeEnd = wakeSource.indexOf("  function assistantSignature", routeStart);
  const observe = new Function(
    "registeredBrowserSessionRef", "registeredBrowserGeneration", "registeredConvKey",
    "acceptedDispatchAssignments", "sendBg", "ADAPTER", "fetchChatGptConversationSnapshot",
    "chatGptDomTurnSequence", "isTurnInProgress", "Date", "mountHiddenIdleInterval", "document", "window", "recovered",
    `${settlementSource}\nconst maybeRefreshBrowserPendingDispatchAssignment = () => {};\n${wakeSource.slice(routeStart, routeEnd)}\nrestoreBrowserResultAssignment(recovered); startConversationRouteWatch(); return observeBrowserResultSettlement;`,
  )("br_worker", 7, route, assignments, async (payload) => {
    sent.push(payload);
    return sends.shift() || { ok: true };
  }, { name: "chatgpt", getConversationKey: () => route }, async () => {
    probes += 1;
    const snapshot = snapshots.shift();
    return typeof snapshot === "function" ? snapshot() : snapshot;
  }, () => {
    if (!currentDomCandidate) return [];
    if (Array.isArray(currentDomCandidate.turns)) return currentDomCandidate.turns;
    return [
      {
        role: "user",
        messageId: currentDomCandidate.userMessageId || null,
        text: currentDomCandidate.userText || "user",
        messageAt: null,
      },
      {
        role: "assistant",
        messageId: currentDomCandidate.messageId || null,
        text: currentDomCandidate.text || "",
        messageAt: null,
      },
    ];
  }, () => {
    const candidate = domCandidates.shift();
    currentDomCandidate = typeof candidate === "function" ? candidate() : candidate || null;
    return currentDomCandidate?.inProgress === true;
  }, { now: () => now }, (fn) => { callback = fn; }, { hidden: true, addEventListener() {} }, { addEventListener() {} }, recovered);
  return { observe, sent, assignments, tick: () => callback(), advance: (ms = 5000) => { now += ms; }, navigate: () => { route = "chatgpt:/c/other"; }, probes: () => probes };
}

function providerObservationHarness({
  candidate = null,
  acceptedUserMessageRef =
    "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:user:2",
  inProgress = false,
} = {}) {
  let now = 10000;
  const route = "https://claude.ai/chat/123e4567-e89b-12d3-a456-426614174000";
  const sent = [];
  const assignments = new Map([["br_worker", {
    dispatchId: TEST_DISPATCH_ID,
    generation: 7,
    acceptedUserMessageRef,
    reportedAssistantRef: null,
    unmatchedGraceUntil: null,
  }]]);
  const domCandidate = candidate || {
    ok: true,
    currentNodeRole: "assistant",
    finished: true,
    messageId: "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:assistant:3",
    userMessageId: acceptedUserMessageRef,
    text: "final Claude answer",
  };
  const observe = new Function(
    "registeredBrowserSessionRef",
    "registeredBrowserGeneration",
    "registeredConvKey",
    "acceptedDispatchAssignments",
    "sendBg",
    "ADAPTER",
    "fetchChatGptConversationSnapshot",
    "chatGptDomTurnSequence",
    "isTurnInProgress",
    "Date",
    `${settlementSource}; return observeBrowserResultSettlement;`,
  )(
    "br_worker",
    7,
    route,
    assignments,
    async (payload) => {
      sent.push(payload);
      return { ok: true };
    },
    {
      name: "claude",
      getConversationKey: () => route,
      getResultSettlementSnapshot: () => domCandidate,
    },
    async () => {
      throw new Error("Claude settlement must not fetch ChatGPT snapshots");
    },
    () => {
      throw new Error("Claude settlement must not use ChatGPT DOM turn parsing");
    },
    () => inProgress,
    { now: () => now },
  );
  return {
    observe,
    sent,
    assignments,
    advance: (ms = 1000) => { now += ms; },
  };
}

test("user gets durable Claude settlement | Given one exact accepted user ref | When the same finalized assistant candidate is observed twice | Then the durable result is written once", async () => {
  const h = providerObservationHarness();
  assert.equal(await h.observe(), false);
  assert.equal(h.sent.length, 0);
  h.advance(1000);
  assert.equal(await h.observe(), true);
  assert.deepEqual(h.sent, [{
    type: "h2w_browser_result",
    dispatch_id: TEST_DISPATCH_ID,
    provider: "claude",
    session_ref: "br_worker",
    generation: 7,
    accepted_user_message_ref:
      "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:user:2",
    assistant_message_ref:
      "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:assistant:3",
    assistant_text: "final Claude answer",
  }]);
});

test("user never gets a mismatched Claude settlement | Given one accepted user ref | When the assistant candidate is bound to another user ref | Then no durable result is reported", async () => {
  const h = providerObservationHarness({
    candidate: {
      ok: true,
      currentNodeRole: "assistant",
      finished: true,
      messageId: "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:assistant:3",
      userMessageId: "claude-dom-v1:123e4567-e89b-12d3-a456-426614174000:user:0",
      text: "wrong turn",
    },
  });
  assert.equal(await h.observe(), false);
  h.advance(1000);
  assert.equal(await h.observe(), false);
  assert.equal(h.sent.length, 0);
});

const completedWorkerSnapshot = {
  ok: true, currentNodeRole: "assistant", finished: true,
  messageId: "assistant-1", userMessageId: "user-1", text: "worker answer",
};

test("route watch settles a hidden browser worker without native binding or automation", async () => {
  const h = observationHarness({ snapshots: [{ ...completedWorkerSnapshot, finished: false }, completedWorkerSnapshot] });
  h.tick();
  await new Promise(setImmediate);
  assert.equal(h.sent.length, 0);
  h.advance();
  h.tick();
  await new Promise(setImmediate);
  assert.equal(h.sent.length, 1);
  assert.equal(h.sent[0].accepted_user_message_ref, "user-1");
  h.advance();
  h.tick();
  await new Promise(setImmediate);
  assert.equal(h.sent.length, 1);
  assert.equal(h.probes(), 2);
});

test("a finalized assistant ancestor settles even when ChatGPT current node is a hidden tool node", async () => {
  const h = observationHarness({
    snapshots: [{
      ...completedWorkerSnapshot,
      currentNodeRole: "tool",
    }],
  });
  assert.equal(await h.observe(), true);
  assert.equal(h.sent.length, 1);
  assert.equal(h.sent[0].accepted_user_message_ref, "user-1");
  assert.equal(h.sent[0].assistant_message_ref, "assistant-1");
  assert.equal(h.sent[0].generation, 7);
});

test("accepted worker result retries a failed acknowledgement and throttles probes", async () => {
  const h = observationHarness({ snapshots: [completedWorkerSnapshot, completedWorkerSnapshot], sends: [{ ok: false }, { ok: true }] });
  assert.equal(await h.observe(), false);
  assert.equal(await h.observe(), false);
  assert.equal(h.probes(), 1);
  h.advance(10000);
  assert.equal(await h.observe(), true);
  assert.equal(h.sent.length, 2);
});

test("reopened worker recovers exact finalized result without an in-memory assignment", async () => {
  const h = observationHarness({ accepted: false, recovered: { dispatch_id: TEST_DISPATCH_ID, generation: 6, accepted_user_message_ref: "user-1" }, snapshots: [completedWorkerSnapshot] });
  assert.equal(await h.observe(), true);
  assert.equal(h.sent[0].session_ref, "br_worker");
  assert.equal(h.sent[0].generation, 6);
});

test("rate-limited provider snapshot settles only after an exact stable DOM turn candidate", async () => {
  const dom = {
    messageId: "assistant-dom-1",
    userMessageId: "user-1",
    text: "final DOM worker answer",
  };
  const h = observationHarness({
    snapshots: [{ ok: false, reason: "http-429" }, { ok: false, reason: "http-429" }],
    domCandidates: [dom, dom],
  });
  assert.equal(await h.observe(), false);
  assert.equal(h.sent.length, 0);
  h.advance(1000);
  assert.equal(await h.observe(), true);
  assert.equal(h.sent.length, 1);
  assert.equal(h.sent[0].accepted_user_message_ref, "user-1");
  assert.equal(h.sent[0].assistant_message_ref, "assistant-dom-1");
  assert.equal(h.sent[0].assistant_text, "final DOM worker answer");
});

test("rate-limited provider snapshot never settles a mismatched DOM user turn", async () => {
  const dom = {
    messageId: "assistant-dom-1",
    userMessageId: "other-user",
    text: "wrong turn",
  };
  const h = observationHarness({
    snapshots: [{ ok: false, reason: "http-429" }, { ok: false, reason: "http-429" }],
    domCandidates: [dom, dom],
  });
  assert.equal(await h.observe(), false);
  h.advance(1000);
  assert.equal(await h.observe(), false);
  assert.equal(h.sent.length, 0);
});

test("rate-limited provider snapshot never pairs an assistant that precedes the accepted DOM user turn", async () => {
  const stale = {
    turns: [
      { role: "assistant", messageId: "assistant-old", text: "old answer", messageAt: null },
      { role: "user", messageId: "user-1", text: "accepted prompt", messageAt: null },
    ],
  };
  const h = observationHarness({
    snapshots: [{ ok: false, reason: "http-429" }, { ok: false, reason: "http-429" }],
    domCandidates: [stale, stale],
  });
  assert.equal(await h.observe(), false);
  h.advance(1000);
  assert.equal(await h.observe(), false);
  assert.equal(h.sent.length, 0);
});

test("rate-limited provider snapshot never settles while DOM generation is still in progress", async () => {
  const h = observationHarness({
    snapshots: [{ ok: false, reason: "http-429" }],
    domCandidates: [{
      messageId: "assistant-dom-1",
      userMessageId: "user-1",
      text: "partial answer",
      inProgress: true,
    }],
  });
  assert.equal(await h.observe(), false);
  assert.equal(h.sent.length, 0);
});

test("ChatGPT DOM fallback recognizes current data-turn structure without treating assistant turn-id as message-id", () => {
  const start = wakeSource.indexOf("  function domMessageSnapshotFromElement(el, role) {");
  const end = wakeSource.indexOf("\n  function latestDomAssistantSnapshot()", start);
  assert.ok(start >= 0 && end > start);
  const source = wakeSource.slice(start, end);
  assert.match(source, /section\[data-turn=/);
  assert.match(source, /data-turn-id/);
  assert.match(source, /const exactMessageId = authored/);
  assert.match(source, /role === "user" \? turnId : null/);
  assert.match(source, /exactMessageId: Boolean\(exactMessageId\)/);
  assert.match(source, /function chatGptDomTurnSequence\(\)/);
});

test("ChatGPT dispatch accepts only a changed exact DOM user message identity when snapshot lookup is unavailable", () => {
  const start = wakeSource.indexOf("  // The exact Unicode White_Space set Rust");
  const end = wakeSource.indexOf("\n  function providerCanonicalConversationObserved()", start);
  assert.ok(start >= 0 && end > start, "exact DOM accepted-user helper must remain extractable");
  const helpers = new Function(
    `${wakeSource.slice(start, end)}; return { exactDomAcceptedUserMessageRef, providerUserTextMatchesSubmitted };`,
  )();
  const { exactDomAcceptedUserMessageRef, providerUserTextMatchesSubmitted } = helpers;
  const before = { messageId: "user-old", exactMessageId: true, text: "old" };
  assert.equal(exactDomAcceptedUserMessageRef(before, {
    messageId: "user-new",
    exactMessageId: true,
    text: "Reply with exactly ACK and nothing else.",
  }, "Reply with exactly ACK and nothing else."), "user-new");
  assert.equal(exactDomAcceptedUserMessageRef(before, {
    messageId: "turn-only",
    exactMessageId: false,
    text: "Reply with exactly ACK and nothing else.",
  }, "Reply with exactly ACK and nothing else."), null);
  assert.equal(exactDomAcceptedUserMessageRef(before, {
    messageId: "user-old",
    exactMessageId: true,
    text: "Reply with exactly ACK and nothing else.",
  }, "Reply with exactly ACK and nothing else."), null);
  assert.equal(exactDomAcceptedUserMessageRef(before, {
    messageId: "user-new",
    exactMessageId: true,
    text: "different prompt",
  }, "Reply with exactly ACK and nothing else."), null);
  // A short foreign turn that merely occurs inside the outgoing prompt is not
  // this submit's acceptance; the old 120-character overlap accepted it.
  assert.equal(exactDomAcceptedUserMessageRef(
    { messageId: "user-old", exactMessageId: true, text: "old" },
    { messageId: "user-ok", exactMessageId: true, text: "ok" },
    "Please reply with ok once the patch is ready.",
  ), null);
  assert.equal(providerUserTextMatchesSubmitted("ok", {
    messageText: "Please reply with ok once the patch is ready.",
    composer: "",
    selectedApps: [],
  }), false);
  // The named App mention token in front of the body is still the same turn.
  assert.equal(providerUserTextMatchesSubmitted("herdr ship the patch", {
    messageText: "ship the patch",
    composer: "",
    selectedApps: ["herdr"],
  }), true);
  assert.equal(providerUserTextMatchesSubmitted("herdr ship the p", {
    messageText: "ship the patch",
    composer: "",
    selectedApps: ["herdr"],
  }), false);
  // Whitespace re-rendering is the only tolerated difference.
  assert.equal(providerUserTextMatchesSubmitted("ship the\n\npatch", {
    messageText: "ship the patch",
    composer: "",
    selectedApps: [],
  }), true);
  // #888: ProseMirror link node / autolink / scheme-stripped URL rendering matches exact submitted URL.
  assert.equal(providerUserTextMatchesSubmitted(
    "Inspect [https://www.doubao.com/chat/38452683015136514](https://www.doubao.com/chat/38452683015136514) now",
    {
      messageText: "Inspect https://www.doubao.com/chat/38452683015136514 now",
      composer: "",
      selectedApps: [],
    },
  ), true);
  assert.equal(providerUserTextMatchesSubmitted(
    "Inspect www.doubao.com/chat/38452683015136514 now",
    {
      messageText: "Inspect https://www.doubao.com/chat/38452683015136514 now",
      composer: "",
      selectedApps: [],
    },
  ), true);
  assert.equal(providerUserTextMatchesSubmitted(
    "Inspect https://www.doubao.com/chat/99999999999999999 now",
    {
      messageText: "Inspect https://www.doubao.com/chat/38452683015136514 now",
      composer: "",
      selectedApps: [],
    },
  ), false);
  assert.match(wakeSource, /serverAdvanced\s*\n?\s*\? afterServer\.userMessageId/);
  assert.doesNotMatch(wakeSource.slice(start, end), /slice\(0, 120\)/);
});

test("late accepted-dispatch observation preserves an already reported assistant identity", () => {
  const assignmentMarker = wakeSource.indexOf("const currentAssignment = acceptedDispatchAssignments.get(registeredBrowserSessionRef);");
  const start = wakeSource.lastIndexOf('if (typeof acceptedUserMessageRef === "string" && acceptedUserMessageRef', assignmentMarker);
  const end = wakeSource.indexOf("      const assistantAdvanced = Boolean(", start);
  assert.ok(assignmentMarker >= 0 && start >= 0 && end > start, "accepted assignment write must remain extractable");
  const apply = new Function(
    "acceptedDispatchAssignments",
    "registeredBrowserSessionRef",
    "expectedGeneration",
    "acceptedUserMessageRef",
    "dispatchId",
    "creatingSession",
    `${wakeSource.slice(start, end)}; return acceptedDispatchAssignments.get(registeredBrowserSessionRef);`,
  );
  const assignments = new Map([["br_worker", {
    dispatchId: TEST_DISPATCH_ID,
    generation: 7,
    acceptedUserMessageRef: "user-1",
    reportedAssistantRef: "assistant-1",
  }]]);
  assert.deepEqual(apply(assignments, "br_worker", 7, "user-1", TEST_DISPATCH_ID, false), {
    dispatchId: TEST_DISPATCH_ID,
    generation: 7,
    acceptedUserMessageRef: "user-1",
    reportedAssistantRef: "assistant-1",
    unmatchedGraceUntil: null,
  });
  assert.deepEqual(apply(assignments, "br_worker", 7, "user-2", TEST_DISPATCH_ID, false), {
    dispatchId: TEST_DISPATCH_ID,
    generation: 7,
    acceptedUserMessageRef: "user-2",
    reportedAssistantRef: null,
    unmatchedGraceUntil: null,
  });
});

test("in-flight result observation cannot cross a conversation route change", async () => {
  let resolve;
  const h = observationHarness({ snapshots: [() => new Promise((done) => { resolve = done; })] });
  const first = h.observe();
  h.advance();
  assert.equal(await h.observe(), false);
  assert.equal(h.probes(), 1);
  h.navigate();
  resolve(completedWorkerSnapshot);
  assert.equal(await first, false);
  assert.equal(h.sent.length, 0);
});

test("an older result ACK preserves a newer accepted worker assignment", async () => {
  let resolve;
  const h = settlementHarness({ sessionRef: "br_worker", generation: 7, accepted: "user-1", sends: [() => new Promise((done) => { resolve = done; })] });
  const report = h.report(completedWorkerSnapshot);
  const newer = { dispatchId: `bd_${"b".repeat(64)}`, generation: 7, acceptedUserMessageRef: "user-2", reportedAssistantRef: null };
  h.acceptedDispatchAssignments.set("br_worker", newer);
  resolve({ ok: true });
  assert.equal(await report, true);
  assert.deepEqual(h.acceptedDispatchAssignments.get("br_worker"), newer);
});

test("ordinary registered pages with no assignment perform no provider probes", async () => {
  const h = observationHarness({ accepted: false });
  for (let i = 0; i < 100; i += 1) { await h.observe(); h.advance(60000); }
  assert.equal(h.probes(), 0);
  assert.equal(h.sent.length, 0);
});

test("recovered assignment survives more than three transient result failures", async () => {
  const h = observationHarness({ accepted: false, recovered: { dispatch_id: TEST_DISPATCH_ID, generation: 6, accepted_user_message_ref: "user-1" }, snapshots: Array(5).fill(completedWorkerSnapshot), sends: [...Array(4).fill({ ok: false, error: "browser-registry-http-503" }), { ok: true }] });
  for (let i = 0; i < 4; i += 1) { assert.equal(await h.observe(), false); h.advance(60000); }
  assert.equal(await h.observe(), true);
  assert.equal(h.sent.length, 5);
  assert.ok(h.sent.every((message) => message.generation === 6));
});

test("session.create settlement survives unmatched results while dispatch persistence is in grace", async () => {
  assert.match(
    wakeSource,
    /unmatchedGraceUntil:\s*creatingSession\s*\?\s*Date\.now\(\) \+ BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS/,
  );
  const h = observationHarness({
    unmatchedGraceMs: 5 * 60 * 1000,
    snapshots: Array(5).fill(completedWorkerSnapshot),
    sends: [...Array(4).fill({ ok: false, error: "browser_dispatch_result_unmatched" }), { ok: true }],
  });
  for (let i = 0; i < 4; i += 1) { assert.equal(await h.observe(), false); h.advance(60000); }
  assert.equal(await h.observe(), true);
  assert.equal(h.sent.length, 5);
});

test("session.create re-registers boundedly until its synthesized pending dispatch is discoverable", () => {
  assert.match(wakeSource, /function armBrowserPendingDispatchRefresh\(reservationRef\)/);
  assert.match(wakeSource, /until:\s*Date\.now\(\) \+ BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS/);
  assert.match(wakeSource, /refresh\.retryMs = Math\.min\(refresh\.retryMs \* 2, 30000\)/);
  assert.match(wakeSource, /registerCurrentConversation\("session-create-pending-dispatch"\)/);
  assert.match(wakeSource, /response\?\.browser_pending_dispatch\s*\|\|\s*\/\^bd_\[0-9a-f\]\{64\}\$\/\.test\(String\(acceptedDispatchAssignments\.get\(registeredBrowserSessionRef\)\?\.dispatchId/);
  // A create assignment recorded before the runtime dispatch exists adopts it
  // only on an exact accepted-message and generation match.
  assert.match(wakeSource, /current && !current\.dispatchId\s*&& current\.acceptedUserMessageRef === pending\.accepted_user_message_ref\s*&& current\.generation === pending\.generation/);
  assert.match(wakeSource, /maybeRefreshBrowserPendingDispatchAssignment\(\);/);
});

test("persistent identity rejection stops retries but a new assignment can proceed", async () => {
  const h = observationHarness({ snapshots: [...Array(3).fill(completedWorkerSnapshot), { ...completedWorkerSnapshot, userMessageId: "user-2", messageId: "assistant-2" }], sends: [...Array(3).fill({ ok: false, error: "browser_dispatch_result_unmatched" }), { ok: true }] });
  for (let i = 0; i < 10; i += 1) { await h.observe(); h.advance(60000); }
  assert.equal(h.probes(), 3);
  assert.equal(h.sent.length, 3);
  h.assignments.set("br_worker", { dispatchId: `bd_${"b".repeat(64)}`, generation: 7, acceptedUserMessageRef: "user-2", reportedAssistantRef: null });
  assert.equal(await h.observe(), true);
  assert.equal(h.sent.length, 4);
});

test("user dispatches to a hidden worker | Given a hidden session.create worker tab | When its pending dispatch identity changes | Then the tab still refreshes that identity", () => {
  const route = wakeSource.slice(wakeSource.indexOf("  function startConversationRouteWatch() {"));
  const refreshAt = route.indexOf("maybeRefreshBrowserPendingDispatchAssignment();");
  const hiddenAt = route.indexOf("if (document.hidden) return;");
  assert.ok(refreshAt > 0 && hiddenAt > refreshAt, "refresh must run before the hidden-tab early return");
  const fn = wakeSource.slice(wakeSource.indexOf("  function maybeRefreshBrowserPendingDispatchAssignment() {"),
    wakeSource.indexOf("  function scheduleDurableArchiveRetryWake("));
  assert.doesNotMatch(fn, /document\.hidden/);
  assert.match(fn, /Date\.now\(\) >= refresh\.until/);
});

test("user dispatches to a hidden worker | Given a hidden worker tab on the create route | When the route moves to the concrete conversation | Then the tab re-registers", () => {
  const route = wakeSource.slice(wakeSource.indexOf("  function startConversationRouteWatch() {"),
    wakeSource.indexOf("  function assistantSignature("));
  const hidden = route.slice(route.indexOf("if (document.hidden) {"), route.indexOf("const convKey = ADAPTER.getConversationKey();"));
  assert.match(hidden, /hiddenKey !== registeredConvKey && !hiddenRouteRegistrationInFlight/);
  assert.match(hidden, /registerCurrentConversation\("poll-hidden"\)/);
  assert.doesNotMatch(hidden, /ensureQueuedInsertButton|app-identity/);
});

test("user never reports a wrong-account settlement from direct report, snapshot turn, or backfill | Given an accepted ChatGPT dispatch registered to account A | When live account switches to account B or becomes unavailable before or during reportBrowserResultSettlement, h2w_snapshot_turn, or backfillCurrentChatGptContinuity | Then zero h2w_browser_result messages are sent, title reapply does not run, and stale registration is cleared", { timeout: 10000 }, async () => {
  const snapshotStart = wakeSource.indexOf('      if (msg?.type === "h2w_snapshot_turn") {');
  const snapshotEnd = wakeSource.indexOf('      if (msg?.type === "h2w_handoff_prompt") {', snapshotStart);
  assert.ok(snapshotStart >= 0 && snapshotEnd > snapshotStart, "h2w_snapshot_turn handler must remain extractable");
  const snapshotSource = wakeSource.slice(snapshotStart, snapshotEnd);

  const backfillStart = wakeSource.indexOf("  async function backfillCurrentChatGptContinuity(");
  const backfillEnd = wakeSource.indexOf("  async function browserAccountNativeIdentity()", backfillStart);
  assert.ok(backfillStart >= 0 && backfillEnd > backfillStart, "backfillCurrentChatGptContinuity must remain extractable");
  const backfillSource = wakeSource.slice(backfillStart, backfillEnd);

  const buildAccountHarness = ({ liveAccountFn, initialAccount = "acct-A" } = {}) => {
    const sent = [];
    const resultPosts = [];
    const reapplyCalls = [];
    const resetCalls = [];
    const assignments = new Map([[
      "br_sess_A",
      {
        dispatchId: TEST_DISPATCH_ID,
        generation: 7,
        acceptedUserMessageRef: "user-msg-1",
        reportedAssistantRef: null,
      },
    ]]);
    const state = {
      registeredBrowserSessionRef: "br_sess_A",
      registeredBrowserGeneration: 7,
      registeredConvKey: "https://chatgpt.com/c/conv-1",
      registeredAccountNativeIdentity: initialAccount,
    };
    const sendBg = async (payload) => {
      sent.push(payload);
      if (payload?.type === "h2w_browser_result") resultPosts.push(payload);
      if (payload?.type === "h2w_continuity_backfill") return { ok: true };
      return { ok: true };
    };
    const adapter = {
      name: "chatgpt",
      getConversationKey: () => state.registeredConvKey || "https://chatgpt.com/c/conv-1",
      getAccountObservation: () => liveAccountFn(),
    };
    const resetRegistrationOnAccountSwitch = (nextAccount) => {
      resetCalls.push(nextAccount);
      state.registeredBrowserSessionRef = null;
      state.registeredBrowserGeneration = null;
      state.registeredAccountNativeIdentity = null;
      state.registeredConvKey = null;
    };
    const serverSnapshot = {
      ok: true,
      currentNodeRole: "assistant",
      finished: true,
      messageId: "assistant-msg-1",
      userMessageId: "user-msg-1",
      userText: "user prompt",
      text: "  final worker answer  ",
      transcript: [],
    };
    const factory = new Function(
      "state",
      "acceptedDispatchAssignments",
      "sendBg",
      "ADAPTER",
      "outerResetRegistrationOnAccountSwitch",
      "reapplyChatGptConversationTitleAfterSettlement",
      "fetchChatGptConversationSnapshot",
      "lastMessageByRole",
      "isComposerGenerating",
      "isTurnInProgress",
      "updateContextPressure",
      "CONTEXT_PRESSURE",
      "visibleConversationLimitSignal",
      "looksLikeSubstantiveReply",
      "domConversationTranscript",
      "chatGptConversationId",
      "latestDomMessageSnapshot",
      "normText",
      "CONVERSATION_HEALTH",
      "conversationHealth",
      "wait",
      `
      let registeredBrowserSessionRef = state.registeredBrowserSessionRef;
      let registeredBrowserGeneration = state.registeredBrowserGeneration;
      let registeredConvKey = state.registeredConvKey;
      let registeredAccountNativeIdentity = state.registeredAccountNativeIdentity;
      const syncOut = () => {
        state.registeredBrowserSessionRef = registeredBrowserSessionRef;
        state.registeredBrowserGeneration = registeredBrowserGeneration;
        state.registeredConvKey = registeredConvKey;
        state.registeredAccountNativeIdentity = registeredAccountNativeIdentity;
      };
      const resetRegistrationOnAccountSwitch = (next) => {
        outerResetRegistrationOnAccountSwitch(next);
        registeredBrowserSessionRef = state.registeredBrowserSessionRef;
        registeredBrowserGeneration = state.registeredBrowserGeneration;
        registeredConvKey = state.registeredConvKey;
        registeredAccountNativeIdentity = state.registeredAccountNativeIdentity;
      };
      ${settlementSource}
      const continuityBackfillInFlight = new Set();
      ${backfillSource}
      const runSnapshotTurn = async () => {
        const msg = { type: "h2w_snapshot_turn" };
        let responseOut = null;
        let resolvedDone;
        const done = new Promise((r) => { resolvedDone = r; });
        const sendResponse = (res) => { responseOut = res; resolvedDone(res); };
        ${snapshotSource}
        await done;
        return responseOut;
      };
      return {
        report: async (snap) => {
          const ok = await reportBrowserResultSettlement(snap);
          syncOut();
          return ok;
        },
        runSnapshotTurn,
        backfill: async () => {
          const res = await backfillCurrentChatGptContinuity("https://chatgpt.com/c/conv-1", "test");
          syncOut();
          return res;
        },
      };
      `,
    );
    const wrappedResetOuter = (next) => resetRegistrationOnAccountSwitch(next);
    const api = factory(
      state,
      assignments,
      sendBg,
      adapter,
      wrappedResetOuter,
      async () => { reapplyCalls.push("reapply"); return null; },
      async () => serverSnapshot,
      () => "assistant",
      () => false,
      () => false,
      async () => null,
      null,
      () => false,
      () => true,
      () => [],
      () => "conv-1",
      (role) => (role === "user"
        ? { messageId: "user-msg-1", text: "user prompt", messageAt: 100 }
        : { messageId: "assistant-msg-1", text: "final worker answer", messageAt: 200 }),
      (v) => String(v || "").trim(),
      null,
      null,
      async () => {},
    );
    return { ...api, state, assignments, sent, resultPosts, reapplyCalls, resetCalls };
  };

  const validSnapshot = {
    ok: true,
    currentNodeRole: "assistant",
    finished: true,
    messageId: "assistant-msg-1",
    userMessageId: "user-msg-1",
    text: "  final worker answer  ",
  };

  // 1. Direct report with switched account B
  const switched = buildAccountHarness({ liveAccountFn: async () => ({ nativeIdentity: "acct-B" }) });
  assert.equal(await switched.report(validSnapshot), false);
  assert.equal(switched.resultPosts.length, 0);
  assert.equal(switched.reapplyCalls.length, 0);
  assert.deepEqual(switched.resetCalls, ["acct-B"]);
  assert.equal(switched.state.registeredBrowserSessionRef, null);
  assert.equal(switched.assignments.get("br_sess_A").reportedAssistantRef, null);

  // 2. Direct report with unavailable account
  const unavailable = buildAccountHarness({ liveAccountFn: async () => ({ nativeIdentity: null }) });
  assert.equal(await unavailable.report(validSnapshot), false);
  assert.equal(unavailable.resultPosts.length, 0);
  assert.equal(unavailable.reapplyCalls.length, 0);
  assert.deepEqual(unavailable.resetCalls, [null]);
  assert.equal(unavailable.state.registeredBrowserSessionRef, null);

  // 3. Account switches mid-flight while getAccountObservation is pending
  let resolveObs;
  const midSwitch = buildAccountHarness({
    liveAccountFn: () => new Promise((resolve) => { resolveObs = resolve; }),
  });
  const pendingReport = midSwitch.report(validSnapshot);
  resolveObs({ nativeIdentity: "acct-B" });
  assert.equal(await pendingReport, false);
  assert.equal(midSwitch.resultPosts.length, 0);

  // 4. h2w_snapshot_turn direct settlement path under account B
  const snapHarness = buildAccountHarness({ liveAccountFn: async () => ({ nativeIdentity: "acct-B" }) });
  await snapHarness.runSnapshotTurn();
  await new Promise(setImmediate);
  assert.equal(snapHarness.resultPosts.length, 0);

  // 5. backfillCurrentChatGptContinuity direct settlement path under account B
  const backfillHarness = buildAccountHarness({ liveAccountFn: async () => ({ nativeIdentity: "acct-B" }) });
  await backfillHarness.backfill();
  await new Promise(setImmediate);
  assert.equal(backfillHarness.resultPosts.length, 0);
  assert.equal(
    backfillHarness.sent.filter((m) => m?.type === "h2w_continuity_backfill").length,
    0,
  );

  // 6. Positive control: account A settles once and replays locally idempotently
  const positive = buildAccountHarness({ liveAccountFn: async () => ({ nativeIdentity: "acct-A" }) });
  assert.equal(await positive.report({
    ok: true,
    finished: true,
    messageId: "assistant-msg-1",
    userMessageId: "user-msg-1",
    text: "  final worker answer  ",
  }), true);
  assert.equal(await positive.report({
    ok: true,
    finished: true,
    messageId: "assistant-msg-1",
    userMessageId: "user-msg-1",
    text: "  final worker answer  ",
  }), true);
  assert.deepEqual(positive.resultPosts, [{
    type: "h2w_browser_result",
    dispatch_id: TEST_DISPATCH_ID,
    provider: "chatgpt",
    session_ref: "br_sess_A",
    generation: 7,
    accepted_user_message_ref: "user-msg-1",
    assistant_message_ref: "assistant-msg-1",
    assistant_text: "final worker answer",
  }]);
});

test("user blocks wrong-account Grok settlement before DOM fallback | Given an accepted Grok dispatch registered to account A with a summary-mismatched DOM on account B | When observeBrowserResultSettlement runs | Then live account verification blocks account B before Grok getResultSettlementSnapshot runs and zero result is reported", { timeout: 10000 }, async () => {
  let now = 10000;
  let liveAccount = "acct-B";
  let domFallbackCalls = 0;
  const sent = [];
  const route = "https://grok.com/c/123e4567-e89b-12d3-a456-426614174000";
  const acceptedRef = "grok-dom-v1:123e4567-e89b-12d3-a456-426614174000:user:0:tdeadbeef";
  const assignments = new Map([[
    "br_grok_A",
    {
      dispatchId: TEST_DISPATCH_ID,
      generation: 7,
      acceptedUserMessageRef: acceptedRef,
      reportedAssistantRef: null,
      unmatchedGraceUntil: null,
    },
  ]]);
  const observe = new Function(
    "registeredBrowserSessionRef",
    "registeredBrowserGeneration",
    "registeredConvKey",
    "registeredAccountNativeIdentity",
    "acceptedDispatchAssignments",
    "sendBg",
    "ADAPTER",
    "fetchChatGptConversationSnapshot",
    "chatGptDomTurnSequence",
    "isTurnInProgress",
    "Date",
    `${settlementSource}; return observeBrowserResultSettlement;`,
  )(
    "br_grok_A",
    7,
    route,
    "acct-A",
    assignments,
    async (payload) => { sent.push(payload); return { ok: true }; },
    {
      name: "grok",
      getConversationKey: () => route,
      getAccountObservation: async () => ({ nativeIdentity: liveAccount }),
      getResultSettlementSnapshot: () => {
        domFallbackCalls += 1;
        return {
          ok: true,
          currentNodeRole: "assistant",
          finished: true,
          messageId: "grok-dom-v1:123e4567-e89b-12d3-a456-426614174000:assistant:1",
          userMessageId: acceptedRef,
          text: "foreign account B answer on summary-mismatched DOM fallback",
        };
      },
    },
    async () => { throw new Error("Grok must not fetch ChatGPT snapshots"); },
    () => [],
    () => false,
    { now: () => now },
  );

  assert.equal(await observe(), false);
  assert.equal(domFallbackCalls, 0, "account B must be blocked before Grok DOM-order fallback runs");
  assert.equal(sent.length, 0);

  liveAccount = "acct-A";
  now += 5000;
  assert.equal(await observe(), false);
  assert.equal(domFallbackCalls, 1);
  now += 1000;
  assert.equal(await observe(), true);
  assert.equal(domFallbackCalls, 2);
  assert.equal(sent.length, 1);
  assert.equal(sent[0].provider, "grok");
  assert.equal(sent[0].session_ref, "br_grok_A");
});

function backgroundResultHarness({
  scopes = new Map(),
  sessionTargets = new Map(),
  tabStates = new Map(),
  experimentalEnabled = () => true,
  postImpl = async () => ({ ok: true, result_settled: true, replayed: false }),
} = {}) {
  const scopeFnStart = backgroundSource.indexOf("function browserResultScopeError(");
  const scopeFnEnd = backgroundSource.indexOf("function buildMainWorldIdentityFence(", scopeFnStart);
  assert.ok(scopeFnStart >= 0 && scopeFnEnd > scopeFnStart, "browserResultScopeError must remain extractable");
  const scopeFnSource = backgroundSource.slice(scopeFnStart, scopeFnEnd);

  const handlerStart = backgroundSource.indexOf('  if (msg?.type === "h2w_browser_result") {');
  const handlerEnd = backgroundSource.indexOf('  if (msg?.type === "h2w_turn_ended") {', handlerStart);
  assert.ok(handlerStart >= 0 && handlerEnd > handlerStart, "h2w_browser_result handler must remain extractable");
  const handlerSource = backgroundSource.slice(handlerStart, handlerEnd);

  const postCalls = [];
  const wrappedPost = async (payload) => {
    postCalls.push(payload);
    return postImpl(payload);
  };
  const providerTier = (site) => (["z.ai", "deepseek", "gemini"].includes(site) ? "experimental" : "core");

  const dispatch = new Function(
    "browserTabScopes",
    "browserSessionTargets",
    "tabRegistrationStates",
    "experimentalSiteEnabled",
    "getProviderEntry",
    "configReady",
    "postBrowserDispatchResult",
    `
    ${scopeFnSource}
    return async (msg, sender = { tab: { id: 10 }, frameId: 0, documentLifecycle: "active" }) => {
      let response = null;
      let doneResolve;
      const done = new Promise((r) => { doneResolve = r; });
      const sendResponse = (res) => { response = res; doneResolve(res); };
      const dispatched = (() => {
        ${handlerSource}
      })();
      if (!dispatched) return null;
      await done;
      return response;
    };
    `,
  )(
    scopes,
    sessionTargets,
    tabStates,
    experimentalEnabled,
    (site) => ({ tier: providerTier(site) }),
    Promise.resolve(),
    wrappedPost,
  );
  return { dispatch, postCalls };
}

test("user settles original dispatch generation across reload and replays idempotently | Given a dispatch created at generation 6 recovered after reload on registration generation 7 for account A | When account A settles and replays through wake and background | Then wake emits original generation 6, background accepts registration generation 7 for dispatch generation 6, and replay succeeds", { timeout: 10000 }, async () => {
  const sent = [];
  const assignments = new Map();
  const wakeApi = new Function(
    "registeredBrowserSessionRef",
    "registeredBrowserGeneration",
    "registeredConvKey",
    "registeredAccountNativeIdentity",
    "acceptedDispatchAssignments",
    "sendBg",
    "ADAPTER",
    `${settlementSource}; return { restoreBrowserResultAssignment, reportBrowserResultSettlement };`,
  )(
    "br_sess_A",
    7,
    "https://chatgpt.com/c/conv-1",
    "acct-A",
    assignments,
    async (payload) => { sent.push(payload); return { ok: true }; },
    {
      name: "chatgpt",
      getConversationKey: () => "https://chatgpt.com/c/conv-1",
      getAccountObservation: async () => ({ nativeIdentity: "acct-A" }),
    },
  );
  wakeApi.restoreBrowserResultAssignment({
    dispatch_id: TEST_DISPATCH_ID,
    generation: 6,
    accepted_user_message_ref: "user-1",
  });
  assert.equal(await wakeApi.reportBrowserResultSettlement({
    ok: true,
    finished: true,
    messageId: "assistant-1",
    userMessageId: "user-1",
    text: "reloaded answer",
  }), true);
  assert.equal(sent.length, 1);
  assert.equal(sent[0].generation, 6);
  assert.deepEqual(Object.keys(sent[0]).sort(), [
    "accepted_user_message_ref",
    "assistant_message_ref",
    "assistant_text",
    "dispatch_id",
    "generation",
    "provider",
    "session_ref",
    "type",
  ]);

  let replayCount = 0;
  const bg = backgroundResultHarness({
    scopes: new Map([[10, { provider: "chatgpt", accountRef: "br_acct_A", observationGeneration: 7 }]]),
    sessionTargets: new Map([["br_sess_A", { provider: "chatgpt", tabId: 10, accountRef: "br_acct_A", observationGeneration: 7 }]]),
    tabStates: new Map([[10, { identityStatus: "verified" }]]),
    postImpl: async () => {
      replayCount += 1;
      return { ok: true, result_settled: true, replayed: replayCount > 1 };
    },
  });

  const first = await bg.dispatch(sent[0]);
  const second = await bg.dispatch(sent[0]);
  assert.deepEqual(first, { ok: true, settled: true, replayed: false });
  assert.deepEqual(second, { ok: true, settled: true, replayed: true });
  assert.equal(bg.postCalls.length, 2);
  assert.equal(bg.postCalls[0].expected_generation, 6);
  assert.deepEqual(Object.keys(bg.postCalls[0]).sort(), [
    "accepted_user_message_ref",
    "assistant_message_ref",
    "assistant_text",
    "dispatch_id",
    "expected_generation",
    "provider",
    "session_ref",
  ]);
});

test("user never forwards wrong-account or disabled-site settlement in background while z.ai and deepseek need no account ref | Given background tab scopes, session targets, and site gates | When h2w_browser_result arrives from a mismatched account, missing identity, wrong session tab, or disabled experimental site | Then background rejects with zero runtime posts while enabled z.ai and deepseek settle without account_ref", { timeout: 10000 }, async () => {
  const baseMsg = {
    type: "h2w_browser_result",
    dispatch_id: TEST_DISPATCH_ID,
    provider: "chatgpt",
    session_ref: "br_sess_A",
    generation: 7,
    accepted_user_message_ref: "user-1",
    assistant_message_ref: "assistant-1",
    assistant_text: "answer",
  };

  // 1. Tab scope switched to account B while session target belongs to account A
  const acctMismatch = backgroundResultHarness({
    scopes: new Map([[10, { provider: "chatgpt", accountRef: "br_acct_B", observationGeneration: 7 }]]),
    sessionTargets: new Map([["br_sess_A", { provider: "chatgpt", tabId: 10, accountRef: "br_acct_A", observationGeneration: 7 }]]),
    tabStates: new Map([[10, { identityStatus: "verified" }]]),
  });
  assert.deepEqual(await acctMismatch.dispatch(baseMsg), { ok: false, skipped: true, error: "browser_result_account_mismatch" });
  assert.equal(acctMismatch.postCalls.length, 0);

  // 2. Tab switched to account B and registered session br_sess_B
  const sessionSwitched = backgroundResultHarness({
    scopes: new Map([[10, { provider: "chatgpt", accountRef: "br_acct_B", observationGeneration: 7 }]]),
    sessionTargets: new Map([["br_sess_B", { provider: "chatgpt", tabId: 10, accountRef: "br_acct_B", observationGeneration: 7 }]]),
    tabStates: new Map([[10, { identityStatus: "verified" }]]),
  });
  assert.deepEqual(await sessionSwitched.dispatch(baseMsg), { ok: false, skipped: true, error: "browser_result_session_mismatch" });
  assert.equal(sessionSwitched.postCalls.length, 0);

  // 3. Tab navigated to account B root/project page (scope exists, target cleared)
  const navigatedRoot = backgroundResultHarness({
    scopes: new Map([[10, { provider: "chatgpt", accountRef: "br_acct_B", observationGeneration: 7 }]]),
    sessionTargets: new Map(),
    tabStates: new Map([[10, { identityStatus: "verified" }]]),
  });
  assert.deepEqual(await navigatedRoot.dispatch(baseMsg), { ok: false, skipped: true, error: "browser_result_session_mismatch" });
  assert.equal(navigatedRoot.postCalls.length, 0);

  // 4. Tab identity missing
  const missingIdentity = backgroundResultHarness({
    scopes: new Map(),
    sessionTargets: new Map(),
    tabStates: new Map([[10, { identityStatus: "missing" }]]),
  });
  assert.deepEqual(await missingIdentity.dispatch(baseMsg), { ok: false, skipped: true, error: "browser_result_account_unavailable" });
  assert.equal(missingIdentity.postCalls.length, 0);

  // 5. Tab sent h2w_hello (unobserved) with no scope
  const helloOnly = backgroundResultHarness({
    scopes: new Map(),
    sessionTargets: new Map(),
    tabStates: new Map([[10, { identityStatus: "unobserved" }]]),
  });
  assert.deepEqual(await helloOnly.dispatch(baseMsg), { ok: false, skipped: true, error: "browser_result_account_unavailable" });
  assert.equal(helloOnly.postCalls.length, 0);

  // 6. Disabled experimental sites (z.ai, deepseek, gemini)
  for (const site of ["z.ai", "deepseek", "gemini"]) {
    const disabledSite = backgroundResultHarness({ experimentalEnabled: () => false });
    assert.deepEqual(
      await disabledSite.dispatch({ ...baseMsg, provider: site }),
      { ok: false, skipped: true, error: "experimental_site_disabled" },
    );
    assert.equal(disabledSite.postCalls.length, 0);
  }

  // 7. Enabled z.ai and deepseek settle cleanly without account_ref in both wake.js and background.js
  for (const site of ["z.ai", "deepseek"]) {
    const enabledBg = backgroundResultHarness({
      scopes: new Map([[10, { provider: site, accountRef: null, observationGeneration: 7 }]]),
      sessionTargets: new Map(),
      tabStates: new Map([[10, { identityStatus: "unobserved" }]]),
      experimentalEnabled: () => true,
    });
    const bgRes = await enabledBg.dispatch({ ...baseMsg, provider: site });
    assert.deepEqual(bgRes, { ok: true, settled: true, replayed: false });
    assert.equal(enabledBg.postCalls.length, 1);

    const wakeSent = [];
    const assignments = new Map([["br_sess_A", {
      dispatchId: TEST_DISPATCH_ID,
      generation: 7,
      acceptedUserMessageRef: "user-1",
      reportedAssistantRef: null,
    }]]);
    class BaseAdapter {
      async getAccountNativeIdentity() { return null; }
    }
    class SiteAdapter extends BaseAdapter {
      get name() { return site; }
      getConversationKey() { return `https://${site === "z.ai" ? "chat.z.ai" : "chat.deepseek.com"}/c/1`; }
    }
    const report = new Function(
      "registeredBrowserSessionRef",
      "registeredBrowserGeneration",
      "registeredAccountNativeIdentity",
      "BaseAdapter",
      "acceptedDispatchAssignments",
      "sendBg",
      "ADAPTER",
      `${settlementSource}; return reportBrowserResultSettlement;`,
    )(
      "br_sess_A",
      7,
      null,
      BaseAdapter,
      assignments,
      async (payload) => { wakeSent.push(payload); return { ok: true }; },
      new SiteAdapter(),
    );
    assert.equal(await report({
      ok: true,
      finished: true,
      messageId: "assistant-1",
      userMessageId: "user-1",
      text: "experimental answer",
    }), true);
    assert.equal(wakeSent.length, 1);
  }

  // 8. MV3 service-worker cold wake (empty maps) forwards chatgpt settlement to runtime
  const coldWake = backgroundResultHarness();
  assert.deepEqual(await coldWake.dispatch(baseMsg), { ok: true, settled: true, replayed: false });
  assert.equal(coldWake.postCalls.length, 1);
});

test("user never writes a wrong-account backfill turn onto account A continuity | Given a ChatGPT conversation bound to account A continuity | When the page switches to account B during backfill wait and B finishes a turn on the same route | Then wake sends neither h2w_browser_result nor h2w_continuity_backfill, background refuses wrong-account backfill before journalAppendFinalizedTurn, and matching account A with idempotent replay succeeds", { timeout: 10000 }, async () => {
  const snapshotStart = wakeSource.indexOf('      if (msg?.type === "h2w_snapshot_turn") {');
  const snapshotEnd = wakeSource.indexOf('      if (msg?.type === "h2w_handoff_prompt") {', snapshotStart);
  assert.ok(snapshotStart >= 0 && snapshotEnd > snapshotStart);
  const backfillStart = wakeSource.indexOf("  async function backfillCurrentChatGptContinuity(");
  const backfillEnd = wakeSource.indexOf("  async function browserAccountNativeIdentity()", backfillStart);
  assert.ok(backfillStart >= 0 && backfillEnd > backfillStart);
  const backfillSource = wakeSource.slice(backfillStart, backfillEnd);

  const bgHelpersStart = backgroundSource.indexOf("function bindingOwningAccountRef(");
  const bgHelpersEnd = backgroundSource.indexOf("function clearTabBrowserTargets(", bgHelpersStart);
  assert.ok(bgHelpersStart >= 0 && bgHelpersEnd > bgHelpersStart);
  const bgOwnershipSource = backgroundSource.slice(bgHelpersStart, bgHelpersEnd);

  const bgScopeStart = backgroundSource.indexOf("function browserResultScopeError(");
  const bgScopeEnd = backgroundSource.indexOf("function buildMainWorldIdentityFence(", bgScopeStart);
  assert.ok(bgScopeStart >= 0 && bgScopeEnd > bgScopeStart);
  const bgScopeSource = backgroundSource.slice(bgScopeStart, bgScopeEnd);

  const bgBackfillStart = backgroundSource.indexOf('  if (msg?.type === "h2w_continuity_backfill") {');
  const bgBackfillEnd = backgroundSource.indexOf('  if (msg?.type === "h2w_browser_result") {', bgBackfillStart);
  assert.ok(bgBackfillStart >= 0 && bgBackfillEnd > bgBackfillStart);
  const bgBackfillSource = backgroundSource.slice(bgBackfillStart, bgBackfillEnd);

  const bgResultStart = backgroundSource.indexOf('  if (msg?.type === "h2w_browser_result") {');
  const bgResultEnd = backgroundSource.indexOf('  if (msg?.type === "h2w_turn_ended") {', bgResultStart);
  assert.ok(bgResultStart >= 0 && bgResultEnd > bgResultStart);
  const bgResultSource = backgroundSource.slice(bgResultStart, bgResultEnd);

  const buildEndToEndHarness = ({
    initialAccount = "acct-A",
    initialSessionRef = "br_sess_A",
    initialTabAccountRef = "br_acct_A",
    bindingOwnerAccountRef = "br_acct_A",
  } = {}) => {
    const convKey = "https://chatgpt.com/c/conv-backfill-acc6b";
    let liveAccount = initialAccount;
    let currentSnapshots = [];
    let currentDomUser = { messageId: null, text: "", messageAt: 100 };
    let currentDomAssistant = { messageId: null, text: "", messageAt: 200 };
    const waitResolvers = [];
    const wakeMessages = [];
    const journalCalls = [];
    const resolveJournalCalls = [];
    const dispatchResultPosts = [];

    const bindings = {
      [`${convKey}::w1`]: {
        convKey,
        site: "chatgpt",
        workspace_id: "w1",
        workspace_label: "ws-1",
        continuity_id: "hc:acct-A",
        browser_account_ref: bindingOwnerAccountRef,
        tabId: 10,
      },
    };
    const browserTabScopes = new Map([
      [10, { provider: "chatgpt", accountRef: initialTabAccountRef, observationGeneration: 7 }],
    ]);
    const browserSessionTargets = new Map([
      [initialSessionRef, { provider: "chatgpt", tabId: 10, accountRef: initialTabAccountRef, observationGeneration: 7, convKey, conversationId: "conv-backfill-acc6b" }],
    ]);
    const tabRegistrationStates = new Map([[10, { identityStatus: "verified" }]]);

    const bgDispatch = new Function(
      "bindings",
      "browserTabScopes",
      "browserSessionTargets",
      "tabRegistrationStates",
      "evaluateBindingAccountOwnership_unused",
      "loadBindings",
      "bindingsForConv",
      "browserConversationInfoFromSupportedUrl",
      "normalizeWorkspaceId",
      "resolveJournalContinuityId",
      "journalAppendFinalizedTurn",
      "experimentalSiteEnabled",
      "getProviderEntry",
      "configReady",
      "postBrowserDispatchResult",
      `
      ${bgOwnershipSource}
      ${bgScopeSource}
      return async (msg, sender = { tab: { id: 10 }, frameId: 0, documentLifecycle: "active" }) => {
        let response = null;
        let resolved;
        const done = new Promise((r) => { resolved = r; });
        const sendResponse = (res) => { response = res; resolved(res); };
        const dispatched = (() => {
          ${bgBackfillSource}
          ${bgResultSource}
          return false;
        })();
        if (!dispatched) return null;
        await done;
        return response;
      };
      `,
    )(
      bindings,
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
      null,
      async () => bindings,
      (all, key) => Object.values(all).filter((b) => b.convKey === key),
      (key) => ({ site: "chatgpt", convKey: key, conversation_id: "conv-backfill-acc6b", project_id: null }),
      (b) => b?.workspace_id || null,
      async (key) => {
        resolveJournalCalls.push(key);
        return "hc:resolved-fallback";
      },
      async (payload) => {
        journalCalls.push(payload);
        return { ok: true, durable: true, continuity_id: payload.continuityId };
      },
      () => true,
      () => ({ tier: "core" }),
      Promise.resolve(),
      async (payload) => {
        dispatchResultPosts.push(payload);
        return { ok: true, result_settled: true, replayed: dispatchResultPosts.length > 1 };
      },
    );

    const assignments = new Map([[
      initialSessionRef,
      {
        dispatchId: TEST_DISPATCH_ID,
        generation: 7,
        acceptedUserMessageRef: "user-msg-A",
        reportedAssistantRef: null,
      },
    ]]);

    const wakeApi = new Function(
      "assignments",
      "sendBg",
      "ADAPTER",
      "fetchChatGptConversationSnapshot",
      "chatGptConversationId",
      "latestDomMessageSnapshot",
      "normText",
      "isTurnInProgress",
      "CONVERSATION_HEALTH",
      "conversationHealth",
      "wait",
      `
      let registeredBrowserSessionRef = ${JSON.stringify(initialSessionRef)};
      let registeredBrowserGeneration = 7;
      let registeredConvKey = ${JSON.stringify(convKey)};
      let registeredAccountNativeIdentity = ${JSON.stringify(initialAccount)};
      const acceptedDispatchAssignments = assignments;
      const resetRegistrationOnAccountSwitch = () => {
        registeredBrowserSessionRef = null;
        registeredBrowserGeneration = null;
        registeredConvKey = null;
        registeredAccountNativeIdentity = null;
      };
      ${settlementSource}
      const continuityBackfillInFlight = new Set();
      ${backfillSource}
      return {
        runBackfill: () => backfillCurrentChatGptContinuity(${JSON.stringify(convKey)}, "register"),
      };
      `,
    )(
      assignments,
      async (payload) => {
        wakeMessages.push(payload);
        return bgDispatch(payload);
      },
      {
        name: "chatgpt",
        getConversationKey: () => convKey,
        getAccountObservation: async () => ({ nativeIdentity: liveAccount }),
      },
      async () => currentSnapshots.shift() || { ok: false },
      () => "conv-backfill-acc6b",
      (role) => (role === "user" ? currentDomUser : currentDomAssistant),
      (v) => String(v || "").trim(),
      () => false,
      null,
      null,
      () => new Promise((resolve) => { waitResolvers.push(resolve); }),
    );

    return {
      convKey,
      wakeApi,
      bgDispatch,
      bindings,
      browserTabScopes,
      browserSessionTargets,
      tabRegistrationStates,
      waitResolvers,
      wakeMessages,
      journalCalls,
      resolveJournalCalls,
      dispatchResultPosts,
      setLiveAccount: (next) => { liveAccount = next; },
      setSnapshots: (next) => { currentSnapshots = next; },
      setDomTurns: (user, assistant) => { currentDomUser = user; currentDomAssistant = assistant; },
    };
  };

  // 1. Mid-backfill account switch A -> B during wait: B finishes a turn on the same route.
  const h = buildEndToEndHarness();
  h.setSnapshots([{ ok: false }]);
  const backfillPromise = h.wakeApi.runBackfill();
  while (h.waitResolvers.length === 0) await new Promise(setImmediate);

  // Switch page and background tab scope to account B before resolving wait(250).
  h.setLiveAccount("acct-B");
  h.browserTabScopes.set(10, { provider: "chatgpt", accountRef: "br_acct_B", observationGeneration: 8 });
  h.browserSessionTargets.delete("br_sess_A");
  h.setDomTurns(
    { messageId: "user-msg-B", text: "account B prompt", messageAt: 300 },
    { messageId: "assistant-msg-B", text: "account B answer", messageAt: 400 },
  );
  h.waitResolvers.shift()();
  await backfillPromise;
  await new Promise(setImmediate);

  assert.equal(
    h.wakeMessages.filter((m) => m?.type === "h2w_browser_result").length,
    0,
    "switched account B must emit zero h2w_browser_result messages",
  );
  assert.equal(
    h.wakeMessages.filter((m) => m?.type === "h2w_continuity_backfill").length,
    0,
    "switched account B must emit zero h2w_continuity_backfill messages",
  );
  assert.equal(h.journalCalls.length, 0, "zero turns may be written onto account A continuity");
  assert.equal(h.resolveJournalCalls.length, 0);

  // 2. Direct background h2w_continuity_backfill from wrong or missing account must refuse before journalAppendFinalizedTurn.
  const directBackfillPayload = {
    type: "h2w_continuity_backfill",
    convKey: h.convKey,
    conversation_id: "conv-backfill-acc6b",
    userMessageId: "user-msg-B",
    userText: "account B prompt",
    userCreatedAt: 300,
    messageId: "assistant-msg-B",
    assistantText: "account B answer",
    assistantUpdatedAt: 400,
  };
  const mismatchRes = await h.bgDispatch(directBackfillPayload);
  assert.equal(mismatchRes.ok, false);
  assert.equal(mismatchRes.durable, false);
  assert.equal(mismatchRes.error, "continuity_account_mismatch");
  assert.equal(h.journalCalls.length, 0);
  assert.equal(h.resolveJournalCalls.length, 0);

  h.browserTabScopes.delete(10);
  h.tabRegistrationStates.set(10, { identityStatus: "missing" });
  const missingRes = await h.bgDispatch(directBackfillPayload);
  assert.equal(missingRes.ok, false);
  assert.equal(missingRes.error, "continuity_account_unavailable");
  assert.equal(h.journalCalls.length, 0);

  h.tabRegistrationStates.set(10, { identityStatus: "unobserved" });
  const unobservedRes = await h.bgDispatch(directBackfillPayload);
  assert.equal(unobservedRes.ok, false);
  assert.equal(unobservedRes.error, "continuity_account_unavailable");
  assert.equal(h.journalCalls.length, 0);

  // 3. Matching account A succeeds and idempotent replay succeeds cleanly.
  const pos = buildEndToEndHarness();
  pos.setSnapshots([{
    ok: true,
    currentNodeRole: "assistant",
    finished: true,
    userMessageId: "user-msg-A",
    userText: "account A prompt",
    userCreatedAt: 100,
    messageId: "assistant-msg-A",
    text: "account A answer",
    updatedAt: 200,
  }]);
  const firstRes = await pos.wakeApi.runBackfill();
  assert.equal(firstRes?.ok, true);
  assert.equal(firstRes?.backfilled, true);
  assert.equal(pos.dispatchResultPosts.length, 1);
  assert.equal(pos.journalCalls.length, 1);
  assert.equal(pos.journalCalls[0].continuityId, "hc:acct-A");
  assert.equal(pos.journalCalls[0].account, "br_acct_A");

  pos.setSnapshots([{
    ok: true,
    currentNodeRole: "assistant",
    finished: true,
    userMessageId: "user-msg-A",
    userText: "account A prompt",
    userCreatedAt: 100,
    messageId: "assistant-msg-A",
    text: "account A answer",
    updatedAt: 200,
  }]);
  const replayRes = await pos.wakeApi.runBackfill();
  assert.equal(replayRes?.ok, true);
  assert.equal(replayRes?.backfilled, true);
  assert.equal(pos.dispatchResultPosts.length, 1, "local idempotency avoids duplicate dispatch.result");
  assert.equal(pos.journalCalls.length, 2);
});
