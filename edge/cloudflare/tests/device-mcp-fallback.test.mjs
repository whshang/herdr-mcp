import { test } from "node:test";
import assert from "node:assert/strict";

import worker from "../dist/index.js";
import { DeviceRegistryDO } from "../dist/device-registry-do.js";
import { encodeDeviceRef } from "../dist/device-refs.js";
import { OAuthStoreDO } from "../dist/oauth-store-do.js";

// #1094 P0-b: /mcp accepts an enrolled device's own credential as a
// `device:<id>` principal — fleet-control capable, never fleet admin, never
// force takeover.

class Storage {
  constructor() { this.map = new Map(); this._queue = Promise.resolve(); }
  async get(key) { return this.map.get(key); }
  async put(key, value) { this.map.set(key, structuredClone(value)); }
  async delete(keyOrKeys) {
    if (Array.isArray(keyOrKeys)) {
      let deleted = 0;
      for (const key of keyOrKeys) if (this.map.delete(key)) deleted += 1;
      return deleted;
    }
    return this.map.delete(keyOrKeys);
  }
  async list({ prefix } = {}) { return new Map([...this.map].filter(([key]) => !prefix || key.startsWith(prefix))); }
  transaction(fn) {
    const run = this._queue.then(() => fn(this));
    this._queue = run.then(() => undefined, () => undefined);
    return run;
  }
}

const namespace = (stub) => ({ idFromName: () => "singleton", get: () => stub });

function makeHarness(envOverrides = {}) {
  const storage = new Storage();
  const oauthStorage = new Storage();
  const forwarded = [];
  const workstationNamespace = {
    idFromName: (name) => name,
    get: (workstationId) => ({
      async fetch(request) {
        const pathname = new URL(request.url).pathname;
        if (pathname === "/internal/forward") {
          const payload = await request.json();
          forwarded.push({ workstationId, payload });
          return new Response(JSON.stringify({ status: "ok", completion: { status: "ok", result: { served: true, workstationId } } }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        }
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      },
    }),
  };
  const registry = new DeviceRegistryDO(
    { storage },
    { LINK_SHARED_SECRET: "legacy-secret", WORKSTATION_DO: workstationNamespace },
  );
  const oauth = new OAuthStoreDO(
    { storage: oauthStorage },
    { OAUTH_ISSUER: "https://edge.example" },
  );
  const env = {
    DEVICE_REGISTRY_DO: namespace(registry),
    WORKSTATION_DO: workstationNamespace,
    OAUTH_STORE_DO: namespace(oauth),
    OAUTH_ISSUER: "https://edge.example",
    DEV_MCP_BEARER_SECRET: "dev-operator-secret",
    STATIC_MCP_BEARER_SECRET: "static-operator-secret",
    LINK_SHARED_SECRET: "legacy-secret",
    DEFAULT_WORKSTATION_ID: "w1",
    ...envOverrides,
  };
  return { storage, forwarded, registry, oauth, env };
}

async function enrollDevice(registry) {
  const create = await registry.fetch(new Request("https://registry.internal/internal/devices/pairings", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ttl_seconds: 60, worker_context: "herdr-edge@test" }),
  }));
  const created = await create.json();
  const consume = await registry.fetch(new Request("https://registry.internal/internal/devices/pairings/consume", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ pairing_id: created.pairing_id, code: created.code, worker_context: "herdr-edge@test" }),
  }));
  return consume.json(); // { device_id, credential_id, device_secret, workstation_id }
}

function deviceCall(env, device, id, name, args = {}, includeWorkstation = true) {
  const headers = {
    "content-type": "application/json",
    authorization: `Bearer ${device.device_secret}`,
  };
  if (includeWorkstation) headers["x-herdr-workstation"] = device.workstation_id;
  return worker.fetch(new Request("https://edge.example/mcp", {
    method: "POST",
    headers,
    body: JSON.stringify({ jsonrpc: "2.0", id, method: "tools/call", params: { name, arguments: args } }),
  }), env);
}

async function deviceCallJson(env, device, id, name, args = {}, includeWorkstation = true) {
  const response = await deviceCall(env, device, id, name, args, includeWorkstation);
  const body = await response.json();
  return { response, body, result: body.result?.structuredContent };
}

async function deviceFleetCall(env, device, id, method, params = {}) {
  return deviceCallJson(env, device, id, "herdr_call", { method, params: JSON.stringify(params) });
}

test("user reaches /mcp with an enrolled device credential | Given a paired device | When the device presents its own credential | Then ordinary tools and fleet control work as a bound device:<id> principal", async () => {
  const h = makeHarness();
  const device = await enrollDevice(h.registry);

  // Ordinary edge-local read tool: bound to its own device only.
  const devices = await deviceCallJson(h.env, device, 1, "herdr_devices");
  assert.equal(devices.result.ok, true);
  assert.equal(devices.result.scope, "bound_device");
  assert.equal(devices.result.bound_device_id, device.device_id);
  assert.deepEqual(devices.result.devices.map((d) => d.device_id), [device.device_id]);

  // Fleet control: dedicated device authority, never force takeover.
  const created = await deviceFleetCall(h.env, device, 2, "herdr_mcp.work_chain.create", { idempotency_key: "device-create" });
  assert.equal(created.result.ok, true);
  assert.equal(created.result.chain.creator_principal, `device:${device.device_id}`);

  const inspected = await deviceFleetCall(h.env, device, 3, "herdr_mcp.work_chain.inspect", {
    work_chain_id: created.result.chain.work_chain_id,
  });
  assert.equal(inspected.result.ok, true);

  const takeover = await deviceFleetCall(h.env, device, 4, "herdr_mcp.planner_lease.takeover", {
    work_chain_id: created.result.chain.work_chain_id,
    reason: "device",
    idempotency_key: "device-takeover",
  });
  assert.equal(takeover.result.code, "planner_lease_takeover_forbidden");
});

test("user cannot mint or revoke fleet identity with a device credential | Given a paired device | When edge_local management methods are invoked | Then all are denied before dispatch", async () => {
  const h = makeHarness();
  const device = await enrollDevice(h.registry);
  for (const method of [
    "herdr_mcp.device.pair",
    "herdr_mcp.device.revoke",
    "herdr_mcp.connector.approve",
    "herdr_mcp.connector.revoke",
  ]) {
    const { response, body } = await deviceCallJson(h.env, device, 10, "herdr_call", {
      method,
      params: method === "herdr_mcp.device.pair" ? JSON.stringify({ name: "other-device" }) : JSON.stringify({}),
    });
    assert.equal(response.status, 403, method);
    assert.equal(body.code, "device_principal_denied", method);
  }
});

test("user cannot use a device credential without workstation identity or after revocation | Given a paired then revoked device | When /mcp is called | Then requests are unauthorized", async () => {
  const h = makeHarness();
  const device = await enrollDevice(h.registry);

  // Missing x-herdr-workstation: no device principal can be minted.
  const noWs = await deviceCallJson(h.env, device, 20, "herdr_devices", {}, false);
  assert.equal(noWs.response.status, 401);

  // Revoked devices are refused at auth (revocation propagates centrally).
  await h.registry.fetch(new Request(`https://registry.internal/internal/devices/${device.device_id}/revoke`, { method: "POST" }));
  const revoked = await deviceCallJson(h.env, device, 21, "herdr_devices");
  assert.equal(revoked.response.status, 401);
});

test("user with an operator credential keeps unbound fleet visibility | Given a paired device | When an operator credential calls herdr_devices | Then the full fleet is returned", async () => {
  const h = makeHarness();
  const device = await enrollDevice(h.registry);
  const response = await worker.fetch(new Request("https://edge.example/mcp", {
    method: "POST",
    headers: { "content-type": "application/json", authorization: "Bearer dev-operator-secret" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 30, method: "tools/call", params: { name: "herdr_devices", arguments: {} } }),
  }), h.env);
  const body = await response.json();
  const result = body.result?.structuredContent;
  assert.equal(result.ok, true);
  assert.equal(result.scope, undefined);
  assert.equal(result.devices.length, 1);
  assert.equal(result.devices[0].device_id, device.device_id);
});

async function updateDeviceState(registry, deviceId, patch) {
  const currentResp = await registry.fetch(new Request(`https://registry.internal/internal/devices/${deviceId}`));
  const currentBody = await currentResp.json();
  assert.equal(currentResp.status, 200);
  const updated = { ...currentBody.device, ...patch };
  const putResp = await registry.fetch(new Request(`https://registry.internal/internal/devices/${deviceId}`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(updated),
  }));
  assert.equal(putResp.status, 200);
}

test("user reads same-device and peer same-registry devices with a device credential | Given two enrolled active devices and CROSS_DEVICE_GRANT_ENABLED=true | When device A calls same-device and cross-device read tools | Then reads route to the selected workstation with authoritative target verification and ref conflicts stay refused", async () => {
  const h = makeHarness({ CROSS_DEVICE_GRANT_ENABLED: "true" });
  const deviceA = await enrollDevice(h.registry);
  const deviceB = await enrollDevice(h.registry);

  // Same-device read (implicit and explicit) stays unchanged.
  const sameImplicit = await deviceCallJson(h.env, deviceA, 101, "herdr_inspect", {});
  assert.equal(sameImplicit.body.result.isError, undefined);
  assert.equal(h.forwarded.length, 1);
  assert.equal(h.forwarded[0].workstationId, deviceA.workstation_id);
  assert.equal(h.forwarded[0].payload.routeDeviceId, deviceA.device_id);

  const sameExplicit = await deviceCallJson(h.env, deviceA, 102, "herdr_inspect", { device: deviceA.device_id });
  assert.equal(sameExplicit.body.result.isError, undefined);
  assert.equal(h.forwarded.length, 2);
  assert.equal(h.forwarded[1].workstationId, deviceA.workstation_id);

  // Cross-device reads via explicit selector (public read tools + read-only herdr_call methods).
  const crossInspect = await deviceCallJson(h.env, deviceA, 103, "herdr_inspect", { device: deviceB.device_id });
  assert.equal(crossInspect.body.result.isError, undefined);
  assert.equal(h.forwarded.length, 3);
  assert.equal(h.forwarded[2].workstationId, deviceB.workstation_id);
  assert.equal(h.forwarded[2].payload.routeDeviceId, deviceB.device_id);
  assert.equal(h.forwarded[2].payload.executionFence.authorization, "active");
  assert.equal(h.forwarded[2].payload.executionFence.scheduling, "enabled");

  for (const method of ["herdr_mcp.terminal.list", "herdr_mcp.terminal.get", "herdr_mcp.terminal.read", "herdr_mcp.terminal.search"]) {
    const before = h.forwarded.length;
    const res = await deviceCallJson(h.env, deviceA, 104, "herdr_call", {
      device: deviceB.device_id,
      method,
      params: "{}",
    });
    assert.equal(res.body.result.isError, undefined, method);
    assert.equal(h.forwarded.length, before + 1, method);
    assert.equal(h.forwarded[before].workstationId, deviceB.workstation_id, method);
  }

  // Cross-device read via opaque device ref (no explicit device selector).
  const beforeRef = h.forwarded.length;
  const refB = encodeDeviceRef(deviceB.device_id, undefined, "w1:p1");
  const crossByRef = await deviceCallJson(h.env, deviceA, 105, "herdr_call", {
    method: "pane.wait_for_output",
    params: JSON.stringify({ pane_id: refB }),
  });
  assert.equal(crossByRef.body.result.isError, undefined);
  assert.equal(h.forwarded.length, beforeRef + 1);
  assert.equal(h.forwarded[beforeRef].workstationId, deviceB.workstation_id);

  // Conflicting selector vs opaque ref fails closed with zero business frames.
  const beforeConflict = h.forwarded.length;
  const refA = encodeDeviceRef(deviceA.device_id, undefined, "w1:p1");
  const conflict = await deviceCallJson(h.env, deviceA, 106, "herdr_call", {
    device: deviceB.device_id,
    method: "pane.wait_for_output",
    params: JSON.stringify({ pane_id: refA }),
  });
  assert.equal(conflict.body.result.isError, true);
  assert.equal(conflict.result.code, "device_ref_conflict");
  assert.equal(conflict.result.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, beforeConflict, "conflicting ref must forward zero business frames");
});

test("user reads peer core status and terminals cross-device | Given two enrolled active devices and CROSS_DEVICE_GRANT_ENABLED=true | When device A sends the read-only herdr_mcp.core.* methods to device B over herdr_call | Then every core read passes the grant with one forwarded frame and core.terminals.send stays refused", async () => {
  const h = makeHarness({ CROSS_DEVICE_GRANT_ENABLED: "true" });
  const deviceA = await enrollDevice(h.registry);
  const deviceB = await enrollDevice(h.registry);

  // `hm --on <device> status|ls|get|read` reach the peer runtime through these
  // four read-only core methods; the Edge grant must classify each as `read`.
  let id = 120;
  for (const method of [
    "herdr_mcp.core.status",
    "herdr_mcp.core.terminals.list",
    "herdr_mcp.core.terminals.get",
    "herdr_mcp.core.terminals.read",
  ]) {
    const before = h.forwarded.length;
    const res = await deviceCallJson(h.env, deviceA, id++, "herdr_call", {
      device: deviceB.device_id,
      method,
      params: "{}",
    });
    assert.equal(res.body.result.isError, undefined, `${method}: ${JSON.stringify(res.result)}`);
    assert.equal(h.forwarded.length, before + 1, method);
    assert.equal(h.forwarded[before].workstationId, deviceB.workstation_id, method);
    assert.equal(h.forwarded[before].payload.routeDeviceId, deviceB.device_id, method);
  }

  // The core write verb stays refused cross-device with zero business frames.
  const beforeWrite = h.forwarded.length;
  const write = await deviceCallJson(h.env, deviceA, id++, "herdr_call", {
    device: deviceB.device_id,
    method: "herdr_mcp.core.terminals.send",
    params: "{}",
  });
  assert.equal(write.body.result.isError, true);
  assert.equal(write.result.code, "automation_device_scope_violation");
  assert.equal(write.result.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, beforeWrite, "core write must forward zero business frames");
});

test("user cross-device reads fail closed when kill switch is missing, false, or invalid | Given two enrolled active devices | When CROSS_DEVICE_GRANT_ENABLED is missing, false, or non-true | Then cross-device reads return cross_device_grant_disabled with zero forwarded frames while same-device reads still succeed", async () => {
  const h = makeHarness();
  const deviceA = await enrollDevice(h.registry);
  const deviceB = await enrollDevice(h.registry);

  for (const switchValue of [undefined, "false", "", "1", "yes", "TRUE", "true "]) {
    const env = switchValue === undefined
      ? { ...h.env }
      : { ...h.env, CROSS_DEVICE_GRANT_ENABLED: switchValue };
    delete env.CROSS_DEVICE_GRANT_ENABLED;
    if (switchValue !== undefined) env.CROSS_DEVICE_GRANT_ENABLED = switchValue;

    const before = h.forwarded.length;
    const res = await deviceCallJson(env, deviceA, 201, "herdr_inspect", { device: deviceB.device_id });
    assert.equal(res.body.result.isError, true, `switch=${String(switchValue)}`);
    assert.equal(res.result.code, "cross_device_grant_disabled", `switch=${String(switchValue)}`);
    assert.equal(res.result.delivery_state, "not_delivered", `switch=${String(switchValue)}`);
    assert.equal(h.forwarded.length, before, `disabled switch=${String(switchValue)} must forward zero frames`);
  }

  // Same-device read remains unaffected when the kill switch is disabled.
  const same = await deviceCallJson(h.env, deviceA, 202, "herdr_inspect", {});
  assert.equal(same.body.result.isError, undefined);
  assert.equal(h.forwarded.length, 1);
  assert.equal(h.forwarded[0].workstationId, deviceA.workstation_id);
});

test("user cross-device reads are refused when target is non-routable or source is revoked | Given two enrolled devices and CROSS_DEVICE_GRANT_ENABLED=true | When target is paused, draining, suspended, revoked, or absent, or source is revoked | Then cross-device reads fail closed on the next request with zero forwarded frames", async () => {
  const h = makeHarness({ CROSS_DEVICE_GRANT_ENABLED: "true" });
  const deviceA = await enrollDevice(h.registry);
  const deviceB = await enrollDevice(h.registry);

  // Active+enabled target succeeds first.
  const initial = await deviceCallJson(h.env, deviceA, 301, "herdr_inspect", { device: deviceB.device_id });
  assert.equal(initial.body.result.isError, undefined);
  assert.equal(h.forwarded.length, 1);

  // Target paused -> refused immediately (re-read each request).
  await updateDeviceState(h.registry, deviceB.device_id, { scheduling: "paused" });
  const paused = await deviceCallJson(h.env, deviceA, 302, "herdr_inspect", { device: deviceB.device_id });
  assert.equal(paused.body.result.isError, true);
  assert.equal(paused.result.code, "device_paused");
  assert.equal(paused.result.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, 1);

  // Target draining -> refused immediately.
  await updateDeviceState(h.registry, deviceB.device_id, { scheduling: "draining" });
  const draining = await deviceCallJson(h.env, deviceA, 303, "herdr_inspect", { device: deviceB.device_id });
  assert.equal(draining.body.result.isError, true);
  assert.equal(draining.result.code, "device_paused");
  assert.equal(draining.result.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, 1);

  // Target suspended -> refused immediately.
  await updateDeviceState(h.registry, deviceB.device_id, { authorization: "suspended", scheduling: "enabled" });
  const suspended = await deviceCallJson(h.env, deviceA, 304, "herdr_inspect", { device: deviceB.device_id });
  assert.equal(suspended.body.result.isError, true);
  assert.equal(suspended.result.code, "device_suspended");
  assert.equal(suspended.result.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, 1);

  // Re-enabling target works on the very next request (proves live re-read).
  await updateDeviceState(h.registry, deviceB.device_id, { authorization: "active", scheduling: "enabled" });
  const recovered = await deviceCallJson(h.env, deviceA, 305, "herdr_inspect", { device: deviceB.device_id });
  assert.equal(recovered.body.result.isError, undefined);
  assert.equal(h.forwarded.length, 2);

  // Target revoked -> refused immediately with zero business frames.
  await h.registry.fetch(new Request(`https://registry.internal/internal/devices/${deviceB.device_id}/revoke`, { method: "POST" }));
  const targetRevoked = await deviceCallJson(h.env, deviceA, 306, "herdr_inspect", { device: deviceB.device_id });
  assert.equal(targetRevoked.body.result.isError, true);
  assert.equal(targetRevoked.result.code, "device_revoked");
  assert.equal(targetRevoked.result.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, 2);

  // Target from another registry / absent -> device_not_found with zero business frames.
  const absent = await deviceCallJson(h.env, deviceA, 307, "herdr_inspect", {
    device: "dev_01J9Z6P8G2K4M6N8Q0RSTVWXY9",
  });
  assert.equal(absent.body.result.isError, true);
  assert.equal(absent.result.code, "device_not_found");
  assert.equal(absent.result.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, 2);

  // Source revoked -> refused immediately at credential auth (401) against a fresh active peer.
  const deviceC = await enrollDevice(h.registry);
  await h.registry.fetch(new Request(`https://registry.internal/internal/devices/${deviceA.device_id}/revoke`, { method: "POST" }));
  const sourceRevoked = await deviceCallJson(h.env, deviceA, 308, "herdr_inspect", { device: deviceC.device_id });
  assert.equal(sourceRevoked.response.status, 401);
  assert.equal(h.forwarded.length, 2);
});

test("user cannot execute cross-device mutations or widen non-device principals | Given two active devices with CROSS_DEVICE_GRANT_ENABLED=true | When device A calls mutation tools or legacy secret, OAuth automation, fleet-admin, or unknown principals call /mcp | Then cross-device mutations and non-device bound principals fail closed with zero forwarded frames and operator behavior stays unchanged", async () => {
  const h = makeHarness({ CROSS_DEVICE_GRANT_ENABLED: "true" });
  const deviceA = await enrollDevice(h.registry);
  const deviceB = await enrollDevice(h.registry);

  // Every non-terminal-write mutation tool / herdr_call mutation verb stays refused cross-device.
  const mutationCalls = [
    ["herdr_exec", { device: deviceB.device_id, command: "echo nope" }],
    ["herdr_exec_start", { device: deviceB.device_id, command: "echo nope" }],
    ["herdr_exec_kill", { device: deviceB.device_id, session_id: "sess_1" }],
    ["herdr_prompt", { device: deviceB.device_id, prompt: "do not deliver" }],
    ["herdr_fs_write", { device: deviceB.device_id, path: "/tmp/x", content: "nope" }],
    ["herdr_fs_edit", { device: deviceB.device_id, path: "/tmp/x", old_string: "a", new_string: "b" }],
    ["herdr_fs_patch", { device: deviceB.device_id, patch: "--- a\n+++ b\n" }],
    ["herdr_call", { device: deviceB.device_id, method: "herdr_mcp.terminal.kill", params: "{}" }],
    ["herdr_call", { device: deviceB.device_id, method: "herdr_mcp.core.terminals.send", params: "{}" }],
    ["herdr_call", { device: deviceB.device_id, method: "pane.send_text", params: "{}" }],
    ["herdr_call", { device: deviceB.device_id, method: "agent.prompt", params: "{}" }],
    ["herdr_call", { device: deviceB.device_id, method: "herdr_mcp.agent.task.dispatch", params: "{}" }],
    ["herdr_call", { device: deviceB.device_id, method: "herdr_mcp.unknown.op", params: "{}" }],
  ];
  for (const [tool, args] of mutationCalls) {
    const res = await deviceCallJson(h.env, deviceA, 401, tool, args);
    assert.equal(res.body.result.isError, true, `${tool}:${args.method ?? ""}`);
    assert.equal(res.result.code, "automation_device_scope_violation", `${tool}:${args.method ?? ""}`);
    assert.equal(res.result.delivery_state, "not_delivered", `${tool}:${args.method ?? ""}`);
  }
  assert.equal(h.forwarded.length, 0, "cross-device mutations must forward zero business frames");

  // Legacy shared-secret fallback (DEFAULT_WORKSTATION_ID = "w1") NEVER receives cross-device grant.
  const legacyCross = await worker.fetch(new Request("https://edge.example/mcp", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      authorization: "Bearer legacy-secret",
      "x-herdr-workstation": "w1",
    },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 402,
      method: "tools/call",
      params: { name: "herdr_inspect", arguments: { device: deviceB.device_id } },
    }),
  }), h.env);
  const legacyCrossBody = await legacyCross.json();
  assert.equal(legacyCrossBody.result.isError, true);
  assert.equal(legacyCrossBody.result.structuredContent.code, "automation_device_scope_violation");
  assert.equal(legacyCrossBody.result.structuredContent.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, 0, "legacy shared secret cross-device read must forward zero frames");

  // OAuth automation client bound to deviceA NEVER receives cross-device grant even with switch on.
  const createdAutomation = await (await worker.fetch(new Request("https://edge.example/automations", {
    method: "POST",
    headers: { "content-type": "application/json", authorization: "Bearer dev-operator-secret" },
    body: JSON.stringify({ name: "ci:read-only", device: deviceA.device_id }),
  }), h.env)).json();
  const tokenResp = await worker.fetch(new Request("https://edge.example/oauth/token", {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      grant_type: "client_credentials",
      client_id: createdAutomation.client_id,
      client_secret: createdAutomation.client_secret,
      resource: "https://edge.example/mcp",
    }),
  }), h.env);
  assert.equal(tokenResp.status, 200);
  const { access_token: automationToken } = await tokenResp.json();
  const automationCross = await (await worker.fetch(new Request("https://edge.example/mcp", {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${automationToken}` },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 403,
      method: "tools/call",
      params: { name: "herdr_inspect", arguments: { device: deviceB.device_id } },
    }),
  }), h.env)).json();
  assert.equal(automationCross.result.isError, true);
  assert.equal(automationCross.result.structuredContent.code, "automation_device_scope_violation");
  assert.equal(automationCross.result.structuredContent.delivery_state, "not_delivered");
  assert.equal(h.forwarded.length, 0, "OAuth automation cross-device read must forward zero frames");

  // Unknown bearer stays unauthorized with zero forwarded frames.
  const unknownResp = await worker.fetch(new Request("https://edge.example/mcp", {
    method: "POST",
    headers: { "content-type": "application/json", authorization: "Bearer not-a-valid-secret" },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 404,
      method: "tools/call",
      params: { name: "herdr_inspect", arguments: { device: deviceB.device_id } },
    }),
  }), h.env);
  assert.equal(unknownResp.status, 401);
  assert.equal(h.forwarded.length, 0);

  // Unbound fleet-admin operator behavior stays unchanged (routes normally to selected device).
  const operatorRead = await (await worker.fetch(new Request("https://edge.example/mcp", {
    method: "POST",
    headers: { "content-type": "application/json", authorization: "Bearer dev-operator-secret" },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 405,
      method: "tools/call",
      params: { name: "herdr_inspect", arguments: { device: deviceB.device_id } },
    }),
  }), h.env)).json();
  assert.equal(operatorRead.result.isError, undefined);
  assert.equal(h.forwarded.length, 1);
  assert.equal(h.forwarded[0].workstationId, deviceB.workstation_id);
});

test("user sends cross-device terminal writes through Edge only for run, send, and keys when enabled | Given two enrolled active devices | When device A calls herdr_mcp.terminal.{run,send,keys} with switch on versus fs_write/exec or switch off | Then only the three terminal write methods forward to device B while other mutations and switch-off calls fail closed with zero forwarded frames", async () => {
  const h = makeHarness({ CROSS_DEVICE_GRANT_ENABLED: "true" });
  const deviceA = await enrollDevice(h.registry);
  const deviceB = await enrollDevice(h.registry);

  for (const method of ["herdr_mcp.terminal.run", "herdr_mcp.terminal.send", "herdr_mcp.terminal.keys"]) {
    const before = h.forwarded.length;
    const res = await deviceCallJson(h.env, deviceA, 501, "herdr_call", {
      device: deviceB.device_id,
      method,
      params: "{}",
    });
    assert.equal(res.body.result.isError, undefined, method);
    assert.equal(h.forwarded.length, before + 1, method);
    assert.equal(h.forwarded[before].workstationId, deviceB.workstation_id, method);
    assert.equal(h.forwarded[before].payload.routeDeviceId, deviceB.device_id, method);
    assert.equal(h.forwarded[before].payload.op, "herdr_call", method);
    assert.equal(h.forwarded[before].payload.args.method, method, method);
  }

  // Non-terminal mutations stay refused even with switch enabled.
  const beforeDisallowed = h.forwarded.length;
  for (const [tool, args] of [
    ["herdr_fs_write", { device: deviceB.device_id, path: "/tmp/x", content: "nope" }],
    ["herdr_exec", { device: deviceB.device_id, command: "echo nope" }],
  ]) {
    const res = await deviceCallJson(h.env, deviceA, 502, tool, args);
    assert.equal(res.body.result.isError, true, tool);
    assert.equal(res.result.code, "automation_device_scope_violation", tool);
    assert.equal(res.result.delivery_state, "not_delivered", tool);
  }
  assert.equal(h.forwarded.length, beforeDisallowed);

  // Switch off refuses all cross-device terminal writes with zero forwarded frames.
  const disabledEnv = { ...h.env, CROSS_DEVICE_GRANT_ENABLED: "false" };
  for (const method of ["herdr_mcp.terminal.run", "herdr_mcp.terminal.send", "herdr_mcp.terminal.keys"]) {
    const res = await deviceCallJson(disabledEnv, deviceA, 503, "herdr_call", {
      device: deviceB.device_id,
      method,
      params: "{}",
    });
    assert.equal(res.body.result.isError, true, method);
    assert.equal(res.result.code, "cross_device_grant_disabled", method);
    assert.equal(res.result.delivery_state, "not_delivered", method);
  }
  assert.equal(h.forwarded.length, beforeDisallowed);
});
