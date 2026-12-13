import test from "node:test";
import assert from "node:assert/strict";
import { createHash, webcrypto } from "node:crypto";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const source = readFileSync(new URL("../extension/content/injector/gemini.js", import.meta.url), "utf8");

function geminiDigest(text) {
  const canonical = String(text).replace(/[\u00a0\ufeff]/g, " ").split(/\s+/u).filter(Boolean).join(" ");
  let hash = 0x811c9dc5;
  for (const byte of new TextEncoder().encode(canonical)) {
    hash ^= byte;
    hash = Math.imul(hash, 0x01000193) >>> 0;
  }
  return hash.toString(16).padStart(8, "0");
}

function splitTopLevelSelectors(selectorList) {
  return String(selectorList || "").split(",").map((s) => s.trim()).filter(Boolean);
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
  const parts = String(selector || "").trim().split(/\s+/).filter(Boolean);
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
  parentElement = null,
  children = [],
} = {}) {
  const mergedAttrs = { ...attrs };
  if (id && mergedAttrs.id == null) mergedAttrs.id = id;
  if (className && mergedAttrs.class == null) mergedAttrs.class = className;

  const node = {
    tagName: tagName.toLowerCase(),
    id: mergedAttrs.id || "",
    className: mergedAttrs.class || "",
    visible,
    parentElement,
    children: [],
    _ownText: text,
    get classList() {
      const tokens = new Set(String(node.className || "").split(/\s+/).filter(Boolean));
      return { contains: (token) => tokens.has(token) };
    },
    get innerText() {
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
    getAttribute(name) {
      if (name === "id" && node.id) return node.id;
      if (name === "class" && node.className) return node.className;
      return mergedAttrs[name] ?? null;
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

  for (const child of children) {
    child.parentElement = node;
    node.children.push(child);
  }
  return node;
}

function harness(url = "https://gemini.google.com/app/0123456789abcdef", options = {}) {
  const selectors = new Map();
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
      if (selectors.has(selector)) return (selectors.get(selector) || [])[0] || null;
      return collectFromRoots(selector)[0] || null;
    },
    querySelectorAll(selector) {
      if (selectors.has(selector)) return selectors.get(selector) || [];
      return collectFromRoots(selector);
    },
  };
  const location = new URL(url);
  const window = {};
  if (options.wizGlobalData !== undefined) {
    window.WIZ_global_data = options.wizGlobalData;
  }
  class BaseAdapter {
    elementVisible(candidate) { return Boolean(candidate?.visible); }
  }
  const registerH2WAdapter = (adapter) => {
    window.__H2W_ADAPTER__ = adapter;
    return adapter;
  };
  const runtimeMessages = [];
  const chrome = options.chrome || (options.onSendMessage
    ? {
        runtime: {
          lastError: null,
          sendMessage(msg, cb) {
            runtimeMessages.push(msg);
            options.onSendMessage(msg, cb);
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
    ...(chrome ? { chrome } : {}),
  });
  context.globalThis = context;
  vm.runInContext(source, context, { filename: "gemini.js" });
  return {
    adapter: window.__H2W_ADAPTER__,
    location,
    window,
    runtimeMessages,
    set(selector, values) {
      selectors.set(selector, Array.isArray(values) ? values : [values]);
    },
    setRoots(nodes) {
      roots = Array.isArray(nodes) ? nodes : [nodes];
    },
  };
}

test("user gets canonical Gemini session identity | Given valid and invalid /app, /u/<n>/app, Spark, and Gem URLs | When session identity methods run | Then valid 16-hex and Spark routes canonicalize and invalid routes fail closed", () => {
  const validCases = [
    ["https://gemini.google.com/app/0123456789abcdef", "https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
    ["https://gemini.google.com/app/0123456789abcdef/?hl=en#top", "https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
    ["https://gemini.google.com/u/0/app/0123456789abcdef", "https://gemini.google.com/app/0123456789abcdef", "0123456789abcdef"],
    ["https://gemini.google.com/u/99/app/fedcba9876543210/?pageId=none", "https://gemini.google.com/app/fedcba9876543210", "fedcba9876543210"],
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

test("user gets exact Gemini result settlement with streaming and later-user isolation | Given paired turns, streaming responses, historical turns, and drifted refs | When getResultSettlementSnapshot runs | Then only settled paired turns resolve and digest recovery works", () => {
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

  // Drifted container id recovers via text digest.
  const driftedTurn1 = makeTurn("turn999999999999", "prompt 1", "recovered answer", { complete: true });
  h.setRoots([driftedTurn1]);
  const recovered = h.adapter.getResultSettlementSnapshot(userRef1);
  assert.equal(recovered?.ok, true);
  assert.equal(recovered?.text, "recovered answer");
  assert.equal(recovered?.messageId, "gemini-dom-v1:0123456789abcdef:assistant:turn:turn999999999999");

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

  // 1. Direct WIZ_global_data.oPEP7c + QrtxK metadata only.
  const h0 = harness("https://gemini.google.com/u/0/app/0123456789abcdef", {
    wizGlobalData: { oPEP7c: "User.Name+Gemini@example.com", QrtxK: "0", S06Grb: "102207000000000000000" },
  });
  const obs0 = await h0.adapter.getAccountObservation();
  assert.deepEqual(JSON.parse(JSON.stringify(obs0)), {
    nativeIdentity: `google-account-sha256:${expectedHash}`,
    email: expectedEmail,
    userIndex: "0",
  });

  // Changing QrtxK must NOT change nativeIdentity when email is the same.
  const h1 = harness("https://gemini.google.com/u/1/app/0123456789abcdef", {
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

  // 4. Conflicting SignOutOptions emails fail closed.
  const hConflict = harness("https://gemini.google.com/app/0123456789abcdef");
  hConflict.setRoots([
    element({
      tagName: "a",
      attrs: {
        href: "https://accounts.google.com/SignOutOptions?hl=en",
        "aria-label": "Google Account: One (one@example.com)",
      },
    }),
    element({
      tagName: "a",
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
  const hMissing = harness("https://gemini.google.com/u/0/app/0123456789abcdef", {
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
