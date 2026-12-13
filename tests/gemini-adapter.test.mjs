import test from "node:test";
import assert from "node:assert/strict";
import { createHash, webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";
import vm from "node:vm";

import { formatPlatformAccountDisplay } from "../extension/account-display.js";

const source = readFileSync(new URL("../extension/content/injector/gemini.js", import.meta.url), "utf8");
const baseSource = readFileSync(new URL("../extension/content/base.js", import.meta.url), "utf8");
const backgroundSource = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
const wakeSource = readFileSync(new URL("../extension/content/wake.js", import.meta.url), "utf8");

function geminiDigest(text) {
  const canonical = String(text).replace(/[\u00a0\ufeff]/g, " ").split(/\s+/u).filter(Boolean).join(" ");
  let hash = 0x811c9dc5;
  for (const byte of new TextEncoder().encode(canonical)) {
    hash ^= byte;
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash.toString(16).padStart(8, "0");
}

function splitOutsideBrackets(input, delimiterRe) {
  const text = String(input || "");
  const out = [];
  let current = "";
  let bracketDepth = 0;
  let quote = null;
  for (let i = 0; i < text.length; i += 1) {
    const ch = text[i];
    if (quote) {
      current += ch;
      if (ch === "\\" && i + 1 < text.length) {
        current += text[i + 1];
        i += 1;
      } else if (ch === quote) {
        quote = null;
      }
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      current += ch;
      continue;
    }
    if (ch === "[") {
      bracketDepth += 1;
      current += ch;
      continue;
    }
    if (ch === "]" && bracketDepth > 0) {
      bracketDepth -= 1;
      current += ch;
      continue;
    }
    if (bracketDepth === 0 && delimiterRe.test(ch)) {
      if (current.trim()) out.push(current.trim());
      current = "";
      continue;
    }
    current += ch;
  }
  if (current.trim()) out.push(current.trim());
  return out;
}

function matchCompound(el, compound) {
  if (!el || !compound) return false;
  let rest = compound.trim();
  const tagMatch = rest.match(/^[a-zA-Z0-9_-]+/);
  if (tagMatch) {
    if (String(el.tagName || "").toLowerCase() !== tagMatch[0].toLowerCase()) return false;
    rest = rest.slice(tagMatch[0].length);
  }
  while (rest.length > 0) {
    if (rest[0] === ".") {
      const clsMatch = rest.slice(1).match(/^[a-zA-Z0-9_-]+/);
      if (!clsMatch || !el.classList.contains(clsMatch[0])) return false;
      rest = rest.slice(1 + clsMatch[0].length);
      continue;
    }
    if (rest[0] === "#") {
      const idMatch = rest.slice(1).match(/^[a-zA-Z0-9_-]+/);
      if (!idMatch || String(el.getAttribute("id") || el.id || "") !== idMatch[0]) return false;
      rest = rest.slice(1 + idMatch[0].length);
      continue;
    }
    if (rest[0] === "[") {
      const closeIdx = rest.indexOf("]");
      if (closeIdx < 0) return false;
      const expr = rest.slice(1, closeIdx);
      rest = rest.slice(closeIdx + 1);
      const attrMatch = expr.match(/^([a-zA-Z0-9_-]+)(?:(\*=|\^=|=)"([^"]*)"(\s+i)?)?$/);
      if (!attrMatch) return false;
      const [, attrName, op, expected = "", ciFlag] = attrMatch;
      const actual = el.getAttribute(attrName);
      if (actual == null) return false;
      if (op) {
        const a = ciFlag ? String(actual).toLowerCase() : String(actual);
        const b = ciFlag ? expected.toLowerCase() : expected;
        if (op === "=" && a !== b) return false;
        if (op === "*=" && !a.includes(b)) return false;
        if (op === "^=" && !a.startsWith(b)) return false;
      }
      continue;
    }
    return false;
  }
  return true;
}

function matchSingleSelector(el, selector) {
  const parts = splitOutsideBrackets(selector, /^\s$/);
  if (!parts.length) return false;
  if (!matchCompound(el, parts[parts.length - 1])) return false;
  let cursor = el.parentElement;
  for (let i = parts.length - 2; i >= 0; i -= 1) {
    while (cursor && !matchCompound(cursor, parts[i])) {
      cursor = cursor.parentElement;
    }
    if (!cursor) return false;
    cursor = cursor.parentElement;
  }
  return true;
}

function matchSelectorList(el, selectorList) {
  return splitOutsideBrackets(selectorList, /^,$/).some((selector) => matchSingleSelector(el, selector));
}

function element({
  tagName = "",
  id = "",
  className = "",
  text = "",
  attrs = {},
  visible = true,
  offsetParent,
  style = {},
  computedStyle = null,
  disabled = false,
  parentElement = null,
  children = [],
  childNodes = null,
  onClick = null,
  onEvent = null,
} = {}) {
  const mergedAttrs = { ...attrs };
  if (id && mergedAttrs.id == null) mergedAttrs.id = id;
  if (className && mergedAttrs.class == null) mergedAttrs.class = className;

  const node = {
    nodeType: 1,
    tagName: tagName.toLowerCase(),
    id: mergedAttrs.id || "",
    className: mergedAttrs.class || "",
    visible,
    disabled: Boolean(disabled),
    isConnected: true,
    offsetParent: offsetParent !== undefined ? offsetParent : (visible ? {} : null),
    style: { ...style },
    _computedStyle: computedStyle,
    parentElement,
    children: [],
    _ownText: text,
    _clicks: 0,
    _events: [],
    get hidden() {
      return Object.prototype.hasOwnProperty.call(mergedAttrs, "hidden") && mergedAttrs.hidden != null;
    },
    get classList() {
      const tokens = new Set(String(node.className || "").split(/\s+/).filter(Boolean));
      return { contains: (token) => tokens.has(token) };
    },
    get innerText() {
      if (Array.isArray(node.childNodes) && node.childNodes.length > 0) {
        return node.childNodes
          .map((c) => (c.nodeType === 3 ? (c.nodeValue ?? c.data ?? "") : (c.innerText || "")))
          .join("");
      }
      if (node.children.length === 0) return node._ownText;
      return [node._ownText, ...node.children.map((c) => c.innerText)].filter(Boolean).join(" ");
    },
    set innerText(value) {
      node._ownText = String(value ?? "");
    },
    get textContent() {
      return node.innerText;
    },
    set textContent(value) {
      node._ownText = String(value ?? "");
    },
    getBoundingClientRect() {
      return node.visible ? { width: 100, height: 20 } : { width: 0, height: 0 };
    },
    hasAttribute(name) {
      if (name === "id") return Object.prototype.hasOwnProperty.call(mergedAttrs, "id") && mergedAttrs.id != null;
      if (name === "class") return Boolean(node.className);
      return Object.prototype.hasOwnProperty.call(mergedAttrs, name) && mergedAttrs[name] != null;
    },
    getAttribute(name) {
      if (name === "id") return node.id || null;
      if (name === "class") return node.className || null;
      return mergedAttrs[name] ?? null;
    },
    setAttribute(name, value) {
      const str = String(value);
      mergedAttrs[name] = str;
      if (name === "id") node.id = str;
      if (name === "class") node.className = str;
    },
    focus() {},
    click() {
      node._clicks += 1;
      if (typeof onClick === "function") onClick(node);
    },
    dispatchEvent(ev) {
      node._events.push(ev);
      if (typeof onEvent === "function") onEvent(ev, node);
      return true;
    },
    matches(selectorList) {
      return matchSelectorList(node, selectorList);
    },
    closest(selectorList) {
      let cur = node;
      while (cur) {
        if (matchSelectorList(cur, selectorList)) return cur;
        cur = cur.parentElement;
      }
      return null;
    },
    querySelectorAll(selectorList) {
      const out = [];
      const visit = (cur) => {
        for (const child of cur.children) {
          if (matchSelectorList(child, selectorList)) out.push(child);
          visit(child);
        }
      };
      visit(node);
      return out;
    },
    querySelector(selectorList) {
      return node.querySelectorAll(selectorList)[0] || null;
    },
    contains(target) {
      let cur = target;
      while (cur) {
        if (cur === node) return true;
        cur = cur.parentElement;
      }
      return false;
    },
    appendChild(child) {
      child.parentElement = node;
      node.children.push(child);
      return child;
    },
    remove() {
      if (node.parentElement) {
        node.parentElement.children = node.parentElement.children.filter((c) => c !== node);
        node.parentElement = null;
      }
    },
  };

  if (Array.isArray(childNodes)) {
    node.childNodes = childNodes;
    for (const child of childNodes) {
      if (!child) continue;
      child.parentNode = node;
      if (child.nodeType === 1) {
        child.parentElement = node;
        node.children.push(child);
      }
    }
  } else {
    for (const child of children) {
      child.parentElement = node;
      node.children.push(child);
    }
  }
  return node;
}

function parseInlineStyle(raw) {
  const out = {};
  for (const part of String(raw || "").split(";")) {
    const idx = part.indexOf(":");
    if (idx < 0) continue;
    const key = part.slice(0, idx).trim().toLowerCase();
    const val = part.slice(idx + 1).trim();
    if (key) out[key] = val;
  }
  return out;
}

function defaultGetComputedStyle(el) {
  const inline = parseInlineStyle(el?.getAttribute?.("style") || "");
  const objStyle = el?.style || {};
  const custom = el?._computedStyle || {};
  return {
    visibility: custom.visibility ?? objStyle.visibility ?? inline.visibility ?? "visible",
    display: custom.display ?? objStyle.display ?? inline.display ?? "block",
    opacity: custom.opacity ?? objStyle.opacity ?? inline.opacity ?? "1",
  };
}

function harness(url = "https://gemini.google.com/app/0123456789abcdef", options = {}) {
  let roots = [];
  const collectFromRoots = (selectorList) => {
    const out = [];
    const seen = new Set();
    for (const root of roots) {
      if (matchSelectorList(root, selectorList) && !seen.has(root)) {
        seen.add(root);
        out.push(root);
      }
      for (const found of root.querySelectorAll(selectorList)) {
        if (!seen.has(found)) {
          seen.add(found);
          out.push(found);
        }
      }
    }
    return out;
  };
  const document = {
    hidden: false,
    querySelector(selector) {
      return collectFromRoots(selector)[0] || null;
    },
    querySelectorAll(selector) {
      return collectFromRoots(selector);
    },
  };
  let location = new URL(url);
  const window = {};
  const onSendMessage = options.onSendMessage || (options.wizGlobalData !== undefined
    ? (msg, cb) => {
        if (msg?.type === "h2w_read_gemini_wiz_data") {
          const wiz = options.wizGlobalData;
          cb(wiz && typeof wiz === "object"
            ? {
                ok: true,
                data: {
                  oPEP7c: typeof wiz.oPEP7c === "string" ? wiz.oPEP7c : null,
                  QrtxK: wiz.QrtxK != null ? String(wiz.QrtxK) : null,
                },
              }
            : { ok: true, data: null });
          return;
        }
        cb(null);
      }
    : null);
  const chrome = options.chrome || (onSendMessage
    ? {
        runtime: {
          lastError: null,
          sendMessage(msg, cb) {
            onSendMessage(msg, cb);
          },
        },
      }
    : undefined);

  let fakeNow = 100000;
  const DateShim = options.Date || { now: () => fakeNow };
  const context = vm.createContext({
    URL,
    TextEncoder,
    Uint8Array,
    crypto: webcrypto,
    globalThis: null,
    document,
    location,
    window,
    Date: DateShim,
    getComputedStyle: options.getComputedStyle || defaultGetComputedStyle,
    CSS: { escape: (value) => String(value).replace(/[^a-zA-Z0-9_-]/g, "\\$&") },
    setTimeout,
    clearTimeout,
    ...(chrome ? { chrome } : {}),
  });
  Object.defineProperty(context, "location", {
    get() { return location; },
    set(v) { location = typeof v === "string" ? new URL(v) : v; },
  });
  context.globalThis = context;
  vm.runInContext(baseSource, context, { filename: "base.js" });
  vm.runInContext(source, context, { filename: "gemini.js" });
  return {
    adapter: context.window.__H2W_ADAPTER__,
    document,
    get location() { return location; },
    setLocation(nextUrl) { location = new URL(nextUrl); },
    window: context.window,
    setRoots(nodes) { roots = Array.isArray(nodes) ? nodes : [nodes]; },
    getRoots() { return roots; },
    getNow() { return DateShim.now(); },
    advanceNow(ms) { fakeNow += ms; },
  };
}

function sliceWake(startMarker, endMarker) {
  const start = wakeSource.indexOf(startMarker);
  const end = wakeSource.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `missing wake slice: ${startMarker} -> ${endMarker}`);
  return wakeSource.slice(start, end);
}

function makeGeminiWakeRuntime(h, {
  sessionRef = "br_" + "e".repeat(64),
  generation = 17,
  onInsertMain = null,
  onWait = null,
  onDigest = null,
  onRegisterConversation = null,
} = {}) {
  const assignments = new Map();
  const browserResults = [];
  const insertMainCalls = [];
  let localNow = 100000;
  const DateShim = {
    now: () => (typeof h.getNow === "function" ? h.getNow() : localNow),
  };
  const wait = async (ms = 0) => {
    const delta = Math.max(Number(ms) || 0, 0);
    if (typeof h.advanceNow === "function") h.advanceNow(delta);
    else localNow += delta;
    if (typeof onWait === "function") await onWait(ms, DateShim.now());
  };
  const chrome = {
    runtime: {
      lastError: null,
      sendMessage(msg, cb) {
        if (msg?.type === "h2w_insert_main") {
          insertMainCalls.push(msg);
          // Match real h2wMainWorldInsertText selection order (extension/background.js:10107-10108).
          const all = [...h.document.querySelectorAll(msg.selector)];
          const el = all.reverse().find((e) => e.offsetParent !== null) || all[0] || null;
          if (el) el.innerText = msg.text;
          if (typeof onInsertMain === "function") onInsertMain(msg, el);
          cb({ ok: true });
          return;
        }
        cb({ ok: true });
      },
    },
  };
  const sendBg = async (msg) => {
    if (msg?.type === "h2w_browser_result") {
      browserResults.push(msg);
      return { ok: true, settled: true };
    }
    return { ok: true };
  };
  const cryptoShim = {
    subtle: {
      async digest(algo, data) {
        if (typeof onDigest === "function") await onDigest();
        return webcrypto.subtle.digest(algo, data);
      },
    },
  };

  const insertSlice = sliceWake("  function insertMainWorld(", "  async function ensureAppendedCommitted(");
  const composerHelperSlice = sliceWake("  function composerNorm(", "  function removeQueuedInsertButton(");
  const sendSlice = sliceWake("  function elementVisible(", "  // Remove only the");
  const ackSlice = sliceWake("  function captureSubmitAckBaseline(", "  async function submitBrowserActuationOnce(");
  const submitSlice = sliceWake("  async function submitAfterPermissionClick(", "  // ---- Auto-allow in-page permission dialogs");
  const wakeNoteSlice = sliceWake("  let wakeInFlight = false;", "  // ---- Delivery confirmation on SpeaksJSON sites");
  const stopSlice = sliceWake("  function explicitStopControl(", "  // Keep aligned with binding-core.js");
  const evidenceSlice = sliceWake("  function browserActuationEvidence(", "  // The exact Unicode White_Space set");
  const acceptanceSlice = sliceWake("  const ACCEPTANCE_WHITESPACE =", "  function visibleChatGptArchiveMenuItem(");
  const actuationSlice = sliceWake("  function chatGptDispatchBaselineRejectionReason(", "  async function reportBrowserResultSettlement(");
  const settlementSlice = sliceWake("  async function reportBrowserResultSettlement(", "  // Browser Registry identity cached by the page script");

  const factory = new Function(
    "ADAPTER", "document", "getLocation", "chrome", "sendBg", "wait", "Date",
    "KeyboardEvent", "Event", "crypto", "TextEncoder", "Uint8Array",
    "registeredBrowserSessionRef", "registeredBrowserGeneration", "initRegisteredConvKey",
    "acceptedDispatchAssignments", "onRegisterConversation",
    `
    let registeredConvKey = initRegisteredConvKey;
    const normText = (s) => String(s || "").replace(/\\s+/g, " ").trim();
    const runtimeAlive = () => true;
    const BROWSER_PERFORMANCE = null;
    const sessionStorage = { setItem() {}, removeItem() {} };
    const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "herdrBrowserSessionReservationV1";
    const BROWSER_SESSION_CREATE_RESULT_UNMATCHED_GRACE_MS = 120000;
    const chatGptConversationId = () => null;
    const conversationTurnNodesForRole = () => [];
    const latestDomMessageSnapshot = () => ({ messageId: null, text: "" });
    const latestTurnForRole = () => null;
    const currentHerdrRequiredApps = () => [];
    const normalizeHerdrMentionAlias = (v) => String(v || "");
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    const ensureTextAfterComposerAppSelection = async () => false;
    const startPermissionWatch = () => {};
    let lastPermClickAt = 0;
    const composerTextRaw = () => {
      const el = ADAPTER.getInputEl();
      return el ? String(el.innerText || el.textContent || "") : "";
    };
    const isHerdrWakeComposerText = (text) => /^herdr workspace\\b/i.test(normText(text));
    const clearAutomationDraft = async () => "empty";
    const registerCurrentConversation = async (reason) => {
      if (typeof onRegisterConversation === "function") await onRegisterConversation(reason);
      registeredConvKey = ADAPTER.getConversationKey();
    };
    const fetchChatGptConversationSnapshot = async () => ({ ok: false });
    ${insertSlice}
    ${composerHelperSlice}
    ${sendSlice}
    ${ackSlice}
    ${submitSlice}
    ${wakeNoteSlice}
    ${stopSlice}
    ${evidenceSlice}
    ${acceptanceSlice}
    ${actuationSlice}
    ${settlementSlice}
    return {
      isSendButton,
      findSendButton,
      stopButtons,
      isTurnInProgress,
      performWake,
      performBrowserActuationCommand,
      observeBrowserResultSettlement,
      registerCurrentConversation,
    };
    `,
  );

  const runtime = factory(
    h.adapter,
    h.document,
    () => h.location,
    chrome,
    sendBg,
    wait,
    DateShim,
    class KeyboardEvent { constructor(type, init) { this.type = type; Object.assign(this, init); } },
    class Event { constructor(type, init) { this.type = type; Object.assign(this, init); } },
    cryptoShim,
    TextEncoder,
    Uint8Array,
    sessionRef,
    generation,
    h.adapter.getConversationKey(),
    assignments,
    onRegisterConversation,
  );

  return {
    ...runtime,
    assignments,
    browserResults,
    insertMainCalls,
    advanceNow(ms) {
      if (typeof h.advanceNow === "function") h.advanceNow(ms);
      else localNow += ms;
    },
  };
}

function makeLiveComposer({ onSend = null, onStop = null } = {}) {
  const editor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true", "aria-label": "Enter a prompt for Gemini" },
  });
  const sendBtn = element({
    tagName: "button",
    className: "send-button",
    visible: false,
    offsetParent: null,
    attrs: { "aria-label": "Send message" },
    children: [element({ tagName: "mat-icon", attrs: { fonticon: "arrow_upward" } })],
    onClick: () => { if (typeof onSend === "function") onSend(); },
  });
  const stopBtn = element({
    tagName: "button",
    className: "send-button stop",
    visible: false,
    offsetParent: null,
    attrs: { "aria-label": "Stop response" },
    children: [element({ tagName: "mat-icon", attrs: { fonticon: "stop" } })],
    onClick: () => { if (typeof onStop === "function") onStop(); },
  });
  const wrapper = element({
    tagName: "input-area-v2",
    children: [
      element({
        tagName: "fieldset",
        children: [
          element({ tagName: "rich-textarea", children: [editor] }),
          sendBtn,
          stopBtn,
        ],
      }),
    ],
  });
  const setButtonState = (mode) => {
    sendBtn.visible = mode === "send";
    sendBtn.offsetParent = mode === "send" ? {} : null;
    stopBtn.visible = mode === "stop";
    stopBtn.offsetParent = mode === "stop" ? {} : null;
  };
  return { wrapper, editor, sendBtn, stopBtn, setButtonState };
}

function makeGeminiTurn(turnId, promptText, answerText, {
  footerClass = "response-footer complete",
  withAssistant = true,
  withActions = footerClass.includes("complete"),
  stoppedStatus = false,
  assistantChildNodes = null,
} = {}) {
  const user = element({
    tagName: "user-query",
    children: [
      element({
        tagName: "div",
        className: "query-text",
        children: [element({ tagName: "p", className: "query-text-line", text: promptText })],
      }),
    ],
  });
  const children = [user];
  if (withAssistant) {
    const contentNode = assistantChildNodes
      ? element({ tagName: "message-content", childNodes: assistantChildNodes })
      : element({
          tagName: "message-content",
          children: [element({ tagName: "div", className: "markdown markdown-main-panel", text: answerText })],
        });
    const respChildren = [contentNode];
    if (footerClass) {
      respChildren.push(element({ tagName: "div", className: footerClass }));
    }
    if (withActions) {
      respChildren.push(element({ tagName: "message-actions" }));
    }
    if (stoppedStatus) {
      respChildren.push(element({ tagName: "div", attrs: { role: "status" }, text: "You stopped this response" }));
    }
    children.push(element({ tagName: "model-response", children: respChildren }));
  }
  return element({
    tagName: "div",
    id: turnId,
    className: "conversation-container",
    children,
  });
}

function makeDispatchCmd(message, idSuffix = "1", extra = {}) {
  return {
    protocol: "herdr-browser-actuation/v1",
    actuation_id: `ba_${idSuffix.repeat(16)}`,
    dispatch_id: `bd_${idSuffix.repeat(64)}`,
    operation: "herdr_mcp.browser_dispatch.submit",
    expected_generation: 17,
    params: { message },
    ...extra,
  };
}

// ============================================================================
// 1. Live-UAT lifecycle tests
// ============================================================================

test("user runs Gemini new chat lifecycle grounded in live UAT | Given /app new chat where container id is empty initially then receives 16-hex id and aria-busy fluctuates without data-is-streaming | When submit and settlement run | Then empty id never settles and normal completion settles only after footer drops animated, gains complete, and message-actions mounts", async () => {
  const h = harness("https://gemini.google.com/app");
  let turnContainer = null;
  let step = 0;

  const composer = makeLiveComposer({
    onSend() {
      composer.editor.innerText = "";
      composer.setButtonState("stop");
      turnContainer = makeGeminiTurn("", "hello gemini", "", { withAssistant: false });
      h.setRoots([turnContainer, composer.wrapper]);
    },
  });
  h.setRoots([composer.wrapper]);

  const rt = makeGeminiWakeRuntime(h, {
    onInsertMain() { composer.setButtonState("send"); },
    onWait() {
      if (!turnContainer) return;
      step += 1;
      // ~2.3s into submit wait: container receives 16-hex id, URL updates, model-response mounts with aria-busy=true + animated footer.
      if (step === 2) {
        turnContainer.setAttribute("id", "514310cf83e19b4b");
        h.setLocation("https://gemini.google.com/app/514310cf83e19b4b");
        turnContainer.appendChild(
          element({
            tagName: "model-response",
            attrs: { "aria-busy": "true" },
            children: [
              element({ tagName: "message-content", text: "Thinking..." }),
              element({ tagName: "div", className: "response-footer animated" }),
            ],
          }),
        );
      }
    },
  });

  const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("hello gemini", "1"));

  assert.equal(ev.accepted_message_observed, true);
  assert.equal(ev.canonical_url_observed, true);
  assert.equal(
    ev.result?.accepted_user_message_ref,
    `gemini-dom-v1:514310cf83e19b4b:user:turn:514310cf83e19b4b:t${geminiDigest("hello gemini")}`,
  );

  // While streaming (Stop present, footer animated, aria-busy flips false): must not settle.
  const resp = turnContainer.querySelector("model-response");
  resp.setAttribute("aria-busy", "false");
  assert.equal(h.adapter.getResultSettlementSnapshot(ev.result.accepted_user_message_ref), null);

  // Stop removed, footer still animated (0.4s gap before complete): still streaming, must not settle.
  composer.setButtonState("none");
  resp.querySelector("message-content").innerText = "Final answer";
  assert.equal(h.adapter.isGenerationInProgress(), true);
  assert.equal(h.adapter.getResultSettlementSnapshot(ev.result.accepted_user_message_ref), null);

  // Footer drops animated and adds complete, but message-actions has not mounted yet: must not settle as complete.
  resp.querySelector(".response-footer").setAttribute("class", "response-footer has-thoughts gap complete");
  assert.equal(h.adapter.getResultSettlementSnapshot(ev.result.accepted_user_message_ref), null);

  // Normal completion: message-actions mounts alongside complete footer (even if aria-busy were stale true).
  await rt.registerCurrentConversation("route-changed");
  resp.setAttribute("aria-busy", "true");
  resp.appendChild(element({ tagName: "message-actions" }));
  await rt.observeBrowserResultSettlement({ immediate: true });
  rt.advanceNow(1050);
  await rt.observeBrowserResultSettlement({ immediate: true });

  assert.equal(rt.browserResults.length, 1);
  assert.equal(rt.browserResults[0].assistant_text, "Final answer");
  assert.equal(rt.browserResults[0].assistant_message_ref, "gemini-dom-v1:514310cf83e19b4b:assistant:turn:514310cf83e19b4b");
});

test("user completes turn 2 on existing chat across empty-id thinking and turn 1 re-render | Given existing turn 1 whose text length briefly drops to 0 and turn 2 starting with empty id | When turn 2 receives its 16-hex id and completes | Then re-rendering turn 1 never breaks baseline or settles as turn 2", async () => {
  const h = harness("https://gemini.google.com/app/6fc3c3b93593e109");
  const turn1 = makeGeminiTurn("514310cf83e19b4b", "first", "x".repeat(178));
  let turn2 = null;
  let polls = 0;

  const composer = makeLiveComposer({
    onSend() {
      composer.editor.innerText = "";
      composer.setButtonState("stop");
      turn2 = makeGeminiTurn("", "second", "", { withAssistant: false });
      h.setRoots([turn1, turn2, composer.wrapper]);
    },
  });
  h.setRoots([turn1, composer.wrapper]);

  const rt = makeGeminiWakeRuntime(h, {
    onInsertMain() { composer.setButtonState("send"); },
    onWait() {
      polls += 1;
      // Live UAT: previous turn re-renders (text length transiently 0, then 80) while turn 2 thinks with empty id.
      if (polls === 2 && turn1) {
        turn1.querySelector("message-content").innerText = "";
      }
      if (polls === 3 && turn1 && turn2) {
        turn1.querySelector("message-content").innerText = "y".repeat(80);
        turn2.setAttribute("id", "d0f219d1db1f9215");
        turn2.appendChild(
          element({
            tagName: "model-response",
            children: [
              element({ tagName: "message-content", text: "second answer" }),
              element({ tagName: "div", className: "response-footer animated" }),
            ],
          }),
        );
      }
    },
  });

  const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("second", "2"));
  assert.equal(ev.accepted_message_observed, true);
  assert.equal(
    ev.result?.accepted_user_message_ref,
    `gemini-dom-v1:6fc3c3b93593e109:user:turn:d0f219d1db1f9215:t${geminiDigest("second")}`,
  );

  composer.setButtonState("none");
  turn2.querySelector(".response-footer").setAttribute("class", "response-footer has-thoughts gap complete");
  turn2.querySelector("model-response").appendChild(element({ tagName: "message-actions" }));
  await rt.observeBrowserResultSettlement({ immediate: true });
  rt.advanceNow(1050);
  await rt.observeBrowserResultSettlement({ immediate: true });
  assert.equal(rt.browserResults.length, 1);
  assert.equal(rt.browserResults[0].assistant_text, "second answer");
});

test("user observes mid-stream Stop re-mount and reports stopped partial turn without settling complete | Given Stop removes and re-mounts model-response then settles with role=status You stopped this response and no message-actions | When stop and settlement run | Then stop succeeds across re-mount, stopped state is reported as stopped/partial, and h2w_browser_result is never sent", async () => {
  const h = harness("https://gemini.google.com/app/6fc3c3b93593e109");
  const turn1 = makeGeminiTurn("514310cf83e19b4b", "first", "done");
  const turn2 = makeGeminiTurn("d0f219d1db1f9215", "second", "partial stream", {
    footerClass: "response-footer animated",
    withActions: false,
  });

  let stopPolls = 0;
  const composer = makeLiveComposer({
    onStop() {
      // Live UAT: Stop removes streaming model-response (~0.1s gap with no model-response in turn2), then re-mounts it.
      turn2.querySelector("model-response").remove();
    },
  });
  composer.setButtonState("stop");
  h.setRoots([turn1, turn2, composer.wrapper]);

  const rt = makeGeminiWakeRuntime(h, {
    onWait() {
      stopPolls += 1;
      if (stopPolls === 2) {
        const remounted = element({
          tagName: "model-response",
          children: [
            element({ tagName: "message-content", text: "partial stream" }),
            element({ tagName: "div", className: "response-footer has-thoughts gap complete" }),
            element({ tagName: "div", attrs: { role: "status" }, text: "You stopped this response" }),
          ],
        });
        turn2.appendChild(remounted);
        composer.setButtonState("send");
      }
      if (stopPolls === 3) {
        composer.setButtonState("none");
      }
    },
  });

  const userRef = `gemini-dom-v1:6fc3c3b93593e109:user:turn:d0f219d1db1f9215:t${geminiDigest("second")}`;
  rt.assignments.set("br_" + "e".repeat(64), {
    dispatchId: "bd_" + "3".repeat(64),
    generation: 17,
    acceptedUserMessageRef: userRef,
    reportedAssistantRef: null,
  });

  const stopEv = await rt.performBrowserActuationCommand({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: `ba_${"3".repeat(16)}`,
    dispatch_id: `bd_${"3".repeat(64)}`,
    operation: "herdr_mcp.browser_dispatch.stop",
    expected_generation: 17,
    params: { session_ref: "br_" + "e".repeat(64), provider: "gemini" },
  });
  assert.equal(stopEv.generation_stopped, true);

  const snap = h.adapter.getResultSettlementSnapshot(userRef);
  assert.equal(snap?.ok, false);
  assert.equal(snap?.finished, false);
  assert.equal(snap?.stopped, true);
  assert.equal(snap?.partial, true);
  assert.equal(snap?.status, "stopped");
  assert.equal(snap?.text, "partial stream");

  await rt.observeBrowserResultSettlement({ immediate: true });
  rt.advanceNow(1050);
  await rt.observeBrowserResultSettlement({ immediate: true });
  assert.equal(rt.browserResults.length, 0, "stopped partial turn must not settle as complete");
});

// ============================================================================
// 2. Round-4 blockers (one failing test per blocker before fixes)
// ============================================================================

test("user rejects stale Gemini turns despite pre-existing empty container, pre-click history mount, or empty initial history (P1-1) | Given pre-existing empty container t2, history mounted during post-insert wait, or empty initial history DOM on existing session | When submit runs | Then pre-existing/stale turns are never accepted or settled and empty-history dispatch refuses before click", async () => {
  // Case A: baseline has t1 and empty .conversation-container#t2; click populates t2 with go -> stale t2.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurn("t1", "earlier", "earlier reply");
    const emptyT2 = element({ tagName: "div", id: "t2", className: "conversation-container", children: [] });
    const composer = makeLiveComposer({
      onSend() {
        composer.editor.innerText = "";
        const filledT2 = makeGeminiTurn("t2", "go", "stale t2");
        emptyT2.appendChild(filledT2.children[0]);
        emptyT2.appendChild(filledT2.children[1]);
        composer.setButtonState("none");
      },
    });
    h.setRoots([t1, emptyT2, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, { onInsertMain() { composer.setButtonState("send"); } });
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "a"));
    assert.equal(ev.accepted_message_observed, false, "P1-1A: must not accept pre-existing empty container #t2");
    await rt.observeBrowserResultSettlement({ immediate: true });
    rt.advanceNow(1050);
    await rt.observeBrowserResultSettlement({ immediate: true });
    assert.equal(rt.browserResults.length, 0);
  }

  // Case B: insert go, then during 350ms post-insert wait history t2: go -> stale t2 mounts; click only clears editor.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurn("t1", "earlier", "earlier reply");
    let inserted = false;
    const composer = makeLiveComposer({
      onSend() {
        composer.editor.innerText = "";
        composer.setButtonState("none");
      },
    });
    h.setRoots([t1, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, {
      onInsertMain() {
        inserted = true;
        composer.setButtonState("send");
      },
      onWait(ms) {
        if (inserted && ms >= 350) {
          inserted = false;
          h.setRoots([t1, makeGeminiTurn("t2", "go", "stale t2"), composer.wrapper]);
        }
      },
    });
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "b"));
    assert.equal(ev.accepted_message_observed, false, "P1-1B: must capture baseline right before Send click, not during selector lookup");
    await rt.observeBrowserResultSettlement({ immediate: true });
    rt.advanceNow(1050);
    await rt.observeBrowserResultSettlement({ immediate: true });
    assert.equal(rt.browserResults.length, 0);
  }

  // Case C: existing session history DOM temporarily empty; click restores t1: go -> old reply.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const composer = makeLiveComposer({
      onSend() {
        composer.editor.innerText = "";
        composer.setButtonState("none");
        h.setRoots([makeGeminiTurn("t1", "go", "old reply"), composer.wrapper]);
      },
    });
    h.setRoots([composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, { onInsertMain() { composer.setButtonState("send"); } });
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "c"));
    assert.equal(composer.sendBtn._clicks, 0, "P1-1C: must refuse before clicking Send when existing session history is unhydrated");
    assert.equal(ev.rejected, true);
    assert.equal(ev.result?.submit_diagnostics?.submit_attempted, false);
    assert.equal(ev.accepted_message_observed, false);
  }
});

test("user rejects cross-command stale baseline reuse when resumeOnly skips selector lookup (P1-2) | Given command A settled t2 and 10s later command B hits resumeOnly via draft restoration then click only renames t2 to t8 | When command B runs | Then t8 is never accepted and no second result is reported", async () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef");
  const t1 = makeGeminiTurn("t1", "init", "init reply");
  let commandPhase = "A";
  let turn2 = null;

  const composer = makeLiveComposer({
    onSend() {
      composer.editor.innerText = "";
      composer.setButtonState("none");
      if (commandPhase === "A") {
        turn2 = makeGeminiTurn("t2", "go", "first actual answer");
        h.setRoots([t1, turn2, composer.wrapper]);
      } else {
        turn2.setAttribute("id", "t8");
      }
    },
  });
  h.setRoots([t1, composer.wrapper]);

  let restoredDraft = false;
  const rt = makeGeminiWakeRuntime(h, {
    onInsertMain() { composer.setButtonState("send"); },
    onDigest() {
      // On Command B's pre-wake digest (after empty-composer check), restore draft "go" so performWake takes resumeOnly.
      if (commandPhase === "B" && !restoredDraft) {
        restoredDraft = true;
        composer.editor.innerText = "go";
        composer.setButtonState("send");
      }
    },
  });

  const evA = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "1"));
  assert.equal(evA.accepted_message_observed, true);
  await rt.observeBrowserResultSettlement({ immediate: true });
  rt.advanceNow(1050);
  await rt.observeBrowserResultSettlement({ immediate: true });
  assert.equal(rt.browserResults.length, 1);

  rt.advanceNow(10000);
  commandPhase = "B";
  const evB = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "2"));
  assert.equal(evB.accepted_message_observed, false, "P1-2: resumeOnly must capture fresh baseline and reject t2->t8 rename");
  await rt.observeBrowserResultSettlement({ immediate: true });
  rt.advanceNow(1050);
  await rt.observeBrowserResultSettlement({ immediate: true });
  assert.equal(rt.browserResults.length, 1, "P1-2: must not emit duplicate result for renamed turn");
});

test("user gets single-shot Gemini submit without Enter retry or dishonest rejected status (P1-3) | Given composer retains go after click #1 with either t2 created or no turn created | When submit runs | Then Send is clicked once, Enter is never dispatched, t2 is accepted, and unconfirmed submit reports attempted/uncertain", async () => {
  // Case A: click #1 creates t2: go -> first response while editor keeps "go". Enter would create t3.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurn("t1", "prior", "prior reply");
    const composer = makeLiveComposer({
      onSend() {
        h.setRoots([t1, makeGeminiTurn("t2", "go", "first response"), composer.wrapper]);
      },
    });
    composer.editor.onEvent = (ev) => {
      if (ev.type === "keydown" && ev.key === "Enter") {
        composer.editor.innerText = "";
        h.setRoots([t1, makeGeminiTurn("t2", "go", "first response"), makeGeminiTurn("t3", "go", "dup"), composer.wrapper]);
      }
    };
    h.setRoots([t1, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, { onInsertMain() { composer.setButtonState("send"); } });
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "4"));
    assert.equal(composer.sendBtn._clicks, 1, "P1-3A: must click Send exactly once");
    assert.equal(composer.editor._events.length, 0, "P1-3A: must never dispatch Enter after Send click");
    assert.equal(h.document.querySelectorAll("user-query").length, 2, "P1-3A: must not create duplicate t3");
    assert.equal(ev.accepted_message_observed, true);
    assert.equal(ev.result?.accepted_user_message_ref, `gemini-dom-v1:0123456789abcdef:user:turn:t2:t${geminiDigest("go")}`);
  }

  // Case B: click #1 produces no turn and editor retains "go". Must not retry and must stay uncertain, not rejected/unattempted.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurn("t1", "prior", "prior reply");
    const composer = makeLiveComposer();
    h.setRoots([t1, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, { onInsertMain() { composer.setButtonState("send"); } });
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "5"));
    assert.equal(composer.sendBtn._clicks, 1, "P1-3B: single-shot click only");
    assert.equal(composer.editor._events.length, 0, "P1-3B: no Enter fallback");
    assert.equal(ev.command_accepted, true, "P1-3B: attempted click must be command_accepted");
    assert.equal(ev.rejected, false, "P1-3B: attempted unconfirmed submit must stay uncertain, not rejected");
    assert.equal(ev.accepted_message_observed, false);
  }
});

test("user never overwrites another editor draft during Gemini MAIN-world insertion (P1-4) | Given an external rich-textarea draft or hidden/aria-hidden second input-area-v2 wrapper | When selector lookup and MAIN insert run | Then external drafts stay intact and ambiguous wrappers fail closed", async () => {
  // Case A: bare external <rich-textarea> after <input-area-v2> composer.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurn("t1", "prior", "prior reply");
    const composer = makeLiveComposer({
      onSend() {
        composer.editor.innerText = "";
        composer.setButtonState("none");
        h.setRoots([t1, makeGeminiTurn("t2", "go", "ok"), composer.wrapper, external]);
      },
    });
    const externalEditor = element({
      tagName: "div",
      className: "ql-editor textarea",
      text: "private draft",
      attrs: { contenteditable: "true" },
    });
    const external = element({ tagName: "rich-textarea", children: [externalEditor] });
    h.setRoots([t1, composer.wrapper, external]);
    const rt = makeGeminiWakeRuntime(h, { onInsertMain() { composer.setButtonState("send"); } });
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "6"));
    assert.equal(externalEditor.innerText, "private draft", "P1-4A: external draft must never be overwritten");
    assert.equal(ev.accepted_message_observed, true);
  }

  // Case B: second <input-area-v2 aria-hidden="true"> or style="visibility:hidden" with offsetParent != null.
  for (const hiddenAttrs of [{ "aria-hidden": "true" }, { style: "visibility:hidden" }]) {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const composer = makeLiveComposer();
    const secondEditor = element({
      tagName: "div",
      className: "ql-editor textarea",
      text: "private draft",
      offsetParent: {},
      attrs: { contenteditable: "true" },
    });
    const secondWrapper = element({
      tagName: "input-area-v2",
      offsetParent: {},
      attrs: hiddenAttrs,
      children: [element({ tagName: "rich-textarea", offsetParent: {}, children: [secondEditor] })],
    });
    h.setRoots([makeGeminiTurn("t1", "prior", "prior"), composer.wrapper, secondWrapper]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "7"));
    assert.equal(h.adapter.getWatchMainWorldSelector(), null, "P1-4B: ambiguous input-area-v2 selector must fail closed");
    assert.equal(secondEditor.innerText, "private draft");
    assert.equal(ev.rejected, true);
  }
});

test("user rejects ambiguous multiple model-response candidates and cross-turn assistant progress (P1-5) | Given two complete model-responses in one container or t2 assistant appearing alongside user t3 | When settlement and submit evidence run | Then multi-response settles null and t2 assistant never proves t3 generation", async () => {
  // Scenario A: two visible complete model-responses inside accepted container t2.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t2 = element({
      tagName: "div",
      id: "t2",
      className: "conversation-container",
      children: [
        element({
          tagName: "user-query",
          children: [element({ tagName: "div", className: "query-text", children: [element({ tagName: "p", className: "query-text-line", text: "go" })] })],
        }),
        element({
          tagName: "model-response",
          children: [
            element({ tagName: "message-content", text: "old" }),
            element({ tagName: "div", className: "response-footer complete" }),
            element({ tagName: "message-actions" }),
          ],
        }),
        element({
          tagName: "model-response",
          children: [
            element({ tagName: "message-content", text: "final" }),
            element({ tagName: "div", className: "response-footer complete" }),
            element({ tagName: "message-actions" }),
          ],
        }),
      ],
    });
    h.setRoots([t2]);
    const ref = `gemini-dom-v1:0123456789abcdef:user:turn:t2:t${geminiDigest("go")}`;
    assert.equal(h.adapter.getResultSettlementSnapshot(ref), null, "P1-5A: multiple model-responses must fail closed");

    const rt = makeGeminiWakeRuntime(h);
    rt.assignments.set("br_" + "e".repeat(64), {
      dispatchId: "bd_" + "8".repeat(64),
      generation: 17,
      acceptedUserMessageRef: ref,
      reportedAssistantRef: null,
    });
    await rt.observeBrowserResultSettlement({ immediate: true });
    rt.advanceNow(1050);
    await rt.observeBrowserResultSettlement({ immediate: true });
    assert.equal(rt.browserResults.length, 0, "P1-5A: must never report old answer");
  }

  // Scenario B: baseline t1; after submit, both t2 (unrelated -> old reply) and t3 (go -> no response) appear, no Stop button.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurn("t1", "init", "init reply");
    const composer = makeLiveComposer({
      onSend() {
        composer.editor.innerText = "";
        composer.setButtonState("none");
        h.setRoots([
          t1,
          makeGeminiTurn("t2", "unrelated", "old reply"),
          makeGeminiTurn("t3", "go", "", { withAssistant: false }),
          composer.wrapper,
        ]);
      },
    });
    h.setRoots([t1, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, { onInsertMain() { composer.setButtonState("send"); } });
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "9"));
    assert.equal(ev.accepted_message_observed, true);
    assert.equal(ev.result?.accepted_user_message_ref, `gemini-dom-v1:0123456789abcdef:user:turn:t3:t${geminiDigest("go")}`);
    assert.equal(ev.generation_status_observed, false, "P1-5B: t2 assistant must not prove t3 generation");
    assert.equal(ev.generation_owner, null);
  }
});

test("user blocks non-send/non-stop composer controls and Enter fallback when Send is missing or disabled (P1-6) | Given Send to phone, Submit rating, 发送到手机, Stop upload with stop icon, stop-classed Send message, Cancel, missing Send, or disabled Send | When Send/Stop helpers and submit run | Then non-matching controls are rejected and Enter is never dispatched", async () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef");
  const editor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true", "aria-label": "Enter a prompt for Gemini" },
    onEvent(ev) {
      if (ev.type === "keydown" && ev.key === "Enter") {
        editor.innerText = "";
        h.setRoots([t1, makeGeminiTurn("t2", "go", "via enter"), wrapper]);
      }
    },
  });
  const sendToPhone = element({ tagName: "button", attrs: { "aria-label": "Send to phone" } });
  const submitRating = element({ tagName: "button", attrs: { "aria-label": "Submit rating" } });
  const sendToPhoneZh = element({ tagName: "button", attrs: { "aria-label": "发送到手机" } });
  const stopUpload = element({
    tagName: "button",
    attrs: { "aria-label": "Stop upload" },
    children: [element({ tagName: "mat-icon", attrs: { fonticon: "stop" } })],
  });
  const stopClassedSend = element({
    tagName: "button",
    className: "send-button stop",
    attrs: { "aria-label": "Send message" },
  });
  const wrapper = element({
    tagName: "input-area-v2",
    children: [
      element({ tagName: "rich-textarea", children: [editor] }),
      sendToPhone, submitRating, sendToPhoneZh, stopUpload, stopClassedSend,
    ],
  });
  const t1 = makeGeminiTurn("t1", "prior", "prior");
  h.setRoots([t1, wrapper]);

  assert.equal(h.adapter.isSendButton(sendToPhone), false);
  assert.equal(h.adapter.isSendButton(submitRating), false);
  assert.equal(h.adapter.isSendButton(sendToPhoneZh), false);
  assert.equal(h.adapter.getSendButtonCandidates().length, 0);
  assert.equal(h.adapter.isExplicitStopElement(stopUpload), false);
  assert.equal(h.adapter.isExplicitStopElement(stopClassedSend), false);
  assert.equal(h.adapter.getStopButtonCandidates().length, 0);

  // Also test Cancel button, missing Send button, and disabled Send button through full actuation.
  const controlVariants = [
    element({ tagName: "button", className: "send-button", attrs: { "aria-label": "Cancel" } }),
    null,
    element({ tagName: "button", className: "send-button", disabled: true, attrs: { "aria-label": "Send message" } }),
  ];
  for (const extraBtn of controlVariants) {
    const varEditor = element({
      tagName: "div",
      className: "ql-editor textarea",
      attrs: { contenteditable: "true" },
      onEvent(ev) {
        if (ev.type === "keydown" && ev.key === "Enter") {
          varEditor.innerText = "";
          h.setRoots([t1, makeGeminiTurn("t2", "go", "via enter"), varWrapper]);
        }
      },
    });
    const varWrapper = element({
      tagName: "input-area-v2",
      children: [element({ tagName: "rich-textarea", children: [varEditor] }), ...(extraBtn ? [extraBtn] : [])],
    });
    h.setRoots([t1, varWrapper]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand(makeDispatchCmd("go", "c"));
    assert.equal(ev.rejected, true, "P1-6: missing/disabled/Cancel must reject");
    assert.equal(ev.result?.submit_diagnostics?.submit_attempted, false);
    assert.equal(varEditor._events.length, 0, "P1-6: must never dispatch Enter fallback");
    if (extraBtn) assert.equal(extraBtn._clicks, 0);
  }
});

test("user ignores hidden user-query lines when proving accepted prompt text (P1-7) | Given user-query with hidden query-text-line go and visible span do not go | When extractUserText and settlement run | Then hidden text is excluded and prompt go fails closed", () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef");
  const hiddenLine = element({
    tagName: "p",
    className: "query-text-line",
    visible: false,
    offsetParent: null,
    attrs: { hidden: "" },
    text: "go",
  });
  const visibleSpan = element({ tagName: "span", text: "do not go" });
  const userQuery = element({
    tagName: "user-query",
    children: [element({ tagName: "div", className: "query-text", children: [hiddenLine, visibleSpan] })],
  });
  const resp = element({
    tagName: "model-response",
    children: [
      element({ tagName: "message-content", text: "answer" }),
      element({ tagName: "div", className: "response-footer complete" }),
      element({ tagName: "message-actions" }),
    ],
  });
  h.setRoots([element({ tagName: "div", id: "t1", className: "conversation-container", children: [userQuery, resp] })]);

  assert.equal(h.adapter.extractUserText(userQuery), "do not go");
  const bogusGoRef = `gemini-dom-v1:0123456789abcdef:user:turn:t1:t${geminiDigest("go")}`;
  assert.equal(h.adapter.getResultSettlementSnapshot(bogusGoRef), null);
});

test("user preserves exact newlines, inner spaces, and fade-in text in Gemini assistant answers (Silent-1) | Given code blocks with double spaces and newlines plus opacity-0 fade-in spans | When extractAssistantText and settlement run | Then inner spaces, newlines, and fade-in spans are preserved verbatim", () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef");
  const codeTurn = makeGeminiTurn("t1", "code", "", {
    assistantChildNodes: [
      element({
        tagName: "pre",
        children: [
          element({
            tagName: "code",
            childNodes: [{ nodeType: 3, nodeValue: 'print("a  b")\nprint("c")' }],
          }),
        ],
      }),
    ],
  });
  h.setRoots([codeTurn]);
  const codeRef = `gemini-dom-v1:0123456789abcdef:user:turn:t1:t${geminiDigest("code")}`;
  const codeSnap = h.adapter.getResultSettlementSnapshot(codeRef);
  assert.equal(codeSnap?.text, 'print("a  b")\nprint("c")');

  const fadingSpan = element({
    tagName: "span",
    attrs: { style: "opacity:0" },
    computedStyle: { opacity: "0" },
    offsetParent: {},
    childNodes: [{ nodeType: 3, nodeValue: "NOT" }],
  });
  const fadeTurn = makeGeminiTurn("t2", "warn", "", {
    assistantChildNodes: [
      { nodeType: 3, nodeValue: "Do " },
      fadingSpan,
      { nodeType: 3, nodeValue: " deploy" },
    ],
  });
  h.setRoots([fadeTurn]);
  const fadeRef = `gemini-dom-v1:0123456789abcdef:user:turn:t2:t${geminiDigest("warn")}`;
  assert.equal(h.adapter.getResultSettlementSnapshot(fadeRef)?.text, "Do NOT deploy");
});

test("user ignores response-footer.complete inside model-thoughts (Silent-2) | Given model-response whose only complete footer is inside model-thoughts | When completion and settlement run | Then turn stays incomplete and never settles partial", () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef");
  const resp = element({
    tagName: "model-response",
    children: [
      element({
        tagName: "model-thoughts",
        children: [element({ tagName: "div", className: "response-footer complete" })],
      }),
      element({ tagName: "message-content", text: "partial" }),
      element({ tagName: "message-actions" }),
    ],
  });
  const turn = element({
    tagName: "div",
    id: "t1",
    className: "conversation-container",
    children: [
      element({ tagName: "user-query", children: [element({ tagName: "div", className: "query-text", children: [element({ tagName: "p", className: "query-text-line", text: "go" })] })] }),
      resp,
    ],
  });
  h.setRoots([turn]);
  const ref = `gemini-dom-v1:0123456789abcdef:user:turn:t1:t${geminiDigest("go")}`;
  assert.equal(h.adapter.hasExplicitResponseCompletion(resp), false);
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);
});

test("user rejects SignOutOptions emails with leading or trailing domain label hyphens (Silent-3) | Given SignOutOptions link with foo@bar-.com or foo@-bar.com without WIZ | When getAccountObservation runs | Then invalid domains fail closed with null identity", async () => {
  for (const badEmail of ["foo@bar-.com", "foo@-bar.com"]) {
    const h = harness();
    h.setRoots([
      element({
        tagName: "header",
        children: [
          element({
            tagName: "a",
            className: "gb_C",
            attrs: {
              href: "https://accounts.google.com/SignOutOptions?hl=en",
              "aria-label": `Google Account: Person (${badEmail})`,
            },
          }),
        ],
      }),
    ]);
    const obs = await h.adapter.getAccountObservation();
    assert.equal(obs.nativeIdentity, null, `${badEmail} must fail closed`);
    assert.equal(obs.email, null);
  }
});

// ============================================================================
// 3. Essential identity, account security, hot-disable, and non-Gemini parity
// ============================================================================

test("user gets canonical Gemini session identity and experimental capabilities | Given valid /app/<16-hex>, Spark, and invalid /u/<n>/app URLs | When identity and capabilities are queried | Then only valid routes canonicalize and Gemini stays experimental", () => {
  const valid = [
    ["https://gemini.google.com/app/0123456789abcdef", "https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
    ["https://gemini.google.com/u/0/spark/chat/spark-1?pageId=none", "https://gemini.google.com/u/0/spark/chat/spark-1", "spark-1"],
  ];
  for (const [rawUrl, expectedKey, expectedId] of valid) {
    const h = harness(rawUrl);
    assert.equal(h.adapter.getConversationKey(), expectedKey);
    assert.equal(h.adapter.getSessionIdentity(), expectedId);
    assert.equal(h.adapter.getNativeSessionIdentity(), expectedId);
  }
  for (const invalidUrl of [
    "https://gemini.google.com/app",
    "https://gemini.google.com/u/0/app/0123456789abcdef",
    "https://gemini.google.com/app/0123456789ABCDEF",
    "https://gemini.google.com/gem/abc/0123456789abcdef",
  ]) {
    const h = harness(invalidUrl);
    assert.equal(h.adapter.getConversationKey(), null, invalidUrl);
    assert.equal(h.adapter.getSessionIdentity(), null, invalidUrl);
  }
  const h = harness();
  assert.deepEqual(JSON.parse(JSON.stringify(h.adapter.capabilities)), { browserActuation: true, stopGeneration: true });
  assert.equal(h.adapter.policy.experimentalStorageFlag, "experimentalGeminiEnabled");
});

test("user enforces Gemini WIZ security boundaries and account conflict checks | Given MAIN-world WIZ handler and SignOutOptions conflicts or spoofed links | When account observation runs | Then WIZ checks pin documentId/origin, conflicts fail closed, and valid emails format like Claude/Grok", async () => {
  const handlerStart = backgroundSource.indexOf('  if (msg?.type === "h2w_read_gemini_wiz_data") {');
  const handlerEnd = backgroundSource.indexOf('\n  if (msg?.type === "h2w_get_config") {', handlerStart);
  assert.ok(handlerStart >= 0 && handlerEnd > handlerStart);
  const executeCalls = [];
  const dispatchWiz = new Function(
    "chrome", "configReady", "experimentalSiteEnabled",
    `return async function(msg, sender) { return await new Promise((sendResponse) => { ${backgroundSource.slice(handlerStart, handlerEnd)} }); };`,
  )(
    {
      runtime: { id: "ext-id" },
      scripting: { async executeScript(spec) { executeCalls.push(spec); return [{ result: { oPEP7c: "user@example.com", QrtxK: "0" } }]; } },
    },
    Promise.resolve(),
    (site) => site === "gemini",
  );

  const badFrame = await dispatchWiz(
    { type: "h2w_read_gemini_wiz_data" },
    { id: "ext-id", frameId: 2, documentId: "doc-1", url: "https://gemini.google.com/app/0123456789abcdef", tab: { id: 1, url: "https://gemini.google.com/app/0123456789abcdef" } },
  );
  assert.equal(badFrame.ok, false);
  const valid = await dispatchWiz(
    { type: "h2w_read_gemini_wiz_data" },
    { id: "ext-id", frameId: 0, documentId: "doc-1", url: "https://gemini.google.com/app/0123456789abcdef", origin: "https://gemini.google.com", tab: { id: 1, url: "https://gemini.google.com/app/0123456789abcdef" } },
  );
  assert.equal(valid.ok, true);
  assert.deepEqual(executeCalls[0].target, { tabId: 1, documentIds: ["doc-1"] });

  // Conflict between WIZ and SignOutOptions fails closed.
  const hConflict = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  hConflict.setRoots([
    element({
      tagName: "header",
      children: [element({ tagName: "a", className: "gb_C", attrs: { href: "https://accounts.google.com/SignOutOptions?hl=en", "aria-label": "Google Account: B (b@example.com)" } })],
    }),
  ]);
  const obsConflict = await hConflict.adapter.getAccountObservation();
  assert.equal(obsConflict.nativeIdentity, null);
  assert.equal(obsConflict.reason, "email_conflict");

  // Valid SignOutOptions matches WIZ and formats consistently.
  const hOk = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "User@example.com", QrtxK: "0" },
  });
  const obsOk = await hOk.adapter.getAccountObservation();
  assert.equal(obsOk.email, "user@example.com");
  assert.equal(obsOk.nativeIdentity, `google-account-sha256:${createHash("sha256").update("user@example.com").digest("hex")}`);
  assert.equal(formatPlatformAccountDisplay("gemini", obsOk.email), "gemini-user@example.com");
});

test("user invalidates Gemini targets on hot-disable and settles non-experimental sites without awaiting configReady | Given Gemini enabled then disabled, or configReady pending | When h2w_set_config, handleBrowserActuation, and h2w_browser_result run | Then Gemini fails closed while ChatGPT, Claude, and Grok settle immediately", async () => {
  const sliceBg = (startMarker, endMarker) => {
    const start = backgroundSource.indexOf(startMarker);
    const end = backgroundSource.indexOf(endMarker, start);
    assert.ok(start >= 0 && end > start, `missing background slice: ${startMarker}`);
    return backgroundSource.slice(start, end);
  };
  const registrySource = sliceBg("const UUID_RE =", "\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =");
  const tabUrlsSource = sliceBg("function experimentalSiteEnabled(", "\nfunction hostPermissionPatternForUrl(");
  const urlParsersSource = sliceBg("function browserConversationInfoFromSupportedUrl(", "\nfunction enrichConversationInfoWithBrowserScope(");
  const browserConvSource = sliceBg("function browserConversationInfo(", "\nasync function getBrowserObservationGeneration(");
  const postEvidenceSource = sliceBg("async function postBrowserActuationEvidence(", "\nfunction contentActuationEvidenceWithReason(");
  const contentReasonSource = sliceBg("function contentActuationEvidenceWithReason(", "\nfunction unavailableBrowserActuationEvidence(");
  const unavailableSource = sliceBg("function unavailableBrowserActuationEvidence(", "\nfunction shouldCloseArchivedChatGptTab(");
  const canonicalRecoverySource = sliceBg("async function findBrowserSessionTargetByCanonicalIdentity(", "\nasync function recoverBrowserSessionTarget(");
  const recoverySource = sliceBg("async function recoverBrowserSessionTarget(", "\nasync function resolveBrowserCreateAnchorWindow(");
  const handleActuationSource = sliceBg("async function handleBrowserActuation(", "\nasync function handlePushBlock(");
  const setConfigSource = sliceBg('  if (msg?.type === "h2w_set_config") {', '\n  if (msg?.type === "h2w_set_project_automation") {');
  const browserResultSource = sliceBg('  if (msg?.type === "h2w_browser_result") {', '\n  if (msg?.type === "h2w_turn_ended") {');

  const geminiSession = "br_" + "e".repeat(64);
  const browserSessionTargets = new Map([[geminiSession, {
    provider: "gemini", tabId: 55, convKey: "https://gemini.google.com/app/0123456789abcdef",
    conversationId: "0123456789abcdef", projectId: null, observationGeneration: 17,
    accountRef: "ba_" + "1".repeat(64), spaceRef: null, lastSeenAt: 1000,
  }]]);
  const browserTabScopes = new Map([[55, { provider: "gemini", sessionRef: geminiSession, observationGeneration: 17 }]]);
  let CFG = { experimentalGeminiEnabled: true };
  let resolveConfig;
  let configReady = Promise.resolve();
  const postedEvidence = [];
  const dispatchResults = [];
  const bg = new Function(
    "chrome", "CFG", "browserSessionTargets", "browserTabScopes",
    "postedEvidence", "dispatchResults",
    "chatGptConversationInfo", "conversationInfoFromSupportedUrl",
    "setLocale", "normalizeAutomationMode", "defaultManualContinueMessage",
    "syncDynamicContentScripts", "rebuildStreams", "notifyAutomationChanged",
    "getConfigReady", "localHerdrFetch", "browserActuationUrl", "STATE_FETCH_MS",
    "postBrowserDispatchResult", "sendTabMessageWithTimeout", "sendBrowserActuationTabMessage",
    "hostPermissionPatternForUrl", "archiveTabCloseInFlight", "callLog",
    `
    ${registrySource}
    ${tabUrlsSource}
    ${urlParsersSource}
    ${browserConvSource}
    ${postEvidenceSource}
    ${contentReasonSource}
    ${unavailableSource}
    ${canonicalRecoverySource}
    ${recoverySource}
    ${handleActuationSource}
    async function dispatchSetConfig(msg) { return await new Promise((sendResponse) => { ${setConfigSource} }); }
    async function dispatchBrowserResult(msg) { const configReady = getConfigReady(); return await new Promise((sendResponse) => { ${browserResultSource} }); }
    return { handleBrowserActuation, dispatchSetConfig, dispatchBrowserResult };
    `,
  )(
    {
      storage: { local: { async set() {}, async remove() {} } },
      tabs: { async get() { return { id: 55, url: "https://gemini.google.com/app/0123456789abcdef" }; }, async query() { return []; }, async remove() {} },
    },
    CFG, browserSessionTargets, browserTabScopes, postedEvidence, dispatchResults,
    () => null, () => null, async () => {}, (v) => v || "manual", () => "Continue",
    async () => {}, async () => {}, async () => {}, () => configReady,
    async (_u, init) => { postedEvidence.push(JSON.parse(init.body)); return { ok: true, json: async () => ({}) }; },
    () => "http://127.0.0.1:1/actuation", 2000,
    async (payload) => { dispatchResults.push(payload); return { result_settled: true }; },
    async () => null, async () => ({ evidence: { command_accepted: true } }),
    (raw) => `${new URL(raw).origin}/*`, new Set(), () => {},
  );

  await bg.dispatchSetConfig({ type: "h2w_set_config", config: { experimentalGeminiEnabled: false } });
  assert.equal(browserSessionTargets.has(geminiSession), false);
  await bg.handleBrowserActuation({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: `ba_${"7".repeat(16)}`,
    dispatch_id: `bd_${"8".repeat(64)}`,
    operation: "herdr_mcp.browser_dispatch.stop",
    expected_generation: 17,
    params: { provider: "gemini", session_ref: geminiSession },
  });
  assert.equal(postedEvidence[0]?.result?.error, "browser_provider_disabled");

  configReady = new Promise((r) => { resolveConfig = r; });
  for (const [idx, provider] of ["chatgpt", "claude", "grok"].entries()) {
    const res = await Promise.race([
      bg.dispatchBrowserResult({
        type: "h2w_browser_result", dispatch_id: "bd_" + String(idx + 1).repeat(64),
        provider, session_ref: "br_" + String(idx + 1).repeat(64), generation: 17,
        accepted_user_message_ref: `${provider}-u`, assistant_message_ref: `${provider}-a`, assistant_text: "answer",
      }),
      new Promise((r) => setTimeout(() => r({ timedOut: true }), 20)),
    ]);
    assert.equal(res?.ok, true, `${provider} must not wait for configReady`);
  }
  const gemPending = bg.dispatchBrowserResult({
    type: "h2w_browser_result", dispatch_id: "bd_" + "4".repeat(64),
    provider: "gemini", session_ref: geminiSession, generation: 17,
    accepted_user_message_ref: "gemini-u", assistant_message_ref: "gemini-a", assistant_text: "answer",
  });
  resolveConfig();
  const gemRes = await gemPending;
  assert.equal(gemRes.ok, false);
  assert.equal(gemRes.error, "experimental-site-disabled");
});

test("user preserves byte-identical behavior for non-Gemini adapters in wake.js | Given ChatGPT, Claude, Grok, z.ai, DeepSeek, and BaseAdapter | When adapter hooks are checked | Then only Gemini defines isSendButton or submitWake and wake.js never mentions gemini", () => {
  assert.equal(/gemini/i.test(wakeSource), false, "wake.js must remain provider-agnostic");
  for (const file of ["base.js", "injector/chatgpt.js", "injector/claude.js", "injector/grok.js", "injector/zai.js", "injector/deepseek.js"]) {
    const src = readFileSync(new URL(`../extension/content/${file}`, import.meta.url), "utf8");
    assert.equal(/\bisSendButton\s*\(/.test(src), false, `${file} must not define isSendButton`);
    assert.equal(/\bsubmitWake\s*\(/.test(src), false, `${file} must not define submitWake`);
  }
});
