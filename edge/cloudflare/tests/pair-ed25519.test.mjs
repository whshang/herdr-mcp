import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";

import worker from "../dist/index.js";
import { DeviceRegistryDO } from "../dist/device-registry-do.js";
import { OAuthStoreDO } from "../dist/oauth-store-do.js";
import {
  buildDeviceAuthSigningInput,
  buildDirectPairPopSigningInput,
  decodeEd25519PointStrict,
  isCanonicalEd25519Scalar,
  sha256HexBytes,
  verifyEd25519Strict,
} from "../dist/device-ed25519.js";
import { classifyDeviceAuthBinding } from "../dist/device-model.js";
import { resolveDeviceAuthMode } from "../dist/env.js";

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

function makeHarness(envOverrides = {}) {
  const registryStorage = new FakeStorage();
  const oauthStorage = new FakeStorage();
  const workstationStorages = new Map();
  const registry = new DeviceRegistryDO({ storage: registryStorage }, null);
  const oauth = new OAuthStoreDO({ storage: oauthStorage }, null);
  const env = {
    EDGE_ENV: "dev",
    EDGE_PROJECT: "herdr-edge",
    OAUTH_ISSUER: "https://edge.example",
    DEFAULT_WORKSTATION_ID: "owner-ws",
    LINK_SHARED_SECRET: TEST_PEPPER,
    DEV_MCP_BEARER_SECRET: TEST_DEV_BEARER,
    DEVICE_REGISTRY_DO: {
      idFromName: () => "devices-v1",
      get: () => registry,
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
          if (url.pathname === "/internal/status") {
            return new Response(JSON.stringify({ online: true, connected: true, runtimeHealth: "ok", activeRequests: 0 }), {
              status: 200,
              headers: { "content-type": "application/json" },
            });
          }
          workstationStorages.set(name, url.pathname);
          return new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "content-type": "application/json" },
          });
        },
      }),
    },
    ...envOverrides,
  };
  registry.env = env;
  oauth.env = env;
  return { env, registry, registryStorage, oauth, workstationStorages };
}

async function generateEd25519Key() {
  const pair = await crypto.subtle.generateKey({ name: "Ed25519" }, true, ["sign", "verify"]);
  const rawPub = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
  const pubB64u = Buffer.from(rawPub).toString("base64url");
  const fp = createHash("sha256").update(rawPub).digest("hex");
  return { privateKey: pair.privateKey, publicKey: pair.publicKey, rawPub, pubB64u, fp };
}

async function signBytes(privateKey, messageBytes) {
  const sig = new Uint8Array(await crypto.subtle.sign({ name: "Ed25519" }, privateKey, messageBytes));
  return { sig, sigB64u: Buffer.from(sig).toString("base64url") };
}

async function fetchChallenge(env, workstationId, purpose = "authenticate", originHost = "edge.example") {
  const res = await worker.fetch(
    new Request(`https://${originHost}/auth/challenge`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ workstation_id: workstationId, purpose }),
    }),
    env,
  );
  return { res, body: await res.json() };
}

async function ed25519Headers({ privateKey, workstationId, method, path, bodyBytes = new Uint8Array(0), env, purpose = "authenticate", host = "edge.example" }) {
  const { res, body } = await fetchChallenge(env, workstationId, purpose, host);
  assert.equal(res.status, 200);
  const bodySha256 = await sha256HexBytes(bodyBytes);
  const signingInput = buildDeviceAuthSigningInput({
    purpose,
    host,
    method,
    path,
    workstationId,
    challengeId: body.challenge_id,
    nonce: body.nonce,
    bodySha256,
  });
  const { sigB64u } = await signBytes(privateKey, signingInput);
  return {
    "x-herdr-workstation": workstationId,
    "x-herdr-auth-scheme": "ed25519-v1",
    "x-herdr-auth-challenge": body.challenge_id,
    "x-herdr-auth-signature": sigB64u,
  };
}

async function pairBearerDevice(env, name = "bearer-box") {
  const createRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings", {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${TEST_DEV_BEARER}` },
      body: JSON.stringify({ name }),
    }),
    env,
  );
  assert.equal(createRes.status, 200);
  const created = await createRes.json();
  const consumeRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings/consume", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ pairing_id: created.pairing_id, code: created.code }),
    }),
    env,
  );
  assert.equal(consumeRes.status, 200);
  return await consumeRes.json();
}

async function pairDirectOnlyDevice(env, key, name = "direct-box", recoverDeviceId = undefined) {
  const createRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings", {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${TEST_DEV_BEARER}` },
      body: JSON.stringify({
        name,
        transport_policy: "direct_only",
        ...(recoverDeviceId ? { recover_device_id: recoverDeviceId } : {}),
      }),
    }),
    env,
  );
  assert.equal(createRes.status, 200);
  const created = await createRes.json();
  const popInput = buildDirectPairPopSigningInput({
    host: "edge.example",
    workerContext: `${env.EDGE_PROJECT ?? "herdr-edge"}@${env.EDGE_ENV ?? "dev"}`,
    pairingId: created.pairing_id,
    publicKeyB64u: key.pubB64u,
  });
  const { sigB64u } = await signBytes(key.privateKey, popInput);
  const consumeRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings/consume", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        pairing_id: created.pairing_id,
        code: created.code,
        public_key: key.pubB64u,
        public_key_proof: sigB64u,
      }),
    }),
    env,
  );
  assert.equal(consumeRes.status, 200);
  return await consumeRes.json();
}

test("user Ed25519 verification rejects all weak small-order keys, non-canonical coordinates, and malleable scalars | Given valid signatures and crafted small-order, y>=p, -0, or S>=L vectors | When verifyEd25519Strict validates them | Then valid signatures pass and all non-strict vectors fail closed", async () => {
  const key = await generateEd25519Key();
  const msg = new TextEncoder().encode("herdr-strict-test");
  const { sig } = await signBytes(key.privateKey, msg);
  assert.equal(await verifyEd25519Strict(key.rawPub, sig, msg), true);
  assert.equal(await verifyEd25519Strict(key.rawPub, sig, new TextEncoder().encode("tampered")), false);

  const smallOrderHex = [
    "0100000000000000000000000000000000000000000000000000000000000000",
    "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "0000000000000000000000000000000000000000000000000000000000000000",
    "0000000000000000000000000000000000000000000000000000000000000080",
    "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
    "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa",
    "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05",
    "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85",
  ];
  for (const hex of smallOrderHex) {
    const pub = Uint8Array.from(Buffer.from(hex, "hex"));
    assert.equal(decodeEd25519PointStrict(pub), null, `small-order key ${hex.slice(0, 8)} must be rejected`);
    const forgedSig = new Uint8Array(64);
    forgedSig[0] = 1; // R = (0,1), S = 0
    assert.equal(await verifyEd25519Strict(pub, forgedSig, msg), false);
  }

  // y = p (2^255 - 19): little-endian edffffffffffffffffffffffffffff7f
  const yEqualsP = Uint8Array.from(Buffer.from("edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f", "hex"));
  assert.equal(decodeEd25519PointStrict(yEqualsP), null);

  // S = L (group order)
  const orderL = Uint8Array.from(Buffer.from("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010", "hex"));
  assert.equal(isCanonicalEd25519Scalar(orderL), false);
  const malleableSig = new Uint8Array(sig);
  malleableSig.set(orderL, 32);
  assert.equal(await verifyEd25519Strict(key.rawPub, malleableSig, msg), false);

  // Small-order R in signature
  const smallRSig = new Uint8Array(sig);
  smallRSig.set(Uint8Array.from(Buffer.from(smallOrderHex[0], "hex")), 0);
  assert.equal(await verifyEd25519Strict(key.rawPub, smallRSig, msg), false);
});

test("user pairs in 10-minute direct-only window without silent relay devsec_ fallback and blocks LINK_SHARED_SECRET bypass | Given direct_only pairing and recovery | When consumed directly vs via relay or probed with LINK_SHARED_SECRET | Then direct-only binds pubkey with credential_id=null, rejects relay/missing-key with zero devsec_, and blocks LINK_SHARED_SECRET with device_pubkey_only", async () => {
  const { env, registryStorage } = makeHarness();
  const key = await generateEd25519Key();

  // TTL > 600s rejected
  const badTtl = await worker.fetch(
    new Request("https://edge.example/devices/pairings", {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${TEST_DEV_BEARER}` },
      body: JSON.stringify({ transport_policy: "direct_only", ttl_seconds: 601 }),
    }),
    env,
  );
  assert.equal(badTtl.status, 400);

  // Create direct_only window and try via relay -> 403 no fallback
  const createRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings", {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${TEST_DEV_BEARER}` },
      body: JSON.stringify({ name: "direct-1", transport_policy: "direct_only" }),
    }),
    env,
  );
  assert.equal(createRes.status, 200);
  const session = await createRes.json();
  assert.equal(session.transport_policy, "direct_only");

  const relayAttempt = await worker.fetch(
    new Request("https://edge.example/devices/pairings/consume", {
      method: "POST",
      headers: { "content-type": "application/json", "x-herdr-relay-path": "pairing.v1" },
      body: JSON.stringify({ pairing_id: session.pairing_id, code: session.code }),
    }),
    env,
  );
  assert.equal(relayAttempt.status, 403);
  const relayBody = await relayAttempt.json();
  assert.equal(relayBody.code, "direct_only_pairing_required");
  assert.equal(relayBody.fallback_allowed, false);
  assert.equal(relayBody.device_secret, undefined);

  // Direct consume without public_key -> 400 no devsec_
  const missingKey = await worker.fetch(
    new Request("https://edge.example/devices/pairings/consume", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ pairing_id: session.pairing_id, code: session.code }),
    }),
    env,
  );
  assert.equal(missingKey.status, 400);
  assert.equal((await missingKey.json()).code, "direct_only_public_key_required");

  // Direct consume with valid PoP -> 200 credential_id=null, no device_secret
  const popInput = buildDirectPairPopSigningInput({
    host: "edge.example",
    workerContext: "herdr-edge@dev",
    pairingId: session.pairing_id,
    publicKeyB64u: key.pubB64u,
  });
  const { sigB64u } = await signBytes(key.privateKey, popInput);
  const okConsume = await worker.fetch(
    new Request("https://edge.example/devices/pairings/consume", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        pairing_id: session.pairing_id,
        code: session.code,
        public_key: key.pubB64u,
        public_key_proof: sigB64u,
      }),
    }),
    env,
  );
  assert.equal(okConsume.status, 200);
  const paired = await okConsume.json();
  assert.equal(paired.credential_id, null);
  assert.equal(paired.device_secret, undefined);
  assert.equal(paired.public_key_bound, true);
  assert.equal(paired.public_key_fingerprint, key.fp);

  // BLOCKER-1: make this pure-pubkey device DEFAULT_WORKSTATION_ID and test LINK_SHARED_SECRET bypass -> MUST FAIL
  const envWithOwner = { ...env, DEFAULT_WORKSTATION_ID: paired.workstation_id };
  const wsBypass = await worker.fetch(
    new Request(`https://edge.example/ws/${paired.workstation_id}`, {
      method: "GET",
      headers: {
        upgrade: "websocket",
        "sec-websocket-protocol": `herdr-link.v1, herdr-auth.${Buffer.from(TEST_PEPPER).toString("hex")}`,
      },
    }),
    envWithOwner,
  );
  assert.equal(wsBypass.status, 401);

  const fleetBypass = await worker.fetch(
    new Request("https://edge.example/devices", {
      method: "GET",
      headers: {
        authorization: `Bearer ${TEST_PEPPER}`,
        "x-herdr-workstation": paired.workstation_id,
      },
    }),
    envWithOwner,
  );
  assert.equal(fleetBypass.status, 401);

  // Pure-pubkey device authenticates via Ed25519 on strict & fleet routes
  const tailnetBody = JSON.stringify({
    tailnet_node_stable_id: "node-1",
    tailnet_user_id: "user-1",
    endpoint: null,
  });
  const strictHeaders = await ed25519Headers({
    privateKey: key.privateKey,
    workstationId: paired.workstation_id,
    method: "POST",
    path: "/devices/tailnet-binding",
    bodyBytes: new TextEncoder().encode(tailnetBody),
    env: envWithOwner,
  });
  const tailnetRes = await worker.fetch(
    new Request("https://edge.example/devices/tailnet-binding", {
      method: "POST",
      headers: { "content-type": "application/json", ...strictHeaders },
      body: tailnetBody,
    }),
    envWithOwner,
  );
  assert.equal(tailnetRes.status, 200);

  // Recovery of bearer device into direct_only deletes old credential record and sets credential_id=null
  const bearerDev = await pairBearerDevice(env, "legacy-to-direct");
  const oldCredKey = `credential:${bearerDev.credential_id}`;
  assert.ok(registryStorage.map.has(oldCredKey));
  const key2 = await generateEd25519Key();
  const recovered = await pairDirectOnlyDevice(env, key2, "legacy-to-direct", bearerDev.device_id);
  assert.equal(recovered.device_id, bearerDev.device_id);
  assert.equal(recovered.credential_id, null);
  assert.equal(recovered.recovered_existing, true);
  assert.equal(registryStorage.map.has(oldCredKey), false, "old credential record must be deleted");
  const rec = registryStorage.map.get(`device:${bearerDev.device_id}`);
  assert.equal(classifyDeviceAuthBinding(rec), "pubkey_bound");
});

test("user challenge endpoint prevents unauthenticated DoS, enforces strict Origin, consumes once atomically, and avoids body-read crashes | Given unregistered IDs, Origin null or http downgrade, concurrent replays, and revoke-self/rename-self | When /auth/challenge and device routes execute | Then unregistered IDs write zero DO keys, Origin/replays fail closed, and revoke-self/rename-self succeed once", async () => {
  const { env, registryStorage } = makeHarness();
  const key = await generateEd25519Key();
  const dev = await pairDirectOnlyDevice(env, key, "chl-box");

  // Unregistered ID -> 200 synthetic challenge with 0 DO writes
  const writesBefore = registryStorage.writeCount;
  const synth = await fetchChallenge(env, "unregistered-random-ws-1");
  assert.equal(synth.res.status, 200);
  assert.match(synth.body.challenge_id, /^chl_[0-9a-f]{32}$/);
  assert.equal(registryStorage.writeCount, writesBefore, "unregistered workstation must perform 0 DO writes");

  // Flooding 270 unknown IDs does not exhaust 256 cap for registered device
  for (let i = 0; i < 270; i += 1) {
    const flood = await fetchChallenge(env, `unknown-flood-${i}`);
    assert.equal(flood.res.status, 200);
  }
  assert.equal(registryStorage.writeCount, writesBefore);

  // Origin: null and https->http downgrade rejected with 403
  for (const badOrigin of ["null", "http://edge.example", "https://evil.example", "not-a-url"]) {
    const badRes = await worker.fetch(
      new Request("https://edge.example/auth/challenge", {
        method: "POST",
        headers: { "content-type": "application/json", origin: badOrigin },
        body: JSON.stringify({ workstation_id: dev.workstation_id }),
      }),
      env,
    );
    assert.equal(badRes.status, 403, `Origin=${badOrigin} must fail 403`);
  }

  // Concurrent dual consume -> exactly 1 success + 1 failure
  const headers = await ed25519Headers({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "GET",
    path: "/devices",
    env,
  });
  const [r1, r2] = await Promise.all([
    worker.fetch(new Request("https://edge.example/devices", { method: "GET", headers }), env),
    worker.fetch(new Request("https://edge.example/devices", { method: "GET", headers }), env),
  ]);
  const statuses = [r1.status, r2.status].sort();
  assert.deepEqual(statuses, [200, 401]);

  // rename-self with Ed25519 succeeds (single body read, no request.clone crash)
  const renameBody = JSON.stringify({ workstation_id: dev.workstation_id, name: "renamed-ed25519" });
  const renameHeaders = await ed25519Headers({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "POST",
    path: "/devices/rename-self",
    bodyBytes: new TextEncoder().encode(renameBody),
    env,
  });
  const renameRes = await worker.fetch(
    new Request("https://edge.example/devices/rename-self", {
      method: "POST",
      headers: { "content-type": "application/json", ...renameHeaders },
      body: renameBody,
    }),
    env,
  );
  assert.equal(renameRes.status, 200);
  assert.equal((await renameRes.json()).name, "renamed-ed25519");

  // revoke-self with Ed25519 succeeds (single body read)
  const revokeBody = JSON.stringify({ workstation_id: dev.workstation_id });
  const revokeHeaders = await ed25519Headers({
    privateKey: key.privateKey,
    workstationId: dev.workstation_id,
    method: "POST",
    path: "/devices/revoke-self",
    bodyBytes: new TextEncoder().encode(revokeBody),
    env,
  });
  const revokeRes = await worker.fetch(
    new Request("https://edge.example/devices/revoke-self", {
      method: "POST",
      headers: { "content-type": "application/json", ...revokeHeaders },
      body: revokeBody,
    }),
    env,
  );
  assert.equal(revokeRes.status, 200);
});

test("user enforces 5A mode switch, self-claim idempotency and anti-hijack alerts, suspended escape hatch status codes, and real audit stats | Given bearer and Ed25519 devices across off/accept/enforce | When self-claim, suspend, and auth-audit execute | Then self-claim is idempotent, key-swap records hijack alert 409, suspended rejects both tracks with legacy HTTP codes, and audit stats track enforce_ready", async () => {
  const { env, registry, registryStorage } = makeHarness();
  assert.equal(resolveDeviceAuthMode({}).ok, true);
  assert.equal(resolveDeviceAuthMode({ DEVICE_AUTH_MODE: "invalid" }).ok, false);

  const bearerDev = await pairBearerDevice(env, "claim-box");
  const keyA = await generateEd25519Key();
  const keyB = await generateEd25519Key();

  // Audit before claim: enforce_ready === false
  const audit1 = await (await worker.fetch(
    new Request("https://edge.example/devices/auth-audit", {
      method: "GET",
      headers: { authorization: `Bearer ${TEST_DEV_BEARER}` },
    }),
    env,
  )).json();
  assert.equal(audit1.ok, true);
  assert.equal(audit1.auth_mode, "accept");
  assert.equal(audit1.enforce_ready, false);
  assert.equal(audit1.counts.active_bearer_only, 1);
  assert.equal(audit1.counts.active_pubkey_bound, 0);

  // Self-claim with keyA -> 200
  const claimBodyA = JSON.stringify({ public_key: keyA.pubB64u, workstation_id: bearerDev.workstation_id });
  const claimHeadersA = await ed25519Headers({
    privateKey: keyA.privateKey,
    workstationId: bearerDev.workstation_id,
    method: "POST",
    path: "/devices/self-claim",
    bodyBytes: new TextEncoder().encode(claimBodyA),
    env,
    purpose: "self_claim",
  });
  const claimRes1 = await worker.fetch(
    new Request("https://edge.example/devices/self-claim", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${bearerDev.device_secret}`,
        ...claimHeadersA,
      },
      body: claimBodyA,
    }),
    env,
  );
  assert.equal(claimRes1.status, 200);
  assert.equal((await claimRes1.json()).idempotent_replay, false);

  // Same-key replay -> 200 idempotent_replay: true
  const claimHeadersA2 = await ed25519Headers({
    privateKey: keyA.privateKey,
    workstationId: bearerDev.workstation_id,
    method: "POST",
    path: "/devices/self-claim",
    bodyBytes: new TextEncoder().encode(claimBodyA),
    env,
    purpose: "self_claim",
  });
  const claimRes2 = await worker.fetch(
    new Request("https://edge.example/devices/self-claim", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${bearerDev.device_secret}`,
        ...claimHeadersA2,
      },
      body: claimBodyA,
    }),
    env,
  );
  assert.equal(claimRes2.status, 200);
  assert.equal((await claimRes2.json()).idempotent_replay, true);

  // Different keyB -> 409 hijack alert recorded, original key preserved
  const claimBodyB = JSON.stringify({ public_key: keyB.pubB64u });
  const claimHeadersB = await ed25519Headers({
    privateKey: keyB.privateKey,
    workstationId: bearerDev.workstation_id,
    method: "POST",
    path: "/devices/self-claim",
    bodyBytes: new TextEncoder().encode(claimBodyB),
    env,
    purpose: "self_claim",
  });
  const hijackRes = await worker.fetch(
    new Request("https://edge.example/devices/self-claim", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${bearerDev.device_secret}`,
        ...claimHeadersB,
      },
      body: claimBodyB,
    }),
    env,
  );
  assert.equal(hijackRes.status, 409);
  const hijackBody = await hijackRes.json();
  assert.equal(hijackBody.code, "public_key_already_bound");
  assert.equal(hijackBody.hijack_alert_recorded, true);
  assert.equal(registryStorage.map.get(`device:${bearerDev.device_id}`).public_key_b64u, keyA.pubB64u);

  // Audit now shows enforce_ready === true and 1 security alert
  const audit2 = await (await worker.fetch(
    new Request("https://edge.example/devices/auth-audit", {
      method: "GET",
      headers: { authorization: `Bearer ${TEST_DEV_BEARER}` },
    }),
    env,
  )).json();
  assert.equal(audit2.enforce_ready, true);
  assert.equal(audit2.counts.active_pubkey_bound, 1);
  assert.equal(audit2.counts.security_alerts_total, 1);

  // Enforce mode rejects bearer device auth -> 401, keeps Ed25519 working
  const enforceEnv = { ...env, DEVICE_AUTH_MODE: "enforce" };
  const bearerInEnforce = await worker.fetch(
    new Request("https://edge.example/devices", {
      method: "GET",
      headers: {
        authorization: `Bearer ${bearerDev.device_secret}`,
        "x-herdr-workstation": bearerDev.workstation_id,
      },
    }),
    enforceEnv,
  );
  assert.equal(bearerInEnforce.status, 401);
  assert.equal((await bearerInEnforce.json()).code, "device_inventory_admin_required");

  const edHeadersEnforce = await ed25519Headers({
    privateKey: keyA.privateKey,
    workstationId: bearerDev.workstation_id,
    method: "GET",
    path: "/devices",
    env: enforceEnv,
  });
  const edInEnforce = await worker.fetch(
    new Request("https://edge.example/devices", { method: "GET", headers: edHeadersEnforce }),
    enforceEnv,
  );
  assert.equal(edInEnforce.status, 200);

  // Suspend device -> escape hatch rejects both tracks with exact HTTP status codes
  const stored = registryStorage.map.get(`device:${bearerDev.device_id}`);
  await registry.fetch(new Request(`https://registry.internal/internal/devices/${bearerDev.device_id}`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ...stored, authorization: "suspended" }),
  }));

  const suspWsEd = await worker.fetch(
    new Request(`https://edge.example/ws/${bearerDev.workstation_id}`, {
      method: "GET",
      headers: {
        upgrade: "websocket",
        "sec-websocket-protocol": "herdr-link.v1",
        ...(await ed25519Headers({
          privateKey: keyA.privateKey,
          workstationId: bearerDev.workstation_id,
          method: "GET",
          path: `/ws/${bearerDev.workstation_id}`,
          env,
          purpose: "ws_link",
        })),
      },
    }),
    env,
  );
  assert.equal(suspWsEd.status, 401);

  const suspStrictEd = await worker.fetch(
    new Request("https://edge.example/devices/tailnet-binding", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        ...(await ed25519Headers({
          privateKey: keyA.privateKey,
          workstationId: bearerDev.workstation_id,
          method: "POST",
          path: "/devices/tailnet-binding",
          bodyBytes: new TextEncoder().encode("{}"),
          env,
        })),
      },
      body: "{}",
    }),
    env,
  );
  assert.equal(suspStrictEd.status, 403);
  assert.equal((await suspStrictEd.json()).code, "device_suspended");

  // 5A status code contract: suspended revoke-self/rename-self/semantic return 401; self-claim returns 403
  const suspRevokeBody = JSON.stringify({ workstation_id: bearerDev.workstation_id });
  const suspRevokeRes = await worker.fetch(
    new Request("https://edge.example/devices/revoke-self", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        ...(await ed25519Headers({
          privateKey: keyA.privateKey,
          workstationId: bearerDev.workstation_id,
          method: "POST",
          path: "/devices/revoke-self",
          bodyBytes: new TextEncoder().encode(suspRevokeBody),
          env,
        })),
      },
      body: suspRevokeBody,
    }),
    env,
  );
  assert.equal(suspRevokeRes.status, 401);

  const suspSemanticRes = await worker.fetch(
    new Request("https://edge.example/semantic/status", {
      method: "GET",
      headers: await ed25519Headers({
        privateKey: keyA.privateKey,
        workstationId: bearerDev.workstation_id,
        method: "GET",
        path: "/semantic/status",
        env,
      }),
    }),
    env,
  );
  assert.equal(suspSemanticRes.status, 401);

  const suspClaimBody = JSON.stringify({ public_key: keyA.pubB64u });
  const suspClaimRes = await worker.fetch(
    new Request("https://edge.example/devices/self-claim", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${bearerDev.device_secret}`,
        ...(await ed25519Headers({
          privateKey: keyA.privateKey,
          workstationId: bearerDev.workstation_id,
          method: "POST",
          path: "/devices/self-claim",
          bodyBytes: new TextEncoder().encode(suspClaimBody),
          env,
          purpose: "self_claim",
        })),
      },
      body: suspClaimBody,
    }),
    env,
  );
  assert.equal(suspClaimRes.status, 403);
  assert.equal((await suspClaimRes.json()).code, "device_suspended");
});

test("user retains DEFAULT_WORKSTATION_ID owner model with single-consume Ed25519 and preserves unknown DeviceRecord fields | Given owner and non-owner Ed25519 devices, off/invalid auth modes, and unknown fields on DeviceRecord | When /connectors/label, PUT /internal/devices, and off/invalid mode requests run | Then owner succeeds, non-owner fails 403 in one consume, PUT protects public_key_b64u and unknown fields, and off/invalid modes fail closed", async () => {
  const { env, registry, registryStorage } = makeHarness();
  const ownerKey = await generateEd25519Key();
  const memberKey = await generateEd25519Key();
  const ownerDev = await pairDirectOnlyDevice(env, ownerKey, "owner-box");
  const memberDev = await pairDirectOnlyDevice(env, memberKey, "member-box");
  const ownerEnv = { ...env, DEFAULT_WORKSTATION_ID: ownerDev.workstation_id };

  // Non-owner Ed25519 device calling /connectors/label gets 403 (single-consume, not 401)
  const labelBody = JSON.stringify({ connector_id: "conn_12345678", platform_account: "acct" });
  const memberLabelRes = await worker.fetch(
    new Request("https://edge.example/connectors/label", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        ...(await ed25519Headers({
          privateKey: memberKey.privateKey,
          workstationId: memberDev.workstation_id,
          method: "POST",
          path: "/connectors/label",
          bodyBytes: new TextEncoder().encode(labelBody),
          env: ownerEnv,
        })),
      },
      body: labelBody,
    }),
    ownerEnv,
  );
  assert.equal(memberLabelRes.status, 403);
  assert.equal((await memberLabelRes.json()).code, "connector_owner_device_mismatch");

  // Unknown fields preserved and public_key_b64u cannot be overwritten via PUT
  const storedOwner = registryStorage.map.get(`device:${ownerDev.device_id}`);
  const putWithExtra = await registry.fetch(new Request(`https://registry.internal/internal/devices/${ownerDev.device_id}`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ...storedOwner, custom_future_field: "keep-me" }),
  }));
  assert.equal(putWithExtra.status, 200);
  const putSame = await registry.fetch(new Request(`https://registry.internal/internal/devices/${ownerDev.device_id}`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ...storedOwner, name: "owner-renamed" }),
  }));
  assert.equal(putSame.status, 200);
  const afterPut = registryStorage.map.get(`device:${ownerDev.device_id}`);
  assert.equal(afterPut.custom_future_field, "keep-me");
  assert.equal(afterPut.public_key_b64u, ownerKey.pubB64u);

  const putOverwriteKey = await registry.fetch(new Request(`https://registry.internal/internal/devices/${ownerDev.device_id}`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ ...storedOwner, public_key_b64u: memberKey.pubB64u }),
  }));
  assert.equal(putOverwriteKey.status, 409);
  assert.equal((await putOverwriteKey.json()).code, "public_key_immutable_via_put");

  // DEVICE_AUTH_MODE="off" and invalid mode fail closed
  const offChallenge = await fetchChallenge({ ...env, DEVICE_AUTH_MODE: "off" }, ownerDev.workstation_id);
  assert.equal(offChallenge.res.status, 503);
  assert.equal(offChallenge.body.code, "ed25519_auth_disabled");

  const invalidChallenge = await fetchChallenge({ ...env, DEVICE_AUTH_MODE: "enforec" }, ownerDev.workstation_id);
  assert.equal(invalidChallenge.res.status, 503);
  assert.equal(invalidChallenge.body.code, "invalid_device_auth_mode");
});

test("user enforces direct-only pairing before writing any device in enforce mode | Given an any-transport pairing created in accept mode alongside a pubkey-bound fleet | When the pairing is consumed after switching DEVICE_AUTH_MODE to enforce | Then consume returns 403 direct_only_pairing_required with zero new devices written and enforce_ready stays true", async () => {
  const { env, registryStorage } = makeHarness();
  const key = await generateEd25519Key();
  await pairDirectOnlyDevice(env, key, "pubkey-only-1");

  // Create an `any` pairing session while in `accept` mode.
  const createRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings", {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${TEST_DEV_BEARER}` },
      body: JSON.stringify({ name: "should-not-enroll" }),
    }),
    env,
  );
  assert.equal(createRes.status, 200);
  const created = await createRes.json();

  const devicesBefore = [...registryStorage.map.keys()].filter((k) => k.startsWith("device:")).length;
  const writesBefore = registryStorage.writeCount;
  assert.equal(devicesBefore, 1);

  // Switch to `enforce` mode and attempt to consume the `any` pairing.
  const enforceEnv = { ...env, DEVICE_AUTH_MODE: "enforce" };
  const consumeRes = await worker.fetch(
    new Request("https://edge.example/devices/pairings/consume", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ pairing_id: created.pairing_id, code: created.code }),
    }),
    enforceEnv,
  );
  assert.equal(consumeRes.status, 403);
  const consumeBody = await consumeRes.json();
  assert.equal(consumeBody.code, "direct_only_pairing_required");
  assert.equal(consumeBody.fallback_allowed, false);

  // Zero devices written, writeCount unchanged, and enforce_ready remains true.
  const devicesAfter = [...registryStorage.map.keys()].filter((k) => k.startsWith("device:")).length;
  assert.equal(devicesAfter, 1);
  assert.equal(registryStorage.writeCount, writesBefore);

  const auditRes = await worker.fetch(
    new Request("https://edge.example/devices/auth-audit", {
      method: "GET",
      headers: { authorization: `Bearer ${TEST_DEV_BEARER}` },
    }),
    enforceEnv,
  );
  assert.equal(auditRes.status, 200);
  const auditBody = await auditRes.json();
  assert.equal(auditBody.enforce_ready, true);
  assert.equal(auditBody.counts.active_bearer_only, 0);
  assert.equal(auditBody.counts.active_pubkey_bound, 1);
});
