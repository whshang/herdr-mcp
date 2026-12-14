// json-bridge.js — z.ai / DeepSeek tool bridge without an MCP Connector.
// It intercepts a textarea submit, injects a compact Herdr tool protocol, parses
// assistant JSON tool calls, executes them through the background service worker,
// and feeds TOOL_RESULT messages back until the model returns a normal answer.
(async function () {
  const ADAPTER = window.__H2W_ADAPTER__;
  const SPEAKS = window.__H2W_SPEAKS_JSON__;
  const CORE = globalThis.H2W_JSON_BRIDGE_CORE;
  if (!ADAPTER || !SPEAKS?.enabled || !CORE || ADAPTER.policy?.jsonBridge !== true) {
    window.__H2W_JSON_BRIDGE__ = null;
    return;
  }

  const experimentalFlag = ADAPTER.policy?.experimentalStorageFlag || null;
  let experimentalEnabled = !experimentalFlag;
  let experimentalEpoch = experimentalFlag ? 1 : 0;
  let sawExperimentalStorageChange = false;
  let bridgeInitialized = false;
  let bridgeStarted = false;
  let observer = null;
  let resumeTimer = null;
  let hookTimer = null;

  function isBridgeEnabled() {
    return !experimentalFlag || experimentalEnabled === true;
  }

  function isEpochCurrent(expectedEpoch) {
    if (!experimentalFlag) return true;
    if (experimentalEnabled !== true) return false;
    return expectedEpoch == null ? true : experimentalEpoch === expectedEpoch;
  }

  const ROUND_YIELD_INTERVAL = 12;
  const MAX_BATCH_CALLS = 24;
  const REPLY_TIMEOUT_MS = 120000;
  const STABLE_TICKS = 4;
  const TICK_MS = 500;

  let catalog = null;
  let catalogPromise = null;
  let catalogFailedAt = 0;
  let running = false;
  let selfSendingUntil = 0;
  let currentTaskSeq = 0;
  let foldScheduled = false;
  let resumeScheduled = false;
  let lastResumeFingerprint = "";

  function applyExperimentalState(nextEnabled) {
    if (!experimentalFlag) return;
    const enabled = nextEnabled === true;
    try { ADAPTER.setSiteControlEnabled?.(enabled); } catch (_) {}
    if (enabled === experimentalEnabled) {
      if (!enabled) {
        try { ADAPTER.cancelPendingSends?.(); } catch (_) {}
      }
      return;
    }
    experimentalEnabled = enabled;
    experimentalEpoch += 1;
    if (!enabled) {
      currentTaskSeq += 1;
      running = false;
      catalog = null;
      catalogPromise = null;
      resumeScheduled = false;
      if (resumeTimer) {
        clearTimeout(resumeTimer);
        resumeTimer = null;
      }
      try { ADAPTER.cancelPendingSends?.(); } catch (_) {}
      if (window.__H2W_JSON_BRIDGE__) {
        window.__H2W_JSON_BRIDGE__.enabled = false;
      }
      return;
    }
    if (!bridgeInitialized) return;
    if (!bridgeStarted) {
      startBridgeRuntime();
    } else {
      bridgeApi.enabled = true;
      window.__H2W_JSON_BRIDGE__ = bridgeApi;
      hookInput();
    }
  }

  async function syncExperimentalStateFromStorage() {
    if (!experimentalFlag) return true;
    try {
      const cfg = await chrome.storage.local.get([experimentalFlag]);
      applyExperimentalState(cfg?.[experimentalFlag] === true);
    } catch (_) {
      applyExperimentalState(false);
    }
    return isBridgeEnabled();
  }

  if (experimentalFlag) {
    try {
      chrome.storage?.onChanged?.addListener((changes, areaName) => {
        if (areaName !== "local" || !changes) return;
        if (!Object.prototype.hasOwnProperty.call(changes, experimentalFlag)) return;
        sawExperimentalStorageChange = true;
        applyExperimentalState(changes[experimentalFlag]?.newValue === true);
      });
    } catch (_) {}
    try {
      chrome.runtime?.onMessage?.addListener((msg) => {
        if (msg?.type !== "h2w_automation_changed") return;
        if (msg?.experimentalSites && Object.prototype.hasOwnProperty.call(msg.experimentalSites, ADAPTER.name)) {
          sawExperimentalStorageChange = true;
          applyExperimentalState(msg.experimentalSites[ADAPTER.name] === true);
        } else {
          void syncExperimentalStateFromStorage();
        }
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
      experimentalEnabled = initialEnabled;
      try { ADAPTER.setSiteControlEnabled?.(experimentalEnabled); } catch (_) {}
      if (!experimentalEnabled) {
        console.log(`[h2w-json] ${ADAPTER.name} integration is experimental and disabled`);
        window.__H2W_JSON_BRIDGE__ = null;
      }
    }
  }

  function runtimeAlive() {
    try { return !!chrome.runtime?.id; } catch (_) { return false; }
  }

  function sendBg(message) {
    return new Promise((resolve) => {
      try {
        chrome.runtime.sendMessage(message, (response) => {
          if (chrome.runtime.lastError || response === undefined) resolve(null);
          else resolve(response);
        });
      } catch (_) { resolve(null); }
    });
  }

  async function ensureCatalog(force = false, expectedEpoch = experimentalEpoch) {
    if (!isEpochCurrent(expectedEpoch)) return null;
    if (catalog?.length && !force) return catalog;
    if (!force && catalogFailedAt && Date.now() - catalogFailedAt < 5000) return null;
    if (catalogPromise) return catalogPromise;
    catalogPromise = (async () => {
      const response = await sendBg({
        type: "h2w_json_bridge_catalog",
        site: ADAPTER.name,
        convKey: ADAPTER.getConversationKey(),
      });
      if (!isEpochCurrent(expectedEpoch)) return null;
      const tools = response?.ok && Array.isArray(response.tools) ? response.tools : null;
      if (!tools?.length) {
        catalogFailedAt = Date.now();
        console.log("[h2w-json] Herdr tool catalog unavailable", response?.error || "no-response");
        return null;
      }
      catalog = tools;
      catalogFailedAt = 0;
      console.log(`[h2w-json] ready on ${ADAPTER.name}: ${tools.length} Herdr tools`);
      return catalog;
    })().finally(() => { catalogPromise = null; });
    return catalogPromise;
  }

  function inputText() {
    const el = ADAPTER.getInputEl();
    if (!el) return "";
    return String(el.value != null ? el.value : (el.innerText || el.textContent || ""));
  }

  function isSelfSending() {
    return Date.now() < selfSendingUntil;
  }

  async function waitComposerCleared(timeoutMs = 7000, expectedEpoch = experimentalEpoch) {
    const started = Date.now();
    while (Date.now() - started < timeoutMs) {
      if (!isEpochCurrent(expectedEpoch)) return false;
      const el = ADAPTER.getInputEl();
      if (!el || !ADAPTER.inputHasContent()) return true;
      await new Promise((resolve) => setTimeout(resolve, 150));
      if (!isEpochCurrent(expectedEpoch)) return false;
    }
    return isEpochCurrent(expectedEpoch) && !ADAPTER.inputHasContent();
  }

  async function sendRaw(text, expectedEpoch = experimentalEpoch) {
    if (!runtimeAlive() || !isEpochCurrent(expectedEpoch)) return false;
    const el = ADAPTER.getInputEl();
    if (!el) return false;
    const oldOpacity = el.style.opacity;
    el.style.opacity = "0";
    try {
      if (!isEpochCurrent(expectedEpoch)) return false;
      if (ADAPTER.fillInput(text) === false) return false;
      await new Promise((resolve) => setTimeout(resolve, 420));
      if (!isEpochCurrent(expectedEpoch)) return false;
      selfSendingUntil = Date.now() + 3000;
      if (!ADAPTER.send()) return false;
      let cleared = await waitComposerCleared(5000, expectedEpoch);
      if (!isEpochCurrent(expectedEpoch)) return false;
      if (!cleared) {
        const form = ADAPTER.getInputEl()?.closest("form");
        if (form && typeof form.requestSubmit === "function") {
          selfSendingUntil = Date.now() + 2000;
          try { form.requestSubmit(); } catch (_) {}
          cleared = await waitComposerCleared(2500, expectedEpoch);
        }
      }
      return isEpochCurrent(expectedEpoch) && cleared;
    } finally {
      if (!isEpochCurrent(expectedEpoch)) {
        try { if (el.isConnected) el.style.opacity = oldOpacity || ""; } catch (_) {}
      } else {
        setTimeout(() => {
          try { if (el.isConnected) el.style.opacity = oldOpacity || ""; } catch (_) {}
        }, 550);
      }
    }
  }

  function replySnapshot() {
    return {
      text: SPEAKS.getLatestReply(),
      count: SPEAKS.getReplyBlockCount(),
      href: location.href,
    };
  }

  async function waitForReply(before, timeoutMs = REPLY_TIMEOUT_MS, expectedEpoch = experimentalEpoch) {
    const started = Date.now();
    let sawReply = false;
    let last = "";
    let stable = 0;
    while (Date.now() - started < timeoutMs) {
      if (!runtimeAlive()) throw new Error("context-invalidated");
      if (!isEpochCurrent(expectedEpoch)) throw new Error("experimental-site-disabled");
      const current = SPEAKS.getLatestReply();
      const count = SPEAKS.getReplyBlockCount();
      const changed = Boolean(current) && (
        current !== before.text || count > before.count || location.href !== before.href
      );
      if (changed) sawReply = true;
      if (sawReply) {
        if (current !== last) {
          last = current;
          stable = 0;
        } else if (current) {
          stable++;
        }
        if (stable >= STABLE_TICKS && SPEAKS.isReplyDone()) return current;
      }
      await new Promise((resolve) => setTimeout(resolve, TICK_MS));
      if (!isEpochCurrent(expectedEpoch)) throw new Error("experimental-site-disabled");
    }
    const latest = SPEAKS.getLatestReply();
    if (latest && latest !== before.text) return latest;
    throw new Error("reply-timeout");
  }

  function knownToolNames() {
    return new Set((catalog || []).map((tool) => tool?.name).filter(Boolean));
  }

  async function runToolBatch(calls, expectedEpoch = experimentalEpoch) {
    if (!isEpochCurrent(expectedEpoch)) {
      return calls.map(() => ({ ok: false, error: "experimental-site-disabled" }));
    }
    if (calls.length > MAX_BATCH_CALLS) {
      return calls.map(() => ({ ok: false, error: "json-bridge-batch-too-large" }));
    }
    const known = knownToolNames();
    const results = new Array(calls.length);
    const executable = [];
    calls.forEach((call, index) => {
      if (!known.has(call.tool)) {
        results[index] = { ok: false, error: "unknown-tool", detail: `Unknown Herdr tool: ${call.tool}` };
        return;
      }
      executable.push({ index, call });
    });
    for (let offset = 0; offset < executable.length; offset += MAX_BATCH_CALLS) {
      if (!isEpochCurrent(expectedEpoch)) {
        for (let k = offset; k < executable.length; k++) {
          results[executable[k].index] = { ok: false, error: "experimental-site-disabled" };
        }
        return results;
      }
      const chunk = executable.slice(offset, offset + MAX_BATCH_CALLS);
      const response = await sendBg({
        type: "h2w_json_bridge_call_batch",
        site: ADAPTER.name,
        convKey: ADAPTER.getConversationKey(),
        calls: chunk.map(({ call }) => ({ tool: call.tool, args: call.args || {} })),
      });
      if (!isEpochCurrent(expectedEpoch)) {
        for (let k = offset; k < executable.length; k++) {
          results[executable[k].index] = { ok: false, error: "experimental-site-disabled" };
        }
        return results;
      }
      const responses = response?.ok && Array.isArray(response.responses) ? response.responses : null;
      chunk.forEach(({ index }, chunkIndex) => {
        results[index] = responses?.[chunkIndex]
          || { ok: false, error: response?.error || "background-unavailable", detail: response?.detail || "" };
      });
    }
    return results;
  }

  function zAiMessageRoot(el) {
    const messageRoot = el?.closest?.('[id^="message-"]:not([id$="-start"])');
    if (messageRoot) return messageRoot;
    const userRoot = el?.closest?.(".user-message");
    if (userRoot) return userRoot;
    let node = el;
    for (let i = 0; i < 10 && node; i++) {
      if (node.classList?.contains("user-message")) return node;
      if (node.id?.startsWith("message-") && !node.id.endsWith("-start")) return node;
      node = node.parentElement;
    }
    return el?.parentElement || el;
  }

  function foldRoot(root, label) {
    if (!root || root.dataset?.h2wJsonFolded || !root.parentElement) return;
    root.dataset.h2wJsonFolded = "1";
    const originalDisplay = root.style.display;
    const bar = document.createElement("div");
    bar.className = "h2w-json-fold";
    bar.style.cssText = "display:block;width:100%;box-sizing:border-box;font-size:12px;color:#9ca3af;cursor:pointer;padding:3px 0;text-align:left;";
    bar.__h2wFoldRoot = root;
    bar.__h2wOriginalDisplay = originalDisplay;
    const setExpanded = (expanded) => {
      root.style.display = expanded ? originalDisplay : "none";
      bar.textContent = `${expanded ? "▾" : "▸"} ${label}`;
      bar.dataset.h2wJsonExpanded = expanded ? "1" : "0";
    };
    bar.addEventListener("click", (event) => {
      event.stopPropagation();
      setExpanded(bar.dataset.h2wJsonExpanded !== "1");
    });
    root.parentElement.insertBefore(bar, root);
    setExpanded(false);
  }

  function cleanupFoldArtifacts() {
    for (const bar of document.querySelectorAll(".h2w-json-fold")) {
      const root = bar.__h2wFoldRoot;
      if (!root) continue;
      if (!root.isConnected) {
        bar.remove();
        continue;
      }
      if (bar.nextElementSibling !== root && root.parentElement) {
        root.parentElement.insertBefore(bar, root);
      }
    }
  }

  function foldInternalMessages() {
    if (!isBridgeEnabled()) return;
    try {
      cleanupFoldArtifacts();
      if (ADAPTER.name === "deepseek") {
        for (const msg of document.querySelectorAll(".ds-message")) {
          if (msg.dataset?.h2wJsonFolded) continue;
          const assistant = msg.querySelector(".ds-assistant-message-main-content");
          const text = String(msg.textContent || "");
          if (!assistant && (text.includes(CORE.MARKER) || /^\s*TOOL_RESULT:/m.test(text))) {
            foldRoot(msg, text.includes(CORE.MARKER) ? "Herdr JSON tools" : "Herdr tool result");
          } else if (assistant && CORE.extractToolCalls(String(assistant.textContent || "")).length) {
            foldRoot(msg, "Herdr tool call");
          }
        }
        return;
      }
      for (const el of document.querySelectorAll(".user-message, .chat-user")) {
        const text = String(el.textContent || "");
        if (text.includes(CORE.MARKER) || /^\s*TOOL_RESULT:/m.test(text)) {
          foldRoot(zAiMessageRoot(el), text.includes(CORE.MARKER) ? "Herdr JSON tools" : "Herdr tool result");
        }
      }
      for (const el of document.querySelectorAll(".markdown-prose, .chat-assistant")) {
        if (CORE.extractToolCalls(String(el.textContent || "")).length) foldRoot(zAiMessageRoot(el), "Herdr tool call");
      }
    } catch (_) {}
  }

  function scheduleFold() {
    if (!isBridgeEnabled() || foldScheduled) return;
    foldScheduled = true;
    queueMicrotask(() => {
      foldScheduled = false;
      if (!isBridgeEnabled()) return;
      foldInternalMessages();
    });
  }

  function bridgeConversationEntries() {
    if (ADAPTER.name === "deepseek") {
      return [...document.querySelectorAll(".ds-message")].map((root) => ({
        root,
        role: root.querySelector(".ds-assistant-message-main-content") ? "assistant" : "user",
        text: String(root.textContent || ""),
      }));
    }
    return [...document.querySelectorAll('[id^="message-"]:not([id$="-start"])')].map((root) => {
      const isUser = root.classList?.contains("user-message") || !!root.querySelector(".user-message");
      const isAssistant = !isUser && !!root.querySelector(".markdown-prose, .chat-assistant");
      return {
        root,
        role: isUser ? "user" : (isAssistant ? "assistant" : null),
        text: String(root.textContent || ""),
      };
    }).filter((entry) => entry.role);
  }

  function pendingBridgeReply() {
    const entries = bridgeConversationEntries();
    if (!CORE.hasPendingToolReply(entries)) return null;
    const last = entries[entries.length - 1];
    if (!last?.root || !SPEAKS.isReplyDone()) return null;
    return {
      text: last.text,
      fingerprint: `${location.href}\n${last.root.id || "assistant"}\n${last.text}`,
    };
  }

  async function continueToolLoop(initialReply, taskSeq, expectedEpoch = experimentalEpoch) {
    let reply = initialReply;
    let round = 0;
    let protocolRepairs = 0;
    while (taskSeq === currentTaskSeq) {
      if (!isEpochCurrent(expectedEpoch)) return reply;
      const replyState = CORE.toolReplyState(reply);
      const calls = CORE.extractToolCalls(reply);
      if (replyState === "none") return reply;
      round++;
      if (replyState !== "complete") {
        protocolRepairs++;
        if (protocolRepairs > 3) throw new Error("repeated-invalid-tool-json");
        console.log(`[h2w-json] repairing ${replyState} tool JSON`);
        const before = replySnapshot();
        const repairMessage = `TOOL_RESULT:\n${JSON.stringify([{
          index: 1,
          tool: "bridge_protocol",
          ok: false,
          error: `${replyState}-tool-json`,
          detail: "The previous assistant tool-call JSON was not executable. Re-emit the intended tool call(s) as complete valid JSON objects only, or answer the user normally if no tool is needed.",
        }])}`;
        await new Promise((resolve) => setTimeout(resolve, 650));
        if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return reply;
        const repairSent = await sendRaw(repairMessage, expectedEpoch);
        if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return reply;
        if (!repairSent) throw new Error("tool-json-repair-submit-failed");
        scheduleFold();
        reply = await waitForReply(before, REPLY_TIMEOUT_MS, expectedEpoch);
        if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return reply;
        scheduleFold();
        continue;
      }
      protocolRepairs = 0;
      console.log(`[h2w-json] round ${round}:`, calls.map((call) => call.tool).join(", "));
      const responses = await runToolBatch(calls, expectedEpoch);
      if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return reply;
      const resultMessage = CORE.formatToolResultBatch(calls, responses);
      const before = replySnapshot();
      await new Promise((resolve) => setTimeout(resolve, 650));
      if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return reply;
      const resultSent = await sendRaw(resultMessage, expectedEpoch);
      if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return reply;
      if (!resultSent) throw new Error("tool-result-submit-failed");
      scheduleFold();
      reply = await waitForReply(before, REPLY_TIMEOUT_MS, expectedEpoch);
      if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return reply;
      scheduleFold();
      if (round % ROUND_YIELD_INTERVAL === 0) {
        console.log(`[h2w-json] continuing after ${round} tool rounds; latest reply still contains tool JSON`);
        await new Promise((resolve) => setTimeout(resolve, 0));
      }
    }
    return reply;
  }

  async function resumePendingBridge(expectedEpoch = experimentalEpoch) {
    resumeScheduled = false;
    resumeTimer = null;
    if (running || !runtimeAlive() || !isEpochCurrent(expectedEpoch)) return false;
    const pending = pendingBridgeReply();
    if (!pending || pending.fingerprint === lastResumeFingerprint) return false;
    lastResumeFingerprint = pending.fingerprint;
    const tools = await ensureCatalog(false, expectedEpoch);
    if (!isEpochCurrent(expectedEpoch) || !tools?.length) return false;
    running = true;
    const taskSeq = ++currentTaskSeq;
    console.log("[h2w-json] resuming pending tool JSON after page/script recovery");
    try {
      await continueToolLoop(pending.text, taskSeq, expectedEpoch);
      return true;
    } catch (e) {
      console.error("[h2w-json] pending bridge recovery failed:", e);
      return false;
    } finally {
      if (taskSeq === currentTaskSeq) running = false;
      scheduleFold();
    }
  }

  function schedulePendingResume() {
    if (!isBridgeEnabled() || resumeScheduled || running) return;
    const pending = pendingBridgeReply();
    if (!pending || pending.fingerprint === lastResumeFingerprint) return;
    const scheduledEpoch = experimentalEpoch;
    resumeScheduled = true;
    resumeTimer = setTimeout(() => { void resumePendingBridge(scheduledEpoch); }, 250);
  }

  async function runAgentLoop(userText, taskSeq, firstSubmitted, expectedEpoch = experimentalEpoch) {
    let firstResolved = false;
    const resolveFirst = (value) => {
      if (firstResolved) return;
      firstResolved = true;
      firstSubmitted(value);
    };
    try {
      if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) {
        resolveFirst({ ok: false, bridged: false, error: "experimental-site-disabled" });
        return;
      }
      const tools = await ensureCatalog(false, expectedEpoch);
      if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) {
        resolveFirst({ ok: false, bridged: false, error: "experimental-site-disabled" });
        return;
      }
      if (!tools?.length) {
        const sent = await sendRaw(userText, expectedEpoch);
        resolveFirst({
          ok: sent && isEpochCurrent(expectedEpoch),
          bridged: false,
          error: !isEpochCurrent(expectedEpoch)
            ? "experimental-site-disabled"
            : (sent ? "catalog-unavailable" : "submit-failed"),
        });
        return;
      }

      const firstBefore = replySnapshot();
      const prompt = `${CORE.buildSystemPrompt(tools, ADAPTER.name)}\n\nUSER_TASK:\n${userText}`;
      const sent = await sendRaw(prompt, expectedEpoch);
      resolveFirst({
        ok: sent && isEpochCurrent(expectedEpoch),
        bridged: true,
        site: ADAPTER.name,
        ...(!isEpochCurrent(expectedEpoch) ? { error: "experimental-site-disabled" } : {}),
      });
      if (!isEpochCurrent(expectedEpoch)) return;
      if (!sent) throw new Error("submit-failed");
      scheduleFold();

      const reply = await waitForReply(firstBefore, REPLY_TIMEOUT_MS, expectedEpoch);
      if (taskSeq !== currentTaskSeq || !isEpochCurrent(expectedEpoch)) return;
      scheduleFold();
      await continueToolLoop(reply, taskSeq, expectedEpoch);
    } catch (e) {
      resolveFirst({ ok: false, bridged: true, error: String(e?.message || e) });
      console.error("[h2w-json] agent loop failed:", e);
    } finally {
      if (taskSeq === currentTaskSeq) running = false;
      scheduleFold();
    }
  }

  async function submitTask(userText) {
    if (!isBridgeEnabled()) return { ok: false, error: "experimental-site-disabled" };
    const text = String(userText || "").trim();
    if (!text) return { ok: false, error: "empty-task" };
    if (running) return { ok: false, blocked: "json-bridge-busy" };
    running = true;
    const taskSeq = ++currentTaskSeq;
    const expectedEpoch = experimentalEpoch;
    return new Promise((resolve) => {
      void runAgentLoop(text, taskSeq, resolve, expectedEpoch);
    });
  }

  function stopEvent(event) {
    try { event.preventDefault(); } catch (_) {}
    try { event.stopImmediatePropagation(); } catch (_) {}
    try { event.stopPropagation(); } catch (_) {}
  }

  function tryIntercept(event) {
    if (!isBridgeEnabled() || isSelfSending() || !runtimeAlive()) return false;
    const raw = inputText().trim();
    if (!raw) return false;
    stopEvent(event);
    if (running) {
      console.log("[h2w-json] task already running; submit ignored");
      return true;
    }
    void submitTask(raw);
    return true;
  }

  function hookInput() {
    if (!isBridgeEnabled()) return;
    const el = ADAPTER.getInputEl();
    if (!el || el.dataset.h2wJsonHooked) return;
    el.dataset.h2wJsonHooked = "1";
    el.addEventListener("keydown", (event) => {
      if (!isBridgeEnabled()) return;
      if (event.key !== "Enter" || event.shiftKey || event.isComposing || event.keyCode === 229) return;
      tryIntercept(event);
    }, true);
    el.addEventListener("keypress", (event) => {
      if (!isBridgeEnabled()) return;
      if (event.key !== "Enter" || event.shiftKey || event.isComposing || event.keyCode === 229) return;
      tryIntercept(event);
    }, true);
    const form = el.closest("form");
    if (form && !form.dataset.h2wJsonHooked) {
      form.dataset.h2wJsonHooked = "1";
      form.addEventListener("submit", (event) => {
        if (!isBridgeEnabled()) return false;
        return tryIntercept(event);
      }, true);
    }
    const sendButton = typeof ADAPTER.getSendButton === "function" ? ADAPTER.getSendButton() : null;
    if (sendButton && !sendButton.dataset.h2wJsonHooked) {
      sendButton.dataset.h2wJsonHooked = "1";
      sendButton.addEventListener("click", (event) => {
        if (!isBridgeEnabled()) return false;
        return tryIntercept(event);
      }, true);
    }
    console.log(`[h2w-json] hooked ${ADAPTER.name} composer`);
  }

  const bridgeApi = {
    enabled: false,
    site: ADAPTER.name,
    submitTask,
    sendRaw,
    refreshCatalog: () => (isBridgeEnabled() ? ensureCatalog(true) : Promise.resolve(null)),
    isRunning: () => running,
  };

  function startBridgeRuntime() {
    if (!isBridgeEnabled() || !runtimeAlive()) return;
    bridgeApi.enabled = true;
    window.__H2W_JSON_BRIDGE__ = bridgeApi;
    if (bridgeStarted) {
      hookInput();
      return;
    }
    bridgeStarted = true;
    observer = new MutationObserver(() => {
      if (!isBridgeEnabled()) return;
      hookInput();
      scheduleFold();
      schedulePendingResume();
    });
    try { observer.observe(document.body, { childList: true, subtree: true }); } catch (_) {}
    hookInput();
    hookTimer = setInterval(() => {
      if (!runtimeAlive()) {
        clearInterval(hookTimer);
        try { observer?.disconnect(); } catch (_) {}
        return;
      }
      if (!isBridgeEnabled()) return;
      hookInput();
      schedulePendingResume();
    }, 1500);
    void ensureCatalog();
    scheduleFold();
    schedulePendingResume();
  }

  bridgeInitialized = true;
  if (isBridgeEnabled()) {
    startBridgeRuntime();
  } else {
    window.__H2W_JSON_BRIDGE__ = null;
  }
})();
