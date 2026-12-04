import test from "node:test";
import assert from "node:assert/strict";
import { WorkstationDO } from "../dist/workstation-do.js";
import { RUNTIME_EXECUTION_CONTRACT } from "../dist/contracts/runtime.js";

const EDIT_KIND = "herdr_fs_edit.client_request.v1";
const WRITE_KIND = "herdr_fs_write.client_request.v1";

class FakeStorage {
  constructor() {
    this.map = new Map();
  }
  async get(key) { return this.map.get(key); }
  async put(keyOrEntries, value) {
    const entries = typeof keyOrEntries === "string" ? { [keyOrEntries]: value } : keyOrEntries;
    for (const [key, entry] of Object.entries(entries)) this.map.set(key, entry);
  }
  async delete(key) { this.map.delete(key); }
  async list({ prefix } = {}) {
    return new Map([...this.map].filter(([key]) => !prefix || String(key).startsWith(prefix)));
  }
  async getAlarm() { return null; }
  async setAlarm() {}
  async deleteAlarm() {}
}

function makeSubject() {
  const storage = new FakeStorage();
  const sockets = [];
  const state = {
    id: { name: "prod-real-runtime" },
    storage,
    blockConcurrencyWhile: async (fn) => fn(),
    getWebSockets: () => sockets,
    acceptWebSocket: () => {},
  };
  return {
    subject: new WorkstationDO(state, { LINK_RECONNECT_GRACE_MS: "100" }),
    sockets,
    storage,
  };
}

async function init(subject) {
  const response = await subject.fetch(new Request("https://do/internal/status"));
  assert.equal(response.status, 200);
}

function helloFor(bootId, capabilities) {
  const hello = {
    protocol_version: 1,
    kind: "hello",
    workstation_id: "prod-real-runtime",
    link_version: "0.4.6",
    boot_id: bootId,
    connected_at_ms: Date.now(),
    runtime: {
      runtime_version: "1.0.0",
      runtime_generation: `rust-${bootId}`,
      contract_epoch: RUNTIME_EXECUTION_CONTRACT.contract_epoch,
      contract_hash: RUNTIME_EXECUTION_CONTRACT.contract_hash,
    },
  };
  if (capabilities !== undefined) hello.capabilities = capabilities;
  return hello;
}

async function connect(subject, sockets, bootId, capabilities) {
  const frames = [];
  let attachment = { active: true, registered: true };
  const ws = {
    deserializeAttachment: () => attachment,
    serializeAttachment: (value) => { attachment = value; },
    close: () => {},
    send: (frame) => frames.push(JSON.parse(frame)),
  };
  sockets.push(ws);
  await subject.handleHello(helloFor(bootId, capabilities), ws);
  assert.equal(frames.some((frame) => frame.kind === "hello_ack" && frame.ok === true), true);
  return frames;
}

function toolRequests(frames) {
  return frames.filter((frame) => frame.kind === "tool_request");
}

function toolRequestCount(frameLogs) {
  return frameLogs.reduce((count, frames) => count + toolRequests(frames).length, 0);
}

function keyedWrite(requestId, op, key) {
  return {
    kind: "request",
    requestId,
    op,
    args: { path: "notes.txt", content: "hello", client_request_id: key },
    deadlineMs: Date.now() + 5_000,
  };
}

async function settle(subject, requestId) {
  await subject.handleToolResult({
    protocol_version: 1,
    kind: "tool_result",
    workstation_id: "prod-real-runtime",
    request_id: requestId,
    result: { ok: true },
    served_at_ms: Date.now(),
  });
}

async function forwardSettled(subject, frames, request) {
  const pending = subject.forwardInternal(request);
  let wire;
  for (let attempt = 0; attempt < 50 && !wire; attempt += 1) {
    wire = toolRequests(frames).find((frame) => frame.request_id === request.requestId);
    if (!wire) await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.ok(wire, `${request.op} must reach the link that can carry it`);
  await settle(subject, request.requestId);
  const response = await pending;
  const body = await response.json();
  assert.equal(response.status, 200);
  assert.equal(body.status, "ok");
  return wire;
}

function assertRefused(response, body, op, requiredCapability) {
  assert.equal(response.status, 412);
  assert.equal(body.status, "error");
  assert.equal(body.error.code, "dedupe_capability_unsupported");
  assert.equal(body.error.retryable, false);
  assert.equal(body.error.delivery_state, "not_delivered");
  assert.equal(body.error.details.operation, op);
  assert.equal(body.error.details.required_capability, requiredCapability);
}

test("user keyed write follows the sending link dedupe kind | Given a verified hello that advertises only herdr_fs_edit.client_request.v1 | When herdr_fs_write and herdr_fs_edit both carry client_request_id | Then herdr_fs_write is refused with zero frames and herdr_fs_edit is forwarded", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const frames = await connect(subject, sockets, "boot-edit-only", [EDIT_KIND]);

  const refused = await subject.forwardInternal(keyedWrite("write-refused", "herdr_fs_write", "key-write"));
  assertRefused(refused, await refused.json(), "herdr_fs_write", WRITE_KIND);
  assert.equal(toolRequests(frames).length, 0, "a write the link did not advertise must not leave the socket");

  const wire = await forwardSettled(subject, frames, keyedWrite("edit-forwarded", "herdr_fs_edit", "key-edit"));
  assert.equal(wire.operation, "herdr_fs_edit");
  assert.equal(wire.arguments.client_request_id, "key-edit");
  assert.equal(toolRequests(frames).length, 1);
});

test("user keyed write is refused when the link omits dedupe kinds | Given a verified hello with no capabilities field | When a keyed herdr_fs_write and an unkeyed herdr_fs_write are forwarded | Then the keyed write is refused with zero frames and the unkeyed write is forwarded", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const frames = await connect(subject, sockets, "boot-no-field", undefined);

  const refused = await subject.forwardInternal(keyedWrite("keyed-refused", "herdr_fs_write", "key-absent"));
  assertRefused(refused, await refused.json(), "herdr_fs_write", WRITE_KIND);
  assert.equal(toolRequests(frames).length, 0);

  const wire = await forwardSettled(subject, frames, {
    kind: "request",
    requestId: "unkeyed-forwarded",
    op: "herdr_fs_write",
    args: { path: "notes.txt", content: "hello" },
    deadlineMs: Date.now() + 5_000,
  });
  assert.equal(wire.operation, "herdr_fs_write");
  assert.equal(Object.hasOwn(wire.arguments, "client_request_id"), false);
  assert.equal(toolRequests(frames).length, 1);
});

test("user keyed write is refused after the link downgrades | Given a keyed herdr_fs_write admitted on a link that advertises herdr_fs_write.client_request.v1 | When that link is replaced by one that does not advertise the kind before send | Then the write is refused with zero frames", async () => {
  const { subject, sockets, storage } = makeSubject();
  await init(subject);
  const capableFrames = await connect(subject, sockets, "boot-capable", [WRITE_KIND]);
  const requestId = "downgrade-refused";
  let incapableFrames;
  let admittedWhileCapable = false;
  subject.beforeDurableSendHook = async () => {
    admittedWhileCapable = storage.map.has(`pending:${requestId}`);
    incapableFrames = await connect(subject, sockets, "boot-incapable", undefined);
  };

  const response = await subject.forwardInternal(keyedWrite(requestId, "herdr_fs_write", "key-downgrade"));
  assert.equal(admittedWhileCapable, true, "the refusal must be decided after admission, on the socket that would send");
  assertRefused(response, await response.json(), "herdr_fs_write", WRITE_KIND);
  assert.equal(toolRequestCount([capableFrames, incapableFrames]), 0);
  assert.equal(storage.map.has(`pending:${requestId}`), false, "a refused write must not stay admitted for a later send");
});

test("user keyed write follows the reconnected link | Given a keyed herdr_fs_write admitted on a link that advertises no dedupe kind | When a link that advertises herdr_fs_write.client_request.v1 connects before send | Then the write is forwarded to that link", async () => {
  const { subject, sockets, storage } = makeSubject();
  await init(subject);
  const incapableFrames = await connect(subject, sockets, "boot-before", undefined);
  const requestId = "upgrade-forwarded";
  let capableFrames;
  let admittedBeforeSend = false;
  subject.beforeDurableSendHook = async () => {
    admittedBeforeSend = storage.map.has(`pending:${requestId}`);
    capableFrames = await connect(subject, sockets, "boot-after", [WRITE_KIND]);
  };

  const request = keyedWrite(requestId, "herdr_fs_write", "key-upgrade");
  const pending = subject.forwardInternal(request);
  let wire;
  for (let attempt = 0; attempt < 50 && !wire; attempt += 1) {
    wire = capableFrames ? toolRequests(capableFrames).find((frame) => frame.request_id === requestId) : undefined;
    if (!wire) await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.equal(admittedBeforeSend, true);
  assert.ok(wire, "the reconnected capable link must receive the write");
  assert.equal(wire.arguments.client_request_id, "key-upgrade");
  assert.equal(toolRequests(incapableFrames).length, 0, "the incapable link must not receive the write");
  await settle(subject, requestId);
  const response = await pending;
  const body = await response.json();
  assert.equal(response.status, 200);
  assert.equal(body.status, "ok");
  assert.equal(storage.map.has(`pending:${requestId}`), false);
});

test("user keyed write keeps the unverified hello refusal | Given an active link that never completed a contract hello | When a keyed herdr_fs_write is forwarded | Then zero frames leave and the response stays not_delivered without a dedupe refusal", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const frames = [];
  const ws = {
    deserializeAttachment: () => ({ active: true, registered: true }),
    serializeAttachment: () => {},
    close: () => {},
    send: (frame) => frames.push(JSON.parse(frame)),
  };
  sockets.push(ws);

  const response = await subject.forwardInternal(keyedWrite("unverified-keyed", "herdr_fs_write", "key-unverified"));
  const body = await response.json();
  assert.equal(frames.length, 0, "no frame may leave for a peer whose hello was never validated");
  assert.equal(response.status, 503);
  assert.equal(body.status, "error");
  assert.equal(body.error.code, "workstation_reconnecting");
  assert.equal(body.error.delivery_state, "not_delivered");
  assert.match(body.error.message, /verified contract hello/);
});
