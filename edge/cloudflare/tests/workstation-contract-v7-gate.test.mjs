import test from "node:test";
import assert from "node:assert/strict";
import { WorkstationDO } from "../dist/workstation-do.js";
import { EPOCH2_CONTRACT } from "../dist/contracts/epoch2.js";
import {
  EPOCH4_RUNTIME_EXECUTION_CONTRACT,
  EPOCH5_RUNTIME_EXECUTION_CONTRACT,
  PREVIOUS_RUNTIME_EXECUTION_CONTRACT,
  RUNTIME_EXECUTION_CONTRACT,
} from "../dist/contracts/runtime.js";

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

function helloFor(bootId, contract) {
  return {
    protocol_version: 1,
    kind: "hello",
    workstation_id: "prod-real-runtime",
    link_version: "0.4.6",
    boot_id: bootId,
    connected_at_ms: Date.now(),
    runtime: {
      runtime_version: "1.0.0",
      runtime_generation: `rust-${bootId}`,
      contract_epoch: contract.contract_epoch,
      contract_hash: contract.contract_hash,
    },
  };
}

async function connect(subject, sockets, bootId, contract) {
  const frames = [];
  let attachment = { active: true, registered: true };
  const ws = {
    deserializeAttachment: () => attachment,
    serializeAttachment: (value) => { attachment = value; },
    close: () => {},
    send: (frame) => frames.push(JSON.parse(frame)),
  };
  sockets.push(ws);
  await subject.handleHello(helloFor(bootId, contract), ws);
  assert.equal(frames.some((frame) => frame.kind === "hello_ack" && frame.ok === true), true);
  return frames;
}

function toolRequests(frames) {
  return frames.filter((frame) => frame.kind === "tool_request");
}

async function settle(subject, requestId, result = { ok: true }) {
  await subject.handleToolResult({
    protocol_version: 1,
    kind: "tool_result",
    workstation_id: "prod-real-runtime",
    request_id: requestId,
    result,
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
  assert.ok(wire, `${request.op} must reach the link`);
  await settle(subject, request.requestId);
  const response = await pending;
  const body = await response.json();
  assert.equal(response.status, 200);
  assert.equal(body.status, "ok");
  return wire;
}

function assertUpgradeRequired(response, body, op, activeEpoch, unsupportedParams) {
  assert.equal(response.status, 412);
  assert.equal(body.status, "error");
  assert.equal(body.error.ok, false);
  assert.equal(body.error.code, "runtime_contract_upgrade_required");
  assert.equal(body.error.retryable, false);
  assert.equal(body.error.delivery_state, "not_delivered");
  assert.equal(body.error.details.operation, op);
  assert.equal(body.error.details.active_contract_epoch, activeEpoch);
  assert.equal(body.error.details.required_contract_epoch, 7);
  assert.deepEqual(body.error.details.unsupported_params, unsupportedParams);
}

test("user v7 read parameters are refused on pre-v7 runtime while baseline reads pass | Given an active link validated at runtime contract epoch 6 or earlier | When forwarding herdr_inspect with workspace, since_cursor, or view and herdr_fs_read with reads | Then each v7 call fails closed with HTTP 412 runtime_contract_upgrade_required and zero frames while plain reads still succeed", async () => {
  const preV7Contracts = [
    PREVIOUS_RUNTIME_EXECUTION_CONTRACT,
    EPOCH5_RUNTIME_EXECUTION_CONTRACT,
    EPOCH4_RUNTIME_EXECUTION_CONTRACT,
    EPOCH2_CONTRACT,
  ];
  for (const contract of preV7Contracts) {
    const { subject, sockets } = makeSubject();
    await init(subject);
    const frames = await connect(subject, sockets, `boot-e${contract.contract_epoch}`, contract);

    const cases = [
      { id: "insp-ws", op: "herdr_inspect", args: { workspace: "w1" }, params: ["workspace"] },
      { id: "insp-cur", op: "herdr_inspect", args: { since_cursor: 5 }, params: ["since_cursor"] },
      { id: "insp-view", op: "herdr_inspect", args: { view: "compact" }, params: ["view"] },
      { id: "insp-both", op: "herdr_inspect", args: { workspace: "w1", view: "full" }, params: ["workspace", "view"] },
      { id: "fs-reads", op: "herdr_fs_read", args: { reads: [{ path: "/repo/a.txt" }] }, params: ["reads"] },
      { id: "fs-mixed", op: "herdr_fs_read", args: { path: "/repo/a.txt", reads: [{ path: "/repo/b.txt" }] }, params: ["reads"] },
    ];
    for (const c of cases) {
      const resp = await subject.forwardInternal({
        kind: "request",
        requestId: `${c.id}-${contract.contract_epoch}`,
        op: c.op,
        args: c.args,
        deadlineMs: Date.now() + 5_000,
      });
      assertUpgradeRequired(resp, await resp.json(), c.op, contract.contract_epoch, c.params);
    }
    assert.equal(toolRequests(frames).length, 0);
  }

  const { subject, sockets } = makeSubject();
  await init(subject);
  const frames = await connect(subject, sockets, "boot-e6-plain", PREVIOUS_RUNTIME_EXECUTION_CONTRACT);
  await forwardSettled(subject, frames, {
    kind: "request",
    requestId: "plain-inspect",
    op: "herdr_inspect",
    args: {},
    deadlineMs: Date.now() + 5_000,
  });
  await forwardSettled(subject, frames, {
    kind: "request",
    requestId: "plain-fs-read",
    op: "herdr_fs_read",
    args: { path: "/repo/a.txt" },
    deadlineMs: Date.now() + 5_000,
  });
  assert.equal(toolRequests(frames).length, 2);
});

test("user v7 exec max_output_bytes is refused on pre-v7 runtime without leaking durable state | Given an active link validated at runtime contract epoch 6 | When forwarding herdr_exec with max_output_bytes and an idempotency key | Then zero frames leave, HTTP 412 runtime_contract_upgrade_required is returned, no pending or idem rows remain, and plain herdr_exec still succeeds", async () => {
  const { subject, sockets, storage } = makeSubject();
  await init(subject);
  const frames = await connect(subject, sockets, "boot-e6-exec", PREVIOUS_RUNTIME_EXECUTION_CONTRACT);

  const refused = await subject.forwardInternal({
    kind: "request",
    requestId: "exec-v7-refused",
    op: "herdr_exec",
    args: { workspace: "w1", command: "ls", max_output_bytes: 1024 },
    idempotencyKey: "idem-v7-exec",
    replayBinding: { requestHash: "hash-1" },
    deadlineMs: Date.now() + 5_000,
  });
  assertUpgradeRequired(refused, await refused.json(), "herdr_exec", 6, ["max_output_bytes"]);
  assert.equal(toolRequests(frames).length, 0);
  assert.equal(storage.map.has("pending:exec-v7-refused"), false);
  assert.equal(storage.map.has("completed:exec-v7-refused"), false);
  assert.equal([...storage.map.keys()].some((k) => String(k).startsWith("idem:")), false);

  const wire = await forwardSettled(subject, frames, {
    kind: "request",
    requestId: "exec-plain-ok",
    op: "herdr_exec",
    args: { workspace: "w1", command: "ls" },
    deadlineMs: Date.now() + 5_000,
  });
  assert.equal(wire.operation, "herdr_exec");
  assert.equal(toolRequests(frames).length, 1);
});

test("user v7 tool parameters succeed on an epoch 7 runtime | Given an active link validated at runtime contract epoch 7 | When forwarding herdr_inspect filters, herdr_exec max_output_bytes, and herdr_fs_read reads | Then all three frames reach the link intact and settle with HTTP 200", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const frames = await connect(subject, sockets, "boot-e7-ok", RUNTIME_EXECUTION_CONTRACT);

  const w1 = await forwardSettled(subject, frames, {
    kind: "request",
    requestId: "e7-inspect",
    op: "herdr_inspect",
    args: { workspace: "w1", since_cursor: 2, view: "compact" },
    deadlineMs: Date.now() + 5_000,
  });
  assert.equal(w1.arguments.view, "compact");

  const w2 = await forwardSettled(subject, frames, {
    kind: "request",
    requestId: "e7-exec",
    op: "herdr_exec",
    args: { workspace: "w1", command: "ls", max_output_bytes: 2048 },
    deadlineMs: Date.now() + 5_000,
  });
  assert.equal(w2.arguments.max_output_bytes, 2048);

  const w3 = await forwardSettled(subject, frames, {
    kind: "request",
    requestId: "e7-reads",
    op: "herdr_fs_read",
    args: { reads: [{ path: "/repo/a.txt" }] },
    deadlineMs: Date.now() + 5_000,
  });
  assert.deepEqual(w3.arguments.reads, [{ path: "/repo/a.txt" }]);
});

test("user v7 exec is refused if the link downgrades to epoch 6 before send | Given a herdr_exec with max_output_bytes admitted on an epoch 7 link | When an epoch 6 link supersedes it in beforeDurableSendHook | Then zero frames leave either socket, HTTP 412 runtime_contract_upgrade_required is returned, and pending storage is cleaned up", async () => {
  const { subject, sockets, storage } = makeSubject();
  await init(subject);
  const v7Frames = await connect(subject, sockets, "boot-v7", RUNTIME_EXECUTION_CONTRACT);
  const requestId = "exec-downgrade-v7-v6";
  let v6Frames;
  let admittedWhileV7 = false;
  subject.beforeDurableSendHook = async () => {
    admittedWhileV7 = storage.map.has(`pending:${requestId}`);
    v6Frames = await connect(subject, sockets, "boot-v6", PREVIOUS_RUNTIME_EXECUTION_CONTRACT);
  };

  const resp = await subject.forwardInternal({
    kind: "request",
    requestId,
    op: "herdr_exec",
    args: { workspace: "w1", command: "ls", max_output_bytes: 4096 },
    deadlineMs: Date.now() + 5_000,
  });
  assert.equal(admittedWhileV7, true);
  assertUpgradeRequired(resp, await resp.json(), "herdr_exec", 6, ["max_output_bytes"]);
  assert.equal(toolRequests(v7Frames).length, 0);
  assert.equal(toolRequests(v6Frames).length, 0);
  assert.equal(storage.map.has(`pending:${requestId}`), false);
});

test("user v7 exec succeeds if the link upgrades to epoch 7 before send | Given a herdr_exec with max_output_bytes admitted on an epoch 6 link | When an epoch 7 link supersedes it in beforeDurableSendHook | Then only the epoch 7 link receives the frame and the call settles with HTTP 200", async () => {
  const { subject, sockets, storage } = makeSubject();
  await init(subject);
  const v6Frames = await connect(subject, sockets, "boot-v6-old", PREVIOUS_RUNTIME_EXECUTION_CONTRACT);
  const requestId = "exec-upgrade-v6-v7";
  let v7Frames;
  subject.beforeDurableSendHook = async () => {
    v7Frames = await connect(subject, sockets, "boot-v7-new", RUNTIME_EXECUTION_CONTRACT);
  };

  const pending = subject.forwardInternal({
    kind: "request",
    requestId,
    op: "herdr_exec",
    args: { workspace: "w1", command: "ls", max_output_bytes: 4096 },
    deadlineMs: Date.now() + 5_000,
  });
  let wire;
  for (let attempt = 0; attempt < 50 && !wire; attempt += 1) {
    wire = v7Frames ? toolRequests(v7Frames).find((frame) => frame.request_id === requestId) : undefined;
    if (!wire) await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.ok(wire);
  assert.equal(wire.arguments.max_output_bytes, 4096);
  assert.equal(toolRequests(v6Frames).length, 0);
  await settle(subject, requestId);
  const resp = await pending;
  assert.equal(resp.status, 200);
  assert.equal(storage.map.has(`pending:${requestId}`), false);
});

test("user v7 read is not served from stale recent cache after reconnect to epoch 6 | Given a herdr_inspect with view compact settled on an epoch 7 link with a readDedupeKey | When the workstation reconnects at epoch 6 and the same readDedupeKey is sent within the dedupe window | Then recentReadDedupe is cleared on hello and HTTP 412 runtime_contract_upgrade_required is returned with zero frames", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const v7Frames = await connect(subject, sockets, "boot-v7-cache", RUNTIME_EXECUTION_CONTRACT);
  const readDedupeKey = "read_v7_compact_key";

  await forwardSettled(subject, v7Frames, {
    kind: "request",
    requestId: "v7-cached-read",
    op: "herdr_inspect",
    args: { view: "compact" },
    readDedupeKey,
    deadlineMs: Date.now() + 5_000,
  });

  const v6Frames = await connect(subject, sockets, "boot-v6-reconnect", PREVIOUS_RUNTIME_EXECUTION_CONTRACT);
  const refused = await subject.forwardInternal({
    kind: "request",
    requestId: "v6-after-v7-cache",
    op: "herdr_inspect",
    args: { view: "compact" },
    readDedupeKey,
    deadlineMs: Date.now() + 5_000,
  });
  assertUpgradeRequired(refused, await refused.json(), "herdr_inspect", 6, ["view"]);
  assert.equal(toolRequests(v6Frames).length, 0);
});

test("user v7 in-flight read does not coalesce or write back cache after epoch 6 supersede | Given an in-flight herdr_inspect with view compact on an epoch 7 link sharing a readDedupeKey | When an epoch 6 link supersedes it via handleHello before the v7 result arrives | Then a concurrent same-key read returns HTTP 412 immediately without coalescing and late v7 settlement does not populate recentReadDedupe for subsequent reads", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const v7Frames = await connect(subject, sockets, "boot-v7-inflight", RUNTIME_EXECUTION_CONTRACT);
  const readDedupeKey = "read_supersede_v7";

  const v7Pending = subject.forwardInternal({
    kind: "request",
    requestId: "v7-inflight",
    op: "herdr_inspect",
    args: { view: "compact" },
    readDedupeKey,
    deadlineMs: Date.now() + 5_000,
  });
  let v7Wire;
  for (let attempt = 0; attempt < 50 && !v7Wire; attempt += 1) {
    v7Wire = toolRequests(v7Frames).find((frame) => frame.request_id === "v7-inflight");
    if (!v7Wire) await new Promise((resolve) => setTimeout(resolve, 5));
  }
  assert.ok(v7Wire);

  const v6Frames = await connect(subject, sockets, "boot-v6-supersede", PREVIOUS_RUNTIME_EXECUTION_CONTRACT);

  const v6Resp1 = await subject.forwardInternal({
    kind: "request",
    requestId: "v6-concurrent",
    op: "herdr_inspect",
    args: { view: "compact" },
    readDedupeKey,
    deadlineMs: Date.now() + 5_000,
  });
  assertUpgradeRequired(v6Resp1, await v6Resp1.json(), "herdr_inspect", 6, ["view"]);
  assert.equal(toolRequests(v6Frames).length, 0);

  await settle(subject, "v7-inflight", { ok: true, from: "v7" });
  const v7Done = await v7Pending;
  assert.equal(v7Done.status, 200);

  const v6Resp2 = await subject.forwardInternal({
    kind: "request",
    requestId: "v6-after-late-settle",
    op: "herdr_inspect",
    args: { view: "compact" },
    readDedupeKey,
    deadlineMs: Date.now() + 5_000,
  });
  assertUpgradeRequired(v6Resp2, await v6Resp2.json(), "herdr_inspect", 6, ["view"]);
  assert.equal(toolRequests(v6Frames).length, 0);
});

test("user v7 call preserves unverified hello refusal precedence | Given an active link without a verified contractEpoch | When forwarding herdr_fs_read with reads or herdr_exec with max_output_bytes | Then zero frames leave and HTTP 503 workstation_reconnecting is returned instead of runtime_contract_upgrade_required", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const frames = [];
  sockets.push({
    deserializeAttachment: () => ({ active: true, registered: true }),
    serializeAttachment: () => {},
    close: () => {},
    send: (frame) => frames.push(JSON.parse(frame)),
  });

  const r1 = await subject.forwardInternal({
    kind: "request",
    requestId: "unverified-read",
    op: "herdr_fs_read",
    args: { reads: [{ path: "/repo/a.txt" }] },
    deadlineMs: Date.now() + 5_000,
  });
  const b1 = await r1.json();
  assert.equal(r1.status, 503);
  assert.equal(b1.error.code, "workstation_reconnecting");
  assert.equal(b1.error.delivery_state, "not_delivered");

  const r2 = await subject.forwardInternal({
    kind: "request",
    requestId: "unverified-exec",
    op: "herdr_exec",
    args: { workspace: "w1", command: "ls", max_output_bytes: 1024 },
    deadlineMs: Date.now() + 5_000,
  });
  const b2 = await r2.json();
  assert.equal(r2.status, 503);
  assert.equal(b2.error.code, "workstation_reconnecting");
  assert.equal(b2.error.delivery_state, "not_delivered");
  assert.equal(frames.length, 0);
});
