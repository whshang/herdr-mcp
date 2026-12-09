import { test } from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";

import worker from "../dist/index.js";
import { DeviceRegistryDO } from "../dist/device-registry-do.js";
import { OAuthStoreDO } from "../dist/oauth-store-do.js";

const TEST_PEPPER = "test-pepper-link-shared-secret-high-entropy-32b";
const TEST_DEV_BEARER = "test-dev-operator-bearer-secret-32b";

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

function makeHarness() {
  const registryStorage = new FakeStorage();
  const oauthStorage = new FakeStorage();
  const env = {
    EDGE_ENV: "dev",
    EDGE_PROJECT: "herdr-edge",
    OAUTH_ISSUER: "https://edge.example",
    DEFAULT_WORKSTATION_ID: "legacy-default-ws",
    LINK_SHARED_SECRET: TEST_PEPPER,
    DEV_MCP_BEARER_SECRET: TEST_DEV_BEARER,
    WORKSTATION_DO: {
      idFromName: (name) => name,
      get: () => ({
        fetch: async () => new Response(JSON.stringify({ ok: true }), { status: 200 }),
      }),
    },
    OAUTH_STORE_DO: null,
    DEVICE_REGISTRY_DO: null,
  };
  const registry = new DeviceRegistryDO({ storage: registryStorage }, env);
  const oauthStore = new OAuthStoreDO({ storage: oauthStorage }, env);
  env.DEVICE_REGISTRY_DO = { idFromName: () => "devices-v1", get: () => registry };
  env.OAUTH_STORE_DO = { idFromName: () => "oauth-v1", get: () => oauthStore };
  return { env, registryStorage };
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
  return {
    deviceId: consumed.device_id,
    workstationId: consumed.workstation_id,
    secret: consumed.device_secret,
  };
}

const PAIR_DIGEST_A = createHash("sha256").update("pair-a").digest("hex");
const PAIR_DIGEST_B = createHash("sha256").update("pair-b").digest("hex");

test("user upgrade bridge CAS enforces strict device auth and rejects invalid payloads | Given enrolled, revoked, and unauthenticated callers | When calling POST /devices/upgrade-bridge/consume with missing auth, legacy secret, revoked device, or malformed body | Then unauthorized requests fail closed with 401/403 and invalid inputs return 400", async () => {
  const { env, registryStorage } = makeHarness();
  const device = await enrollDevice(env, "mac-cas-auth");

  const missingAuth = await worker.fetch(
    reqJson("POST", "/devices/upgrade-bridge/consume", {
      attempt_id: "upd-1",
      instance: "default",
      epoch: 1,
      pair_digest: PAIR_DIGEST_A,
    }),
    env,
  );
  assert.equal(missingAuth.status, 401);

  const legacySecret = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-1",
        instance: "default",
        epoch: 1,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(device.workstationId, TEST_PEPPER),
    ),
    env,
  );
  assert.equal(legacySecret.status, 401);

  const badBody = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-1",
        instance: "default",
        epoch: 0,
        pair_digest: "not-sha256",
        extra: true,
      },
      deviceHeaders(device.workstationId, device.secret),
    ),
    env,
  );
  assert.equal(badBody.status, 400);

  // Path-shaped instance or attempt identifiers are rejected before any CAS write.
  const writesBeforePath = registryStorage.writeCount;
  for (const [attemptId, instance] of [
    ["upd-1", "../escape"],
    ["upd/1", "default"],
    ["upd-1", "a:b"],
  ]) {
    const pathShaped = await worker.fetch(
      reqJson(
        "POST",
        "/devices/upgrade-bridge/consume",
        { attempt_id: attemptId, instance, epoch: 1, pair_digest: PAIR_DIGEST_A },
        deviceHeaders(device.workstationId, device.secret),
      ),
      env,
    );
    assert.equal(pathShaped.status, 400);
    assert.equal((await pathShaped.json()).code, "bad_request");
  }
  assert.equal(registryStorage.writeCount, writesBeforePath);

  const revokeResp = await worker.fetch(
    reqJson("POST", "/devices/revoke", { device_id: device.deviceId }, {
      authorization: `Bearer ${TEST_DEV_BEARER}`,
    }),
    env,
  );
  assert.equal(revokeResp.status, 200);

  const revokedConsume = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-1",
        instance: "default",
        epoch: 1,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(device.workstationId, device.secret),
    ),
    env,
  );
  assert.equal(revokedConsume.status, 403);
  const revokedBody = await revokedConsume.json();
  assert.equal(revokedBody.code, "device_revoked");
});

test("user upgrade bridge CAS grants once, replays idempotently before completion, and blocks replay or stale epochs | Given an active enrolled device | When consuming, re-entering after crash, completing, replaying, and sending stale or newer epochs | Then granted/idempotent/spent/stale outcomes match the CAS contract and isolate across instances", async () => {
  const { env, registryStorage } = makeHarness();
  const deviceA = await enrollDevice(env, "mac-cas-a");
  const deviceB = await enrollDevice(env, "mac-cas-b");

  // 1. Fresh consume -> 200 granted (serial=1)
  const first = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-100",
        instance: "default",
        epoch: 12,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(first.status, 200);
  const firstBody = await first.json();
  assert.equal(firstBody.ok, true);
  assert.equal(firstBody.outcome, "granted");
  assert.equal(firstBody.idempotent_replay, false);
  assert.equal(firstBody.serial, 1);

  // Stored CAS record keeps digests only: no raw attempt id or instance text.
  const casKeys = [...registryStorage.map.keys()].filter((key) => key.startsWith("bridge_cas:"));
  assert.equal(casKeys.length, 1);
  assert.equal(
    casKeys[0],
    `bridge_cas:${deviceA.deviceId}:${createHash("sha256").update("default").digest("hex")}`,
  );
  const storedRecord = registryStorage.map.get(casKeys[0]);
  assert.equal(
    storedRecord.attempt_id_sha256,
    createHash("sha256").update("upd-job-100").digest("hex"),
  );
  const storedText = JSON.stringify(storedRecord);
  assert.ok(!storedText.includes("upd-job-100"));
  assert.ok(!storedText.includes("default"));

  // 2. Crash re-entry with identical attempt_id, instance, epoch, pair_digest before complete -> idempotent granted, zero DO writes
  const writesBeforeReplay = registryStorage.writeCount;
  const reentry = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-100",
        instance: "default",
        epoch: 12,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(reentry.status, 200);
  assert.equal(registryStorage.writeCount, writesBeforeReplay);
  const reentryBody = await reentry.json();
  assert.equal(reentryBody.outcome, "granted");
  assert.equal(reentryBody.idempotent_replay, true);
  assert.equal(reentryBody.serial, 1);

  // 3. Conflicting attempt or pair at same epoch -> 409 spent
  const conflictAttempt = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-101",
        instance: "default",
        epoch: 12,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(conflictAttempt.status, 409);
  assert.equal((await conflictAttempt.json()).outcome, "spent");

  const conflictPair = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-100",
        instance: "default",
        epoch: 12,
        pair_digest: PAIR_DIGEST_B,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(conflictPair.status, 409);
  assert.equal((await conflictPair.json()).outcome, "spent");

  // 4. Complete transition -> marks spent; subsequent consume with same key now returns 409 spent
  const complete = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-100",
        instance: "default",
        epoch: 12,
        pair_digest: PAIR_DIGEST_A,
        phase: "complete",
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(complete.status, 200);
  const completeBody = await complete.json();
  assert.equal(completeBody.outcome, "spent");
  assert.equal(completeBody.idempotent_replay, false);

  const postCompleteReplay = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-100",
        instance: "default",
        epoch: 12,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(postCompleteReplay.status, 409);
  const replayBody = await postCompleteReplay.json();
  assert.equal(replayBody.outcome, "spent");
  assert.equal(replayBody.code, "upgrade_bridge_spent");

  // 5. Lower epoch -> 409 stale
  const stale = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-99",
        instance: "default",
        epoch: 11,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(stale.status, 409);
  const staleBody = await stale.json();
  assert.equal(staleBody.outcome, "stale");
  assert.equal(staleBody.current_epoch, 12);

  // 6. Isolated per instance and per device
  const otherInstance = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-100",
        instance: "staging",
        epoch: 12,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(otherInstance.status, 200);
  assert.equal((await otherInstance.json()).serial, 1);

  const otherDevice = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-100",
        instance: "default",
        epoch: 12,
        pair_digest: PAIR_DIGEST_A,
      },
      deviceHeaders(deviceB.workstationId, deviceB.secret),
    ),
    env,
  );
  assert.equal(otherDevice.status, 200);
  assert.equal((await otherDevice.json()).serial, 1);

  // 7. Higher epoch on same device+instance -> 200 granted with serial=2
  const newerEpoch = await worker.fetch(
    reqJson(
      "POST",
      "/devices/upgrade-bridge/consume",
      {
        attempt_id: "upd-job-200",
        instance: "default",
        epoch: 13,
        pair_digest: PAIR_DIGEST_B,
      },
      deviceHeaders(deviceA.workstationId, deviceA.secret),
    ),
    env,
  );
  assert.equal(newerEpoch.status, 200);
  const newerBody = await newerEpoch.json();
  assert.equal(newerBody.outcome, "granted");
  assert.equal(newerBody.serial, 2);
});
