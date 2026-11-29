import type { Env } from "./env.js";
import { constantTimeEqual } from "./auth.js";
import {
  isCredentialVerifier,
  isPairingCode,
  isPairingId,
  newCredentialId,
  newDeviceSecret,
  newPairingCode,
  newPairingId,
  sha256Hex,
} from "./device-crypto.js";
import {
  executionFenceForDevice,
  isRoutableDevice,
  isWorkstationId,
  newDeviceId,
  normalizeDeviceId,
  validateDeviceRecord,
  type DeviceRecord,
} from "./device-model.js";
import { executeFleetControl, isFleetControlMethod, type FleetControllerAuthority } from "./fleet-control.js";

const DEVICE_PREFIX = "device:";
const WORKSTATION_PREFIX = "workstation:";
const PAIRING_PREFIX = "pairing:";
const CREDENTIAL_PREFIX = "credential:";
const DEFAULT_PAIRING_TTL_MS = 10 * 60 * 1000;
const MIN_PAIRING_TTL_MS = 60 * 1000;
const MAX_PAIRING_TTL_MS = 10 * 60 * 1000;
/** Durable Object Storage caps a single array delete at 128 keys. */
const DO_STORAGE_DELETE_MAX_KEYS = 128;
/** Fifth wrong code permanently locks the pairing session. */
const MAX_PAIRING_ATTEMPTS = 5;
const enc = new TextEncoder();

/**
 * Storage snapshot resistance: the lookup key is SHA-256(raw pairing_id), so a
 * snapshot alone never exposes the raw id. The stored verifier is
 * HMAC-SHA256 keyed by the Worker pepper (LINK_SHARED_SECRET, absent from DO
 * storage) over a domain-separated message "herdr-pairing-v1:" ||
 * pairing_id || ":" || worker_context || ":" || code, so a storage snapshot
 * + leaked pairing_id alone cannot enumerate the six-digit code offline.
 * Verified in constant time. The pepper is never stored in the DO, never
 * returned to clients, and never logged. Missing/invalid pepper fails closed.
 */
interface PairingRecord {
  verifier_sha256: string;
  created_at_ms: number;
  expires_at_ms: number;
  attempts: number;
  state: "pending" | "locked";
  name: string | null;
  recover_device_id?: string | null;
}

async function pairingStorageKey(pairingId: string): Promise<string> {
  return PAIRING_PREFIX + await sha256Hex(pairingId);
}

function getPairingPepper(env: Env): string | null {
  const candidate = env.LINK_SHARED_SECRET ?? null;
  if (
    candidate === null ||
    candidate.length === 0 ||
    candidate.length > 4096 ||
    [...candidate].some((ch) => ch.charCodeAt(0) < 0x20 || ch.charCodeAt(0) === 0x7f)
  ) {
    return null;
  }
  return candidate;
}

/**
 * HMAC-SHA256(key = pepper, message = "herdr-pairing-v1:" || pairing_id || ":" || worker_context || ":" || code).
 * Domain separation via fixed tag "herdr-pairing-v1" and colon separators.
 * pairing_id is fixed 69 chars (pair_ + 64 hex), code is 6 digits, worker_context is 1..256
 * validated without colons, so the encoding is unambiguous (lengths implicit). The pepper
 * is the Worker-side LINK_SHARED_SECRET and never leaves the Worker environment.
 */
async function pairingVerifier(
  pairingId: string,
  code: string,
  workerContext: string,
  pepper: string,
): Promise<string> {
  const key = await crypto.subtle.importKey(
    "raw",
    enc.encode(pepper),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const mac = await crypto.subtle.sign("HMAC", key, enc.encode(`herdr-pairing-v1:${pairingId}:${workerContext}:${code}`));
  return [...new Uint8Array(mac)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
}

interface DeviceCredentialRecord {
  credential_id: string;
  device_id: string;
  workstation_id: string;
  verifier_sha256: string;
  created_at_ms: number;
}

function json(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function parseDeviceRecord(value: unknown): DeviceRecord | null {
  if (!isRecord(value)) return null;
  const candidate = value as unknown as DeviceRecord;
  return validateDeviceRecord(candidate) === null ? candidate : null;
}

export class DeviceRegistryDO {
  /**
   * Strongly consistent in-memory view of the `device:` records this singleton
   * DO exclusively owns. It is hydrated lazily by one `storage.list` and kept
   * exact by applying every committed mutation to the map. Because the DO is
   * the only writer and runs single-threaded, the map can never diverge from
   * durable state; a rolled-back transaction cannot be diffed cheaply, so it
   * drops the cache (`null`) and the next read rehydrates.
   *
   * Keys are storage-key suffixes after `device:`. Every mutation path writes
   * `DEVICE_PREFIX + record.device_id`, so suffix and `device_id` coincide for
   * all real records; keying by suffix also preserves `getDevice` semantics
   * for a stored record whose `device_id` field disagrees with its key. To
   * keep the map a faithful mirror of storage even for such records, updates
   * are keyed by the exact suffix each write used, never by `device_id`.
   */
  private devicesCache: Map<string, DeviceRecord> | null = null;
  /**
   * Bumped at every committed `device:` mutation (and on rollback). A read
   * that hydrates while a mutation commits detects the change and retries, so
   * the cached snapshot can never permanently miss a committed record.
   */
  private deviceWriteEpoch = 0;

  constructor(private readonly state: DurableObjectState, private readonly env: Env) {}

  /** `entries` are `[storage-key suffix, record]` pairs — the suffix each write used. */
  private noteDevicesChanged(entries: Iterable<readonly [string, DeviceRecord]>): void {
    this.deviceWriteEpoch += 1;
    if (this.devicesCache === null) return;
    for (const [suffix, record] of entries) this.devicesCache.set(suffix, record);
  }

  private noteDevicesRollback(): void {
    this.deviceWriteEpoch += 1;
    this.devicesCache = null;
  }

  private async cachedDevices(): Promise<Map<string, DeviceRecord>> {
    for (let attempt = 0; attempt < 3; attempt += 1) {
      if (this.devicesCache !== null) return this.devicesCache;
      const epoch = this.deviceWriteEpoch;
      const stored = await this.state.storage.list<DeviceRecord>({ prefix: DEVICE_PREFIX });
      if (this.devicesCache !== null) return this.devicesCache;
      if (this.deviceWriteEpoch !== epoch) continue;
      const cache = new Map<string, DeviceRecord>();
      for (const [key, value] of stored) {
        const parsed = parseDeviceRecord(value);
        if (parsed) cache.set(key.slice(DEVICE_PREFIX.length), parsed);
      }
      this.devicesCache = cache;
      return cache;
    }
    // Repeated interleaved commits are vanishingly rare; serve this response
    // from a fresh uncached snapshot (still a linearizable read) and let the
    // next request retry caching.
    const stored = await this.state.storage.list<DeviceRecord>({ prefix: DEVICE_PREFIX });
    const snapshot = new Map<string, DeviceRecord>();
    for (const [key, value] of stored) {
      const parsed = parseDeviceRecord(value);
      if (parsed) snapshot.set(key.slice(DEVICE_PREFIX.length), parsed);
    }
    return snapshot;
  }

  private async cachedDevice(deviceId: string): Promise<DeviceRecord | null> {
    return (await this.cachedDevices()).get(deviceId) ?? null;
  }

  private async projectExecutionFence(device: DeviceRecord): Promise<boolean> {
    if (!this.env.WORKSTATION_DO) return false;
    try {
      const stub = this.env.WORKSTATION_DO.get(this.env.WORKSTATION_DO.idFromName(device.workstation_id));
      const response = await stub.fetch(new Request("https://do.internal/internal/execution-fence", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(executionFenceForDevice(device)),
      }));
      return response.ok;
    } catch {
      return false;
    }
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (!url.pathname.startsWith("/internal/devices")) return json({ ok: false, code: "not_found" }, 404);

    if (request.method === "GET" && url.pathname === "/internal/devices") {
      return this.listDevices();
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/pairings") {
      return this.createPairing(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/pairings/consume") {
      return this.consumePairing(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/authenticate") {
      return this.authenticateDevice(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/credential-rebind") {
      return this.rebindDeviceCredential(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/rename") {
      return this.renameDevice(request);
    }
    const revokeMatch = /^\/internal\/devices\/(dev_[0-9A-Z]+)\/revoke$/.exec(url.pathname);
    if (request.method === "POST" && revokeMatch) {
      return this.revokeDevice(revokeMatch[1]);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/legacy/ensure") {
      return this.ensureLegacyDevice(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/fleet-control") {
      return this.fleetControl(request);
    }

    const match = /^\/internal\/devices\/([^/]+)$/.exec(url.pathname);
    if (!match) return json({ ok: false, code: "not_found" }, 404);
    const decoded = decodeURIComponent(match[1] ?? "");
    const deviceId = normalizeDeviceId(decoded);
    if (deviceId === null || deviceId !== decoded) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }

    if (request.method === "GET") return this.getDevice(deviceId);
    if (request.method === "PUT") return this.putDevice(deviceId, request);
    return json({ ok: false, code: "method_not_allowed" }, 405);
  }

  private async listDevices(): Promise<Response> {
    const devices = [...(await this.cachedDevices()).values()];
    devices.sort((a, b) => a.device_id.localeCompare(b.device_id));
    return json({ ok: true, devices });
  }

  private async getDevice(deviceId: string): Promise<Response> {
    const parsed = await this.cachedDevice(deviceId);
    return parsed ? json({ ok: true, device: parsed }) : json({ ok: false, code: "device_not_found" }, 404);
  }

  private async putDevice(deviceId: string, request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const parsed = parseDeviceRecord(body);
    if (!parsed) return json({ ok: false, code: "invalid_device_record" }, 400);
    if (parsed.device_id !== deviceId) return json({ ok: false, code: "device_id_mismatch" }, 409);

    // Revocation is an irreversible, dedicated operation. An arbitrary PUT must
    // never create a revoked transition, and must never resurrect a revoked
    // device back to active/suspended. This is required for "any revoke" to be
    // irreversible and for reconnect denial to hold.
    if (parsed.authorization === "revoked") {
      return json({ ok: false, code: "revoke_via_put_forbidden" }, 409);
    }
    const existing = await this.cachedDevice(deviceId);
    if (existing && existing.authorization === "revoked") {
      return json({ ok: false, code: "device_revoked" }, 409);
    }
    if (existing && parsed.workstation_id !== existing.workstation_id) {
      return json({ ok: false, code: "workstation_id_immutable" }, 409);
    }

    // Registry time is the monotonic projection revision. Never trust a caller
    // supplied timestamp to order cross-DO execution-state transitions.
    const next: DeviceRecord = {
      ...parsed,
      updated_at_ms: Math.max(Date.now(), (existing?.updated_at_ms ?? -1) + 1),
    };
    const executionChanged = existing === null
      || existing.workstation_id !== next.workstation_id
      || existing.authorization !== next.authorization
      || existing.scheduling !== next.scheduling;

    // Restrictive transitions fence the WorkstationDO first. If the registry
    // write then fails, the device is over-blocked rather than over-authorized.
    if (executionChanged && !isRoutableDevice(next)) {
      if (!(await this.projectExecutionFence(next))) {
        return json({ ok: false, code: "execution_fence_unavailable", retryable: true }, 503);
      }
    }

    await this.state.storage.put(DEVICE_PREFIX + deviceId, next);
    this.noteDevicesChanged([[deviceId, next]]);

    // Routable writes always refresh the local fence after the registry write.
    // This makes a widening transition retry-convergent: if the first attempt
    // persisted Registry state but its projection failed, the second identical
    // PUT still re-opens the Workstation fence instead of incorrectly treating
    // the desired state as already converged. Rename-only PUTs also refresh the
    // non-authoritative display snapshot at negligible control-plane frequency.
    if (isRoutableDevice(next)) {
      if (!(await this.projectExecutionFence(next))) {
        return json({ ok: false, code: "execution_fence_unavailable", retryable: true }, 503);
      }
    }
    return json({ ok: true, device: next });
  }

  private async createPairing(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request" }, 400);
    const ttlMs = normalizePairingTtlMs(body.ttl_seconds);
    if (ttlMs === null) return json({ ok: false, code: "invalid_pairing_ttl" }, 400);
    const name = normalizeOptionalName(body.name);
    if (body.name !== undefined && name === null) return json({ ok: false, code: "invalid_device_name" }, 400);
    const workerContext = typeof body.worker_context === "string" && body.worker_context.length > 0 && body.worker_context.length <= 256
      ? body.worker_context
      : null;
    if (workerContext === null) return json({ ok: false, code: "bad_request" }, 400);
    if (body.require_empty_fleet === true) {
      // A terminal `revoked` row is audit history, not a live fleet: first-device
      // bootstrap compensations can leave one behind, and counting it would brick
      // first-fleet enrollment forever. `active`/`suspended` rows still refuse.
      const liveDevices = [...(await this.cachedDevices()).values()]
        .filter((device) => device.authorization !== "revoked");
      if (liveDevices.length > 0) return json({ ok: false, code: "first_fleet_not_empty" }, 409);
    }
    const recoverDeviceId = body.recover_device_id === undefined
      ? null
      : typeof body.recover_device_id === "string"
        ? normalizeDeviceId(body.recover_device_id)
        : null;
    if (body.recover_device_id !== undefined && (recoverDeviceId === null || recoverDeviceId !== body.recover_device_id)) {
      return json({ ok: false, code: "invalid_recovery_device_id" }, 400);
    }
    if (recoverDeviceId !== null) {
      if (body.require_empty_fleet === true) return json({ ok: false, code: "recovery_pairing_conflict" }, 409);
      const target = await this.cachedDevice(recoverDeviceId);
      if (!target) return json({ ok: false, code: "device_not_found" }, 404);
      if (target.authorization === "revoked") return json({ ok: false, code: "device_revoked" }, 409);
      if (target.authorization !== "active") return json({ ok: false, code: "device_suspended" }, 409);
    }

    const pepper = getPairingPepper(this.env);
    if (pepper === null) return json({ ok: false, code: "pairing_unavailable" }, 503);

    const pairingId = newPairingId();
    const code = newPairingCode();
    const now = Date.now();
    const verifier = await pairingVerifier(pairingId, code, workerContext, pepper);
    const record: PairingRecord = {
      verifier_sha256: verifier,
      created_at_ms: now,
      expires_at_ms: now + ttlMs,
      attempts: 0,
      state: "pending",
      name,
      recover_device_id: recoverDeviceId,
    };

    // At most one active unconsumed pairing session per Worker: creating a new
    // session atomically invalidates (replaces) any prior one, so the owner
    // never has to wait out an abandoned session. The DO transaction is the
    // serialization point; a concurrent consume either sees the old or the new
    // record, never both.
    const stored = await this.state.storage.transaction(async (tx) => {
      const prior = await tx.list({ prefix: PAIRING_PREFIX });
      const priorKeys = [...prior.keys()];
      for (let i = 0; i < priorKeys.length; i += DO_STORAGE_DELETE_MAX_KEYS) {
        await tx.delete(priorKeys.slice(i, i + DO_STORAGE_DELETE_MAX_KEYS));
      }
      const key = await pairingStorageKey(pairingId);
      await tx.put(key, record);
      return key;
    });
    void stored;
    // Raw pairing_id and code are returned exactly once and never stored or logged.
    return json({ ok: true, pairing_id: pairingId, code, expires_at_ms: record.expires_at_ms });
  }

  private async consumePairing(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request" }, 400);
    if (!isPairingId(body.pairing_id) || !isPairingCode(body.code)) {
      return json({ ok: false, code: "invalid_pairing_request" }, 400);
    }
    const requestedName = normalizeOptionalName(body.name);
    if (body.name !== undefined && requestedName === null) return json({ ok: false, code: "invalid_device_name" }, 400);
    const workerContext = typeof body.worker_context === "string" && body.worker_context.length > 0 && body.worker_context.length <= 256
      ? body.worker_context
      : null;
    if (workerContext === null) return json({ ok: false, code: "bad_request" }, 400);

    const pepper = getPairingPepper(this.env);
    if (pepper === null) return json({ ok: false, code: "pairing_rejected" }, 401);

    const storageKey = await pairingStorageKey(body.pairing_id);
    const expectedVerifier = await pairingVerifier(body.pairing_id, body.code, workerContext, pepper);
    const now = Date.now();

    // The DO transaction is the authoritative serialization point: concurrent
    // consumes interleave only here, so exactly one ever sees the live record.
    const mutated: [string, DeviceRecord][] = [];
    const result = await this.state.storage.transaction(async (tx) => {
      const record = await tx.get<PairingRecord>(storageKey);
      if (!record) return { ok: false as const, code: "pairing_rejected" as const };
      if (record.state === "locked") return { ok: false as const, code: "pairing_rejected" as const };
      if (record.expires_at_ms <= now) {
        await tx.delete(storageKey);
        return { ok: false as const, code: "pairing_rejected" as const };
      }
      if (!constantTimeEqual(enc.encode(record.verifier_sha256), enc.encode(expectedVerifier))) {
        const attempts = record.attempts + 1;
        const locked = attempts >= MAX_PAIRING_ATTEMPTS;
        await tx.put(storageKey, { ...record, attempts, state: locked ? "locked" : record.state });
        return { ok: false as const, code: "pairing_rejected" as const };
      }

      const recoveryDeviceId = record.recover_device_id ?? null;
      if (recoveryDeviceId !== null) {
        const existing = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + recoveryDeviceId));
        if (!existing) return { ok: false as const, code: "device_not_found" as const };
        if (existing.authorization === "revoked") return { ok: false as const, code: "device_revoked" as const };
        if (existing.authorization !== "active") return { ok: false as const, code: "device_suspended" as const };
        const canonicalWorkstationId = existing.device_id;
        const canonicalIndexKey = WORKSTATION_PREFIX + canonicalWorkstationId;
        const canonicalIndexedDeviceId = await tx.get<string>(canonicalIndexKey);
        if (canonicalIndexedDeviceId && canonicalIndexedDeviceId !== existing.device_id) {
          return { ok: false as const, code: "registry_corrupt" as const };
        }
        const credentialId = newCredentialId();
        const deviceSecret = newDeviceSecret();
        const credential: DeviceCredentialRecord = {
          credential_id: credentialId,
          device_id: existing.device_id,
          workstation_id: canonicalWorkstationId,
          verifier_sha256: await sha256Hex(deviceSecret),
          created_at_ms: now,
        };
        const updated: DeviceRecord = {
          ...existing,
          workstation_id: canonicalWorkstationId,
          credential_id: credentialId,
          updated_at_ms: now,
        };
        await tx.delete(storageKey);
        if (existing.credential_id) await tx.delete(CREDENTIAL_PREFIX + existing.credential_id);
        await tx.put(DEVICE_PREFIX + existing.device_id, updated);
        mutated.push([existing.device_id, updated]);
        await tx.put(CREDENTIAL_PREFIX + credentialId, credential);
        await tx.put(canonicalIndexKey, existing.device_id);
        // Keep any legacy workstation index as a compatibility tombstone. It
        // resolves to this canonical device, whose device credential now makes
        // the old shared-secret path fail closed instead of auto-registering a
        // duplicate legacy device during a stale Link reconnect.
        return { ok: true as const, device_id: existing.device_id, credential_id: credentialId, device_secret: deviceSecret, recovered_existing: true as const };
      }

      const deviceId = newDeviceId(now);
      const credentialId = newCredentialId();
      const deviceSecret = newDeviceSecret();
      const device: DeviceRecord = {
        device_id: deviceId,
        workstation_id: deviceId,
        name: record.name ?? requestedName ?? deviceId,
        authorization: "active",
        scheduling: "enabled",
        credential_id: credentialId,
        enrolled_at_ms: now,
        updated_at_ms: now,
        revoked_at_ms: null,
      };
      const credential: DeviceCredentialRecord = {
        credential_id: credentialId,
        device_id: deviceId,
        workstation_id: deviceId,
        verifier_sha256: await sha256Hex(deviceSecret),
        created_at_ms: now,
      };
      await tx.delete(storageKey);
      await tx.put(DEVICE_PREFIX + deviceId, device);
      mutated.push([deviceId, device]);
      await tx.put(WORKSTATION_PREFIX + deviceId, deviceId);
      await tx.put(CREDENTIAL_PREFIX + credentialId, credential);
      return { ok: true as const, device_id: deviceId, credential_id: credentialId, device_secret: deviceSecret, recovered_existing: false as const };
    }).catch((err) => {
      this.noteDevicesRollback();
      throw err;
    });
    if (result.ok) this.noteDevicesChanged(mutated);

    if (!result.ok) return json(result, result.code === "pairing_rejected" ? 401 : 409);
    return json({
      ok: true,
      device_id: result.device_id,
      workstation_id: result.device_id,
      credential_id: result.credential_id,
      device_secret: result.device_secret,
      recovered_existing: result.recovered_existing,
    });
  }

  private async authenticateDevice(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body) || !isWorkstationId(body.workstation_id) || !isCredentialVerifier(body.credential_verifier_sha256)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const deviceId = await this.state.storage.get<string>(WORKSTATION_PREFIX + body.workstation_id);
    if (!deviceId) return json({ ok: false, code: "device_not_found" }, 401);
    const device = await this.cachedDevice(deviceId);
    if (!device) return json({ ok: false, code: "registry_corrupt" }, 409);
    if (device.authorization === "revoked") return json({ ok: false, code: "device_revoked" }, 403);
    if (device.authorization === "suspended") return json({ ok: false, code: "device_suspended" }, 403);
    if (!device.credential_id) return json({ ok: false, code: "device_credential_missing" }, 401);

    const credential = await this.state.storage.get<DeviceCredentialRecord>(CREDENTIAL_PREFIX + device.credential_id);
    if (!credential || credential.device_id !== device.device_id || credential.workstation_id !== device.workstation_id) {
      return json({ ok: false, code: "registry_corrupt" }, 409);
    }
    if (!constantTimeEqual(enc.encode(credential.verifier_sha256), enc.encode(body.credential_verifier_sha256))) {
      return json({ ok: false, code: "link_auth_failed" }, 401);
    }
    // Link authentication is a cheap, infrequent opportunity to seed/refresh
    // the execution fence. Failure is safe: canonical MCP routing will fall
    // back to DeviceRegistryDO until an authoritative bootstrap succeeds.
    await this.projectExecutionFence(device);
    return json({ ok: true, device_id: device.device_id, credential_id: credential.credential_id });
  }

  private async rebindDeviceCredential(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body) || typeof body.device_id !== "string" || !isCredentialVerifier(body.credential_verifier_sha256)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const deviceId = normalizeDeviceId(body.device_id);
    if (deviceId === null || deviceId !== body.device_id) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }
    const verifier = body.credential_verifier_sha256;
    const now = Date.now();
    const mutated: [string, DeviceRecord][] = [];
    const result = await this.state.storage.transaction(async (tx) => {
      const existing = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + deviceId));
      if (!existing) return { ok: false as const, code: "device_not_found" as const };
      if (existing.authorization === "revoked") return { ok: false as const, code: "device_revoked" as const };
      if (existing.authorization !== "active") return { ok: false as const, code: "device_suspended" as const };
      const canonicalWorkstationId = existing.device_id;
      const canonicalIndexKey = WORKSTATION_PREFIX + canonicalWorkstationId;
      const canonicalIndexedDeviceId = await tx.get<string>(canonicalIndexKey);
      if (canonicalIndexedDeviceId && canonicalIndexedDeviceId !== existing.device_id) {
        return { ok: false as const, code: "registry_corrupt" as const };
      }
      const credentialId = newCredentialId();
      const credential: DeviceCredentialRecord = {
        credential_id: credentialId,
        device_id: existing.device_id,
        workstation_id: canonicalWorkstationId,
        verifier_sha256: verifier,
        created_at_ms: now,
      };
      const updated: DeviceRecord = {
        ...existing,
        workstation_id: canonicalWorkstationId,
        credential_id: credentialId,
        updated_at_ms: now,
      };
      if (existing.credential_id) await tx.delete(CREDENTIAL_PREFIX + existing.credential_id);
      await tx.put(CREDENTIAL_PREFIX + credentialId, credential);
      await tx.put(DEVICE_PREFIX + existing.device_id, updated);
      mutated.push([existing.device_id, updated]);
      await tx.put(canonicalIndexKey, existing.device_id);
      return { ok: true as const, device_id: existing.device_id, credential_id: credentialId, updated_at_ms: now };
    }).catch((err) => {
      this.noteDevicesRollback();
      throw err;
    });
    if (result.ok) {
      this.noteDevicesChanged(mutated);
      const updated = await this.cachedDevice(deviceId);
      if (updated) await this.projectExecutionFence(updated);
    }
    return result.ok ? json(result) : json(result, result.code === "device_not_found" ? 404 : 409);
  }

  private async renameDevice(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body) || !isWorkstationId(body.workstation_id)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const name = normalizeOptionalName(body.name);
    if (name === null) return json({ ok: false, code: "invalid_device_name" }, 400);

    const deviceId = await this.state.storage.get<string>(WORKSTATION_PREFIX + body.workstation_id);
    if (!deviceId) return json({ ok: false, code: "device_not_found" }, 404);
    const existing = await this.cachedDevice(deviceId);
    if (!existing) return json({ ok: false, code: "registry_corrupt" }, 409);
    if (existing.authorization === "revoked") {
      return json({ ok: false, code: "device_revoked" }, 409);
    }
    if (existing.name === name) {
      return json({ ok: true, device_id: existing.device_id, name, updated_at_ms: existing.updated_at_ms, wrote_registry: false });
    }

    const renamed: DeviceRecord = {
      ...existing,
      name,
      aliases: [existing.name, ...(existing.aliases ?? [])]
        .filter((alias, index, aliases) => alias !== name && aliases.indexOf(alias) === index)
        .slice(0, 32),
      updated_at_ms: Date.now(),
    };
    await this.state.storage.put(DEVICE_PREFIX + deviceId, renamed);
    this.noteDevicesChanged([[deviceId, renamed]]);
    await this.projectExecutionFence(renamed);
    return json({ ok: true, device_id: renamed.device_id, name: renamed.name, updated_at_ms: renamed.updated_at_ms, wrote_registry: true });
  }

  private async revokeDevice(deviceId: string): Promise<Response> {
    const canonical = normalizeDeviceId(deviceId);
    if (!canonical) return json({ ok: false, code: "invalid_device_id" }, 400);
    const existing = await this.cachedDevice(canonical);
    if (!existing) return json({ ok: false, code: "device_not_found" }, 404);

    const now = Date.now();
    const alreadyRevoked = existing.authorization === "revoked";
    const revoked: DeviceRecord = alreadyRevoked
      ? existing
      : {
          ...existing,
          authorization: "revoked",
          revoked_at_ms: existing.revoked_at_ms ?? now,
          updated_at_ms: Math.max(now, existing.updated_at_ms + 1),
        };

    // Fast canonical routing no longer consults DeviceRegistryDO. Fence the
    // target WorkstationDO *before* committing the registry revocation so there
    // is never a registry-write -> kill-switch gap where a fast route can still
    // execute. A projection failure leaves the old state untouched and is safe
    // to retry.
    if (!(await this.projectExecutionFence(revoked))) {
      return json(
        { ok: false, code: "execution_fence_unavailable", retryable: true, device_id: canonical, revoked: alreadyRevoked },
        503,
      );
    }

    let wroteRegistry = false;
    if (!alreadyRevoked) {
      await this.state.storage.put(DEVICE_PREFIX + canonical, revoked);
      this.noteDevicesChanged([[canonical, revoked]]);
      wroteRegistry = true;
    }

    // Kill switch: close the live Link and persist the historical revoke
    // tombstone. Even if teardown persistence fails, the execution fence above
    // and registry state both already deny new canonical and directory routes.
    const workstationId = existing.workstation_id;
    let teardownOk = false;
    try {
      if (this.env.WORKSTATION_DO) {
        const stub = this.env.WORKSTATION_DO.get(this.env.WORKSTATION_DO.idFromName(workstationId));
        const response = await stub.fetch(new Request("https://do.internal/internal/revoke", { method: "POST" }));
        teardownOk = response.ok;
      }
    } catch {
      teardownOk = false;
    }

    if (!teardownOk) {
      return json(
        { ok: false, code: "revoke_teardown_failed", retryable: true, device_id: canonical, revoked: true },
        503,
      );
    }
    return json({
      ok: true,
      device_id: canonical,
      revoked: true,
      revoked_at_ms: revoked.revoked_at_ms ?? now,
      wrote_registry: wroteRegistry,
    });
  }

  private async ensureLegacyDevice(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body) || !isWorkstationId(body.workstation_id)) {
      return json({ ok: false, code: "invalid_workstation_id" }, 400);
    }
    const workstationId = body.workstation_id;
    const requestedName = typeof body.name === "string" ? body.name.trim() : "";
    const name = requestedName.length > 0 && requestedName.length <= 128 ? requestedName : workstationId;
    const now = Date.now();

    const mutated: [string, DeviceRecord][] = [];
    const result = await this.state.storage.transaction(async (tx) => {
      const indexKey = WORKSTATION_PREFIX + workstationId;
      const existingId = await tx.get<string>(indexKey);
      if (existingId) {
        const existing = await tx.get<DeviceRecord>(DEVICE_PREFIX + existingId);
        const parsed = parseDeviceRecord(existing);
        if (!parsed) return { ok: false as const, code: "registry_corrupt" };
        return { ok: true as const, created: false, device: parsed };
      }

      const deviceId = newDeviceId(now);
      const device: DeviceRecord = {
        device_id: deviceId,
        workstation_id: workstationId,
        name,
        authorization: "active",
        scheduling: "enabled",
        credential_id: null,
        enrolled_at_ms: now,
        updated_at_ms: now,
        revoked_at_ms: null,
      };
      await tx.put(DEVICE_PREFIX + deviceId, device);
      mutated.push([deviceId, device]);
      await tx.put(indexKey, deviceId);
      return { ok: true as const, created: true, device };
    }).catch((err) => {
      this.noteDevicesRollback();
      throw err;
    });
    if (result.ok) this.noteDevicesChanged(mutated);

    return result.ok ? json(result) : json(result, 409);
  }

  private async fleetControl(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request", retryable: false }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request", retryable: false }, 400);
    for (const key of Object.keys(body)) {
      if (key !== "method" && key !== "params" && key !== "authority" && key !== "now_ms") {
        return json({ ok: false, code: "bad_request", retryable: false }, 400);
      }
    }
    const method = typeof body.method === "string" ? body.method : "";
    const params = isRecord(body.params) ? body.params : null;
    const rawAuthority = isRecord(body.authority) ? body.authority : null;
    if (rawAuthority) {
      for (const key of Object.keys(rawAuthority)) {
        if (key !== "principal" && key !== "can_force_takeover") {
          return json({ ok: false, code: "bad_request", retryable: false }, 400);
        }
      }
    }
    const authority: FleetControllerAuthority | null = rawAuthority
      && typeof rawAuthority.principal === "string"
      && typeof rawAuthority.can_force_takeover === "boolean"
      ? { principal: rawAuthority.principal, can_force_takeover: rawAuthority.can_force_takeover }
      : null;
    if (!isFleetControlMethod(method) || !authority || !params) {
      return json({ ok: false, code: "bad_request", retryable: false }, 400);
    }
    const nowMs = typeof body.now_ms === "number" && Number.isSafeInteger(body.now_ms) && body.now_ms >= 0
      ? body.now_ms
      : Date.now();
    const result = await executeFleetControl(this.state.storage, method, params, authority, nowMs);
    return json(result, result.ok ? 200 : 409);
  }
}

function normalizePairingTtlMs(value: unknown): number | null {
  if (value === undefined) return DEFAULT_PAIRING_TTL_MS;
  if (typeof value !== "number" || !Number.isSafeInteger(value)) return null;
  const ttlMs = value * 1000;
  return ttlMs >= MIN_PAIRING_TTL_MS && ttlMs <= MAX_PAIRING_TTL_MS ? ttlMs : null;
}

function normalizeOptionalName(value: unknown): string | null {
  if (value === undefined || value === null) return null;
  if (typeof value !== "string") return null;
  const name = value.trim();
  return name.length > 0 && name.length <= 128 ? name : null;
}
