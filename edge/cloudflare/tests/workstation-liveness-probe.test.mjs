import test from "node:test";
import assert from "node:assert/strict";
import { WorkstationDO } from "../dist/workstation-do.js";
import { RUNTIME_EXECUTION_CONTRACT } from "../dist/contracts/runtime.js";
import {
  LIVENESS_PROBE_INTERVAL_MS,
  LIVENESS_PROBE_TIMEOUT_MS,
} from "../dist/limits.js";
import { parseSession } from "../dist/state.js";

class FakeStorage {
  constructor(entries = []) {
    this.map = new Map(entries);
    this.alarm = null;
    this.mutations = [];
  }
  async get(key) { return this.map.get(key); }
  async put(keyOrEntries, value) {
    const entries = typeof keyOrEntries === "string" ? { [keyOrEntries]: value } : keyOrEntries;
    for (const [key, entry] of Object.entries(entries)) {
      this.mutations.push(["put", key]);
      this.map.set(key, entry);
    }
  }
  async delete(key) { this.mutations.push(["delete", String(key)]); this.map.delete(key); }
  async list({ prefix } = {}) {
    return new Map([...this.map].filter(([key]) => !prefix || String(key).startsWith(prefix)));
  }
  async getAlarm() { return this.alarm; }
  async setAlarm(value) { this.mutations.push(["setAlarm", Number(value)]); this.alarm = Number(value); }
  async deleteAlarm() { this.mutations.push(["deleteAlarm"]); this.alarm = null; }
}

function makeFakeSocket() {
  const sent = [];
  let attachment = null;
  return {
    sent,
    ws: {
      deserializeAttachment: () => attachment,
      serializeAttachment: (value) => { attachment = value; },
      send: (frame) => { sent.push(JSON.parse(frame)); },
      close: () => {},
    },
    getAttachment: () => attachment,
  };
}

function makeDo(storage, sockets) {
  return new WorkstationDO(
    {
      id: { name: "ws-liveness" },
      storage,
      blockConcurrencyWhile: async (fn) => fn(),
      getWebSockets: () => sockets.map((entry) => entry.ws),
      acceptWebSocket: () => {},
    },
    { EDGE_VERSION: "test-edge" },
  );
}

async function withFakeNow(run) {
  const realNow = Date.now;
  const clock = { now: 1_750_000_000_000 };
  Date.now = () => clock.now;
  try {
    return await run(clock);
  } finally {
    Date.now = realNow;
  }
}

async function connectHello(subject, ws, now) {
  await subject.webSocketMessage(
    ws,
    JSON.stringify({
      protocol_version: 1,
      kind: "hello",
      workstation_id: "ws-liveness",
      link_version: "1.5.1",
      boot_id: "boot-1",
      connected_at_ms: now,
      runtime: {
        runtime_version: "1.5.1",
        runtime_commit: null,
        runtime_generation: "gen-1",
        herdr_version: null,
        herdr_protocol: "20",
        contract_epoch: RUNTIME_EXECUTION_CONTRACT.contract_epoch,
        contract_hash: RUNTIME_EXECUTION_CONTRACT.contract_hash,
      },
    }),
  );
}

function heartbeatFrame(now) {
  return JSON.stringify({
    protocol_version: 1,
    kind: "heartbeat",
    workstation_id: "ws-liveness",
    boot_id: "boot-1",
    sent_at_ms: now,
    active_requests: 0,
    runtime: {
      runtime_version: "1.5.1",
      runtime_commit: null,
      runtime_generation: "gen-1",
      herdr_version: null,
      herdr_protocol: "20",
      contract_epoch: RUNTIME_EXECUTION_CONTRACT.contract_epoch,
      contract_hash: RUNTIME_EXECUTION_CONTRACT.contract_hash,
    },
  });
}

async function readInternalStatus(subject) {
  const res = await subject.fetch(new Request("https://do/internal/status"));
  return res.json();
}

async function forwardInspect(subject, requestId, deadlineMs) {
  const res = await subject.fetch(new Request("https://do/internal/forward", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      kind: "request",
      requestId,
      op: "herdr_inspect",
      opClass: "read",
      args: {},
      deadlineMs,
      contractEpoch: 6,
    }),
  }));
  return { status: res.status, body: await res.json() };
}

test("user sees periodic real-path probe stay healthy with bounded DO writes | Given a connected workstation | When 300s liveness probes run even with negative heartbeat jitter | Then probes fire once the interval elapses, health stays ok, and repeated probes write zero session rows", async () => {
  assert.equal(LIVENESS_PROBE_INTERVAL_MS, 300_000);
  await withFakeNow(async (clock) => {
    const storage = new FakeStorage();
    const sock = makeFakeSocket();
    const subject = makeDo(storage, [sock]);

    await connectHello(subject, sock.ws, clock.now);
    assert.equal(sock.sent.length, 2, "hello triggers hello_ack and initial status query");
    assert.equal(sock.sent[1].kind, "status");
    assert.equal(sock.sent[1].query, true);

    // Answer the initial probe with healthy=true and warm the first heartbeat so runtimeStatus matches steady state.
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now + 50,
      }),
    );
    clock.now += 29_500;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    storage.mutations.length = 0;
    sock.sent.length = 0;

    // Advance past LIVENESS_PROBE_INTERVAL_MS even when heartbeats arrive slightly early.
    clock.now += LIVENESS_PROBE_INTERVAL_MS - 29_500;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.length, 1);
    assert.equal(sock.sent[0].kind, "status");
    assert.equal(sock.sent[0].query, true);
    assert.deepEqual(storage.mutations, [], "periodic probe must not write DO storage when state is unchanged");

    // Healthy status answer clears pending probe and performs zero storage writes.
    clock.now += 40;
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now,
      }),
    );
    assert.deepEqual(storage.mutations, [], "steady healthy status reply must not write DO storage");
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    // Next heartbeat crosses the 5-min last_seen checkpoint; the following 30s beat writes zero DO storage.
    clock.now += 30_000;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.length, 2);
    assert.equal(sock.sent[1].query, undefined);
    assert.equal(sock.sent[1].healthy, true);
    storage.mutations.length = 0;
    clock.now += 30_000;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.deepEqual(storage.mutations, [], "steady heartbeat between probes must not write DO storage");
  });
});

test("user sees degraded health preserved across heartbeats until recovery | Given an unhealthy local /mcp status report | When subsequent heartbeats arrive and then a healthy status arrives | Then heartbeats do not overwrite degraded and healthy status restores ok", async () => {
  await withFakeNow(async (clock) => {
    const storage = new FakeStorage();
    const sock = makeFakeSocket();
    const subject = makeDo(storage, [sock]);

    await connectHello(subject, sock.ws, clock.now);
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: false,
        health_details: "timeout",
        sent_at_ms: clock.now + 100,
      }),
    );
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "degraded");

    // Subsequent heartbeats MUST NOT overwrite health back to "ok".
    clock.now += 30_000;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "degraded");

    const parsed = parseSession(storage.map.get("session"));
    assert.equal(parsed.ok, true);
    assert.equal(parsed.session.runtimeStatus?.health, "degraded");

    // Next healthy status reply restores health to "ok".
    clock.now += LIVENESS_PROBE_INTERVAL_MS;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.at(-1)?.query, true);
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now + 20,
      }),
    );
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");
  });
});

test("user sees unanswered probe timeout degrade workstation across hibernation | Given a status query with no reply | When the 15s probe deadline expires across DO hibernation | Then status and heartbeat report degraded with one state-change write", async () => {
  await withFakeNow(async (clock) => {
    const storage = new FakeStorage();
    const sock = makeFakeSocket();
    const subject = makeDo(storage, [sock]);

    await connectHello(subject, sock.ws, clock.now);
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now + 20,
      }),
    );

    // Advance 60s -> send periodic probe, then simulate DO hibernation by constructing a fresh WorkstationDO over the same storage & socket attachment.
    clock.now += LIVENESS_PROBE_INTERVAL_MS;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.at(-1)?.query, true);

    const woken = makeDo(storage, [sock]);
    clock.now += LIVENESS_PROBE_TIMEOUT_MS;
    storage.mutations.length = 0;

    // Read-only /internal/status detects expired pending probe without writing storage.
    const statusView = await readInternalStatus(woken);
    assert.equal(statusView.runtimeHealth, "degraded");
    assert.deepEqual(storage.mutations, []);

    // Next heartbeat persists degraded once; another unanswered probe later writes zero additional session rows.
    await woken.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(storage.mutations.filter(([op, key]) => op === "put" && key === "session").length, 1);

    clock.now += LIVENESS_PROBE_INTERVAL_MS;
    await woken.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.at(-1)?.query, true);
    storage.mutations.length = 0;
    clock.now += LIVENESS_PROBE_TIMEOUT_MS;
    await woken.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.deepEqual(
      storage.mutations.filter(([op, key]) => op === "put" && key === "session"),
      [],
      "repeated probe timeout while already degraded must not rewrite session",
    );
  });
});

test("user sees two consecutive request timeouts degrade and next success clear | Given a healthy online workstation | When two forwarded requests end in request_timeout and a later request succeeds | Then health turns degraded after the second timeout and clears on success", async () => {
  await withFakeNow(async (clock) => {
    const storage = new FakeStorage();
    const sock = makeFakeSocket();
    const subject = makeDo(storage, [sock]);

    await connectHello(subject, sock.ws, clock.now);
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now + 10,
      }),
    );
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    // Single timeout followed by a non-timeout tool_error must reset streak and stay ok.
    const r1 = await forwardInspect(subject, "req-to-1", clock.now + 20);
    assert.equal(r1.body.completion.error.code, "request_timeout");
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    const pErr = forwardInspect(subject, "req-other-err", clock.now + 5_000);
    await new Promise((resolve) => setTimeout(resolve, 5));
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "tool_error",
        workstation_id: "ws-liveness",
        request_id: "req-other-err",
        code: "invalid_params",
        retryable: false,
        delivery_state: "delivered",
      }),
    );
    const rErr = await pErr;
    assert.equal(rErr.status, 200);
    assert.equal(rErr.body.completion.error.code, "internal_error");
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    // Two consecutive request_timeouts (one DO deadline, one Link local_mcp_timeout) -> degraded.
    const r2 = await forwardInspect(subject, "req-to-2", clock.now + 20);
    assert.equal(r2.body.completion.error.code, "request_timeout");
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    const p3 = forwardInspect(subject, "req-to-3", clock.now + 5_000);
    await new Promise((resolve) => setTimeout(resolve, 5));
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "tool_error",
        workstation_id: "ws-liveness",
        request_id: "req-to-3",
        code: "local_mcp_timeout",
        retryable: true,
        delivery_state: "delivery_unknown",
      }),
    );
    assert.equal((await p3).body.completion.error.code, "request_timeout");
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "degraded");

    // Next forwarded success clears degraded back to ok.
    const p4 = forwardInspect(subject, "req-ok-4", clock.now + 5_000);
    await new Promise((resolve) => setTimeout(resolve, 5));
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "tool_result",
        workstation_id: "ws-liveness",
        request_id: "req-ok-4",
        result: { ok: true },
        served_at_ms: clock.now,
      }),
    );
    assert.equal((await p4).body.completion.status, "ok");
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");
  });
});

test("user sees overdue probe cleared by a forwarded request success | Given a status query whose reply never arrived past 15s | When a forwarded request succeeds before the next heartbeat | Then status and the next heartbeat stay ok instead of reporting degraded", async () => {
  await withFakeNow(async (clock) => {
    const storage = new FakeStorage();
    const sock = makeFakeSocket();
    const subject = makeDo(storage, [sock]);

    await connectHello(subject, sock.ws, clock.now);
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now + 10,
      }),
    );

    // Trigger periodic probe at 55s, then let it pass the 15s timeout without replying.
    clock.now += LIVENESS_PROBE_INTERVAL_MS;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.at(-1)?.query, true);

    clock.now += LIVENESS_PROBE_TIMEOUT_MS + 1_000;
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "degraded");

    // A real forwarded request succeeds before the next heartbeat.
    const p = forwardInspect(subject, "req-clear-overdue-probe", clock.now + 5_000);
    await new Promise((resolve) => setTimeout(resolve, 5));
    await subject.webSocketMessage(
      sock.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "tool_result",
        workstation_id: "ws-liveness",
        request_id: "req-clear-overdue-probe",
        result: { ok: true },
        served_at_ms: clock.now,
      }),
    );
    assert.equal((await p).body.completion.status, "ok");
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    // Next heartbeat must not mark degraded from that already-cleared overdue probe.
    clock.now += 15_000;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");
  });
});

test("user sees orphaned pre-reconnect timeouts never degrade a new connection | Given two durable mutations sent on an old connection before reconnect | When their alarm deadlines expire after a fresh hello | Then the new connection remains ok", async () => {
  await withFakeNow(async (clock) => {
    const storage = new FakeStorage();
    const sock1 = makeFakeSocket();
    const sockets = [sock1];
    const subject = new WorkstationDO(
      {
        id: { name: "ws-liveness" },
        storage,
        blockConcurrencyWhile: async (fn) => fn(),
        getWebSockets: () => sockets.map((entry) => entry.ws),
        acceptWebSocket: () => {},
      },
      { EDGE_VERSION: "test-edge" },
    );

    await connectHello(subject, sock1.ws, clock.now);
    await subject.webSocketMessage(
      sock1.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now + 10,
      }),
    );

    // Submit 2 durable mutations on sock1; leave them pending in flight.
    const mut1 = subject.fetch(new Request("https://do/internal/forward", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        kind: "request",
        requestId: "orphan-mut-1",
        op: "herdr_exec",
        opClass: "mutating",
        args: { command: "echo 1" },
        deadlineMs: clock.now + 10_000,
        contractEpoch: 6,
      }),
    }));
    const mut2 = subject.fetch(new Request("https://do/internal/forward", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        kind: "request",
        requestId: "orphan-mut-2",
        op: "herdr_exec",
        opClass: "mutating",
        args: { command: "echo 2" },
        deadlineMs: clock.now + 10_000,
        contractEpoch: 6,
      }),
    }));
    await new Promise((resolve) => setTimeout(resolve, 10));

    // Reconnect with a brand new socket (sock2 supersedes sock1 via handleHello).
    const sock2 = makeFakeSocket();
    sockets.push(sock2);
    clock.now += 1_000;
    await connectHello(subject, sock2.ws, clock.now);
    await subject.webSocketMessage(
      sock2.ws,
      JSON.stringify({
        protocol_version: 1,
        kind: "status",
        workstation_id: "ws-liveness",
        healthy: true,
        sent_at_ms: clock.now + 10,
      }),
    );
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    // Advance past the orphaned mutations' deadline and trigger DO alarm().
    clock.now += 10_000;
    await subject.alarm();
    const [res1, res2] = await Promise.all([mut1, mut2]);
    assert.equal((await res1.json()).completion.error.code, "request_timeout");
    assert.equal((await res2.json()).completion.error.code, "request_timeout");

    // New connection must NOT be degraded by orphaned pre-reconnect timeouts.
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");
  });
});
