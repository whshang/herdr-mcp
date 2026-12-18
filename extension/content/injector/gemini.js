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
  boundedSingleShotSubmit: true,
  boundedSubmitPrimitive: "click",
  exactTurnReference: true,
  exactComposerMatch: true,
  requireHydratedConversationForRegistration: true,
});

// Live UAT (2026-12-14): Gemini chats use 16 lowercase hex IDs under /app/<id>
// or /u/<0..=99>/app/<id>; Spark routes keep /u/<n>/spark/chat/<id>.
const GEMINI_APP_PATH_RE = /^(?:\/u\/(0|[1-9][0-9]?))?\/app\/([0-9a-f]{16})\/?$/;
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
const GEMINI_ASCII_EMAIL_RE = /^[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$/;
const GEMINI_DISPLAY_EMAIL_RE = /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,24}$/;
const GEMINI_USER_INDEX_RE = /^(?:0|[1-9][0-9]?)$/;
const GEMINI_NON_ACCOUNT_ANCESTORS = "model-response, model-response-content, message-content, user-query, .conversation-container, chat-history, infinite-scroller";
const GEMINI_ACCOUNT_CHROME_SELECTOR = 'header, [role="banner"], #gb, top-bar-actions, [data-ogsr-up], [data-ogsr-fb]';
const GEMINI_ACCOUNT_GB_CLASS_RE = /(?:^|\s)gb_[A-Za-z0-9_-]+(?:\s|$)/;
const GEMINI_NON_ANSWER_ANCESTORS = 'model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer, message-actions, [role="status"]';
const GEMINI_NON_ANSWER_STRIP_SELECTOR = '.cdk-visually-hidden, .screen-reader-model-response-label, .code-block-decoration, .header-formatted, model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer, message-actions, [role="status"]';
const GEMINI_BLOCK_TAG_RE = /^(?:p|div|li|ul|ol|h[1-6]|tr|table|pre|blockquote|section|article|header|footer|message-content|model-response|user-query)$/;
const GEMINI_TABLE_CELL_RE = /^(?:td|th)$/;

function normalizeStrictAsciiEmail(rawValue) {
  if (typeof rawValue !== "string") return null;
  const trimmed = rawValue.trim();
  if (!trimmed || trimmed.length > 320) return null;
  // Validate strict ASCII characters BEFORE lowercasing so Unicode homoglyphs
  // like U+212A (Kelvin K) cannot normalize into ASCII "k".
  if (!GEMINI_ASCII_EMAIL_RE.test(trimmed)) return null;
  const lower = trimmed.toLowerCase();
  const atIdx = lower.indexOf("@");
  const local = lower.slice(0, atIdx);
  const domain = lower.slice(atIdx + 1);
  if (!local || local.length > 64 || !domain || domain.length > 255) return null;
  if (local.startsWith(".") || local.endsWith(".") || local.includes("..")) return null;
  const labels = domain.split(".");
  if (labels.length < 2) return null;
  for (const label of labels) {
    if (!label || label.length > 63 || label.startsWith("-") || label.endsWith("-")) return null;
  }
  return /^[a-z]{2,}$/.test(labels[labels.length - 1]) ? lower : null;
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
  } else if (state.pendingCellTab && state.chunks.length > 0) {
    const prev = state.chunks[state.chunks.length - 1];
    if (!prev.endsWith("\n") && !prev.endsWith("\t") && !text.startsWith("\n") && !text.startsWith("\t")) {
      state.chunks.push("\t");
    }
  }
  state.pendingBreak = false;
  state.pendingCellTab = false;
  state.chunks.push(text);
}

function readGeminiComputedOrInlineStyle(el) {
  let computed = null;
  try {
    if (typeof getComputedStyle === "function" && el) computed = getComputedStyle(el);
  } catch (_) {}
  const inlineStyle = String(el?.getAttribute?.("style") || "");
  const compVis = String(computed?.visibility || "").trim().toLowerCase();
  const compDisp = String(computed?.display || "").trim().toLowerCase();
  const compOpac = computed?.opacity != null ? String(computed.opacity).trim() : "";
  const styleVis = String(el?.style?.visibility || "").trim().toLowerCase();
  const styleDisp = String(el?.style?.display || "").trim().toLowerCase();
  const styleOpac = el?.style?.opacity != null ? String(el.style.opacity).trim() : "";
  const inlineVis = inlineStyle.match(/(?:^|;)\s*visibility\s*:\s*([a-z-]+)/i)?.[1]?.toLowerCase() || "";
  const inlineDisp = inlineStyle.match(/(?:^|;)\s*display\s*:\s*([a-z-]+)/i)?.[1]?.toLowerCase() || "";
  const inlineOpac = inlineStyle.match(/(?:^|;)\s*opacity\s*:\s*([0-9.+-]+)/i)?.[1] || "";
  return {
    visibility: compVis || styleVis || inlineVis,
    display: compDisp || styleDisp || inlineDisp,
    opacity: compOpac !== "" ? compOpac : (styleOpac !== "" ? styleOpac : inlineOpac),
  };
}

function isGeminiSignOutLinkVisible(el) {
  if (!el || el.isConnected === false) return false;
  for (let cur = el; cur; cur = cur.parentElement) {
    if (cur.hidden === true) return false;
    if (typeof cur.hasAttribute === "function" && cur.hasAttribute("hidden")) return false;
    if (typeof cur.hasAttribute !== "function" && cur.getAttribute?.("hidden") != null) return false;
    if (String(cur.getAttribute?.("aria-hidden") || "").trim().toLowerCase() === "true") return false;
    const { visibility, display, opacity } = readGeminiComputedOrInlineStyle(cur);
    if (visibility === "hidden" || visibility === "collapse" || display === "none") return false;
    if (opacity !== "" && Number(opacity) === 0) return false;
  }
  if (el.offsetParent !== null) return true;
  try {
    const r = typeof el.getBoundingClientRect === "function" ? el.getBoundingClientRect() : null;
    return Boolean(r && r.width > 0 && r.height > 0);
  } catch (_) {
    return false;
  }
}

class GeminiAdapter extends BaseAdapter {
  constructor() {
    super();
    this._submitBaseline = null;
    this._stoppedUserRefs = new Set();
    this._stoppedTurnKeys = new Set();
    this._stoppedContainers = new WeakSet();
    this._turnsWithLaterContainer = new Set();
    this._settledCompleteMaxLen = new Map();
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
        const userSlot = appMatch[1] ?? null;
        const sessionId = appMatch[2];
        return {
          kind: "app",
          userSlot,
          sessionId,
          convKey: `${url.origin}/app/${sessionId}`,
        };
      }
      const sparkMatch = url.pathname.match(GEMINI_SPARK_PATH_RE);
      if (!sparkMatch) return null;
      const sessionId = decodeURIComponent(sparkMatch[2]);
      if (!sessionId || sessionId.length > 512 || /[\u0000-\u001f\u007f]/.test(sessionId)) return null;
      return {
        kind: "spark",
        userSlot: sparkMatch[1],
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

  readDisplayStyle(el) {
    return readGeminiComputedOrInlineStyle(el);
  }

  isElementHiddenByStyleOrAttr(el) {
    for (let cur = el; cur; cur = cur.parentElement) {
      if (cur.hidden === true) return true;
      if (typeof cur.hasAttribute === "function" && cur.hasAttribute("hidden")) return true;
      if (typeof cur.hasAttribute !== "function" && cur.getAttribute?.("hidden") != null) return true;
      const { visibility, display, opacity } = this.readDisplayStyle(cur);
      if (visibility === "hidden" || visibility === "collapse" || display === "none") return true;
      if (opacity !== "" && Number(opacity) === 0) return true;
    }
    return false;
  }

  isNodeVisibleForText(el) {
    if (!el || el.isConnected === false) return false;
    if (this.isElementHiddenByStyleOrAttr(el)) return false;
    const { display } = this.readDisplayStyle(el);
    if (display === "contents") return true;
    if (this.elementVisible(el)) return true;
    const children = el.children ? [...el.children] : [];
    return children.length > 0 && children.some((child) => this.isNodeVisibleForText(child));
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

  allConversationContainers() {
    return [...document.querySelectorAll(".conversation-container")];
  }

  containerIdCounts(containers = this.allConversationContainers()) {
    const counts = new Map();
    for (const container of containers) {
      const id = this.getContainerId(container);
      if (id) counts.set(id, (counts.get(id) || 0) + 1);
    }
    return counts;
  }

  collectCleanText(node, stripSelector, skipHidden, state) {
    if (!node) return;
    if (node.nodeType === 3) {
      emitCleanTextChunk(state, node.nodeValue ?? node.data ?? "");
      return;
    }
    if (node.nodeType != null && node.nodeType !== 1) return;
    if (skipHidden && !this.isNodeVisibleForText(node)) return;
    if (stripSelector) {
      const matchedStrip = typeof node.matches === "function"
        ? node.matches(stripSelector)
        : node.closest?.(stripSelector) === node;
      if (matchedStrip) return;
    }
    const tag = String(node.tagName || "").toLowerCase();
    if (tag === "br") {
      state.pendingBreak = false;
      state.pendingCellTab = false;
      state.chunks.push("\n");
      return;
    }
    const isCell = GEMINI_TABLE_CELL_RE.test(tag);
    const isBlock = GEMINI_BLOCK_TAG_RE.test(tag);
    if (isBlock && state.chunks.length > 0) {
      state.pendingBreak = true;
      state.pendingCellTab = false;
    }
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
    if (isCell && state.chunks.length > 0) {
      state.pendingCellTab = true;
    }
    if (isBlock && state.chunks.length > 0) {
      state.pendingBreak = true;
      state.pendingCellTab = false;
    }
  }

  extractCleanNodeText(node, stripSelector, { skipHidden = false } = {}) {
    if (!node) return "";
    const state = { chunks: [], pendingBreak: false, pendingCellTab: false };
    this.collectCleanText(node, stripSelector, skipHidden, state);
    return state.chunks.join("").replace(/\r\n?/g, "\n").trim();
  }

  extractUserText(element) {
    if (!element || !this.elementVisible(element)) return "";
    const allQueryTexts = [...(element.querySelectorAll?.(".query-text") || [])];
    if (allQueryTexts.length > 0) {
      const selected = [];
      for (const qn of allQueryTexts) {
        if (!this.isNodeVisibleForText(qn)) continue;
        if (selected.some((parent) => typeof parent.contains === "function" && parent.contains(qn))) {
          continue;
        }
        selected.push(qn);
      }
      if (!selected.length) return "";
      const parts = [];
      for (const qn of selected) {
        const text = this.extractCleanNodeText(qn, ".cdk-visually-hidden, .screen-reader-user-query-label", { skipHidden: true });
        if (text) parts.push(text);
      }
      return parts.join("\n").trim();
    }
    return this.extractCleanNodeText(element, ".cdk-visually-hidden, .screen-reader-user-query-label", { skipHidden: true });
  }

  extractAssistantText(element) {
    if (!element || !this.elementVisible(element)) return "";
    const candidates = [];
    for (const candidate of element.querySelectorAll?.("message-content") || []) {
      if (!this.isNodeVisibleForText(candidate)) continue;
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

  ownVisibleResponseFooters(modelResponse) {
    if (!modelResponse || !this.elementVisible(modelResponse)) return [];
    const footers = [];
    for (const footer of modelResponse.querySelectorAll?.(".response-footer, response-footer") || []) {
      if (!this.elementVisible(footer)) continue;
      const nonAnswer = footer.closest?.(GEMINI_NON_ANSWER_ANCESTORS);
      if (nonAnswer && modelResponse.contains?.(nonAnswer)) continue;
      footers.push(footer);
    }
    return footers;
  }

  hasVisibleStoppedStatus(root) {
    if (!root) return false;
    for (const status of root.querySelectorAll?.('[role="status"]') || []) {
      if (!this.elementVisible(status)) continue;
      const text = this.extractCleanNodeText(status, "", { skipHidden: true });
      if (GEMINI_STOPPED_STATUS_RE.test(text)) return true;
    }
    return false;
  }

  hasVisibleMessageActions(root) {
    if (!root) return false;
    for (const actions of root.querySelectorAll?.("message-actions") || []) {
      if (this.elementVisible(actions)) return true;
    }
    return false;
  }

  isSubmitBaselineReady() {
    const identity = this.getConversationIdentity();
    if (!identity) return true;
    return this.allConversationContainers().some((container) => (
      this.elementVisible(container) && Boolean(this.getContainerId(container))
    ));
  }

  // Require at least one visible hydrated conversation container with a turn ID
  // before registering a Gemini conversation route so unauthorized/deleted chat
  // error pages cannot register a bogus session during their pre-redirect window.
  isConversationReadyForRegistration() {
    const identity = this.getConversationIdentity();
    if (!identity) return false;
    return this.allConversationContainers().some((container) => (
      this.elementVisible(container) && Boolean(this.getContainerId(container))
    ));
  }

  clearSubmitBaseline() {
    this._submitBaseline = null;
  }

  matchesSubmitBaseline(dispatchId, generation, sessionRef) {
    const baseline = this._submitBaseline;
    const identity = baseline?.submitIdentity;
    return Boolean(identity && /^bd_[0-9a-f]{64}$/.test(dispatchId)
      && identity.dispatchId === dispatchId && identity.generation === generation
      && identity.sessionRef === sessionRef && baseline.sessionId === this.getSessionIdentity()
      && baseline.path === location.pathname);
  }

  captureSubmitBaseline(submitIdentity = null) {
    const sessionId = this.getSessionIdentity() || null;
    const containers = this.allConversationContainers();
    const containerSet = new WeakSet();
    const knownIds = new Set();
    for (const container of containers) {
      containerSet.add(container);
      const id = this.getContainerId(container);
      if (id) knownIds.add(id);
    }
    const userNodes = new WeakSet();
    for (const u of document.querySelectorAll("user-query")) {
      userNodes.add(u);
    }
    const assistantNodes = new WeakSet();
    for (const a of document.querySelectorAll("model-response")) {
      assistantNodes.add(a);
    }
    this._submitBaseline = {
      sessionId,
      submitIdentity,
      path: location.pathname,
      lastContainer: containers[containers.length - 1] || null,
      // A remount can only be checked against a complete, unambiguous history.
      orderedIds: sessionId && knownIds.size === containers.length
        ? [...knownIds] : null,
      pending: null,
      containerSet,
      knownIds,
      userNodes,
      assistantNodes,
    };
    return this._submitBaseline;
  }

  getLatestValidUserContainer() {
    const sessionId = this.getSessionIdentity();
    if (!sessionId) return null;
    const allContainers = this.allConversationContainers();
    const idCounts = this.containerIdCounts(allContainers);

    if (this._submitBaseline && this._submitBaseline.sessionId && this._submitBaseline.sessionId !== sessionId) {
      this._submitBaseline = null;
    }

    const baseline = this._submitBaseline && (this._submitBaseline.sessionId === null || this._submitBaseline.sessionId === sessionId)
      ? this._submitBaseline
      : null;

    if (baseline) {
      const anchorIdx = baseline.lastContainer ? allContainers.indexOf(baseline.lastContainer) : -1;
      const remounted = baseline.lastContainer !== null && anchorIdx < 0;
      const unavailable = { container: null, turnId: null, userEl: null, text: "", count: remounted ? 0 : baseline.knownIds.size };
      const sameHistory = () => baseline.orderedIds
        && allContainers.length === baseline.orderedIds.length + 1
        && baseline.orderedIds.every((id, i) => this.getContainerId(allContainers[i]) === id);
      if (remounted) {
        // An ID match alone cannot replace a lost anchor. Only follow the very
        // same pending turn already seen after the original anchor at submit.
        if (!baseline.pending || !sameHistory()
            || baseline.path !== location.pathname
            || !this.elementVisible(allContainers[allContainers.length - 2])) return unavailable;
      } else if (allContainers.length !== anchorIdx + 2) {
        return unavailable;
      }
      const container = allContainers[allContainers.length - 1];
      if (!this.elementVisible(container) || baseline.containerSet.has(container)) return unavailable;
      const turnId = this.getContainerId(container);
      if (turnId && (baseline.knownIds.has(turnId) || idCounts.get(turnId) !== 1)) return unavailable;
      const visibleUsers = [...(container.querySelectorAll?.("user-query") || [])]
        .filter((u) => this.elementVisible(u));
      const userEl = visibleUsers[0];
      if (visibleUsers.length !== 1 || baseline.userNodes.has(userEl)) return unavailable;
      const text = this.extractUserText(userEl);
      if (!text) return unavailable;
      if (!turnId) {
        // Never acknowledge a placeholder. Pin only a single new, generating
        // turn, without retaining the prompt or keeping detached nodes alive.
        if (!baseline.pending && !container.id && sameHistory() && baseline.path === location.pathname
            && this.getStopButtonCandidates().length === 1) {
          baseline.pending = {
            nodes: new WeakSet([container, userEl]),
            digest: geminiCanonicalTextDigest(text),
            turnId: null,
          };
        }
        return unavailable;
      }
      const pending = baseline.pending;
      if (pending?.nodes.has(container) && pending.nodes.has(userEl)
          && pending.digest === geminiCanonicalTextDigest(text)) {
        pending.turnId ??= turnId;
        if (remounted && pending.turnId !== turnId) return unavailable;
      } else if (remounted) return unavailable;
      return {
        container,
        turnId,
        userEl,
        text,
        count: allContainers.length,
        fromSubmitBaseline: true,
      };
    }

    const latestContainer = allContainers[allContainers.length - 1] || null;
    if (!latestContainer || !this.elementVisible(latestContainer)) {
      return { container: null, turnId: null, userEl: null, text: "", count: 0 };
    }
    const turnId = this.getContainerId(latestContainer);
    if (!turnId || idCounts.get(turnId) !== 1) {
      return { container: null, turnId: null, userEl: null, text: "", count: 0 };
    }
    const visibleUsers = [...(latestContainer.querySelectorAll?.("user-query") || [])]
      .filter((u) => this.elementVisible(u));
    if (visibleUsers.length !== 1) {
      return { container: null, turnId: null, userEl: null, text: "", count: 0 };
    }
    const text = this.extractUserText(visibleUsers[0]);
    if (!text) {
      return { container: null, turnId: null, userEl: null, text: "", count: 0 };
    }
    return {
      container: latestContainer,
      turnId,
      userEl: visibleUsers[0],
      text,
      count: allContainers.length,
      fromSubmitBaseline: false,
    };
  }

  getMessageSnapshot(role) {
    if (role !== "user" && role !== "assistant") {
      return { messageId: null, text: "", count: 0 };
    }
    const sessionId = this.getSessionIdentity();
    if (!sessionId) return { messageId: null, text: "", count: 0 };
    const valid = this.getLatestValidUserContainer();
    if (!valid || !valid.container || !valid.turnId) {
      return { messageId: null, exactMessageId: false, text: "", count: valid?.count || 0 };
    }
    if (role === "user") {
      const digest = geminiCanonicalTextDigest(valid.text);
      return {
        messageId: `gemini-dom-v1:${sessionId}:user:turn:${valid.turnId}:t${digest}`,
        exactMessageId: valid.fromSubmitBaseline === true,
        text: valid.text,
        count: valid.count,
      };
    }
    const responses = [...(valid.container.querySelectorAll?.("model-response") || [])]
      .filter((mr) => this.elementVisible(mr));
    if (responses.length !== 1) {
      return { messageId: null, text: "", count: 0 };
    }
    const assistantText = this.extractAssistantText(responses[0]);
    if (!assistantText) {
      return { messageId: null, text: "", count: 0 };
    }
    return {
      messageId: `gemini-dom-v1:${sessionId}:assistant:turn:${valid.turnId}`,
      text: assistantText,
      count: valid.count,
    };
  }

  getLastMessageText(role) {
    return this.getMessageSnapshot(role).text;
  }

  isGenerationInProgress() {
    if (this.getStopButtonCandidates().length > 0) return true;
    const containers = this.allConversationContainers().filter((c) => this.elementVisible(c));
    const latest = containers[containers.length - 1] || null;
    if (!latest) return false;
    const responses = [...(latest.querySelectorAll?.("model-response") || [])]
      .filter((mr) => this.elementVisible(mr));
    const latestMr = responses[responses.length - 1] || null;
    if (!latestMr) return false;
    const footers = this.ownVisibleResponseFooters(latestMr);
    if (!footers.length) return false;
    if (footers.some((f) => this.hasClassToken(f, "animated"))) return true;
    return !this.hasClassToken(footers[footers.length - 1], "complete");
  }

  observeGenerationStopState() {
    if (this.getStopButtonCandidates().length > 0) return "in_progress";
    const containers = this.allConversationContainers().filter((c) => this.elementVisible(c));
    const latest = containers[containers.length - 1] || null;
    if (!latest) return "in_progress";
    const responses = [...(latest.querySelectorAll?.("model-response") || [])]
      .filter((mr) => this.elementVisible(mr));
    if (responses.length > 1) return "in_progress";
    const latestMr = responses[0] || null;
    const footers = latestMr ? this.ownVisibleResponseFooters(latestMr) : [];
    const hasAnimated = footers.some((f) => this.hasClassToken(f, "animated"));
    if (hasAnimated) return "in_progress";
    const hasStoppedStatus = this.hasVisibleStoppedStatus(latest);
    const hasActions = this.hasVisibleMessageActions(latestMr || latest);
    if (hasStoppedStatus && !hasActions) return "stopped";
    const hasComplete = footers.length > 0 && footers.every((f) => this.hasClassToken(f, "complete"));
    if (hasComplete && hasActions && !hasStoppedStatus) return "completed";
    return "in_progress";
  }

  noteStoppedTurn(userRef = null) {
    if (typeof userRef === "string" && userRef) {
      this._stoppedUserRefs.add(userRef);
      const match = userRef.match(/^gemini-dom-v1:([^:]+):user:turn:([^:]+):t([0-9a-f]{8})$/);
      if (match) {
        this._stoppedTurnKeys.add(`${match[1]}:${match[2]}`);
      }
    }
    const containers = this.allConversationContainers().filter((c) => this.elementVisible(c));
    const latest = containers[containers.length - 1] || null;
    if (latest) {
      this._stoppedContainers.add(latest);
      const sessionId = this.getSessionIdentity();
      const turnId = this.getContainerId(latest);
      if (sessionId && turnId) this._stoppedTurnKeys.add(`${sessionId}:${turnId}`);
    }
    this.clearSubmitBaseline();
  }

  getResultSettlementSnapshot(acceptedUserMessageRef) {
    if (typeof acceptedUserMessageRef !== "string" || !acceptedUserMessageRef) return null;
    if (this._stoppedUserRefs.has(acceptedUserMessageRef)) return null;
    const sessionId = this.getSessionIdentity();
    if (!sessionId) return null;
    const match = acceptedUserMessageRef.match(
      /^gemini-dom-v1:([^:]+):user:turn:([^:]+):t([0-9a-f]{8})$/,
    );
    if (!match || match[1] !== sessionId) return null;
    const turnId = match[2];
    const expectedDigest = match[3];
    const turnKey = `${sessionId}:${turnId}`;
    if (this._stoppedTurnKeys.has(turnKey) || this._turnsWithLaterContainer.has(turnKey)) {
      return null;
    }

    const allContainers = this.allConversationContainers();
    const idMatches = allContainers.filter((c) => this.getContainerId(c) === turnId);
    if (idMatches.length !== 1) return null;
    const container = idMatches[0];
    if (!this.elementVisible(container) || this._stoppedContainers.has(container)) return null;

    // If any later container exists after this turn (even with empty id=""),
    // Gemini may re-render/truncate earlier turns during the new turn. Permanently
    // refuse settling this turn after a later turn has appeared.
    if (allContainers[allContainers.length - 1] !== container) {
      this._turnsWithLaterContainer.add(turnKey);
      return null;
    }

    // Also confirm no visible user-query exists outside and after this container.
    const allUsers = [...document.querySelectorAll("user-query")].filter((u) => this.elementVisible(u));
    const visibleUsersInContainer = [...(container.querySelectorAll?.("user-query") || [])]
      .filter((u) => this.elementVisible(u));
    if (visibleUsersInContainer.length !== 1) return null;
    if (allUsers.length > 0 && allUsers[allUsers.length - 1] !== visibleUsersInContainer[0]) {
      this._turnsWithLaterContainer.add(turnKey);
      return null;
    }

    const userText = this.extractUserText(visibleUsersInContainer[0]);
    if (!userText || geminiCanonicalTextDigest(userText) !== expectedDigest) return null;

    if (this.hasVisibleStoppedStatus(container)) return null;
    const visibleResponses = [...(container.querySelectorAll?.("model-response") || [])]
      .filter((mr) => this.elementVisible(mr));
    if (visibleResponses.length !== 1) return null;
    const assistantElement = visibleResponses[0];
    if (this.hasVisibleStoppedStatus(assistantElement)) return null;

    const footers = this.ownVisibleResponseFooters(assistantElement);
    if (!footers.length) return null;
    if (footers.some((f) => this.hasClassToken(f, "animated"))) return null;
    if (!footers.every((f) => this.hasClassToken(f, "complete"))) return null;
    if (!this.hasVisibleMessageActions(assistantElement)) return null;

    const assistantText = this.extractAssistantText(assistantElement);
    if (!assistantText) return null;

    const prevMax = this._settledCompleteMaxLen.get(turnKey) || 0;
    if (assistantText.length < prevMax) return null;
    this._settledCompleteMaxLen.set(turnKey, assistantText.length);

    return {
      ok: true,
      currentNodeRole: "assistant",
      finished: true,
      status: "complete",
      messageId: `gemini-dom-v1:${sessionId}:assistant:turn:${turnId}`,
      userMessageId: acceptedUserMessageRef,
      text: assistantText,
    };
  }

  async readWizGlobalData(timeoutMs = 1500) {
    if (typeof chrome === "undefined" || typeof chrome.runtime?.sendMessage !== "function") {
      return null;
    }
    const boundedMs = Number.isFinite(timeoutMs) && timeoutMs > 0 ? timeoutMs : 1500;
    return await new Promise((resolve) => {
      let settled = false;
      const done = (value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(value);
      };
      const timer = setTimeout(() => done(null), boundedMs);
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
    if (!isGeminiSignOutLinkVisible(element)) return false;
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
    const direct = normalizeStrictAsciiEmail(trimmed);
    if (direct) return direct;
    const tokens = trimmed.split(/[\s()（）<>[\],;"\u3000]+/).filter(Boolean);
    const atTokens = tokens.filter((token) => token.includes("@"));
    if (atTokens.length !== 1) return null;
    return normalizeStrictAsciiEmail(atTokens[0]);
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

  async getAccountObservation(timeoutMs = 1500) {
    const wiz = await this.readWizGlobalData(timeoutMs);
    const rawIndex = wiz?.QrtxK != null ? String(wiz.QrtxK).trim() : "";
    const userIndex = GEMINI_USER_INDEX_RE.test(rawIndex) ? rawIndex : null;
    const convIdentity = this.getConversationIdentity();
    if (convIdentity?.userSlot != null && userIndex !== null && convIdentity.userSlot !== userIndex) {
      return { nativeIdentity: null, email: null, userIndex, reason: "slot_mismatch" };
    }

    const wizEmail = normalizeStrictAsciiEmail(wiz?.oPEP7c);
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

  async getAccountNativeIdentity(timeoutMs = 1500) {
    return (await this.getAccountObservation(timeoutMs)).nativeIdentity;
  }
}

registerH2WAdapter(new GeminiAdapter());
