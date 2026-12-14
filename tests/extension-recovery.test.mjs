import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { shouldDiscardRetiredSourceTab } from "../extension/continuity-core.js";

function loadClassicExtensionScripts() {
  const context = vm.createContext({
    console,
    Date,
    Math,
    crypto: { randomUUID: () => "continuity-test" },
  });
  for (const file of ["extension/context-pressure.js", "extension/conversation-health.js", "extension/recovery-controller.js", "extension/performance-core.js"]) {
    const source = fs.readFileSync(new URL(`../${file}`, import.meta.url), "utf8");
    assert.doesNotMatch(source, /^\s*(?:import|export)\s/m, `${file} must remain a classic content script`);
    new vm.Script(source, { filename: file }).runInContext(context);
  }
  return context;
}

test("conversation recovery scripts load as classic MV3 content scripts", () => {
  const context = loadClassicExtensionScripts();
  assert.ok(context.H2W_CONTEXT_PRESSURE);
  assert.ok(context.H2W_CONVERSATION_HEALTH);
  assert.ok(context.H2W_RECOVERY_CONTROLLER);
  assert.ok(context.H2W_BROWSER_PERFORMANCE);
});

test("durable recovery barrier waits for persistence and fails closed", async () => {
  const recovery = loadClassicExtensionScripts().H2W_RECOVERY_CONTROLLER;
  let resolvePersist;
  let actions = 0;
  const pending = recovery.runAfterDurablePersistence({
    persist: () => new Promise((resolve) => { resolvePersist = resolve; }),
    action: () => { actions += 1; },
    waitMs: 0,
  });
  await Promise.resolve();
  assert.equal(actions, 0);
  resolvePersist(true);
  assert.equal(await pending, true);
  assert.equal(actions, 1);

  assert.equal(await recovery.runAfterDurablePersistence({
    persist: async () => false,
    action: () => { actions += 1; },
    waitMs: 0,
  }), false);
  assert.equal(actions, 1);

  assert.equal(await recovery.runAfterDurablePersistence({
    persist: async () => { throw new Error("storage unavailable"); },
    action: () => { actions += 1; },
    waitMs: 0,
  }), false);
  assert.equal(actions, 1);
});

test("browser performance scheduler coalesces mutation bursts", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  let now = 1000;
  let runs = 0;
  let nextTimerId = 1;
  const timers = new Map();
  const scheduler = perf.createCoalescedScheduler(() => { runs += 1; }, {
    minIntervalMs: 400,
    now: () => now,
    setTimer: (fn, delay) => {
      const id = nextTimerId++;
      timers.set(id, { fn, delay });
      return id;
    },
    clearTimer: (id) => timers.delete(id),
  });

  for (let i = 0; i < 100; i += 1) scheduler.schedule();
  assert.equal(timers.size, 1);
  const [firstId, first] = timers.entries().next().value;
  assert.equal(first.delay, 0);
  timers.delete(firstId);
  first.fn();
  assert.equal(runs, 1);

  now += 100;
  for (let i = 0; i < 100; i += 1) scheduler.schedule();
  assert.equal(timers.size, 1);
  const second = timers.values().next().value;
  assert.equal(second.delay, 300);
});

test("browser performance scheduler suspends while hidden and flushes on resume", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  let hidden = true;
  let runs = 0;
  let timers = 0;
  const scheduler = perf.createCoalescedScheduler(() => { runs += 1; }, {
    isSuspended: () => hidden,
    setTimer: () => { timers += 1; return timers; },
    clearTimer: () => {},
  });
  assert.equal(scheduler.schedule(), false);
  assert.equal(timers, 0);
  assert.equal(runs, 0);
  hidden = false;
  assert.equal(scheduler.flush(), true);
  assert.equal(runs, 1);
});

test("turn mutation filter ignores tool-card and HUD churn but keeps turn changes", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  const makeElement = ({ parent = null, matches = [], contains = [] } = {}) => ({
    nodeType: 1,
    parentElement: parent,
    matches: (selector) => matches.includes(selector),
    closest(selector) {
      if (matches.includes(selector)) return this;
      return parent?.closest?.(selector) || null;
    },
    querySelector: (selector) => contains.includes(selector) ? {} : null,
  });
  const toolSelector = perf.DEFAULT_IGNORED_TURN_MUTATION_SELECTOR;
  const turnSelector = perf.DEFAULT_TURN_MUTATION_SELECTOR;
  const assistant = makeElement({ matches: [turnSelector] });
  const tool = makeElement({ parent: assistant, matches: [toolSelector] });
  const toolChild = makeElement({ parent: tool });

  assert.equal(perf.mutationRecordsAreIgnoredChurn([{
    target: assistant,
    addedNodes: [tool],
    removedNodes: [],
  }]), true);

  assert.equal(perf.mutationTouchesConversationTurns([{
    target: tool,
    addedNodes: [toolChild],
    removedNodes: [],
  }]), false);

  const streamedText = { nodeType: 3, parentElement: assistant };
  assert.equal(perf.mutationRecordsAreIgnoredChurn([{
    target: assistant,
    addedNodes: [tool, streamedText],
    removedNodes: [],
  }]), false);
  assert.equal(perf.mutationTouchesConversationTurns([{
    target: assistant,
    addedNodes: [streamedText],
    removedNodes: [],
  }]), true);

  const wrapper = makeElement({ contains: [turnSelector] });
  assert.equal(perf.mutationTouchesConversationTurns([{
    target: makeElement(),
    addedNodes: [wrapper],
    removedNodes: [],
  }]), true);

  const broadPageTarget = makeElement({ contains: [turnSelector] });
  const unrelatedSidePane = makeElement();
  assert.equal(perf.mutationTouchesConversationTurns([{
    target: broadPageTarget,
    addedNodes: [unrelatedSidePane],
    removedNodes: [],
  }]), false);
});

test("bounded message sampler preserves growth length while skipping tool subtrees", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  const ignoredSelector = perf.DEFAULT_IGNORED_MESSAGE_TEXT_SELECTOR;
  const text = (value) => ({ nodeType: 3, nodeValue: value, parentElement: null });
  const element = (children = [], { ignored = false, parent = null } = {}) => {
    const node = {
      nodeType: 1,
      childNodes: children,
      parentElement: parent,
      closest(selector) {
        if (ignored && selector === ignoredSelector) return this;
        return parent?.closest?.(selector) || null;
      },
    };
    for (const child of children) child.parentElement = node;
    return node;
  };
  const toolText = text("Z".repeat(5000));
  const tool = element([toolText], { ignored: true });
  const root = element([
    text("A".repeat(700)),
    tool,
    text("B".repeat(700)),
  ]);
  const sample = perf.sampleBoundedMessageText(root, { maxChars: 1024, tailChars: 256 });

  assert.equal(sample.total_chars, 1400);
  assert.equal(sample.truncated, true);
  assert.equal(sample.skipped_subtrees, 1);
  assert.ok(sample.text.length <= 1024);
  assert.ok(sample.text.startsWith("A"));
  assert.ok(sample.text.endsWith("B".repeat(256)));
  assert.doesNotMatch(sample.text, /Z/);

  const poisonTool = {
    nodeType: 1,
    parentElement: null,
    closest: (selector) => selector === ignoredSelector ? poisonTool : null,
    get childNodes() { throw new Error("ignored tool subtree was traversed"); },
  };
  const poisonRoot = element([text("before"), poisonTool, text("after")]);
  const poisonSample = perf.sampleBoundedMessageText(poisonRoot, { maxChars: 1024 });
  assert.equal(poisonSample.text, "beforeafter");
  assert.equal(poisonSample.skipped_subtrees, 1);
});

test("ChatGPT model-visible sampler serializes Connector pills as @mentions without changing ordinary text", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  const text = (value) => ({ nodeType: 3, nodeValue: value, parentElement: null });
  const element = (children = [], attrs = {}) => {
    const node = {
      nodeType: 1,
      childNodes: children,
      parentElement: null,
      getAttribute(name) {
        return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
      },
      closest() { return null; },
      querySelector(selector) {
        const stack = [...children];
        while (stack.length > 0) {
          const child = stack.shift();
          if (child?.nodeType === 1) {
            const pill = child.getAttribute?.("data-inline-selection-pill") !== null
              && child.getAttribute?.("data-keyword") !== null;
            if (pill && selector === '[data-inline-selection-pill][data-keyword]') return child;
            stack.push(...Array.from(child.childNodes || []));
          }
        }
        return null;
      },
    };
    for (const child of children) child.parentElement = node;
    return node;
  };

  const ordinary = element([text("alpha  beta\ngamma")]);
  assert.deepEqual(
    perf.sampleChatGptModelMessageText(ordinary),
    perf.sampleBoundedMessageText(ordinary),
  );

  const cursor = element([text("\ufeff")], { "data-inline-selection-pill-cursor-target": "" });
  const pill = element([text("herdr")], {
    "data-inline-selection-pill": "",
    "data-keyword": "herdr",
  });
  const root = element([
    cursor,
    pill,
    text("  Herdr durable self-archive UAT.\nKeep this newline."),
  ]);
  const sample = perf.sampleChatGptModelMessageText(root);
  assert.equal(sample.text, "@herdr Herdr durable self-archive UAT.\nKeep this newline.");
  assert.doesNotMatch(sample.text, /^herdr\b/);
  assert.doesNotMatch(sample.text, /@herdr  /);

  const herdrPill = element([text("herdr")], {
    "data-inline-selection-pill": "",
    "data-keyword": "herdr",
  });
  const githubPill = element([text("github")], {
    "data-inline-selection-pill": "",
    "data-keyword": "github",
  });
  const multi = element([herdrPill, text("  "), githubPill, text("   inspect this")]);
  assert.equal(perf.sampleChatGptModelMessageText(multi).text, "@herdr @github inspect this");

  const toggleText = text("展开收起");
  const toggle = {
    nodeType: 1,
    childNodes: [toggleText],
    parentElement: null,
    getAttribute(name) {
      return name === "data-testid" ? "collapsible-user-message-toggle" : null;
    },
    closest(selector) {
      if (selector === perf.DEFAULT_IGNORED_MESSAGE_TEXT_SELECTOR) return this;
      return this.parentElement?.closest?.(selector) || null;
    },
    querySelector() { return null; },
  };
  toggleText.parentElement = toggle;
  const longWithPill = element([
    element([text("herdr")], {
      "data-inline-selection-pill": "",
      "data-keyword": "herdr",
    }),
    text("  Long user message body."),
    toggle,
  ]);
  assert.equal(perf.sampleChatGptModelMessageText(longWithPill).text, "@herdr Long user message body.");
  assert.doesNotMatch(perf.sampleChatGptModelMessageText(longWithPill).text, /展开|收起/);

  const plainToggleText = text("展开收起");
  const plainToggle = {
    ...toggle,
    childNodes: [plainToggleText],
    parentElement: null,
  };
  plainToggleText.parentElement = plainToggle;
  const longPlain = element([text("Long plain message body."), plainToggle]);
  assert.equal(perf.sampleBoundedMessageText(longPlain).text, "Long plain message body.");
});

test("ui pressure classifier bands healthy, warning, high from bounded inputs", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  const classify = perf.classifyUiPressure;
  const policy = perf.DEFAULT_UI_PRESSURE_POLICY;
  assert.equal(classify({}).level, "healthy");
  assert.equal(classify({ mutationRatePerMin: 10, ticksPerMin: 10, maxTimerDriftMs: 100 }).level, "healthy");
  assert.equal(classify({ mutationRatePerMin: policy.warningMutationRatePerMin }).level, "warning");
  assert.equal(classify({ mutationRatePerMin: policy.highMutationRatePerMin }).level, "high");
  assert.equal(classify({ ticksPerMin: policy.warningTickRatePerMin }).level, "warning");
  assert.equal(classify({ ticksPerMin: policy.highTickRatePerMin }).level, "high");
  // Timer drift is the sampler-fidelity fallback signal.
  assert.equal(classify({ maxTimerDriftMs: policy.warningMaxTimerDriftMs }).level, "warning");
  assert.equal(classify({ maxTimerDriftMs: policy.highMaxTimerDriftMs }).level, "high");
  // A warning plus a high signal stays high.
  assert.equal(classify({
    mutationRatePerMin: policy.warningMutationRatePerMin,
    maxTimerDriftMs: policy.highMaxTimerDriftMs,
  }).level, "high");
  const result = classify({ mutationRatePerMin: policy.highMutationRatePerMin });
  assert.ok(result.reasons.some((r) => r.startsWith("mutation_rate_min:")));
});

test("ui pressure meter aggregates bounded counters and resets per fixed window", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  const now = 1000;
  const meter = perf.createUiPressureMeter({ windowMs: 60000, now: () => now });
  for (let i = 0; i < 100; i += 1) meter.recordMutation(1, now);
  meter.recordTick(1, now);
  meter.recordTimerDrift(120, now);
  meter.recordTimerDrift(6000, now);
  meter.recordHttpStatus(200, now);
  meter.recordHttpStatus(429, now);
  let metrics = meter.evaluate(now);
  assert.equal(metrics.drift_samples, 2);
  assert.equal(metrics.max_timer_drift_ms, 6000);
  assert.equal(metrics.http_429_count, 1);
  assert.equal(metrics.last_http_429_at, now);
  assert.equal(metrics.level, "high");
  assert.ok(metrics.mutation_rate_per_min > 0 && metrics.ticks_per_min > 0);

  // Same-window rates normalize to per-minute scale.
  const early = meter.evaluate(now + 15000);
  assert.ok(Math.abs(early.mutation_rate_per_min - 100 * 4) < 1);

  // New window resets counters while keeping the meter usable.
  const later = meter.evaluate(now + 60000);
  assert.equal(later.sampled_at, 61000);
  assert.equal(later.mutation_rate_per_min, 0);
  assert.equal(later.level, "healthy");

  // Long Task samples are informational: recorded but never raise the level.
  const fresh = perf.createUiPressureMeter({ windowMs: 60000, now: () => now });
  fresh.recordLongTask(250, now);
  const withLongTask = fresh.evaluate(now);
  assert.equal(withLongTask.long_task_count, 1);
  assert.equal(withLongTask.long_task_max_ms, 250);
  assert.equal(withLongTask.level, "healthy");
  assert.equal(withLongTask.max_timer_drift_ms, 0);
});

test("page health requires sustained server-confirmed pressure and treats 429 as backoff-only", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  const policy = {
    ...perf.DEFAULT_PAGE_HEALTH_POLICY,
    minSampleWindowMs: 15000,
    sustainedPressureMs: 30000,
    activeTurnStallMs: 30000,
    memoryQuiescentMs: 30000,
  };
  const now = 100000;
  const highUi = {
    level: "high",
    window_elapsed_ms: 20000,
    long_task_count: 5,
    long_task_max_ms: 2500,
  };

  // A hot page is not enough: an active turn must be stalled and the server
  // must prove the assistant turn already settled before render recovery.
  let health = perf.classifyPageHealth({
    ui: highUi,
    activeTurn: true,
    serverSettled: false,
    stallMs: 60000,
    highSince: 60000,
    now,
  }, policy);
  assert.notEqual(health.action, "reload");

  // The first confirmed sample merely arms the sustained-pressure timer.
  health = perf.classifyPageHealth({
    ui: highUi,
    activeTurn: true,
    serverSettled: true,
    stallMs: 60000,
    highSince: 90000,
    now,
  }, policy);
  assert.equal(health.state, "degraded");
  assert.equal(health.action, "observe");

  health = perf.classifyPageHealth({
    ui: highUi,
    activeTurn: true,
    serverSettled: true,
    stallMs: 60000,
    highSince: 60000,
    now,
  }, policy);
  assert.equal(health.state, "reload_recommended");
  assert.equal(health.action, "reload");
  assert.equal(health.reason, "render_stall");

  // Early-window rates are deliberately observational because rate scaling can
  // exaggerate the first few seconds of a new window.
  health = perf.classifyPageHealth({
    ui: { ...highUi, window_elapsed_ms: 5000 },
    activeTurn: true,
    serverSettled: true,
    stallMs: 60000,
    highSince: 60000,
    now,
  }, policy);
  assert.notEqual(health.action, "reload");

  // Critical heap pressure is eligible only while the page is quiescent and
  // only after the same sustained-pressure budget.
  health = perf.classifyPageHealth({
    ui: {},
    memory: { usedJSHeapSize: 1600 * 1024 * 1024, jsHeapSizeLimit: 2 * 1024 * 1024 * 1024 },
    quiescentMs: 60000,
    highSince: 60000,
    now,
  }, policy);
  assert.equal(health.action, "reload");
  assert.equal(health.reason, "memory_pressure");

  // Rate limiting wins over every pressure signal: never retry/reload while
  // the bounded 429 backoff is active.
  health = perf.classifyPageHealth({
    ui: highUi,
    memory: { usedJSHeapSize: 1600 * 1024 * 1024, jsHeapSizeLimit: 2 * 1024 * 1024 * 1024 },
    activeTurn: true,
    serverSettled: true,
    stallMs: 60000,
    quiescentMs: 60000,
    highSince: 60000,
    backoffUntil: now + 30000,
    now,
  }, policy);
  assert.equal(health.state, "rate_limited");
  assert.equal(health.action, "backoff");
  assert.equal(health.candidate, false);
});

test("429 backoff grows 30s to 60s and caps at 120s", () => {
  const perf = loadClassicExtensionScripts().H2W_BROWSER_PERFORMANCE;
  assert.equal(perf.rateLimitBackoffMs(1), 30000);
  assert.equal(perf.rateLimitBackoffMs(2), 60000);
  assert.equal(perf.rateLimitBackoffMs(3), 120000);
  assert.equal(perf.rateLimitBackoffMs(8), 120000);
});

test("retired source tab discard is gated on committed inactive handoff", () => {
  assert.equal(shouldDiscardRetiredSourceTab({ committed: true, sourceTabId: null, targetTabId: 2 }), false);
  assert.equal(shouldDiscardRetiredSourceTab({ committed: false, sourceTabId: 1, targetTabId: 2 }), false);
  assert.equal(shouldDiscardRetiredSourceTab({ committed: true, sourceTabId: 1, targetTabId: 2, sourceActive: true }), false);
  assert.equal(shouldDiscardRetiredSourceTab({ committed: true, sourceTabId: 1, targetTabId: 1 }), false);
  assert.equal(shouldDiscardRetiredSourceTab({ committed: true, sourceTabId: 1, targetTabId: 2, sourceActive: false }), true);
});

test("conversation health records the persisted recovery lifecycle fields", () => {
  const context = loadClassicExtensionScripts();
  const health = context.H2W_CONVERSATION_HEALTH;
  let record = health.createConversationHealth("chatgpt:project:conversation", "continuity-1");
  assert.equal(record.continuity_id, "continuity-1");
  for (const field of [
    "convKey",
    "last_user_submit_at",
    "reply_started_at",
    "last_assistant_progress_at",
    "last_turn_end_at",
    "recovery_attempt",
    "reload_attempt",
    "last_reload_at",
    "rollover_hint_at",
    "continuity_id",
    "freshness_state",
    "freshness_checked_at",
    "server_latest_at",
    "page_latest_at",
    "freshness_delta_ms",
    "server_message_id",
    "page_message_id",
    "stale_refresh_attempt",
    "stale_activation_attempt",
    "thread_error_retry_attempt",
    "thread_error_reload_attempt",
    "thread_error_last_seen_at",
    "explicit_error_kind",
    "explicit_error_turn_at",
    "explicit_error_reload_attempt",
    "explicit_error_continue_attempt",
    "explicit_error_last_seen_at",
    "page_health_state",
    "page_health_checked_at",
    "page_health_high_since",
    "page_health_reason",
    "page_health_background_reload_attempt",
    "page_health_last_background_reload_at",
    "page_health_background_reload_executed_at",
    "network_429_count",
    "network_429_last_seen_at",
    "network_429_source",
    "network_backoff_until",
    "reload_reason",
  ]) assert.ok(Object.hasOwn(record, field), `missing ${field}`);

  record = health.markReplyWaiting(record, 1000);
  assert.equal(record.state, "reply_waiting");
  assert.equal(record.last_user_submit_at, 1000);
  record = health.markReplyStarted(record, 1100);
  assert.equal(record.state, "healthy");
  assert.equal(record.reply_started_at, 1100);
  record = health.markAssistantProgress(record, 1200);
  assert.equal(record.last_assistant_progress_at, 1200);
  record = health.markTurnEnded(record, 1300);
  assert.equal(record.last_turn_end_at, 1300);
});

test("reply timeout, recovery attempt, reload gate, and rollover remain fail-closed", () => {
  const context = loadClassicExtensionScripts();
  const health = context.H2W_CONVERSATION_HEALTH;
  const recovery = context.H2W_RECOVERY_CONTROLLER;
  const policy = { ...recovery.DEFAULT_RECOVERY_POLICY, replyTimeoutMs: 1000, reloadCooldownMs: 5000 };

  let record = health.markReplyWaiting(health.createConversationHealth("c"), 1000);
  // Only a proven terminal provider fact may escalate, so the timeout check is
  // exercised with the same evidence the page passes at runtime.
  const settledEmpty = { dom: {}, server: { ok: true, currentNodeRole: "assistant", messageId: "a1", text: "", finished: true, userMessageId: "u1", userCreatedAt: 1000 } };
  assert.equal(recovery.classifyReplyTimeout(record, 1999, 1000, settledEmpty).state, "reply_waiting");
  record = recovery.classifyReplyTimeout(record, 2000, 1000, settledEmpty);
  assert.equal(record.state, "reply_suspect");
  assert.equal(recovery.shouldSendRecovery(record, policy, 2000, settledEmpty), true);
  record = recovery.markRecoverySent(record, 2001);
  assert.equal(record.recovery_attempt, 1);
  assert.equal(recovery.shouldSendRecovery(record, policy, 3000, settledEmpty), false);
  // Only the correlation check may reject this one: the tip IS a terminal empty
  // assistant with a message id and a carrying user message id, but the user
  // message is far outside the submit window, so it belongs to another turn.
  assert.equal(recovery.recoveryProbeAllowed({
    dom: { assistantText: "" },
    server: {
      ok: true,
      currentNodeRole: "assistant",
      messageId: "assistant-old",
      text: "",
      finished: true,
      userMessageId: "user-old",
      userCreatedAt: 1000 + 300000,
    },
  }, 1000), null, "a terminal tip whose user message is outside the submit window must not authorize a probe");

  const safe = {
    composerBusy: false,
    composerHasHumanText: false,
    streaming: false,
    toolRunning: false,
    permissionCardActive: false,
    deliveryUnknown: false,
    mutationDeliveryUncertain: false,
    reloadAttempts: 0,
    lastReloadAt: null,
    now: 10000,
  };
  assert.equal(recovery.canReloadSafely(safe, policy), true);
  for (const key of [
    "composerBusy",
    "composerHasHumanText",
    "streaming",
    "toolRunning",
    "permissionCardActive",
    "deliveryUnknown",
    "mutationDeliveryUncertain",
  ]) assert.equal(recovery.canReloadSafely({ ...safe, [key]: true }, policy), false, key);
  assert.equal(recovery.canReloadSafely({ ...safe, reloadAttempts: 1 }, policy), false);
  assert.equal(recovery.canReloadSafely({ ...safe, lastReloadAt: 7000 }, policy), false);

  const forcePolicy = {
    ...policy,
    backgroundReloadCooldownMs: 5000,
    maxBackgroundReloadAttempts: 1,
  };
  const forceSafe = {
    ...safe,
    backgroundReloadAttempts: 0,
    lastBackgroundReloadAt: null,
  };
  assert.equal(recovery.canForceTabReloadSafely(forceSafe, forcePolicy), true);
  for (const key of [
    "composerBusy",
    "composerHasHumanText",
    "streaming",
    "toolRunning",
    "permissionCardActive",
    "deliveryUnknown",
    "mutationDeliveryUncertain",
  ]) assert.equal(recovery.canForceTabReloadSafely({ ...forceSafe, [key]: true }, forcePolicy), false, `forced:${key}`);
  assert.equal(recovery.canForceTabReloadSafely({ ...forceSafe, backgroundReloadAttempts: 1 }, forcePolicy), false);
  assert.equal(recovery.canForceTabReloadSafely({ ...forceSafe, lastBackgroundReloadAt: 7000 }, forcePolicy), false);

  record = recovery.markReloaded(record, 3001);
  assert.equal(record.reload_attempt, 1);
  assert.equal(recovery.recommendRollover(record, policy), true);
  assert.equal(recovery.canRolloverSafely(record, {}, policy), true);
  assert.equal(recovery.canRolloverSafely(record, { streaming: true }, policy), false);
  assert.equal(recovery.canRolloverSafely(record, { toolRunning: true }, policy), false);
  assert.equal(recovery.canRolloverSafely(record, { permissionCardActive: true }, policy), false);
  assert.equal(recovery.canRolloverSafely(record, { tabReachable: false }, policy), false);
  assert.equal(recovery.canRolloverSafely({ ...record, last_assistant_progress_at: 3002 }, {}, policy), false);
});

test("observed assistant progress cancels a stale ChatGPT reply timeout", () => {
  const context = loadClassicExtensionScripts();
  const health = context.H2W_CONVERSATION_HEALTH;
  const recovery = context.H2W_RECOVERY_CONTROLLER;
  let record = health.markReplyWaiting(health.createConversationHealth("chatgpt-project-conversation"), 1000);
  record = health.markAssistantProgress(record, 1500);
  assert.equal(record.state, "healthy");
  assert.equal(record.last_assistant_progress_at, 1500);
  assert.equal(recovery.classifyReplyTimeout(record, 120000, 1000).state, "healthy");
});

test("user keeps a live ChatGPT turn untouched | Given the provider still reports the assistant turn as generating while the page exposes no streaming or tool DOM | When the reply-timeout policy runs past the 30s mark | Then no reply timeout is suspected and no recovery-check user turn is authorized", () => {
  const context = loadClassicExtensionScripts();
  const health = context.H2W_CONVERSATION_HEALTH;
  const recovery = context.H2W_RECOVERY_CONTROLLER;
  const policy = { ...recovery.DEFAULT_RECOVERY_POLICY };
  const submittedAt = 1000000;
  const at = submittedAt + policy.replyTimeoutMs + 1000;
  const record = health.markReplyWaiting(health.createConversationHealth("chatgpt-project-conversation"), submittedAt);

  // Observed evidence at the 30s mark. The page exposes none of the DOM
  // affordances the old policy used to call the turn live, which is exactly the
  // window that produced the false "reply timeout suspected" HUD state, but the
  // provider snapshot proves the current turn is still being generated.
  const evidence = {
    dom: { streaming: false, toolRunning: false, composerBusy: false, permissionCardActive: false },
    server: {
      ok: true,
      currentNodeRole: "assistant",
      messageId: "assistant-live-1",
      status: "in_progress",
      finished: false,
      updatedAt: at - 2000,
    },
  };

  const classified = recovery.classifyReplyTimeout(record, at, policy.replyTimeoutMs, evidence);
  // Observable harm first: this authorization is what submitted a real
  // "Herdr recovery check" user turn into the live conversation.
  assert.equal(
    recovery.shouldSendRecovery(classified, policy, at, evidence),
    false,
    "no recovery-check user turn may be authorized while the provider reports the assistant turn still generating",
  );
  assert.notEqual(
    classified.state,
    "reply_suspect",
    "a still-generating assistant turn must not be labelled a reply timeout",
  );

  // A reply_suspect record persisted by an older build must not authorize a
  // probe either: live evidence is re-checked at send time, not only once.
  const staleSuspect = { ...record, state: "reply_suspect", suspect_reason: "reply_timeout" };
  assert.equal(
    recovery.shouldSendRecovery(staleSuspect, policy, at, evidence),
    false,
    "a persisted suspect state must not override live provider evidence",
  );
  const demoted = recovery.classifyReplyTimeout(staleSuspect, at, policy.replyTimeoutMs, evidence);
  assert.notEqual(demoted.state, "reply_suspect", "a suspect label must be cleared once the turn is proven live");
  assert.equal(demoted.state, "reply_waiting");
});

test("user recovers a ChatGPT reply that never produced output | Given the provider closed the turn without any assistant output and the page shows none either | When the reply-timeout policy runs past the 30s mark | Then exactly one recovery-check user turn is authorized and unknown, in-progress, and quiet user-node states all fail closed", () => {
  const context = loadClassicExtensionScripts();
  const health = context.H2W_CONVERSATION_HEALTH;
  const recovery = context.H2W_RECOVERY_CONTROLLER;
  const policy = { ...recovery.DEFAULT_RECOVERY_POLICY };
  const submittedAt = 2000000;
  const at = submittedAt + policy.replyTimeoutMs + 1000;
  const record = health.markReplyWaiting(health.createConversationHealth("chatgpt-project-conversation"), submittedAt);
  const quietDom = { streaming: false, toolRunning: false, composerBusy: false, permissionCardActive: false };

  // Genuine failure: the provider closed the turn and produced no output in
  // either the provider snapshot or the page.
  const settledEmpty = {
    dom: { ...quietDom, assistantText: "" },
    server: {
      ok: true,
      currentNodeRole: "assistant",
      messageId: "assistant-1",
      text: "",
      finished: true,
      updatedAt: at - 1000,
      userMessageId: "user-1",
      userCreatedAt: submittedAt + 800,
    },
  };
  const classified = recovery.classifyReplyTimeout(record, at, policy.replyTimeoutMs, settledEmpty);
  assert.equal(classified.state, "reply_suspect");
  assert.equal(recovery.shouldSendRecovery(classified, policy, at, settledEmpty), true);
  const sent = recovery.markRecoverySent(classified, at + 1);
  assert.equal(recovery.shouldSendRecovery(sent, policy, at + 2, settledEmpty), false, "a probe is never resent");

  // Provider evidence may only be fetched while a reply is genuinely pending.
  // A settled turn keeps last_user_submit_at, so the ended record and Auto-off
  // both have to fail closed before any authenticated snapshot request.
  assert.equal(
    recovery.shouldObserveRecoveryEvidence(classified, { automationEnabled: true, now: at }),
    true,
    "a pending, due reply is what the evidence fetch exists for",
  );
  const endedTurn = health.markTurnEnded(classified, at + 2);
  assert.equal(endedTurn.last_user_submit_at, submittedAt, "markTurnEnded keeps the submit timestamp");
  assert.equal(
    recovery.shouldObserveRecoveryEvidence(endedTurn, { automationEnabled: true, now: at + 10 * 60 * 1000 }),
    false,
    "an ended turn must not keep fetching the provider snapshot",
  );
  assert.equal(
    recovery.shouldObserveRecoveryEvidence(classified, { automationEnabled: false, now: at }),
    false,
    "Auto off must not fetch the provider snapshot",
  );

  // Satisfied output already reached the user: a probe would create a needless
  // second user turn.
  for (const finishedWithOutput of [
    { dom: { ...quietDom, assistantText: "already delivered answer" }, server: { ok: true, messageId: "assistant-1", text: "already delivered answer", finished: true } },
    { dom: { ...quietDom, assistantText: "" }, server: { ok: true, messageId: "assistant-1", text: "already delivered answer", finished: true } },
  ]) {
    assert.equal(recovery.shouldSendRecovery(classified, policy, at, finishedWithOutput), false);
  }

  // Fail closed: a quiet page whose provider turn is unreadable or still open
  // may be nothing but long model reasoning, so it never authorizes a turn.
  const failClosed = [
    { dom: quietDom, server: { ok: false, reason: "fetch-failed" } },
    { dom: quietDom, server: { ok: true, currentNodeRole: "user", messageId: null, finished: null, userMessageId: "user-1" } },
    { dom: quietDom, server: { ok: true, currentNodeRole: "assistant", messageId: "assistant-live-1", status: "in_progress", finished: false } },
    { dom: quietDom, server: { ok: true, currentNodeRole: "tool", messageId: "assistant-live-1", finished: null } },
    { dom: { ...quietDom, toolRunning: true }, server: { ok: true, messageId: null, finished: null } },
    // A terminal OLDER assistant turn must never be read as this turn's outcome:
    // the snapshot walks back from the provider tip, so its assistant message is
    // still the previous turn while the current one has produced nothing.
    { dom: quietDom, server: { ok: true, currentNodeRole: "user", messageId: "assistant-old", text: "", finished: true } },
    { dom: quietDom, server: { ok: true, currentNodeRole: "tool", messageId: "assistant-old", text: "", finished: true } },
    // A terminal assistant at the tip whose carrying user message is NOT the
    // submitted turn (failed/uncertain Send) must not authorize a second turn.
    { dom: quietDom, server: { ok: true, currentNodeRole: "assistant", messageId: "assistant-old", text: "", finished: true, userMessageId: "user-old", userCreatedAt: submittedAt - 600000 } },
    { dom: quietDom, server: { ok: true, currentNodeRole: "assistant", messageId: "assistant-old", text: "", finished: true, userMessageId: "user-old" } },
    null,
  ];
  for (const evidence of failClosed) {
    assert.equal(recovery.shouldSendRecovery(classified, policy, at, evidence), false,
      `evidence ${JSON.stringify(evidence)} must not authorize a recovery-check turn`);
  }
});

test("freshness classification distinguishes synced, server-ahead, and server-stalled views", () => {
  const context = loadClassicExtensionScripts();
  const recovery = context.H2W_RECOVERY_CONTROLLER;
  const now = 100000;
  const baseDom = { messageId: "a1", text: "hello world", changedAt: 90000 };
  const synced = recovery.classifyViewFreshness({
    dom: baseDom,
    server: { ok: true, currentNodeRole: "assistant", messageId: "a1", text: "hello world", finished: true, updatedAt: 90000 },
    now,
  });
  assert.equal(synced.state, "synced");
  const ahead = recovery.classifyViewFreshness({
    dom: baseDom,
    server: { ok: true, currentNodeRole: "assistant", messageId: "a2", text: "newer answer", finished: true, updatedAt: 95000 },
    now,
  });
  assert.equal(ahead.state, "server_ahead");
  const missingAssistantDom = recovery.classifyViewFreshness({
    dom: { messageId: null, text: "", changedAt: 90000 },
    server: { ok: true, currentNodeRole: "assistant", messageId: "a2", text: "server-rendered answer", finished: true, updatedAt: 95000 },
    now,
  });
  assert.equal(missingAssistantDom.state, "server_ahead");
  const emptyAssistantDom = recovery.classifyViewFreshness({
    dom: { messageId: "a2", text: "", changedAt: 90000 },
    server: { ok: true, currentNodeRole: "assistant", messageId: "a2", text: "server-rendered answer", finished: true, updatedAt: 95000 },
    now,
  });
  assert.equal(emptyAssistantDom.state, "server_ahead");
  const previousAssistantWhileUserIsCurrent = recovery.classifyViewFreshness({
    dom: { messageId: null, text: "", changedAt: 90000 },
    server: { ok: true, currentNodeRole: "user", messageId: "a1", text: "previous answer", finished: true, updatedAt: 95000 },
    now,
  });
  assert.equal(previousAssistantWhileUserIsCurrent.state, "synced");
  const stalled = recovery.classifyViewFreshness({
    dom: { ...baseDom, changedAt: 60000 },
    server: { ok: true, currentNodeRole: "assistant", messageId: "a1", text: "hello world", finished: false, updatedAt: 60000 },
    now,
  }, { ...recovery.DEFAULT_RECOVERY_POLICY, assistantStallMs: 30000, serverStallMs: 30000 });
  assert.equal(stalled.state, "server_stalled");
});

test("ChatGPT turn watcher wires assistant progress, settled turns, and explicit rollover reasons", () => {
  const wake = fs.readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
  assert.match(wake, /markAssistantProgressIfActive\(\)/);
  assert.match(wake, /markObservedTurnEnded\(endedAt\)/);
  assert.match(wake, /trigger:\s*"context_pressure"/);
  assert.match(wake, /trigger:\s*"recovery_exhausted"/);
  assert.match(wake, /backend-api\/conversation/);
  assert.match(wake, /maybeRefreshStaleView\(\)/);
  assert.match(wake, /regenerate-thread-error-button/);
  assert.match(wake, /maybeRecoverExplicitChatGptFailure\(\)/);
  assert.match(wake, /消息发送超时，请重试/);
  assert.match(wake, /连接已中断/);
  assert.match(wake, /template: "继续"/);
  assert.match(wake, /recovery: true/);
  assert.match(wake, /requiredApps: currentHerdrRequiredApps\(\)/);
  assert.match(wake, /explicit_error_reload_attempt/);
  assert.match(wake, /explicit_error_continue_attempt/);
  assert.ok(
    wake.indexOf("maybeRecoverExplicitChatGptFailure()") < wake.indexOf("maybeRecoverExplicitThreadError()"),
    "bounded explicit failure recovery must run before generic Retry-button handling",
  );
  assert.match(wake, /maybeRecoverExplicitThreadError\(\)/);
  assert.match(wake, /thread_error_server_ahead/);
  assert.match(wake, /thread_error_delivery_unknown/);
  assert.match(wake, /startsWith\("thread_error_"\)/);
  assert.match(wake, /async function reloadAfterPersistingConversationState\(\)/);
  assert.match(wake, /conversationHealthPersistChain/);
  assert.match(wake, /runAfterDurablePersistence/);
  assert.match(wake, /const retryStarted = await RECOVERY_CONTROLLER\.runAfterDurablePersistence/);
  assert.match(wake, /action: \(\) => threadError\.retry\.click\(\)/);
  assert.match(wake, /if \(!retryStarted\) return true/);
  assert.match(wake, /maybeRecoverPageHealth\(\)/);
  assert.match(wake, /recordHttpStatus\(429/);
  assert.match(wake, /h2w_force_tab_reload/);
  assert.match(wake, /page_health_background_reload_attempt/);
  assert.match(wake, /network_backoff_until/);
  assert.match(wake, /const primaryReloadSpent = Number\(conversationHealth\.reload_attempt \|\| 0\)/);
  assert.match(wake, /if \(!primaryReloadSpent \|\| !lastReloadAt\) return false/);
  assert.equal((wake.match(/location\.reload\(\)/g) || []).length, 1);
  assert.ok((wake.match(/await reloadAfterPersistingConversationState\(\)/g) || []).length >= 6);
  assert.match(wake, /markRolloverRecommended/);
  assert.match(wake, /conversation-turn-/);
  assert.match(wake, /mergeMessageCountFloor/);
  assert.match(wake, /stale_view_activation_template/);
});

test("ChatGPT turn watcher caches latest turns and reuses settled turns for pressure", () => {
  const wake = fs.readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
  assert.match(wake, /rediscoverLatestTurns\(\)/);
  assert.match(wake, /\[data-message-author-role=\"user\"\], \[data-message-author-role=\"assistant\"\]/);
  assert.match(wake, /virtualTurn\?\.getAttribute\(\"data-testid\"\)/);
  assert.match(wake, /markLatestTurnsDirty\(\)/);
  assert.match(wake, /latestTurnForRole\(role\)/);
  assert.match(wake, /updateContextPressureFromSettledTurns\(/);
  assert.match(wake, /CONTEXT_PRESSURE\.mergeSettledTurns\(/);
  assert.match(wake, /uiPressure\?\.recordMutation\(\)/);
  assert.match(wake, /mutationRecordsAreIgnoredChurn\(records\)/);
  assert.match(wake, /if \(ignoredChurn\) return/);
  assert.match(wake, /uiPressure\?\.recordTick\(\)/);
  assert.match(wake, /recordTimerDrift\(driftMs\)/);
  assert.match(wake, /rehydrate the latest-turn cache/);
  assert.match(wake, /sampleLatestMessageText\(el, \{ modelVisibleUser: role === "user" \}\)/);
  assert.match(wake, /let lastAsstLen = initialAssistant\.totalChars/);
  assert.match(wake, /const curLen = currentAssistant\.totalChars/);
  assert.match(wake, /function conversationHasPendingReply\(\)/);
  assert.match(wake, /const hasPendingReply = conversationHasPendingReply/);
  assert.match(wake, /event\.isTrusted/);
  assert.match(wake, /markReplyWaiting\(conversationHealth, at\)/);
  assert.match(wake, /serverSnapshotMatchesPendingTurn/);
  assert.match(wake, /maybeReportServerSettledTurn/);
  assert.match(wake, /"composer_stopped"/);
  assert.match(wake, /"pending_fallback"/);
  assert.match(wake, /userCreatedAt/);
  assert.match(wake, /serverConfirmed:\s*true/);
  assert.match(wake, /serverConfirmed\s*\?\s*\{ userEl: null, assistantEl: null \}/);
  assert.match(wake, /serverAssistantCurrent/);
  assert.match(wake, /serverSettled\s*\?\s*false\s*:\s*\(serverOpen\s*\?\s*true\s*:\s*domGenerating\)/);
  assert.match(wake, /serverCurrentNodeRole/);
  assert.doesNotMatch(wake, /hydrationGraceUntil/);
});

test("context pressure reuses settled turns for turn-end updates", () => {
  const context = loadClassicExtensionScripts();
  const pressure = context.H2W_CONTEXT_PRESSURE;
  let record = pressure.emptyContextRecord("c", 1000);
  record = pressure.mergeSettledTurns(record, [
    { id: "u1:user", role: "user", text: "hello world" },
    { id: "a1:assistant", role: "assistant", text: "a substantive answer" },
  ], 12, "chatgpt_virtual_turn_index", 1500);
  const summary = pressure.summarizeContextRecord(record);
  assert.equal(summary.observed_message_count, 2);
  assert.equal(summary.message_count_floor, 12);
  assert.equal(summary.message_floor_source, "chatgpt_virtual_turn_index");
  assert.equal(record.updated_at, 1500);
  // Monotonic floor: a lower floor is ignored and no empty merge bumps the age.
  record = pressure.mergeSettledTurns(record, [], 8, "chatgpt_virtual_turn_index", 2000);
  assert.equal(pressure.summarizeContextRecord(record).message_count_floor, 12);
  assert.equal(record.updated_at, 1500);
});

test("context pressure uses conservative text and virtual-turn thresholds", () => {
  const context = loadClassicExtensionScripts();
  const pressure = context.H2W_CONTEXT_PRESSURE;
  assert.equal(pressure.EFFECTIVE_CONTEXT_TOKENS, 128000);
  assert.equal(pressure.USABLE_TEXT_BUDGET_TOKENS, 96000);
  assert.equal(pressure.evaluateContextPressure({ estimatedTextTokens: 56000 }).state, "context_warning");
  assert.equal(pressure.evaluateContextPressure({ estimatedTextTokens: 64000 }).state, "handoff_prepare");
  assert.equal(pressure.evaluateContextPressure({ estimatedTextTokens: 72000 }).state, "rollover_recommended");
  assert.equal(pressure.evaluateContextPressure({ estimatedTextTokens: 80000 }).state, "rollover_required");
  assert.equal(pressure.evaluateContextPressure({ messageCount: 32 }).state, "context_warning");
  assert.equal(pressure.evaluateContextPressure({ messageCount: 40 }).state, "handoff_prepare");
  assert.equal(pressure.evaluateContextPressure({ messageCount: 46 }).state, "rollover_recommended");
  assert.equal(pressure.evaluateContextPressure({ messageCount: 50 }).state, "rollover_required");
  assert.equal(pressure.evaluateContextPressure({ messageCount: 60 }).state, "high_risk");
});

test("context pressure persists metadata only and proactive rollover is fail-closed", () => {
  const context = loadClassicExtensionScripts();
  const pressure = context.H2W_CONTEXT_PRESSURE;
  let record = pressure.emptyContextRecord("c", 1000);
  record = pressure.mergeObservedTurns(record, [
    { id: "u1", role: "user", text: "hello world" },
    { id: "a1", role: "assistant", text: "answer" },
  ]);
  assert.equal(JSON.stringify(record).includes("hello world"), false);
  assert.equal(pressure.summarizeContextRecord(record).message_count, 2);

  record = pressure.mergeMessageCountFloor(record, 51, "chatgpt_virtual_turn_index", 2000);
  record = pressure.mergeMessageCountFloor(record, 12, "chatgpt_virtual_turn_index", 3000);
  const summarized = pressure.summarizeContextRecord(record);
  assert.equal(summarized.observed_message_count, 2);
  assert.equal(summarized.message_count_floor, 51);
  assert.equal(summarized.message_count, 51);
  assert.equal(summarized.message_floor_source, "chatgpt_virtual_turn_index");
  assert.equal(summarized.state, "rollover_required");
  assert.equal(summarized.recommendation, "auto_rollover");

  const base = {
    pressure: pressure.evaluateContextPressure({ messageCount: 50 }),
    runtimeHealth: "healthy",
    bound: false,
    canHandoff: true,
    projectConversation: true,
    quiescent: true,
    deliveryUncertain: false,
    mutationPending: false,
    handoffStatus: null,
  };
  assert.equal(pressure.shouldAutoRollover(base), true);
  assert.equal(pressure.shouldAutoRollover({ ...base, mutationPending: true }), false);
  assert.equal(pressure.shouldAutoRollover({ ...base, handoffStatus: "summary_requested" }), false);
});

function sliceSource(source, startMarker, endMarker, what) {
  const start = source.indexOf(startMarker);
  const end = source.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `${what} must remain extractable`);
  return source.slice(start, end);
}

function createVirtualClock(initialMs = 1_000_000) {
  let currentMs = initialMs;
  let nextId = 1;
  const timers = new Map();
  async function flushMicrotasks(turns = 16) {
    for (let i = 0; i < turns; i += 1) await Promise.resolve();
  }
  return {
    now: () => currentMs,
    setTimer(fn, delayMs = 0) {
      const id = nextId++;
      const at = currentMs + Math.max(0, Number(delayMs) || 0);
      timers.set(id, { id, at, fn });
      return id;
    },
    clearTimer(id) {
      timers.delete(id);
    },
    async advance(ms) {
      const target = currentMs + Math.max(0, Number(ms) || 0);
      await flushMicrotasks();
      while (true) {
        let nextTimer = null;
        for (const entry of timers.values()) {
          if (entry.at <= target && (!nextTimer || entry.at < nextTimer.at || (entry.at === nextTimer.at && entry.id < nextTimer.id))) {
            nextTimer = entry;
          }
        }
        if (!nextTimer) break;
        timers.delete(nextTimer.id);
        currentMs = nextTimer.at;
        nextTimer.fn();
        await flushMicrotasks();
      }
      currentMs = target;
      await flushMicrotasks();
    },
    flushMicrotasks,
  };
}

function createBrowserRegistryRecoveryHarness({ tabs = [], tabMessageHandler = null, clock = createVirtualClock() } = {}) {
  const backgroundSource = fs.readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
  const ownershipSource = sliceSource(
    backgroundSource,
    "// ---- WebChat registration ownership and document generation (begin) ----",
    "// ---- WebChat registration ownership and document generation (end) ----",
    "ownership helpers",
  );
  const convInfoTabSource = sliceSource(
    backgroundSource,
    "function enrichConversationInfoWithBrowserScope(",
    "\n// ---- ChatGPT MAIN-world",
    "conversationInfoForTab",
  );
  const recoverRegistrySource = sliceSource(
    backgroundSource,
    "async function recoverOpenChatGptBrowserRegistry()",
    "\n// ---- #632 browser endpoint runtime reconciliation (begin) ----",
    "recoverOpenChatGptBrowserRegistry",
  );
  const urlParserSource = sliceSource(
    backgroundSource,
    "function browserConversationInfoFromSupportedUrl(",
    "\nfunction enrichConversationInfoWithBrowserScope(",
    "browserConversationInfoFromSupportedUrl",
  );
  const registrySource = sliceSource(
    backgroundSource,
    "const UUID_RE =",
    "\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =",
    "PROVIDER_REGISTRY",
  );

  const logs = [];
  const reloadCalls = [];
  const probedTabs = [];

  const chatGptConversationInfo = (rawUrl) => {
    const m = String(rawUrl || "").match(/^https:\/\/chatgpt\.com\/c\/([^/?#]+)/);
    if (!m) return null;
    return {
      site: "chatgpt",
      conversation_id: m[1],
      project_id: null,
      convKey: `https://chatgpt.com/c/${m[1]}`,
    };
  };

  const chrome = {
    tabs: {
      query: async () => tabs,
      get: async (tabId) => tabs.find((t) => t.id === tabId) || null,
      reload: async (tabId) => { reloadCalls.push(tabId); },
      sendMessage: async (tabId, msg) => {
        probedTabs.push({ tabId, msg, at: clock.now() });
        if (tabMessageHandler) return tabMessageHandler(tabId, msg);
        return null;
      },
    },
  };

  const api = new Function(
    "chrome",
    "chatGptConversationInfo",
    "callLog",
    "setTimeout",
    "clearTimeout",
    `
    const CFG = { experimentalZAiEnabled: false, experimentalDeepSeekEnabled: false, experimentalGeminiEnabled: false };
    const experimentalSiteEnabled = () => false;
    const TAB_RECOVERY_COOLDOWN_MS = 30000;
    const BROWSER_RECOVERY_TAB_TIMEOUT_MS = 5000;
    const BROWSER_RECOVERY_CHAIN_TIMEOUT_MS = 15000;
    const BROWSER_RECOVERY_RETRY_COOLDOWN_MS = 30000;
    const tabRecoveryAttemptAt = new Map();
    const browserRegistryRecoveryCooldownUntil = new Map();
    let browserRegistryRecoveryInFlight = null;
    let browserRegistryRecoveryDiagnostics = {
      last_run_started_at: null,
      last_run_finished_at: null,
      last_duration_ms: 0,
      total_tabs: 0,
      observed: 0,
      timed_out: 0,
      failed: 0,
      cooldown_skipped: 0,
      chain_capped: false,
      chain_capped_skipped: 0,
      tab_timeout_ms: BROWSER_RECOVERY_TAB_TIMEOUT_MS,
      chain_timeout_ms: BROWSER_RECOVERY_CHAIN_TIMEOUT_MS,
      retry_cooldown_ms: BROWSER_RECOVERY_RETRY_COOLDOWN_MS,
      active_cooldown_tabs: 0,
      status: "idle",
    };
    const browserTabScopes = new Map();
    const browserSessionTargets = new Map();
    const waitForTabComplete = async () => {};
    const sleep = async () => {};
    const missingReceiverError = (e) => /receiving end does not exist|could not establish connection/i.test(String(e?.message || e || ""));
    ${registrySource}
    function supportedBrowserRegistryProviders() {
      return PROVIDER_ENTRIES.filter((entry) => (entry.tier === "core" || entry.tier === "supported_dynamic") && typeof entry.parseConversation === "function");
    }
    ${ownershipSource}
    ${urlParserSource}
    ${convInfoTabSource}
    ${recoverRegistrySource}
    return {
      conversationInfoForTab,
      recoverOpenChatGptBrowserRegistry,
      getDiagnostics: () => (typeof getBrowserRegistryRecoveryDiagnostics === "function" ? getBrowserRegistryRecoveryDiagnostics() : null),
      clearCooldown: (tabId) => (typeof clearTabBrowserRegistryRecoveryCooldown === "function" ? clearTabBrowserRegistryRecoveryCooldown(tabId) : false),
      browserTabScopes,
      browserRegistryRecoveryCooldownUntil,
    };
    `,
  )(
    chrome,
    chatGptConversationInfo,
    (...args) => logs.push(args.join(" ")),
    (fn, ms) => clock.setTimer(fn, ms),
    (id) => clock.clearTimer(id),
  );

  return { api, logs, reloadCalls, probedTabs, clock };
}

test("user recovers healthy tabs when one tab hangs during browser registry recovery | Given two open ChatGPT tabs where tab 1 hangs in h2w_get_convkey and tab 2 responds normally | When recoverOpenChatGptBrowserRegistry runs with bounded per-tab timeout | Then tab 1 times out without reloading, tab 2 is still observed, and recovery diagnostics report the timeout", { timeout: 5000 }, async () => {
  const clock = createVirtualClock();
  const tabs = [
    { id: 1, url: "https://chatgpt.com/c/11111111-1111-4111-8111-111111111111" },
    { id: 2, url: "https://chatgpt.com/c/22222222-2222-4222-8222-222222222222" },
  ];
  const h = createBrowserRegistryRecoveryHarness({
    tabs,
    clock,
    tabMessageHandler: (tabId) => {
      if (tabId === 1) return new Promise(() => {});
      return Promise.resolve({
        site: "chatgpt",
        url: tabs[1].url,
        convKey: tabs[1].url,
        browserSessionRef: "bs_tab2",
        browserGeneration: 1,
        registrationStatus: "registry_observed",
      });
    },
  });

  const recoveryPromise = h.api.recoverOpenChatGptBrowserRegistry({
    tabTimeoutMs: 5000,
    chainTimeoutMs: 15000,
    retryCooldownMs: 30000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  await clock.advance(5000);
  const result = await recoveryPromise;

  assert.deepEqual(result, { observed: 1 });
  assert.equal(h.reloadCalls.length, 0, "tab timeout must never force-reload a live tab");
  assert.deepEqual(h.probedTabs.map((p) => p.tabId), [1, 2]);
  const diag = h.api.getDiagnostics();
  assert.ok(diag, "recovery diagnostics must be exposed");
  assert.equal(diag.observed, 1);
  assert.equal(diag.timed_out, 1);
  assert.equal(diag.chain_capped, false);
  assert.equal(diag.status, "partial_timeout");
});

test("user caps total wait across a multi-tab browser registry recovery chain | Given five open ChatGPT tabs that all hang past the per-tab timeout | When recoverOpenChatGptBrowserRegistry runs with a 5s per-tab budget and 15s whole-chain cap on a virtual clock | Then recovery stops at the 15s chain cap after three tabs, skips the remaining two tabs, and diagnostics record chain_capped with accurate counts", { timeout: 5000 }, async () => {
  const clock = createVirtualClock();
  const tabs = [11, 12, 13, 14, 15].map((id) => ({
    id,
    url: `https://chatgpt.com/c/${id}111111-1111-4111-8111-111111111111`,
  }));
  const h = createBrowserRegistryRecoveryHarness({
    tabs,
    clock,
    tabMessageHandler: () => new Promise(() => {}),
  });

  const recoveryPromise = h.api.recoverOpenChatGptBrowserRegistry({
    tabTimeoutMs: 5000,
    chainTimeoutMs: 15000,
    retryCooldownMs: 30000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  await clock.advance(5000);
  await clock.advance(5000);
  await clock.advance(5000);
  const result = await recoveryPromise;

  assert.deepEqual(result, { observed: 0 });
  assert.deepEqual(h.probedTabs.map((p) => p.tabId), [11, 12, 13]);
  assert.equal(h.reloadCalls.length, 0);
  const diag = h.api.getDiagnostics();
  assert.ok(diag, "chain-capped diagnostics must be exposed");
  assert.equal(diag.timed_out, 3);
  assert.equal(diag.chain_capped, true);
  assert.equal(diag.chain_capped_skipped, 2);
  assert.equal(diag.status, "chain_capped");
  assert.ok(diag.last_duration_ms <= 15000);
});

test("user finishes a slow multi-project registration without cancelling it or returning stale account A on refresh timeout | Given a ChatGPT tab on account A that runs a slow 17s registration for account B while an explicit refreshObservation handshake hits its 5s bounded wait | When the recovery wait expires before registration finishes and the slow registration later completes at 17s | Then the timed-out refresh handshake returns no stale account A session ref, does not cancel the in-flight registration, and both content and background converge onto account B once the slow registration completes", { timeout: 5000 }, async () => {
  const backgroundSource = fs.readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
  const wakeSource = fs.readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
  const clock = createVirtualClock();
  const CONV_ID = "33333333-3333-4333-8333-333333333333";
  const CONV_KEY = `https://chatgpt.com/c/${CONV_ID}`;
  const TAB_ID = 77;
  const projects = Array.from({ length: 100 }, (_, i) => ({ id: `g-p-proj${i}`, name: `Project ${i}` }));

  const ownershipSource = sliceSource(
    backgroundSource,
    "// ---- WebChat registration ownership and document generation (begin) ----",
    "// ---- WebChat registration ownership and document generation (end) ----",
    "ownership helpers",
  );
  const observeSource = sliceSource(
    backgroundSource,
    "async function observeBrowserConversation(",
    "\nfunction validBrowserProfileSeed(",
    "observeBrowserConversation",
  );
  const browserCapabilitiesSource = sliceSource(
    backgroundSource,
    "function browserProviderCapabilities(",
    "\n// ---- WebChat registration ownership",
    "browserProviderCapabilities",
  );
  const registrationSource = sliceSource(
    wakeSource,
    "  async function currentAdapterProjectIdentity(convKey)",
    "\n  function startConversationRouteWatch()",
    "registration helpers",
  );
  const h2wGetConvKeySource = sliceSource(
    wakeSource,
    '      if (msg?.type === "h2w_get_convkey") {',
    '\n      if (msg?.type === "h2w_snapshot_turn") {',
    "h2w_get_convkey",
  );

  let currentAccount = "acct-a";
  let h2wRegisterCalls = 0;
  let observeCalls = 0;

  const bg = new Function(
    "TAB_ID",
    "CONV_ID",
    "CONV_KEY",
    "clock",
    `
    let browserEndpoint = { endpoint_ref: "bep_" + "1".repeat(64), consent_revision: 0 };
    const browserTabScopes = new Map();
    const browserSessionTargets = new Map();
    const getOrCreateBrowserProfileSeed = async () => "a".repeat(64);
    const getBrowserObservationGeneration = async () => 1;
    const registerLocalBrowserEndpoint = async () => browserEndpoint;
    const getProviderEntry = (site) => (site === "chatgpt" ? { site: "chatgpt", tier: "core", parseConversation: () => ({ site: "chatgpt", conversation_id: CONV_ID, convKey: CONV_KEY }) } : null);
    const postBrowserRegistry = async (body) => {
      if (body.operation === "provider.observe") return { ok: true };
      if (body.operation === "resource.observe") {
        // Simulate 100-project space.observe batch taking ~170ms each = 17s total on virtual clock.
        if (body.kind === "space") {
          await new Promise((resolve) => clock.setTimer(resolve, 170));
        }
        const prefix = body.kind === "account" ? "ba_" : body.kind === "space" ? "bp_" : "bs_";
        const tag = body.kind === "session" ? body.parent_ref + "_" + body.native_identity : body.native_identity;
        const ref = prefix + Buffer.from(tag).toString("hex").slice(0, 64).padEnd(64, "0");
        return { ok: true, resource: { resource_ref: ref }, pending_dispatch: null };
      }
      return { ok: true };
    };
    ${ownershipSource}
    ${browserCapabilitiesSource}
    ${observeSource}
    return {
      browserTabScopes,
      browserSessionTargets,
      observeBrowserConversation,
      beginTabRegistrationClaim,
      isTabRegistrationClaimCurrent,
    };
    `,
  )(TAB_ID, CONV_ID, CONV_KEY, clock);

  const handleH2wRegister = async (msg) => {
    h2wRegisterCalls += 1;
    const claim = bg.beginTabRegistrationClaim(msg, { tab: { id: TAB_ID, url: CONV_KEY }, frameId: 0, documentId: "doc-1" });
    assert.equal(claim.ok, true);
    const obs = await bg.observeBrowserConversation({
      provider: "chatgpt",
      tabId: TAB_ID,
      convKey: CONV_KEY,
      pageInfo: { site: "chatgpt", conversation_id: CONV_ID, project_id: null, convKey: CONV_KEY },
      accountNativeIdentity: msg.accountNativeIdentity,
      projects: msg.browserProjects || [],
      registrationClaim: claim,
    });
    observeCalls += 1;
    return {
      bound: false,
      browser_session_ref: obs?.sessionRef || null,
      browser_generation: obs?.observationGeneration || null,
      browser_account_ref: obs?.accountRef || null,
      browser_space_ref: obs?.spaceRef || null,
    };
  };

  const content = new Function(
    "handleH2wRegister",
    "getCurrentAccount",
    "projects",
    "CONV_ID",
    "CONV_KEY",
    "setTimeout",
    "clearTimeout",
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
      getAccountObservation: async () => ({ nativeIdentity: getCurrentAccount(), email: null }),
    };
    const location = { href: CONV_KEY, origin: "https://chatgpt.com" };
    const runtimeAlive = () => true;
    const browserAccountNativeIdentity = async () => getCurrentAccount();
    const chatGptProjectCatalog = async (acct) => (acct === "acct-b" ? projects : []);
    const currentChatGptProjectFromCatalog = () => null;
    const chatGptConversationId = () => CONV_ID;
    const fetchChatGptConversationSnapshot = async () => ({ ok: true, userMessageId: "u1" });
    const fetchChatGptConversation = async () => ({ ok: false });
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationRef";
    const sessionStorage = { getItem: () => null, removeItem: () => {} };
    const sendBg = async (msg) => (msg?.type === "h2w_register" ? handleH2wRegister(msg) : null);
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
      register: (reason, opts) => registerCurrentConversation(reason, opts),
      handleMessage,
      state: () => ({
        convKey: registeredConvKey,
        sessionRef: registeredBrowserSessionRef,
        generation: registeredBrowserGeneration,
        account: registeredAccountNativeIdentity,
      }),
    };
    `,
  )(
    handleH2wRegister,
    () => currentAccount,
    projects,
    CONV_ID,
    CONV_KEY,
    (fn, ms) => clock.setTimer(fn, ms),
    (id) => clock.clearTimer(id),
  );

  // 1. Register Account A first.
  const regA = await content.register("startup");
  const sessionA = regA.browser_session_ref;
  assert.ok(sessionA, "account A session must register initially");
  assert.equal(content.state().sessionRef, sessionA);

  // 2. Switch to Account B (100 projects -> 17s on virtual clock) and trigger an explicit bounded recovery refresh (5s wait).
  currentAccount = "acct-b";
  const slowRefreshPromise = content.handleMessage({
    type: "h2w_get_convkey",
    refreshObservation: true,
    waitTimeoutMs: 5000,
  });
  await clock.advance(5000);
  const timedOutReply = await slowRefreshPromise;

  // R2-1: timed-out refresh must NOT return stale account A sessionRef.
  assert.equal(timedOutReply.recoveryTimedOut, true);
  assert.equal(timedOutReply.registrationPending, true);
  assert.equal(timedOutReply.registrationStatus, "registration_pending");
  assert.equal(timedOutReply.browserSessionRef, null, "timed-out refresh must not expose stale account A sessionRef");
  assert.equal(timedOutReply.browserGeneration, null);

  // R1-2 / R1-1 / R2-3: the slow 17s registration continues uninterrupted and converges both sides to Account B.
  await clock.advance(13000);
  const settledReply = await content.handleMessage({ type: "h2w_get_convkey" });
  assert.equal(h2wRegisterCalls, 2, "slow registration must not be cancelled or duplicated");
  assert.equal(observeCalls, 2);
  const sessionB = content.state().sessionRef;
  assert.ok(sessionB && sessionB !== sessionA, "content must converge onto account B session");
  assert.equal(settledReply.browserSessionRef, sessionB);
  assert.equal(bg.browserTabScopes.get(TAB_ID)?.accountRef, "ba_" + Buffer.from("acct-b").toString("hex").slice(0, 64).padEnd(64, "0"));
  assert.equal(bg.browserSessionTargets.get(sessionB)?.tabId, TAB_ID);
  assert.equal(bg.browserSessionTargets.get(sessionA), undefined, "stale account A target must be replaced");
});

test("user skips recently timed-out tabs during retry cooldown and retries after cooldown expires or registration succeeds | Given tab 1 timed out during browser registry recovery | When recovery runs again inside the 30s retry cooldown window | Then tab 1 is skipped with cooldown_skipped diagnostics while healthy tabs recover, and once cooldown expires or tab 1 completes h2w_register the cooldown clears", { timeout: 5000 }, async () => {
  const clock = createVirtualClock();
  let tab1Hangs = true;
  const tabs = [
    { id: 1, url: "https://chatgpt.com/c/11111111-1111-4111-8111-111111111111" },
    { id: 2, url: "https://chatgpt.com/c/22222222-2222-4222-8222-222222222222" },
  ];
  const h = createBrowserRegistryRecoveryHarness({
    tabs,
    clock,
    tabMessageHandler: (tabId) => {
      if (tabId === 1 && tab1Hangs) return new Promise(() => {});
      return Promise.resolve({
        site: "chatgpt",
        url: tabs[tabId - 1].url,
        convKey: tabs[tabId - 1].url,
        browserSessionRef: `bs_tab_${tabId}`,
        browserGeneration: 1,
        registrationStatus: "registry_observed",
      });
    },
  });

  // Pass 1: tab 1 times out at t+5000 -> cooldown set until t+35000; tab 2 observed.
  const pass1 = h.api.recoverOpenChatGptBrowserRegistry({
    tabTimeoutMs: 5000,
    chainTimeoutMs: 15000,
    retryCooldownMs: 30000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  await clock.advance(5000);
  assert.deepEqual(await pass1, { observed: 1 });

  // Pass 2 inside 30s cooldown: tab 1 is skipped without probing; tab 2 still recovers.
  await clock.advance(10000);
  const pass2 = await h.api.recoverOpenChatGptBrowserRegistry({
    tabTimeoutMs: 5000,
    chainTimeoutMs: 15000,
    retryCooldownMs: 30000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  assert.deepEqual(pass2, { observed: 1 });
  assert.equal(h.probedTabs.filter((p) => p.tabId === 1).length, 1, "tab 1 must not be probed during cooldown");
  assert.equal(h.api.getDiagnostics().cooldown_skipped, 1);

  // Registration success clears cooldown immediately.
  tab1Hangs = false;
  h.api.clearCooldown(1);
  const pass3 = await h.api.recoverOpenChatGptBrowserRegistry({
    tabTimeoutMs: 5000,
    chainTimeoutMs: 15000,
    retryCooldownMs: 30000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  assert.deepEqual(pass3, { observed: 2 });

  // Natural expiry: trigger another timeout, advance past 30s cooldown, and verify retry runs.
  tab1Hangs = true;
  const pass4 = h.api.recoverOpenChatGptBrowserRegistry({
    tabTimeoutMs: 5000,
    chainTimeoutMs: 15000,
    retryCooldownMs: 30000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  await clock.advance(5000);
  assert.deepEqual(await pass4, { observed: 1 });

  await clock.advance(30001);
  tab1Hangs = false;
  const pass5 = await h.api.recoverOpenChatGptBrowserRegistry({
    tabTimeoutMs: 5000,
    chainTimeoutMs: 15000,
    retryCooldownMs: 30000,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  assert.deepEqual(pass5, { observed: 2 });
});

test("user keeps wake route recovery isolated per account while preserving own-task and unbound manual direct | Given account A owns a bound ChatGPT conversation whose tab is missing while account B has a tab open at the same URL | When routeWakeAttempt runs URL recovery for account A | Then account B receives zero h2w_wake messages and account A binding tabId is not rebound to account B, while same-account own-task wake with Auto off, unbound manual direct, and Z.ai or DeepSeek wakes without account_ref all succeed", { timeout: 5000 }, async () => {
  const backgroundSource = fs.readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
  const clock = createVirtualClock();
  const ownershipSource = sliceSource(
    backgroundSource,
    "// ---- WebChat registration ownership and document generation (begin) ----",
    "// ---- WebChat registration ownership and document generation (end) ----",
    "ownership helpers",
  );
  const convInfoTabSource = sliceSource(
    backgroundSource,
    "function enrichConversationInfoWithBrowserScope(",
    "\n// ---- ChatGPT MAIN-world",
    "conversationInfoForTab",
  );
  const routeWakeSource = sliceSource(
    backgroundSource,
    "async function routeWakeAttempt(",
    "\n// ---- Conversation handoff",
    "routeWakeAttempt + deliverWakeToTab",
  );
  const urlParserSource = sliceSource(
    backgroundSource,
    "function browserConversationInfoFromSupportedUrl(",
    "\nfunction enrichConversationInfoWithBrowserScope(",
    "browserConversationInfoFromSupportedUrl",
  );
  const registrySource = sliceSource(
    backgroundSource,
    "const UUID_RE =",
    "\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =",
    "PROVIDER_REGISTRY",
  );

  const CONV_A = "https://chatgpt.com/c/aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
  const UNBOUND_CONV = "https://chatgpt.com/c/bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
  const ZAI_CONV = "https://chat.z.ai/c/zai-conv-1";
  const DEEPSEEK_CONV = "https://chat.deepseek.com/a/chat/s/ds-conv-1";

  let storedBindings = {
    [`${CONV_A}::ws1`]: {
      convKey: CONV_A,
      workspace_id: "ws1",
      site: "chatgpt",
      tabId: 10,
      tabUrl: CONV_A,
      browser_account_ref: "ba_acct_a",
      herdr_app_keyword: "herdr",
    },
    [`${ZAI_CONV}::ws2`]: {
      convKey: ZAI_CONV,
      workspace_id: "ws2",
      site: "zai",
      tabId: 50,
      tabUrl: ZAI_CONV,
    },
    [`${DEEPSEEK_CONV}::ws3`]: {
      convKey: DEEPSEEK_CONV,
      workspace_id: "ws3",
      site: "deepseek",
      tabId: 60,
      tabUrl: DEEPSEEK_CONV,
    },
  };
  let openTabs = [
    { id: 20, url: CONV_A, status: "complete" },
    { id: 40, url: UNBOUND_CONV, status: "complete" },
    { id: 50, url: ZAI_CONV, status: "complete" },
    { id: 60, url: DEEPSEEK_CONV, status: "complete" },
  ];
  let autoEnabled = true;
  const sentMessages = [];
  const logs = [];

  const chatGptConversationInfo = (rawUrl) => {
    const m = String(rawUrl || "").match(/^https:\/\/chatgpt\.com\/c\/([^/?#]+)/);
    return m ? { site: "chatgpt", conversation_id: m[1], project_id: null, convKey: `https://chatgpt.com/c/${m[1]}` } : null;
  };

  const chrome = {
    tabs: {
      get: async (tabId) => {
        const tab = openTabs.find((t) => t.id === tabId);
        if (!tab) throw new Error("No tab with id");
        return tab;
      },
      query: async (spec) => {
        const pat = String(spec?.url || "");
        const prefix = pat.replace(/\*$/, "");
        return openTabs.filter((t) => String(t.url || "").startsWith(prefix));
      },
      reload: async () => {},
      sendMessage: async (tabId, msg) => {
        sentMessages.push({ tabId, msg });
        if (msg?.type === "h2w_get_convkey") {
          const tab = openTabs.find((t) => t.id === tabId);
          return tab ? { convKey: tab.url, url: tab.url, site: "chatgpt" } : null;
        }
        return { ok: true, submitted: true };
      },
    },
  };

  const api = new Function(
    "chrome",
    "chatGptConversationInfo",
    "getStoredBindings",
    "setStoredBindings",
    "isAutoEnabled",
    "callLog",
    "setTimeout",
    "clearTimeout",
    `
    const CFG = { experimentalZAiEnabled: true, experimentalDeepSeekEnabled: true, experimentalGeminiEnabled: false, wakeTemplate: "wake {status}" };
    const experimentalSiteEnabled = () => true;
    const TAB_RECOVERY_COOLDOWN_MS = 30000;
    const BROWSER_RECOVERY_TAB_TIMEOUT_MS = 5000;
    const BROWSER_RECOVERY_CHAIN_TIMEOUT_MS = 15000;
    const BROWSER_RECOVERY_RETRY_COOLDOWN_MS = 30000;
    const MANUAL_LLM_JUDGE_TIMEOUT_MS = 15000;
    const tabRecoveryAttemptAt = new Map();
    const browserRegistryRecoveryCooldownUntil = new Map();
    const browserTabScopes = new Map();
    const browserSessionTargets = new Map();
    const waitForTabComplete = async () => {};
    const sleep = async () => {};
    const missingReceiverError = (e) => /receiving end does not exist|could not establish connection/i.test(String(e?.message || e || ""));
    const automationEnabledForBinding = () => isAutoEnabled();
    const automationRuntimeGate = async () => ({ ok: true });
    const loadHandoffTransfers = async () => ({});
    const activeTransferFromSource = () => null;
    const bindingDeliveryConvKey = (b) => b?.active_conv_key || b?.convKey || null;
    const isProjectScopedBinding = () => false;
    const bindingRequiredApps = (b) => (b?.herdr_app_keyword ? [b.herdr_app_keyword] : []);
    const normalizeWorkspaceId = (b) => b?.workspace_id || null;
    const workingPaneMap = () => ({});
    const cachedPushWorkspaceCatalog = () => [];
    const workspaceMetaForBinding = () => null;
    const canonicalWorkspaceLabel = () => "";
    const fetchState = async () => ({ ok: true, agents: [], workspaces: [] });
    const agentsInWorkspace = () => [];
    const formatWorkspaceRoster = () => ({ roster: "roster", idle_hint: "", working_count: 0, workspace_label: "ws1" });
    const workspaceTitleWithId = ({ id }) => id;
    const reconcileWorkspaceWakeKind = (k) => k;
    const defaultWakeTemplate = () => "wake";
    const defaultPartialTemplate = () => "partial";
    const buildWakeTemplate = (t) => t;
    const configuredManualContinueMessage = () => "Continue";
    const loadBindings = async () => structuredClone(getStoredBindings());
    const saveBindings = async (next) => { setStoredBindings(structuredClone(next)); };
    const bindingStoreKeyFromBinding = (b) => (b?.convKey && (b?.workspace_id || b?.storeKey) ? (b.storeKey || (b.convKey + "::" + b.workspace_id)) : null);
    const bindingsForConv = (bindings, convKey) => Object.entries(bindings || {}).filter(([, b]) => b?.convKey === convKey).map(([storeKey, b]) => ({ storeKey, ...b }));
    const primaryBindingForConv = (bindings, convKey) => bindingsForConv(bindings, convKey)[0] || null;
    const runtimeSemanticCapabilities = async () => ({ chat_available: false });
    const rememberIdleNudge = (_k, v) => v;
    const clearProgressTimer = () => {};
    ${registrySource}
    ${ownershipSource}
    ${urlParserSource}
    ${convInfoTabSource}
    ${routeWakeSource}
    return {
      browserTabScopes,
      browserSessionTargets,
      routeWakeAttempt,
      deliverWakeToTab,
      manualDirectContinue,
      getRouteDiagnostics: () => (typeof getBrowserRouteRecoveryDiagnostics === "function" ? getBrowserRouteRecoveryDiagnostics() : null),
    };
    `,
  )(
    chrome,
    chatGptConversationInfo,
    () => storedBindings,
    (next) => { storedBindings = next; },
    () => autoEnabled,
    (...args) => logs.push(args.join(" ")),
    (fn, ms) => clock.setTimer(fn, ms),
    (id) => clock.clearTimer(id),
  );

  // Tab 20 is at CONV_A, but logged in as Account B!
  api.browserTabScopes.set(20, { provider: "chatgpt", accountRef: "ba_acct_b", observationGeneration: 1 });

  // Case A: Account A wake must NOT recover onto Account B's tab 20 or rebind A -> tab 20.
  const resA = await api.routeWakeAttempt(
    { storeKey: `${CONV_A}::ws1`, ...storedBindings[`${CONV_A}::ws1`] },
    { status: "settled", output: "done" },
  );
  assert.equal(resA.ok, false);
  assert.equal(sentMessages.filter((m) => m.tabId === 20 && m.msg?.type === "h2w_wake").length, 0, "account B tab must receive zero h2w_wake messages");
  assert.notEqual(storedBindings[`${CONV_A}::ws1`].tabId, 20, "account A binding must never rebind to account B tab");
  assert.ok((api.getRouteDiagnostics()?.rejected_account_mismatch || 0) >= 1);

  // Case B: Account B clicking manualDirectContinue on tab 20 must NOT inherit Account A's requiredApps or rebind A.
  const manualB = await api.manualDirectContinue(20, CONV_A);
  assert.equal(manualB.ok, true);
  const manualBMsg = sentMessages.find((m) => m.tabId === 20 && m.msg?.type === "h2w_wake");
  assert.ok(manualBMsg);
  assert.deepEqual(manualBMsg.msg.data.requiredApps, [], "account B manual direct must not inherit account A binding requiredApps");
  assert.notEqual(storedBindings[`${CONV_A}::ws1`].tabId, 20);

  // Case C: Own-task wake with Auto OFF recovers cleanly onto Account A's tab 30.
  openTabs.push({ id: 30, url: CONV_A, status: "complete" });
  api.browserTabScopes.set(30, { provider: "chatgpt", accountRef: "ba_acct_a", observationGeneration: 1 });
  api.browserSessionTargets.set("bs_a_30", { provider: "chatgpt", tabId: 30, convKey: CONV_A, accountRef: "ba_acct_a", observationGeneration: 1 });
  autoEnabled = false;
  const ownTaskRes = await api.routeWakeAttempt(
    { storeKey: `${CONV_A}::ws1`, ...storedBindings[`${CONV_A}::ws1`] },
    { status: "completed", output: "task done" },
    undefined,
    null,
    { ownTask: true },
  );
  assert.equal(ownTaskRes.ok, true);
  const ownWakeMsg = sentMessages.find((m) => m.tabId === 30 && m.msg?.type === "h2w_wake");
  assert.ok(ownWakeMsg, "own-task wake must recover onto Account A's matching tab even with Auto off");
  assert.equal(ownWakeMsg.msg.data.own_task, true);
  assert.equal(ownWakeMsg.msg.data.requireAccountIdentity, true);
  assert.equal(ownWakeMsg.msg.data.expectedSessionRef, "bs_a_30");
  assert.equal(storedBindings[`${CONV_A}::ws1`].tabId, 30);

  // Case D: Unbound manual direct stays legal without any browser_account_ref.
  const unboundRes = await api.manualDirectContinue(40, UNBOUND_CONV);
  assert.equal(unboundRes.ok, true);
  assert.equal(sentMessages.filter((m) => m.tabId === 40 && m.msg?.type === "h2w_wake").length, 1);

  // Case E: Z.ai and DeepSeek continue working without account_ref.
  autoEnabled = true;
  const zaiRes = await api.routeWakeAttempt(
    { storeKey: `${ZAI_CONV}::ws2`, ...storedBindings[`${ZAI_CONV}::ws2`] },
    { status: "settled", output: "zai ok" },
  );
  const dsRes = await api.routeWakeAttempt(
    { storeKey: `${DEEPSEEK_CONV}::ws3`, ...storedBindings[`${DEEPSEEK_CONV}::ws3`] },
    { status: "settled", output: "ds ok" },
  );
  assert.equal(zaiRes.ok, true);
  assert.equal(dsRes.ok, true);
});

test("user blocks h2w_wake composer mutation when a tab switches from account A to account B mid-flight | Given an account-owned wake delivered to a ChatGPT tab whose live account flips from A to B before submit | When wake.js executes h2w_wake | Then zero composer insert or submit occurs and the wake fails closed with account mismatch", { timeout: 5000 }, async () => {
  const wakeSource = fs.readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");
  const performWakeSource = sliceSource(
    wakeSource,
    "  async function performWake(data) {",
    "\n  // ---- Delivery confirmation",
    "performWake",
  );
  const h2wWakeSource = sliceSource(
    wakeSource,
    '      if (msg?.type === "h2w_wake") {',
    '\n      // Generic Web Page Assist owns this message.',
    "h2w_wake handler",
  );

  const CONV = "https://chatgpt.com/c/cccccccc-cccc-4ccc-8ccc-cccccccccccc";
  let liveAccount = "acct-a";
  const composerMutations = [];

  const api = new Function(
    "getLiveAccount",
    "composerMutations",
    "CONV",
    `
    let registeredConvKey = CONV;
    let registeredAccountNativeIdentity = "acct-a";
    let registeredBrowserSessionRef = "bs_acct_a";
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
    let automationRuntimeAvailable = true;
    let conversationHealth = null;
    const CONVERSATION_HEALTH = null;
    const ADAPTER = {
      name: "chatgpt",
      needsMainWorldInsert: true,
      getConversationKey: () => CONV,
      getSelectedComposerApps: () => [],
      composerHasOnlyAppPills: () => false,
      inputHasContent: () => false,
      getAccountObservation: async () => ({ nativeIdentity: getLiveAccount(), email: null }),
      getAccountNativeIdentity: async () => getLiveAccount(),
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
      composerMutations.push({ type: "insert", text, account: getLiveAccount() });
      return true;
    };
    const submitChatGptOnce = async () => {
      composerMutations.push({ type: "submit", account: getLiveAccount() });
      return { ok: true, attempted: true };
    };
    const submit = async () => true;
    const clearComposer = async () => {};
    const wait = async () => {};
    const ensureConversationHealth = async () => {};
    const markConversationState = () => {};
    const refreshAutomationState = async () => true;
    const confirmReplyStarted = async () => ({ monitored: false });
    const sendBg = async () => ({ ok: true });
    const resetRegistrationOnAccountSwitch = (nextAcct) => {
      if (nextAcct !== registeredAccountNativeIdentity) {
        registeredAccountNativeIdentity = null;
        registeredBrowserSessionRef = null;
      }
    };
    ${performWakeSource}
    function handleWake(msg) {
      return new Promise((resolve) => {
        const sendResponse = (resp) => resolve(resp);
        ${h2wWakeSource}
      });
    }
    return {
      handleWake,
      setRegistered(acct, sref) {
        registeredAccountNativeIdentity = acct;
        registeredBrowserSessionRef = sref;
      },
    };
    `,
  )(() => liveAccount, composerMutations, CONV);

  // Flip live account to B before account-owned h2w_wake runs.
  liveAccount = "acct-b";
  const rejected = await api.handleWake({
    type: "h2w_wake",
    data: {
      template: "Continue account A task",
      autoAllow: true,
      requireAccountIdentity: true,
      expectedConvKey: CONV,
      expectedSessionRef: "bs_acct_a",
    },
  });
  assert.equal(rejected.ok, false);
  assert.equal(rejected.identityInvalidated, true);
  assert.equal(composerMutations.length, 0, "account switch before h2w_wake must leave composer untouched");

  // Unbound manual direct (requireAccountIdentity not set) stays legal without registered account tracking.
  api.setRegistered(null, null);
  liveAccount = null;
  const manualOk = await api.handleWake({
    type: "h2w_wake",
    data: {
      template: "Continue manually",
      manual: true,
      autoAllow: false,
    },
  });
  assert.equal(manualOk.ok, true);
  assert.equal(composerMutations.length, 2);
});
