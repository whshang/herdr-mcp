// injector/gemini.js — gemini.google.com browser-control adapter
// Provider-native selectors and ids stay inside this adapter and never become
// Herdr core mutation inputs or portable resource identity.
const GEMINI_ADAPTER_CAPABILITIES = Object.freeze({
  browserActuation: true,
  stopGeneration: true,
});
const GEMINI_ADAPTER_POLICY = Object.freeze({
  experimentalStorageFlag: "experimentalGeminiEnabled",
  accountScopedUrl: true,
  operationalHud: false,
  submitAckTimeoutMs: 4000,
  jsonBridge: false,
});

// Live recon (2026-12-13): Gemini chats use 16 lowercase hex IDs under /app/<id>
// or /u/<0..99>/app/<id>; Spark chats keep /u/<n>/spark/chat/<id>.
const GEMINI_APP_PATH_RE = /^(?:\/u\/(?:0|[1-9][0-9]?))?\/app\/([0-9a-f]{16})\/?$/;
const GEMINI_SPARK_PATH_RE = /^\/u\/([0-9]{1,3})\/spark\/chat\/([^/?#]+)\/?$/;
const GEMINI_COMPOSER_SELECTORS = Object.freeze([
  'rich-textarea div.ql-editor.textarea[contenteditable="true"]',
  'rich-textarea div.ql-editor[contenteditable="true"]',
  'div.ql-editor.textarea[contenteditable="true"]',
  'div.ql-editor[contenteditable="true"]',
  'rich-textarea [role="textbox"][contenteditable="true"]',
  '[contenteditable="true"][role="textbox"]',
]);
const GEMINI_STOP_TESTID_RE = /^(?:stop|stop-button|chat-input-stop|chat-stop|chat-stop-button|composer-stop|composer-stop-button|stop-generation|stop-generation-button|stop-response|stop-response-button|stop-streaming|stop-streaming-button)$/i;
const GEMINI_STOP_LABEL_RE = /^(?:stop|stop response|stop generating|stop streaming|stop output|stop reply|stop answer|interrupt|interrupt response|停止|停止回应|停止响应|停止回答|停止生成|停止输出|停止回复|停止流式|停止流式传输|停止回應|停止響應|停止產生|停止輸出|停止回覆|中断|中断回应|中断响应|中断回答|中断生成|中斷|中斷回應|中斷產生|中止|中止回应|中止生成|生成を停止|回答を停止|応答を停止|出力を停止)$/i;
const GEMINI_NON_GENERATION_STOP_LABEL_RE = /\b(?:dictate|mic|microphone|audio|listen|listening|read|speak|speaking|tts|voice|share|sharing|feedback)\b|语音|語音|麦克风|麥克風|朗读|朗讀|音频|音頻|音声|マイク|読み上げ|反馈|反饋|フィードバック/i;
const GEMINI_NON_SEND_LABEL_RE = /\b(?:stop|dictate|mic|microphone|voice|audio|tts|listen|listening|feedback|report|share|sharing)\b|停止|中断|中斷|中止|语音|語音|麦克风|麥克風|音声|マイク|音频|音頻|朗读|朗讀|反馈|反饋|フィードバック/i;
const GEMINI_EMAIL_RE = /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}$/;
const GEMINI_DISPLAY_EMAIL_RE = /^[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,24}$/;
const GEMINI_EMAIL_EXTRACT_RE = /[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/gi;
const GEMINI_USER_INDEX_RE = /^(?:0|[1-9][0-9]?)$/;
const GEMINI_NON_ANSWER_ANCESTORS = 'model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer, message-actions, [role="status"]';
const GEMINI_NON_ANSWER_STRIP_SELECTOR = '.cdk-visually-hidden, .screen-reader-model-response-label, .code-block-decoration, .header-formatted, model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer, message-actions, [role="status"]';
const GEMINI_NON_ANSWER_MARKERS = 'model-thoughts, thinking-overlay, spark-thinking-steps, remy-goal-status-footer, message-actions, .screen-reader-model-response-label, .response-container-header-processing-state, [role="status"]';

// Whitespace-canonical FNV-1a 32-bit digest so DOM settlement stays synchronous
// and resilient when turn wrapper IDs or DOM ordinals shift across reloads.
function geminiCanonicalTextDigest(text) {
  const canonical = String(text || "").replace(/[\u00a0\ufeff]/g, " ").split(/\s+/u).filter(Boolean).join(" ");
  let hash = 0x811c9dc5;
  for (const byte of new TextEncoder().encode(canonical)) {
    hash ^= byte;
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash.toString(16).padStart(8, "0");
}

class GeminiAdapter extends BaseAdapter {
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

  normalizeWhitespace(text) {
    return String(text || "").replace(/\s+/g, " ").trim();
  }

  getComposerScope() {
    const input = this.getInputEl();
    if (input) {
      return input.closest?.("input-area-v2, .input-area-container, fieldset, form")
        || input.parentElement?.parentElement
        || null;
    }
    return document.querySelector?.("input-area-v2, .input-area-container") || null;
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

  getInputEl() {
    for (const selector of GEMINI_COMPOSER_SELECTORS) {
      for (const element of document.querySelectorAll(selector)) {
        if (element && this.elementVisible(element)) return element;
      }
    }
    return null;
  }

  getWatchMainWorldSelector() {
    const input = this.getInputEl();
    if (!input) return null;
    if (input.id && typeof CSS?.escape === "function") {
      return `#${CSS.escape(input.id)}[contenteditable="true"]`;
    }
    return GEMINI_COMPOSER_SELECTORS.find((selector) => document.querySelector(selector) === input) || null;
  }

  isNonSendControl(element) {
    if (!element) return true;
    if (this.isExplicitStopElement(element)) return true;
    if (element.closest?.("speech-dictation-mic-button, model-response, message-actions, tts-control")) {
      return true;
    }
    if (this.hasClassToken(element, "stop")) return true;
    if (element.querySelector?.('mat-icon[fonticon="mic"], mat-icon[fonticon="stop"], mat-icon[fonticon="volume_up"], mat-icon[fonticon="volume_off"], .stop-icon')) {
      return true;
    }
    const meta = [
      element.getAttribute?.("aria-label"),
      element.getAttribute?.("title"),
      element.getAttribute?.("data-test-id"),
      element.getAttribute?.("data-testid"),
      element.innerText,
      element.textContent,
    ]
      .map((value) => this.normalizeWhitespace(value))
      .filter(Boolean)
      .join(" ");
    return Boolean(meta && GEMINI_NON_SEND_LABEL_RE.test(meta));
  }

  isSendButton(element) {
    if (!element || !this.elementVisible(element) || !this.isWithinComposerScope(element)) return false;
    if (this.isNonSendControl(element)) return false;
    if (this.hasClassToken(element, "send-button") || Boolean(element.closest?.(".send-button"))) return true;
    const testId = String(
      element.getAttribute?.("data-test-id") || element.getAttribute?.("data-testid") || "",
    ).trim();
    if (/^(?:send-button|chat-input-send|composer-send|chat-submit)$/i.test(testId)) return true;
    if (element.querySelector?.('mat-icon[fonticon="send"]')) return true;
    const labels = [
      element.getAttribute?.("aria-label"),
      element.getAttribute?.("title"),
      element.innerText,
      element.textContent,
    ];
    for (const raw of labels) {
      const normalized = this.normalizeWhitespace(raw);
      if (normalized && /\b(?:send|submit)\b|发送|傳送|發送|提交|送信/i.test(normalized)) return true;
    }
    return false;
  }

  getSendButtonCandidates() {
    const composerScope = this.getComposerScope();
    if (!composerScope || typeof composerScope.querySelectorAll !== "function") return [];
    const selectors = [
      "button.send-button",
      ".send-button button",
      'button[data-test-id="send-button"]',
      'button[data-testid="send-button"]',
      'button[aria-label="Send message"]',
      'button[aria-label*="Send" i]',
      'button[aria-label*="Submit" i]',
      'button[aria-label*="发送"]',
      'button[aria-label*="傳送"]',
      'button[aria-label*="發送"]',
      'button[aria-label*="提交"]',
      'button[aria-label*="送信"]',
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
    const meta = [
      element.getAttribute?.("aria-label"),
      element.getAttribute?.("title"),
      element.getAttribute?.("data-test-id"),
      element.getAttribute?.("data-testid"),
      element.innerText,
      element.textContent,
    ]
      .map((value) => this.normalizeWhitespace(value))
      .filter(Boolean)
      .join(" ");
    if (meta && GEMINI_NON_GENERATION_STOP_LABEL_RE.test(meta)) return false;
    if (element.querySelector?.('mat-icon[fonticon="mic"], mat-icon[fonticon="volume_up"], mat-icon[fonticon="volume_off"]')) {
      return false;
    }

    const testId = String(
      element.getAttribute?.("data-test-id") || element.getAttribute?.("data-testid") || "",
    ).trim();
    if (testId && GEMINI_STOP_TESTID_RE.test(testId)) return true;

    if (this.hasClassToken(element, "send-button") && this.hasClassToken(element, "stop")) {
      return true;
    }
    if (element.querySelector?.('mat-icon[fonticon="stop"], .stop-icon')) return true;

    const labels = [
      element.getAttribute?.("aria-label"),
      element.getAttribute?.("title"),
      element.innerText,
      element.textContent,
    ];
    for (const raw of labels) {
      const normalized = this.normalizeWhitespace(raw);
      if (normalized && GEMINI_STOP_LABEL_RE.test(normalized)) return true;
    }
    return false;
  }

  getStopButtonCandidates() {
    const composerScope = this.getComposerScope();
    if (!composerScope || typeof composerScope.querySelectorAll !== "function") return [];
    const selectors = [
      "button.send-button.stop",
      ".send-button button.stop",
      'button[data-test-id="stop-button"]',
      '[role="button"][data-test-id="stop-button"]',
      'button[data-test-id*="stop" i]',
      '[role="button"][data-test-id*="stop" i]',
      'button[data-testid="stop-button"]',
      '[role="button"][data-testid="stop-button"]',
      'button[data-testid*="stop" i]',
      '[role="button"][data-testid*="stop" i]',
      'button[aria-label*="Stop" i]',
      '[role="button"][aria-label*="Stop" i]',
      'button[aria-label*="Interrupt" i]',
      '[role="button"][aria-label*="Interrupt" i]',
      'button[aria-label*="停止"]',
      '[role="button"][aria-label*="停止"]',
      'button[aria-label*="中断"]',
      '[role="button"][aria-label*="中断"]',
      'button[aria-label*="中斷"]',
      '[role="button"][aria-label*="中斷"]',
      'button[aria-label*="中止"]',
      '[role="button"][aria-label*="中止"]',
      'button[title*="Stop" i]',
      'button[title*="停止"]',
      'button[title*="中断"]',
      'button[title*="中斷"]',
      'button[title*="中止"]',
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

  getTurnId(element) {
    const container = element?.closest?.(".conversation-container[id]")
      || element?.closest?.(".conversation-container")
      || null;
    if (!container) return null;
    const rawId = String(container.getAttribute?.("id") || container.id || "").trim();
    if (!rawId || rawId.length > 128 || /[:\s\u0000-\u001f\u007f]/.test(rawId)) return null;
    return rawId;
  }

  extractCleanNodeText(node, stripSelector) {
    if (!node) return "";
    if (stripSelector && typeof node.cloneNode === "function" && node.querySelector?.(stripSelector)) {
      const clone = node.cloneNode(true);
      if (typeof clone.querySelectorAll === "function") {
        for (const hidden of clone.querySelectorAll(stripSelector)) {
          hidden.remove?.();
        }
      }
      return this.normalizeWhitespace(clone.innerText || clone.textContent || "");
    }
    return this.normalizeWhitespace(node.innerText || node.textContent || "");
  }

  extractUserText(element) {
    if (!element) return "";
    const lines = typeof element.querySelectorAll === "function"
      ? [...element.querySelectorAll(".query-text .query-text-line, p.query-text-line")]
      : [];
    if (lines.length > 0) {
      return lines
        .map((line) => this.normalizeWhitespace(line.innerText || line.textContent || ""))
        .filter(Boolean)
        .join(" ");
    }
    const queryText = element.querySelector?.(".query-text") || null;
    if (queryText) {
      return this.extractCleanNodeText(queryText, ".cdk-visually-hidden, .screen-reader-user-query-label");
    }
    return this.extractCleanNodeText(element, ".cdk-visually-hidden, .screen-reader-user-query-label");
  }

  extractAssistantText(element) {
    if (!element || !this.elementVisible(element)) return "";
    const answerSelectors = [
      "message-content .markdown.markdown-main-panel",
      "model-response-content message-content",
      "message-content",
      ".model-response-text .markdown",
      ".model-response-text",
    ];
    let answerEl = null;
    for (const selector of answerSelectors) {
      for (const candidate of element.querySelectorAll?.(selector) || []) {
        if (!this.elementVisible(candidate)) continue;
        if (candidate.closest?.(GEMINI_NON_ANSWER_ANCESTORS)) continue;
        answerEl = candidate;
        break;
      }
      if (answerEl) break;
    }
    if (answerEl) {
      return this.extractCleanNodeText(answerEl, GEMINI_NON_ANSWER_STRIP_SELECTOR);
    }
    if (element.querySelector?.(GEMINI_NON_ANSWER_MARKERS)
        || element.querySelector?.("message-content, .model-response-text")) {
      return "";
    }
    return this.extractCleanNodeText(element, GEMINI_NON_ANSWER_STRIP_SELECTOR);
  }

  buildMessageRef(role, element, ordinal, text) {
    const sessionId = this.getSessionIdentity();
    if (!sessionId) return null;
    const turnId = this.getTurnId(element);
    const slot = turnId ? `turn:${turnId}` : (ordinal >= 0 ? String(ordinal) : null);
    if (!slot) return null;
    if (role === "user") {
      return `gemini-dom-v1:${sessionId}:user:${slot}:t${geminiCanonicalTextDigest(text)}`;
    }
    if (role === "assistant") {
      return `gemini-dom-v1:${sessionId}:assistant:${slot}`;
    }
    return null;
  }

  getMessageSnapshot(role) {
    if (role !== "user" && role !== "assistant") {
      return { messageId: null, text: "", count: 0 };
    }
    const nodes = this.messageNodes(role, { includeHidden: true });
    const element = [...nodes].reverse().find((candidate) => this.elementVisible(candidate)) || null;
    if (!element) return { messageId: null, text: "", count: 0 };
    const text = role === "user" ? this.extractUserText(element) : this.extractAssistantText(element);
    const ordinal = nodes.indexOf(element);
    const messageId = this.buildMessageRef(role, element, ordinal, text);
    return {
      messageId,
      text,
      count: nodes.length,
    };
  }

  getLastMessageText(role) {
    return this.getMessageSnapshot(role).text;
  }

  isResponseStreaming(responseEl) {
    if (!responseEl || !this.elementVisible(responseEl)) return false;
    if (responseEl.getAttribute?.("aria-busy") === "true"
        || responseEl.getAttribute?.("data-is-streaming") === "true") {
      return true;
    }
    const busySelectors = [
      '[aria-busy="true"]',
      '[data-is-streaming="true"]',
      ".response-container-header-processing-state",
      'mat-progress-spinner[role="progressbar"]',
      '[role="progressbar"]',
    ];
    for (const selector of busySelectors) {
      for (const node of responseEl.querySelectorAll?.(selector) || []) {
        if (this.elementVisible(node)) return true;
      }
    }
    const footer = responseEl.querySelector?.(".response-footer") || null;
    if (footer && !this.hasClassToken(footer, "complete")) {
      return true;
    }
    return false;
  }

  hasExplicitResponseCompletion(responseEl) {
    if (!responseEl || !this.elementVisible(responseEl)) return false;
    const footer = responseEl.querySelector?.(".response-footer") || null;
    return Boolean(footer && this.hasClassToken(footer, "complete"));
  }

  isGenerationInProgress() {
    if (this.getStopButtonCandidates().length > 0) return true;
    const responses = this.messageNodes("assistant");
    const latest = responses[responses.length - 1] || null;
    return this.isResponseStreaming(latest);
  }

  getResultSettlementSnapshot(acceptedUserMessageRef) {
    if (typeof acceptedUserMessageRef !== "string" || !acceptedUserMessageRef) return null;
    const sessionId = this.getSessionIdentity();
    if (!sessionId) return null;
    const syntheticPrefix = `gemini-dom-v1:${sessionId}:user:`;
    if (!acceptedUserMessageRef.startsWith(syntheticPrefix)) return null;

    const suffix = acceptedUserMessageRef.slice(syntheticPrefix.length);
    const turnMatch = suffix.match(/^turn:([^:\s]+)(?::t([0-9a-f]{8}))?$/);
    const ordinalMatch = !turnMatch ? suffix.match(/^(\d+)(?::t([0-9a-f]{8}))?$/) : null;
    if (!turnMatch && !ordinalMatch) return null;

    const users = this.messageNodes("user", { includeHidden: true });
    let acceptedUser = null;
    if (turnMatch) {
      const targetTurnId = turnMatch[1];
      const targetDigest = turnMatch[2] || null;
      const exactTurn = users.find((element) => this.getTurnId(element) === targetTurnId) || null;
      if (exactTurn) {
        if (targetDigest && geminiCanonicalTextDigest(this.extractUserText(exactTurn)) !== targetDigest) {
          return null;
        }
        acceptedUser = exactTurn;
      } else if (targetDigest) {
        const digestMatches = users.filter(
          (element) => geminiCanonicalTextDigest(this.extractUserText(element)) === targetDigest,
        );
        if (digestMatches.length !== 1) return null;
        acceptedUser = digestMatches[0];
      }
    } else {
      const userOrdinal = Number(ordinalMatch[1]);
      const targetDigest = ordinalMatch[2] || null;
      if (targetDigest) {
        const digestMatches = users.filter(
          (element) => geminiCanonicalTextDigest(this.extractUserText(element)) === targetDigest,
        );
        if (digestMatches.length !== 1) return null;
        acceptedUser = digestMatches[0];
      } else {
        acceptedUser = users[userOrdinal] || null;
      }
    }
    if (!acceptedUser) return null;

    const acceptedUserIndex = users.indexOf(acceptedUser);
    let hasLaterUser = acceptedUserIndex >= 0 && acceptedUserIndex < users.length - 1;
    const assistants = this.messageNodes("assistant", { includeHidden: true });

    let assistantElement = null;
    const container = acceptedUser.closest?.(".conversation-container") || null;
    if (container) {
      const candidate = container.querySelector?.("model-response") || null;
      if (!candidate || !this.elementVisible(candidate)) return null;
      assistantElement = candidate;
    } else {
      const transcript = [...document.querySelectorAll("user-query, model-response")];
      const acceptedIndex = transcript.indexOf(acceptedUser);
      if (acceptedIndex < 0) return null;
      for (let index = acceptedIndex + 1; index < transcript.length; index += 1) {
        const element = transcript[index];
        const isUserNode = users.includes(element)
          || String(element.tagName || "").toLowerCase() === "user-query";
        if (isUserNode) {
          hasLaterUser = true;
          break;
        }
        const isAssistantNode = assistants.includes(element)
          || String(element.tagName || "").toLowerCase() === "model-response";
        if (isAssistantNode && this.elementVisible(element) && this.extractAssistantText(element)) {
          assistantElement = element;
          break;
        }
      }
      if (!assistantElement) return null;
    }

    if (this.isResponseStreaming(assistantElement)) return null;
    if (!this.hasExplicitResponseCompletion(assistantElement)) return null;
    if (!hasLaterUser && this.isGenerationInProgress()) return null;

    const assistantText = this.extractAssistantText(assistantElement);
    if (!assistantText) return null;
    const assistantOrdinal = assistants.indexOf(assistantElement);
    const assistantMessageId = this.buildMessageRef("assistant", assistantElement, assistantOrdinal, assistantText);
    if (!assistantMessageId) return null;
    const actualUserRef = this.buildMessageRef(
      "user",
      acceptedUser,
      acceptedUserIndex,
      this.extractUserText(acceptedUser),
    );
    if (!actualUserRef) return null;

    return {
      ok: true,
      currentNodeRole: "assistant",
      finished: true,
      messageId: assistantMessageId,
      userMessageId: actualUserRef,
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

  readSignOutOptionsEmails() {
    const emails = new Set();
    for (const element of document.querySelectorAll("a[href][aria-label]")) {
      const rawHref = String(element.getAttribute?.("href") || "").trim();
      if (!rawHref) continue;
      let parsed = null;
      try {
        parsed = new URL(rawHref, location.href);
      } catch (_) {
        continue;
      }
      if (parsed.origin !== "https://accounts.google.com"
          || !parsed.pathname.startsWith("/SignOutOptions")) {
        continue;
      }
      const label = String(element.getAttribute?.("aria-label") || "");
      const matches = label.match(GEMINI_EMAIL_EXTRACT_RE) || [];
      for (const raw of matches) {
        const normalized = raw.trim().toLowerCase();
        if (normalized.length <= 320 && GEMINI_EMAIL_RE.test(normalized)) emails.add(normalized);
      }
    }
    return [...emails];
  }

  async getAccountObservation() {
    const wiz = await this.readWizGlobalData();
    const rawIndex = wiz?.QrtxK != null ? String(wiz.QrtxK).trim() : "";
    const userIndex = GEMINI_USER_INDEX_RE.test(rawIndex) ? rawIndex : null;

    const rawWizEmail = typeof wiz?.oPEP7c === "string" ? wiz.oPEP7c.trim().toLowerCase() : "";
    const wizEmail = rawWizEmail.length <= 320 && GEMINI_EMAIL_RE.test(rawWizEmail) ? rawWizEmail : null;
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
