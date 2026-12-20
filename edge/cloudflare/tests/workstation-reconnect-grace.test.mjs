import test from "node:test";
import assert from "node:assert/strict";
import { WorkstationDO } from "../dist/workstation-do.js";
import { EPOCH2_CONTRACT } from "../dist/contracts/epoch2.js";
import { RUNTIME_EXECUTION_CONTRACT } from "../dist/contracts/runtime.js";

const RETIRED_EPOCH1_IDENTITY = {
  contract_epoch: 1,
  contract_hash: "sha256:3f23083ae31b977dad21b1ec9d6919c49e1067a27f7b7eea7bdd021b54770c0d",
};

class FakeStorage {
  constructor(events) {
    this.events = events;
    this.map = new Map();
  }
  async get(key) { return this.map.get(key); }
  async put(keyOrEntries, value) {
    const entries = typeof keyOrEntries === "string" ? { [keyOrEntries]: value } : keyOrEntries;
    for (const [key, entry] of Object.entries(entries)) {
      this.events.push(["put", key]);
      this.map.set(key, entry);
    }
  }
  async delete(key) { this.events.push(["delete", String(key)]); this.map.delete(key); }
  async list({ prefix } = {}) {
    return new Map([...this.map].filter(([key]) => !prefix || String(key).startsWith(prefix)));
  }
  async getAlarm() { return null; }
  async setAlarm(value) { this.events.push(["setAlarm", Number(value)]); }
  async deleteAlarm() { this.events.push(["deleteAlarm"]); }
}

function activeSocket() {
  return {
    deserializeAttachment: () => ({ active: true, registered: true }),
    serializeAttachment: () => {},
    send: () => {},
    close: () => {},
  };
}

function makeSubject() {
  const events = [];
  const storage = new FakeStorage(events);
  const sockets = [];
  const state = {
    id: { name: "prod-real-runtime" },
    storage,
    blockConcurrencyWhile: async (fn) => fn(),
    getWebSockets: () => sockets,
    acceptWebSocket: () => {},
  };
  return { subject: new WorkstationDO(state, { LINK_RECONNECT_GRACE_MS: "100" }), sockets, events };
}

async function init(subject) {
  const response = await subject.fetch(new Request("https://do/internal/status"));
  assert.equal(response.status, 200);
}

test("reconnect grace fails fast for a workstation that has never connected", async () => {
  const { subject, events } = makeSubject();
  await init(subject);
  const started = Date.now();
  assert.equal(await subject.waitForActiveLink(Date.now() + 1_000), false);
  assert.ok(Date.now() - started < 80, "never-connected workstation must not spend reconnect grace");
  assert.deepEqual(events, [], "grace decision must not mutate Durable Storage or alarms");
});

test("offline forward returns a self-describing bounded recovery policy", async () => {
  const { subject, events } = makeSubject();
  await init(subject);
  const response = await subject.forwardInternal({
    kind: "request",
    requestId: "offline-policy",
    op: "herdr_inspect",
    deadlineMs: Date.now() + 1_000,
  });
  assert.equal(response.status, 503);
  const body = await response.json();
  assert.equal(body.status, "error");
  assert.equal(body.error.code, "workstation_offline");
  assert.equal(body.error.retryable, true);
  assert.equal(body.error.requires_human, false);
  assert.equal(body.error.delivery_state, "not_delivered");
  assert.equal(body.error.retry_after_ms, 5_000);
  assert.deepEqual(body.error.recovery, {
    action: "retry_read_only_probe",
    probe_tool: "herdr_inspect",
    max_attempts: 3,
    backoff_ms: [5_000, 10_000, 20_000],
    mutation_replay: "only_after_not_delivered_or_verified_not_applied",
  });
  assert.deepEqual(events, [], "offline recovery metadata must not consume Durable Storage writes or alarms");
});

test("recently disconnected workstation waits and wakes immediately when a validated link returns", async () => {
  const { subject, sockets, events } = makeSubject();
  await init(subject);
  const now = Date.now();
  subject.session = {
    schemaVersion: 1,
    workstationId: "prod-real-runtime",
    status: "offline",
    connectedAtMs: now - 1_000,
    disconnectedAtMs: now,
  };
  const started = Date.now();
  const waiting = subject.waitForActiveLink(Date.now() + 1_000);
  setTimeout(() => {
    sockets.push(activeSocket());
    subject.notifyLinkAvailable();
  }, 15);
  assert.equal(await waiting, true);
  const elapsed = Date.now() - started;
  assert.ok(elapsed >= 10 && elapsed < 80, `validated link should wake grace promptly, elapsed=${elapsed}`);
  assert.deepEqual(events, [], "reconnect grace must remain process-local with zero DO writes/alarms");
});

test("user cannot attach a retired epoch1 runtime through the Durable Object | Given an epoch1 runtime identity | When it sends hello to the production WorkstationDO | Then the ack reports contract_mismatch and the socket is closed", async () => {
  const { subject } = makeSubject();
  await init(subject);
  const sent = [];
  const closed = [];
  let attachment = null;
  const ws = {
    serializeAttachment: (value) => { attachment = value; },
    deserializeAttachment: () => attachment ?? {},
    send: (frame) => sent.push(JSON.parse(frame)),
    close: (code, reason) => closed.push([code, reason]),
  };

  await subject.handleHello({
    protocol_version: 1,
    kind: "hello",
    workstation_id: "prod-real-runtime",
    link_version: "0.4.6",
    boot_id: "boot-epoch1",
    connected_at_ms: Date.now(),
    runtime: {
      runtime_version: "0.4.6",
      runtime_generation: "rust-epoch1",
      contract_epoch: RETIRED_EPOCH1_IDENTITY.contract_epoch,
      contract_hash: RETIRED_EPOCH1_IDENTITY.contract_hash,
    },
    capabilities: [],
  }, ws);

  assert.equal(sent.length, 1, "an epoch1 hello must receive exactly one ack");
  assert.equal(sent[0].kind, "hello_ack");
  assert.equal(sent[0].ok, false);
  assert.equal(sent[0].code, "contract_mismatch");
  assert.match(sent[0].message, /epoch 7/, "{sent}");
  assert.match(sent[0].message, /7\/6\/5\/4\/2/, "{sent}");
  assert.equal(sent[0].workstation_id, "prod-real-runtime");
  assert.deepEqual(closed, [[1008, "contract mismatch"]]);

  const status = await (await subject.fetch(new Request("https://do/internal/status"))).json();
  assert.equal(status.status, "offline", "a rejected hello must never mark the workstation online");
});

test("validated hello records disconnect recovery duration and count in durable status", async () => {
  const { subject } = makeSubject();
  await init(subject);
  const disconnectedAtMs = Date.now() - 42;
  subject.session = {
    schemaVersion: 1,
    workstationId: "prod-real-runtime",
    status: "offline",
    connectedAtMs: disconnectedAtMs - 1_000,
    disconnectedAtMs,
    reconnectCount: 3,
  };
  const sent = [];
  let attachment = null;
  const ws = {
    serializeAttachment: (value) => { attachment = value; },
    deserializeAttachment: () => attachment ?? {},
    send: (frame) => sent.push(JSON.parse(frame)),
    close: () => {},
  };
  await subject.handleHello({
    protocol_version: 1,
    kind: "hello",
    workstation_id: "prod-real-runtime",
    link_version: "0.4.6",
    boot_id: "boot-recovered",
    connected_at_ms: Date.now(),
    runtime: {
      runtime_version: "0.4.6",
      runtime_generation: "rust-recovered",
      contract_epoch: EPOCH2_CONTRACT.contract_epoch,
      contract_hash: EPOCH2_CONTRACT.contract_hash,
    },
    capabilities: [],
  }, ws);

  const response = await subject.fetch(new Request("https://do/internal/status"));
  assert.equal(response.status, 200);
  const body = await response.json();
  assert.equal(body.status, "online");
  assert.equal(body.reconnectCount, 4);
  assert.ok(body.lastReconnectDurationMs >= 0);
  assert.ok(body.lastReconnectDurationMs < 5_000);
  assert.equal(body.lastReconnectCrossedRecycleThreshold, false);
  assert.equal(typeof body.lastRecoveredAtMs, "number");
  assert.equal(sent.at(-2).kind, "hello_ack");
  assert.equal(sent.at(-2).ok, true);
  assert.equal(sent.at(-1).kind, "status");
  assert.equal(sent.at(-1).workstation_id, "prod-real-runtime");
  assert.equal(sent.at(-1).query, true);
  assert.equal(typeof sent.at(-1).sent_at_ms, "number");
});

test("user with an old runtime keeps working | Given a herdr_call with object params | When the peer runtime validates as epoch 2 vs epoch 7 | Then the wire carries the string form only for the epoch-2 peer and the object form otherwise", async () => {
  const helloFor = (contract) => ({
    protocol_version: 1,
    kind: "hello",
    workstation_id: "prod-real-runtime",
    link_version: "0.4.6",
    boot_id: `boot-epoch-${contract.contract_epoch}`,
    connected_at_ms: Date.now(),
    runtime: {
      runtime_version: "1.0.0",
      runtime_generation: `rust-epoch-${contract.contract_epoch}`,
      contract_epoch: contract.contract_epoch,
      contract_hash: contract.contract_hash,
    },
    capabilities: [],
  });
  const connectPeer = async (subject, sockets, contract) => {
    const ws = activeSocket();
    sockets.push(ws);
    const helloSent = [];
    ws.send = (frame) => helloSent.push(JSON.parse(frame));
    ws.serializeAttachment = () => {};
    let attachment = { active: true, registered: true };
    ws.deserializeAttachment = () => attachment;
    ws.serializeAttachment = (value) => { attachment = value; };
    await subject.handleHello(helloFor(contract), ws);
    assert.equal(helloSent.find((frame) => frame.kind === "hello_ack")?.ok, true);
    ws.send = () => {};
    return ws;
  };
  const forwardObjectParams = async (subject, sockets) => {
    const wireFrames = [];
    for (const ws of sockets) {
      ws.send = (frame) => wireFrames.push(JSON.parse(frame));
    }
    const pending = subject.forwardInternal({
      kind: "request",
      requestId: `wire-epoch-${crypto.randomUUID()}`,
      op: "herdr_call",
      args: { method: "work.pickup", params: { worktree: "/repo" } },
      deadlineMs: Date.now() + 5_000,
    });
    // The send happens inside the forward's async continuation; yield once so
    // the tool_request frame lands before we look for it.
    await new Promise((resolve) => setTimeout(resolve, 10));
    const toolRequest = wireFrames.find((frame) => frame.kind === "tool_request");
    assert.ok(toolRequest, "the request must reach the link socket");
    // Settle it so the forward promise resolves and the ledger does not leak
    // into the next scenario.
    await subject.handleToolResult({
      protocol_version: 1,
      kind: "tool_result",
      workstation_id: "prod-real-runtime",
      request_id: toolRequest.request_id,
      result: { ok: true },
      served_at_ms: Date.now(),
    });
    await pending;
    return toolRequest;
  };

  const epoch2 = makeSubject();
  await init(epoch2.subject);
  await connectPeer(epoch2.subject, epoch2.sockets, EPOCH2_CONTRACT);
  const epoch2Wire = await forwardObjectParams(epoch2.subject, epoch2.sockets);
  assert.equal(typeof epoch2Wire.arguments.params, "string",
    "epoch 2 publishes params as a JSON object string only, so objects serialize for that peer");
  assert.deepEqual(JSON.parse(epoch2Wire.arguments.params), { worktree: "/repo" });

  const epoch7 = makeSubject();
  await init(epoch7.subject);
  await connectPeer(epoch7.subject, epoch7.sockets, RUNTIME_EXECUTION_CONTRACT);
  const epoch7Wire = await forwardObjectParams(epoch7.subject, epoch7.sockets);
  assert.deepEqual(epoch7Wire.arguments.params, { worktree: "/repo" },
    "epoch 3+ runtimes accept the union, so the object shape passes through verbatim (#1119)");

  // String params are the caller's wire shape in every epoch: they must reach
  // even an epoch-2 peer byte-for-byte, including integers beyond 2^53.
  const cursorParams = '{"cursor":9007199254740993}';
  const stringWireFrames = [];
  for (const ws of epoch2.sockets) ws.send = (frame) => stringWireFrames.push(JSON.parse(frame));
  const stringPending = epoch2.subject.forwardInternal({
    kind: "request",
    requestId: "wire-string-cursor",
    op: "herdr_call",
    args: { method: "herdr_mcp.terminal.read", params: cursorParams },
    deadlineMs: Date.now() + 5_000,
  });
  await new Promise((resolve) => setTimeout(resolve, 10));
  const stringToolRequest = stringWireFrames.find((frame) => frame.kind === "tool_request");
  assert.ok(stringToolRequest, "the string-params request must reach the link socket");
  assert.equal(stringToolRequest.arguments.params, cursorParams, "string params are never decoded or reserialized");
  await epoch2.subject.handleToolResult({
    protocol_version: 1,
    kind: "tool_result",
    workstation_id: "prod-real-runtime",
    request_id: stringToolRequest.request_id,
    result: { ok: true },
    served_at_ms: Date.now(),
  });
  await stringPending;
});

test("user request shape follows the connection that actually carries it | Given a mutation submitted while the link is down inside the reconnect grace | When the returning link validates a different contract epoch | Then the outbound frame is shaped by the new peer's verified hello, never the previous one", async () => {
  for (const [previous, next, expectString] of [
    [RUNTIME_EXECUTION_CONTRACT, EPOCH2_CONTRACT, true],
    [EPOCH2_CONTRACT, RUNTIME_EXECUTION_CONTRACT, false],
  ]) {
    const { subject, sockets } = makeSubject();
    await init(subject);
    const helloFor = (contract) => ({
      protocol_version: 1,
      kind: "hello",
      workstation_id: "prod-real-runtime",
      link_version: "0.4.6",
      boot_id: `boot-reconnect-${contract.contract_epoch}`,
      connected_at_ms: Date.now(),
      runtime: {
        runtime_version: "1.0.0",
        runtime_generation: `rust-${contract.contract_epoch}`,
        contract_epoch: contract.contract_epoch,
        contract_hash: contract.contract_hash,
      },
      capabilities: [],
    });
    const connect = async (contract) => {
      const frames = [];
      let attachment = { active: true, registered: true };
      const ws = {
        deserializeAttachment: () => attachment,
        serializeAttachment: (value) => { attachment = value; },
        close: () => {},
        send: (frame) => frames.push(JSON.parse(frame)),
      };
      sockets.push(ws);
      await subject.handleHello(helloFor(contract), ws);
      assert.equal(frames.find((frame) => frame.kind === "hello_ack")?.ok, true);
      return { ws, frames };
    };

    await connect(previous);
    // The previous link drops. The mutation is submitted while no socket is
    // present but the session still sits inside the reconnect grace window.
    sockets.length = 0;
    const pending = subject.forwardInternal({
      kind: "request",
      requestId: `reconnect-shape-${previous.contract_epoch}-to-${next.contract_epoch}`,
      op: "herdr_call",
      args: { method: "work.pickup", params: { worktree: "/repo" } },
      deadlineMs: Date.now() + 5_000,
    });
    const { frames } = await connect(next);
    // Wait for the send continuation to run rather than a fixed timer: poll
    // the captured frames briefly.
    let wire;
    for (let attempt = 0; attempt < 50 && !wire; attempt += 1) {
      wire = frames.find((frame) => frame.kind === "tool_request");
      if (!wire) await new Promise((resolve) => setTimeout(resolve, 5));
    }
    assert.ok(wire, `the mutation must reach the reconnected epoch-${next.contract_epoch} link`);
    if (expectString) {
      assert.equal(typeof wire.arguments.params, "string",
        `${previous.contract_epoch} -> ${next.contract_epoch} reconnect: the epoch-2 peer must receive the string form, not the previous peer's object shape`);
      assert.deepEqual(JSON.parse(wire.arguments.params), { worktree: "/repo" });
    } else {
      assert.deepEqual(wire.arguments.params, { worktree: "/repo" },
        `${previous.contract_epoch} -> ${next.contract_epoch} reconnect: the modern peer must receive the object form, not the previous peer's string shape`);
    }
    await subject.handleToolResult({
      protocol_version: 1,
      kind: "tool_result",
      workstation_id: "prod-real-runtime",
      request_id: wire.request_id,
      result: { ok: true },
      served_at_ms: Date.now(),
    });
    await pending;
  }
});

test("user request is never delivered to an unverified peer | Given a link socket that never completed a contract hello | When a call is forwarded | Then zero bytes reach the socket and the response reports not_delivered", async () => {
  const { subject, sockets } = makeSubject();
  await init(subject);
  const frames = [];
  // A socket that is active+registered but carries no validated hello facts —
  // the pre-hello window shape the acceptance window must never trust.
  const ws = {
    deserializeAttachment: () => ({ active: true, registered: true }),
    serializeAttachment: () => {},
    close: () => {},
    send: (frame) => frames.push(JSON.parse(frame)),
  };
  sockets.push(ws);
  const response = await subject.forwardInternal({
    kind: "request",
    requestId: "unverified-hello-zero-send",
    op: "herdr_call",
    args: { method: "work.pickup", params: { worktree: "/repo" } },
    deadlineMs: Date.now() + 5_000,
  });
  const body = await response.json();
  assert.equal(frames.length, 0, "no frame may leave for a peer whose hello was never validated");
  assert.equal(body.status, "error");
  assert.equal(body.error.delivery_state, "not_delivered");
  assert.match(body.error.message, /verified contract hello/);
});
