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

function splitTopLevelSelectors(selectorList) {
  return splitOutsideBrackets(selectorList, /^,$/);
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
      if (!clsMatch) return false;
      if (!el.classList.contains(clsMatch[0])) return false;
      rest = rest.slice(1 + clsMatch[0].length);
      continue;
    }
    if (rest[0] === "#") {
      const idMatch = rest.slice(1).match(/^[a-zA-Z0-9_-]+/);
      if (!idMatch) return false;
      if (String(el.getAttribute("id") || el.id || "") !== idMatch[0]) return false;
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
      if (!op) {
        if (actual == null) return false;
      } else {
        if (actual == null) return false;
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
  return splitTopLevelSelectors(selectorList).some((selector) => matchSingleSelector(el, selector));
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
        return node.childNodes.map((c) => (c.nodeType === 3 ? (c.nodeValue ?? c.data ?? "") : (c.innerText || ""))).join("");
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
      if (name === "id") return Boolean(node.id);
      if (name === "class") return Boolean(node.className);
      return Object.prototype.hasOwnProperty.call(mergedAttrs, name) && mergedAttrs[name] != null;
    },
    getAttribute(name) {
      if (name === "id" && node.id) return node.id;
      if (name === "class" && node.className) return node.className;
      return mergedAttrs[name] ?? null;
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
    cloneNode(deep = false) {
      const clonedChildren = deep ? node.children.map((child) => child.cloneNode(true)) : [];
      return element({
        tagName: node.tagName,
        id: node.id,
        className: node.className,
        text: node._ownText,
        attrs: mergedAttrs,
        visible: node.visible,
        children: clonedChildren,
      });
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
    querySelector(selector) {
      return collectFromRoots(selector)[0] || null;
    },
    querySelectorAll(selector) {
      return collectFromRoots(selector);
    },
  };
  const location = new URL(url);
  const window = {};
  class BaseAdapter {
    get capabilities() { return { browserActuation: false, stopGeneration: false }; }
    supportsCapability(name) { return this.capabilities?.[String(name || "")] === true; }
    elementVisible(candidate) { return Boolean(candidate?.visible); }
    inputHasContent() {
      const el = this.getInputEl();
      if (!el) return false;
      const t = (el.value != null && el.tagName !== "DIV")
        ? el.value
        : (el.innerText || el.textContent || "");
      return String(t).replace(/\u200b/g, "").trim().length > 0;
    }
  }
  const registerH2WAdapter = (adapter) => {
    window.__H2W_ADAPTER__ = adapter;
    return adapter;
  };
  const runtimeMessages = [];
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
            runtimeMessages.push(msg);
            onSendMessage(msg, cb);
          },
        },
      }
    : undefined);

  const context = vm.createContext({
    BaseAdapter,
    registerH2WAdapter,
    URL,
    TextEncoder,
    Uint8Array,
    crypto: webcrypto,
    globalThis: null,
    document,
    location,
    window,
    CSS: { escape: (value) => String(value).replace(/[^a-zA-Z0-9_-]/g, "\\$&") },
    setTimeout,
    clearTimeout,
    ...(options.getComputedStyle ? { getComputedStyle: options.getComputedStyle } : {}),
    ...(chrome ? { chrome } : {}),
  });
  context.globalThis = context;
  vm.runInContext(source, context, { filename: "gemini.js" });
  return {
    adapter: window.__H2W_ADAPTER__,
    document,
    location,
    window,
    runtimeMessages,
    setRoots(nodes) {
      roots = Array.isArray(nodes) ? nodes : [nodes];
    },
  };
}

test("user gets canonical Gemini session identity | Given valid and invalid /app, /u/<n>/app, Spark, and Gem URLs | When session identity methods run | Then only /app/<16-hex> and Spark routes canonicalize and /u/<n>/app or invalid routes fail closed", () => {
  const validCases = [
    ["https://gemini.google.com/app/0123456789abcdef", "https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
    ["https://gemini.google.com/app/0123456789abcdef/?hl=en#top", "https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
    ["https://gemini.google.com/u/1/spark/chat/d1c8ad1fe3276888?pageId=none", "https://gemini.google.com/u/1/spark/chat/d1c8ad1fe3276888", "d1c8ad1fe3276888"],
  ];

  for (const [rawUrl, expectedKey, expectedId] of validCases) {
    const h = harness(rawUrl);
    assert.equal(h.adapter.name, "gemini");
    assert.equal(h.adapter.getSessionIdentity(), expectedId, rawUrl);
    assert.equal(h.adapter.getNativeSessionIdentity(), expectedId, rawUrl);
    assert.equal(h.adapter.getConversationKey(), expectedKey, rawUrl);
    assert.equal(h.adapter.getCanonicalConversationUrl(), expectedKey, rawUrl);
  }

  const invalidUrls = [
    "https://gemini.google.com/",
    "https://gemini.google.com/app",
    "https://gemini.google.com/u/0/app",
    "https://gemini.google.com/u/0/app/0123456789abcdef",
    "https://gemini.google.com/u/99/app/fedcba9876543210/?pageId=none",
    "https://gemini.google.com/app/0123456789ABCDEF",
    "https://gemini.google.com/app/0123456789abcde",
    "https://gemini.google.com/app/0123456789abcdef0",
    "https://gemini.google.com/app/conv-1",
    "https://gemini.google.com/u/00/app/0123456789abcdef",
    "https://gemini.google.com/u/01/app/0123456789abcdef",
    "https://gemini.google.com/u/100/app/0123456789abcdef",
    "https://gemini.google.com/u/account/spark/chat/abc",
    "https://gemini.google.com/gem/abc",
    "https://gemini.google.com/gem/abc/0123456789abcdef",
    "http://gemini.google.com/app/0123456789abcdef",
  ];

  for (const rawUrl of invalidUrls) {
    const h = harness(rawUrl);
    assert.equal(h.adapter.getSessionIdentity(), null, rawUrl);
    assert.equal(h.adapter.getConversationKey(), null, rawUrl);
    assert.equal(h.adapter.getCanonicalConversationUrl(), null, rawUrl);
  }
});

test("user targets the visible Quill composer and active Send button | Given rich-textarea with hidden ql-clipboard and blank vs filled composer | When composer and send candidates are queried | Then ql-editor is chosen and mic or stop buttons are never mistaken for Send", () => {
  const h = harness();
  const clipboard = element({
    tagName: "div",
    className: "ql-clipboard",
    attrs: { contenteditable: "true", tabindex: "-1" },
    visible: false,
  });
  const qlEditor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: {
      contenteditable: "true",
      role: "textbox",
      "aria-label": "Enter a prompt for Gemini",
    },
  });
  const micIcon = element({ tagName: "mat-icon", attrs: { fonticon: "mic" } });
  const micBtn = element({
    tagName: "button",
    attrs: { "aria-label": "Dictate (⌘⇧D)" },
    children: [micIcon],
  });
  const micWrapper = element({
    tagName: "speech-dictation-mic-button",
    children: [micBtn],
  });
  const richTextarea = element({
    tagName: "rich-textarea",
    children: [clipboard, qlEditor],
  });
  const inputArea = element({
    tagName: "input-area-v2",
    children: [richTextarea, micWrapper],
  });
  h.setRoots([inputArea]);

  assert.equal(h.adapter.getInputEl(), qlEditor);
  assert.equal(
    h.adapter.getWatchMainWorldSelector(),
    'rich-textarea div.ql-editor.textarea[contenteditable="true"]',
  );
  assert.equal(h.adapter.getSendButtonCandidates().length, 0);
  assert.equal(h.adapter.getSendButton(), null);

  const sendIcon = element({ tagName: "mat-icon", attrs: { fonticon: "send" } });
  const sendBtn = element({
    tagName: "button",
    className: "send-button",
    attrs: { "aria-label": "Send message" },
    children: [sendIcon],
  });
  inputArea.children.push(sendBtn);
  sendBtn.parentElement = inputArea;

  const sendCandidates = h.adapter.getSendButtonCandidates();
  assert.equal(sendCandidates.length, 1);
  assert.equal(sendCandidates[0], sendBtn);
  assert.equal(h.adapter.getSendButton(), sendBtn);

  // When generating, `.send-button.stop` must not be picked as a Send button.
  sendBtn.className = "send-button stop";
  assert.equal(h.adapter.getSendButtonCandidates().length, 0);
});

test("user detects only explicit composer Stop controls | Given idle TTS/mic buttons alongside localized or icon Stop controls | When stop candidates are checked | Then unrelated Stop-like controls are ignored and active Stop buttons match", () => {
  const h = harness();
  const qlEditor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true", role: "textbox" },
  });
  const micStopLabel = element({
    tagName: "button",
    attrs: { "aria-label": "Stop listening" },
  });
  const ttsStop = element({
    tagName: "button",
    attrs: { "aria-label": "Stop" },
  });
  const ttsControl = element({
    tagName: "tts-control",
    children: [ttsStop],
  });
  const modelResp = element({
    tagName: "model-response",
    children: [ttsControl],
  });
  const nonStopBtn = element({
    tagName: "button",
    attrs: { "aria-label": "Nonstop mode" },
  });
  const hiddenStop = element({
    tagName: "button",
    attrs: { "aria-label": "Stop response" },
    visible: false,
  });
  const inputArea = element({
    tagName: "input-area-v2",
    children: [qlEditor, micStopLabel, nonStopBtn, hiddenStop],
  });
  h.setRoots([inputArea, modelResp]);

  assert.equal(h.adapter.getStopButtonCandidates().length, 0);
  assert.equal(h.adapter.isGenerationInProgress(), false);

  const zhStop = element({
    tagName: "button",
    attrs: { "aria-label": "停止生成" },
  });
  const jaStop = element({
    tagName: "button",
    attrs: { "aria-label": "生成を停止" },
  });
  const iconStop = element({
    tagName: "button",
    className: "send-button stop",
    attrs: { "aria-label": "Localized unknown stop text" },
    children: [element({ tagName: "mat-icon", attrs: { fonticon: "stop" } })],
  });
  const testIdStop = element({
    tagName: "button",
    attrs: { "data-test-id": "stop-button" },
  });
  inputArea.children.push(zhStop, jaStop, iconStop, testIdStop);
  for (const btn of [zhStop, jaStop, iconStop, testIdStop]) btn.parentElement = inputArea;

  const found = h.adapter.getStopButtonCandidates();
  assert.equal(found.includes(zhStop), true);
  assert.equal(found.includes(jaStop), true);
  assert.equal(found.includes(iconStop), true);
  assert.equal(found.includes(testIdStop), true);
  assert.equal(found.includes(micStopLabel), false);
  assert.equal(found.includes(ttsStop), false);
  assert.equal(found.includes(nonStopBtn), false);
  assert.equal(found.includes(hiddenStop), false);
});

test("user reads turn-scoped Gemini generation status | Given idle page-level aria-busy or hidden spinners vs active latest model-response markers | When isGenerationInProgress runs | Then unrelated busy markers stay false and latest-turn streaming stays true", () => {
  const h = harness();
  const sidebarBusy = element({ tagName: "div", attrs: { "aria-busy": "true" } });
  const hiddenSpinner = element({
    tagName: "mat-progress-spinner",
    attrs: { role: "progressbar" },
    visible: false,
  });
  const completeFooter = element({ tagName: "div", className: "response-footer complete" });
  const actions = element({ tagName: "message-actions" });
  const settledResponse = element({
    tagName: "model-response",
    children: [
      element({ tagName: "message-content", text: "Done" }),
      completeFooter,
      actions,
    ],
  });
  h.setRoots([sidebarBusy, hiddenSpinner, settledResponse]);
  assert.equal(h.adapter.isGenerationInProgress(), false);

  const streamingResponse = element({
    tagName: "model-response",
    children: [
      element({ tagName: "div", className: "response-container-header-processing-state" }),
      element({ tagName: "div", className: "response-footer" }),
    ],
  });
  h.setRoots([sidebarBusy, hiddenSpinner, settledResponse, streamingResponse]);
  assert.equal(h.adapter.isGenerationInProgress(), true);

  // Once footer gets `complete` and processing header disappears/hides, it is idle.
  streamingResponse.children[0].visible = false;
  streamingResponse.children[1].className = "response-footer complete";
  assert.equal(h.adapter.isGenerationInProgress(), false);

  // Visible progressbar inside latest model-response marks in-progress.
  const activeSpinner = element({
    tagName: "mat-progress-spinner",
    attrs: { role: "progressbar" },
    visible: true,
  });
  streamingResponse.children.push(activeSpinner);
  activeSpinner.parentElement = streamingResponse;
  assert.equal(h.adapter.isGenerationInProgress(), true);
});

test("user reads clean Gemini turn snapshots with container turn IDs | Given screen-reader prefixes, thinking blocks, status footers, and legacy data-message-id | When snapshots are taken | Then leaked chrome is stripped and turn IDs come from .conversation-container", () => {
  const h = harness();
  const userQuery = element({
    tagName: "user-query",
    attrs: { "data-message-id": "ignored-legacy-id" },
    children: [
      element({
        tagName: "div",
        className: "query-text",
        children: [
          element({
            tagName: "h5",
            className: "cdk-visually-hidden screen-reader-user-query-label",
            text: "You said hello gemini",
          }),
          element({ tagName: "p", className: "query-text-line", text: "hello" }),
          element({ tagName: "p", className: "query-text-line", text: "gemini" }),
        ],
      }),
    ],
  });
  const modelResp = element({
    tagName: "model-response",
    attrs: { "data-turn-id": "ignored-turn-id" },
    children: [
      element({
        tagName: "h6",
        className: "cdk-visually-hidden screen-reader-model-response-label",
        text: "Gemini said",
      }),
      element({
        tagName: "spark-thinking-steps",
        text: "10000 chars of internal thinking",
      }),
      element({
        tagName: "model-response-content",
        children: [
          element({
            tagName: "message-content",
            children: [
              element({
                tagName: "div",
                className: "markdown markdown-main-panel",
                children: [
                  element({ tagName: "div", className: "code-block-decoration", text: "Bash" }),
                  element({ tagName: "p", text: "clean final answer" }),
                ],
              }),
            ],
          }),
        ],
      }),
      element({ tagName: "remy-goal-status-footer", text: "Complete" }),
      element({ tagName: "message-actions", text: "Copy Good response Bad response" }),
      element({ tagName: "div", className: "response-footer complete" }),
    ],
  });
  const turnContainer = element({
    tagName: "div",
    id: "fcf5000011112222",
    className: "conversation-container",
    children: [userQuery, modelResp],
  });
  h.setRoots([turnContainer]);

  assert.deepEqual(
    JSON.parse(JSON.stringify(h.adapter.getMessageSnapshot("user"))),
    {
      messageId: `gemini-dom-v1:0123456789abcdef:user:turn:fcf5000011112222:t${geminiDigest("hello gemini")}`,
      text: "hello gemini",
      count: 1,
    },
  );
  assert.deepEqual(
    JSON.parse(JSON.stringify(h.adapter.getMessageSnapshot("assistant"))),
    {
      messageId: "gemini-dom-v1:0123456789abcdef:assistant:turn:fcf5000011112222",
      text: "clean final answer",
      count: 1,
    },
  );

  // Mid-thinking assistant with only spark-thinking-steps and no message-content returns "".
  const thinkingOnlyResp = element({
    tagName: "model-response",
    children: [
      element({ tagName: "spark-thinking-steps", text: "still reasoning" }),
      element({ tagName: "div", className: "response-footer" }),
    ],
  });
  const turn2 = element({
    tagName: "div",
    id: "fcf5000011113333",
    className: "conversation-container",
    children: [thinkingOnlyResp],
  });
  h.setRoots([turnContainer, turn2]);
  assert.equal(h.adapter.getMessageSnapshot("assistant").text, "");
});

test("user gets exact Gemini result settlement with streaming and later-user isolation | Given paired turns, streaming responses, historical turns, and drifted refs | When getResultSettlementSnapshot runs | Then only exact settled paired turns resolve and drifted refs fail closed", () => {
  const h = harness();
  const makeTurn = (turnId, promptText, answerText, { complete = true, withAssistant = true } = {}) => {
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
      const respChildren = [
        element({
          tagName: "message-content",
          children: [element({ tagName: "div", className: "markdown markdown-main-panel", text: answerText })],
        }),
        element({
          tagName: "div",
          className: complete ? "response-footer complete" : "response-footer",
        }),
      ];
      if (complete) respChildren.push(element({ tagName: "message-actions" }));
      children.push(element({ tagName: "model-response", children: respChildren }));
    }
    return element({
      tagName: "div",
      id: turnId,
      className: "conversation-container",
      children,
    });
  };

  // Streaming turn -> returns null.
  const streamingTurn = makeTurn("turn000000000001", "prompt 1", "partial...", { complete: false });
  h.setRoots([streamingTurn]);
  const userRef1 = `gemini-dom-v1:0123456789abcdef:user:turn:turn000000000001:t${geminiDigest("prompt 1")}`;
  assert.equal(h.adapter.getResultSettlementSnapshot(userRef1), null);

  // Completed turn -> settles cleanly.
  const settledTurn1 = makeTurn("turn000000000001", "prompt 1", "answer 1", { complete: true });
  h.setRoots([settledTurn1]);
  assert.deepEqual(
    JSON.parse(JSON.stringify(h.adapter.getResultSettlementSnapshot(userRef1))),
    {
      ok: true,
      currentNodeRole: "assistant",
      finished: true,
      messageId: "gemini-dom-v1:0123456789abcdef:assistant:turn:turn000000000001",
      userMessageId: userRef1,
      text: "answer 1",
    },
  );

  // Historical turn 1 still settles even while turn 2 is streaming.
  const streamingTurn2 = makeTurn("turn000000000002", "prompt 2", "streaming 2", { complete: false });
  h.setRoots([settledTurn1, streamingTurn2]);
  assert.equal(h.adapter.getResultSettlementSnapshot(userRef1)?.text, "answer 1");

  // Missing assistant inside turn 1 container never steals turn 2's assistant.
  const noAssistantTurn1 = makeTurn("turn000000000001", "prompt 1", "", { withAssistant: false });
  const settledTurn2 = makeTurn("turn000000000002", "prompt 2", "answer 2", { complete: true });
  h.setRoots([noAssistantTurn1, settledTurn2]);
  assert.equal(h.adapter.getResultSettlementSnapshot(userRef1), null);

  // Drifted container id fails closed rather than claiming a different turn; exact turn ref settles through wake.js.
  const driftedTurn1 = makeTurn("turn999999999999", "prompt 1", "recovered answer", { complete: true });
  h.setRoots([driftedTurn1]);
  assert.equal(h.adapter.getResultSettlementSnapshot(userRef1), null);
  h.setRoots([settledTurn1]);
  const candidateStart = wakeSource.indexOf("  function providerDomResultCandidate(");
  const candidateEnd = wakeSource.indexOf("  // Browser workers need no native pane binding", candidateStart);
  assert.ok(candidateStart >= 0 && candidateEnd > candidateStart);
  const providerDomResultCandidate = new Function(
    "ADAPTER", "chatGptDomResultCandidate", "isTurnInProgress",
    `${wakeSource.slice(candidateStart, candidateEnd)}; return providerDomResultCandidate;`,
  )(h.adapter, () => null, () => false);
  const wakeSettled = providerDomResultCandidate({ acceptedUserMessageRef: userRef1 });
  assert.equal(wakeSettled?.ok, true);
  assert.equal(wakeSettled?.text, "answer 1");
  assert.equal(wakeSettled?.messageId, "gemini-dom-v1:0123456789abcdef:assistant:turn:turn000000000001");
  assert.equal(wakeSettled?.userMessageId, userRef1);

  // Cross-session or invalid ref returns null.
  assert.equal(
    h.adapter.getResultSettlementSnapshot(`gemini-dom-v1:fedcba9876543210:user:turn:turn999999999999:t${geminiDigest("prompt 1")}`),
    null,
  );
  assert.equal(h.adapter.getResultSettlementSnapshot("not-a-gemini-ref"), null);
});

test("user preserves Gemini capabilities | Given the Gemini adapter is loaded | When capabilities are read | Then the existing browser actuation capabilities remain available", () => {
  const h = harness();
  assert.equal(h.adapter.capabilities.browserActuation, true);
  assert.equal(h.adapter.capabilities.stopGeneration, true);
});

test("user gets verified Gemini account identity and metadata | Given WIZ_global_data, MAIN-world bridge, SignOutOptions fallbacks, or missing emails | When getAccountObservation runs | Then email hashes consistently, QrtxK stays metadata-only, conflicts fail closed, and missing email returns null", async () => {
  const expectedEmail = "user.name+gemini@example.com";
  const expectedHash = createHash("sha256").update(expectedEmail).digest("hex");

  // 1. WIZ oPEP7c + QrtxK metadata only.
  const h0 = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "User.Name+Gemini@example.com", QrtxK: "0", S06Grb: "102207000000000000000" },
  });
  const obs0 = await h0.adapter.getAccountObservation();
  assert.deepEqual(JSON.parse(JSON.stringify(obs0)), {
    nativeIdentity: `google-account-sha256:${expectedHash}`,
    email: expectedEmail,
    userIndex: "0",
  });

  // Changing QrtxK must NOT change nativeIdentity when email is the same.
  const h1 = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: expectedEmail, QrtxK: "1" },
  });
  const obs1 = await h1.adapter.getAccountObservation();
  assert.equal(obs1.nativeIdentity, obs0.nativeIdentity);
  assert.equal(obs1.userIndex, "1");

  // 2. Isolated-world bridge via h2w_read_gemini_wiz_data.
  const hBridge = harness("https://gemini.google.com/app/0123456789abcdef", {
    onSendMessage(msg, cb) {
      assert.equal(msg.type, "h2w_read_gemini_wiz_data");
      cb({ ok: true, data: { oPEP7c: expectedEmail, QrtxK: "2" } });
    },
  });
  const obsBridge = await hBridge.adapter.getAccountObservation();
  assert.equal(obsBridge.nativeIdentity, `google-account-sha256:${expectedHash}`);
  assert.equal(obsBridge.userIndex, "2");
  assert.equal(hBridge.runtimeMessages.length, 1);

  // 3. SignOutOptions fallback (including hidden top-bar anchor & localized ZH/JA labels).
  const hFallback = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { QrtxK: "0" },
  });
  const hiddenTopBarAccount = element({
    tagName: "a",
    className: "gb_C",
    visible: false,
    attrs: {
      href: "https://accounts.google.com/SignOutOptions?hl=zh-CN&continue=https://gemini.google.com",
      "aria-label": "Google 账号：示例用户 (User.Name+Gemini@example.com)",
    },
  });
  hFallback.setRoots([hiddenTopBarAccount]);
  const obsFallback = await hFallback.adapter.getAccountObservation();
  assert.equal(obsFallback.nativeIdentity, `google-account-sha256:${expectedHash}`);
  assert.equal(obsFallback.email, expectedEmail);

  // 4. Conflicting SignOutOptions emails inside Google account chrome fail closed.
  const hConflict = harness("https://gemini.google.com/app/0123456789abcdef");
  hConflict.setRoots([
    element({
      tagName: "a",
      className: "gb_C",
      attrs: {
        href: "https://accounts.google.com/SignOutOptions?hl=en",
        "aria-label": "Google Account: One (one@example.com)",
      },
    }),
    element({
      tagName: "a",
      className: "gb_C",
      attrs: {
        href: "https://accounts.google.com/SignOutOptions?hl=en",
        "aria-label": "Google Account: Two (two@example.com)",
      },
    }),
  ]);
  const obsConflict = await hConflict.adapter.getAccountObservation();
  assert.deepEqual(JSON.parse(JSON.stringify(obsConflict)), {
    nativeIdentity: null,
    email: null,
    userIndex: null,
    reason: "email_conflict",
  });

  // 5. Missing email fails closed even if QrtxK and S06Grb are present.
  const hMissing = harness("https://gemini.google.com/app/0123456789abcdef", {
    wizGlobalData: { QrtxK: "0", S06Grb: "102207000000000000000" },
  });
  const obsMissing = await hMissing.adapter.getAccountObservation();
  assert.deepEqual(JSON.parse(JSON.stringify(obsMissing)), {
    nativeIdentity: null,
    email: null,
    userIndex: "0",
  });
  assert.equal(await hMissing.adapter.getAccountNativeIdentity(), null);
});

test("user enforces sender origin frame documentId and MAIN-world checks for Gemini WIZ | Given unauthorized frames, foreign senders, missing documentId, or navigated MAIN world | When h2w_read_gemini_wiz_data runs | Then background fails closed, pins documentIds, and MAIN func reads each field once with validation", async () => {
  const handlerStart = backgroundSource.indexOf('  if (msg?.type === "h2w_read_gemini_wiz_data") {');
  const handlerEnd = backgroundSource.indexOf('\n  if (msg?.type === "h2w_get_config") {', handlerStart);
  assert.ok(handlerStart >= 0 && handlerEnd > handlerStart, "h2w_read_gemini_wiz_data handler must exist");
  const handlerSource = backgroundSource.slice(handlerStart, handlerEnd);

  const executeCalls = [];
  let experimentalGeminiEnabled = true;
  const dispatchWiz = new Function(
    "chrome", "configReady", "experimentalSiteEnabled",
    `return async function(msg, sender) {
      return await new Promise((sendResponse) => {
        ${handlerSource}
      });
    };`,
  )(
    {
      runtime: { id: "ext-runtime-id" },
      scripting: {
        async executeScript(spec) {
          executeCalls.push(spec);
          return [{ result: { oPEP7c: "user@example.com", QrtxK: "0" } }];
        },
      },
    },
    Promise.resolve(),
    (site) => site === "gemini" && experimentalGeminiEnabled,
  );

  // Foreign extension id rejected.
  const badId = await dispatchWiz(
    { type: "h2w_read_gemini_wiz_data" },
    { id: "evil-ext", frameId: 0, documentId: "doc-1", url: "https://gemini.google.com/app/0123456789abcdef", tab: { id: 7, url: "https://gemini.google.com/app/0123456789abcdef" } },
  );
  assert.equal(badId.ok, false);
  assert.equal(executeCalls.length, 0);

  // Non-zero frameId rejected.
  const badFrame = await dispatchWiz(
    { type: "h2w_read_gemini_wiz_data" },
    { id: "ext-runtime-id", frameId: 3, documentId: "doc-1", url: "https://evil.example/sub", origin: "https://evil.example", tab: { id: 7, url: "https://gemini.google.com/app/0123456789abcdef" } },
  );
  assert.equal(badFrame.ok, false);
  assert.equal(executeCalls.length, 0);

  // Missing documentId rejected (fail-closed pinning).
  const missingDoc = await dispatchWiz(
    { type: "h2w_read_gemini_wiz_data" },
    { id: "ext-runtime-id", frameId: 0, url: "https://gemini.google.com/app/0123456789abcdef", tab: { id: 7, url: "https://gemini.google.com/app/0123456789abcdef" } },
  );
  assert.equal(missingDoc.ok, false);
  assert.equal(executeCalls.length, 0);

  // Foreign sender.url / origin rejected even if tab.url looks like Gemini.
  const badSenderUrl = await dispatchWiz(
    { type: "h2w_read_gemini_wiz_data" },
    { id: "ext-runtime-id", frameId: 0, documentId: "doc-1", url: "https://evil.example/", origin: "https://evil.example", tab: { id: 7, url: "https://gemini.google.com/app/0123456789abcdef" } },
  );
  assert.equal(badSenderUrl.ok, false);
  assert.equal(executeCalls.length, 0);

  // Valid top-level Gemini document passes and pins target.documentIds.
  const valid = await dispatchWiz(
    { type: "h2w_read_gemini_wiz_data" },
    { id: "ext-runtime-id", frameId: 0, documentId: "doc-42", url: "https://gemini.google.com/app/0123456789abcdef", origin: "https://gemini.google.com", tab: { id: 7, url: "https://gemini.google.com/app/0123456789abcdef" } },
  );
  assert.equal(valid.ok, true);
  assert.equal(executeCalls.length, 1);
  assert.deepEqual(executeCalls[0].target, { tabId: 7, documentIds: ["doc-42"] });
  assert.equal(executeCalls[0].world, "MAIN");

  // MAIN-world func re-checks location.origin and reads oPEP7c / QrtxK once each with validation.
  const runMainFunc = (origin, wizProps) => {
    const counts = { oPEP7c: 0, QrtxK: 0 };
    const wiz = {};
    if (wizProps !== null) {
      Object.defineProperty(wiz, "oPEP7c", {
        enumerable: true,
        get() { counts.oPEP7c += 1; return wizProps.oPEP7c; },
      });
      Object.defineProperty(wiz, "QrtxK", {
        enumerable: true,
        get() { counts.QrtxK += 1; return wizProps.QrtxK; },
      });
    }
    const ctx = vm.createContext({
      location: { origin },
      window: { WIZ_global_data: wizProps === null ? null : wiz },
    });
    const fn = vm.runInContext(`(${executeCalls[0].func.toString()})`, ctx);
    return { res: fn(), counts };
  };

  assert.equal(runMainFunc("https://evil.example", { oPEP7c: "a@example.com", QrtxK: "0" }).res, null);

  const goodMain = runMainFunc("https://gemini.google.com", { oPEP7c: "User@example.com", QrtxK: 1 });
  assert.equal(goodMain.counts.oPEP7c, 1);
  assert.equal(goodMain.counts.QrtxK, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(goodMain.res)), { oPEP7c: "user@example.com", QrtxK: "1" });

  const badMain = runMainFunc("https://gemini.google.com", { oPEP7c: `${"a".repeat(310)}@example.com`, QrtxK: "not-digits" });
  assert.equal(badMain.counts.oPEP7c, 1);
  assert.equal(badMain.counts.QrtxK, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(badMain.res)), { oPEP7c: null, QrtxK: null });
});

test("user rejects conflicting WIZ vs SignOutOptions emails and spoofed SignOutOptions links | Given WIZ and SignOutOptions disagree or SignOutOptions points off-origin | When getAccountObservation runs | Then conflicts and spoofed URLs fail closed while valid emails format like Claude and Grok", async () => {
  // 1. WIZ says a@example.com while valid SignOutOptions anchor says b@example.com -> email_conflict.
  const hConflict = harness("https://gemini.google.com/app/0123456789abcdef", {
    onSendMessage(msg, cb) {
      assert.equal(msg.type, "h2w_read_gemini_wiz_data");
      cb({ ok: true, data: { oPEP7c: "a@example.com", QrtxK: "0" } });
    },
  });
  hConflict.setRoots([
    element({
      tagName: "a",
      className: "gb_C",
      attrs: {
        href: "https://accounts.google.com/SignOutOptions?hl=en",
        "aria-label": "Google Account: Other (b@example.com)",
      },
    }),
  ]);
  const obsConflict = await hConflict.adapter.getAccountObservation();
  assert.deepEqual(JSON.parse(JSON.stringify(obsConflict)), {
    nativeIdentity: null,
    email: null,
    userIndex: "0",
    reason: "email_conflict",
  });

  // 2. Spoofed SignOutOptions substring in query param on foreign origin must never be trusted.
  const hSpoof = harness("https://gemini.google.com/app/0123456789abcdef");
  hSpoof.setRoots([
    element({
      tagName: "a",
      attrs: {
        href: "https://example.org/?continue=accounts.google.com/SignOutOptions",
        "aria-label": "Google Account: Fake (spoof@example.com)",
      },
    }),
  ]);
  const obsSpoof = await hSpoof.adapter.getAccountObservation();
  assert.deepEqual(JSON.parse(JSON.stringify(obsSpoof)), {
    nativeIdentity: null,
    email: null,
    userIndex: null,
  });

  // 3. Valid email formats into display label matching Claude/Grok convention.
  const hValid = harness("https://gemini.google.com/app/0123456789abcdef", {
    onSendMessage(_msg, cb) {
      cb({ ok: true, data: { oPEP7c: "User@example.com", QrtxK: "0" } });
    },
  });
  const obsValid = await hValid.adapter.getAccountObservation();
  assert.equal(obsValid.email, "user@example.com");
  assert.equal(formatPlatformAccountDisplay("gemini", obsValid.email), "gemini-user@example.com");
});

test("user prevents misattributed Gemini settlement on edited, drifted, or ambiguous turns | Given edited prompt, ambiguous duplicate prompts, ordinal ref, or drifted container id | When getResultSettlementSnapshot runs | Then all mismatched or drifted turns fail closed with null", () => {
  const h = harness();
  const makeTurn = (turnId, promptText, answerText, { withContainer = true } = {}) => {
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
    const resp = element({
      tagName: "model-response",
      children: [
        element({
          tagName: "message-content",
          children: [element({ tagName: "div", className: "markdown markdown-main-panel", text: answerText })],
        }),
        element({ tagName: "div", className: "response-footer complete" }),
      ],
    });
    if (!withContainer) return [user, resp];
    return element({
      tagName: "div",
      id: turnId,
      className: "conversation-container",
      children: [user, resp],
    });
  };

  // 1. Exact turn-id hit whose prompt was edited must return null.
  const editedTurn = makeTurn("turn1", "edited prompt", "edited answer");
  h.setRoots([editedTurn]);
  const turn1GoRef = `gemini-dom-v1:0123456789abcdef:user:turn:turn1:t${geminiDigest("go")}`;
  assert.equal(h.adapter.getResultSettlementSnapshot(turn1GoRef), null);

  // 2. Drifted turn-id with two identical "go" prompts is ambiguous -> null.
  h.setRoots([
    makeTurn("turn2", "go", "answer 2"),
    makeTurn("turn3", "go", "answer 3"),
  ]);
  assert.equal(h.adapter.getResultSettlementSnapshot(turn1GoRef), null);

  // 3. Ordinal ref with digest mismatch at ordinal 0 must NOT fall back to ordinal 0.
  const ordinal0GoRef = `gemini-dom-v1:0123456789abcdef:user:0:t${geminiDigest("go")}`;
  h.setRoots([makeTurn("turnA", "other prompt", "other answer")]);
  assert.equal(h.adapter.getResultSettlementSnapshot(ordinal0GoRef), null);

  // 4. Ordinal ref with two "go" prompts is ambiguous -> null.
  h.setRoots([
    makeTurn("turnA", "go", "answer A"),
    makeTurn("turnB", "go", "answer B"),
  ]);
  assert.equal(h.adapter.getResultSettlementSnapshot(ordinal0GoRef), null);

  // 5. Drifted turn-id must also fail closed even when prompt digest happens to match uniquely.
  h.setRoots([makeTurn("turn999", "go", "recovered answer")]);
  assert.equal(h.adapter.getResultSettlementSnapshot(turn1GoRef), null);
});

test("user requires explicit Gemini completion evidence and visible non-status text | Given root data-is-streaming, missing complete footer, role=status placeholder, or hidden message-content | When streaming and settlement checks run | Then incomplete turns stay open, status text is ignored, and visible message-content wins", () => {
  const h = harness();
  const makeContainer = (resp) => element({
    tagName: "div",
    id: "turn1",
    className: "conversation-container",
    children: [
      element({
        tagName: "user-query",
        children: [element({ tagName: "div", className: "query-text", children: [element({ tagName: "p", className: "query-text-line", text: "go" })] })],
      }),
      resp,
    ],
  });
  const ref = `gemini-dom-v1:0123456789abcdef:user:turn:turn1:t${geminiDigest("go")}`;

  // 1. Root data-is-streaming="true" without Stop button or footer stays busy and does not settle.
  const rootStreaming = element({
    tagName: "model-response",
    attrs: { "data-is-streaming": "true" },
    children: [element({ tagName: "message-content", text: "partial" })],
  });
  h.setRoots([makeContainer(rootStreaming)]);
  assert.equal(h.adapter.isResponseStreaming(rootStreaming), true);
  assert.equal(h.adapter.isGenerationInProgress(), true);
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);

  // 2. Missing .response-footer.complete (even with visible message-actions) never settles.
  const incompleteFooter = element({
    tagName: "model-response",
    children: [
      element({ tagName: "message-content", text: "partial" }),
      element({ tagName: "div", className: "response-footer" }),
      element({ tagName: "message-actions" }),
    ],
  });
  h.setRoots([makeContainer(incompleteFooter)]);
  assert.equal(h.adapter.isResponseStreaming(incompleteFooter), true);
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);

  const noFooter = element({
    tagName: "model-response",
    children: [element({ tagName: "message-content", text: "partial" })],
  });
  h.setRoots([makeContainer(noFooter)]);
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);

  // 3. role="status" placeholder ("Working...") is never extracted as final answer.
  const statusOnly = element({
    tagName: "model-response",
    children: [
      element({ tagName: "div", attrs: { role: "status" }, text: "Working..." }),
      element({ tagName: "div", className: "response-footer complete" }),
    ],
  });
  h.setRoots([makeContainer(statusOnly)]);
  assert.equal(h.adapter.getMessageSnapshot("assistant").text, "");
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);

  // 4. Hidden message-content before visible message-content is skipped.
  const hiddenFirst = element({
    tagName: "model-response",
    children: [
      element({ tagName: "message-content", text: "stale hidden", visible: false }),
      element({ tagName: "message-content", text: "visible final", visible: true }),
      element({ tagName: "div", className: "response-footer complete" }),
    ],
  });
  h.setRoots([makeContainer(hiddenFirst)]);
  assert.equal(h.adapter.getMessageSnapshot("assistant").text, "visible final");
  assert.equal(h.adapter.getResultSettlementSnapshot(ref)?.text, "visible final");
});

test("user ignores hidden Gemini answer text under real BaseAdapter visibility | Given offsetParent-preserving hidden styles, hidden attrs, or outer containers with only hidden descendants | When getMessageSnapshot and getResultSettlementSnapshot run | Then hidden text is excluded and only visible answers settle", () => {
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
    querySelector(selector) {
      return collectFromRoots(selector)[0] || null;
    },
    querySelectorAll(selector) {
      return collectFromRoots(selector);
    },
  };
  const window = {};
  const parseInlineStyle = (raw) => {
    const out = {};
    for (const part of String(raw || "").split(";")) {
      const idx = part.indexOf(":");
      if (idx < 0) continue;
      const key = part.slice(0, idx).trim().toLowerCase();
      const val = part.slice(idx + 1).trim();
      if (key) out[key] = val;
    }
    return out;
  };
  const getComputedStyle = (el) => {
    const inline = parseInlineStyle(el?.getAttribute?.("style") || "");
    const objStyle = el?.style || {};
    const custom = el?._computedStyle || {};
    return {
      visibility: custom.visibility ?? objStyle.visibility ?? inline.visibility ?? "visible",
      display: custom.display ?? objStyle.display ?? inline.display ?? "block",
      opacity: custom.opacity ?? objStyle.opacity ?? inline.opacity ?? "1",
    };
  };
  const context = vm.createContext({
    URL,
    TextEncoder,
    Uint8Array,
    crypto: webcrypto,
    globalThis: null,
    document,
    location: new URL("https://gemini.google.com/app/0123456789abcdef"),
    window,
    getComputedStyle,
    CSS: { escape: (value) => String(value).replace(/[^a-zA-Z0-9_-]/g, "\\$&") },
    setTimeout,
    clearTimeout,
  });
  context.globalThis = context;
  vm.runInContext(baseSource, context, { filename: "base.js" });
  vm.runInContext(source, context, { filename: "gemini.js" });
  const adapter = window.__H2W_ADAPTER__;

  const makeTurn = (resp) => element({
    tagName: "div",
    id: "turn1",
    className: "conversation-container",
    children: [
      element({
        tagName: "user-query",
        children: [element({ tagName: "div", className: "query-text", children: [element({ tagName: "p", className: "query-text-line", text: "go" })] })],
      }),
      resp,
    ],
  });
  const ref = `gemini-dom-v1:0123456789abcdef:user:turn:turn1:t${geminiDigest("go")}`;

  // 1. Exact P1-7 DOM: visibility:hidden keeps offsetParent !== null, must be skipped in favor of visible sibling.
  const visibilityHiddenFirst = element({
    tagName: "model-response",
    children: [
      element({
        tagName: "message-content",
        attrs: { style: "visibility:hidden" },
        text: "stale text",
        offsetParent: {},
      }),
      element({ tagName: "message-content", text: "final answer", offsetParent: {} }),
      element({ tagName: "div", className: "response-footer complete", offsetParent: {} }),
    ],
  });
  roots = [makeTurn(visibilityHiddenFirst)];
  assert.equal(adapter.getMessageSnapshot("assistant").text, "final answer");
  assert.equal(adapter.getResultSettlementSnapshot(ref)?.text, "final answer");

  // 2. Outer .model-response-text whose only descendant is hidden must NOT extract hidden descendant text.
  const hiddenCases = [
    { attrs: { style: "visibility:hidden" }, offsetParent: {} },
    { attrs: { style: "display:none" }, offsetParent: {} },
    { attrs: { hidden: "" }, offsetParent: {} },
    { attrs: { "aria-hidden": "true" }, offsetParent: {} },
  ];
  for (const hiddenSpec of hiddenCases) {
    const wrappedHidden = element({
      tagName: "model-response",
      children: [
        element({
          tagName: "div",
          className: "model-response-text",
          offsetParent: {},
          children: [
            element({
              tagName: "message-content",
              text: "stale text",
              ...hiddenSpec,
            }),
          ],
        }),
        element({ tagName: "div", className: "response-footer complete", offsetParent: {} }),
      ],
    });
    roots = [makeTurn(wrappedHidden)];
    assert.equal(adapter.getMessageSnapshot("assistant").text, "");
    assert.equal(adapter.getResultSettlementSnapshot(ref), null);
  }
});

test("user fails closed on Gemini Send and Stop outside known composer wrappers | Given a bare rich-textarea without input-area-v2 or form wrappers alongside page Send and Stop buttons | When composer scope and Send/Stop helpers run | Then composer scope is null and outside buttons are rejected", () => {
  const h = harness();
  const qlEditor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true", role: "textbox" },
  });
  const richTextarea = element({
    tagName: "rich-textarea",
    children: [qlEditor],
  });
  const outsideStopBtn = element({
    tagName: "button",
    attrs: { "aria-label": "停止" },
  });
  const outsideSendBtn = element({
    tagName: "button",
    attrs: { "aria-label": "Send message" },
  });
  const body = element({
    tagName: "body",
    children: [richTextarea, outsideStopBtn, outsideSendBtn],
  });
  h.setRoots([body]);

  assert.equal(h.adapter.getComposerScope(), null);
  assert.equal(h.adapter.getStopButtonCandidates().length, 0);
  assert.equal(h.adapter.getSendButtonCandidates().length, 0);
  assert.equal(h.adapter.isExplicitStopElement(outsideStopBtn), false);
  assert.equal(h.adapter.isSendButton(outsideSendBtn), false);
});

test("user scopes Gemini Send and Stop controls to composer and excludes audio or feedback buttons | Given out-of-composer buttons, Stop audio with stop-button testid, and Submit feedback | When Send and Stop candidates or wake isSendButton run | Then only genuine composer controls match", () => {
  const h = harness();
  const qlEditor = element({
    tagName: "div",
    className: "ql-editor textarea",
    attrs: { contenteditable: "true", role: "textbox" },
  });
  const sendBtn = element({
    tagName: "button",
    className: "send-button",
    attrs: { "aria-label": "Send message" },
    children: [element({ tagName: "mat-icon", attrs: { fonticon: "send" } })],
  });
  const stopAudioBtn = element({
    tagName: "button",
    attrs: { "data-test-id": "stop-button", "aria-label": "Stop audio" },
  });
  const inComposerFeedbackBtn = element({
    tagName: "button",
    attrs: { "aria-label": "Submit feedback" },
  });
  const inputArea = element({
    tagName: "input-area-v2",
    children: [qlEditor, sendBtn, stopAudioBtn, inComposerFeedbackBtn],
  });
  const outsideStopBtn = element({
    tagName: "button",
    attrs: { "aria-label": "停止" },
  });
  const outsideFeedbackBtn = element({
    tagName: "button",
    attrs: { "aria-label": "Submit feedback" },
  });
  h.setRoots([inputArea, outsideStopBtn, outsideFeedbackBtn]);

  const stopCandidates = h.adapter.getStopButtonCandidates();
  assert.equal(stopCandidates.includes(outsideStopBtn), false, "out-of-composer Stop must be excluded");
  assert.equal(stopCandidates.includes(stopAudioBtn), false, "Stop audio must be excluded before data-test-id match");

  const sendCandidates = h.adapter.getSendButtonCandidates();
  assert.equal(sendCandidates.includes(outsideFeedbackBtn), false, "out-of-composer Submit feedback must be excluded");
  assert.equal(sendCandidates.includes(inComposerFeedbackBtn), false, "in-composer Submit feedback must be excluded");
  assert.equal(sendCandidates.length, 1);
  assert.equal(sendCandidates[0], sendBtn);

  // Shared wake.js isSendButton must also reject out-of-composer feedback for Gemini.
  const sendHelperStart = wakeSource.indexOf("  function sendButtonReady(");
  const sendHelperEnd = wakeSource.indexOf("  function findSendButton(", sendHelperStart);
  assert.ok(sendHelperStart >= 0 && sendHelperEnd > sendHelperStart);
  const isSendButton = new Function(
    "ADAPTER", "elementVisible",
    `${wakeSource.slice(sendHelperStart, sendHelperEnd)}; return isSendButton;`,
  )(h.adapter, (el) => h.adapter.elementVisible(el));

  assert.equal(isSendButton(outsideFeedbackBtn), false, "shared wake.js isSendButton must reject out-of-composer Submit feedback");
  assert.equal(isSendButton(inComposerFeedbackBtn), false, "shared wake.js isSendButton must reject in-composer Submit feedback");
  assert.equal(isSendButton(sendBtn), true, "shared wake.js isSendButton must accept genuine composer Send button");
});

test("user invalidates Gemini targets and fails closed on hot-disable | Given Gemini was enabled and cached | When experimentalGeminiEnabled is turned off | Then Gemini caches are cleared and actuation and settlement fail closed", async () => {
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
  const claudeSession = "br_" + "f".repeat(64);
  const convKey = "https://gemini.google.com/app/0123456789abcdef";
  const browserSessionTargets = new Map([
    [geminiSession, {
      provider: "gemini",
      tabId: 55,
      convKey,
      conversationId: "0123456789abcdef",
      projectId: null,
      observationGeneration: 17,
      accountRef: "ba_" + "1".repeat(64),
      accountNativeIdentity: "google-account-sha256:" + "a".repeat(64),
      spaceRef: null,
      lastSeenAt: 1000,
    }],
    [claudeSession, {
      provider: "claude",
      tabId: 56,
      convKey: "https://claude.ai/chat/11111111-2222-3333-4444-555555555555",
      conversationId: "11111111-2222-3333-4444-555555555555",
      projectId: null,
      observationGeneration: 17,
      accountRef: "ba_" + "2".repeat(64),
      spaceRef: null,
      lastSeenAt: 1000,
    }],
  ]);
  const browserTabScopes = new Map([
    [55, { provider: "gemini", sessionRef: geminiSession, observationGeneration: 17 }],
    [56, { provider: "claude", sessionRef: claudeSession, observationGeneration: 17 }],
  ]);

  let CFG = { experimentalZAiEnabled: false, experimentalDeepSeekEnabled: false, experimentalGeminiEnabled: true };
  const sentTabMessages = [];
  const postedEvidence = [];
  const dispatchResults = [];
  const storage = {};
  const chrome = {
    storage: {
      local: {
        async set(obj) { Object.assign(storage, obj); },
        async remove() {},
      },
    },
    tabs: {
      async get(tabId) {
        if (tabId === 55) return { id: 55, url: convKey, status: "complete" };
        throw new Error("missing");
      },
      async query() { return []; },
      async remove() {},
    },
  };

  const bg = new Function(
    "chrome", "CFG", "browserSessionTargets", "browserTabScopes",
    "sentTabMessages", "postedEvidence", "dispatchResults",
    "chatGptConversationInfo", "conversationInfoFromSupportedUrl",
    "setLocale", "normalizeAutomationMode", "defaultManualContinueMessage",
    "syncDynamicContentScripts", "rebuildStreams", "notifyAutomationChanged",
    "configReady", "localHerdrFetch", "browserActuationUrl", "STATE_FETCH_MS",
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
    async function dispatchSetConfig(msg) {
      return await new Promise((sendResponse) => {
        ${setConfigSource}
      });
    }
    async function dispatchBrowserResult(msg) {
      return await new Promise((sendResponse) => {
        ${browserResultSource}
      });
    }
    return { handleBrowserActuation, dispatchSetConfig, dispatchBrowserResult };
    `,
  )(
    chrome, CFG, browserSessionTargets, browserTabScopes,
    sentTabMessages, postedEvidence, dispatchResults,
    () => null, () => null,
    async () => {}, (v) => v || "manual", () => "Continue",
    async () => {}, async () => {}, async () => {},
    Promise.resolve(),
    async (_u, init) => { postedEvidence.push(JSON.parse(init.body)); return { ok: true, json: async () => ({}) }; },
    () => "http://127.0.0.1:1/actuation", 2000,
    async (payload) => { dispatchResults.push(payload); return { result_settled: true }; },
    async () => null,
    async (tabId, payload) => { sentTabMessages.push({ tabId, payload }); return { evidence: { command_accepted: true, resource_available: true } }; },
    (raw) => `${new URL(raw).origin}/*`, new Set(), () => {},
  );

  // Flip experimentalGeminiEnabled -> false via h2w_set_config.
  const cfgResp = await bg.dispatchSetConfig({
    type: "h2w_set_config",
    config: { experimentalGeminiEnabled: false },
  });
  assert.equal(cfgResp.ok, true);
  assert.equal(browserSessionTargets.has(geminiSession), false, "Gemini cached target must be invalidated on disable");
  assert.equal(browserTabScopes.has(55), false, "Gemini tab scope must be invalidated on disable");
  assert.equal(browserSessionTargets.has(claudeSession), true, "non-Gemini target must stay intact");
  assert.equal(browserTabScopes.has(56), true, "non-Gemini tab scope must stay intact");

  // Re-seed stale cache manually to ensure handleBrowserActuation ALSO refuses when disabled.
  browserSessionTargets.set(geminiSession, {
    provider: "gemini",
    tabId: 55,
    convKey,
    conversationId: "0123456789abcdef",
    projectId: null,
    observationGeneration: 17,
    accountRef: "ba_" + "1".repeat(64),
    accountNativeIdentity: "google-account-sha256:" + "a".repeat(64),
    spaceRef: null,
    lastSeenAt: 1000,
  });
  await bg.handleBrowserActuation({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: `ba_${"7".repeat(16)}`,
    dispatch_id: `bd_${"8".repeat(64)}`,
    operation: "herdr_mcp.browser_dispatch.stop",
    expected_generation: 17,
    params: { provider: "gemini", session_ref: geminiSession, canonical_url: convKey },
  });
  assert.equal(sentTabMessages.length, 0, "disabled Gemini must not dispatch actuation to tab");
  assert.equal(postedEvidence[0]?.result?.error, "browser_provider_disabled");

  // Also verify cached target without params.provider still fails with browser_provider_disabled.
  postedEvidence.length = 0;
  browserSessionTargets.set(geminiSession, {
    provider: "gemini",
    tabId: 55,
    convKey,
    conversationId: "0123456789abcdef",
    projectId: null,
    observationGeneration: 17,
    accountRef: "ba_" + "1".repeat(64),
    accountNativeIdentity: "google-account-sha256:" + "a".repeat(64),
    spaceRef: null,
    lastSeenAt: 1000,
  });
  await bg.handleBrowserActuation({
    protocol: "herdr-browser-actuation/v1",
    actuation_id: `ba_${"a".repeat(16)}`,
    dispatch_id: `bd_${"b".repeat(64)}`,
    operation: "herdr_mcp.browser_dispatch.stop",
    expected_generation: 17,
    params: { session_ref: geminiSession, canonical_url: convKey },
  });
  assert.equal(sentTabMessages.length, 0, "disabled Gemini cached target without params.provider must not dispatch");
  assert.equal(postedEvidence[0]?.result?.error, "browser_provider_disabled");
  assert.equal(browserSessionTargets.has(geminiSession), false, "cached Gemini target must be evicted on disabled check");

  // Pending settlement report for Gemini must also be rejected when disabled.
  const resultResp = await bg.dispatchBrowserResult({
    type: "h2w_browser_result",
    dispatch_id: `bd_${"9".repeat(64)}`,
    provider: "gemini",
    session_ref: geminiSession,
    generation: 17,
    accepted_user_message_ref: "gemini-dom-v1:0123456789abcdef:user:turn:turn1",
    assistant_message_ref: "gemini-dom-v1:0123456789abcdef:assistant:turn:turn1",
    assistant_text: "answer",
  });
  assert.equal(resultResp.ok, false);
  assert.equal(dispatchResults.length, 0, "disabled Gemini must not post dispatch result");
});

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
} = {}) {
  const assignments = new Map();
  const browserResults = [];
  const insertMainCalls = [];
  let fakeNow = 100000;
  const DateShim = { now: () => fakeNow };
  const wait = async (ms = 0) => {
    fakeNow += Math.max(Number(ms) || 0, 0);
    if (typeof onWait === "function") await onWait(ms, fakeNow);
  };
  const chrome = {
    runtime: {
      lastError: null,
      sendMessage(msg, cb) {
        if (msg?.type === "h2w_insert_main") {
          insertMainCalls.push(msg);
          const el = h.document.querySelector(msg.selector);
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
    "ADAPTER", "document", "location", "chrome", "sendBg", "wait", "Date",
    "KeyboardEvent", "Event", "crypto", "TextEncoder", "Uint8Array",
    "registeredBrowserSessionRef", "registeredBrowserGeneration", "registeredConvKey",
    "acceptedDispatchAssignments", "insertMainCalls",
    `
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
    const registerCurrentConversation = async () => {};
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
      providerDomResultCandidate,
    };
    `,
  );

  const runtime = factory(
    h.adapter,
    h.document,
    h.location,
    chrome,
    sendBg,
    wait,
    DateShim,
    class KeyboardEvent { constructor(type, init) { this.type = type; Object.assign(this, init); } },
    class Event { constructor(type, init) { this.type = type; Object.assign(this, init); } },
    webcrypto,
    TextEncoder,
    Uint8Array,
    sessionRef,
    generation,
    h.adapter.getConversationKey(),
    assignments,
    insertMainCalls,
  );

  return {
    ...runtime,
    assignments,
    browserResults,
    insertMainCalls,
    advanceNow(ms) { fakeNow += ms; },
  };
}

function makeGeminiTurn(turnId, promptText, answerText, { complete = true, withAssistant = true } = {}) {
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
    const respChildren = [
      element({
        tagName: "message-content",
        children: [element({ tagName: "div", className: "markdown markdown-main-panel", text: answerText })],
      }),
      element({
        tagName: "div",
        className: complete ? "response-footer complete" : "response-footer",
      }),
    ];
    children.push(element({ tagName: "model-response", children: respChildren }));
  }
  return element({
    tagName: "div",
    id: turnId,
    className: "conversation-container",
    children,
  });
}

test("user rejects Gemini settlement when exact turn id is missing or ordinal ref is supplied | Given t1 and t2 with identical prompt text go where DOM rebuild leaves only t1 or an ordinal ref is queried | When getResultSettlementSnapshot and observeBrowserResultSettlement run | Then settlement returns null and never claims t1 old reply", async () => {
  const h = harness();
  const rt = makeGeminiWakeRuntime(h);
  const t1 = makeGeminiTurn("t1", "go", "old reply", { complete: true });
  h.setRoots([t1]);

  const acceptedT2Ref = `gemini-dom-v1:0123456789abcdef:user:turn:t2:t${geminiDigest("go")}`;
  rt.assignments.set("br_" + "e".repeat(64), {
    dispatchId: "bd_" + "1".repeat(64),
    generation: 17,
    acceptedUserMessageRef: acceptedT2Ref,
    reportedAssistantRef: null,
  });

  assert.equal(h.adapter.getResultSettlementSnapshot(acceptedT2Ref), null);
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
  rt.advanceNow(1050);
  assert.equal(await rt.observeBrowserResultSettlement({ immediate: true }), false);
  assert.equal(rt.browserResults.length, 0);

  // Ordinal ref with edited turn 0 and matching turn 1 must also fail closed.
  const turn0Edited = makeGeminiTurn("turn0", "edited", "r0", { complete: true });
  const turn1Go = makeGeminiTurn("turn1", "go", "r1", { complete: true });
  h.setRoots([turn0Edited, turn1Go]);
  const ordinal0Ref = `gemini-dom-v1:0123456789abcdef:user:0:t${geminiDigest("go")}`;
  assert.equal(h.adapter.getResultSettlementSnapshot(ordinal0Ref), null);
});

test("user accepts Gemini submit only when a new turn container id appears after baseline | Given existing turn t1 with prompt go and old reply | When submit runs and DOM only renames or rerenders t1 to t8 or prepends historical turn t0 | Then performBrowserActuationCommand keeps accepted_message_observed false and never settles old reply while a real new turn t2 is accepted", async () => {
  const makeComposerDom = (onSend) => {
    const qlEditor = element({
      tagName: "div",
      className: "ql-editor textarea",
      attrs: { contenteditable: "true", role: "textbox" },
    });
    const sendBtn = element({
      tagName: "button",
      className: "send-button",
      attrs: { "aria-label": "Send message" },
      children: [element({ tagName: "mat-icon", attrs: { fonticon: "send" } })],
      onClick: () => {
        qlEditor.innerText = "";
        onSend();
      },
    });
    const inputArea = element({
      tagName: "input-area-v2",
      children: [element({ tagName: "rich-textarea", children: [qlEditor] }), sendBtn],
    });
    return { inputArea };
  };

  // Case A: in-place rename t1 -> t8
  {
    const h = harness();
    const t1 = makeGeminiTurn("t1", "go", "old reply", { complete: true });
    const { inputArea } = makeComposerDom(() => {
      t1.id = "t8";
    });
    h.setRoots([t1, inputArea]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand({
      dispatch_id: "bd_" + "2".repeat(64),
      operation: "herdr_mcp.browser_dispatch.submit",
      expected_generation: 17,
      params: { session_ref: "br_" + "e".repeat(64), message: "go" },
    });
    assert.equal(ev.accepted_message_observed, false);
    assert.equal(ev.generation_owner, null);
    assert.equal(rt.assignments.size, 0);
  }

  // Case B: full re-render replacing t1 with new container instance t8
  {
    const h = harness();
    const t1 = makeGeminiTurn("t1", "go", "old reply", { complete: true });
    const { inputArea } = makeComposerDom(() => {
      const rerendered = makeGeminiTurn("t8", "go", "old reply", { complete: true });
      h.setRoots([rerendered, inputArea]);
    });
    h.setRoots([t1, inputArea]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand({
      dispatch_id: "bd_" + "3".repeat(64),
      operation: "herdr_mcp.browser_dispatch.submit",
      expected_generation: 17,
      params: { session_ref: "br_" + "e".repeat(64), message: "go" },
    });
    assert.equal(ev.accepted_message_observed, false);
    assert.equal(ev.generation_owner, null);
  }

  // Case C: prepending historical turn t0 before t1 (same text "go")
  {
    const h = harness();
    const t1 = makeGeminiTurn("t1", "go", "old reply", { complete: true });
    const { inputArea } = makeComposerDom(() => {
      const t0 = makeGeminiTurn("t0", "earlier", "earlier reply", { complete: true });
      h.setRoots([t0, t1, inputArea]);
    });
    h.setRoots([t1, inputArea]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand({
      dispatch_id: "bd_" + "4".repeat(64),
      operation: "herdr_mcp.browser_dispatch.submit",
      expected_generation: 17,
      params: { session_ref: "br_" + "e".repeat(64), message: "go" },
    });
    assert.equal(ev.accepted_message_observed, false);
    assert.equal(ev.generation_owner, null);
  }

  // Positive control: genuinely appended new turn t2
  {
    const h = harness();
    const t1 = makeGeminiTurn("t1", "go", "old reply", { complete: true });
    const { inputArea } = makeComposerDom(() => {
      const t2 = makeGeminiTurn("t2", "go", "new reply", { complete: true });
      h.setRoots([t1, t2, inputArea]);
    });
    h.setRoots([t1, inputArea]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand({
      dispatch_id: "bd_" + "5".repeat(64),
      operation: "herdr_mcp.browser_dispatch.submit",
      expected_generation: 17,
      params: { session_ref: "br_" + "e".repeat(64), message: "go" },
    });
    assert.equal(ev.accepted_message_observed, true);
    assert.equal(ev.generation_owner, 17);
    assert.equal(
      ev.result?.accepted_user_message_ref,
      `gemini-dom-v1:0123456789abcdef:user:turn:t2:t${geminiDigest("go")}`,
    );
  }
});

test("user preserves opacity fade-in text and collects all visible Gemini message-content parts | Given inline opacity zero spans, computed visibility overriding inline style, and multiple visible message-content parts | When assistant text extraction and settlement run | Then fade-in words are not truncated and all visible message-content parts are joined in order", () => {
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
  const parseInlineStyle = (raw) => {
    const out = {};
    for (const part of String(raw || "").split(";")) {
      const idx = part.indexOf(":");
      if (idx < 0) continue;
      const key = part.slice(0, idx).trim().toLowerCase();
      const val = part.slice(idx + 1).trim();
      if (key) out[key] = val;
    }
    return out;
  };
  const getComputedStyle = (el) => {
    const inline = parseInlineStyle(el?.getAttribute?.("style") || "");
    const objStyle = el?.style || {};
    const custom = el?._computedStyle || {};
    return {
      visibility: custom.visibility ?? objStyle.visibility ?? inline.visibility ?? "visible",
      display: custom.display ?? objStyle.display ?? inline.display ?? "block",
      opacity: custom.opacity ?? objStyle.opacity ?? inline.opacity ?? "1",
    };
  };
  const ctx = vm.createContext({
    URL, TextEncoder, Uint8Array, crypto: webcrypto, globalThis: null,
    document: {
      querySelector: (s) => collectFromRoots(s)[0] || null,
      querySelectorAll: (s) => collectFromRoots(s),
    },
    location: new URL("https://gemini.google.com/app/0123456789abcdef"),
    window: {},
    getComputedStyle,
    CSS: { escape: (v) => String(v).replace(/[^a-zA-Z0-9_-]/g, "\\$&") },
    setTimeout, clearTimeout,
  });
  ctx.globalThis = ctx;
  vm.runInContext(baseSource, ctx, { filename: "base.js" });
  vm.runInContext(source, ctx, { filename: "gemini.js" });
  const adapter = ctx.window.__H2W_ADAPTER__;

  const makeTurnWithResp = (resp) => element({
    tagName: "div",
    id: "turn1",
    className: "conversation-container",
    children: [
      element({
        tagName: "user-query",
        children: [element({ tagName: "div", className: "query-text", children: [element({ tagName: "p", className: "query-text-line", text: "go" })] })],
      }),
      resp,
    ],
  });
  const ref = `gemini-dom-v1:0123456789abcdef:user:turn:turn1:t${geminiDigest("go")}`;

  // Case 1: inline style="opacity:0" while computed opacity is 0.5 or 0 -> NOT must never be dropped.
  const fadingSpan = element({
    tagName: "span",
    attrs: { style: "opacity:0" },
    computedStyle: { opacity: "0.5" },
    offsetParent: {},
    childNodes: [{ nodeType: 3, nodeValue: "NOT" }],
  });
  const fadeResp = element({
    tagName: "model-response",
    offsetParent: {},
    children: [
      element({
        tagName: "message-content",
        offsetParent: {},
        childNodes: [
          { nodeType: 3, nodeValue: "Do " },
          fadingSpan,
          { nodeType: 3, nodeValue: " deploy" },
        ],
      }),
      element({ tagName: "div", className: "response-footer complete", offsetParent: {} }),
    ],
  });
  roots = [makeTurnWithResp(fadeResp)];
  assert.equal(adapter.extractAssistantText(fadeResp), "Do NOT deploy");
  assert.equal(adapter.getResultSettlementSnapshot(ref)?.text, "Do NOT deploy");

  fadingSpan._computedStyle = { opacity: "0" };
  assert.equal(adapter.extractAssistantText(fadeResp), "Do NOT deploy");

  // Case 2: computed visibility:visible overrides inline style="visibility:hidden".
  const computedVisibleResp = element({
    tagName: "model-response",
    offsetParent: {},
    children: [
      element({
        tagName: "message-content",
        attrs: { style: "visibility:hidden" },
        computedStyle: { visibility: "visible", display: "block" },
        offsetParent: {},
        text: "recovered by class",
      }),
      element({ tagName: "div", className: "response-footer complete", offsetParent: {} }),
    ],
  });
  roots = [makeTurnWithResp(computedVisibleResp)];
  assert.equal(adapter.extractAssistantText(computedVisibleResp), "recovered by class");

  // Case 3: multiple visible <message-content> parts must all be collected in order.
  const multiPartResp = element({
    tagName: "model-response",
    offsetParent: {},
    children: [
      element({ tagName: "message-content", offsetParent: {}, text: "Do" }),
      element({ tagName: "message-content", offsetParent: {}, text: "NOT deploy" }),
      element({ tagName: "div", className: "response-footer complete", offsetParent: {} }),
    ],
  });
  roots = [makeTurnWithResp(multiPartResp)];
  assert.equal(adapter.extractAssistantText(multiPartResp), "Do NOT deploy");
  assert.equal(adapter.getResultSettlementSnapshot(ref)?.text, "Do NOT deploy");
});

test("user requires visible complete final Gemini footer and visible message-content text | Given a hidden complete footer followed by a visible incomplete footer or a complete footer with Copy response and no message-content | When streaming and settlement checks run | Then incomplete turns stay streaming and footer chrome text is never settled as an answer", () => {
  const h = harness();
  const makeContainer = (resp) => element({
    tagName: "div",
    id: "turn1",
    className: "conversation-container",
    children: [
      element({
        tagName: "user-query",
        children: [element({ tagName: "div", className: "query-text", children: [element({ tagName: "p", className: "query-text-line", text: "go" })] })],
      }),
      resp,
    ],
  });
  const ref = `gemini-dom-v1:0123456789abcdef:user:turn:turn1:t${geminiDigest("go")}`;

  // Case 1: hidden complete footer followed by visible incomplete footer -> still streaming, never settles.
  const hiddenCompleteThenIncomplete = element({
    tagName: "model-response",
    children: [
      element({ tagName: "message-content", text: "partial" }),
      element({ tagName: "div", className: "response-footer complete", attrs: { hidden: "" }, visible: false }),
      element({ tagName: "div", className: "response-footer", visible: true }),
    ],
  });
  h.setRoots([makeContainer(hiddenCompleteThenIncomplete)]);
  assert.equal(h.adapter.isResponseStreaming(hiddenCompleteThenIncomplete), true);
  assert.equal(h.adapter.hasExplicitResponseCompletion(hiddenCompleteThenIncomplete), false);
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);

  // Case 2: complete footer containing "Copy response" without any message-content -> never falls back to footer text.
  const footerOnly = element({
    tagName: "model-response",
    children: [
      element({ tagName: "div", className: "response-footer complete", text: "Copy response" }),
    ],
  });
  h.setRoots([makeContainer(footerOnly)]);
  assert.equal(h.adapter.extractAssistantText(footerOnly), "");
  assert.equal(h.adapter.getResultSettlementSnapshot(ref), null);
});

test("user blocks unsafe Gemini Send and Stop controls across full actuation path | Given Cancel send-button, plain form Stop button, editorless input-area-container Stop button, or bare rich-textarea | When performBrowserActuationCommand runs | Then Cancel is never clicked, non-composer Stop is rejected, and bare editor fails closed without insertion or Enter", async () => {
  // Case 1: button.send-button[aria-label="Cancel response"] inside input-area-v2
  {
    const h = harness();
    const qlEditor = element({
      tagName: "div",
      className: "ql-editor textarea",
      attrs: { contenteditable: "true", role: "textbox" },
    });
    const cancelSendBtn = element({
      tagName: "button",
      className: "send-button",
      attrs: { "aria-label": "Cancel response" },
    });
    const bareClassSendBtn = element({
      tagName: "button",
      className: "send-button",
    });
    const inputArea = element({
      tagName: "input-area-v2",
      children: [element({ tagName: "rich-textarea", children: [qlEditor] }), cancelSendBtn, bareClassSendBtn],
    });
    h.setRoots([inputArea]);
    const rt = makeGeminiWakeRuntime(h);
    assert.equal(rt.isSendButton(cancelSendBtn), false);
    assert.equal(h.adapter.isSendButton(cancelSendBtn), false);
    assert.equal(h.adapter.isSendButton(bareClassSendBtn), false);
    assert.equal(h.adapter.getSendButtonCandidates().length, 0);
    assert.equal(cancelSendBtn._clicks, 0);
  }

  // Case 2: plain <form> containing Quill editor and button[aria-label="停止"]
  {
    const h = harness();
    const qlEditor = element({
      tagName: "div",
      className: "ql-editor textarea",
      attrs: { contenteditable: "true", role: "textbox" },
    });
    const stopBtn = element({
      tagName: "button",
      attrs: { "aria-label": "停止" },
    });
    const form = element({
      tagName: "form",
      children: [qlEditor, stopBtn],
    });
    h.setRoots([form]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.stop",
      expected_generation: 17,
      params: { session_ref: "br_" + "e".repeat(64) },
    });
    assert.equal(ev.rejected, true);
    assert.equal(ev.generation_stopped, false);
    assert.equal(stopBtn._clicks, 0);
  }

  // Case 3: .input-area-container without Quill editor, only Stop button
  {
    const h = harness();
    const stopBtn = element({
      tagName: "button",
      attrs: { "aria-label": "停止" },
    });
    const container = element({
      tagName: "div",
      className: "input-area-container",
      children: [stopBtn],
    });
    h.setRoots([container]);
    const rt = makeGeminiWakeRuntime(h);
    const ev = await rt.performBrowserActuationCommand({
      operation: "herdr_mcp.browser_dispatch.stop",
      expected_generation: 17,
      params: { session_ref: "br_" + "e".repeat(64) },
    });
    assert.equal(ev.rejected, true);
    assert.equal(ev.generation_stopped, false);
    assert.equal(stopBtn._clicks, 0);
  }

  // Case 4: bare <rich-textarea> without input-area-v2 or .input-area-container -> full submit fails closed
  {
    const h = harness();
    const qlEditor = element({
      tagName: "div",
      className: "ql-editor textarea",
      attrs: { contenteditable: "true", role: "textbox" },
    });
    const richTextarea = element({
      tagName: "rich-textarea",
      children: [qlEditor],
    });
    h.setRoots([richTextarea]);
    const rt = makeGeminiWakeRuntime(h);
    assert.equal(h.adapter.getInputEl(), null);
    assert.equal(h.adapter.getWatchMainWorldSelector(), null);
    const ev = await rt.performBrowserActuationCommand({
      dispatch_id: "bd_" + "6".repeat(64),
      operation: "herdr_mcp.browser_dispatch.submit",
      expected_generation: 17,
      params: { session_ref: "br_" + "e".repeat(64), message: "hello" },
    });
    assert.equal(ev.rejected, true);
    assert.equal(ev.command_accepted, false);
    assert.equal(rt.insertMainCalls.length, 0);
    assert.equal(qlEditor._events.length, 0);
  }
});

test("user accepts only clean-boundary SignOutOptions emails inside Google account chrome | Given SignOutOptionsPreview paths, in-response SignOutOptions links, or apostrophe emails like o'connor@example.com | When getAccountObservation runs without WIZ data | Then spoofed paths, conversation links, and malformed emails fail closed without truncation", async () => {
  // 1. /SignOutOptionsPreview path inside chrome must fail closed.
  const hPreview = harness();
  hPreview.setRoots([
    element({
      tagName: "header",
      children: [
        element({
          tagName: "a",
          className: "gb_C",
          attrs: {
            href: "https://accounts.google.com/SignOutOptionsPreview",
            "aria-label": "other@example.org",
          },
        }),
      ],
    }),
  ]);
  const obsPreview = await hPreview.adapter.getAccountObservation();
  assert.equal(obsPreview.nativeIdentity, null);
  assert.equal(obsPreview.email, null);

  // 2. SignOutOptions link inside model-response must be excluded even with gb_ class.
  const hInResponse = harness();
  hInResponse.setRoots([
    element({
      tagName: "model-response",
      children: [
        element({
          tagName: "message-content",
          children: [
            element({
              tagName: "a",
              className: "gb_C",
              attrs: {
                href: "https://accounts.google.com/SignOutOptions",
                "aria-label": "other@example.org",
              },
            }),
          ],
        }),
      ],
    }),
  ]);
  const obsInResponse = await hInResponse.adapter.getAccountObservation();
  assert.equal(obsInResponse.nativeIdentity, null);
  assert.equal(obsInResponse.email, null);

  // 3. Apostrophe email "Person (o'connor@example.com)" must fail closed, never truncate to connor@example.com.
  const hApostrophe = harness();
  hApostrophe.setRoots([
    element({
      tagName: "header",
      children: [
        element({
          tagName: "a",
          className: "gb_C",
          attrs: {
            href: "https://accounts.google.com/SignOutOptions?hl=en",
            "aria-label": "Google Account: Person (o'connor@example.com)",
          },
        }),
      ],
    }),
  ]);
  const obsApostrophe = await hApostrophe.adapter.getAccountObservation();
  assert.equal(obsApostrophe.nativeIdentity, null);
  assert.equal(obsApostrophe.email, null);

  // 4. Bare SignOutOptions link outside account chrome must fail closed.
  const hBare = harness();
  hBare.setRoots([
    element({
      tagName: "main",
      children: [
        element({
          tagName: "a",
          attrs: {
            href: "https://accounts.google.com/SignOutOptions?hl=en",
            "aria-label": "person@example.com",
          },
        }),
      ],
    }),
  ]);
  const obsBare = await hBare.adapter.getAccountObservation();
  assert.equal(obsBare.nativeIdentity, null);
  assert.equal(obsBare.email, null);

  // 5. Valid chrome link with clean-boundary email succeeds.
  const hValid = harness();
  hValid.setRoots([
    element({
      tagName: "header",
      children: [
        element({
          tagName: "a",
          className: "gb_C",
          attrs: {
            href: "https://accounts.google.com/SignOutOptions?hl=en",
            "aria-label": "Google Account: Person (person@example.com)",
          },
        }),
      ],
    }),
  ]);
  const obsValid = await hValid.adapter.getAccountObservation();
  assert.equal(obsValid.email, "person@example.com");
  assert.ok(obsValid.nativeIdentity?.startsWith("google-account-sha256:"));
});

test("user reports non-experimental browser results without awaiting configReady | Given configReady remains pending | When h2w_browser_result runs for ChatGPT, Claude, Grok, and Gemini | Then ChatGPT, Claude, and Grok settle immediately while experimental Gemini awaits configReady", async () => {
  const registryStart = backgroundSource.indexOf("const UUID_RE =");
  const registryEnd = backgroundSource.indexOf("\nconst RETIRED_DYNAMIC_CONTENT_SCRIPT_IDS =", registryStart);
  const tabUrlsStart = backgroundSource.indexOf("function experimentalSiteEnabled(");
  const tabUrlsEnd = backgroundSource.indexOf("\nfunction hostPermissionPatternForUrl(", tabUrlsStart);
  const handlerStart = backgroundSource.indexOf('  if (msg?.type === "h2w_browser_result") {');
  const handlerEnd = backgroundSource.indexOf('\n  if (msg?.type === "h2w_turn_ended") {', handlerStart);
  assert.ok(registryStart >= 0 && registryEnd > registryStart);
  assert.ok(tabUrlsStart >= 0 && tabUrlsEnd > tabUrlsStart);
  assert.ok(handlerStart >= 0 && handlerEnd > handlerStart);

  let resolveConfig;
  const configReady = new Promise((resolve) => { resolveConfig = resolve; });
  const posted = [];
  const CFG = { experimentalGeminiEnabled: false };

  const dispatchResult = new Function(
    "CFG", "configReady", "browserSessionTargets", "browserTabScopes",
    "invalidateProviderBrowserTargets", "postBrowserDispatchResult",
    "chatGptConversationInfo", "conversationInfoFromSupportedUrl",
    `
    ${backgroundSource.slice(registryStart, registryEnd)}
    ${backgroundSource.slice(tabUrlsStart, tabUrlsEnd)}
    return async function(msg) {
      return await new Promise((sendResponse) => {
        ${backgroundSource.slice(handlerStart, handlerEnd)}
      });
    };
    `,
  )(
    CFG,
    configReady,
    new Map(),
    new Map(),
    () => {},
    async (payload) => { posted.push(payload); return { result_settled: true }; },
    () => null,
    () => null,
  );

  const makeMsg = (provider, i) => ({
    type: "h2w_browser_result",
    dispatch_id: "bd_" + String(i).repeat(64),
    provider,
    session_ref: "br_" + String(i).repeat(64),
    generation: 17,
    accepted_user_message_ref: `${provider}-user-1`,
    assistant_message_ref: `${provider}-assistant-1`,
    assistant_text: "answer",
  });

  // Non-experimental providers must resolve immediately without waiting for configReady.
  for (const [idx, provider] of ["chatgpt", "claude", "grok"].entries()) {
    const res = await Promise.race([
      dispatchResult(makeMsg(provider, idx + 1)),
      new Promise((resolve) => setTimeout(() => resolve({ timedOut: true }), 20)),
    ]);
    assert.equal(res?.timedOut, undefined, `${provider} must not await configReady`);
    assert.equal(res?.ok, true, `${provider} must settle immediately`);
  }
  assert.equal(posted.length, 3);

  // Experimental Gemini must wait for configReady, then reject when disabled.
  let geminiSettled = false;
  const geminiPromise = dispatchResult(makeMsg("gemini", 4)).then((res) => {
    geminiSettled = true;
    return res;
  });
  await new Promise((resolve) => setTimeout(resolve, 20));
  assert.equal(geminiSettled, false, "experimental Gemini must await configReady");
  resolveConfig();
  const geminiRes = await geminiPromise;
  assert.equal(geminiRes.ok, false);
  assert.equal(geminiRes.error, "experimental-site-disabled");
});
