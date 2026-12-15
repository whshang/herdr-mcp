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

test("user sees periodic real-path probe stay healthy with bounded DO writes | Given a connected workstation | When 60s liveness probes receive healthy status replies | Then health stays ok and repeated probes write zero session rows", async () => {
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
    clock.now += 30_000;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal((await readInternalStatus(subject)).runtimeHealth, "ok");

    storage.mutations.length = 0;
    sock.sent.length = 0;

    // 60s heartbeat: triggers periodic status query=true without writing DO storage.
    clock.now += LIVENESS_PROBE_INTERVAL_MS - 30_000;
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

    // Another 30s heartbeat: regular status reply (not query=true), zero DO storage writes.
    clock.now += 30_000;
    await subject.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.length, 2);
    assert.equal(sock.sent[1].query, undefined);
    assert.equal(sock.sent[1].healthy, true);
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
    clock.now += 30_000;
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

    storage.mutations.length = 0;
    clock.now += LIVENESS_PROBE_INTERVAL_MS;
    await woken.webSocketMessage(sock.ws, heartbeatFrame(clock.now));
    assert.equal(sock.sent.at(-1)?.query, true);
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
