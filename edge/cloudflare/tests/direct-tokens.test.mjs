import { test } from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";

import worker from "../dist/index.js";
import { RUNTIME_EXECUTION_CONTRACT } from "../dist/contracts/runtime.js";
import { DeviceRegistryDO } from "../dist/device-registry-do.js";
import { OAuthStoreDO } from "../dist/oauth-store-do.js";
import {
  DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
  MAX_REVOKED_TOKEN_DIGESTS,
  isTailnetIpv4,
  loadDirectTokenKeyring,
  signDirectToken,
  verifyDirectRevocationSnapshot,
  verifyDirectToken,
} from "../dist/direct-token-crypto.js";

const TEST_PEPPER = "test-pepper-link-shared-secret-high-entropy-32b";
const TEST_DEV_BEARER = "test-dev-operator-bearer-secret-32b";
const EXPECTED_RUNTIME_CONTRACT_EPOCH = 6;
const EXPECTED_RUNTIME_CONTRACT_HASH = "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e";

class FakeStorage {
  constructor() {
    this.map = new Map();
    this.writeCount = 0;
    this._queue = Promise.resolve();
  }
  async get(key) {
    return this.map.get(key);
  }
  async put(key, value) {
    this.writeCount += 1;
    this.map.set(key, structuredClone(value));
  }
  async delete(keyOrKeys) {
    this.writeCount += 1;
    if (Array.isArray(keyOrKeys)) {
      let deleted = 0;
      for (const key of keyOrKeys) if (this.map.delete(key)) deleted += 1;
      return deleted;
    }
    return this.map.delete(keyOrKeys);
  }
  async list({ prefix } = {}) {
    return new Map([...this.map].filter(([key]) => !prefix || key.startsWith(prefix)));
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

function sha256Hex(value) {
  return createHash("sha256").update(value).digest("hex");
}

function derToPem(der, label) {
  const chunks = Buffer.from(der).toString("base64").match(/.{1,64}/g) ?? [];
  return `-----BEGIN ${label}-----\n${chunks.join("\n")}\n-----END ${label}-----\n`;
}

async function generateEd25519KeyMaterial(kid) {
  const pair = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  const pkcs8 = new Uint8Array(await crypto.subtle.exportKey("pkcs8", pair.privateKey));
  const spki = new Uint8Array(await crypto.subtle.exportKey("spki", pair.publicKey));
  const rawPub = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
  const jwk = await crypto.subtle.exportKey("jwk", pair.privateKey);
  return {
    kid,
    privateKey: pair.privateKey,
    pkcs8Pem: derToPem(pkcs8, "PRIVATE KEY"),
    spkiPem: derToPem(spki, "PUBLIC KEY"),
    rawPublicKeyB64u: Buffer.from(rawPub).toString("base64url"),
    jwkWithKid: JSON.stringify({ ...jwk, kid }),
    pemJsonWithKid: JSON.stringify({ kid, private_key_pem: derToPem(pkcs8, "PRIVATE KEY") }),
  };
}

async function createLegacyOAuthJwt(clientId, issuer = "https://edge.example") {
  const keys = await crypto.subtle.generateKey(
    { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
    true,
    ["sign", "verify"],
  );
  const spki = new Uint8Array(await crypto.subtle.exportKey("spki", keys.publicKey));
  const pem = derToPem(spki, "PUBLIC KEY");
  const now = Math.floor(Date.now() / 1000);
  const header = Buffer.from(JSON.stringify({ alg: "RS256", typ: "at+jwt" })).toString("base64url");
  const payload = Buffer.from(JSON.stringify({
    iss: issuer,
    aud: `${issuer}/mcp`,
    sub: clientId,
    client_id: clientId,
    scope: "mcp",
    iat: now,
    exp: now + 3600,
  })).toString("base64url");
  const signing = `${header}.${payload}`;
  const signature = await crypto.subtle.sign("RSASSA-PKCS1-v1_5", keys.privateKey, new TextEncoder().encode(signing));
  return { pem, token: `${signing}.${Buffer.from(signature).toString("base64url")}` };
}

function makeHarness(envOverrides = {}) {
  const registryStorage = new FakeStorage();
  const oauthStorage = new FakeStorage();
  const workstationCalls = [];

  const env = {
    EDGE_ENV: "dev",
    EDGE_PROJECT: "herdr-edge",
    OAUTH_ISSUER: "https://edge.example",
    DEFAULT_WORKSTATION_ID: "legacy-default-ws",
    LINK_SHARED_SECRET: TEST_PEPPER,
    DEV_MCP_BEARER_SECRET: TEST_DEV_BEARER,
    WORKSTATION_DO: {
      idFromName: (name) => name,
      get: (name) => ({
        fetch: async (request) => {
          workstationCalls.push({ name, url: request.url, method: request.method });
          return new Response(JSON.stringify({ ok: true, online: true, connected: true }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        },
      }),
    },
    OAUTH_STORE_DO: null,
    DEVICE_REGISTRY_DO: null,
    ...envOverrides,
  };

  const registry = new DeviceRegistryDO({ storage: registryStorage }, env);
  const oauthStore = new OAuthStoreDO({ storage: oauthStorage }, env);
  env.DEVICE_REGISTRY_DO = { idFromName: () => "devices-v1", get: () => registry };
  env.OAUTH_STORE_DO = { idFromName: () => "oauth-v1", get: () => oauthStore };

  return { env, registry, registryStorage, workstationCalls };
}

function reqJson(method, path, body, headers = {}) {
  return new Request(`https://edge.example${path}`, {
    method,
    headers: {
      ...(body !== undefined ? { "content-type": "application/json" } : {}),
      ...headers,
    },
    ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
  });
}

function deviceHeaders(workstationId, secret) {
  return {
    authorization: `Bearer ${secret}`,
    "x-herdr-workstation": workstationId,
  };
}

async function enrollDevice(env, name) {
  const createResp = await worker.fetch(
    reqJson("POST", "/devices/pairings", { name }, { authorization: `Bearer ${TEST_DEV_BEARER}` }),
    env,
  );
  assert.equal(createResp.status, 200);
  const pairing = await createResp.json();
  const consumeResp = await worker.fetch(
    reqJson("POST", "/devices/pairings/consume", { pairing_id: pairing.pairing_id, code: pairing.code }),
    env,
  );
  assert.equal(consumeResp.status, 200);
  const consumed = await consumeResp.json();
  assert.equal(consumed.ok, true);
  return {
    deviceId: consumed.device_id,
    workstationId: consumed.workstation_id,
    secret: consumed.device_secret,
  };
}

test("user completes tailnet bind, direct-token issue, snapshot sync, token revoke, and unbind | Given two active enrolled devices with Ed25519 direct-token signing configured | When target binds its tailnet IP, caller issues a token, target syncs, token is revoked, and target unbinds | Then Ed25519 signatures verify, storage never keeps raw tokens, revocation appears in the 5-minute snapshot, and unbind blocks re-issue", async () => {
  const key = await generateEd25519KeyMaterial("dtk-2026-12");
  const { env, registryStorage } = makeHarness({
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: key.jwkWithKid,
  });

  const deviceA = await enrollDevice(env, "workstation-a");
  const deviceB = await enrollDevice(env, "workstation-b");

  // 1. Target B publishes its validated tailnet listener endpoint.
  const bindResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/tailnet-binding",
      {
        tailnet_node_stable_id: "nNODEB001",
        tailnet_user_id: "9001",
        endpoint: { ip: "100.64.10.2", port: 8773 },
        runtime_generation: "gen-b-001",
        instance: "inst-b-001",
      },
      deviceHeaders(deviceB.workstationId, deviceB.secret),
    ),
    env,
  );
  assert.equal(bindResp.status, 200);
  const bindBody = await bindResp.json();
  assert.equal(bindBody.ok, true);
  assert.equal(bindBody.unbound, false);
  assert.equal(bindBody.binding.endpoint_ip, "100.64.10.2");
  assert.equal(bindBody.binding.endpoint_port, 8773);

  // 2. Caller A requests a direct token for target B (first-binding A's tailnet identity).
  const issueResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: deviceB.deviceId,
        caller_tailnet_node_id: "nNODEA001",
        caller_tailnet_user_id: "9001",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(issueResp.status, 200);
  const issueBody = await issueResp.json();
  assert.equal(issueBody.ok, true);
  assert.match(issueBody.token, /^dt1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/);
  assert.match(issueBody.token_id, /^dtok_[0-9a-f]{32}$/);
  assert.equal(issueBody.kid, "dtk-2026-12");
  assert.deepEqual(issueBody.target_tailnet_endpoint, { ip: "100.64.10.2", port: 8773 });
  assert.equal(issueBody.target_runtime_generation, "gen-b-001");
  assert.equal(issueBody.target_instance, "inst-b-001");

  // Snapshot resistance: DO storage holds only dtok:<sha256(jti)>, never raw jti, token, or private key.
  const digest = sha256Hex(issueBody.token_id);
  const storedToken = registryStorage.map.get(`dtok:${digest}`);
  assert.ok(storedToken, "expected dtok:<sha256(jti)> in DO storage");
  assert.equal(storedToken.jti_sha256, digest);
  assert.equal(storedToken.revoked_at_ms, null);
  const serializedStorage = JSON.stringify([...registryStorage.map.entries()]);
  assert.equal(serializedStorage.includes(issueBody.token_id), false, "raw jti must never be persisted");
  assert.equal(serializedStorage.includes(issueBody.token), false, "raw dt1 token must never be persisted");
  assert.equal(serializedStorage.includes("PRIVATE KEY"), false, "private key must never enter DO storage");

  // 3. Target B syncs its 5-minute revocation snapshot (must be read-only: zero DO storage writes).
  const writesBeforeSync = registryStorage.writeCount;
  const syncResp = await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, deviceB.secret)),
    env,
  );
  assert.equal(syncResp.status, 200);
  assert.equal(registryStorage.writeCount, writesBeforeSync, "sync must perform zero DO storage writes");
  const syncBody = await syncResp.json();
  assert.equal(syncBody.ok, true);
  assert.match(syncBody.snapshot_envelope, /^ds1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/);
  assert.equal(syncBody.public_keys["dtk-2026-12"], key.rawPublicKeyB64u);

  const verifiedSnap = await verifyDirectRevocationSnapshot(syncBody.snapshot_envelope, syncBody.public_keys);
  assert.equal(verifiedSnap.ok, true);
  assert.equal(verifiedSnap.snapshot.target_device_id, deviceB.deviceId);
  assert.equal(verifiedSnap.snapshot.target_device_active, true);
  assert.equal(verifiedSnap.snapshot.revocation_seq, 0);
  assert.equal(
    verifiedSnap.snapshot.valid_until_ms,
    verifiedSnap.snapshot.issued_at_ms + DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
  );
  assert.equal(verifiedSnap.snapshot.deny_all, false);
  assert.deepEqual(verifiedSnap.snapshot.revoked_token_digests, []);

  // Verify the issued direct token using the public_keys published by sync, plus domain separation.
  const verifiedTok = await verifyDirectToken(issueBody.token, syncBody.public_keys, { nowMs: issueBody.iat_ms + 1000 });
  assert.equal(verifiedTok.ok, true);
  assert.equal(verifiedTok.claims.caller_device_id, deviceA.deviceId);
  assert.equal(verifiedTok.claims.target_device_id, deviceB.deviceId);
  assert.equal(verifiedTok.claims.caller_tailnet_node_id, "nNODEA001");
  assert.equal(verifiedTok.claims.caller_tailnet_user_id, "9001");
  assert.equal(verifiedTok.claims.iss, "https://edge.example");
  assert.equal((await verifyDirectToken(syncBody.snapshot_envelope, syncBody.public_keys)).ok, false);
  assert.equal((await verifyDirectRevocationSnapshot(issueBody.token, syncBody.public_keys)).ok, false);

  // 4. Caller A revokes the token by token_id (and repeated revoke is idempotent).
  const revokeResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/revoke",
      { token_id: issueBody.token_id },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(revokeResp.status, 200);
  const revokeBody = await revokeResp.json();
  assert.equal(revokeBody.ok, true);
  assert.equal(revokeBody.revoked_count, 1);
  assert.equal(revokeBody.revocation_seq, 1);

  const revokeAgainResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/revoke",
      { token_id: issueBody.token_id },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(revokeAgainResp.status, 200);
  const revokeAgainBody = await revokeAgainResp.json();
  assert.equal(revokeAgainBody.already_revoked, true);
  assert.equal(revokeAgainBody.revocation_seq, 1);

  // Target B's next sync sees the bumped revocation_seq and revoked token digest.
  const syncAfterRevoke = await (await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, deviceB.secret)),
    env,
  )).json();
  assert.equal(syncAfterRevoke.snapshot.revocation_seq, 1);
  assert.deepEqual(syncAfterRevoke.snapshot.revoked_token_digests, [digest]);

  // Issue a second token and revoke all tokens for caller A via Worker operator bearer.
  const issueSecond = await (await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: deviceB.deviceId,
        caller_tailnet_node_id: "nNODEA001",
        caller_tailnet_user_id: "9001",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  )).json();
  assert.equal(issueSecond.ok, true);
  assert.equal(issueSecond.min_revocation_seq, 1);

  const operatorRevoke = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/revoke",
      { device_id: deviceA.deviceId },
      { authorization: `Bearer ${TEST_DEV_BEARER}` },
    ),
    env,
  );
  assert.equal(operatorRevoke.status, 200);
  const operatorRevokeBody = await operatorRevoke.json();
  assert.equal(operatorRevokeBody.revoked_count, 1);
  assert.equal(operatorRevokeBody.revocation_seq, 2);

  const syncAfterOpRevoke = await (await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, deviceB.secret)),
    env,
  )).json();
  assert.equal(syncAfterOpRevoke.snapshot.revocation_seq, 2);
  assert.equal(syncAfterOpRevoke.snapshot.revoked_token_digests.includes(sha256Hex(issueSecond.token_id)), true);

  // 5. Target B unbinds via endpoint: null; caller A can no longer issue a token for B.
  const unbindResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/tailnet-binding",
      { endpoint: null },
      deviceHeaders(deviceB.workstationId, deviceB.secret),
    ),
    env,
  );
  assert.equal(unbindResp.status, 200);
  assert.equal((await unbindResp.json()).unbound, true);
  assert.equal(registryStorage.map.has(`tailnet:${deviceB.deviceId}`), false);

  const issueAfterUnbind = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: deviceB.deviceId,
        caller_tailnet_node_id: "nNODEA001",
        caller_tailnet_user_id: "9001",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(issueAfterUnbind.status, 409);
  assert.equal((await issueAfterUnbind.json()).code, "target_tailnet_unavailable");
});

test("user sees revokeDevice atomically revoke direct tokens, clear tailnet binding, bump revocation_seq, and mark snapshot inactive | Given an active target device with a bound endpoint and an issued direct token | When fleet admin revokes the target device via /devices/revoke | Then tailnet binding is deleted, direct tokens are revoked, revocation_seq increments, and sync returns signed target_device_active=false", async () => {
  const key = await generateEd25519KeyMaterial("dtk-revoke-test");
  const { env, registryStorage } = makeHarness({
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: key.pemJsonWithKid,
  });

  const deviceA = await enrollDevice(env, "caller-a");
  const deviceB = await enrollDevice(env, "target-b");

  assert.equal(
    (await worker.fetch(
      reqJson(
        "POST",
        "/devices/tailnet-binding",
        {
          tailnet_node_stable_id: "nNODEB002",
          tailnet_user_id: "9002",
          endpoint: { ip: "100.100.1.5", port: 8773 },
          runtime_generation: "gen-b-2",
          instance: "inst-b-2",
        },
        deviceHeaders(deviceB.workstationId, deviceB.secret),
      ),
      env,
    )).status,
    200,
  );

  const issued = await (await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: deviceB.deviceId,
        caller_tailnet_node_id: "nNODEA002",
        caller_tailnet_user_id: "9002",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  )).json();
  assert.equal(issued.ok, true);
  assert.equal(issued.min_revocation_seq, 0);

  // Revoke target device B through fleet-admin /devices/revoke.
  const revokeDeviceResp = await worker.fetch(
    reqJson("POST", "/devices/revoke", { device_id: deviceB.deviceId }, { authorization: `Bearer ${TEST_DEV_BEARER}` }),
    env,
  );
  assert.equal(revokeDeviceResp.status, 200);
  assert.equal(registryStorage.map.has(`tailnet:${deviceB.deviceId}`), false, "tailnet binding must be cleared atomically");

  // Device B's Link can still fetch its own signed denial snapshot with its stored credential.
  const syncResp = await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, deviceB.secret)),
    env,
  );
  assert.equal(syncResp.status, 200);
  const syncBody = await syncResp.json();
  const verified = await verifyDirectRevocationSnapshot(syncBody.snapshot_envelope, syncBody.public_keys);
  assert.equal(verified.ok, true);
  assert.equal(verified.snapshot.target_device_active, false);
  assert.equal(verified.snapshot.revocation_seq, 1);
  assert.deepEqual(verified.snapshot.revoked_token_digests, [sha256Hex(issued.token_id)]);
  assert.equal(verified.snapshot.revoked_caller_device_ids.includes(deviceB.deviceId), true);

  // Wrong secret for revoked Device B still fails closed on sync.
  const badSync = await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, "wrong-secret")),
    env,
  );
  assert.equal(badSync.status, 401);
});

test("user gets 503 direct_tokens_unconfigured without impacting existing traffic when signing secret is missing | Given an Edge Worker without DIRECT_TOKEN_SIGNING_PRIVATE_KEY | When an enrolled device calls issue, sync, revoke, and existing health/devices routes | Then all /devices/direct-tokens/* routes fail closed with 503 direct_tokens_unconfigured while existing routes keep working", async () => {
  const { env, registryStorage } = makeHarness();
  const deviceA = await enrollDevice(env, "node-a");
  const deviceB = await enrollDevice(env, "node-b");

  const writesBefore = registryStorage.writeCount;
  const issueResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: deviceB.deviceId,
        caller_tailnet_node_id: "nNODEA",
        caller_tailnet_user_id: "1001",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(issueResp.status, 503);
  assert.equal((await issueResp.json()).code, "direct_tokens_unconfigured");

  const syncResp = await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, deviceB.secret)),
    env,
  );
  assert.equal(syncResp.status, 503);
  assert.equal((await syncResp.json()).code, "direct_tokens_unconfigured");

  const revokeResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/revoke",
      { device_id: deviceA.deviceId },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(revokeResp.status, 503);
  assert.equal((await revokeResp.json()).code, "direct_tokens_unconfigured");
  assert.equal(registryStorage.writeCount, writesBefore, "unconfigured direct-token routes must write nothing");

  // Existing Edge traffic is unaffected.
  const healthResp = await worker.fetch(reqJson("GET", "/health"), env);
  assert.equal(healthResp.status, 200);
  const devicesResp = await worker.fetch(
    reqJson("GET", "/devices", undefined, { authorization: `Bearer ${TEST_DEV_BEARER}` }),
    env,
  );
  assert.equal(devicesResp.status, 200);
});

test("user cannot bind non-tailnet endpoints or act with revoked or suspended devices | Given enrolled devices where one is suspended and one is revoked | When invalid endpoints outside 100.64.0.0/10 or inactive devices attempt bind or issue | Then every request is rejected fail-closed with zero invalid bindings stored", async () => {
  const key = await generateEd25519KeyMaterial("dtk-validation");
  const { env, registry, registryStorage } = makeHarness({
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: key.pkcs8Pem,
  });

  const deviceA = await enrollDevice(env, "active-a");
  const deviceSuspended = await enrollDevice(env, "suspended-b");
  const deviceRevoked = await enrollDevice(env, "revoked-c");

  // Non-100.64.0.0/10 endpoints (wildcard, loopback, RFC1918, public, boundary outside /10, IPv6, invalid port).
  const badEndpoints = [
    { ip: "0.0.0.0", port: 8773 },
    { ip: "127.0.0.1", port: 8773 },
    { ip: "192.168.1.10", port: 8773 },
    { ip: "10.0.0.1", port: 8773 },
    { ip: "8.8.8.8", port: 8773 },
    { ip: "100.63.255.255", port: 8773 },
    { ip: "100.128.0.1", port: 8773 },
    { ip: "fd7a:115c:a1e0::1", port: 8773 },
    { ip: "100.64.01.2", port: 8773 },
    { ip: "100.64.1.2", port: 0 },
    { ip: "100.64.1.2", port: 70000 },
  ];
  for (const endpoint of badEndpoints) {
    const resp = await worker.fetch(
      reqJson(
        "POST",
        "/devices/tailnet-binding",
        {
          tailnet_node_stable_id: "nNODEA",
          tailnet_user_id: "5001",
          endpoint,
          runtime_generation: "gen-a",
          instance: "inst-a",
        },
        deviceHeaders(deviceA.workstationId, deviceA.secret),
      ),
      env,
    );
    assert.equal(resp.status, 400, `expected 400 for endpoint ${JSON.stringify(endpoint)}`);
    assert.equal((await resp.json()).code, "invalid_tailnet_endpoint");
  }
  assert.equal(registryStorage.map.has(`tailnet:${deviceA.deviceId}`), false);
  assert.equal(isTailnetIpv4("100.64.0.1"), true);
  assert.equal(isTailnetIpv4("100.127.255.254"), true);

  // Bind valid endpoint for deviceSuspended first, then suspend it via registry PUT.
  assert.equal(
    (await worker.fetch(
      reqJson(
        "POST",
        "/devices/tailnet-binding",
        {
          tailnet_node_stable_id: "nNODESUSP",
          tailnet_user_id: "5001",
          endpoint: { ip: "100.64.2.2", port: 8773 },
          runtime_generation: "gen-s",
          instance: "inst-s",
        },
        deviceHeaders(deviceSuspended.workstationId, deviceSuspended.secret),
      ),
      env,
    )).status,
    200,
  );
  const existingSusp = (await (await registry.fetch(new Request(`https://registry.internal/internal/devices/${deviceSuspended.deviceId}`))).json()).device;
  const suspendPut = await registry.fetch(new Request(`https://registry.internal/internal/devices/${deviceSuspended.deviceId}`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ...existingSusp, authorization: "suspended" }),
  }));
  assert.equal(suspendPut.status, 200);
  assert.equal(registryStorage.map.get("direct_revocation_seq"), 1, "suspending a device must bump direct_revocation_seq");

  // Revoke deviceRevoked.
  assert.equal(
    (await worker.fetch(
      reqJson("POST", "/devices/revoke", { device_id: deviceRevoked.deviceId }, { authorization: `Bearer ${TEST_DEV_BEARER}` }),
      env,
    )).status,
    200,
  );

  // Suspended and revoked devices cannot bind or issue; active caller cannot issue targeting suspended/revoked device.
  for (const [inactive, expectedCode] of [
    [deviceSuspended, "device_suspended"],
    [deviceRevoked, "device_revoked"],
  ]) {
    const bindInactive = await worker.fetch(
      reqJson(
        "POST",
        "/devices/tailnet-binding",
        {
          tailnet_node_stable_id: "nINACTIVE",
          tailnet_user_id: "5001",
          endpoint: { ip: "100.64.9.9", port: 8773 },
          runtime_generation: "gen-x",
          instance: "inst-x",
        },
        deviceHeaders(inactive.workstationId, inactive.secret),
      ),
      env,
    );
    assert.equal(bindInactive.status, 403);
    assert.equal((await bindInactive.json()).code, expectedCode);

    const issueToInactive = await worker.fetch(
      reqJson(
        "POST",
        "/devices/direct-tokens/issue",
        {
          target_device_id: inactive.deviceId,
          caller_tailnet_node_id: "nNODEA",
          caller_tailnet_user_id: "5001",
        },
        deviceHeaders(deviceA.workstationId, deviceA.secret),
      ),
      env,
    );
    assert.equal(issueToInactive.status, 403);
    assert.equal((await issueToInactive.json()).code, expectedCode);
  }
});

test("user cannot let device A tamper with device B tailnet binding or sync snapshot | Given two enrolled devices where device B holds a bound tailnet endpoint | When device A attempts to overwrite device B binding via header spoof or body device_id or sync B snapshot | Then Edge rejects with 401 or 403 and device B binding remains unchanged", async () => {
  const key = await generateEd25519KeyMaterial("dtk-isolation");
  const { env, registryStorage } = makeHarness({
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: key.jwkWithKid,
  });

  const deviceA = await enrollDevice(env, "device-a");
  const deviceB = await enrollDevice(env, "device-b");

  assert.equal(
    (await worker.fetch(
      reqJson(
        "POST",
        "/devices/tailnet-binding",
        {
          tailnet_node_stable_id: "nNODEB",
          tailnet_user_id: "7001",
          endpoint: { ip: "100.64.50.5", port: 8773 },
          runtime_generation: "gen-b",
          instance: "inst-b",
        },
        deviceHeaders(deviceB.workstationId, deviceB.secret),
      ),
      env,
    )).status,
    200,
  );

  // Attempt 1: Device A secret paired with Device B workstation header → 401.
  const spoofHeader = await worker.fetch(
    reqJson(
      "POST",
      "/devices/tailnet-binding",
      {
        tailnet_node_stable_id: "nEVIL",
        tailnet_user_id: "7001",
        endpoint: { ip: "100.64.99.99", port: 8773 },
        runtime_generation: "gen-evil",
        instance: "inst-evil",
      },
      deviceHeaders(deviceB.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(spoofHeader.status, 401);

  // Attempt 2: Device A valid auth with body device_id pointing at Device B → 403.
  const spoofBody = await worker.fetch(
    reqJson(
      "POST",
      "/devices/tailnet-binding",
      {
        device_id: deviceB.deviceId,
        tailnet_node_stable_id: "nEVIL",
        tailnet_user_id: "7001",
        endpoint: { ip: "100.64.99.99", port: 8773 },
        runtime_generation: "gen-evil",
        instance: "inst-evil",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(spoofBody.status, 403);
  assert.equal((await spoofBody.json()).code, "device_id_mismatch");

  // Attempt 3: Device A requesting Device B's sync snapshot via target_device_id query → 403.
  const spoofSync = await worker.fetch(
    reqJson(
      "GET",
      `/devices/direct-tokens/sync?target_device_id=${encodeURIComponent(deviceB.deviceId)}`,
      undefined,
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(spoofSync.status, 403);
  assert.equal((await spoofSync.json()).code, "device_id_mismatch");

  // Device B binding is completely untouched.
  const storedB = registryStorage.map.get(`tailnet:${deviceB.deviceId}`);
  assert.equal(storedB.endpoint_ip, "100.64.50.5");
  assert.equal(storedB.node_stable_id, "nNODEB");
});

test("user cannot call tailnet-binding or direct-token routes with OAuth Connector credentials | Given a valid RS256 OAuth Connector bearer token accepted on /mcp | When the Connector calls tailnet-binding, issue, revoke, and sync | Then all four routes reject with 401", async () => {
  const key = await generateEd25519KeyMaterial("dtk-oauth-deny");
  const oauth = await createLegacyOAuthJwt("https://chatgpt.com/connector-1");
  const { env } = makeHarness({
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: key.jwkWithKid,
    OAUTH_JWT_PUBLIC_PEM: oauth.pem,
  });

  const deviceB = await enrollDevice(env, "target-b");
  const oauthHeaders = {
    authorization: `Bearer ${oauth.token}`,
    "x-herdr-workstation": deviceB.workstationId,
  };

  // Sanity: the OAuth token is genuinely valid for /mcp initialize.
  const mcpInit = await worker.fetch(
    reqJson("POST", "/mcp", { jsonrpc: "2.0", id: 1, method: "initialize", params: {} }, { authorization: `Bearer ${oauth.token}` }),
    env,
  );
  assert.equal(mcpInit.status, 200);

  // All four tailnet / direct-token routes must reject OAuth credentials.
  const bindResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/tailnet-binding",
      {
        tailnet_node_stable_id: "nOAUTH",
        tailnet_user_id: "8001",
        endpoint: { ip: "100.64.8.8", port: 8773 },
        runtime_generation: "gen-o",
        instance: "inst-o",
      },
      oauthHeaders,
    ),
    env,
  );
  assert.equal(bindResp.status, 401);

  const issueResp = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: deviceB.deviceId,
        caller_tailnet_node_id: "nOAUTH",
        caller_tailnet_user_id: "8001",
      },
      oauthHeaders,
    ),
    env,
  );
  assert.equal(issueResp.status, 401);

  const revokeResp = await worker.fetch(
    reqJson("POST", "/devices/direct-tokens/revoke", { device_id: deviceB.deviceId }, oauthHeaders),
    env,
  );
  assert.equal(revokeResp.status, 401);

  const syncResp = await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, oauthHeaders),
    env,
  );
  assert.equal(syncResp.status, 401);
});

test("user cannot bind tailnet or issue, revoke, or sync direct tokens with legacy LINK_SHARED_SECRET | Given only the legacy LINK_SHARED_SECRET for DEFAULT_WORKSTATION_ID without an enrolled device credential | When calling tailnet-binding, issue, revoke, and sync | Then all return 401 and write no binding or token", async () => {
  const key = await generateEd25519KeyMaterial("dtk-no-legacy");
  const { env, registryStorage } = makeHarness({
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: key.jwkWithKid,
  });

  const target = await enrollDevice(env, "target-b");
  assert.equal(
    (await worker.fetch(
      reqJson(
        "POST",
        "/devices/tailnet-binding",
        {
          tailnet_node_stable_id: "nTARGET",
          tailnet_user_id: "3001",
          endpoint: { ip: "100.64.30.1", port: 8773 },
          runtime_generation: "gen-t",
          instance: "inst-t",
        },
        deviceHeaders(target.workstationId, target.secret),
      ),
      env,
    )).status,
    200,
  );

  const legacyHeaders = deviceHeaders(env.DEFAULT_WORKSTATION_ID, TEST_PEPPER);
  const tailnetKeysBefore = [...registryStorage.map.keys()].filter((k) => k.startsWith("tailnet:"));
  const tokenKeysBefore = [...registryStorage.map.keys()].filter((k) => k.startsWith("dtok:"));

  const bindLegacy = await worker.fetch(
    reqJson(
      "POST",
      "/devices/tailnet-binding",
      {
        tailnet_node_stable_id: "nLEGACY",
        tailnet_user_id: "3001",
        endpoint: { ip: "100.64.30.2", port: 8773 },
        runtime_generation: "gen-l",
        instance: "inst-l",
      },
      legacyHeaders,
    ),
    env,
  );
  assert.equal(bindLegacy.status, 401);

  const issueLegacy = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: target.deviceId,
        caller_tailnet_node_id: "nLEGACY",
        caller_tailnet_user_id: "3001",
      },
      legacyHeaders,
    ),
    env,
  );
  assert.equal(issueLegacy.status, 401);

  const revokeLegacy = await worker.fetch(
    reqJson("POST", "/devices/direct-tokens/revoke", { device_id: target.deviceId }, legacyHeaders),
    env,
  );
  assert.equal(revokeLegacy.status, 401);

  const syncLegacy = await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, legacyHeaders),
    env,
  );
  assert.equal(syncLegacy.status, 401);

  assert.deepEqual(
    [...registryStorage.map.keys()].filter((k) => k.startsWith("tailnet:")),
    tailnetKeysBefore,
    "legacy secret must not write any tailnet binding",
  );
  assert.deepEqual(
    [...registryStorage.map.keys()].filter((k) => k.startsWith("dtok:")),
    tokenKeysBefore,
    "legacy secret must not persist any direct token",
  );
});

test("user enforces DG-2 same-user tailnet binding, Ed25519 key rotation, fail-closed snapshot overflow, and unchanged runtime contract | Given rotated Ed25519 keys and cross-user or overflow conditions | When issuing across tailnet users, rotating keys, or exceeding 256 revoked digests | Then cross-user issue is denied, rotated keys both verify, overflow sets deny_all=true, and runtime contract hash stays unchanged", async () => {
  // Key rejection ⑥: runtime execution contract identity is untouched.
  assert.equal(RUNTIME_EXECUTION_CONTRACT.contract_epoch, EXPECTED_RUNTIME_CONTRACT_EPOCH);
  assert.equal(RUNTIME_EXECUTION_CONTRACT.contract_hash, EXPECTED_RUNTIME_CONTRACT_HASH);

  const oldKey = await generateEd25519KeyMaterial("dtk-old");
  const newKey = await generateEd25519KeyMaterial("dtk-new");

  const { env, registryStorage } = makeHarness({
    DIRECT_TOKEN_SIGNING_PRIVATE_KEY: newKey.jwkWithKid,
    DIRECT_TOKEN_VERIFY_PUBLIC_KEYS: JSON.stringify({ [oldKey.kid]: oldKey.spkiPem }),
  });

  const deviceA = await enrollDevice(env, "caller-a");
  const deviceB = await enrollDevice(env, "target-b");

  assert.equal(
    (await worker.fetch(
      reqJson(
        "POST",
        "/devices/tailnet-binding",
        {
          tailnet_node_stable_id: "nNODEB",
          tailnet_user_id: "user-owner",
          endpoint: { ip: "100.64.77.1", port: 8773 },
          runtime_generation: "gen-b",
          instance: "inst-b",
        },
        deviceHeaders(deviceB.workstationId, deviceB.secret),
      ),
      env,
    )).status,
    200,
  );

  // DG-2: caller with a different tailnet user_id is rejected.
  const crossUser = await worker.fetch(
    reqJson(
      "POST",
      "/devices/direct-tokens/issue",
      {
        target_device_id: deviceB.deviceId,
        caller_tailnet_node_id: "nSHARED",
        caller_tailnet_user_id: "user-external-sharer",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(crossUser.status, 403);
  assert.equal((await crossUser.json()).code, "tailnet_identity_mismatch");

  // Rotation: sync publishes both old and new public keys, and tokens signed by oldKey still verify.
  const syncBody = await (await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, deviceB.secret)),
    env,
  )).json();
  assert.equal(syncBody.public_keys["dtk-old"], oldKey.rawPublicKeyB64u);
  assert.equal(syncBody.public_keys["dtk-new"], newKey.rawPublicKeyB64u);

  const oldKeyring = await loadDirectTokenKeyring({ DIRECT_TOKEN_SIGNING_PRIVATE_KEY: oldKey.jwkWithKid });
  assert.equal(oldKeyring.ok, true);
  const now = Date.now();
  const rotatedToken = await signDirectToken(oldKeyring.keyring.signingKey, {
    v: 1,
    kid: "dtk-old",
    jti: "dtok_0123456789abcdef0123456789abcdef",
    iss: "https://edge.example",
    caller_device_id: deviceA.deviceId,
    caller_tailnet_node_id: "nNODEA",
    caller_tailnet_user_id: "user-owner",
    target_device_id: deviceB.deviceId,
    iat_ms: now,
    exp_ms: now + 900_000,
    min_revocation_seq: 0,
  });
  const verifiedRotated = await verifyDirectToken(rotatedToken, syncBody.public_keys, { nowMs: now + 1000 });
  assert.equal(verifiedRotated.ok, true);
  assert.equal(verifiedRotated.claims.kid, "dtk-old");

  // Snapshot overflow (> 256 revoked digests) sets deny_all: true fail-closed instead of silently truncating.
  for (let i = 0; i < MAX_REVOKED_TOKEN_DIGESTS + 1; i += 1) {
    const digest = sha256Hex(`dtok-overflow-${i}`);
    registryStorage.map.set(`dtok:${digest}`, {
      jti_sha256: digest,
      caller_device_id: deviceA.deviceId,
      target_device_id: deviceB.deviceId,
      iat_ms: now - 10_000,
      exp_ms: now + 600_000,
      revoked_at_ms: now - 5_000,
    });
  }
  const overflowSync = await (await worker.fetch(
    reqJson("GET", "/devices/direct-tokens/sync", undefined, deviceHeaders(deviceB.workstationId, deviceB.secret)),
    env,
  )).json();
  const verifiedOverflow = await verifyDirectRevocationSnapshot(
    overflowSync.snapshot_envelope,
    overflowSync.public_keys,
  );
  assert.equal(verifiedOverflow.ok, true);
  assert.equal(verifiedOverflow.snapshot.deny_all, true);
  assert.deepEqual(verifiedOverflow.snapshot.revoked_token_digests, []);
});
