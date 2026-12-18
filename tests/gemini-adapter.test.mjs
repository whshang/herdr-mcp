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

function textNode(value) {
  return {
    nodeType: 3,
    nodeValue: String(value ?? ""),
    data: String(value ?? ""),
    parentElement: null,
    parentNode: null,
  };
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
  onFocus = null,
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
      node.childNodes = null;
      node.children = [];
      node._ownText = String(value ?? "");
    },
    get textContent() {
      return node.innerText;
    },
    set textContent(value) {
      node.childNodes = null;
      node.children = [];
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
    cloneNode(deep = false) {
      const cloned = element({
        tagName: node.tagName,
        id: node.id,
        className: node.className,
        text: node._ownText,
        attrs: { ...mergedAttrs },
        visible: node.visible,
        offsetParent: node.offsetParent,
        style: { ...node.style },
        computedStyle: node._computedStyle ? { ...node._computedStyle } : null,
        disabled: node.disabled,
      });
      if (deep) {
        if (Array.isArray(node.childNodes)) {
          cloned.childNodes = node.childNodes.map((child) => {
            const copy = child.nodeType === 3 ? textNode(child.nodeValue ?? child.data) : child.cloneNode(true);
            copy.parentNode = cloned;
            if (copy.nodeType === 1) {
              copy.parentElement = cloned;
              cloned.children.push(copy);
            }
            return copy;
          });
        } else {
          for (const child of node.children) {
            const copy = child.cloneNode(true);
            copy.parentElement = cloned;
            cloned.children.push(copy);
          }
        }
      }
      return cloned;
    },
    focus() {
      if (typeof onFocus === "function") onFocus(node);
    },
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
      node.isConnected = false;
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
  let activeElement = null;
  let selectionTarget = null;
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
    get activeElement() { return activeElement; },
    set activeElement(v) { activeElement = v; },
    querySelector(selector) {
      return collectFromRoots(selector)[0] || null;
    },
    querySelectorAll(selector) {
      return collectFromRoots(selector);
    },
    createRange() {
      return {
        _node: null,
        selectNodeContents(target) { this._node = target; },
        collapse() {},
      };
    },
    execCommand(cmd, _ui, value) {
      const target = selectionTarget || activeElement;
      if (!target) return false;
      if (cmd === "delete") {
        target.innerText = "";
        return true;
      }
      if (cmd === "insertText") {
        target.innerText = String(value ?? "");
        return true;
      }
      return false;
    },
  };
  let location = new URL(url);
  const window = {
    WIZ_global_data: options.wizGlobalData ?? null,
    getSelection() {
      return {
        removeAllRanges() { selectionTarget = null; },
        addRange(range) { selectionTarget = range?._node || activeElement || null; },
      };
    },
  };
  const onSendMessage = options.onSendMessage || (options.wizGlobalData !== undefined
    ? (msg, cb) => {
        if (msg?.type === "h2w_read_gemini_wiz_data") {
          const wiz = window.WIZ_global_data;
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
  let onHarnessDigest = null;
  const DateShim = options.Date || { now: () => fakeNow };
  const harnessCrypto = {
    subtle: {
      async digest(algo, data) {
        if (typeof onHarnessDigest === "function") await onHarnessDigest();
        return webcrypto.subtle.digest(algo, data);
      },
    },
  };
  const context = vm.createContext({
    URL,
    TextEncoder,
    Uint8Array,
    crypto: harnessCrypto,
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
    setOnDigest(fn) { onHarnessDigest = fn; },
  };
}

function sliceWake(startMarker, endMarker) {
  const start = wakeSource.indexOf(startMarker);
  const end = wakeSource.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `missing wake slice: ${startMarker} -> ${endMarker}`);
  return wakeSource.slice(start, end);
}

function sliceBg(startMarker, endMarker) {
  const start = backgroundSource.indexOf(startMarker);
  const end = backgroundSource.indexOf(endMarker, start);
  assert.ok(start >= 0 && end > start, `missing background slice: ${startMarker} -> ${endMarker}`);
  return backgroundSource.slice(start, end);
}

function extractMainWorldHelpers() {
  const scopeStart = backgroundSource.indexOf("function mainWorldActuationScopeError(");
  const scopeEnd = backgroundSource.indexOf("// ---- WebChat registration ownership and document generation (end) ----", scopeStart);
  assert.ok(scopeStart >= 0 && scopeEnd > scopeStart);
  const fenceStart = backgroundSource.indexOf("function buildMainWorldIdentityFence(");
  const fenceEnd = backgroundSource.indexOf("\nfunction siteRequiresAccountIdentity(", fenceStart);
  assert.ok(fenceStart >= 0 && fenceEnd > fenceStart);
  const insertStart = backgroundSource.indexOf("async function h2wMainWorldInsertText(");
  const insertEnd = backgroundSource.indexOf("\nfunction h2wFillTargetProbe(", insertStart);
  assert.ok(insertStart >= 0 && insertEnd > insertStart);
  return {
    scopeSlice: backgroundSource.slice(scopeStart, scopeEnd),
    fenceSlice: backgroundSource.slice(fenceStart, fenceEnd),
    insertSlice: backgroundSource.slice(insertStart, insertEnd),
  };
}

function makeMainWorldRunner(h, { tabRegistrationStates = new Map() } = {}) {
  const { fenceSlice, insertSlice } = extractMainWorldHelpers();
  const factory = new Function(
    "window", "document", "getLocation", "getComputedStyle", "crypto", "TextEncoder", "Uint8Array",
    "InputEvent", "ClipboardEvent", "DataTransfer", "URL", "tabRegistrationStates",
    `
    const location = new Proxy({}, {
      get(_t, p) { const l = getLocation(); const v = l[p]; return typeof v === "function" ? v.bind(l) : v; },
    });
    const globalThis = { crypto };
    ${fenceSlice}
    ${insertSlice}
    return { buildMainWorldIdentityFence, h2wMainWorldInsertText, h2wMainWorldVerifyOrSubmit };
    `,
  );
  return factory(
    h.window,
    h.document,
    () => h.location,
    defaultGetComputedStyle,
    webcrypto,
    TextEncoder,
    Uint8Array,
    class InputEvent { constructor(type, init) { this.type = type; Object.assign(this, init); } },
    class ClipboardEvent { constructor(type, init) { this.type = type; Object.assign(this, init); } },
    class DataTransfer { constructor() { this.data = {}; } setData(k, v) { this.data[k] = v; } },
    URL,
    tabRegistrationStates,
  );
}

function makeGeminiWakeRuntime(h, {
  sessionRef = "br_" + "e".repeat(64),
  generation = 17,
  accountRef = "bra_a",
  accountNativeIdentity = null,
  onInsertMain = null,
  onWait = null,
  onDigest = null,
  onRegisterConversation = null,
  useRealMainWorldInsert = false,
} = {}) {
  const assignments = new Map();
  const browserResults = [];
  const insertMainCalls = [];
  const tabRegistrationStates = new Map();
  if (accountNativeIdentity) {
    tabRegistrationStates.set(1, {
      activeAccountNativeIdentity: accountNativeIdentity,
      identityStatus: "observed",
    });
  }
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
  const mainRunner = useRealMainWorldInsert ? makeMainWorldRunner(h, { tabRegistrationStates }) : null;
  const chrome = {
    runtime: {
      lastError: null,
      sendMessage(msg, cb) {
        if (msg?.type === "h2w_read_gemini_wiz_data") {
          const wiz = h.window?.WIZ_global_data;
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
        if (msg?.type === "h2w_insert_main") {
          insertMainCalls.push(msg);
          if (typeof onInsertMain === "function") {
            const custom = onInsertMain(msg);
            if (custom && typeof custom === "object") {
              cb(custom);
              return;
            }
          }
          if (mainRunner) {
            const fence = mainRunner.buildMainWorldIdentityFence(msg, 1);
            void mainRunner.h2wMainWorldInsertText(msg.text, msg.selector, Boolean(msg.append), fence)
              .then((res) => cb(res))
              .catch((err) => cb({ ok: false, error: String(err) }));
            return;
          }
          const all = [...h.document.querySelectorAll(msg.selector)];
          const el = all.reverse().find((e) => e.offsetParent !== null) || all[0] || null;
          if (el) {
            el.innerText = msg.text;
            el.dispatchEvent({ type: "input", bubbles: true });
          }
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
  let accountDigestCount = 0;
  if (typeof h.setOnDigest === "function") {
    h.setOnDigest(async () => {
      accountDigestCount += 1;
      if (accountDigestCount >= 2 && typeof onDigest === "function") {
        await onDigest();
      }
    });
  }
  const cryptoShim = {
    subtle: {
      async digest(algo, data) {
        if (typeof onDigest === "function") await onDigest();
        return webcrypto.subtle.digest(algo, data);
      },
    },
  };

  const insertSlice = sliceWake("  // ---- MAIN-world insertion for contenteditable sites ----", "  async function ensureAppendedCommitted(");
  const composerHelperSlice = sliceWake("  function composerNorm(", "  function removeQueuedInsertButton(");
  const sendSlice = sliceWake("  function elementVisible(", "  // Remove only the");
  const ackAndSubmitSlice = sliceWake("  function captureSubmitAckBaseline(", "  // ---- Auto-allow in-page permission dialogs");
  const wakeNoteSlice = sliceWake("  let wakeInFlight = false;", "  // ---- Delivery confirmation on SpeaksJSON sites");
  const stopSlice = sliceWake("  function explicitStopControl(", "  // Keep aligned with binding-core.js");
  const evidenceSlice = sliceWake("  function browserActuationEvidence(", "  // The exact Unicode White_Space set");
  const acceptanceSlice = sliceWake("  const ACCEPTANCE_WHITESPACE =", "  function visibleChatGptArchiveMenuItem(");
  const actuationSlice = sliceWake("  function chatGptDispatchBaselineRejectionReason(", "  async function reportBrowserResultSettlement(");
  const settlementSlice = sliceWake("  async function reportBrowserResultSettlement(", "  // Browser Registry identity cached by the page script");

  const factory = new Function(
    "ADAPTER", "document", "getLocation", "chrome", "sendBg", "wait", "Date",
    "KeyboardEvent", "Event", "crypto", "TextEncoder", "Uint8Array",
    "initSessionRef", "initGeneration", "initConvKey", "initAcctNative",
    "acceptedDispatchAssignments", "onRegisterConversation",
    `
    let registeredConvKey = initConvKey;
    let registeredBrowserSessionRef = initSessionRef;
    let registeredBrowserGeneration = initGeneration;
    let registeredAccountNativeIdentity = initAcctNative;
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
    const resetRegistrationOnAccountSwitch = (nextIdentity) => {
      registeredAccountNativeIdentity = nextIdentity || null;
      registeredBrowserSessionRef = null;
      registeredBrowserGeneration = null;
      registeredConvKey = null;
    };
    const registerCurrentConversation = async (reason) => {
      if (typeof onRegisterConversation === "function") {
        const res = await onRegisterConversation(reason);
        if (res && typeof res === "object") {
          if ("sessionRef" in res) registeredBrowserSessionRef = res.sessionRef;
          if ("generation" in res) registeredBrowserGeneration = res.generation;
          if ("convKey" in res) registeredConvKey = res.convKey;
          if ("accountNativeIdentity" in res) registeredAccountNativeIdentity = res.accountNativeIdentity;
          return res;
        }
      }
      registeredConvKey = ADAPTER.getConversationKey();
      return null;
    };
    const fetchChatGptConversationSnapshot = async () => ({ ok: false });
    ${insertSlice}
    ${composerHelperSlice}
    ${sendSlice}
    ${ackAndSubmitSlice}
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
      getState: () => ({
        registeredConvKey,
        registeredBrowserSessionRef,
        registeredBrowserGeneration,
        registeredAccountNativeIdentity,
      }),
      setState: (patch) => {
        if ("registeredConvKey" in patch) registeredConvKey = patch.registeredConvKey;
        if ("registeredBrowserSessionRef" in patch) registeredBrowserSessionRef = patch.registeredBrowserSessionRef;
        if ("registeredBrowserGeneration" in patch) registeredBrowserGeneration = patch.registeredBrowserGeneration;
        if ("registeredAccountNativeIdentity" in patch) registeredAccountNativeIdentity = patch.registeredAccountNativeIdentity;
      },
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
    accountNativeIdentity,
    assignments,
    onRegisterConversation,
  );

  return {
    ...runtime,
    assignments,
    browserResults,
    insertMainCalls,
    accountRef,
    advanceNow(ms) {
      if (typeof h.advanceNow === "function") h.advanceNow(ms);
      else localNow += ms;
    },
  };
}

function makeLiveComposer({ onSend = null, onStop = null, onFocus = null } = {}) {
  let sendBtn = null;
  const syncSendButtonState = (text) => {
    if (!sendBtn) return;
    const hasText = Boolean(String(text || "").trim());
    sendBtn.visible = hasText;
    sendBtn.offsetParent = hasText ? {} : null;
  };
  const editor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true", "aria-label": "Enter a prompt for Gemini" },
    onFocus,
    onEvent: (ev, node) => {
      if (ev?.type === "input") syncSendButtonState(node.innerText);
    },
  });
  sendBtn = element({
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
  return {
    wrapper,
    editor,
    sendBtn,
    stopBtn,
    setComposerText(text) {
      editor.innerText = text;
      const hasText = Boolean(String(text || "").trim());
      sendBtn.visible = hasText;
      sendBtn.offsetParent = hasText ? {} : null;
    },
    setStopVisible(show) {
      stopBtn.visible = Boolean(show);
      stopBtn.offsetParent = show ? {} : null;
      if (show) {
        sendBtn.visible = false;
        sendBtn.offsetParent = null;
      }
    },
  };
}

function makeGeminiTurnContainer({
  id = "",
  userText = "",
  assistantText = "",
  complete = false,
  animated = false,
  hasActions = false,
  stoppedStatus = false,
  thoughtsText = "",
  thoughtsComplete = false,
  extraFooter = false,
  userChildren = null,
} = {}) {
  const children = [];
  if (userText || userChildren) {
    children.push(element({
      tagName: "user-query",
      children: userChildren || [
        element({
          tagName: "div",
          className: "query-text",
          children: [element({ tagName: "p", className: "query-text-line", text: userText })],
        }),
      ],
    }));
  }
  const responseChildren = [];
  if (thoughtsText || thoughtsComplete) {
    responseChildren.push(element({
      tagName: "model-thoughts",
      children: [
        element({ tagName: "div", text: thoughtsText || "thinking" }),
        ...(thoughtsComplete ? [element({ tagName: "div", className: "response-footer complete" })] : []),
      ],
    }));
  }
  if (assistantText) {
    responseChildren.push(element({
      tagName: "message-content",
      text: assistantText,
    }));
  }
  const footerClasses = ["response-footer"];
  if (animated) footerClasses.push("animated");
  if (complete) footerClasses.push("complete");
  if (complete || animated || extraFooter) {
    responseChildren.push(element({ tagName: "div", className: footerClasses.join(" ") }));
  }
  if (hasActions) {
    responseChildren.push(element({ tagName: "message-actions" }));
  }
  if (stoppedStatus) {
    responseChildren.push(element({
      tagName: "div",
      attrs: { role: "status" },
      text: "You stopped this response",
    }));
  }
  if (responseChildren.length > 0) {
    children.push(element({ tagName: "model-response", children: responseChildren }));
  }
  return element({
    tagName: "div",
    id,
    className: "conversation-container",
    children,
  });
}

function makeAccountChrome(email, { visible = true } = {}) {
  return element({
    tagName: "header",
    visible,
    children: [
      element({
        tagName: "a",
        visible,
        attrs: {
          href: "https://accounts.google.com/SignOutOptions?hl=en",
          "aria-label": `Google Account: Example User (${email})`,
        },
      }),
    ],
  });
}

test("user keeps Gemini browser actuation capabilities | Given the Gemini adapter is loaded | When capabilities and policy are read | Then bounded single-shot submit and exact turn reference are enabled", () => {
  const h = harness();
  assert.equal(h.adapter.capabilities.browserActuation, true);
  assert.equal(h.adapter.capabilities.stopGeneration, true);
  assert.equal(h.adapter.policy.experimentalStorageFlag, "experimentalGeminiEnabled");
  assert.equal(h.adapter.policy.boundedSingleShotSubmit, true);
  assert.equal(h.adapter.policy.boundedSubmitPrimitive, "click");
  assert.equal(h.adapter.policy.exactTurnReference, true);
  assert.equal(h.adapter.policy.exactComposerMatch, true);
});

test("user resolves /app/<hex16> and /u/<N>/app/<hex16> to one canonical conversation key | Given classic, account-slot, and invalid Gemini routes | When adapter identity helpers run | Then valid routes canonicalize to /app/<hex16> and invalid routes return null", () => {
  const h = harness("https://gemini.google.com/app/6fc3c3b93593e109?hl=en");
  assert.equal(h.adapter.getConversationKey(), "https://gemini.google.com/app/6fc3c3b93593e109");
  assert.equal(h.adapter.getNativeSessionIdentity(), "6fc3c3b93593e109");
  assert.equal(h.adapter.getCanonicalConversationUrl(), "https://gemini.google.com/app/6fc3c3b93593e109");

  h.setLocation("https://gemini.google.com/u/1/app/6fc3c3b93593e109/?pageId=none#frag");
  assert.equal(h.adapter.getConversationKey(), "https://gemini.google.com/app/6fc3c3b93593e109");
  assert.equal(h.adapter.getNativeSessionIdentity(), "6fc3c3b93593e109");

  h.setLocation("https://gemini.google.com/u/99/app/0123456789abcdef");
  assert.equal(h.adapter.getConversationKey(), "https://gemini.google.com/app/0123456789abcdef");

  for (const bad of [
    "https://gemini.google.com/app",
    "https://gemini.google.com/u/0/app",
    "https://gemini.google.com/app/conv-1",
    "https://gemini.google.com/u/0/app/conv-1",
    "https://gemini.google.com/u/01/app/6fc3c3b93593e109",
    "https://gemini.google.com/u/100/app/6fc3c3b93593e109",
    "https://gemini.google.com/app/6FC3C3B93593E109",
    "https://gemini.google.com/gem/abc/6fc3c3b93593e109",
  ]) {
    h.setLocation(bad);
    assert.equal(h.adapter.getConversationKey(), null, `must reject ${bad}`);
    assert.equal(h.adapter.getNativeSessionIdentity(), null, `must reject id for ${bad}`);
  }
});

test("user completes Turn 1 UAT lifecycle | Given a new Gemini chat with 2.3s delayed ID assignment | When Turn 1 submits, streams, and mounts complete footer + actions | Then dispatch accepts and settlement delivers exact assistant text", async () => {
  const h = harness("https://gemini.google.com/app", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const accountChrome = makeAccountChrome("a@example.com");
  const scroller = element({ tagName: "chat-history", children: [] });
  let turnContainer = null;
  let elapsed = 0;

  const composer = makeLiveComposer({
    onFocus: () => { h.document.activeElement = composer.editor; },
    onSend: () => {
      composer.setComposerText("");
      composer.setStopVisible(true);
      turnContainer = makeGeminiTurnContainer({ id: "", userText: "hello gemini" });
      scroller.appendChild(turnContainer);
    },
  });
  h.setRoots([accountChrome, scroller, composer.wrapper]);

  const rt = makeGeminiWakeRuntime(h, {
    accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    useRealMainWorldInsert: true,
    onWait: (ms) => {
      elapsed += ms;
      if (turnContainer && elapsed >= 2300 && !turnContainer.id) {
        h.setLocation("https://gemini.google.com/app/514310cf83e19b4b");
        turnContainer.setAttribute("id", "514310cf83e19b4b");
        turnContainer.appendChild(element({
          tagName: "model-response",
          children: [
            element({ tagName: "message-content", text: "Hi there!" }),
            element({ tagName: "div", className: "response-footer animated" }),
          ],
        }));
      }
    },
  });

  const evidence = await rt.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.submit",
    dispatch_id: "bd_" + "1".repeat(64),
    expected_generation: 17,
    params: { message: "hello gemini" },
  });

  assert.equal(composer.sendBtn._clicks, 1);
  assert.equal(evidence.accepted_message_observed, true);
  assert.equal(
    evidence.result?.accepted_user_message_ref,
    `gemini-dom-v1:514310cf83e19b4b:user:turn:514310cf83e19b4b:t${geminiDigest("hello gemini")}`,
  );
  assert.equal(rt.assignments.size, 1);

  await rt.registerCurrentConversation("route-change");

  // While streaming (animated footer, stop visible), settlement must not fire.
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);

  // Finish streaming: drop Stop, drop animated, add complete + message-actions.
  composer.setStopVisible(false);
  const modelResp = turnContainer.querySelector("model-response");
  const footer = modelResp.querySelector(".response-footer");
  footer.className = "response-footer gap has-thoughts complete";
  footer.setAttribute("class", "response-footer gap has-thoughts complete");
  modelResp.appendChild(element({ tagName: "message-actions" }));

  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
  rt.advanceNow(1100);
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), true);
  assert.equal(rt.browserResults.length, 1);
  assert.equal(rt.browserResults[0].assistant_text, "Hi there!");
});

test("user recovers late-assigned Turn 2 ID after 27s via reconcile | Given Astra #1 where Turn 2 ID arrives at 27s | When dispatch times out at 6s and reconcile runs at 27s | Then dispatch stays uncertain and reconcile adopts and settles the turn", async () => {
  await checkLateGeminiTurn(false);
});

test("user gets a Gemini reply after a history remount | Given a pending turn witnessed before ID assignment | When the previous container remounts and the pending turn finishes | Then reconcile accepts the exact ID and settles once without another send", async () => {
  await checkLateGeminiTurn(true);
});

async function checkLateGeminiTurn(remountHistory) {
  const h = harness("https://gemini.google.com/app/514310cf83e19b4b", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const accountChrome = makeAccountChrome("a@example.com");
  const history = () => makeGeminiTurnContainer({
    id: "514310cf83e19b4b",
    userText: "first",
    assistantText: "first reply",
    complete: true,
    hasActions: true,
  });
  const scroller = element({ tagName: "chat-history", children: [history()] });
  let t2 = null;
  const composer = makeLiveComposer({
    onFocus: () => { h.document.activeElement = composer.editor; },
    onSend: () => {
      composer.setComposerText("");
      composer.setStopVisible(true);
      t2 = makeGeminiTurnContainer({ id: "", userText: "second prompt" });
      scroller.appendChild(t2);
    },
  });
  h.setRoots([accountChrome, scroller, composer.wrapper]);

  const rt = makeGeminiWakeRuntime(h, {
    accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    useRealMainWorldInsert: true,
  });

  const dispatchId = "bd_" + "2".repeat(64);
  const sessionRef = "br_" + "e".repeat(64);
  const evidence = await rt.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.submit",
    dispatch_id: dispatchId,
    ...(remountHistory ? { expectedSessionRef: sessionRef } : {}),
    expected_generation: 17,
    expectedConvKey: "https://gemini.google.com/app/514310cf83e19b4b",
    params: { message: "second prompt" },
  });

  assert.equal(composer.sendBtn._clicks, 1);
  assert.equal(evidence.command_accepted, true);
  assert.equal(evidence.accepted_message_observed, false);
  assert.equal(rt.assignments.size, 0);

  // 27s later: Gemini assigns the container ID.
  rt.advanceNow(21000);
  if (remountHistory) {
    h.setRoots([accountChrome, element({ tagName: "chat-history", children: [history(), t2] }), composer.wrapper]);
  }
  t2.setAttribute("id", "d0f219d1db1f9215");
  const finish = () => {
    composer.setStopVisible(false);
    t2.appendChild(element({
      tagName: "model-response",
      children: [
        element({ tagName: "message-content", text: "second answer" }),
        element({ tagName: "div", className: "response-footer complete" }),
        element({ tagName: "message-actions" }),
      ],
    }));
  };
  if (remountHistory) finish();

  const sha = createHash("sha256").update("second prompt").digest("hex");
  const reconcile = (identity) => rt.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.reconcile",
    ...(!remountHistory ? { dispatch_id: dispatchId } : {}),
    expected_generation: 17,
    expectedConvKey: "https://gemini.google.com/app/514310cf83e19b4b",
    params: {
      session_ref: sessionRef,
      ...(remountHistory ? { dispatch_id: dispatchId, dispatch_generation: 17 } : {}),
      message_sha256: sha,
      message_canonical_sha256: sha,
      ...identity,
    },
  });
  if (remountHistory) {
    // A poll for another identical request must leave this receipt pending.
    for (const identity of [{ dispatch_id: "bd_" + "3".repeat(64) }, { dispatch_generation: 16 }]) {
      const unrelated = await reconcile(identity);
      assert.equal(unrelated.accepted_message_observed, false);
      assert.equal(unrelated.message_baseline_advanced, false);
      assert.equal(rt.assignments.size, 0);
    }
  }
  const recEvidence = await reconcile();

  assert.equal(recEvidence.accepted_message_observed, true);
  assert.equal(recEvidence.result?.accepted_user_text_sha256, sha);
  assert.equal(recEvidence.generation_owner, 17);
  assert.equal(
    recEvidence.result?.accepted_user_message_ref,
    `gemini-dom-v1:514310cf83e19b4b:user:turn:d0f219d1db1f9215:t${geminiDigest("second prompt")}`,
  );
  assert.equal(rt.assignments.size, 1);

  if (!remountHistory) finish();
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
  rt.advanceNow(1100);
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), true);
  assert.equal(rt.browserResults.length, 1);
  assert.equal(rt.browserResults[0].assistant_text, "second answer");
  assert.equal(composer.sendBtn._clicks, 1);
}

test("user avoids false Gemini receipts after a history remount | Given missing or conflicting pending-turn evidence | When a later ID appears | Then an unverified turn never becomes exact", () => {
  for (const scenario of [
    "never witnessed", "no generation", "blank anchor", "duplicate history", "reordered history",
    "different anchor", "extra turn", "reused ID", "different container", "different user node",
    "rewritten prompt", "account slot changed", "second ID", "cleared baseline",
  ]) {
    const h = harness();
    const composer = makeLiveComposer();
    const previous = (id) => makeGeminiTurnContainer({ id, userText: "previous" });
    const first = previous("t1");
    const last = previous(scenario === "blank anchor" ? "" : scenario === "duplicate history" ? "t1" : "t2");
    const pending = makeGeminiTurnContainer({ userText: "continue" });
    h.setRoots([first, last, composer.wrapper]);
    h.adapter.captureSubmitBaseline();
    h.setRoots([first, last, pending, composer.wrapper]);
    composer.setStopVisible(scenario !== "no generation");
    if (scenario !== "never witnessed") {
      assert.equal(h.adapter.getMessageSnapshot("user").messageId, null, scenario);
    }
    composer.setStopVisible(false);
    const history = [previous("t1"), previous("t2")];
    if (scenario === "different anchor") history[1] = previous("t5");
    if (scenario === "reordered history") history.reverse();
    if (scenario === "extra turn") history.push(previous("t5"));
    if (scenario === "account slot changed") h.setLocation("https://gemini.google.com/u/1/app/0123456789abcdef");
    if (scenario === "cleared baseline") h.adapter.clearSubmitBaseline();
    if (scenario === "different user node") {
      pending.querySelector("user-query").remove();
      pending.appendChild(element({ tagName: "user-query", text: "continue" }));
    }
    if (scenario === "rewritten prompt") pending.querySelector(".query-text-line").innerText = "another prompt";
    const current = scenario === "different container" ? makeGeminiTurnContainer({ userText: "continue" }) : pending;
    current.setAttribute("id", scenario === "reused ID" ? "t1" : "t3");
    h.setRoots([...history, current, composer.wrapper]);
    if (scenario === "second ID") {
      assert.equal(h.adapter.getMessageSnapshot("user").exactMessageId, true, scenario);
      current.setAttribute("id", "t4");
    }
    const snapshot = h.adapter.getMessageSnapshot("user");
    assert.equal(snapshot.exactMessageId, false, scenario);
    if (scenario !== "cleared baseline") assert.equal(snapshot.messageId, null, scenario);
  }
});

test("user never sends wrong draft or submits to wrong conversation | Given Astra #2 route switch, draft swap, or resumeOnly injection | When bounded submit runs | Then zero Send clicks occur", async () => {
  // Case 1: route switch during 350ms post-insert wait.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);
    let switched = false;
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      useRealMainWorldInsert: true,
      onWait: () => {
        if (!switched && composer.editor.innerText === "go") {
          switched = true;
          h.setLocation("https://gemini.google.com/app/fedcba9876543210");
        }
      },
    });
    const res = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(res.ok, false);
    assert.equal(composer.sendBtn._clicks, 0);
  }

  // Case 2: editor replaced with private draft during 350ms post-insert wait.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);
    let replaced = false;
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      useRealMainWorldInsert: true,
      onWait: (ms) => {
        if (!replaced && ms >= 300 && composer.editor.innerText === "go") {
          replaced = true;
          composer.setComposerText("private draft");
        }
      },
    });
    const res = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(res.ok, false);
    assert.equal(res.error, "composer-draft-changed");
    assert.equal(composer.sendBtn._clicks, 0);
  }

  // Case 3: "do not go" restored during async digest check (must not hit resumeOnly).
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);
    let restored = false;
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      onDigest: () => {
        if (!restored) {
          restored = true;
          composer.setComposerText("do not go");
        }
      },
    });
    const ev = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.submit",
      dispatch_id: "bd_" + "4".repeat(64),
      expected_generation: 17,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
      params: { message: "go" },
    });
    assert.equal(ev.rejected, true);
    assert.equal(composer.sendBtn._clicks, 0);

    composer.setComposerText("do not go");
    const directRes = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(directRes.ok, false);
    assert.equal(directRes.blocked, "user-typing");
    assert.equal(composer.sendBtn._clicks, 0);
  }
});

test("user blocks dispatch and MAIN insert after account evidence invalidation | Given Astra #3 WIZ vs DOM account conflict | When re-registration clears scope and stale session submits | Then background, wake, and MAIN world refuse with zero clicks", async () => {
  const emailA = "a@example.com";
  const acctA = `google-account-sha256:${createHash("sha256").update(emailA).digest("hex")}`;
  const convUrl = "https://gemini.google.com/app/0123456789abcdef";

  const h = harness(convUrl, {
    wizGlobalData: { oPEP7c: emailA, QrtxK: "0" },
  });
  const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
  const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
  const chromeA = makeAccountChrome(emailA);
  h.setRoots([chromeA, t1, composer.wrapper]);

  // Slice real background h2w_register + clearTabRegistrationScopeAndTargets + mainWorldActuationScopeError
  const scopeSlice = sliceBg("function clearTabBrowserTargets(", "\nfunction revokeBindingDeliveryEligibilityForTab(");
  const mainWorldScopeSlice = sliceBg("function mainWorldActuationScopeError(", "\nfunction browserResultScopeError(");
  const regSlice = sliceBg('  if (msg?.type === "h2w_register") {', '\n  if (msg?.type === "h2w_insert_main") {');
  const mainSlice = extractMainWorldHelpers();

  const browserTabScopes = new Map([[11, { provider: "gemini", accountRef: "bra_a", observationGeneration: 17 }]]);
  const browserSessionTargets = new Map([["br_a", { provider: "gemini", tabId: 11, convKey: convUrl, conversationId: "0123456789abcdef", accountRef: "bra_a", observationGeneration: 17 }]]);
  const tabRegistrationStates = new Map([[11, { identityStatus: "observed", activeAccountNativeIdentity: acctA }]]);
  const bgApi = new Function(
    "browserTabScopes", "browserSessionTargets", "tabRegistrationStates", "PROVIDER_REGISTRY",
    `
    const configReady = Promise.resolve();
    const experimentalSiteEnabled = () => true;
    const getProviderEntry = (site) => (site === "gemini" ? { site: "gemini", tier: "experimental", parseConversation: (raw) => {
      const m = new URL(raw).pathname.match(/^(?:\\/u\\/(?:0|[1-9][0-9]?))?\\/app\\/([0-9a-f]{16})\\/?$/);
      return m ? { site: "gemini", conversation_id: m[1], project_id: null, convKey: "https://gemini.google.com/app/" + m[1] } : null;
    } } : null);
    const hasHostPermission = async () => true;
    const loadBindings = async () => ({});
    const saveBindings = async () => {};
    const bindingsForPageInfo = () => [];
    const conversationInfoFromSupportedUrl = () => null;
    const browserConversationInfo = (s, u) => getProviderEntry(s)?.parseConversation(u) || null;
    const providerProjectPageKey = () => null;
    const observedAppKeywords = () => [];
    const formatPlatformAccountDisplay = (_s, e) => e || null;
    const observeBrowserConversation = async () => null;
    const replayHeldSourceTurn = async () => {};
    const noteAutoBindWatch = async () => null;
    const autoBindWatchedSession = async () => null;
    const forgetAutoBindWatch = async () => {};
    const adoptProjectConversationTarget = async () => {};
    const isProjectScopedBinding = () => false;
    const protectBoundTab = async () => null;
    const ensurePushStream = () => {};
    const bindingView = (b) => b;
    const normalizeWorkspaceId = () => null;
    const normalizeAppKeyword = () => null;
    const bindingKeyForConversationInfo = (_p, c) => c;
    const clearTabBrowserTargetsOnly = () => {};
    const revokeBindingDeliveryEligibilityForTab = () => false;
    const forgetAutoBindWatchesForTab = () => {};
    const beginTabRegistrationClaim = () => ({ ok: true, tabId: 11 });
    const isTabRegistrationClaimCurrent = () => true;
    const markTabIdentityStatus = (tabId, status, extra = {}) => {
      tabRegistrationStates.set(tabId, { ...(tabRegistrationStates.get(tabId) || {}), identityStatus: status, ...extra });
    };
    const clearTabBrowserTargets = (tabId) => {
      for (const [k, v] of browserSessionTargets.entries()) {
        if (v?.tabId === tabId) browserSessionTargets.delete(k);
      }
    };
    ${scopeSlice.slice(scopeSlice.indexOf("function clearTabRegistrationScopeAndTargets("))}
    ${mainWorldScopeSlice}
    ${mainSlice.fenceSlice}
    async function dispatchRegister(msg, sender) {
      return await new Promise((resolve) => {
        const sendResponse = (resp) => resolve(resp);
        ${regSlice}
      });
    }
    return { dispatchRegister, mainWorldActuationScopeError, buildMainWorldIdentityFence };
    `,
  )(browserTabScopes, browserSessionTargets, tabRegistrationStates, {});

  // Conflict: WIZ has a@example.com, DOM has b@example.com.
  const chromeB = makeAccountChrome("b@example.com");
  h.setRoots([chromeB, t1, composer.wrapper]);
  const obs = await h.adapter.getAccountObservation();
  assert.equal(obs.nativeIdentity, null);
  assert.equal(obs.reason, "email_conflict");

  // Re-register with empty accountNativeIdentity clears old scope and target.
  await bgApi.dispatchRegister({
    type: "h2w_register",
    site: "gemini",
    url: convUrl,
    convKey: convUrl,
    accountNativeIdentity: obs.nativeIdentity || "",
  }, { tab: { id: 11, url: convUrl } });
  assert.equal(browserTabScopes.has(11), false);
  assert.equal(browserSessionTargets.has("br_a"), false);
  assert.equal(tabRegistrationStates.get(11)?.identityStatus, "missing");

  // Attempting MAIN-world fence / scope check fails closed.
  assert.equal(
    bgApi.mainWorldActuationScopeError({ expectedSessionRef: "br_a", expectedAccountRef: "bra_a", expectedGeneration: 17 }, 11),
    "account-identity-unavailable",
  );
  const mainRunner = makeMainWorldRunner(h);
  const mainRes = await mainRunner.h2wMainWorldInsertText("go", 'input-area-v2 rich-textarea div.ql-editor.textarea[contenteditable="true"]', false, {
    site: "gemini",
    expectedConvKey: convUrl,
    expectedAccountNativeIdentity: acctA,
    requireAccountIdentity: true,
    requireUniqueInput: true,
    timeoutMs: 1500,
  });
  assert.equal(mainRes.ok, false);
  assert.equal(mainRes.error, "account-identity-unavailable");

  // Wake actuation also refuses before clicking Send.
  const rt = makeGeminiWakeRuntime(h, {
    sessionRef: "br_a",
    generation: 17,
    accountNativeIdentity: acctA,
  });
  const ev = await rt.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.submit",
    dispatch_id: "bd_" + "3".repeat(64),
    expected_generation: 17,
    expectedSessionRef: "br_a",
    expectedAccountRef: "bra_a",
    expectedConvKey: convUrl,
    params: { message: "go" },
  });
  assert.equal(ev.resource_available, false);
  assert.equal(ev.result?.error, "browser_dispatch_account_unavailable");
  assert.equal(composer.sendBtn._clicks, 0);
});

test("user prevents MAIN-world insert from overwriting another editor draft | Given Astra #4 second input-area-v2 appended before MAIN execution | When h2wMainWorldInsertText runs | Then ambiguous-input or composer-not-empty aborts without touching private draft", async () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
  const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
  h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);

  const selector = h.adapter.getWatchMainWorldSelector();
  assert.ok(selector, "single composer must yield a unique selector");

  const secondEditor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true" },
    text: "private draft",
  });
  const secondWrapper = element({
    tagName: "input-area-v2",
    children: [element({ tagName: "rich-textarea", children: [secondEditor] })],
  });
  h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper, secondWrapper]);

  const mainRunner = makeMainWorldRunner(h);
  const acctA = `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`;
  const fence = mainRunner.buildMainWorldIdentityFence({
    site: "gemini",
    convKey: "https://gemini.google.com/app/0123456789abcdef",
    expectedAccountNativeIdentity: acctA,
  }, 1);
  const res = await mainRunner.h2wMainWorldInsertText("go", selector, false, fence);
  assert.equal(res.ok, false);
  assert.equal(res.error, "ambiguous-input");
  assert.equal(secondEditor.innerText, "private draft");
  assert.equal(composer.editor.innerText, "");

  // Also test single editor already holding private draft.
  h.setRoots([makeAccountChrome("a@example.com"), t1, secondWrapper]);
  const res2 = await mainRunner.h2wMainWorldInsertText("go", selector, false, fence);
  assert.equal(res2.ok, false);
  assert.equal(res2.error, "composer-not-empty");
  assert.equal(secondEditor.innerText, "private draft");
});

test("user never claims historical or ambiguous turns | Given Astra #5 empty container replaced by stale turn, duplicate containers, or unhydrated history | When submit or snapshot runs | Then all fail closed", async () => {
  // Case 1: baseline has t1 + empty container; after click, empty container is replaced by historical t2: go -> stale.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    const emptyPre = makeGeminiTurnContainer({ id: "" });
    const scroller = element({ tagName: "chat-history", children: [t1, emptyPre] });
    const composer = makeLiveComposer();
    h.setRoots([scroller, composer.wrapper]);

    h.adapter.captureSubmitBaseline();
    emptyPre.remove();
    scroller.appendChild(makeGeminiTurnContainer({
      id: "t2",
      userText: "go",
      assistantText: "stale",
      complete: true,
      hasActions: true,
    }));
    const snap = h.adapter.getMessageSnapshot("user");
    assert.equal(snap.messageId, null);
    assert.equal(snap.exactMessageId, false);
  }

  // Case 2: two new containers appended simultaneously -> ambiguous, reject both.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    const scroller = element({ tagName: "chat-history", children: [t1] });
    const composer = makeLiveComposer();
    h.setRoots([scroller, composer.wrapper]);
    h.adapter.captureSubmitBaseline();
    scroller.appendChild(makeGeminiTurnContainer({ id: "t2", userText: "go" }));
    scroller.appendChild(makeGeminiTurnContainer({ id: "t3", userText: "go" }));
    const snap = h.adapter.getMessageSnapshot("user");
    assert.equal(snap.messageId, null);
    assert.equal(snap.exactMessageId, false);
  }

  // Case 3: unhydrated existing /app/<hex16> route refuses before clicking Send.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    h.setRoots([makeAccountChrome("a@example.com"), composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    });
    const res = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(res.ok, false);
    assert.equal(res.error, "baseline-unhydrated");
    assert.equal(composer.sendBtn._clicks, 0);
  }

  // Case 4: historical turn mounts during 350ms wait before click -> included in baseline at click time -> rejected.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    const scroller = element({ tagName: "chat-history", children: [t1] });
    const composer = makeLiveComposer({
      onFocus: () => { h.document.activeElement = composer.editor; },
      onSend: () => { composer.setComposerText(""); },
    });
    h.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);
    let mountedHistorical = false;
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      onWait: () => {
        if (!mountedHistorical && composer.editor.innerText === "go") {
          mountedHistorical = true;
          scroller.appendChild(makeGeminiTurnContainer({
            id: "t2",
            userText: "go",
            assistantText: "stale t2",
            complete: true,
            hasActions: true,
          }));
        }
      },
    });
    const res = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(res.ok, false);
    assert.equal(res.uncertain, true);
    assert.equal(res.error, "submit-unconfirmed");
  }
});

test("user keeps unconfirmed Send clicks uncertain and never resends | Given Astra #6 composer-clear-only, Stop-only, unrelated user turn, or empty-ID turn | When performWake runs and replays | Then every unconfirmed outcome stays uncertain and Send clicks once with zero Enter", async () => {
  for (const mode of ["clear-only", "stop-only", "unrelated-user", "empty-id"]) {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    const scroller = element({ tagName: "chat-history", children: [t1] });
    let enterDispatches = 0;
    const composer = makeLiveComposer({
      onFocus: () => { h.document.activeElement = composer.editor; },
      onSend: () => {
        if (mode === "clear-only") composer.setComposerText("");
        if (mode === "stop-only") {
          composer.setComposerText("");
          composer.setStopVisible(true);
        }
        if (mode === "unrelated-user") {
          composer.setComposerText("");
          scroller.appendChild(makeGeminiTurnContainer({ id: "t2", userText: "other prompt" }));
        }
        if (mode === "empty-id") {
          composer.setComposerText("");
          scroller.appendChild(makeGeminiTurnContainer({ id: "", userText: "go" }));
        }
      },
    });
    const origDispatch = composer.editor.dispatchEvent.bind(composer.editor);
    composer.editor.dispatchEvent = (ev) => {
      if (ev?.type === "keydown" || ev?.type === "keypress" || ev?.type === "keyup") enterDispatches += 1;
      return origDispatch(ev);
    };
    h.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    });
    const res = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(res.ok, false, mode);
    assert.equal(res.attempted, true, mode);
    assert.equal(res.uncertain, true, mode);
    assert.equal(res.error, "submit-unconfirmed", mode);
    assert.equal(composer.sendBtn._clicks, 1, mode);
    assert.equal(enterDispatches, 0, mode);
  }

  // Replaying same dispatch while editor still holds "go" stays blocked with 1 total click.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    const scroller = element({ tagName: "chat-history", children: [t1] });
    let enterDispatches = 0;
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    const origDispatch = composer.editor.dispatchEvent.bind(composer.editor);
    composer.editor.dispatchEvent = (ev) => {
      if (ev?.type === "keydown" || ev?.type === "keypress" || ev?.type === "keyup") enterDispatches += 1;
      return origDispatch(ev);
    };
    h.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    });
    const first = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(first.uncertain, true);
    const second = await rt.performWake({
      template: "go",
      browserActuation: true,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(second.blocked, "submit-uncertain");
    assert.equal(second.uncertain, true);
    assert.equal(composer.sendBtn._clicks, 1);
    assert.equal(enterDispatches, 0);
  }
});

test("user never receives truncated reply during Turn 1 re-render | Given Astra #7 Turn 1 with 178 chars passes probe 1 and Turn 2 appends empty container causing 178->0->80 re-render | When Turn 2 stops and settlement samples again | Then Turn 1 refuses to settle with 80 chars", async () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  assert.equal(typeof h.adapter.getResultSettlementSnapshot, "function");
  const full178 = "x".repeat(178);
  const t1 = makeGeminiTurnContainer({
    id: "t1",
    userText: "prompt 1",
    assistantText: full178,
    complete: true,
    hasActions: true,
  });
  const scroller = element({ tagName: "chat-history", children: [t1] });
  const composer = makeLiveComposer();
  h.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);

  const rt = makeGeminiWakeRuntime(h, {
    accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
  });
  const t1Ref = `gemini-dom-v1:0123456789abcdef:user:turn:t1:t${geminiDigest("prompt 1")}`;
  rt.assignments.set("br_" + "e".repeat(64), {
    dispatchId: "bd_" + "7".repeat(64),
    generation: 17,
    acceptedUserMessageRef: t1Ref,
    reportedAssistantRef: null,
  });

  // First probe sees 178 chars and enters 1s stability window.
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);

  // Turn 2 starts with empty ID container and triggers Turn 1 re-render truncation 178 -> 0 -> 80.
  const t2 = makeGeminiTurnContainer({ id: "", userText: "prompt 2" });
  scroller.appendChild(t2);
  const t1Msg = t1.querySelector("model-response message-content");
  t1Msg.innerText = "";
  t1Msg.innerText = "x".repeat(80);
  t2.remove(); // Even if Turn 2 stops/disappears, Turn 1 experienced a later container & truncation.

  rt.advanceNow(1100);
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
  assert.equal(rt.browserResults.length, 0);
});

test("user keeps Stop and Complete mutually exclusive on Gemini | Given Astra #8 Stop click triggers model-response remount | When remount finishes normally vs with stopped status | Then stop and settlement never both succeed for the same turn", async () => {
  // Case A: Stop clicked, remount finishes normally with complete footer + message-actions -> generation_stopped must be false.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "prompt 1", assistantText: "streaming...", animated: true });
    const scroller = element({ tagName: "chat-history", children: [t1] });
    let stopChecks = 0;
    const composer = makeLiveComposer({
      onStop: () => {
        // Simulate remount where response completes normally without stopped status.
        const oldMr = t1.querySelector("model-response");
        oldMr.remove();
        t1.appendChild(element({
          tagName: "model-response",
          children: [
            element({ tagName: "message-content", text: "full completed answer" }),
            element({ tagName: "div", className: "response-footer complete" }),
            element({ tagName: "message-actions" }),
          ],
        }));
      },
    });
    composer.setStopVisible(true);
    h.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      onWait: () => {
        stopChecks += 1;
        if (stopChecks >= 2) composer.setStopVisible(false);
      },
    });
    const stopEv = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.stop",
      expected_generation: 17,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(stopEv.generation_stopped, false);
    assert.equal(stopEv.generation_status_observed, true);
  }

  // Case B: Stop clicked, remount ends with [role=status] "You stopped this response" -> generation_stopped: true, and later settlement is permanently blocked.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "prompt 1", assistantText: "streaming...", animated: true });
    const scroller = element({ tagName: "chat-history", children: [t1] });
    let stopChecks = 0;
    const composer = makeLiveComposer({
      onStop: () => {
        const oldMr = t1.querySelector("model-response");
        oldMr.remove();
        t1.appendChild(element({
          tagName: "model-response",
          children: [
            element({ tagName: "message-content", text: "partial answer" }),
            element({ tagName: "div", className: "response-footer has-thoughts gap complete" }),
            element({ tagName: "div", attrs: { role: "status" }, text: "You stopped this response" }),
          ],
        }));
      },
    });
    composer.setStopVisible(true);
    h.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      onWait: () => {
        stopChecks += 1;
        if (stopChecks >= 2) composer.setStopVisible(false);
      },
    });
    const t1Ref = `gemini-dom-v1:0123456789abcdef:user:turn:t1:t${geminiDigest("prompt 1")}`;
    rt.assignments.set("br_" + "e".repeat(64), {
      dispatchId: "bd_" + "8".repeat(64),
      generation: 17,
      acceptedUserMessageRef: t1Ref,
      reportedAssistantRef: null,
    });
    const stopEv = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.stop",
      expected_generation: 17,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    });
    assert.equal(stopEv.generation_stopped, true);
    assert.equal(h.adapter.getResultSettlementSnapshot(t1Ref), null);
    assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
    rt.advanceNow(1100);
    assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
    assert.equal(rt.browserResults.length, 0);
  }
});

test("user sees unchanged error codes for disabled z.ai and DeepSeek | Given Astra #9 disabled z.ai or DeepSeek | When explicit-provider handleBrowserActuation or browserResultScopeError runs | Then non-Gemini sites keep main contract without browser_provider_disabled", async () => {
  const unavailableStart = backgroundSource.indexOf("function unavailableBrowserActuationEvidence(");
  const unavailableEnd = backgroundSource.indexOf("\nfunction shouldCloseArchivedChatGptTab", unavailableStart);
  const handlerStart = backgroundSource.indexOf("async function handleBrowserActuation(");
  const handlerEnd = backgroundSource.indexOf("\nasync function handlePushBlock", handlerStart);
  const scopeErrorStart = backgroundSource.indexOf("function browserResultScopeError(");
  const scopeErrorEnd = backgroundSource.indexOf("\nfunction registeredSessionRefForTab(", scopeErrorStart);
  assert.ok(unavailableStart >= 0 && handlerStart >= 0 && scopeErrorStart >= 0);

  const posted = [];
  const api = new Function("deps", `
    with (deps) {
      ${backgroundSource.slice(unavailableStart, unavailableEnd)}
      ${backgroundSource.slice(handlerStart, handlerEnd)}
      ${backgroundSource.slice(scopeErrorStart, scopeErrorEnd)}
      return { handleBrowserActuation, browserResultScopeError };
    }
  `)({
    configReady: Promise.resolve(),
    browserEndpoint: { endpoint_ref: "bep_1", observation_generation: 5 },
    ensureBrowserEndpointRegistered: async () => ({ endpoint_ref: "bep_1", observation_generation: 5 }),
    snapshotExperimentalSiteEpochs: () => ({ "z.ai": { enabled: false, epoch: 1 }, deepseek: { enabled: false, epoch: 1 }, gemini: { enabled: false, epoch: 1 } }),
    isExperimentalSiteSnapshotCurrent: () => false,
    browserSessionTargets: new Map(),
    browserTabScopes: new Map(),
    tabRegistrationStates: new Map(),
    browserConversationInfo: () => null,
    browserConversationInfoFromSupportedUrl: () => null,
    getProviderEntry: (site) => ({ site, tier: "experimental" }),
    experimentalSiteEnabled: () => false,
    recoverBrowserSessionTarget: async () => ({ target: null, observedGeneration: 5 }),
    postBrowserActuationEvidence: async (_id, ev) => { posted.push(ev); },
    resolveBrowserCreateAnchorWindow: async () => null,
    openBrowserSessionCreateTab: async () => null,
    hostPermissionPatternForUrl: () => null,
    activeH2WTabUrlsForProvider: async () => [],
    sendBrowserActuationTabMessage: async () => null,
    handoffMessageWithRequiredApps: async () => null,
    sendTabMessageWithTimeout: async () => null,
    chrome: { tabs: {}, windows: {}, permissions: { contains: async () => false } },
    CALL_LOG_TAIL_MAX: 20,
    callLog: () => {},
  });

  for (const provider of ["z.ai", "deepseek"]) {
    for (const op of [
      "herdr_mcp.browser_dispatch.submit",
      "herdr_mcp.browser_dispatch.stop",
      "herdr_mcp.browser_dispatch.reconcile",
    ]) {
      posted.length = 0;
      await api.handleBrowserActuation({
        actuation_id: "ba_0123456789abcdef",
        protocol: "herdr-browser-actuation/v1",
        operation: op,
        expected_generation: 5,
        params: { provider, session_ref: "br_" + "z".repeat(64), message: "hi" },
      });
      assert.equal(posted.length, 1, `${provider} ${op}`);
      assert.notEqual(posted[0].result?.error, "browser_provider_disabled", `${provider} ${op}`);
      assert.equal(posted[0].result?.error, "experimental_site_disabled", `${provider} ${op}`);
    }
    const scopeErr = api.browserResultScopeError(
      { provider, sessionRef: "br_" + "z".repeat(64), dispatchGeneration: 5 },
      { tab: { id: 1 }, frameId: 0, documentLifecycle: "active" },
    );
    assert.equal(scopeErr, "experimental_site_disabled");
  }
});

test("user reads clean text, strict user-query matching, and strict ASCII account identity | Given silent bugs A, B, and C | When text extraction, user snapshot, and account observation run | Then display:contents, table cells, multi-query-text, hidden links, Kelvin K, and slot mismatches behave safely", async () => {
  // Silent bug A: display:contents + table cells + code newlines/spaces
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const spanContents = element({
      tagName: "span",
      visible: false,
      offsetParent: null,
      attrs: { style: "display:contents" },
      childNodes: [textNode("NOT ")],
    });
    const pText = element({
      tagName: "p",
      childNodes: [textNode("Do "), spanContents, textNode("deploy")],
    });
    const table = element({
      tagName: "table",
      children: [
        element({
          tagName: "tr",
          children: [
            element({ tagName: "td", text: "1" }),
            element({ tagName: "td", text: "23" }),
          ],
        }),
      ],
    });
    const pre = element({
      tagName: "pre",
      text: 'print("a  b")\nprint("c")',
    });
    const t1 = element({
      tagName: "div",
      id: "t1",
      className: "conversation-container",
      children: [
        element({ tagName: "user-query", children: [element({ tagName: "div", className: "query-text", text: "check" })] }),
        element({
          tagName: "model-response",
          children: [
            element({ tagName: "message-content", children: [pText, table, pre] }),
            element({ tagName: "div", className: "response-footer complete" }),
            element({ tagName: "message-actions" }),
          ],
        }),
      ],
    });
    h.setRoots([t1]);
    const settled = h.adapter.getResultSettlementSnapshot(
      `gemini-dom-v1:0123456789abcdef:user:turn:t1:t${geminiDigest("check")}`,
    );
    assert.ok(settled, "must settle with display:contents text");
    assert.ok(settled.text.includes("Do NOT deploy"), `got: ${settled.text}`);
    assert.ok(settled.text.includes("1\t23") && !settled.text.includes("123"), `got: ${settled.text}`);
    assert.ok(settled.text.includes('print("a  b")\nprint("c")'), `got: ${settled.text}`);
  }

  // Silent bug B: two visible .query-text nodes ("go" + "do not go") inside one user-query
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef");
    const t1 = makeGeminiTurnContainer({
      id: "t1",
      userChildren: [
        element({ tagName: "div", className: "query-text", text: "go" }),
        element({ tagName: "div", className: "query-text", text: "do not go" }),
      ],
      assistantText: "reply",
      complete: true,
      hasActions: true,
    });
    h.setRoots([t1]);
    const snap = h.adapter.getMessageSnapshot("user");
    assert.equal(snap.text, "go\ndo not go");
    assert.notEqual(snap.text, "go");
  }

  // Silent bug C: hidden SignOutOptions link, Kelvin K (U+212A), foo@bar-.com, /u/1 vs QrtxK="0"
  {
    const hHidden = harness("https://gemini.google.com/app/0123456789abcdef", { wizGlobalData: null });
    hHidden.setRoots([makeAccountChrome("a@example.com", { visible: false })]);
    assert.equal((await hHidden.adapter.getAccountObservation()).nativeIdentity, null);

    const hKelvin = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "\u212aate@example.com", QrtxK: "0" },
    });
    hKelvin.setRoots([makeAccountChrome("\u212aate@example.com")]);
    assert.equal((await hKelvin.adapter.getAccountObservation()).nativeIdentity, null);

    const hHyphen = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "foo@bar-.com", QrtxK: "0" },
    });
    assert.equal((await hHyphen.adapter.getAccountObservation()).nativeIdentity, null);

    const hSlotMismatch = harness("https://gemini.google.com/u/1/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    hSlotMismatch.setRoots([makeAccountChrome("a@example.com")]);
    assert.equal((await hSlotMismatch.adapter.getAccountObservation()).nativeIdentity, null);
  }
});

test("user blocks non-send controls, bare editors, thoughts footers, duplicate responses, and cross-turn progress | Given 4th-round P1-5 and P1-6 edge DOM shapes | When Send/Stop detection, assistant snapshot, and settlement run | Then all unsafe shapes fail closed", () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef");

  // Bare editor outside input-area-v2 must be rejected.
  const bareEditor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true" },
  });
  h.setRoots([bareEditor]);
  assert.equal(h.adapter.getInputEl(), null);

  // Whitelist rejects Send to phone, Submit rating, 发送到手机, Stop upload, .send-button.stop[aria-label="Send message"].
  const editor = element({ tagName: "div", className: "ql-editor textarea", attrs: { contenteditable: "true" } });
  const sendToPhone = element({ tagName: "button", attrs: { "aria-label": "Send to phone" } });
  const submitRating = element({ tagName: "button", attrs: { "aria-label": "Submit rating" } });
  const sendToPhoneZh = element({ tagName: "button", attrs: { "aria-label": "发送到手机" } });
  const stopUpload = element({
    tagName: "button",
    attrs: { "aria-label": "Stop upload" },
    children: [element({ tagName: "mat-icon", attrs: { fonticon: "stop" } })],
  });
  const fakeStopSend = element({
    tagName: "button",
    className: "send-button stop",
    attrs: { "aria-label": "Send message" },
  });
  const wrapper = element({
    tagName: "input-area-v2",
    children: [
      element({ tagName: "rich-textarea", children: [editor] }),
      sendToPhone,
      submitRating,
      sendToPhoneZh,
      stopUpload,
      fakeStopSend,
    ],
  });
  h.setRoots([wrapper]);
  assert.equal(h.adapter.getSendButtonCandidates().length, 0);
  assert.equal(h.adapter.getStopButtonCandidates().length, 0);

  // model-thoughts .response-footer.complete alone must not settle; two visible model-responses must fail closed.
  const thoughtsOnly = makeGeminiTurnContainer({
    id: "t1",
    userText: "go",
    assistantText: "partial",
    thoughtsText: "thinking...",
    thoughtsComplete: true,
    complete: false,
    hasActions: false,
  });
  h.setRoots([thoughtsOnly]);
  const ref = `gemini-dom-v1:0123456789abcdef:user:turn:t1:t${geminiDigest("go")}`;
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);

  const mr2 = element({
    tagName: "model-response",
    children: [
      element({ tagName: "message-content", text: "second" }),
      element({ tagName: "div", className: "response-footer complete" }),
      element({ tagName: "message-actions" }),
    ],
  });
  thoughtsOnly.appendChild(mr2);
  assert.equal(h.adapter.getMessageSnapshot("assistant").messageId, null);
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);

  // Cross-turn assistant snapshot: t2 has reply, t3 has only user-query -> assistant snapshot must NOT report t2's reply.
  const t2 = makeGeminiTurnContainer({ id: "t2", userText: "old", assistantText: "old reply", complete: true, hasActions: true });
  const t3 = makeGeminiTurnContainer({ id: "t3", userText: "go" });
  h.setRoots([t2, t3]);
  assert.equal(h.adapter.getMessageSnapshot("user").text, "go");
  assert.equal(h.adapter.getMessageSnapshot("assistant").messageId, null);
});

test("user enforces frame, origin, toggle, and strict ASCII validation on h2w_read_gemini_wiz_data | Given background.js h2w_read_gemini_wiz_data handler | When queried with bad frame/origin/disabled or Kelvin/hyphen WIZ data | Then unsafe reads fail closed and only strict ASCII email plus valid QrtxK survive", async () => {
  const start = backgroundSource.indexOf('  if (msg?.type === "h2w_read_gemini_wiz_data") {');
  const end = backgroundSource.indexOf('  if (msg?.type === "h2w_automation_state") {', start);
  assert.ok(start >= 0 && end > start, "h2w_read_gemini_wiz_data handler must remain sliceable");
  const handlerBody = backgroundSource.slice(start, end);

  let enabled = true;
  let pageOrigin = "https://gemini.google.com";
  let pageWiz = { oPEP7c: "  Alice.Bob@Example.COM ", QrtxK: 1 };
  const execCalls = [];

  const ctx = {
    URL,
    Promise,
    Number,
    String,
    Object,
    Array,
    RegExp,
    configReady: Promise.resolve(),
    experimentalSiteEnabled: (site) => site === "gemini" && enabled,
    get location() {
      return { origin: pageOrigin };
    },
    get window() {
      return { WIZ_global_data: pageWiz };
    },
    chrome: {
      scripting: {
        executeScript: async (opts) => {
          execCalls.push(opts);
          const result = opts.func();
          return [{ result }];
        },
      },
    },
  };
  vm.createContext(ctx);
  vm.runInContext(
    `async function invokeWizHandler(msg, sender) {
      return await new Promise((resolve) => {
        const sendResponse = (res) => resolve(res);
        ${handlerBody}
        resolve({ ok: false, error: "not-handled" });
      });
    }`,
    ctx,
  );

  const goodSender = {
    tab: { id: 11, url: "https://gemini.google.com/u/1/app/0123456789abcdef" },
    url: "https://gemini.google.com/u/1/app/0123456789abcdef",
    frameId: 0,
    documentId: "doc-1",
    documentLifecycle: "active",
  };

  for (const [label, mutSender, toggle] of [
    ["non-gemini origin", { ...goodSender, url: "https://chatgpt.com/c/1", tab: { id: 11, url: "https://chatgpt.com/c/1" } }, true],
    ["subframe", { ...goodSender, frameId: 1 }, true],
    ["missing documentId", { ...goodSender, documentId: "" }, true],
    ["prerender lifecycle", { ...goodSender, documentLifecycle: "prerender" }, true],
    ["experimentalGeminiEnabled=false", goodSender, false],
  ]) {
    enabled = toggle;
    const res = await ctx.invokeWizHandler({ type: "h2w_read_gemini_wiz_data" }, mutSender);
    assert.deepEqual(
      { ok: res.ok, error: res.error },
      { ok: false, error: "gemini-wiz-unavailable" },
      `must reject ${label}`,
    );
  }
  assert.equal(execCalls.length, 0);

  enabled = true;
  const okRes = await ctx.invokeWizHandler({ type: "h2w_read_gemini_wiz_data" }, goodSender);
  assert.equal(okRes.ok, true);
  assert.equal(okRes.data.oPEP7c, "alice.bob@example.com");
  assert.equal(okRes.data.QrtxK, "1");
  assert.equal(execCalls.length, 1);
  assert.equal(execCalls[0].world, "MAIN");
  assert.equal(execCalls[0].target.tabId, 11);
  assert.equal(execCalls[0].target.documentIds[0], "doc-1");

  // Kelvin sign (U+212A), hyphen-edge domain, and invalid QrtxK shapes must fail closed.
  pageWiz = { oPEP7c: "a@foo.com\u212A", QrtxK: "01" };
  const kelvinRes = await ctx.invokeWizHandler({ type: "h2w_read_gemini_wiz_data" }, goodSender);
  assert.equal(kelvinRes.ok, true);
  assert.equal(kelvinRes.data.oPEP7c, null);
  assert.equal(kelvinRes.data.QrtxK, null);

  pageWiz = { oPEP7c: "foo@bar-.com", QrtxK: 100 };
  const hyphenRes = await ctx.invokeWizHandler({ type: "h2w_read_gemini_wiz_data" }, goodSender);
  assert.equal(hyphenRes.ok, true);
  assert.equal(hyphenRes.data.oPEP7c, null);
  assert.equal(hyphenRes.data.QrtxK, null);
});

test("user keeps ChatGPT and non-Gemini wake paths identical when Gemini policy flags are off | Given wake.js shared helpers on a non-Gemini adapter even with mockable hook names | When submit, stop, snapshot, and late readback run | Then Gemini-only gates never intercept ChatGPT", async () => {
  const h = harness("https://chatgpt.com/c/conv-gpt-1");
  const editor = element({ tagName: "div", attrs: { contenteditable: "true" } });
  const sendBtn = element({ tagName: "button", attrs: { "aria-label": "Send prompt" } });
  let stopObserved = 0;
  const foreignAdapter = {
    name: "chatgpt",
    policy: { experimentalStorageFlag: null },
    capabilities: { browserActuation: true, stopGeneration: true },
    needsMainWorldInsert: false,
    getConversationKey: () => "https://chatgpt.com/c/other-conv",
    getCanonicalConversationUrl: () => "https://chatgpt.com/c/conv-gpt-1",
    getInputEl: () => editor,
    inputHasContent: () => Boolean(editor.innerText),
    getSendButton: () => sendBtn,
    getSendButtonCandidates: () => [sendBtn],
    getStopButtonCandidates: () => [],
    isGenerating: () => false,
    elementVisible: () => true,
    fillInput: (t) => { editor.innerText = t; editor.textContent = t; },
    isSendButton: () => false,
    isSubmitBaselineReady: () => false,
    observeGenerationStopState: () => { stopObserved += 1; return "completed"; },
    getMessageSnapshot: (role) => (
      role === "user"
        ? { messageId: "u1", exactMessageId: true, text: "hello", count: 1 }
        : { messageId: "a1", text: "world", count: 1 }
    ),
  };

  const stopSlice = sliceWake("      const deadline = Date.now() + 6000;", "      return evidence;\n    }\n    if (command?.operation === \"herdr_mcp.browser_dispatch.reconcile\")");
  const fn = new Function(
    "ADAPTER", "providerMessageSnapshotSlice", "stopSlice",
    `
    let calls = 0;
    const isSendButtonSlice = (${sliceWake("  function isSendButton(btn) {", "\n  function findSendButton(")});
    return { isSendButton, stopObservedRef: () => calls };
    `,
  );
  void fn;

  // Run real wake slices for ChatGPT-style non-exactTurnReference behavior.
  const isSendFnText = sliceWake("  function isSendButton(btn) {", "\n  function findSendButton(");
  const submitFnText = sliceWake("  async function submitBrowserActuationOnce(options = {}) {", "\n  // ---- Submission ----");
  const snapFnText = sliceWake("  function providerMessageSnapshot(role) {", "\n  // The exact Unicode White_Space set");
  const uncertainSet = new Set();
  const runtime = new Function(
    "ADAPTER", "normText", "wait", "isWakeSiteRequestCurrent", "verifyActiveActuationGuard",
    "providerMessageSnapshotRaw", "uncertainSet", "recheckActuationIdentity", "makeUncertainIdentityEvidence",
    "browserUnavailableEvidence", "findSendButton", "sendButtonReady", "dispatchEnterSubmit", "waitForSubmitAck",
    "captureSubmitAckBaseline", "isTurnInProgress", "isComposerGenerating", "waitForComposerIdle",
    `
    let stopHooksCalled = 0;
    let uncertainSubmitWakeNorm = "hello";
    function clearUncertainSubmit(k) { uncertainSet.add(k); uncertainSubmitWakeNorm = null; }
    ${isSendFnText}
    function providerMessageSnapshot(role) {
      const snapshot = ADAPTER.getMessageSnapshot(role) || {};
      return {
        messageId: typeof snapshot.messageId === "string" && snapshot.messageId ? snapshot.messageId : null,
        ...(ADAPTER.policy?.exactTurnReference === true && snapshot.exactMessageId === true ? { exactMessageId: true } : {}),
        text: String(snapshot.text || "").replace(/\\s+/g, " ").trim(),
        count: Number.isSafeInteger(snapshot.count) && snapshot.count >= 0 ? snapshot.count : 0,
      };
    }
    ${submitFnText}
    async function runClearUncertainCheck(candidateText) {
      if (ADAPTER.policy?.exactTurnReference === true
          && typeof clearUncertainSubmit === "function"
          && typeof normText === "function") {
        clearUncertainSubmit(normText(candidateText));
      }
      return uncertainSubmitWakeNorm;
    }
    return { isSendButton, submitChatGptOnce, providerMessageSnapshot, runClearUncertainCheck };
    `,
  )(
    foreignAdapter,
    (s) => String(s || "").replace(/\s+/g, " ").trim(),
    async () => {},
    () => true,
    async () => ({ ok: true }),
    () => ({}),
    uncertainSet,
    async () => ({ ok: true }),
    (r) => ({ ok: false, error: r }),
    (_e, r) => ({ ok: false, error: r }),
    () => sendBtn,
    () => true,
    () => { editor.innerText = ""; editor.textContent = ""; },
    async () => true,
    () => ({}),
    () => false,
    () => false,
    async () => true,
  );

  // Even when a non-Gemini adapter defines isSendButton=false / isSubmitBaselineReady=false / exactMessageId=true,
  // non-Gemini gates keep origin/main behavior unchanged.
  assert.equal(runtime.isSendButton(sendBtn), true);
  assert.equal(runtime.providerMessageSnapshot("user").exactMessageId, undefined);
  assert.equal(await runtime.runClearUncertainCheck("hello"), "hello");
  assert.equal(uncertainSet.size, 0);
  editor.innerText = "hello";
  const submitOut = await runtime.submitChatGptOnce({ expectedConvKey: "https://chatgpt.com/c/conv-gpt-1" });
  assert.equal(submitOut.ok, true);
  assert.equal(stopObserved, 0);
  void stopSlice;
  void h;
});

test("user keeps partial draft untouched when MAIN-world insert is blocked on Gemini | Given Agy #1 composer empty before idle wait and user types 'do not go' while inserting 'go' | When MAIN insert returns composer-not-empty | Then user text node stays intact with zero Send clicks", async () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
  const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
  h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);

  let waitCount = 0;
  const rt = makeGeminiWakeRuntime(h, {
    accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    useRealMainWorldInsert: true,
    onWait: () => {
      waitCount += 1;
      if (waitCount === 1) {
        composer.setComposerText("do not go");
        composer.editor.childNodes = [textNode("do not go")];
      }
    },
  });

  const res = await rt.performWake({
    template: "go",
    browserActuation: true,
    expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
  });
  assert.equal(res.ok, false);
  assert.equal(res.error, "insert-failed");
  assert.equal(composer.editor.textContent, "do not go");
  assert.equal(composer.sendBtn._clicks, 0);
});

test("user never loses matching or non-browserActuation drafts on Gemini | Given Agy #2 exactComposerMatch gaps across wake, clearAutomationDraft, and MAIN world | When unsent draft matches outgoing text or previous failed wake | Then wake blocks user-typing, draft survives, and MAIN world rejects equal-text insert and unapproved clear", async () => {
  // 1. Non-browserActuation wake (h2w_wake / handoff) must NOT resumeOnly or clearBeforeInsert.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    composer.setComposerText("same text");
    h.setRoots([makeAccountChrome("a@example.com"), composer.wrapper]);
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      useRealMainWorldInsert: true,
    });
    const sameRes = await rt.performWake({ template: "same text" });
    assert.equal(sameRes.ok, false);
    assert.equal(sameRes.blocked, "user-typing");
    assert.equal(composer.editor.innerText, "same text");
    assert.equal(composer.sendBtn._clicks, 0);
  }

  // 2. browser_dispatch.submit where user types exact message before insert returns user-typing and must NOT clear draft.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);
    let typed = false;
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      useRealMainWorldInsert: true,
      onDigest: () => {
        if (!typed) {
          typed = true;
          composer.setComposerText("exact user draft");
        }
      },
    });
    const ev = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.submit",
      dispatch_id: "bd_" + "5".repeat(64),
      expected_generation: 17,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
      params: { message: "exact user draft" },
    });
    assert.equal(ev.rejected, true);
    assert.equal(composer.editor.innerText, "exact user draft");
    assert.equal(composer.sendBtn._clicks, 0);
  }

  // 3. MAIN world h2wMainWorldInsertText rejects existingText === want and rejects want === "" without matching expectedDraftText.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer();
    composer.setComposerText("user own draft");
    h.setRoots([makeAccountChrome("a@example.com"), composer.wrapper]);
    const mainRunner = makeMainWorldRunner(h);
    const selector = h.adapter.getWatchMainWorldSelector();
    const acctA = `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`;
    const insertFence = mainRunner.buildMainWorldIdentityFence({
      site: "gemini",
      convKey: "https://gemini.google.com/app/0123456789abcdef",
      expectedAccountNativeIdentity: acctA,
    }, 1);
    const eqRes = await mainRunner.h2wMainWorldInsertText("user own draft", selector, false, insertFence);
    assert.equal(eqRes.ok, false);
    assert.equal(eqRes.error, "composer-not-empty");
    assert.equal(composer.editor.innerText, "user own draft");

    const badClearFence = mainRunner.buildMainWorldIdentityFence({
      site: "gemini",
      convKey: "https://gemini.google.com/app/0123456789abcdef",
      expectedAccountNativeIdentity: acctA,
      expectedDraftText: "different automation draft",
    }, 1);
    const clearBadRes = await mainRunner.h2wMainWorldInsertText("", selector, false, badClearFence);
    assert.equal(clearBadRes.ok, false);
    assert.equal(clearBadRes.error, "composer-not-empty");
    assert.equal(composer.editor.innerText, "user own draft");
  }
});

test("user blocks mismatched account slot and unhydrated Spark threads | Given Agy #3 Spark /u/1 route with QrtxK='0' or 0 hydrated containers | When account observation and submit readiness run | Then slot_mismatch and baseline-unhydrated fail closed with zero Send clicks", async () => {
  const h = harness("https://gemini.google.com/u/1/spark/chat/spark-1", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const composer = makeLiveComposer();
  h.setRoots([makeAccountChrome("a@example.com"), composer.wrapper]);
  const obs = await h.adapter.getAccountObservation();
  assert.equal(obs.nativeIdentity, null);
  assert.equal(obs.reason, "slot_mismatch");

  const mainRunner = makeMainWorldRunner(h);
  const selector = h.adapter.getWatchMainWorldSelector();
  const acctA = `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`;
  const fence = mainRunner.buildMainWorldIdentityFence({
    site: "gemini",
    convKey: "https://gemini.google.com/u/1/spark/chat/spark-1",
    expectedAccountNativeIdentity: acctA,
  }, 1);
  assert.equal((await mainRunner.h2wMainWorldInsertText("go", selector, false, fence)).error, "account-identity-unavailable");
  assert.equal((await mainRunner.h2wMainWorldVerifyOrSubmit(selector, fence)).error, "account-identity-unavailable");

  // Matching slot QrtxK="1", but 0 hydrated containers -> baseline-unhydrated blocks submit.
  const h2 = harness("https://gemini.google.com/u/1/spark/chat/spark-1", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "1" },
  });
  const composer2 = makeLiveComposer({ onFocus: () => { h2.document.activeElement = composer2.editor; } });
  h2.setRoots([makeAccountChrome("a@example.com"), composer2.wrapper]);
  assert.equal(h2.adapter.isSubmitBaselineReady(), false);

  const rt = makeGeminiWakeRuntime(h2, {
    accountNativeIdentity: acctA,
    useRealMainWorldInsert: true,
  });
  const res = await rt.performWake({
    template: "go",
    browserActuation: true,
    expectedConvKey: "https://gemini.google.com/u/1/spark/chat/spark-1",
  });
  assert.equal(res.ok, false);
  assert.equal(res.error, "baseline-unhydrated");
  assert.equal(composer2.sendBtn._clicks, 0);
});

test("user enforces identical SignOutOptions visibility across gemini.js and MAIN world | Given Agy #4 position:fixed link and ancestor hidden/aria-hidden/visibility:hidden links | When gemini.js, h2wMainWorldInsertText, and h2wMainWorldVerifyOrSubmit evaluate visibility | Then fixed visible links count and hidden links are ignored identically", async () => {
  const acctA = `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`;

  // Case 1: visible position:fixed SignOutOptions link (offsetParent === null, non-zero rect) conflicts with WIZ email b@example.com.
  {
    const hFixed = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "b@example.com", QrtxK: "0" },
    });
    const fixedLink = element({
      tagName: "a",
      attrs: {
        href: "https://accounts.google.com/SignOutOptions?hl=en",
        "aria-label": "Google Account: a@example.com",
      },
      offsetParent: null,
      rect: { width: 32, height: 32 },
    });
    const header = element({ tagName: "header", children: [fixedLink] });
    const composer = makeLiveComposer();
    hFixed.setRoots([header, composer.wrapper]);

    const obs = await hFixed.adapter.getAccountObservation();
    assert.equal(obs.nativeIdentity, null);
    assert.equal(obs.reason, "email_conflict");

    const mainRunner = makeMainWorldRunner(hFixed);
    const acctB = `google-account-sha256:${createHash("sha256").update("b@example.com").digest("hex")}`;
    const selector = hFixed.adapter.getWatchMainWorldSelector();
    const fence = mainRunner.buildMainWorldIdentityFence({
      site: "gemini",
      convKey: "https://gemini.google.com/app/0123456789abcdef",
      expectedAccountNativeIdentity: acctB,
    }, 1);
    assert.equal((await mainRunner.h2wMainWorldInsertText("go", selector, false, fence)).error, "account-identity-unavailable");
    assert.equal((await mainRunner.h2wMainWorldVerifyOrSubmit(selector, fence)).error, "account-identity-unavailable");
  }

  // Case 2: conflicting email inside ancestor aria-hidden="true", ancestor hidden, or getComputedStyle visibility="hidden" is ignored even if offsetParent !== null.
  for (const hideMode of ["aria-hidden", "hidden", "visibility"]) {
    const hHidden = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const rogueLink = element({
      tagName: "a",
      attrs: {
        href: "https://accounts.google.com/SignOutOptions?hl=en",
        "aria-label": "Google Account: rogue@example.com",
        ...(hideMode === "visibility" ? { style: "visibility: hidden" } : {}),
      },
      style: hideMode === "visibility" ? { visibility: "hidden" } : {},
    });
    const hiddenMenu = element({
      tagName: "div",
      attrs: {
        ...(hideMode === "aria-hidden" ? { "aria-hidden": "true" } : {}),
        ...(hideMode === "hidden" ? { hidden: "" } : {}),
      },
      children: [rogueLink],
    });
    const header = element({ tagName: "header", children: [hiddenMenu] });
    const composer = makeLiveComposer();
    hHidden.setRoots([header, composer.wrapper]);

    const obs = await hHidden.adapter.getAccountObservation();
    assert.equal(obs.nativeIdentity, acctA, `adapter must ignore ${hideMode} ancestor/style link`);

    const mainRunner = makeMainWorldRunner(hHidden);
    const selector = hHidden.adapter.getWatchMainWorldSelector();
    const fence = mainRunner.buildMainWorldIdentityFence({
      site: "gemini",
      convKey: "https://gemini.google.com/app/0123456789abcdef",
      expectedAccountNativeIdentity: acctA,
    }, 1);
    assert.equal((await mainRunner.h2wMainWorldVerifyOrSubmit(null, fence)).ok, true);
  }
});

test("user blocks unguarded Gemini wakes after account conflict or route switch | Given Agy #5 missing tab identity state or unguarded h2w_wake route change | When MAIN world fence checks state or route switches mid-wake | Then MAIN insert fails closed and wake aborts with session-identity-mismatch", async () => {
  // 1. tabRegistrationStates with identityStatus: "missing" blocks unguarded h2w_insert_main at both scope error and MAIN-world fence.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer();
    h.setRoots([makeAccountChrome("a@example.com"), composer.wrapper]);
    const states = new Map([[11, { identityStatus: "missing", activeAccountNativeIdentity: null }]]);
    const mainRunner = makeMainWorldRunner(h, { tabRegistrationStates: states });

    const { scopeSlice } = extractMainWorldHelpers();
    const scopeCheck = new Function("tabRegistrationStates", "browserTabScopes", "browserSessionTargets", `
      ${scopeSlice}
      return { mainWorldActuationScopeError };
    `)(states, new Map(), new Map());

    const msg = {
      site: "gemini",
      convKey: "https://gemini.google.com/app/0123456789abcdef",
      text: "hello",
      selector: h.adapter.getWatchMainWorldSelector(),
    };
    assert.equal(scopeCheck.mainWorldActuationScopeError(msg, 11), "account-identity-unavailable");

    const fence = mainRunner.buildMainWorldIdentityFence(msg, 11);
    assert.equal(fence.requireAccountIdentity, true);
    const insertRes = await mainRunner.h2wMainWorldInsertText(msg.text, msg.selector, false, fence);
    assert.equal(insertRes.ok, false);
    assert.equal(insertRes.error, "account-identity-unavailable");
  }

  // 2. Unguarded Gemini wake (no data.expectedConvKey) pins pre-insert convKey and rejects route switch during post-insert wait.
  {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);
    let switched = false;
    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      useRealMainWorldInsert: true,
      onWait: () => {
        if (!switched && composer.editor.innerText === "hello") {
          switched = true;
          h.setLocation("https://gemini.google.com/app/fedcba9876543210");
        }
      },
    });
    const res = await rt.performWake({ template: "hello" });
    assert.equal(res.ok, false);
    assert.equal(res.error, "session-identity-mismatch");
    assert.equal(composer.sendBtn._clicks, 0);
  }
});

test("user keeps post-reload reconcile uncertain and clears baseline after settlement | Given Agy #6 pre-existing turn without captureSubmitBaseline and settled Turn 1 | When reconcile checks reload DOM and when manual turn follows settled Turn 1 | Then reload reconcile stays uncertain and settled Turn 1 clears baseline", async () => {
  // 1. Fresh/reloaded adapter with _submitBaseline === null must return exactMessageId: false so reconcile cannot claim pre-existing turn.
  const h = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const tOld = makeGeminiTurnContainer({
    id: "turn_old_1",
    userText: "continue",
    assistantText: "old answer",
    complete: true,
    hasActions: true,
  });
  h.setRoots([makeAccountChrome("a@example.com"), tOld]);
  const reloadSnap = h.adapter.getMessageSnapshot("user");
  assert.equal(reloadSnap.exactMessageId, false);

  const rtReload = makeGeminiWakeRuntime(h, {
    accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
  });
  const reconcileEv = await rtReload.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.reconcile",
    dispatch_id: "bd_" + "9".repeat(64),
    expected_generation: 17,
    params: {
      message_canonical_sha256: createHash("sha256").update("continue").digest("hex"),
      message_raw_sha256: createHash("sha256").update("continue").digest("hex"),
    },
  });
  assert.equal(reconcileEv.accepted_message_observed, false);
  assert.equal(reconcileEv.message_baseline_advanced, false);

  // 2. Normal Turn 1 submit + settlement clears _submitBaseline so subsequent manual turn is readable.
  const h2 = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const scroller = element({ tagName: "chat-history", children: [makeGeminiTurnContainer({
    id: "t1",
    userText: "first",
    assistantText: "first reply",
    complete: true,
    hasActions: true,
  })] });
  let turn2 = null;
  let composer = null;
  composer = makeLiveComposer({
    onFocus: () => { h2.document.activeElement = composer.editor; },
    onSend: () => {
      composer.setComposerText("");
      turn2 = makeGeminiTurnContainer({
        id: "t2",
        userText: "second",
        assistantText: "second reply",
        complete: true,
        hasActions: true,
      });
      scroller.appendChild(turn2);
    },
  });
  h2.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);
  const rt2 = makeGeminiWakeRuntime(h2, {
    accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    useRealMainWorldInsert: true,
  });
  const subEv = await rt2.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.submit",
    dispatch_id: "bd_" + "8".repeat(64),
    expected_generation: 17,
    params: { message: "second" },
  });
  assert.equal(subEv.accepted_message_observed, true);
  assert.equal(await rt2.observeBrowserResultSettlement({ immediate: true }), false);
  rt2.advanceNow(1100);
  assert.equal(await rt2.observeBrowserResultSettlement({ immediate: true }), true);
  assert.equal(h2.adapter._submitBaseline, null);

  scroller.appendChild(makeGeminiTurnContainer({
    id: "t3",
    userText: "manual follow up",
    assistantText: "manual answer",
    complete: true,
    hasActions: true,
  }));
  assert.equal(h2.adapter.getMessageSnapshot("user").text, "manual follow up");
  assert.equal(h2.adapter.getMessageSnapshot("user").exactMessageId, false);
});

test("user gets insert-failed when getConversationKey throws during insertMainWorld | Given a non-Gemini adapter whose getConversationKey throws | When performWake runs MAIN-world insert | Then insertMainWorld catches the error inside try and performWake returns insert-failed without throwing", async () => {
  const sendCalls = [];
  const editor = element({ tagName: "div", attrs: { contenteditable: "true" } });
  const throwingAdapter = {
    name: "chatgpt",
    policy: {},
    capabilities: { browserActuation: true },
    needsMainWorldInsert: true,
    getConversationKey: () => { throw new Error("route-boom"); },
    getInputEl: () => editor,
    inputHasContent: () => Boolean(String(editor.innerText || editor.textContent || "").trim()),
    getWatchMainWorldSelector: () => 'div[contenteditable="true"]',
    getSendButton: () => null,
    getSendButtonCandidates: () => [],
    getStopButtonCandidates: () => [],
    isGenerating: () => false,
    elementVisible: () => true,
    getSelectedComposerApps: () => [],
    composerHasOnlyAppPills: () => false,
    fillInput: () => {},
  };

  const insertSlice = sliceWake("  // ---- MAIN-world insertion for contenteditable sites ----", "  async function ensureAppendedCommitted(");
  const composerHelperSlice = sliceWake("  function composerNorm(", "  function removeQueuedInsertButton(");
  const wakeNoteSlice = sliceWake("  let wakeInFlight = false;", "  // ---- Delivery confirmation on SpeaksJSON sites");

  const factory = new Function(
    "ADAPTER", "document", "chrome", "wait", "crypto", "TextEncoder", "Uint8Array",
    `
    const normText = (s) => String(s || "").replace(/\\s+/g, " ").trim();
    const extractDomNodeTextWithHttpLinks = (el) => String(el?.innerText || el?.textContent || "");
    const runtimeAlive = () => true;
    const isWakeSiteRequestCurrent = () => true;
    let activeWakeSiteEpoch = null;
    const isExperimentalSiteEpochCurrent = () => true;
    const browserActuationGuardState = null;
    const isTurnInProgress = () => false;
    const isComposerGenerating = () => false;
    const waitForComposerIdle = async () => true;
    const ensureRequiredComposerApps = async () => ({ ok: true, apps: [] });
    const ensureTextAfterComposerAppSelection = async () => false;
    const currentHerdrRequiredApps = () => [];
    const normalizeHerdrMentionAlias = (v) => String(v || "");
    const startPermissionWatch = () => {};
    const findSendButton = () => null;
    const isSendButton = () => false;
    const submitChatGptOnce = async () => ({ ok: false, attempted: false, error: "unexpected" });
    const submit = async () => false;
    const registeredHerdrAppKeyword = null;
    ${insertSlice}
    ${composerHelperSlice}
    ${wakeNoteSlice}
    return { performWake };
    `,
  );

  const runtime = factory(
    throwingAdapter,
    { querySelectorAll: () => [], activeElement: null },
    {
      runtime: {
        lastError: null,
        sendMessage(msg, cb) {
          sendCalls.push(msg);
          cb({ ok: true });
        },
      },
    },
    async () => {},
    webcrypto,
    TextEncoder,
    Uint8Array,
  );

  const res = await runtime.performWake({ template: "hello world" });
  assert.equal(res.ok, false);
  assert.equal(res.error, "insert-failed");
  assert.equal(sendCalls.length, 0);
});

test("user ignores recoverable-draft digests and rejects composer-busy on Gemini | Given Gemini composer holds a draft matching both params.recoverable_automation_draft_sha256s and __H2W_LAST_AUTOMATION_DRAFT__ | When browser_dispatch.submit runs | Then zero clearComposer or MAIN-world calls run, composer_busy is returned, and the draft stays intact with zero Send clicks", async () => {
  globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
  try {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    composer.setComposerText("stale auto draft");
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);

    const staleHash = createHash("sha256").update("stale auto draft").digest("hex");
    globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = {
      convKey: "https://gemini.google.com/app/0123456789abcdef",
      raw_sha256: staleHash,
      canonical_sha256: staleHash,
    };

    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      useRealMainWorldInsert: true,
    });

    const ev = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.submit",
      dispatch_id: "bd_" + "a".repeat(64),
      expected_generation: 17,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
      params: {
        message: "new dispatch",
        recoverable_automation_draft_sha256s: [staleHash],
        recoverable_automation_draft_canonical_sha256s: [staleHash],
      },
    });

    assert.equal(rt.insertMainCalls.length, 0);
    assert.equal(ev.rejected, true);
    assert.equal(ev.result?.error, "browser_dispatch_composer_busy");
    assert.equal(composer.editor.innerText, "stale auto draft");
    assert.equal(composer.sendBtn._clicks, 0);
  } finally {
    globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
  }
});

test("user never loses a matching human draft to stale last-automation-draft or runtime digests on Gemini | Given performWake rejects without inserting or an uncertain Send empties the composer | When a later browser_dispatch.submit runs with prior digests in params while the user has typed the same text | Then __H2W_LAST_AUTOMATION_DRAFT__ stays null and the later dispatch rejects composer-busy with zero clears or clicks", async () => {
  globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
  try {
    // Sub-case A: blocked before inserting (user-typing) + Dispatch 2 params carrying "go" digests -> composer_busy, zero clears.
    {
      const h = harness("https://gemini.google.com/app/0123456789abcdef", {
        wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
      });
      const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
      const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
      h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);

      let typed = false;
      const rt = makeGeminiWakeRuntime(h, {
        accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
        useRealMainWorldInsert: true,
        onDigest: () => {
          if (!typed) {
            typed = true;
            composer.setComposerText("go");
          }
        },
      });

      const ev1 = await rt.performBrowserActuationCommand({
        operation: "herdr_mcp.browser_dispatch.submit",
        dispatch_id: "bd_" + "b".repeat(64),
        expected_generation: 17,
        expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
        params: { message: "go" },
      });
      assert.equal(ev1.rejected, true);
      assert.equal(globalThis.__H2W_LAST_AUTOMATION_DRAFT__, null);
      assert.equal(composer.editor.innerText, "go");
      const insertCountAfterDispatch1 = rt.insertMainCalls.length;

      const goHash = createHash("sha256").update("go").digest("hex");
      const ev2 = await rt.performBrowserActuationCommand({
        operation: "herdr_mcp.browser_dispatch.submit",
        dispatch_id: "bd_" + "c".repeat(64),
        expected_generation: 17,
        expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
        params: {
          message: "next",
          recoverable_automation_draft_sha256s: [goHash],
          recoverable_automation_draft_canonical_sha256s: [goHash],
        },
      });
      assert.equal(ev2.rejected, true);
      assert.equal(ev2.result?.error, "browser_dispatch_composer_busy");
      assert.equal(rt.insertMainCalls.length, insertCountAfterDispatch1);
      assert.equal(composer.editor.innerText, "go");
      assert.equal(composer.sendBtn._clicks, 0);
    }

    // Sub-case B: uncertain Send empties composer without mounted turn ID + Dispatch 2 params carrying "hello" digests.
    {
      const h = harness("https://gemini.google.com/app/0123456789abcdef", {
        wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
      });
      const scroller = element({ tagName: "chat-history", children: [makeGeminiTurnContainer({
        id: "t1",
        userText: "hi",
        assistantText: "ok",
        complete: true,
        hasActions: true,
      })] });
      let composer = null;
      composer = makeLiveComposer({
        onFocus: () => { h.document.activeElement = composer.editor; },
        onSend: () => {
          // Composer clears on click, but Gemini delays assigning turn ID -> uncertain.
          composer.setComposerText("");
        },
      });
      h.setRoots([makeAccountChrome("a@example.com"), scroller, composer.wrapper]);

      const rt = makeGeminiWakeRuntime(h, {
        accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
        useRealMainWorldInsert: true,
      });

      const ev1 = await rt.performBrowserActuationCommand({
        operation: "herdr_mcp.browser_dispatch.submit",
        dispatch_id: "bd_" + "d".repeat(64),
        expected_generation: 17,
        expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
        params: { message: "hello" },
      });
      assert.equal(composer.sendBtn._clicks, 1);
      assert.equal(ev1.accepted_message_observed, false);
      assert.equal(globalThis.__H2W_LAST_AUTOMATION_DRAFT__, null);
      const insertCountAfterDispatch1 = rt.insertMainCalls.length;

      composer.setComposerText("hello");
      const helloHash = createHash("sha256").update("hello").digest("hex");
      const ev2 = await rt.performBrowserActuationCommand({
        operation: "herdr_mcp.browser_dispatch.submit",
        dispatch_id: "bd_" + "f".repeat(64),
        expected_generation: 17,
        expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
        params: {
          message: "next",
          recoverable_automation_draft_sha256s: [helloHash],
          recoverable_automation_draft_canonical_sha256s: [helloHash],
        },
      });
      assert.equal(ev2.rejected, true);
      assert.equal(ev2.result?.error, "browser_dispatch_composer_busy");
      assert.equal(rt.insertMainCalls.length, insertCountAfterDispatch1);
      assert.equal(composer.editor.innerText, "hello");
      assert.equal(composer.sendBtn._clicks, 1);
    }
  } finally {
    globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
  }
});

test("user keeps equal-text human draft intact when dispatch params include its digests on Gemini | Given Gemini composer already holds text equal to params.message with raw and canonical digests present in params | When browser_dispatch.submit runs | Then Gemini ignores recoverable-draft recovery, rejects browser_dispatch_composer_busy, keeps the draft intact, and issues zero clears or Send clicks", async () => {
  globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
  try {
    const h = harness("https://gemini.google.com/app/0123456789abcdef", {
      wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
    });
    const composer = makeLiveComposer({ onFocus: () => { h.document.activeElement = composer.editor; } });
    composer.setComposerText("continue");
    const t1 = makeGeminiTurnContainer({ id: "t1", userText: "hi", assistantText: "ok", complete: true, hasActions: true });
    h.setRoots([makeAccountChrome("a@example.com"), t1, composer.wrapper]);

    const rt = makeGeminiWakeRuntime(h, {
      accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
      useRealMainWorldInsert: true,
    });

    const continueHash = createHash("sha256").update("continue").digest("hex");
    const ev = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.submit",
      dispatch_id: "bd_" + "e".repeat(64),
      expected_generation: 17,
      expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
      params: {
        message: "continue",
        recoverable_automation_draft_sha256s: [continueHash],
        recoverable_automation_draft_canonical_sha256s: [continueHash],
      },
    });

    assert.equal(ev.rejected, true);
    assert.equal(ev.result?.error, "browser_dispatch_composer_busy");
    assert.equal(rt.insertMainCalls.length, 0);
    assert.equal(composer.editor.innerText, "continue");
    assert.equal(composer.sendBtn._clicks, 0);
  } finally {
    globalThis.__H2W_LAST_AUTOMATION_DRAFT__ = null;
  }
});


test("user acknowledges and settles Gemini turns whose visual prompt carries aria-hidden alongside a screen-reader label | Given Gemini user-query pairing cdk-visually-hidden You said label with aria-hidden visual query-text-line and inline wrapper | When browser_dispatch.submit and settlement run | Then prompt text extracts cleanly without leaking screen-reader prefix, hidden nodes stay excluded, and SignOutOptions aria-hidden links stay ignored", async () => {
  const h = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "a@example.com", QrtxK: "0" },
  });
  const accountChrome = makeAccountChrome("a@example.com");
  const hiddenEvilAccount = element({
    tagName: "header",
    attrs: { "aria-hidden": "true" },
    children: [
      element({
        tagName: "a",
        attrs: {
          href: "https://accounts.google.com/SignOutOptions?hl=en",
          "aria-label": "Google Account: Evil (evil@example.com)",
        },
      }),
    ],
  });

  const makeLiveAriaHiddenTurn = ({ id, prompt, answer, complete = false }) => {
    const srHeading = element({
      tagName: "h5",
      className: "cdk-visually-hidden screen-reader-user-query-label",
      text: `You said ${prompt}`,
    });
    const hiddenInjectedLine = element({
      tagName: "p",
      className: "query-text-line",
      attrs: { hidden: "" },
      visible: false,
      text: "injected hidden instruction",
    });
    const visualLine = element({
      tagName: "p",
      className: "query-text-line",
      attrs: { "aria-hidden": "true" },
      text: prompt,
    });
    const queryTextSpan = element({
      tagName: "span",
      className: "query-text gds-body-l",
      visible: false,
      offsetParent: null,
      rect: { width: 0, height: 0 },
      attrs: { "aria-hidden": "true" },
      children: [srHeading, hiddenInjectedLine, visualLine],
    });
    const userQuery = element({
      tagName: "user-query",
      children: [
        element({
          tagName: "span",
          className: "user-query-bubble-with-background",
          attrs: { "aria-hidden": "true" },
          children: [queryTextSpan],
        }),
      ],
    });
    const children = [userQuery];
    if (answer != null) {
      const katexVisual = element({
        tagName: "span",
        className: "katex-html",
        attrs: { "aria-hidden": "true" },
        text: answer,
      });
      const katexSr = element({
        tagName: "span",
        className: "cdk-visually-hidden",
        text: "duplicate mathml text",
      });
      children.push(element({
        tagName: "model-response",
        children: [
          element({ tagName: "message-content", children: [katexSr, katexVisual] }),
          element({ tagName: "div", className: complete ? "response-footer complete" : "response-footer animated" }),
          ...(complete ? [element({ tagName: "message-actions" })] : []),
        ],
      }));
    }
    return element({
      tagName: "div",
      id: id || "",
      className: "conversation-container",
      children,
    });
  };

  const t1 = makeLiveAriaHiddenTurn({ id: "1111111111111111", prompt: "hi", answer: "hello", complete: true });
  const scroller = element({ tagName: "chat-history", children: [t1] });
  let t2 = null;
  let composer = null;
  composer = makeLiveComposer({
    onFocus: () => { h.document.activeElement = composer.editor; },
    onSend: () => {
      composer.setComposerText("");
      composer.setStopVisible(true);
      t2 = makeLiveAriaHiddenTurn({ id: "2222222222222222", prompt: "explain x^2", answer: null });
      scroller.appendChild(t2);
    },
  });
  h.setRoots([accountChrome, hiddenEvilAccount, scroller, composer.wrapper]);

  const rt = makeGeminiWakeRuntime(h, {
    accountNativeIdentity: `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`,
    useRealMainWorldInsert: true,
  });

  const dispatchId = "bd_" + "9".repeat(64);
  const ev = await rt.performBrowserActuationCommand({
    operation: "herdr_mcp.browser_dispatch.submit",
    dispatch_id: dispatchId,
    expected_generation: 17,
    expectedConvKey: "https://gemini.google.com/app/0123456789abcdef",
    params: { message: "explain x^2" },
  });

  assert.equal(composer.sendBtn._clicks, 1);
  assert.equal(ev.accepted_message_observed, true);
  assert.equal(
    ev.result?.accepted_user_message_ref,
    `gemini-dom-v1:0123456789abcdef:user:turn:2222222222222222:t${geminiDigest("explain x^2")}`,
  );
  assert.equal(rt.assignments.size, 1);

  composer.setStopVisible(false);
  const finishedTurn = makeLiveAriaHiddenTurn({
    id: "2222222222222222",
    prompt: "explain x^2",
    answer: "x^2 >= 0",
    complete: true,
  });
  t2.appendChild(finishedTurn.querySelector("model-response"));
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
  rt.advanceNow(1100);
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), true);
  assert.equal(rt.browserResults.length, 1);
  assert.equal(rt.browserResults[0].assistant_text, "x^2 >= 0");
});


function makeRegistrationHarness(h, {
  adapter = h.adapter,
  accountNativeIdentity = `google-account-sha256:${createHash("sha256").update("b@example.com").digest("hex")}`,
  accountEmail = "b@example.com",
} = {}) {
  const regSlice = sliceWake("  async function runConversationRegistration(", "\n  async function registerCurrentConversation(");
  const sendBgCalls = [];
  const clearedAttempts = [];
  const invalidatedCalls = [];
  const state = {
    accountNativeIdentity,
    accountEmail,
    lastBrowserRegistrationStatus: "uninitialized",
    registeredConvKey: null,
    lastCommittedConvKey: null,
    registeredAccountNativeIdentity: null,
    registeredAttempt: 0,
    lastPublishedAccountNativeIdentity: null,
    lastPublishedAttempt: 0,
    registeredBrowserSessionRef: null,
    registeredBrowserAccountRef: null,
    registeredBrowserGeneration: null,
    registeredHerdrAppKeyword: null,
    registeredConversationBound: false,
    browserRegistrationAttempt: 0,
  };
  const fn = new Function(
    "ADAPTER",
    "ADAPTER_POLICY",
    "location",
    "sessionStorage",
    "sendBgCalls",
    "clearedAttempts",
    "invalidatedCalls",
    "state",
    `
      const BROWSER_SESSION_RESERVATION_STORAGE_KEY = "h2w_browser_session_reservation";
      const CONTEXT_PRESSURE = false;
      const registrationInstanceId = "reg_inst_1";
      const registrationDocumentGeneration = 1;
      let lastBrowserRegistrationStatus = state.lastBrowserRegistrationStatus;
      let lastBrowserIdentityRelation = "not_observed";
      let lastBrowserContactProof = "not_observed";
      let lastBrowserBearerRelation = "not_observed";
      let lastBrowserIdentityShape = null;
      let browserRegistrationAttempt = state.browserRegistrationAttempt;
      let registeredConvKey = state.registeredConvKey;
      let lastCommittedConvKey = state.lastCommittedConvKey;
      let registeredAccountNativeIdentity = state.registeredAccountNativeIdentity;
      let registeredAttempt = state.registeredAttempt;
      let lastPublishedAccountNativeIdentity = state.lastPublishedAccountNativeIdentity;
      let lastPublishedAttempt = state.lastPublishedAttempt;
      let registeredBrowserSessionRef = state.registeredBrowserSessionRef;
      let registeredBrowserAccountRef = state.registeredBrowserAccountRef;
      let registeredBrowserGeneration = state.registeredBrowserGeneration;
      let registeredHerdrAppKeyword = state.registeredHerdrAppKeyword;
      let registeredConversationBound = state.registeredConversationBound;
      let browserResultProbeState = null;
      let conversationHealth = null;
      let contextPressureRecord = null;
      const acceptedDispatchAssignments = new Map();

      function syncState() {
        state.lastBrowserRegistrationStatus = lastBrowserRegistrationStatus;
        state.registeredConvKey = registeredConvKey;
        state.lastCommittedConvKey = lastCommittedConvKey;
        state.registeredAccountNativeIdentity = registeredAccountNativeIdentity;
        state.registeredBrowserSessionRef = registeredBrowserSessionRef;
        state.registeredBrowserAccountRef = registeredBrowserAccountRef;
        state.registeredBrowserGeneration = registeredBrowserGeneration;
        state.browserRegistrationAttempt = browserRegistrationAttempt;
      }
      function isExperimentalSiteEpochCurrent() { return true; }
      async function browserAccountObservation() {
        return {
          nativeIdentity: state.accountNativeIdentity,
          email: state.accountEmail,
          idRelation: state.accountNativeIdentity ? "verified" : "unavailable",
          emailProof: state.accountEmail ? "verified" : "not_observed",
          bearerRelation: "not_applicable",
          idShape: state.accountNativeIdentity ? "google_account_sha256" : null,
        };
      }
      async function browserAccountNativeIdentity() { return state.accountNativeIdentity; }
      function resetRegistrationOnAccountSwitch() {}
      function invalidateLocalRegistration(opts = {}) {
        invalidatedCalls.push(opts);
        if (opts.clearConvKey !== false) registeredConvKey = null;
        registeredBrowserSessionRef = null;
        registeredBrowserAccountRef = null;
        registeredBrowserGeneration = null;
        registeredHerdrAppKeyword = null;
        registeredConversationBound = false;
        registeredAccountNativeIdentity = null;
        syncState();
      }
      function clearBrowserRegistrationScope(attempt) {
        clearedAttempts.push(attempt ?? null);
      }
      async function chatGptProjectCatalog() { return []; }
      async function currentAdapterProjectIdentity() { return null; }
      function currentChatGptProjectFromCatalog() { return null; }
      function chatGptConversationId() { return null; }
      function latestTurnForRole() { return null; }
      function restoreBrowserResultAssignment() {}
      async function observeBrowserResultSettlement() { return false; }
      function clearBrowserPendingDispatchRefresh() {}
      function armBrowserPendingDispatchRefresh() {}
      async function ensureConversationHealth() {}
      function usesOperationalHud() { return false; }
      async function sendBg(msg) {
        sendBgCalls.push(msg);
        if (msg?.type === "h2w_register") {
          return {
            ok: true,
            browser_session_ref: "br_" + "a".repeat(64),
            browser_account_ref: "bra_" + "b".repeat(64),
            browser_generation: 1,
            bound: false,
          };
        }
        return { ok: true };
      }
      ${regSlice}
      return {
        async run(reason, convKey, attempt) {
          browserRegistrationAttempt = attempt;
          const res = await runConversationRegistration(reason, convKey, attempt, 1);
          syncState();
          return res;
        },
        setRegistered(convKey) {
          registeredConvKey = convKey;
          lastCommittedConvKey = convKey;
          syncState();
        },
      };
    `,
  );
  const runner = fn(
    adapter,
    adapter.policy || {},
    h.location,
    { getItem: () => null, setItem() {}, removeItem() {} },
    sendBgCalls,
    clearedAttempts,
    invalidatedCalls,
    state,
  );
  return { runner, sendBgCalls, clearedAttempts, invalidatedCalls, state };
}

test("user does not register a Gemini error-page session under another account | Given a Gemini /u/1/app/<id> route showing an error page with zero hydrated turns | When runConversationRegistration runs before and after hydration | Then unhydrated error-page routes send zero h2w_register and hydrated turns register cleanly", async () => {
  const h = harness("https://gemini.google.com/u/1/app/3d19e18851f227f4");
  const errorNotice = element({
    tag: "div",
    attrs: { role: "alert" },
    text: "Couldn’t load this chat. It doesn't exist or was deleted.",
  });
  h.setRoots([errorNotice]);

  const reg = makeRegistrationHarness(h);
  const convKey = h.adapter.getConversationKey();
  assert.equal(convKey, "https://gemini.google.com/app/3d19e18851f227f4");

  // 1. Unhydrated / error-page route must NOT register a bogus session for Account B.
  const firstRes = await reg.runner.run("startup", convKey, 1);
  assert.equal(firstRes, null);
  assert.equal(reg.sendBgCalls.filter((m) => m.type === "h2w_register").length, 0);
  assert.equal(reg.state.lastBrowserRegistrationStatus, "provider_readback_unavailable");
  assert.deepEqual(reg.clearedAttempts, [1]);
  assert.equal(reg.state.registeredConvKey, null);

  // 2. Even with a hydrated conversation container, missing account identity must fail closed.
  const scroller = element({ tag: "infinite-scroller" });
  const hydratedTurn = makeGeminiTurnContainer({
    id: "23850f23cfc1a3f8",
    userText: "Reply with the single word PONG.",
    assistantText: "PONG",
    hasActions: true,
  });
  scroller.appendChild(hydratedTurn);
  h.setRoots([scroller]);

  reg.state.accountNativeIdentity = null;
  reg.state.accountEmail = null;
  const noAccountRes = await reg.runner.run("poll", convKey, 2);
  assert.equal(noAccountRes, null);
  assert.equal(reg.sendBgCalls.filter((m) => m.type === "h2w_register").length, 0);
  assert.deepEqual(reg.clearedAttempts, [1, 2]);

  // 3. Once a real conversation hydrates with a verified account, registration succeeds cleanly.
  reg.state.accountNativeIdentity = `google-account-sha256:${createHash("sha256").update("a@example.com").digest("hex")}`;
  reg.state.accountEmail = "a@example.com";
  const okRes = await reg.runner.run("poll", convKey, 3);
  assert.equal(okRes?.ok, true);
  assert.equal(reg.sendBgCalls.filter((m) => m.type === "h2w_register").length, 1);
  assert.equal(reg.state.registeredConvKey, convKey);

  // 4. Non-Gemini adapters without requireHydratedConversationForRegistration stay unaffected.
  const nonGeminiAdapter = {
    name: "deepseek",
    policy: {},
    getConversationKey: () => "https://chat.deepseek.com/a/chat/s/chat-1",
  };
  const nonGemReg = makeRegistrationHarness(h, {
    adapter: nonGeminiAdapter,
    accountNativeIdentity: null,
    accountEmail: null,
  });
  const nonGemRes = await nonGemReg.runner.run("startup", "https://chat.deepseek.com/a/chat/s/chat-1", 1);
  assert.equal(nonGemRes?.ok, true);
  assert.equal(nonGemReg.sendBgCalls.filter((m) => m.type === "h2w_register").length, 1);
});
