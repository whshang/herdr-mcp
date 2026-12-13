// injector/gemini.js — gemini.google.com browser-control adapter
// Provider-native selectors and ids stay inside this adapter and never become
// Herdr core mutation inputs or portable resource identity.
const GEMINI_ADAPTER_CAPABILITIES = Object.freeze({
  browserActuation: true,
  stopGeneration: true,
});
const GEMINI_ADAPTER_POLICY = Object.freeze({
  experimentalStorageFlag: "experimentalGeminiEnabled",
  operationalHud: false,
  submitAckTimeoutMs: 4000,
  jsonBridge: false,
});

// Live UAT (2026-12-14): Gemini chats use 16 lowercase hex IDs under /app/<id>;
// multi-account /u/<n>/app/<id> routes remain excluded pending shared design.
// Spark chats keep /u/<n>/spark/chat/<id>.
const GEMINI_APP_PATH_RE = /^\/app\/([0-9a-f]{16})\/?$/;
const GEMINI_SPARK_PATH_RE = /^\/u\/([0-9]{1,3})\/spark\/chat\/([^/?#]+)\/?$/;
const GEMINI_COMPOSER_SELECTORS = Object.freeze([
  'rich-textarea div.ql-editor.textarea[contenteditable="true"]',
  'rich-textarea div.ql-editor[contenteditable="true"]',
  'div.ql-editor.textarea[contenteditable="true"]',
  'div.ql-editor[contenteditable="true"]',
  'rich-textarea [role="textbox"][contenteditable="true"]',
  '[contenteditable="true"][role="textbox"]',
]);
const GEMINI_COMPOSER_WRAPPER_SELECTOR = "input-area-v2, .input-area-container";
const GEMINI_SEND_LABEL_RE = /^(?:send message|send|submit|发送消息|发送|傳送訊息|傳送|發送訊息|發送|送信)$/i;
const GEMINI_STOP_LABEL_RE = /^(?:stop response|stop|stop generating|stop streaming|stop output|stop reply|stop answer|interrupt|interrupt response|停止回应|停止响应|停止回答|停止生成|停止输出|停止回复|停止|停止回應|停止響應|停止產生|停止輸出|停止回覆|中断|中斷|中止|回答を停止|応答を停止|生成を停止)$/i;
const GEMINI_STOPPED_STATUS_RE = /\byou stopped this response\b|已停止(?:生成|回应|响应|回答|回复)|已停止產生|応答を停止しました/i;
const GEMINI_EMAIL_RE = /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}$/;
const GEMINI_DISPLAY_EMAIL_RE = /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,24}$/;
const GEMINI_USER_INDEX_RE = /^(?:0|[1-9][0-9]?)$/;
const GEMINI_NON_ACCOUNT_ANCESTORS = "model-response, model-response-content, message-content, user-query, .conversation-container, chat-history, infinite-scroller";
const GEMINI_ACCOUNT_CHROME_SELECTOR = 'header, [role="banner"], #gb, top-bar-actions, [data-ogsr-up], [data-ogsr-fb]';
const GEMINI_ACCOUNT_GB_CLASS_RE = /(?:^|\s)gb_[A-Za-z0-9_-]+(?:\s|$)/;
const GEMINI_NON_ANSWER_ANCESTORS = 'model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer, message-actions, [role="status"]';
const GEMINI_NON_ANSWER_STRIP_SELECTOR = '.cdk-visually-hidden, .screen-reader-model-response-label, .code-block-decoration, .header-formatted, model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer, message-actions, [role="status"]';
const GEMINI_BLOCK_TAG_RE = /^(?:p|div|li|ul|ol|h[1-6]|tr|pre|blockquote|section|article|header|footer|message-content|model-response|user-query)$/;

function isStrictAsciiEmail(value) {
  if (typeof value !== "string" || value.length === 0 || value.length > 320) return false;
  if (!GEMINI_EMAIL_RE.test(value)) return false;
  const atIdx = value.indexOf("@");
  const local = value.slice(0, atIdx);
  const domain = value.slice(atIdx + 1);
  if (!local || local.length > 64 || !domain || domain.length > 255) return false;
  if (local.startsWith(".") || local.endsWith(".") || local.includes("..")) return false;
  const labels = domain.split(".");
  if (labels.length < 2) return false;
  for (const label of labels) {
    if (!label || label.length > 63 || label.startsWith("-") || label.endsWith("-")) return false;
  }
  return /^[a-z]{2,}$/.test(labels[labels.length - 1]);
}

// Whitespace-canonical FNV-1a 32-bit digest for verifying turn container text
// against accepted user message refs.
function geminiCanonicalTextDigest(text) {
  const canonical = String(text || "").replace(/[\u00a0\ufeff]/g, " ").split(/\s+/u).filter(Boolean).join(" ");
  let hash = 0x811c9dc5;
  for (const byte of new TextEncoder().encode(canonical)) {
    hash ^= byte;
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash.toString(16).padStart(8, "0");
}

function emitCleanTextChunk(state, rawText) {
  const text = String(rawText ?? "");
  if (!text) return;
  if (state.pendingBreak && state.chunks.length > 0) {
    const prev = state.chunks[state.chunks.length - 1];
    if (!prev.endsWith("\n") && !text.startsWith("\n")) {
      state.chunks.push("\n");
    }
  }
  state.pendingBreak = false;
  state.chunks.push(text);
}

class GeminiAdapter extends BaseAdapter {
  constructor() {
    super();
    this._submitBaseline = null;
  }

  get name() { return "gemini"; }
  get capabilities() { return GEMINI_ADAPTER_CAPABILITIES; }
  get policy() { return GEMINI_ADAPTER_POLICY; }
  get needsMainWorldInsert() { return true; }

  getConversationIdentity() {
    try {
      const url = new URL(location.href);
      if (url.origin !== "https://gemini.google.com") return null;
      const appMatch = url.pathname.match(GEMINI_APP_PATH_RE);
      if (appMatch) {
        const sessionId = appMatch[1];
        return {
          sessionId,
          convKey: `${url.origin}/app/${sessionId}`,
        };
      }
      const sparkMatch = url.pathname.match(GEMINI_SPARK_PATH_RE);
      if (!sparkMatch) return null;
      const sessionId = decodeURIComponent(sparkMatch[2]);
      if (!sessionId || sessionId.length > 512 || /[\u0000-\u001f\u007f]/.test(sessionId)) return null;
      return {
        sessionId,
        convKey: `${url.origin}/u/${sparkMatch[1]}/spark/chat/${encodeURIComponent(sessionId)}`,
      };
    } catch (_) {
      return null;
    }
  }

  getSessionIdentity() {
    return this.getConversationIdentity()?.sessionId || null;
  }

  getConversationKey() {
    return this.getConversationIdentity()?.convKey || null;
  }

  getNativeSessionIdentity() {
    return this.getSessionIdentity();
  }

  getCanonicalConversationUrl() {
    return this.getConversationKey();
  }

  hasClassToken(element, token) {
    if (!element || !token) return false;
    if (typeof element.classList?.contains === "function") {
      return element.classList.contains(token);
    }
    const raw = String(element.getAttribute?.("class") || element.className || "");
    return raw.split(/\s+/).includes(token);
  }

  normalizeLabel(text) {
    return String(text || "").replace(/\s+/g, " ").trim();
  }

  getComposerScope() {
    const input = this.getInputEl();
    if (!input) return null;
    return input.closest?.(GEMINI_COMPOSER_WRAPPER_SELECTOR) || null;
  }

  isWithinComposerScope(element) {
    if (!element) return false;
    const composerScope = this.getComposerScope();
    if (!composerScope) return false;
    if (typeof composerScope.contains === "function") {
      return composerScope.contains(element);
    }
    let cursor = element;
    while (cursor) {
      if (cursor === composerScope) return true;
      cursor = cursor.parentElement;
    }
    return false;
  }

  isElementHiddenByStyleOrAttr(el) {
    for (let cur = el; cur; cur = cur.parentElement) {
      if (cur.hidden === true) return true;
      if (typeof cur.hasAttribute === "function" && cur.hasAttribute("hidden")) return true;
      if (typeof cur.hasAttribute !== "function" && cur.getAttribute?.("hidden") != null) return true;
      if (String(cur.getAttribute?.("aria-hidden") || "").trim().toLowerCase() === "true") return true;
      let st = null;
      if (typeof getComputedStyle === "function") {
        try { st = getComputedStyle(cur); } catch (_) { st = null; }
      }
      if (st) {
        const vis = String(st.visibility || "").trim().toLowerCase();
        const disp = String(st.display || "").trim().toLowerCase();
        if (vis === "hidden" || vis === "collapse" || disp === "none") return true;
      } else {
        if (cur.style && typeof cur.style === "object") {
          const vis = String(cur.style.visibility || "").trim().toLowerCase();
          const disp = String(cur.style.display || "").trim().toLowerCase();
          if (vis === "hidden" || vis === "collapse" || disp === "none") return true;
        }
        const inlineStyle = String(cur.getAttribute?.("style") || "");
        if (inlineStyle) {
          if (/(?:^|;)\s*display\s*:\s*none\b/i.test(inlineStyle)
              || /(?:^|;)\s*visibility\s*:\s*(?:hidden|collapse)\b/i.test(inlineStyle)) {
            return true;
          }
        }
      }
    }
    return false;
  }

  elementVisible(el) {
    if (!super.elementVisible(el)) return false;
    return !this.isElementHiddenByStyleOrAttr(el);
  }

  getInputEl() {
    for (const selector of GEMINI_COMPOSER_SELECTORS) {
      for (const element of document.querySelectorAll(selector)) {
        if (element && this.elementVisible(element) && element.closest?.(GEMINI_COMPOSER_WRAPPER_SELECTOR)) {
          return element;
        }
      }
    }
    return null;
  }

  matchesUniquelyForMainWorld(selector, target) {
    if (!selector || !target) return false;
    const all = [...document.querySelectorAll(selector)];
    return all.length === 1 && all[0] === target;
  }

  getWatchMainWorldSelector() {
    const input = this.getInputEl();
    if (!input) return null;
    if (input.id && typeof CSS?.escape === "function") {
      const byId = `#${CSS.escape(input.id)}[contenteditable="true"]`;
      if (this.matchesUniquelyForMainWorld(byId, input)) return byId;
    }
    const scope = this.getComposerScope();
    const wrapper = scope?.tagName && String(scope.tagName).toLowerCase() === "input-area-v2"
      ? "input-area-v2"
      : (scope ? ".input-area-container" : null);
    if (!wrapper) return null;
    for (const candidate of GEMINI_COMPOSER_SELECTORS) {
      const scoped = `${wrapper} ${candidate}`;
      if (this.matchesUniquelyForMainWorld(scoped, input)) {
        return scoped;
      }
    }
    return null;
  }

  isSendButton(element) {
    if (!element || !this.elementVisible(element) || !this.isWithinComposerScope(element)) return false;
    if (element.disabled === true
        || element.getAttribute?.("aria-disabled") === "true"
        || element.getAttribute?.("data-disabled") === "true") {
      return false;
    }
    if (element.closest?.("speech-dictation-mic-button, model-response, message-actions, tts-control")) {
      return false;
    }
    if (this.hasClassToken(element, "stop")) return false;
    if (element.querySelector?.('mat-icon[fonticon="mic"], mat-icon[fonticon="stop"], mat-icon[fonticon="volume_up"], mat-icon[fonticon="volume_off"], .stop-icon')) {
      return false;
    }
    const ariaLabel = this.normalizeLabel(element.getAttribute?.("aria-label"));
    if (ariaLabel) return GEMINI_SEND_LABEL_RE.test(ariaLabel);
    const title = this.normalizeLabel(element.getAttribute?.("title"));
    if (title) return GEMINI_SEND_LABEL_RE.test(title);
    const text = this.normalizeLabel(element.innerText || element.textContent);
    if (text) return GEMINI_SEND_LABEL_RE.test(text);
    return this.hasClassToken(element, "send-button")
      && Boolean(element.querySelector?.('mat-icon[fonticon="arrow_upward"], mat-icon[fonticon="send"]'));
  }

  getSendButtonCandidates() {
    const composerScope = this.getComposerScope();
    if (!composerScope || typeof composerScope.querySelectorAll !== "function") return [];
    const selectors = [
      'button[aria-label="Send message"]',
      "button.send-button",
      'button, [role="button"]',
    ];
    const seen = new Set();
    const output = [];
    for (const selector of selectors) {
      for (const element of composerScope.querySelectorAll(selector)) {
        if (seen.has(element) || !this.isSendButton(element)) continue;
        seen.add(element);
        output.push(element);
      }
    }
    return output;
  }

  getSendButton() {
    return this.getSendButtonCandidates()[0] || null;
  }

  isExplicitStopElement(element) {
    if (!element || !this.elementVisible(element) || !this.isWithinComposerScope(element)) return false;
    if (element.closest?.("model-response, message-actions, tts-control, speech-dictation-mic-button")) {
      return false;
    }
    if (element.querySelector?.('mat-icon[fonticon="mic"], mat-icon[fonticon="volume_up"], mat-icon[fonticon="volume_off"], mat-icon[fonticon="arrow_upward"]')) {
      return false;
    }
    const ariaLabel = this.normalizeLabel(element.getAttribute?.("aria-label"));
    if (ariaLabel) return GEMINI_STOP_LABEL_RE.test(ariaLabel);
    const title = this.normalizeLabel(element.getAttribute?.("title"));
    if (title) return GEMINI_STOP_LABEL_RE.test(title);
    const text = this.normalizeLabel(element.innerText || element.textContent);
    if (text) return GEMINI_STOP_LABEL_RE.test(text);
    return this.hasClassToken(element, "send-button")
      && this.hasClassToken(element, "stop")
      && Boolean(element.querySelector?.('mat-icon[fonticon="stop"], .stop-icon'));
  }

  getStopButtonCandidates() {
    const composerScope = this.getComposerScope();
    if (!composerScope || typeof composerScope.querySelectorAll !== "function") return [];
    const selectors = [
      'button[aria-label="Stop response"]',
      "button.send-button.stop",
      'button, [role="button"]',
    ];
    const seen = new Set();
    const output = [];
    for (const selector of selectors) {
      for (const element of composerScope.querySelectorAll(selector)) {
        if (seen.has(element) || !this.isExplicitStopElement(element)) continue;
        seen.add(element);
        output.push(element);
      }
    }
    return output;
  }

  getContainerId(container) {
    if (!container) return null;
    const rawId = String(container.getAttribute?.("id") || container.id || "").trim();
    if (!rawId || rawId.length > 128 || /[:\s\u0000-\u001f\u007f]/.test(rawId)) return null;
    return rawId;
  }

  getTurnId(element) {
    const container = element?.closest?.(".conversation-container") || null;
    return this.getContainerId(container);
  }

  messageNodes(role, { includeHidden = false } = {}) {
    const selector = role === "user"
      ? "user-query"
      : role === "assistant"
        ? "model-response"
        : null;
    if (!selector) return [];
    const nodes = [...document.querySelectorAll(selector)];
    return includeHidden ? nodes : nodes.filter((element) => this.elementVisible(element));
  }

  collectCleanText(node, stripSelector, skipHidden, state) {
    if (!node) return;
    if (node.nodeType === 3) {
      emitCleanTextChunk(state, node.nodeValue ?? node.data ?? "");
      return;
    }
    if (node.nodeType != null && node.nodeType !== 1) return;
    if (skipHidden && !this.elementVisible(node)) return;
    if (stripSelector) {
      const matchedStrip = typeof node.matches === "function"
        ? node.matches(stripSelector)
        : node.closest?.(stripSelector) === node;
      if (matchedStrip) return;
    }
    const tag = String(node.tagName || "").toLowerCase();
    if (tag === "br") {
      state.pendingBreak = false;
      state.chunks.push("\n");
      return;
    }
    const isBlock = GEMINI_BLOCK_TAG_RE.test(tag);
    if (isBlock && state.chunks.length > 0) state.pendingBreak = true;
    if (node.childNodes && node.childNodes.length > 0) {
      for (const child of node.childNodes) {
        this.collectCleanText(child, stripSelector, skipHidden, state);
      }
    } else if (Array.isArray(node.children) && node.children.length > 0) {
      if (typeof node._ownText === "string" && node._ownText) {
        emitCleanTextChunk(state, node._ownText);
      }
      for (const child of node.children) {
        this.collectCleanText(child, stripSelector, skipHidden, state);
      }
    } else {
      emitCleanTextChunk(state, node.innerText ?? node.textContent ?? "");
    }
    if (isBlock && state.chunks.length > 0) state.pendingBreak = true;
  }

  extractCleanNodeText(node, stripSelector, { skipHidden = false } = {}) {
    if (!node) return "";
    const state = { chunks: [], pendingBreak: false };
    this.collectCleanText(node, stripSelector, skipHidden, state);
    return state.chunks.join("").replace(/\r\n?/g, "\n").trim();
  }

  extractUserText(element) {
    if (!element || !this.elementVisible(element)) return "";
    const queryText = element.querySelector?.(".query-text") || null;
    if (queryText) {
      if (!this.elementVisible(queryText)) return "";
      return this.extractCleanNodeText(queryText, ".cdk-visually-hidden, .screen-reader-user-query-label", { skipHidden: true });
    }
    return this.extractCleanNodeText(element, ".cdk-visually-hidden, .screen-reader-user-query-label", { skipHidden: true });
  }

  extractAssistantText(element) {
    if (!element || !this.elementVisible(element)) return "";
    const candidates = [];
    for (const candidate of element.querySelectorAll?.("message-content") || []) {
      if (!this.elementVisible(candidate)) continue;
      if (candidate.closest?.(GEMINI_NON_ANSWER_ANCESTORS)) continue;
      if (candidates.some((selected) => typeof selected.contains === "function" && selected.contains(candidate))) {
        continue;
      }
      candidates.push(candidate);
    }
    const parts = [];
    for (const candidate of candidates) {
      const text = this.extractCleanNodeText(candidate, GEMINI_NON_ANSWER_STRIP_SELECTOR, { skipHidden: true });
      if (text) parts.push(text);
    }
    return parts.join("\n").trim();
  }

  collectTurnEntries(role) {
    return this.messageNodes(role, { includeHidden: true }).map((element) => {
      const container = element.closest?.(".conversation-container") || null;
      return {
        element,
        container,
        turnId: this.getContainerId(container),
        visible: this.elementVisible(element),
      };
    });
  }

  captureSubmitBaseline({ creatingSession = false } = {}) {
    const userEntries = this.collectTurnEntries("user");
    const assistantEntries = this.collectTurnEntries("assistant");
    const visibleUsers = userEntries.filter((entry) => entry.visible);
    const visibleAssistants = assistantEntries.filter((entry) => entry.visible);
    const turnIds = new Set();
    const containers = new WeakSet();
    const userNodes = new WeakSet();
    for (const container of document.querySelectorAll(".conversation-container")) {
      containers.add(container);
      const containerId = this.getContainerId(container);
      if (containerId) turnIds.add(containerId);
    }
    for (const entry of userEntries) {
      if (entry.turnId) turnIds.add(entry.turnId);
      if (entry.container) containers.add(entry.container);
      userNodes.add(entry.element);
    }
    for (const entry of assistantEntries) {
      if (entry.turnId) turnIds.add(entry.turnId);
      if (entry.container) containers.add(entry.container);
    }
    const sessionId = this.getSessionIdentity();
    const lastUserTurnId = visibleUsers[visibleUsers.length - 1]?.turnId || null;
    this._submitBaseline = {
      sessionId,
      existingSession: Boolean(!creatingSession && sessionId),
      hasHydratedBaseline: visibleUsers.length > 0 && Boolean(lastUserTurnId),
      turnIds,
      containers,
      userNodes,
      userCount: visibleUsers.length,
      assistantCount: visibleAssistants.length,
      lastUserTurnId,
      lastAssistantTurnId: visibleAssistants[visibleAssistants.length - 1]?.turnId || null,
    };
    return this._submitBaseline;
  }

  hasSubmitAckSinceBaseline(baseline) {
    if (this.getStopButtonCandidates().length > 0) return true;
    for (const container of document.querySelectorAll(".conversation-container")) {
      if (baseline?.containers?.has(container)) continue;
      const cid = this.getContainerId(container);
      if (cid && baseline?.turnIds?.has(cid)) continue;
      const users = [...(container.querySelectorAll?.("user-query") || [])];
      if (users.some((u) => this.elementVisible(u))) return true;
    }
    return !this.inputHasContent();
  }

  async submitWake({
    creatingSession = false,
    findSendButton,
    isSendButton,
    wait,
    waitForComposerIdle,
  } = {}) {
    await waitForComposerIdle(2500);
    if (this.isGenerationInProgress()) {
      return { ok: false, attempted: false, error: "composer-busy" };
    }
    const postInsertMs = Math.min(1200, 350 + Math.floor((this.getInputEl()?.innerText?.length || 0) / 40) * 50);
    await wait(postInsertMs);
    let btn = null;
    for (let i = 0; i < 16; i += 1) {
      const candidate = typeof findSendButton === "function" ? findSendButton() : this.getSendButton();
      const valid = typeof isSendButton === "function" ? isSendButton(candidate) : this.isSendButton(candidate);
      if (valid) {
        btn = candidate;
        break;
      }
      await wait(150);
    }
    if (!btn) {
      return { ok: false, attempted: false, error: "submit-unavailable" };
    }
    const baseline = this.captureSubmitBaseline({ creatingSession });
    if (baseline.existingSession && !baseline.hasHydratedBaseline) {
      return { ok: false, attempted: false, error: "submit-baseline-unavailable" };
    }
    if (this.isGenerationInProgress() || !(typeof isSendButton === "function" ? isSendButton(btn) : this.isSendButton(btn))) {
      return { ok: false, attempted: false, error: "submit-unavailable" };
    }
    btn.click();
    const deadline = Date.now() + (this.policy?.submitAckTimeoutMs ?? 4000);
    while (Date.now() < deadline) {
      await wait(200);
      if (this.hasSubmitAckSinceBaseline(baseline)) {
        return { ok: true, attempted: true };
      }
    }
    if (this.hasSubmitAckSinceBaseline(baseline)) {
      return { ok: true, attempted: true };
    }
    return { ok: false, attempted: true, uncertain: true, error: "submit-unconfirmed" };
  }

  buildMessageRef(role, element, _ordinal, text) {
    const sessionId = this.getSessionIdentity();
    if (!sessionId) return null;
    const turnId = this.getTurnId(element);
    if (!turnId) return null;
    if (role === "user") {
      return `gemini-dom-v1:${sessionId}:user:turn:${turnId}:t${geminiCanonicalTextDigest(text)}`;
    }
    if (role === "assistant") {
      return `gemini-dom-v1:${sessionId}:assistant:turn:${turnId}`;
    }
    return null;
  }

  getMessageSnapshot(role) {
    if (role !== "user" && role !== "assistant") {
      return { messageId: null, text: "", count: 0 };
    }
    const entries = this.collectTurnEntries(role);
    const visibleEntries = entries.filter((entry) => entry.visible);
    const latest = visibleEntries[visibleEntries.length - 1] || null;
    if (!latest || !latest.turnId || !latest.container) {
      return { messageId: null, text: "", count: 0 };
    }
    if (entries.filter((entry) => entry.turnId === latest.turnId).length !== 1) {
      return { messageId: null, text: "", count: 0 };
    }
    if (role === "assistant") {
      const visibleUsers = this.collectTurnEntries("user").filter((entry) => entry.visible);
      const latestUser = visibleUsers[visibleUsers.length - 1] || null;
      if (!latestUser || latestUser.turnId !== latest.turnId || latestUser.container !== latest.container) {
        return { messageId: null, text: "", count: 0 };
      }
      const containerResponses = [...(latest.container.querySelectorAll?.("model-response") || [])];
      if (containerResponses.length !== 1 || containerResponses[0] !== latest.element) {
        return { messageId: null, text: "", count: 0 };
      }
    }
    const baseline = this._submitBaseline;
    if (baseline) {
      const sessionId = this.getSessionIdentity();
      if (!sessionId || (baseline.sessionId && sessionId !== baseline.sessionId)) {
        return { messageId: null, text: "", count: 0 };
      }
      if (baseline.existingSession && !baseline.hasHydratedBaseline) {
        return { messageId: null, text: "", count: 0 };
      }
      if (baseline.turnIds.has(latest.turnId) || baseline.containers.has(latest.container)) {
        return { messageId: null, text: "", count: 0 };
      }
      if (role === "user") {
        if (baseline.userNodes.has(latest.element) || visibleEntries.length <= baseline.userCount) {
          return { messageId: null, text: "", count: 0 };
        }
        if (baseline.userCount > 0) {
          if (!baseline.lastUserTurnId) return { messageId: null, text: "", count: 0 };
          const prevTailIdx = visibleEntries.findIndex((entry) => entry.turnId === baseline.lastUserTurnId);
          if (prevTailIdx < 0 || prevTailIdx >= visibleEntries.length - 1) {
            return { messageId: null, text: "", count: 0 };
          }
        }
      } else {
        if (visibleEntries.length <= baseline.assistantCount) {
          return { messageId: null, text: "", count: 0 };
        }
        if (baseline.assistantCount > 0) {
          if (!baseline.lastAssistantTurnId) return { messageId: null, text: "", count: 0 };
          const prevTailIdx = visibleEntries.findIndex((entry) => entry.turnId === baseline.lastAssistantTurnId);
          if (prevTailIdx < 0 || prevTailIdx >= visibleEntries.length - 1) {
            return { messageId: null, text: "", count: 0 };
          }
        }
      }
    }
    const text = role === "user"
      ? this.extractUserText(latest.element)
      : this.extractAssistantText(latest.element);
    const messageId = this.buildMessageRef(role, latest.element, -1, text);
    if (!messageId) return { messageId: null, text: "", count: 0 };
    return {
      messageId,
      text,
      count: visibleEntries.length,
    };
  }

  getLastMessageText(role) {
    if (role !== "user" && role !== "assistant") return "";
    const visibleNodes = this.messageNodes(role, { includeHidden: false });
    const latest = visibleNodes[visibleNodes.length - 1] || null;
    if (!latest) return "";
    return role === "user" ? this.extractUserText(latest) : this.extractAssistantText(latest);
  }

  getOwnResponseFooters(responseEl) {
    if (!responseEl) return [];
    return [...(responseEl.querySelectorAll?.(".response-footer") || [])]
      .filter((footer) => (
        this.elementVisible(footer)
        && footer.closest?.("model-response") === responseEl
        && !footer.closest?.(GEMINI_NON_ANSWER_ANCESTORS)
      ));
  }

  hasOwnMessageActions(responseEl) {
    if (!responseEl) return false;
    return [...(responseEl.querySelectorAll?.("message-actions") || [])]
      .some((node) => (
        this.elementVisible(node)
        && node.closest?.("model-response") === responseEl
        && !node.closest?.("model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer")
      ));
  }

  hasStoppedStatus(responseEl, container) {
    const scope = container || responseEl;
    if (!scope || typeof scope.querySelectorAll !== "function") return false;
    return [...scope.querySelectorAll('[role="status"]')].some((node) => {
      if (!this.elementVisible(node)) return false;
      if (node.closest?.("model-thoughts, thinking-overlay, spark-thinking-steps")) return false;
      const closestResp = node.closest?.("model-response");
      if (closestResp && responseEl && closestResp !== responseEl) return false;
      const txt = this.normalizeLabel(node.innerText || node.textContent);
      return Boolean(txt && GEMINI_STOPPED_STATUS_RE.test(txt));
    });
  }

  isResponseStreaming(responseEl) {
    if (!responseEl || !this.elementVisible(responseEl)) return false;
    const footers = this.getOwnResponseFooters(responseEl);
    return footers.some((footer) => !this.hasClassToken(footer, "complete") || this.hasClassToken(footer, "animated"));
  }

  hasExplicitResponseCompletion(responseEl) {
    if (!responseEl || !this.elementVisible(responseEl)) return false;
    const footers = this.getOwnResponseFooters(responseEl);
    if (footers.length === 0) return false;
    return footers.every((footer) => this.hasClassToken(footer, "complete") && !this.hasClassToken(footer, "animated"));
  }

  isGenerationInProgress() {
    if (this.getStopButtonCandidates().length > 0) return true;
    const containers = [...document.querySelectorAll(".conversation-container")]
      .filter((container) => this.elementVisible(container));
    const latestContainer = containers[containers.length - 1] || null;
    if (!latestContainer) return false;
    const responses = [...(latestContainer.querySelectorAll?.("model-response") || [])]
      .filter((el) => this.elementVisible(el));
    return responses.some((resp) => this.isResponseStreaming(resp));
  }

  getResultSettlementSnapshot(acceptedUserMessageRef) {
    if (typeof acceptedUserMessageRef !== "string" || !acceptedUserMessageRef) return null;
    const sessionId = this.getSessionIdentity();
    if (!sessionId) return null;
    const syntheticPrefix = `gemini-dom-v1:${sessionId}:user:`;
    if (!acceptedUserMessageRef.startsWith(syntheticPrefix)) return null;

    const suffix = acceptedUserMessageRef.slice(syntheticPrefix.length);
    const turnMatch = suffix.match(/^turn:([^:\s]+):t([0-9a-f]{8})$/);
    if (!turnMatch) return null;

    const targetTurnId = turnMatch[1];
    const targetDigest = turnMatch[2];
    const allContainers = [...document.querySelectorAll(".conversation-container")];
    const matchingContainers = allContainers.filter((c) => this.getContainerId(c) === targetTurnId);
    if (matchingContainers.length !== 1) return null;

    const container = matchingContainers[0];
    const containerUsers = [...(container.querySelectorAll?.("user-query") || [])];
    const visibleContainerUsers = containerUsers.filter((u) => this.elementVisible(u));
    if (containerUsers.length !== 1 || visibleContainerUsers.length !== 1) return null;

    const acceptedUser = visibleContainerUsers[0];
    if (geminiCanonicalTextDigest(this.extractUserText(acceptedUser)) !== targetDigest) {
      return null;
    }

    const containerIdx = allContainers.indexOf(container);
    const hasLaterUser = containerIdx >= 0 && allContainers.slice(containerIdx + 1).some((later) => (
      [...(later.querySelectorAll?.("user-query") || [])].some((u) => this.elementVisible(u))
    ));

    const containerResponses = [...(container.querySelectorAll?.("model-response") || [])];
    const visibleResponses = containerResponses.filter((r) => this.elementVisible(r));
    if (visibleResponses.length !== 1) return null;

    const assistantElement = visibleResponses[0];
    if (this.isResponseStreaming(assistantElement)) return null;
    if (!this.hasExplicitResponseCompletion(assistantElement)) return null;
    if (!hasLaterUser && this.isGenerationInProgress()) return null;

    const assistantText = this.extractAssistantText(assistantElement);
    const hasActions = this.hasOwnMessageActions(assistantElement);
    const isStopped = this.hasStoppedStatus(assistantElement, container);

    if (!hasActions) {
      if (isStopped) {
        return {
          ok: false,
          currentNodeRole: "assistant",
          finished: false,
          stopped: true,
          partial: true,
          status: "stopped",
          messageId: this.buildMessageRef("assistant", assistantElement, -1, assistantText),
          userMessageId: acceptedUserMessageRef,
          text: assistantText,
        };
      }
      return null;
    }
    if (isStopped) return null;
    if (!assistantText) return null;
    const assistantMessageId = this.buildMessageRef("assistant", assistantElement, -1, assistantText);
    if (!assistantMessageId) return null;

    return {
      ok: true,
      currentNodeRole: "assistant",
      finished: true,
      status: "complete",
      messageId: assistantMessageId,
      userMessageId: acceptedUserMessageRef,
      text: assistantText,
    };
  }

  async readWizGlobalData() {
    if (typeof chrome === "undefined" || typeof chrome.runtime?.sendMessage !== "function") {
      return null;
    }
    return await new Promise((resolve) => {
      let settled = false;
      const done = (value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(value);
      };
      const timer = setTimeout(() => done(null), 1500);
      try {
        chrome.runtime.sendMessage({ type: "h2w_read_gemini_wiz_data" }, (response) => {
          void chrome.runtime?.lastError;
          done(response?.ok && response.data && typeof response.data === "object" ? response.data : null);
        });
      } catch (_) {
        done(null);
      }
    });
  }

  isGoogleAccountChromeLink(element) {
    if (!element) return false;
    if (element.closest?.(GEMINI_NON_ACCOUNT_ANCESTORS)) return false;
    if (element.closest?.(GEMINI_ACCOUNT_CHROME_SELECTOR)) return true;
    for (let cur = element; cur; cur = cur.parentElement) {
      const cls = String(cur.getAttribute?.("class") || cur.className || "");
      if (cls && GEMINI_ACCOUNT_GB_CLASS_RE.test(cls)) return true;
    }
    return false;
  }

  extractSingleCleanEmailFromLabel(label) {
    const trimmed = String(label || "").trim();
    if (!trimmed) return null;
    if (isStrictAsciiEmail(trimmed.toLowerCase())) return trimmed.toLowerCase();
    const tokens = trimmed.split(/[\s()（）<>[\],;"\u3000]+/).filter(Boolean);
    const atTokens = tokens.filter((token) => token.includes("@"));
    if (atTokens.length !== 1) return null;
    const candidate = atTokens[0].toLowerCase();
    return isStrictAsciiEmail(candidate) ? candidate : null;
  }

  readSignOutOptionsEmails() {
    const emails = new Set();
    for (const element of document.querySelectorAll("a[href][aria-label]")) {
      if (!this.isGoogleAccountChromeLink(element)) continue;
      const rawHref = String(element.getAttribute?.("href") || "").trim();
      if (!rawHref) continue;
      let parsed = null;
      try {
        parsed = new URL(rawHref, location.href);
      } catch (_) {
        continue;
      }
      if (parsed.origin !== "https://accounts.google.com"
          || parsed.pathname !== "/SignOutOptions") {
        continue;
      }
      const extracted = this.extractSingleCleanEmailFromLabel(element.getAttribute?.("aria-label") || "");
      if (extracted) emails.add(extracted);
    }
    return [...emails];
  }

  async getAccountObservation() {
    const wiz = await this.readWizGlobalData();
    const rawIndex = wiz?.QrtxK != null ? String(wiz.QrtxK).trim() : "";
    const userIndex = GEMINI_USER_INDEX_RE.test(rawIndex) ? rawIndex : null;

    const rawWizEmail = typeof wiz?.oPEP7c === "string" ? wiz.oPEP7c.trim().toLowerCase() : "";
    const wizEmail = isStrictAsciiEmail(rawWizEmail) ? rawWizEmail : null;
    const domEmails = this.readSignOutOptionsEmails();
    if (domEmails.length > 1) {
      return { nativeIdentity: null, email: null, userIndex, reason: "email_conflict" };
    }
    const domEmail = domEmails.length === 1 ? domEmails[0] : null;
    if (wizEmail && domEmail && wizEmail !== domEmail) {
      return { nativeIdentity: null, email: null, userIndex, reason: "email_conflict" };
    }
    const email = wizEmail || domEmail || null;

    if (!email || !globalThis.crypto?.subtle) {
      return { nativeIdentity: null, email: null, userIndex };
    }
    const digest = await globalThis.crypto.subtle.digest(
      "SHA-256",
      new TextEncoder().encode(email),
    );
    const hex = [...new Uint8Array(digest)]
      .map((value) => value.toString(16).padStart(2, "0"))
      .join("");
    return {
      nativeIdentity: `google-account-sha256:${hex}`,
      email: GEMINI_DISPLAY_EMAIL_RE.test(email) ? email : null,
      userIndex,
    };
  }

  async getAccountNativeIdentity() {
    return (await this.getAccountObservation()).nativeIdentity;
  }
}

registerH2WAdapter(new GeminiAdapter());
