import { test } from "node:test";
import assert from "node:assert/strict";

import {
  ensureLegacyDeviceRegistration,
  listPublicDevices,
  resolveDeviceRoute,
  resolveDeviceRouteWithContext,
} from "../dist/device-directory.js";

const DEV_A = "dev_01J9Z6P8G2K4M6N8Q0RSTVWXYZ";
const DEV_B = "dev_01J9Z6P8G2K4M6N8Q0RSTVWXYY";

function response(body, status = 200) {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

function registryWith(devices) {
  return { fetch: async () => response({ ok: true, devices }) };
}

test("device directory joins durable identity with read-only WorkstationDO state", async () => {
  const registry = {
    fetch: async () => response({ ok: true, devices: [
      { device_id: DEV_A, workstation_id: "prod-real-runtime", name: "macbook", authorization: "active", scheduling: "enabled", enrolled_at_ms: 100 },
      { device_id: DEV_B, workstation_id: DEV_B, name: "build-linux", authorization: "active", scheduling: "paused", enrolled_at_ms: 200 },
    ] }),
  };
  const statuses = new Map([
    ["prod-real-runtime", { online: true, connected: true, runtimeHealth: "healthy", runtimeVersion: "0.4.2", runtimeGeneration: "rust-a", lastSeenAtMs: 900, lastSeenAgoMs: 12, lastRecoveredAtMs: 5_000, lastReconnectDurationMs: 220, reconnectCount: 2, lastReconnectCrossedRecycleThreshold: false, activeRequests: 2 }],
    [DEV_B, { online: false, connected: true, runtimeHealth: "healthy", runtimeVersion: "0.4.2", activeRequests: 0 }],
  ]);
  const devices = await listPublicDevices(registry, (id) => ({ fetch: async () => response(statuses.get(id)) }));
  assert.equal(devices.length, 2);
  assert.equal(devices[0].device_id, DEV_A);
  assert.equal(devices[0].connection, "online");
  assert.equal(devices[0].health, "healthy");
  assert.equal(devices[0].runtime_generation, "rust-a");
  assert.equal(devices[0].enrolled_at_ms, 100);
  assert.equal(devices[0].last_seen_at_ms, 900);
  assert.equal(devices[0].last_recovered_at_ms, 5_000);
  assert.equal(devices[0].last_reconnect_duration_ms, 220);
  assert.equal(devices[0].reconnect_count, 2);
  assert.equal(devices[0].last_reconnect_crossed_recycle_threshold, false);
  assert.equal(devices[1].connection, "stale");
  assert.equal(devices[1].health, "unknown");
  assert.equal(devices[1].last_recovered_at_ms, null);
  assert.equal(devices[1].reconnect_count, 0);
  assert.equal(Object.hasOwn(devices[0], "workstation_id"), false);
  assert.equal(Object.hasOwn(devices[0], "credential_id"), false);
});

test("device directory hides revoked tombstones without querying their realtime status", async () => {
  const registry = {
    fetch: async () => response({ ok: true, devices: [
      { device_id: DEV_A, workstation_id: DEV_A, name: "active", authorization: "active", scheduling: "enabled" },
      { device_id: DEV_B, workstation_id: DEV_B, name: "revoked-uat", authorization: "revoked", scheduling: "enabled", revoked_at_ms: 123 },
    ] }),
  };
  const statusReads = [];
  const devices = await listPublicDevices(registry, (id) => ({
    fetch: async () => {
      statusReads.push(id);
      return response({ online: true, connected: true, runtimeHealth: "ok" });
    },
  }));
  assert.deepEqual(devices.map((device) => device.device_id), [DEV_A]);
  assert.deepEqual(statusReads, [DEV_A]);
});

test("device directory degrades one failed realtime status to offline", async () => {
  const registry = {
    fetch: async () => response({ ok: true, devices: [
      { device_id: DEV_A, workstation_id: DEV_A, name: "macbook", authorization: "active", scheduling: "enabled" },
    ] }),
  };
  const devices = await listPublicDevices(registry, () => ({ fetch: async () => response({ ok: false }, 503) }));
  assert.equal(devices[0].device_id, DEV_A);
  assert.equal(devices[0].connection, "offline");
  assert.equal(devices[0].health, "unknown");
});

test("legacy registration helper uses the registry mutation endpoint without exposing credentials", async () => {
  let captured = null;
  const registry = {
    fetch: async (request) => {
      captured = { url: request.url, body: await request.json() };
      return response({ ok: true, created: true, device: { device_id: DEV_A } });
    },
  };
  const result = await ensureLegacyDeviceRegistration(registry, "prod-real-runtime");
  assert.deepEqual(result, { device_id: DEV_A, created: true });
  assert.equal(new URL(captured.url).pathname, "/internal/devices/legacy/ensure");
  assert.deepEqual(captured.body, { workstation_id: "prod-real-runtime", name: "prod-real-runtime" });
  assert.equal(Object.keys(captured.body).some((key) => /secret|token|credential/i.test(key)), false);
});

test("device routing prefers explicit immutable identity and resolves unique aliases", async () => {
  const devices = [
    { device_id: DEV_A, workstation_id: "prod-real-runtime", name: "qingxian-macbookair", aliases: ["macbook"], authorization: "active", scheduling: "enabled" },
    { device_id: DEV_B, workstation_id: DEV_B, name: "build-linux", authorization: "active", scheduling: "enabled" },
  ];
  assert.deepEqual(await resolveDeviceRoute(registryWith(devices), DEV_B.toLowerCase(), "legacy"), {
    ok: true,
    device_id: DEV_B,
    device_name: "build-linux",
    workstation_id: DEV_B,
    routing_reason: "explicit_device",
  });
  assert.deepEqual(await resolveDeviceRoute(registryWith(devices), "macbook", "legacy"), {
    ok: true,
    device_id: DEV_A,
    device_name: "qingxian-macbookair",
    workstation_id: "prod-real-runtime",
    routing_reason: "explicit_device",
  });
  assert.deepEqual(await resolveDeviceRoute(registryWith(devices), "qingxian-macbookair", "legacy"), {
    ok: true,
    device_id: DEV_A,
    device_name: "qingxian-macbookair",
    workstation_id: "prod-real-runtime",
    routing_reason: "explicit_device",
  });
});

test("device routing fails closed for ambiguity and paused/suspended devices", async () => {
  const duplicateNames = [
    { device_id: DEV_A, workstation_id: DEV_A, name: "build", authorization: "active", scheduling: "enabled" },
    { device_id: DEV_B, workstation_id: DEV_B, name: "build", authorization: "active", scheduling: "enabled" },
  ];
  assert.deepEqual(await resolveDeviceRoute(registryWith(duplicateNames), undefined, "legacy"), {
    ok: false,
    code: "device_ambiguous",
    candidate_devices: [
      { device_id: DEV_A, name: "build" },
      { device_id: DEV_B, name: "build" },
    ],
  });
  assert.deepEqual(await resolveDeviceRoute(registryWith(duplicateNames), "build", "legacy"), {
    ok: false,
    code: "device_ambiguous",
    candidate_devices: [
      { device_id: DEV_A, name: "build" },
      { device_id: DEV_B, name: "build" },
    ],
  });

  const paused = [{ ...duplicateNames[0], scheduling: "paused" }];
  assert.deepEqual(await resolveDeviceRoute(registryWith(paused), DEV_A, "legacy"), {
    ok: false,
    code: "device_paused",
    selected_device: { device_id: DEV_A, name: "build" },
  });
  const suspended = [{ ...duplicateNames[0], authorization: "suspended" }];
  assert.deepEqual(await resolveDeviceRoute(registryWith(suspended), DEV_A, "legacy"), {
    ok: false,
    code: "device_suspended",
    selected_device: { device_id: DEV_A, name: "build" },
  });
});

test("implicit routing preserves the legacy default workstation after additional devices enroll", async () => {
  const devices = [
    { device_id: DEV_A, workstation_id: "prod-real-runtime", name: "primary", authorization: "active", scheduling: "enabled" },
    { device_id: DEV_B, workstation_id: DEV_B, name: "secondary", authorization: "active", scheduling: "enabled" },
  ];
  assert.deepEqual(await resolveDeviceRoute(registryWith(devices), undefined, "prod-real-runtime"), {
    ok: true,
    device_id: DEV_A,
    device_name: "primary",
    workstation_id: "prod-real-runtime",
    routing_reason: "legacy_default_device",
  });

  const pausedDefault = [{ ...devices[0], scheduling: "paused" }, devices[1]];
  assert.deepEqual(await resolveDeviceRoute(registryWith(pausedDefault), undefined, "prod-real-runtime"), {
    ok: false,
    code: "device_paused",
    selected_device: { device_id: DEV_A, name: "primary" },
  });

  const noLegacyMatch = [
    { ...devices[0], workstation_id: "ws-a" },
    { ...devices[1], workstation_id: "ws-b" },
  ];
  assert.deepEqual(await resolveDeviceRoute(registryWith(noLegacyMatch), undefined, "legacy"), {
    ok: false,
    code: "device_ambiguous",
    candidate_devices: [
      { device_id: DEV_A, name: "primary" },
      { device_id: DEV_B, name: "secondary" },
    ],
  });
});

test("device routing selects one routable device and preserves legacy fallback only for an empty registry", async () => {
  const single = [{ device_id: DEV_A, workstation_id: "prod-real-runtime", name: "macbook", authorization: "active", scheduling: "enabled" }];
  assert.deepEqual(await resolveDeviceRoute(registryWith(single), undefined, "legacy"), {
    ok: true,
    device_id: DEV_A,
    device_name: "macbook",
    workstation_id: "prod-real-runtime",
    routing_reason: "single_available_device",
  });
  assert.deepEqual(await resolveDeviceRoute(registryWith([]), undefined, "prod-real-runtime"), {
    ok: true,
    device_id: null,
    workstation_id: "prod-real-runtime",
    routing_reason: "legacy_default_device",
  });
});

test("user sees degraded health in device list and routing avoids degraded devices | Given two online devices where one has runtimeHealth degraded | When listing devices and resolving an implicit multi-device route | Then device list reports degraded, implicit routing selects the healthy device, and explicit selection still targets the degraded device", async () => {
  const devices = [
    { device_id: DEV_A, workstation_id: "ws-a", name: "macbook", authorization: "active", scheduling: "enabled", enrolled_at_ms: 100 },
    { device_id: DEV_B, workstation_id: "ws-b", name: "build-linux", authorization: "active", scheduling: "enabled", enrolled_at_ms: 200 },
  ];
  const statuses = new Map([
    ["ws-a", { online: true, connected: true, runtimeHealth: "degraded", activeRequests: 0 }],
    ["ws-b", { online: true, connected: true, runtimeHealth: "ok", activeRequests: 0 }],
  ]);
  const getStub = (id) => ({ fetch: async () => response(statuses.get(id)) });

  const listed = await listPublicDevices(registryWith(devices), getStub);
  assert.equal(listed.find((d) => d.device_id === DEV_A)?.health, "degraded");
  assert.equal(listed.find((d) => d.device_id === DEV_B)?.health, "ok");

  // Implicit multi-device routing avoids the degraded device and selects the single healthy one.
  assert.deepEqual(
    await resolveDeviceRouteWithContext(registryWith(devices), {
      legacyWorkstationId: "legacy",
      getWorkstationStub: getStub,
    }),
    {
      ok: true,
      device_id: DEV_B,
      device_name: "build-linux",
      workstation_id: "ws-b",
      routing_reason: "single_available_device",
    },
  );

  // Explicit selector still routes to the named device.
  assert.deepEqual(
    await resolveDeviceRouteWithContext(registryWith(devices), {
      selector: DEV_A,
      legacyWorkstationId: "legacy",
      getWorkstationStub: getStub,
    }),
    {
      ok: true,
      device_id: DEV_A,
      device_name: "macbook",
      workstation_id: "ws-a",
      routing_reason: "explicit_device",
    },
  );

  // With 3 routable devices (1 degraded, 2 healthy), device_ambiguous excludes the degraded device.
  const DEV_C = "dev_01J9Z6P8G2K4M6N8Q0RSTVWXZZ";
  const threeDevices = [
    ...devices,
    { device_id: DEV_C, workstation_id: "ws-c", name: "studio", authorization: "active", scheduling: "enabled", enrolled_at_ms: 300 },
  ];
  statuses.set("ws-c", { online: true, connected: true, runtimeHealth: "ok", activeRequests: 0 });
  assert.deepEqual(
    await resolveDeviceRouteWithContext(registryWith(threeDevices), {
      legacyWorkstationId: "legacy",
      getWorkstationStub: getStub,
    }),
    {
      ok: false,
      code: "device_ambiguous",
      candidate_devices: [
        { device_id: DEV_B, name: "build-linux" },
        { device_id: DEV_C, name: "studio" },
      ],
    },
  );
});
