import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";

import worker from "../dist/index.js";
import { DeviceRegistryDO } from "../dist/device-registry-do.js";
import { WorkstationDO } from "../dist/workstation-do.js";
import { OAuthStoreDO } from "../dist/oauth-store-do.js";
import { buildDeviceAuthSigningInput, buildDirectPairPopSigningInput, sha256HexBytes } from "../dist/device-ed25519.js";
import { EDGE_STATUS_REPLY_INTERVAL_MS, LIVENESS_PROBE_INTERVAL_MS } from "../dist/limits.js";

const TEST_PEPPER = "test-pepper-link-shared-secret-high-entropy-32b!!";
const TEST_DEV_BEARER = "test-dev-operator-bearer-secret-32b";

class FakeStorage {
  constructor() {
    this.map = new Map();
    this.writeCount = 0;
    this._queue = Promise.resolve();
  }
  async get(key) { return this.map.get(key); }
  async put(key, value) { this.writeCount += 1; this.map.set(key, structuredClone(value)); }
  async delete(keyOrKeys) {
    this.writeCount += 1;
    if (Array.isArray(keyOrKeys)) {
      let deleted = 0;
      for (const key of keyOrKeys) if (this.map.delete(key)) deleted += 1;
      return deleted;
    }
    return this.map.delete(keyOrKeys);
  }
  async list({ prefix, limit } = {}) {
    const entries = [...this.map].filter(([key]) => !prefix || key.startsWith(prefix));
    return new Map(typeof limit === "number" ? entries.slice(0, limit) : entries);
  }
  transaction(fn) {
    const run = this._queue.then(() => fn(this));
    this._queue = run.then(() => undefined, () => undefined);
    return run;
  }
  async getAlarm() { return null; }
  async setAlarm() {}
  async deleteAlarm() {}
}

async function makeDirectTokenSigningKey() {
  const pair = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  const jwk = await crypto.subtle.exportKey("jwk", pair.privateKey);
  return JSON.stringify({ ...jwk, kid: "dtk-test-1" });
}

async function makeHarness(envOverrides = {}) {
  const registryStorage = new FakeStorage();
  const oauthStorage = new FakeStorage();
  const registryFetchPaths = [];
  const workstationCalls = [];
  const directTokenSigningKey = await makeDirectTokenSigningKey();
  const makeRegistryInstance = () => {
    const instance = new DeviceRegistryDO({ storage: registryStorage }, null);
    instance.env = env;
    return instance;
  };
  let registry = null;
  const env = {
    EDGE_ENV: "dev",
    EDGE_PROJECT: "herdr-edge",
    OAUTH_ISSUER: "https://edge.example",
    DEFAULT_WORKSTATION_ID: "owner-ws",
    LINK_SHARED_SECRET: TEST_PEPPER,
    DEV_MCP_BEARER_SECRET: TEST_DEV_BEARER,
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: directTokenSigningKey,
    DEVICE_REGISTRY_DO: {
      idFromName: () => "devices-v1",
      get: () => ({
        fetch: async (req) => {
          registryFetchPaths.push(new URL(req.url).pathname);
          return registry.fetch(req);
        },
      }),
    },
    OAUTH_STORE_DO: {
      idFromName: () => "oauth-v1",
      get: () => oauth,
    },
    WORKSTATION_DO: {
      idFromName: (name) => name,
      get: (name) => ({
        fetch: async (req) => {
          const url = new URL(req.url);
          workstationCalls.push({ name, path: url.pathname });
          if (url.pathname === "/internal/status") {
            return new Response(JSON.stringify({ online: true, connected: true, runtimeHealth: "ok", activeRequests: 0 }), {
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
    },
    ...envOverrides,
  };
  registry = new DeviceRegistryDO({ storage: registryStorage }, env);
  const oauth = new OAuthStoreDO({ storage: oauthStorage }, env);
  return {
    env,
    registryStorage,
    registryFetchPaths,
    workstationCalls,
    evictRegistryDo: () => { registry = makeRegistryInstance(); },
  };
}

async function generateEd25519Key() {
  const pair = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  const rawPub = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
  return {
    privateKey: pair.privateKey,
    publicKeyB64u: Buffer.from(rawPub).toString("base64url"),
  };
}

async function signUtf8(privateKey, message) {
  const bytes = typeof message === "string" ? new TextEncoder().encode(message) : message;
  const sig = new Uint8Array(await crypto.subtle.sign({ name: "Ed25519" }, privateKey, bytes));
  return Buffer.from(sig).toString("base64url");
}

async function pairDirectOnlyDevice(env, key, name = "quota-box") {
  const createRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings", {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${TEST_DEV_BEARER}` },
      body: JSON.stringify({ name, transport_policy: "direct_only" }),
    }),
    env,
  );
  assert.equal(createRes.status, 200);
  const created = await createRes.json();
  const pop = buildDirectPairPopSigningInput({
    host: "edge.example",
    pairingId: created.pairing_id,
    workerContext: "herdr-edge@dev",
    publicKeyB64u: key.publicKeyB64u,
  });
  const proof = await signUtf8(key.privateKey, pop);
  const consumeRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings/consume", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        pairing_id: created.pairing_id,
        code: created.code,
        name,
        public_key: key.publicKeyB64u,
        public_key_proof: proof,
      }),
    }),
    env,
  );
  assert.equal(consumeRes.status, 200);
  return consumeRes.json();
}

async function fetchChallenge(env, workstationId, { purpose, ttlSeconds } = {}) {
  const body = { workstation_id: workstationId };
  if (purpose !== undefined) body.purpose = purpose;
  if (ttlSeconds !== undefined) body.ttl_seconds = ttlSeconds;
  const res = await worker.fetch(
    new Request("https://edge.example/auth/challenge", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    }),
    env,
  );
  return { res, body: await res.json() };
}

async function signRequestHeaders({ privateKey, workstationId, method, path, bodyBytes, env, purpose = "authenticate", ttlSeconds }) {
  const chl = await fetchChallenge(env, workstationId, { purpose, ttlSeconds });
  assert.equal(chl.res.status, 200);
  const bodySha256 = bodyBytes && bodyBytes.byteLength > 0
    ? await sha256HexBytes(bodyBytes)
    : createHash("sha256").update("").digest("hex");
  const signingInput = buildDeviceAuthSigningInput({
    purpose,
    host: "edge.example",
    method,
    path,
    workstationId,
    challengeId: chl.body.challenge_id,
    nonce: chl.body.nonce,
    bodySha256,
  });
  const sig = await signUtf8(privateKey, signingInput);
  return {
    challenge: chl.body,
    headers: {
      "x-herdr-workstation": workstationId,
      "x-herdr-auth-scheme": "ed25519-v1",
      "x-herdr-auth-challenge": chl.body.challenge_id,
      "x-herdr-auth-signature": sig,
    },
  };
}

test("user HTTP device auth skips WorkstationDO execution-fence projection while ws_link refreshes it | Given an enrolled Ed25519 device | When HTTP routes and ws_link authenticate | Then HTTP auth makes zero execution-fence calls and ws_link sends one", async () => {
  const { env, workstationCalls } = await makeHarness();
  const key = await generateEd25519Key();
  const dev = await pairDirectOnlyDevice(env, key, "fence-gate-box");
  workstationCalls.length = 0;

  const listAuth = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "GET",
    path: "/devices",
    env,
  });
  const listRes = await worker.fetch(new Request("https://edge.example/devices", { method: "GET", headers: listAuth.headers }), env);
  assert.equal(listRes.status, 200);

  const syncAuth = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "GET",
    path: "/devices/direct-tokens/sync",
    env,
  });
  const syncRes = await worker.fetch(new Request("https://edge.example/devices/direct-tokens/sync", { method: "GET", headers: syncAuth.headers }), env);
  assert.equal(syncRes.status, 200);

  assert.equal(
    workstationCalls.filter((c) => c.path === "/internal/execution-fence").length,
    0,
    "HTTP auth must not project execution fence into WorkstationDO",
  );

  const wsAuth = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "GET",
    path: `/ws/${dev.workstation_id}`,
    env,
    purpose: "ws_link",
  });
  assert.ok(!wsAuth.challenge.challenge_id.startsWith("chl_53"), "ws_link challenge must remain DO-stored");
  const wsRes = await worker.fetch(
    new Request(`https://edge.example/ws/${dev.workstation_id}`, {
      method: "GET",
      headers: {
        upgrade: "websocket",
        "sec-websocket-protocol": "herdr-link.v1",
        ...wsAuth.headers,
      },
    }),
    env,
  );
  assert.equal(wsRes.status, 200);
  assert.equal(
    workstationCalls.filter((c) => c.path === "/internal/execution-fence").length,
    1,
    "ws_link auth must still refresh execution fence in WorkstationDO",
  );
});

test("user idempotent sync and tailnet-binding drop from 3 DO calls to 1 with zero challenge DO writes | Given stateless HMAC challenges | When /auth/challenge, direct-tokens/sync, and tailnet-binding run | Then challenge uses 0 DO calls, sync/binding each use 1 DO call, and tampered or replayed challenges fail 401", async () => {
  const { env, registryStorage, registryFetchPaths } = await makeHarness();
  const key = await generateEd25519Key();
  const dev = await pairDirectOnlyDevice(env, key, "stateless-sync-box");

  // Warm last_auth_method="ed25519" once via GET /devices so steady-state sync/binding writes 0 DO keys.
  const warmup = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "GET",
    path: "/devices",
    env,
  });
  assert.equal((await worker.fetch(new Request("https://edge.example/devices", { method: "GET", headers: warmup.headers }), env)).status, 200);

  registryFetchPaths.length = 0;
  const writesBefore = registryStorage.writeCount;

  // 1. POST /auth/challenge -> 0 DO calls, ttl capped <= 30s, chl_53...
  const syncAuth = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "GET",
    path: "/devices/direct-tokens/sync",
    env,
    ttlSeconds: 120,
  });
  assert.match(syncAuth.challenge.challenge_id, /^chl_53[0-9a-f]{30}$/);
  assert.equal(syncAuth.challenge.expires_at_ms - syncAuth.challenge.issued_at_ms, 30_000);
  assert.equal(registryFetchPaths.length, 0, "stateless /auth/challenge must make 0 DO calls");

  // 2. GET /devices/direct-tokens/sync -> 1 total DO call, 0 DO writes
  const syncRes = await worker.fetch(
    new Request("https://edge.example/devices/direct-tokens/sync", { method: "GET", headers: syncAuth.headers }),
    env,
  );
  assert.equal(syncRes.status, 200);
  assert.deepEqual(registryFetchPaths, ["/internal/devices/direct-tokens/sync-authenticated"]);
  assert.equal(registryStorage.writeCount, writesBefore, "steady-state direct-tokens/sync must perform 0 DO writes");

  // Replay of same stateless challenge on direct-tokens/sync fails 401
  const syncReplay = await worker.fetch(
    new Request("https://edge.example/devices/direct-tokens/sync", { method: "GET", headers: syncAuth.headers }),
    env,
  );
  assert.equal(syncReplay.status, 401);

  // 3. POST /devices/tailnet-binding -> 1 total DO call (1 auth+binding merged RPC)
  registryFetchPaths.length = 0;
  const bindingBody = JSON.stringify({
    tailnet_node_stable_id: "node-quota-1",
    tailnet_user_id: "user-quota-1",
    endpoint: { ip: "100.64.0.10", port: 9443 },
    runtime_generation: "rust-gen-1",
    instance: "inst-1",
    ttl_seconds: 600,
  });
  const bindAuth = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "POST",
    path: "/devices/tailnet-binding",
    bodyBytes: new TextEncoder().encode(bindingBody),
    env,
  });
  assert.equal(registryFetchPaths.length, 0);
  const bindRes = await worker.fetch(
    new Request("https://edge.example/devices/tailnet-binding", {
      method: "POST",
      headers: { "content-type": "application/json", ...bindAuth.headers },
      body: bindingBody,
    }),
    env,
  );
  assert.equal(bindRes.status, 200);
  assert.deepEqual(registryFetchPaths, ["/internal/devices/tailnet-binding-authenticated"]);

  // Tampered challenge_id byte fails 401
  const tamperedChallenge = `${bindAuth.challenge.challenge_id.slice(0, -1)}${bindAuth.challenge.challenge_id.endsWith("0") ? "1" : "0"}`;
  const tamperedRes = await worker.fetch(
    new Request("https://edge.example/devices/direct-tokens/sync", {
      method: "GET",
      headers: {
        ...syncAuth.headers,
        "x-herdr-auth-challenge": tamperedChallenge,
      },
    }),
    env,
  );
  assert.equal(tamperedRes.status, 401);
});

test("user sensitive routes enforce durable stateless-challenge tombstones across DO eviction | Given a consumed stateless challenge on rename-self | When DeviceRegistryDO is evicted and recreated | Then replaying that challenge still fails 401 and stateless challenges cannot authenticate ws_link", async () => {
  const { env, evictRegistryDo } = await makeHarness();
  const key = await generateEd25519Key();
  const dev = await pairDirectOnlyDevice(env, key, "durable-tombstone-box");

  const renameBody = JSON.stringify({ workstation_id: dev.workstation_id, name: "renamed-durable" });
  const renameAuth = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "POST",
    path: "/devices/rename-self",
    bodyBytes: new TextEncoder().encode(renameBody),
    env,
  });
  assert.match(renameAuth.challenge.challenge_id, /^chl_53[0-9a-f]{30}$/);

  const res1 = await worker.fetch(
    new Request("https://edge.example/devices/rename-self", {
      method: "POST",
      headers: { "content-type": "application/json", ...renameAuth.headers },
      body: renameBody,
    }),
    env,
  );
  assert.equal(res1.status, 200);

  // Simulate DO eviction (in-memory Set/Map cleared, durable storage preserved)
  evictRegistryDo();

  const replayAfterEviction = await worker.fetch(
    new Request("https://edge.example/devices/rename-self", {
      method: "POST",
      headers: { "content-type": "application/json", ...renameAuth.headers },
      body: renameBody,
    }),
    env,
  );
  assert.equal(replayAfterEviction.status, 401);

  // Fresh stateless challenge ("authenticate") cannot be used for ws_link
  const authChl = await signRequestHeaders({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "GET",
    path: `/ws/${dev.workstation_id}`,
    env,
    purpose: "authenticate",
  });
  const wsMisuse = await worker.fetch(
    new Request(`https://edge.example/ws/${dev.workstation_id}`, {
      method: "GET",
      headers: {
        upgrade: "websocket",
        "sec-websocket-protocol": "herdr-link.v1",
        ...authChl.headers,
      },
    }),
    env,
  );
  assert.equal(wsMisuse.status, 401);
});

test("user WorkstationDO configures 300s liveness probes and registers ping-pong auto-response | Given WorkstationDO limits and constructor | When WorkstationDO initializes | Then LIVENESS_PROBE_INTERVAL_MS is 300000, EDGE_STATUS_REPLY_INTERVAL_MS stays 25000, and auto-response is registered", () => {
  assert.equal(LIVENESS_PROBE_INTERVAL_MS, 300_000);
  assert.equal(EDGE_STATUS_REPLY_INTERVAL_MS, 25_000);

  const recorded = [];
  const origPair = globalThis.WebSocketRequestResponsePair;
  globalThis.WebSocketRequestResponsePair = class {
    constructor(request, response) {
      this.request = request;
      this.response = response;
    }
  };
  try {
    const fakeState = {
      id: { toString: () => "ws-auto-resp" },
      storage: new FakeStorage(),
      setWebSocketAutoResponse: (pair) => recorded.push(pair),
    };
    new WorkstationDO(fakeState, {});
    assert.equal(recorded.length, 1);
    assert.equal(recorded[0].request, "ping");
    assert.equal(recorded[0].response, "pong");
  } finally {
    if (origPair === undefined) delete globalThis.WebSocketRequestResponsePair;
    else globalThis.WebSocketRequestResponsePair = origPair;
  }
});
