import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { captureImageArtifactNative, captureWebArtifactNative, getNativeExtensionOwnerStatus, localHerdrFetch, openLocalHerdrStream, resetLocalAuth, HERDR_NATIVE_HOST } from "../extension/local-auth.js";
import { nativeHostFailure } from "../extension/native-host-diagnostics.js";

test("extension proxies localhost requests through Native Messaging without forwarding bearer auth", async () => {
  const oldChrome = globalThis.chrome;
  let seen = null;
  globalThis.chrome = {
    runtime: {
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      lastError: null,
      sendNativeMessage(host, message, callback) {
        assert.equal(host, HERDR_NATIVE_HOST);
        seen = message;
        callback({
          ok: true,
          transport: "ipc",
          status: 200,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ ok: true, source: "ipc" }),
        });
      },
    },
  };

  try {
    const response = await localHerdrFetch("http://127.0.0.1:8772/push/state", {
      headers: { Authorization: "Bearer must-not-cross-native-boundary", "X-Herdr-Client": "test" },
      nativeTimeoutMs: 4321,
    });
    assert.equal(response.status, 200);
    assert.deepEqual(await response.json(), { ok: true, source: "ipc" });
    assert.equal(seen.type, "request");
    assert.equal(seen.base_url, "http://127.0.0.1:8772");
    assert.equal(seen.path, "/push/state");
    assert.equal(seen.timeout_ms, 4321);
    assert.equal(seen.headers.authorization, undefined);
    assert.equal(seen.headers["x-herdr-client"], "test");
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("user reuses one control port | Given Native Messaging is available | When sequential local requests run | Then one control connection serves both", async () => {
  const oldChrome = globalThis.chrome;
  const messageListeners = [];
  const disconnectListeners = [];
  const posted = [];
  let connectCalls = 0;
  let legacyCalls = 0;
  globalThis.chrome = {
    runtime: {
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      lastError: null,
      connectNative(host) {
        assert.equal(host, HERDR_NATIVE_HOST);
        connectCalls += 1;
        return {
          onMessage: { addListener(fn) { messageListeners.push(fn); } },
          onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
          postMessage(message) {
            posted.push(message);
            queueMicrotask(() => {
              for (const fn of messageListeners) {
                fn({
                  request_id: message.request_id,
                  ok: true,
                  transport: "ipc",
                  status: 200,
                  headers: { "content-type": "application/json" },
                  body: JSON.stringify({ ok: true, source: "connectNative" }),
                });
              }
            });
          },
          disconnect() {
            for (const fn of disconnectListeners) fn();
          },
        };
      },
      sendNativeMessage() {
        legacyCalls += 1;
      },
    },
  };

  try {
    const response = await localHerdrFetch("http://127.0.0.1:8772/push/state", {
      nativeTimeoutMs: 4321,
    });
    assert.deepEqual(await response.json(), { ok: true, source: "connectNative" });
    const second = await localHerdrFetch("http://127.0.0.1:8772/push/state", {
      nativeTimeoutMs: 4321,
    });
    assert.deepEqual(await second.json(), { ok: true, source: "connectNative" });
    assert.equal(connectCalls, 1);
    assert.equal(posted.length, 2);
    assert.equal(posted[0].type, "request");
    assert.equal(posted[0].timeout_ms, 4321);
    assert.equal(legacyCalls, 0, "sendNativeMessage is compatibility-only when connectNative exists");
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user keeps concurrent responses matched | Given two local requests share a control port | When the host replies out of order | Then each response resolves its own request", async () => {
  const oldChrome = globalThis.chrome;
  const messageListeners = [];
  const disconnectListeners = [];
  const posted = [];
  let connectCalls = 0;
  globalThis.chrome = {
    runtime: {
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      lastError: null,
      connectNative() {
        connectCalls += 1;
        return {
          onMessage: { addListener(fn) { messageListeners.push(fn); } },
          onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
          postMessage(message) {
            posted.push(message);
            if (posted.length !== 2) return;
            queueMicrotask(() => {
              for (const fn of messageListeners) {
                for (const response of [...posted].reverse()) {
                  fn({
                    request_id: response.request_id,
                    ok: true,
                    transport: "ipc",
                    status: 200,
                    headers: { "content-type": "application/json" },
                    body: JSON.stringify({ request_id: response.request_id }),
                  });
                }
              }
            });
          },
          disconnect() {
            for (const fn of disconnectListeners) fn();
          },
        };
      },
    },
  };
  try {
    const first = localHerdrFetch("http://127.0.0.1:8772/one");
    const second = localHerdrFetch("http://127.0.0.1:8772/two");
    const [firstResponse, secondResponse] = await Promise.all([first, second]);
    const firstBody = await firstResponse.json();
    const secondBody = await secondResponse.json();
    assert.notEqual(firstBody.request_id, secondBody.request_id);
    assert.equal(connectCalls, 1);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user keeps other requests alive | Given two concurrent control requests | When one times out | Then the other can still receive its response", async () => {
  const oldChrome = globalThis.chrome;
  const realSetTimeout = globalThis.setTimeout;
  const realClearTimeout = globalThis.clearTimeout;
  const timers = new Map();
  const messages = [];
  let nextTimer = 0;
  let listener;
  let disconnects = 0;
  globalThis.setTimeout = (fn, delay) => {
    const id = ++nextTimer;
    timers.set(id, { fn, delay });
    return id;
  };
  globalThis.clearTimeout = (id) => timers.delete(id);
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        return {
          onMessage: { addListener(fn) { listener = fn; } },
          onDisconnect: { addListener() {} },
          postMessage(message) { messages.push(message); },
          disconnect() { disconnects += 1; },
        };
      },
    },
  };
  try {
    const slow = localHerdrFetch("http://127.0.0.1:8772/slow", { nativeTimeoutMs: 12_000 });
    const short = localHerdrFetch("http://127.0.0.1:8772/short", { nativeTimeoutMs: 4_000 });
    const shortRejected = assert.rejects(short, /native-host-timeout/);
    const shortTimer = [...timers.values()].find((timer) => timer.delay === 5_500);
    assert.ok(shortTimer);
    shortTimer.fn();
    await shortRejected;
    listener({
      request_id: messages[1].request_id,
      ok: true,
      status: 200,
      body: "late short response",
    });
    listener({
      request_id: messages[0].request_id,
      ok: true,
      status: 200,
      body: "slow completed",
    });
    assert.equal(await (await slow).text(), "slow completed");
    assert.equal(disconnects, 0);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
    globalThis.setTimeout = realSetTimeout;
    globalThis.clearTimeout = realClearTimeout;
  }
});

test("user keeps a submitted request | Given a POST is in flight | When local auth is reset | Then its original response remains available", async () => {
  const oldChrome = globalThis.chrome;
  let listener;
  let posted;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        return {
          onMessage: { addListener(fn) { listener = fn; } },
          onDisconnect: { addListener() {} },
          postMessage(message) { posted = message; },
          disconnect() {},
        };
      },
    },
  };
  try {
    const pending = localHerdrFetch("http://127.0.0.1:8772/action", { method: "POST", body: "{}" });
    resetLocalAuth();
    listener({ request_id: posted.request_id, ok: true, status: 200, body: "applied" });
    assert.equal(await (await pending).text(), "applied");
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user avoids mismatched replies | Given concurrent requests and a legacy host | When a reply has no request id | Then both requests fail closed", async () => {
  const oldChrome = globalThis.chrome;
  let listener;
  let disconnected = false;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        return {
          onMessage: { addListener(fn) { listener = fn; } },
          onDisconnect: { addListener() {} },
          postMessage() {},
          disconnect() { disconnected = true; },
        };
      },
    },
  };
  try {
    const first = localHerdrFetch("http://127.0.0.1:8772/one");
    const second = localHerdrFetch("http://127.0.0.1:8772/two");
    const rejected = Promise.all([
      assert.rejects(first, /native-host-uncorrelated-response/),
      assert.rejects(second, /native-host-uncorrelated-response/),
    ]);
    listener({ ok: true, status: 200, body: "unknown request" });
    await rejected;
    assert.equal(disconnected, true);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user recovers after control disconnect | Given an in-flight local request | When the port disconnects | Then the request settles and the next call reconnects", async () => {
  const oldChrome = globalThis.chrome;
  const ports = [];
  let connectCalls = 0;
  globalThis.chrome = {
    runtime: {
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      lastError: null,
      connectNative() {
        connectCalls += 1;
        const messageListeners = [];
        const disconnectListeners = [];
        const port = {
          onMessage: { addListener(fn) { messageListeners.push(fn); } },
          onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
          postMessage(message) {
            if (connectCalls > 1) {
              queueMicrotask(() => {
                for (const fn of messageListeners) {
                  fn({
                    request_id: message.request_id,
                    ok: true,
                    transport: "ipc",
                    status: 200,
                    headers: {},
                    body: JSON.stringify({ reconnected: true }),
                  });
                }
              });
            }
          },
          disconnect() {
            for (const fn of disconnectListeners) fn();
          },
          forceDisconnect() {
            for (const fn of disconnectListeners) fn();
          },
        };
        ports.push(port);
        return port;
      },
    },
  };
  try {
    const pending = localHerdrFetch("http://127.0.0.1:8772/pending", { nativeTimeoutMs: 5_000 });
    ports[0].forceDisconnect();
    await assert.rejects(pending, /native-host-empty-response/);
    const response = await localHerdrFetch("http://127.0.0.1:8772/reconnected");
    assert.deepEqual(await response.json(), { reconnected: true });
    assert.equal(connectCalls, 2);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("extension receives push SSE bytes over one persistent Native Messaging stream", async () => {
  const oldChrome = globalThis.chrome;
  const messageListeners = [];
  const disconnectListeners = [];
  let posted = null;
  let disconnected = false;
  globalThis.chrome = {
    runtime: {
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      lastError: null,
      connectNative(host) {
        assert.equal(host, HERDR_NATIVE_HOST);
        return {
          onMessage: { addListener(fn) { messageListeners.push(fn); } },
          onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
          postMessage(message) {
            posted = message;
            queueMicrotask(() => {
              for (const fn of messageListeners) fn({ type: "stream_open", status: 200, transport: "ipc" });
              const bytes = Buffer.from("event: hello\ndata: {\"ok\":true}\n\n", "utf8");
              for (const fn of messageListeners) fn({ type: "stream_chunk", chunk_b64: bytes.toString("base64") });
              for (const fn of messageListeners) fn({ type: "stream_end" });
            });
          },
          disconnect() {
            disconnected = true;
            for (const fn of disconnectListeners) fn();
          },
        };
      },
    },
  };

  try {
    const chunks = [];
    const stream = openLocalHerdrStream({
      baseUrl: "http://127.0.0.1:8772",
      path: "/push/events",
      onChunk: (bytes) => chunks.push(Buffer.from(bytes)),
    });
    assert.deepEqual(await stream.opened, { status: 200, transport: "ipc" });
    await stream.done;
    assert.equal(posted.type, "stream");
    assert.equal(posted.path, "/push/events");
    assert.equal(Buffer.concat(chunks).toString("utf8"), "event: hello\ndata: {\"ok\":true}\n\n");
    stream.close();
    assert.equal(disconnected, false, "already-ended native stream needs no forced disconnect");
  } finally {
    globalThis.chrome = oldChrome;
  }
});


test("native stream pre-open IPC failure is handled without losing await-visible errors", async () => {
  const oldChrome = globalThis.chrome;
  const messageListeners = [];
  const disconnectListeners = [];
  const unhandled = [];
  const onUnhandled = (reason) => unhandled.push(reason);
  process.on("unhandledRejection", onUnhandled);
  globalThis.chrome = {
    runtime: {
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      lastError: null,
      connectNative(host) {
        assert.equal(host, HERDR_NATIVE_HOST);
        return {
          onMessage: { addListener(fn) { messageListeners.push(fn); } },
          onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
          postMessage(message) {
            assert.equal(message.type, "stream");
            queueMicrotask(() => {
              for (const fn of messageListeners) fn({ type: "stream_error", ok: false, error: "extension_ipc_unavailable" });
            });
          },
          disconnect() {
            for (const fn of disconnectListeners) fn();
          },
        };
      },
    },
  };

  try {
    const stream = openLocalHerdrStream({ baseUrl: "http://127.0.0.1:8772" });
    await assert.rejects(stream.opened, /extension_ipc_unavailable/);
    await assert.rejects(stream.done, /extension_ipc_unavailable/);
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(unhandled, []);
  } finally {
    process.off("unhandledRejection", onUnhandled);
    globalThis.chrome = oldChrome;
  }
});

test("extension confirms active ownership through Chromium-admitted native identity", async () => {
  const oldChrome = globalThis.chrome;
  let seen = null;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      sendNativeMessage(host, message, callback) {
        assert.equal(host, HERDR_NATIVE_HOST);
        seen = message;
        callback({ ok: true, active: true, extension_origin: "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/" });
      },
    },
  };
  try {
    const result = await getNativeExtensionOwnerStatus();
    assert.equal(result.ok, true);
    assert.equal(result.active, true);
    assert.equal(seen.type, "identity");
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("extension treats Chromium native-host admission denial as standby", async () => {
  const oldChrome = globalThis.chrome;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      sendNativeMessage(_host, _message, callback) {
        globalThis.chrome.runtime.lastError = {
          message: "Access to the specified native messaging host is forbidden.",
        };
        callback(undefined);
        globalThis.chrome.runtime.lastError = null;
      },
    },
  };
  try {
    const result = await getNativeExtensionOwnerStatus();
    assert.deepEqual(result, {
      ok: true,
      active: false,
      reason: "native-origin-not-active",
    });
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("extension normalizes Chromium native-host-missing errors into a distinct product state", async () => {
  const oldChrome = globalThis.chrome;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      sendNativeMessage(_host, _message, callback) {
        globalThis.chrome.runtime.lastError = {
          message: "Specified native messaging host not found.",
        };
        callback(undefined);
        globalThis.chrome.runtime.lastError = null;
      },
    },
  };
  try {
    await assert.rejects(
      localHerdrFetch("http://127.0.0.1:8772/extension/fleet"),
      /native-host-not-installed/,
    );
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("installed-but-inactive native-host ownership fails local requests distinctly from a missing host", async () => {
  const oldChrome = globalThis.chrome;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      sendNativeMessage(_host, _message, callback) {
        globalThis.chrome.runtime.lastError = {
          message: "Access to the specified native messaging host is forbidden.",
        };
        callback(undefined);
        globalThis.chrome.runtime.lastError = null;
      },
    },
  };
  try {
    // Standby is a successful transport answer with no active owner origin; it
    // must not degrade into an empty 200/500 Response that hides the cause.
    await assert.rejects(
      localHerdrFetch("http://127.0.0.1:8772/extension/fleet"),
      (error) => error?.message === "native-origin-not-active",
    );
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("unrelated native-host failures are never misreported as missing or inactive", async () => {
  const oldChrome = globalThis.chrome;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      sendNativeMessage(_host, _message, callback) {
        globalThis.chrome.runtime.lastError = {
          message: "Error when communicating with the native messaging host.",
        };
        callback(undefined);
        globalThis.chrome.runtime.lastError = null;
      },
    },
  };
  try {
    const result = await getNativeExtensionOwnerStatus();
    assert.deepEqual(result, {
      ok: false,
      error: "Error when communicating with the native messaging host.",
    });
    await assert.rejects(
      localHerdrFetch("http://127.0.0.1:8772/extension/fleet"),
      (error) => error?.message === "Error when communicating with the native messaging host.",
    );
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("fleet native diagnostic codes map to localized Control Center copy", async () => {
  const locales = ["en", "ja", "zh"];
  const keys = ["native_host_owner_inactive", "cc_devices_native_host_missing"];
  for (const locale of locales) {
    const copy = JSON.parse(readFileSync(new URL(`../extension/locales/${locale}.json`, import.meta.url), "utf8"));
    for (const key of keys) {
      assert.equal(typeof copy[key], "string", `${locale} is missing ${key}`);
      assert.equal(copy[key].trim().length > 0, true, `${locale}.${key} must not be empty`);
    }
    // The remediation command must match the current STORE-default channel and
    // the existing native_host_help wording (no standalone-only command).
    assert.match(copy.cc_devices_native_host_missing, /herdr-mcp native-host install/);
    assert.match(copy.native_host_owner_inactive, /herdr-mcp native-host use store/);
  }

  const background = readFileSync(new URL("../extension/background.js", import.meta.url), "utf8");
  assert.match(background, /detail === NATIVE_ORIGIN_NOT_ACTIVE[\s\S]{0,80}"native_origin_not_active"/);
  assert.match(background, /detail === NATIVE_HOST_NOT_INSTALLED[\s\S]{0,80}"native_host_not_installed"/);
  assert.match(background, /from "\.\/native-host-diagnostics\.js"/);

  const controlCenter = readFileSync(new URL("../extension/control-center.js", import.meta.url), "utf8");
  assert.match(controlCenter, /code === "native_origin_not_active"[\s\S]{0,80}t\("native_host_owner_inactive"\)/);
  assert.match(controlCenter, /code === "native_host_not_installed"[\s\S]{0,80}t\("cc_devices_native_host_missing"\)/);

  // Main runtime snapshot and Options must not echo the raw normalized token.
  assert.match(controlCenter, /nativeHostFailure\(raw\)/);
  assert.match(controlCenter, /failure === "owner-inactive"[\s\S]{0,80}t\("native_host_owner_inactive"\)/);
  assert.match(controlCenter, /failure === "host-missing"[\s\S]{0,80}t\("native_host_help"\)/);
  assert.doesNotMatch(controlCenter, /isNativeHostError/);
  assert.match(controlCenter, /from "\.\/native-host-diagnostics\.js"/);

  const optionsJs = readFileSync(new URL("../extension/options.js", import.meta.url), "utf8");
  assert.match(optionsJs, /from "\.\/native-host-diagnostics\.js"/);
  assert.match(optionsJs, /nativeHostFailure\(localError\) === "owner-inactive"[\s\S]{0,80}t\("native_host_owner_inactive"\)/);
  assert.match(optionsJs, /nativeHostFailure\(localError\) === "owner-inactive"[\s\S]{0,500}t\("native_host_help"\)/);
});

test("shared native-host diagnostics keep missing, inactive, and unrelated failures distinct", async () => {
  assert.equal(nativeHostFailure("native-origin-not-active"), "owner-inactive");
  assert.equal(nativeHostFailure("native-host-not-installed"), "host-missing");
  assert.equal(nativeHostFailure("Specified native messaging host not found."), "host-missing");
  assert.equal(nativeHostFailure("Access to the specified native messaging host is forbidden."), "host-missing");

  // Presentation parity with the previous Control Center regex: any
  // "native messaging host" wording keeps the missing-host remediation.
  assert.equal(nativeHostFailure("Error when communicating with the native messaging host."), "host-missing");

  // Key failure: unrelated transport errors must keep their own presentation.
  assert.equal(nativeHostFailure("connect ECONNREFUSED 127.0.0.1:8772"), null);
  assert.equal(nativeHostFailure("native-host-request-failed"), null);
  assert.equal(nativeHostFailure(""), null);
  assert.equal(nativeHostFailure(undefined), null);
});

test("user captures one generic image artifact | Given a bounded source and image payload | When native capture runs | Then only the strict artifact boundary crosses Native Messaging", async () => {
  const oldChrome = globalThis.chrome;
  let seen = null;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      sendNativeMessage(host, message, callback) {
        assert.equal(host, HERDR_NATIVE_HOST);
        seen = message;
        callback({
          ok: true,
          artifact: {
            artifact_id: "0123456789abcdef0123456789abcdef",
            mime: "image/jpeg",
            bytes: 42,
            sha256: "a".repeat(64),
            captured_at: 1,
            expires_at: 2,
          },
        });
      },
    },
  };
  try {
    const result = await captureImageArtifactNative({
      source_id: "bp_" + "a".repeat(64),
      artifact_key: "screenshot_1_deadbeef",
      mime: "image/jpeg",
      bytes_b64: "/9j/4AAQSkZJRg==",
    });
    assert.equal(result.ok, true);
    assert.deepEqual(
      Object.keys(seen).sort(),
      ["bytes_b64", "conversation_id", "file_id", "mime", "type"],
    );
    assert.equal(seen.type, "artifact_capture");
    assert.equal(seen.conversation_id, "bp_" + "a".repeat(64));
    assert.equal(seen.file_id, "screenshot_1_deadbeef");
    assert.equal(JSON.stringify(seen).includes("cookie"), false);
    assert.equal(JSON.stringify(seen).includes("authorization"), false);

    const denied = await captureImageArtifactNative({
      source_id: "bp_" + "a".repeat(64),
      artifact_key: "screenshot_1_deadbeef",
      mime: "image/jpeg",
      bytes_b64: "/9j/4AAQSkZJRg==",
      cookie: "secret",
    });
    assert.deepEqual(denied, { ok: false, error: "artifact-capture-invalid" });
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("generated-image capture forwards only the strict non-secret artifact shape", async () => {
  const oldChrome = globalThis.chrome;
  let seen = null;
  globalThis.chrome = {
    runtime: {
      lastError: null,
      sendNativeMessage(host, message, callback) {
        assert.equal(host, HERDR_NATIVE_HOST);
        seen = message;
        callback({ ok: true, artifact_id: "0123456789abcdef0123456789abcdef" });
      },
    },
  };
  const capture = {
    conversation_id: "6a94508d-7f64-83ea-86f1-45a6685cee08",
    file_id: "00000000cc1c81fd8ee18b5f0913cf46",
    mime: "image/png",
    bytes_b64: "iVBORw0KGgo=",
    sha256: "a".repeat(64),
  };
  try {
    const result = await captureWebArtifactNative(capture);
    assert.equal(result.ok, true);
    assert.deepEqual(Object.keys(seen).sort(), ["bytes_b64", "conversation_id", "file_id", "mime", "sha256", "type"]);
    assert.equal(seen.type, "artifact_capture");
    assert.equal(JSON.stringify(seen).includes("Bearer"), false);
    assert.equal(JSON.stringify(seen).includes("download_url"), false);
    assert.equal(JSON.stringify(seen).includes("cookie"), false);

    const denied = await captureWebArtifactNative({ ...capture, authorization: "Bearer secret" });
    assert.deepEqual(denied, { ok: false, error: "artifact-capture-invalid" });
  } finally {
    globalThis.chrome = oldChrome;
  }
});

test("user keeps native artifacts on the reused control port | Given a host that advertises artifact_capture request_id support | When an image artifact is captured | Then one correlated control message carries it", async () => {
  const oldChrome = globalThis.chrome;
  const probeMessages = [];
  const controlMessages = [];
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        let messageListener = null;
        return {
          onMessage: { addListener(fn) { messageListener = fn; } },
          onDisconnect: { addListener() {} },
          disconnect() {},
          postMessage(message) {
            if (message?.type === "native_host_capabilities") {
              probeMessages.push(message);
              messageListener?.({
                ok: true,
                type: "native_host_capabilities",
                capabilities: { control_reuse: true, artifact_capture_request_id: true },
              });
              return;
            }
            controlMessages.push(message);
            messageListener?.({
              request_id: message.request_id,
              ok: true,
              type: "artifact_capture",
              artifact: { artifact_id: "0123456789abcdef0123456789abcdef" },
            });
          },
        };
      },
    },
  };
  try {
    const result = await captureImageArtifactNative({
      source_id: "bp_" + "a".repeat(64),
      artifact_key: "screenshot_1_deadbeef",
      mime: "image/jpeg",
      bytes_b64: "/9j/4AAQSkZJRg==",
    });
    assert.equal(result.ok, true, `unexpected result: ${JSON.stringify(result)}`);
    assert.equal(result.artifact.artifact_id, "0123456789abcdef0123456789abcdef");
    assert.equal(probeMessages.length, 1);
    assert.equal(probeMessages[0].type, "native_host_capabilities");
    assert.equal(probeMessages[0].request_id, undefined);
    assert.equal(controlMessages.length, 1);
    assert.equal(controlMessages[0].type, "artifact_capture");
    assert.match(controlMessages[0].request_id, /^native-\d+$/);
    assert.equal(controlMessages[0].conversation_id, "bp_" + "a".repeat(64));
    assert.equal(JSON.stringify(controlMessages[0]).includes("cookie"), false);

    // A second capture reuses the cached capability instead of probing again.
    const second = await captureImageArtifactNative({
      source_id: "bp_" + "a".repeat(64),
      artifact_key: "screenshot_2_deadbeef",
      mime: "image/jpeg",
      bytes_b64: "/9j/4AAQSkZJRg==",
    });
    assert.equal(second.ok, true);
    assert.equal(probeMessages.length, 1);
    assert.equal(controlMessages.length, 2);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user still captures artifacts against an old host | Given a host that rejects the capability probe | When an image artifact is captured | Then the legacy single-shot call carries no request_id", async () => {
  const oldChrome = globalThis.chrome;
  const probeMessages = [];
  const legacyMessages = [];
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        let messageListener = null;
        return {
          onMessage: { addListener(fn) { messageListener = fn; } },
          onDisconnect: { addListener() {} },
          disconnect() {},
          postMessage(message) {
            // An old host has no capability message type: it refuses it and the
            // extension must stop adding the envelope id for artifact capture.
            probeMessages.push(message);
            messageListener?.({ ok: false, error: "unsupported_message" });
          },
        };
      },
      sendNativeMessage(host, message, callback) {
        assert.equal(host, HERDR_NATIVE_HOST);
        legacyMessages.push(message);
        callback({ ok: true, artifact_id: "0123456789abcdef0123456789abcdef" });
      },
    },
  };
  try {
    const result = await captureImageArtifactNative({
      source_id: "bp_" + "a".repeat(64),
      artifact_key: "screenshot_1_deadbeef",
      mime: "image/jpeg",
      bytes_b64: "/9j/4AAQSkZJRg==",
    });
    assert.equal(result.ok, true);
    assert.equal(probeMessages.length, 1);
    assert.equal(probeMessages[0].request_id, undefined);
    assert.equal(legacyMessages.length, 1);
    assert.equal(legacyMessages[0].type, "artifact_capture");
    assert.equal(legacyMessages[0].request_id, undefined);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user is told when a mutating call may already have run | Given a POST is in flight on the control port | When the port disconnects | Then the failure is marked delivery-unknown instead of not-executed", async () => {
  const oldChrome = globalThis.chrome;
  const disconnectListeners = [];
  const messages = [];
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        return {
          onMessage: { addListener() {} },
          onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
          disconnect() {},
          postMessage(message) { messages.push(message); },
        };
      },
    },
  };
  try {
    const pending = localHerdrFetch("http://127.0.0.1:8772/extension/browser/actuation", {
      method: "POST",
      body: JSON.stringify({ operation: "click" }),
      nativeTimeoutMs: 5_000,
    });
    assert.equal(messages.length, 1);
    assert.equal(messages[0].method, "POST");
    for (const fn of disconnectListeners) fn();
    // `native-host-delivery-unknown` is the only code a caller may not retry: the
    // host may already have executed the mutation.
    await assert.rejects(pending, /native-host-delivery-unknown/);
    await assert.rejects(pending, (error) => !/native-host-empty-response/.test(String(error?.message)));
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user can still retry an interrupted read | Given a read is in flight on the control port | When the port disconnects | Then the failure keeps the retryable not-executed code", async () => {
  const oldChrome = globalThis.chrome;
  const disconnectListeners = [];
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        return {
          onMessage: { addListener() {} },
          onDisconnect: { addListener(fn) { disconnectListeners.push(fn); } },
          disconnect() {},
          postMessage() {},
        };
      },
    },
  };
  try {
    const pending = localHerdrFetch("http://127.0.0.1:8772/push/state");
    for (const fn of disconnectListeners) fn();
    await assert.rejects(pending, /native-host-empty-response/);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});

test("user keeps the reused port after a cold-start probe timeout | Given the first capability probe times out | When the next capture runs | Then it probes again instead of staying on the single-shot path", async () => {
  const oldChrome = globalThis.chrome;
  const probes = [];
  const controlMessages = [];
  const legacyMessages = [];
  globalThis.chrome = {
    runtime: {
      lastError: null,
      connectNative() {
        let messageListener = null;
        return {
          onMessage: { addListener(fn) { messageListener = fn; } },
          onDisconnect: { addListener() {} },
          disconnect() {},
          postMessage(message) {
            if (message?.type === "native_host_capabilities") {
              probes.push(message);
              // A cold host can take longer than the probe budget: drop the first
              // answer so the probe times out.
              if (probes.length === 1) return;
              messageListener?.({
                ok: true,
                type: "native_host_capabilities",
                capabilities: { control_reuse: true, artifact_capture_request_id: true },
              });
              return;
            }
            controlMessages.push(message);
            messageListener?.({
              request_id: message.request_id,
              ok: true,
              type: "artifact_capture",
              artifact: { artifact_id: "0123456789abcdef0123456789abcdef" },
            });
          },
        };
      },
      sendNativeMessage(host, message, callback) {
        assert.equal(host, HERDR_NATIVE_HOST);
        legacyMessages.push(message);
        callback({ ok: true, artifact_id: "0123456789abcdef0123456789abcdef" });
      },
    },
  };
  try {
    const first = await captureImageArtifactNative({
      source_id: "bp_" + "a".repeat(64),
      artifact_key: "screenshot_1_deadbeef",
      mime: "image/jpeg",
      bytes_b64: "/9j/4AAQSkZJRg==",
    });
    assert.equal(first.ok, true);
    // This call fell back to the legacy single-shot path, without caching that
    // verdict: the probe timed out rather than the host refusing the type.
    assert.equal(probes.length, 1);
    assert.equal(legacyMessages.length, 1);
    assert.equal(legacyMessages[0].request_id, undefined);
    assert.equal(controlMessages.length, 0);

    const second = await captureImageArtifactNative({
      source_id: "bp_" + "a".repeat(64),
      artifact_key: "screenshot_2_deadbeef",
      mime: "image/jpeg",
      bytes_b64: "/9j/4AAQSkZJRg==",
    });
    assert.equal(second.ok, true);
    assert.equal(probes.length, 2);
    assert.equal(legacyMessages.length, 1);
    assert.equal(controlMessages.length, 1);
    assert.equal(controlMessages[0].type, "artifact_capture");
    assert.match(controlMessages[0].request_id, /^native-\d+$/);
  } finally {
    resetLocalAuth();
    globalThis.chrome = oldChrome;
  }
});
