import type { Env } from "./env.js";
import { constantTimeEqual, ED25519_AUTH_SCHEME, isChallengeId } from "./auth.js";
import {
  isCredentialVerifier,
  isPairingCode,
  isPairingId,
  newCredentialId,
  newDeviceSecret,
  newPairingCode,
  newPairingId,
  randomHex,
  sha256Hex,
} from "./device-crypto.js";
import {
  base64urlEncode,
  buildDeviceAuthSigningInput,
  buildDirectPairPopSigningInput,
  ed25519PublicKeyFingerprint,
  EMPTY_BODY_SHA256,
  parseEd25519PublicKeyStrict,
  parseEd25519SignatureStrict,
  verifyEd25519Strict,
  type DeviceAuthChallengePurpose,
} from "./device-ed25519.js";
import {
  classifyDeviceAuthBinding,
  executionFenceForDevice,
  isRoutableDevice,
  isWorkstationId,
  newDeviceId,
  normalizeDeviceId,
  validateDeviceRecord,
  type DeviceAuthMethod,
  type DeviceRecord,
} from "./device-model.js";
import {
  DEFAULT_DIRECT_TOKEN_TTL_MS,
  DEFAULT_TAILNET_BINDING_TTL_MS,
  DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
  DIRECT_TOKEN_CLOCK_SKEW_MS,
  MAX_DIRECT_TOKEN_TTL_MS,
  MAX_REVOKED_CALLER_DEVICE_IDS,
  MAX_REVOKED_TOKEN_DIGESTS,
  MAX_TAILNET_BINDING_TTL_MS,
  MIN_DIRECT_TOKEN_TTL_MS,
  MIN_TAILNET_BINDING_TTL_MS,
  isTailnetIpv4,
  isValidTailnetIdentifier,
  isValidTailnetPort,
  newDirectTokenId,
} from "./direct-token-crypto.js";
import { executeFleetControl, isFleetControlMethod, type FleetControllerAuthority } from "./fleet-control.js";
import {
  STATELESS_CHALLENGE_FUTURE_SKEW_MS,
  deriveStatelessChallengeNonce,
  isStatelessChallengeId,
  parseStatelessChallengeId,
} from "./stateless-challenge.js";

const DEVICE_PREFIX = "device:";
const WORKSTATION_PREFIX = "workstation:";
const PAIRING_PREFIX = "pairing:";
const CREDENTIAL_PREFIX = "credential:";
const CHALLENGE_PREFIX = "challenge:";
const USED_CHALLENGE_PREFIX = "used_challenge:";
const MAX_MEMORY_STATELESS_CHALLENGES = 2048;
const SECURITY_ALERTS_KEY = "security_alerts:v1";
const TAILNET_PREFIX = "tailnet:";
const DIRECT_TOKEN_PREFIX = "dtok:";
const UPGRADE_BRIDGE_CAS_PREFIX = "bridge_cas:";
const DIRECT_REVOCATION_SEQ_KEY = "direct_revocation_seq";
const DEFAULT_PAIRING_TTL_MS = 10 * 60 * 1000;
const MIN_PAIRING_TTL_MS = 60 * 1000;
const MAX_PAIRING_TTL_MS = 10 * 60 * 1000;
const DEFAULT_CHALLENGE_TTL_MS = 60 * 1000;
const MIN_CHALLENGE_TTL_MS = 15 * 1000;
const MAX_CHALLENGE_TTL_MS = 120 * 1000;
const MAX_CHALLENGES_PER_WORKSTATION = 8;
const MAX_TOTAL_ACTIVE_CHALLENGES = 256;
const MAX_SECURITY_ALERTS = 64;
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
  transport_policy?: "any" | "direct_only";
  bound_host?: string | null;
}

interface AuthChallengeRecord {
  challenge_id_sha256: string;
  nonce: string;
  workstation_id: string;
  bound_host: string;
  purpose: DeviceAuthChallengePurpose;
  issued_at_ms: number;
  expires_at_ms: number;
}

export interface SecurityAlertRecord {
  id: string;
  kind: "self_claim_key_conflict";
  device_id: string;
  workstation_id: string;
  existing_key_fingerprint: string | null;
  attempted_key_fingerprint: string;
  request_host: string;
  observed_at_ms: number;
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

export interface DeviceTailnetBinding {
  device_id: string;
  node_stable_id: string;
  user_id: string;
  endpoint_ip: string | null;
  endpoint_port: number | null;
  runtime_generation: string | null;
  instance: string | null;
  published_at_ms: number;
  expires_at_ms: number | null;
}

/**
 * Snapshot-resistant direct token record: keyed by `dtok:<sha256(jti)>`, never
 * stores the raw `jti`, signed token string, or Ed25519 private key.
 */
interface DirectTokenRecord {
  jti_sha256: string;
  caller_device_id: string;
  target_device_id: string;
  iat_ms: number;
  exp_ms: number;
  revoked_at_ms: number | null;
}

interface UpgradeBridgeCasRecord {
  device_id: string;
  attempt_id_sha256: string;
  epoch: number;
  pair_digest: string;
  state: "granted" | "completed";
  serial: number;
  consumed_at_ms: number;
  completed_at_ms: number | null;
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
  /** In-memory observation of recent auth method per device (0 DO writes on bearer path). */
  private readonly lastAuthObserved = new Map<string, { method: DeviceAuthMethod; at_ms: number }>();
  /** Bounded in-memory replay cache for stateless HMAC challenges. */
  private readonly consumedStatelessChallenges = new Map<string, number>();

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
    if (request.method === "GET" && url.pathname === "/internal/devices/auth-audit") {
      return this.getAuthAudit();
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/challenges") {
      return this.issueAuthChallenge(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/self-claim") {
      return this.selfClaimPublicKey(request);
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
    if (request.method === "POST" && url.pathname === "/internal/devices/tailnet-binding") {
      return this.upsertTailnetBinding(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/tailnet-binding-authenticated") {
      return this.upsertTailnetBindingAuthenticated(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/direct-tokens/issue") {
      return this.issueDirectToken(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/direct-tokens/revoke") {
      return this.revokeDirectTokens(request);
    }
    if (request.method === "GET" && url.pathname === "/internal/devices/direct-tokens/sync") {
      return this.syncDirectTokens(url);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/direct-tokens/sync-authenticated") {
      return this.syncDirectTokensAuthenticated(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/devices/upgrade-bridge/consume") {
      return this.consumeUpgradeBridge(request);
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
    if (existing?.public_key_b64u) {
      if (parsed.public_key_b64u !== undefined && parsed.public_key_b64u !== existing.public_key_b64u) {
        return json({ ok: false, code: "public_key_immutable_via_put" }, 409);
      }
    }

    // Registry time is the monotonic projection revision. Never trust a caller
    // supplied timestamp to order cross-DO execution-state transitions.
    // Preserve unknown fields and any previously bound Ed25519 public key.
    const next: DeviceRecord = {
      ...(existing ?? {}),
      ...parsed,
      ...(existing?.public_key_b64u && parsed.public_key_b64u === undefined
        ? {
            public_key_b64u: existing.public_key_b64u,
            ...(existing.public_key_alg ? { public_key_alg: existing.public_key_alg } : {}),
            ...(existing.public_key_fingerprint ? { public_key_fingerprint: existing.public_key_fingerprint } : {}),
            ...(existing.public_key_bound_at_ms !== undefined ? { public_key_bound_at_ms: existing.public_key_bound_at_ms } : {}),
          }
        : {}),
      ...(existing?.last_auth_method && parsed.last_auth_method === undefined
        ? {
            last_auth_method: existing.last_auth_method,
            ...(existing.last_auth_at_ms !== undefined ? { last_auth_at_ms: existing.last_auth_at_ms } : {}),
          }
        : {}),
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

    const newlySuspended = existing !== null && existing.authorization !== "suspended" && next.authorization === "suspended";
    if (newlySuspended) {
      await this.state.storage.transaction(async (tx) => {
        await tx.put(DEVICE_PREFIX + deviceId, next);
        const currentSeq = normalizeSeq(await tx.get<number>(DIRECT_REVOCATION_SEQ_KEY));
        await tx.put(DIRECT_REVOCATION_SEQ_KEY, currentSeq + 1);
      }).catch((err) => {
        this.noteDevicesRollback();
        throw err;
      });
    } else {
      await this.state.storage.put(DEVICE_PREFIX + deviceId, next);
    }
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
    const transportPolicy = body.transport_policy === undefined ? "any" : body.transport_policy;
    if (transportPolicy !== "any" && transportPolicy !== "direct_only") {
      return json({ ok: false, code: "invalid_transport_policy" }, 400);
    }
    const boundHost = body.bound_host === undefined
      ? null
      : typeof body.bound_host === "string" && body.bound_host.trim().length > 0 && body.bound_host.trim().length <= 253
        ? body.bound_host.trim().toLowerCase()
        : null;
    if (transportPolicy === "direct_only" && boundHost === null) {
      return json({ ok: false, code: "bad_request" }, 400);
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
      transport_policy: transportPolicy,
      bound_host: boundHost,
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
    return json({
      ok: true,
      pairing_id: pairingId,
      code,
      expires_at_ms: record.expires_at_ms,
      transport_policy: transportPolicy,
    });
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

    const viaRelay = body.via_relay === true;
    const enforceDirectOnly = body.enforce_direct_only === true;
    const requestHost = typeof body.request_host === "string" ? body.request_host.trim().toLowerCase() : null;
    const rawPublicKey = body.public_key;
    const rawPublicKeyProof = body.public_key_proof;
    if (viaRelay && (rawPublicKey !== undefined || rawPublicKeyProof !== undefined)) {
      return json({ ok: false, code: "direct_only_pairing_required", fallback_allowed: false }, 403);
    }

    const storageKey = await pairingStorageKey(body.pairing_id);
    const expectedVerifier = await pairingVerifier(body.pairing_id, body.code, workerContext, pepper);
    const now = Date.now();

    // The DO transaction is the authoritative serialization point: concurrent
    // consumes interleave only here, so exactly one ever sees the live record.
    const mutated: [string, DeviceRecord][] = [];
    let fenceRefreshDevice: DeviceRecord | null = null;
    const result = await this.state.storage.transaction(async (tx) => {
      const record = await tx.get<PairingRecord>(storageKey);
      if (!record) return { ok: false as const, status: 401, code: "pairing_rejected" as const };
      if (record.state === "locked") return { ok: false as const, status: 401, code: "pairing_rejected" as const };
      if (record.expires_at_ms <= now) {
        await tx.delete(storageKey);
        return { ok: false as const, status: 401, code: "pairing_rejected" as const };
      }
      if (!constantTimeEqual(enc.encode(record.verifier_sha256), enc.encode(expectedVerifier))) {
        const attempts = record.attempts + 1;
        const locked = attempts >= MAX_PAIRING_ATTEMPTS;
        await tx.put(storageKey, { ...record, attempts, state: locked ? "locked" : record.state });
        return { ok: false as const, status: 401, code: "pairing_rejected" as const };
      }

      const policy = record.transport_policy ?? "any";
      const recoveryDeviceId = record.recover_device_id ?? null;

      if (enforceDirectOnly && policy !== "direct_only") {
        return {
          ok: false as const,
          status: 403,
          code: "direct_only_pairing_required" as const,
          fallback_allowed: false as const,
        };
      }

      if (policy === "direct_only") {
        if (viaRelay) {
          return { ok: false as const, status: 403, code: "direct_only_pairing_required" as const, fallback_allowed: false as const };
        }
        if (record.bound_host && requestHost !== record.bound_host) {
          return { ok: false as const, status: 403, code: "direct_only_host_mismatch" as const, fallback_allowed: false as const };
        }
        if (rawPublicKey === undefined || rawPublicKeyProof === undefined) {
          return { ok: false as const, status: 400, code: "direct_only_public_key_required" as const, fallback_allowed: false as const };
        }
        const pubBytes = parseEd25519PublicKeyStrict(rawPublicKey);
        const sigBytes = parseEd25519SignatureStrict(rawPublicKeyProof);
        if (!pubBytes || !sigBytes) {
          return { ok: false as const, status: 401, code: "invalid_public_key_proof" as const, fallback_allowed: false as const };
        }
        const canonicalPubB64u = base64urlEncode(pubBytes);
        const popInput = buildDirectPairPopSigningInput({
          host: record.bound_host ?? requestHost ?? "",
          workerContext,
          pairingId: body.pairing_id as string,
          publicKeyB64u: canonicalPubB64u,
        });
        if (!(await verifyEd25519Strict(pubBytes, sigBytes, popInput))) {
          return { ok: false as const, status: 401, code: "invalid_public_key_proof" as const, fallback_allowed: false as const };
        }
        const pubFingerprint = await ed25519PublicKeyFingerprint(pubBytes);

        if (recoveryDeviceId !== null) {
          const existing = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + recoveryDeviceId));
          if (!existing) return { ok: false as const, status: 409, code: "device_not_found" as const };
          if (existing.authorization === "revoked") return { ok: false as const, status: 409, code: "device_revoked" as const };
          if (existing.authorization !== "active") return { ok: false as const, status: 409, code: "device_suspended" as const };
          const canonicalWorkstationId = existing.device_id;
          const canonicalIndexKey = WORKSTATION_PREFIX + canonicalWorkstationId;
          const canonicalIndexedDeviceId = await tx.get<string>(canonicalIndexKey);
          if (canonicalIndexedDeviceId && canonicalIndexedDeviceId !== existing.device_id) {
            return { ok: false as const, status: 409, code: "registry_corrupt" as const };
          }
          // BLOCKER-1: force-delete old bearer credential and set credential_id = null,
          // while preserving legacy workstation index tombstone.
          if (existing.credential_id) {
            await tx.delete(CREDENTIAL_PREFIX + existing.credential_id);
          }
          const updated: DeviceRecord = {
            ...existing,
            workstation_id: canonicalWorkstationId,
            credential_id: null,
            public_key_b64u: canonicalPubB64u,
            public_key_alg: "ed25519",
            public_key_fingerprint: pubFingerprint,
            public_key_bound_at_ms: now,
            updated_at_ms: Math.max(now, existing.updated_at_ms + 1),
          };
          await tx.delete(storageKey);
          await tx.put(DEVICE_PREFIX + existing.device_id, updated);
          mutated.push([existing.device_id, updated]);
          await tx.put(canonicalIndexKey, existing.device_id);
          fenceRefreshDevice = updated;
          return {
            ok: true as const,
            device_id: existing.device_id,
            workstation_id: canonicalWorkstationId,
            credential_id: null,
            public_key_bound: true as const,
            public_key_fingerprint: pubFingerprint,
            auth_mode: "ed25519" as const,
            transport_policy: "direct_only" as const,
            recovered_existing: true as const,
          };
        }

        const deviceId = newDeviceId(now);
        const device: DeviceRecord = {
          device_id: deviceId,
          workstation_id: deviceId,
          name: record.name ?? requestedName ?? deviceId,
          authorization: "active",
          scheduling: "enabled",
          credential_id: null,
          enrolled_at_ms: now,
          updated_at_ms: now,
          revoked_at_ms: null,
          public_key_b64u: canonicalPubB64u,
          public_key_alg: "ed25519",
          public_key_fingerprint: pubFingerprint,
          public_key_bound_at_ms: now,
        };
        await tx.delete(storageKey);
        await tx.put(DEVICE_PREFIX + deviceId, device);
        mutated.push([deviceId, device]);
        await tx.put(WORKSTATION_PREFIX + deviceId, deviceId);
        return {
          ok: true as const,
          device_id: deviceId,
          workstation_id: deviceId,
          credential_id: null,
          public_key_bound: true as const,
          public_key_fingerprint: pubFingerprint,
          auth_mode: "ed25519" as const,
          transport_policy: "direct_only" as const,
          recovered_existing: false as const,
        };
      }

      if (recoveryDeviceId !== null) {
        const existing = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + recoveryDeviceId));
        if (!existing) return { ok: false as const, status: 409, code: "device_not_found" as const };
        if (existing.authorization === "revoked") return { ok: false as const, status: 409, code: "device_revoked" as const };
        if (existing.authorization !== "active") return { ok: false as const, status: 409, code: "device_suspended" as const };
        const canonicalWorkstationId = existing.device_id;
        const canonicalIndexKey = WORKSTATION_PREFIX + canonicalWorkstationId;
        const canonicalIndexedDeviceId = await tx.get<string>(canonicalIndexKey);
        if (canonicalIndexedDeviceId && canonicalIndexedDeviceId !== existing.device_id) {
          return { ok: false as const, status: 409, code: "registry_corrupt" as const };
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
        return { ok: true as const, device_id: existing.device_id, workstation_id: existing.device_id, credential_id: credentialId, device_secret: deviceSecret, recovered_existing: true as const };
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
      return { ok: true as const, device_id: deviceId, workstation_id: deviceId, credential_id: credentialId, device_secret: deviceSecret, recovered_existing: false as const };
    }).catch((err) => {
      this.noteDevicesRollback();
      throw err;
    });
    if (result.ok) this.noteDevicesChanged(mutated);
    if (fenceRefreshDevice) {
      await this.projectExecutionFence(fenceRefreshDevice);
    }

    if (!result.ok) {
      const { status, ...payload } = result;
      return json(payload, status);
    }
    return json(result);
  }

  private pruneConsumedStatelessChallenges(now: number): void {
    for (const [id, expiresAtMs] of this.consumedStatelessChallenges) {
      if (expiresAtMs <= now) {
        this.consumedStatelessChallenges.delete(id);
      }
    }
    while (this.consumedStatelessChallenges.size > MAX_MEMORY_STATELESS_CHALLENGES) {
      const oldest = this.consumedStatelessChallenges.keys().next().value;
      if (oldest === undefined) break;
      this.consumedStatelessChallenges.delete(oldest);
    }
  }

  private async authenticateDevice(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const outcome = await this.verifyDeviceAuthPayload(body);
    if (!outcome.ok) return json({ ok: false, code: outcome.code }, outcome.status);
    return json(outcome);
  }

  private async verifyDeviceAuthPayload(
    body: unknown,
    options?: {
      allowInactive?: boolean;
      replayMode?: "durable" | "memory";
      projectExecutionFence?: boolean;
    },
  ): Promise<
    | {
        ok: true;
        device_id: string;
        credential_id: string | null;
        auth_method: DeviceAuthMethod;
        authorization?: DeviceRecord["authorization"];
        matches_owner_workstation?: boolean;
      }
    | { ok: false; status: number; code: string }
  > {
    if (!isRecord(body) || !isWorkstationId(body.workstation_id)) {
      return { ok: false, status: 400, code: "bad_request" };
    }
    const allowInactive = options?.allowInactive ?? (body.allow_inactive === true);
    const replayMode = options?.replayMode === "memory" ? "memory" : "durable";
    const ownerWorkstationId = body.owner_workstation_id === undefined
      ? null
      : isWorkstationId(body.owner_workstation_id)
        ? body.owner_workstation_id
        : undefined;
    if (ownerWorkstationId === undefined) {
      return { ok: false, status: 400, code: "bad_request" };
    }

    if (body.auth_scheme === ED25519_AUTH_SCHEME) {
      const challengeId = body.challenge_id;
      const signatureB64u = body.signature_b64u;
      const requestHost = typeof body.request_host === "string" ? body.request_host.trim().toLowerCase() : "";
      const requestMethod = typeof body.request_method === "string" ? body.request_method.trim().toUpperCase() : "";
      const requestPath = typeof body.request_path === "string" ? body.request_path : "";
      const expectedPurpose = body.expected_purpose === "authenticate" || body.expected_purpose === "ws_link"
        ? body.expected_purpose
        : null;
      const bodySha256 = typeof body.body_sha256 === "string" && /^[0-9a-f]{64}$/i.test(body.body_sha256)
        ? body.body_sha256.toLowerCase()
        : EMPTY_BODY_SHA256;
      if (!isChallengeId(challengeId) || !requestHost || !requestMethod || !requestPath || !expectedPurpose) {
        return { ok: false, status: 400, code: "bad_request" };
      }
      const sigBytes = parseEd25519SignatureStrict(signatureB64u);
      const challengeIdSha256 = await sha256Hex(challengeId);
      const now = Date.now();
      const shouldProjectFence = expectedPurpose === "ws_link";

      if (isStatelessChallengeId(challengeId)) {
        if (expectedPurpose !== "authenticate") {
          return { ok: false, status: 401, code: "challenge_purpose_mismatch" };
        }
        if (typeof this.env.LINK_SHARED_SECRET !== "string" || this.env.LINK_SHARED_SECRET.length === 0) {
          return { ok: false, status: 401, code: "challenge_not_found" };
        }
        const parsedChallenge = parseStatelessChallengeId(challengeId);
        if (!parsedChallenge) {
          return { ok: false, status: 401, code: "challenge_not_found" };
        }
        if (parsedChallenge.issuedAtMs > now + STATELESS_CHALLENGE_FUTURE_SKEW_MS) {
          return { ok: false, status: 401, code: "challenge_not_found" };
        }
        if (parsedChallenge.expiresAtMs <= now) {
          return { ok: false, status: 401, code: "challenge_expired" };
        }
        if (this.consumedStatelessChallenges.has(challengeId)) {
          return { ok: false, status: 401, code: "challenge_not_found" };
        }
        const deviceId = await this.state.storage.get<string>(WORKSTATION_PREFIX + body.workstation_id);
        if (!deviceId) return { ok: false, status: 401, code: "device_not_found" };
        const device = await this.cachedDevice(deviceId);
        if (!device) return { ok: false, status: 409, code: "registry_corrupt" };
        if (!allowInactive) {
          if (device.authorization === "revoked") return { ok: false, status: 403, code: "device_revoked" };
          if (device.authorization === "suspended") return { ok: false, status: 403, code: "device_suspended" };
        }
        if (!device.public_key_b64u) {
          return { ok: false, status: 401, code: "device_public_key_missing" };
        }
        const pubBytes = parseEd25519PublicKeyStrict(device.public_key_b64u);
        if (!pubBytes || !sigBytes) {
          return { ok: false, status: 401, code: "link_auth_failed" };
        }
        const nonce = await deriveStatelessChallengeNonce(this.env.LINK_SHARED_SECRET, {
          challengeId,
          workstationId: body.workstation_id,
          boundHost: requestHost,
          purpose: "authenticate",
        });
        const signingInput = buildDeviceAuthSigningInput({
          purpose: expectedPurpose,
          host: requestHost,
          method: requestMethod,
          path: requestPath,
          workstationId: body.workstation_id,
          challengeId,
          nonce,
          bodySha256,
        });
        if (!(await verifyEd25519Strict(pubBytes, sigBytes, signingInput))) {
          return { ok: false, status: 401, code: "link_auth_failed" };
        }
        if (this.consumedStatelessChallenges.has(challengeId)) {
          return { ok: false, status: 401, code: "challenge_not_found" };
        }
        this.consumedStatelessChallenges.set(challengeId, parsedChallenge.expiresAtMs);
        this.pruneConsumedStatelessChallenges(now);

        if (replayMode === "durable") {
          const usedKey = USED_CHALLENGE_PREFIX + challengeIdSha256;
          const mutated: [string, DeviceRecord][] = [];
          const durableOutcome = await this.state.storage.transaction(async (tx) => {
            const alreadyUsed = await tx.get<number>(usedKey);
            if (alreadyUsed !== undefined) {
              return { ok: false as const, status: 401, code: "challenge_not_found" as const };
            }
            await tx.put(usedKey, parsedChallenge.expiresAtMs);
            const existingUsed = await tx.list<number>({ prefix: USED_CHALLENGE_PREFIX, limit: 32 });
            const expiredKeys: string[] = [];
            for (const [key, exp] of existingUsed) {
              if (key !== usedKey && (typeof exp !== "number" || exp <= now)) {
                expiredKeys.push(key);
              }
            }
            if (expiredKeys.length > 0) {
              await tx.delete(expiredKeys);
            }
            if (!allowInactive && device.last_auth_method !== "ed25519") {
              const updated: DeviceRecord = {
                ...device,
                last_auth_method: "ed25519",
                last_auth_at_ms: now,
              };
              await tx.put(DEVICE_PREFIX + device.device_id, updated);
              mutated.push([device.device_id, updated]);
            }
            return { ok: true as const };
          }).catch((err) => {
            this.noteDevicesRollback();
            throw err;
          });
          if (mutated.length > 0) this.noteDevicesChanged(mutated);
          if (!durableOutcome.ok) return durableOutcome;
        } else if (!allowInactive && device.last_auth_method !== "ed25519") {
          const updated: DeviceRecord = {
            ...device,
            last_auth_method: "ed25519",
            last_auth_at_ms: now,
          };
          await this.state.storage.put(DEVICE_PREFIX + device.device_id, updated);
          this.noteDevicesChanged([[device.device_id, updated]]);
        }

        const matchesOwnerWorkstation = ownerWorkstationId !== null
          ? (await this.state.storage.get<string>(WORKSTATION_PREFIX + ownerWorkstationId)) === device.device_id
          : undefined;
        this.lastAuthObserved.set(device.device_id, { method: "ed25519", at_ms: now });
        return {
          ok: true,
          device_id: device.device_id,
          credential_id: device.credential_id ?? null,
          auth_method: "ed25519",
          ...(allowInactive ? { authorization: device.authorization } : {}),
          ...(matchesOwnerWorkstation !== undefined ? { matches_owner_workstation: matchesOwnerWorkstation } : {}),
        };
      }

      const challengeKey = CHALLENGE_PREFIX + challengeIdSha256;
      const mutated: [string, DeviceRecord][] = [];
      let fenceDevice: DeviceRecord | null = null;

      const outcome = await this.state.storage.transaction(async (tx) => {
        const challenge = await tx.get<AuthChallengeRecord>(challengeKey);
        if (!challenge) {
          return { ok: false as const, status: 401, code: "challenge_not_found" as const };
        }
        // Single-use invariant: unconditionally delete before any further validation.
        await tx.delete(challengeKey);
        if (challenge.expires_at_ms <= now) {
          return { ok: false as const, status: 401, code: "challenge_expired" as const };
        }
        if (challenge.bound_host !== requestHost) {
          return { ok: false as const, status: 401, code: "challenge_host_mismatch" as const };
        }
        if (challenge.purpose !== expectedPurpose) {
          return { ok: false as const, status: 401, code: "challenge_purpose_mismatch" as const };
        }
        if (challenge.workstation_id !== body.workstation_id) {
          return { ok: false as const, status: 401, code: "challenge_workstation_mismatch" as const };
        }

        const deviceId = await tx.get<string>(WORKSTATION_PREFIX + (body.workstation_id as string));
        if (!deviceId) return { ok: false as const, status: 401, code: "device_not_found" as const };
        const device = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + deviceId));
        if (!device) return { ok: false as const, status: 409, code: "registry_corrupt" as const };
        if (!allowInactive) {
          if (device.authorization === "revoked") return { ok: false as const, status: 403, code: "device_revoked" as const };
          if (device.authorization === "suspended") return { ok: false as const, status: 403, code: "device_suspended" as const };
        }
        if (!device.public_key_b64u) {
          return { ok: false as const, status: 401, code: "device_public_key_missing" as const };
        }
        const pubBytes = parseEd25519PublicKeyStrict(device.public_key_b64u);
        if (!pubBytes || !sigBytes) {
          return { ok: false as const, status: 401, code: "link_auth_failed" as const };
        }
        const signingInput = buildDeviceAuthSigningInput({
          purpose: expectedPurpose,
          host: requestHost,
          method: requestMethod,
          path: requestPath,
          workstationId: body.workstation_id as string,
          challengeId,
          nonce: challenge.nonce,
          bodySha256,
        });
        if (!(await verifyEd25519Strict(pubBytes, sigBytes, signingInput))) {
          return { ok: false as const, status: 401, code: "link_auth_failed" as const };
        }

        if (!allowInactive && device.last_auth_method !== "ed25519") {
          const updated: DeviceRecord = {
            ...device,
            last_auth_method: "ed25519",
            last_auth_at_ms: now,
          };
          await tx.put(DEVICE_PREFIX + device.device_id, updated);
          mutated.push([device.device_id, updated]);
        }
        const matchesOwnerWorkstation = ownerWorkstationId !== null
          ? (await tx.get<string>(WORKSTATION_PREFIX + ownerWorkstationId)) === device.device_id
          : undefined;
        if (shouldProjectFence && device.authorization === "active") {
          fenceDevice = device;
        }
        this.lastAuthObserved.set(device.device_id, { method: "ed25519", at_ms: now });
        return {
          ok: true as const,
          device_id: device.device_id,
          credential_id: device.credential_id ?? null,
          auth_method: "ed25519" as const,
          ...(allowInactive ? { authorization: device.authorization } : {}),
          ...(matchesOwnerWorkstation !== undefined ? { matches_owner_workstation: matchesOwnerWorkstation } : {}),
        };
      }).catch((err) => {
        this.noteDevicesRollback();
        throw err;
      });
      if (mutated.length > 0) this.noteDevicesChanged(mutated);
      if (fenceDevice) await this.projectExecutionFence(fenceDevice);
      return outcome;
    }

    if (!isCredentialVerifier(body.credential_verifier_sha256)) {
      return { ok: false, status: 400, code: "bad_request" };
    }
    const deviceId = await this.state.storage.get<string>(WORKSTATION_PREFIX + body.workstation_id);
    if (!deviceId) return { ok: false, status: 401, code: "device_not_found" };
    const device = await this.cachedDevice(deviceId);
    if (!device) return { ok: false, status: 409, code: "registry_corrupt" };
    if (!allowInactive) {
      if (device.authorization === "revoked") return { ok: false, status: 403, code: "device_revoked" };
      if (device.authorization === "suspended") return { ok: false, status: 403, code: "device_suspended" };
    }
    if (!device.credential_id) {
      // BLOCKER-1: pure-pubkey devices MUST return non-legacy-eligible code so
      // LINK_SHARED_SECRET fallback can never be triggered.
      if (typeof device.public_key_b64u === "string" && device.public_key_b64u.length > 0) {
        return { ok: false, status: 401, code: "device_pubkey_only" };
      }
      return { ok: false, status: 401, code: "device_credential_missing" };
    }

    const credential = await this.state.storage.get<DeviceCredentialRecord>(CREDENTIAL_PREFIX + device.credential_id);
    if (!credential || credential.device_id !== device.device_id || credential.workstation_id !== device.workstation_id) {
      return { ok: false, status: 409, code: "registry_corrupt" };
    }
    if (!constantTimeEqual(enc.encode(credential.verifier_sha256), enc.encode(body.credential_verifier_sha256))) {
      return { ok: false, status: 401, code: "link_auth_failed" };
    }
    // Zero DO storage writes on bearer auth path: track in memory only.
    this.lastAuthObserved.set(device.device_id, { method: "bearer", at_ms: Date.now() });
    const matchesOwnerWorkstation = ownerWorkstationId !== null
      ? (await this.state.storage.get<string>(WORKSTATION_PREFIX + ownerWorkstationId)) === device.device_id
      : undefined;
    const shouldProjectFence = options?.projectExecutionFence ?? (body.project_execution_fence === true);
    if (shouldProjectFence && device.authorization === "active") {
      // Link authentication is a cheap, infrequent opportunity to seed/refresh
      // the execution fence. Failure is safe: canonical MCP routing will fall
      // back to DeviceRegistryDO until an authoritative bootstrap succeeds.
      await this.projectExecutionFence(device);
    }
    return {
      ok: true,
      device_id: device.device_id,
      credential_id: credential.credential_id,
      auth_method: "bearer",
      ...(allowInactive ? { authorization: device.authorization } : {}),
      ...(matchesOwnerWorkstation !== undefined ? { matches_owner_workstation: matchesOwnerWorkstation } : {}),
    };
  }

  private async issueAuthChallenge(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body) || !isWorkstationId(body.workstation_id)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const workstationId = body.workstation_id;
    const boundHost = typeof body.bound_host === "string" && body.bound_host.trim().length > 0 && body.bound_host.trim().length <= 253
      ? body.bound_host.trim().toLowerCase()
      : null;
    const purpose = body.purpose === undefined ? "authenticate" : body.purpose;
    if (purpose !== "authenticate" && purpose !== "ws_link" && purpose !== "self_claim") {
      return json({ ok: false, code: "invalid_challenge_purpose" }, 400);
    }
    const ttlMs = normalizeBoundedTtlMs(
      body.ttl_seconds,
      DEFAULT_CHALLENGE_TTL_MS,
      MIN_CHALLENGE_TTL_MS,
      MAX_CHALLENGE_TTL_MS,
    );
    if (boundHost === null || ttlMs === null) {
      return json({ ok: false, code: "bad_request" }, 400);
    }

    const now = Date.now();
    // Reserve leading byte 0x53 ('S') for stateless HMAC challenges so DO-stored
    // and stateless challenge IDs occupy disjoint namespaces.
    const rawHex = randomHex(16);
    const challengeId = `chl_${rawHex.startsWith("53") ? `52${rawHex.slice(2)}` : rawHex}`;
    const nonceBytes = new Uint8Array(32);
    crypto.getRandomValues(nonceBytes);
    const nonce = base64urlEncode(nonceBytes);
    const expiresAtMs = now + ttlMs;

    // BLOCKER-3: read-only check before persisting. Unregistered workstation IDs
    // receive an identically shaped synthetic challenge with 0 DO writes and
    // consume zero quota (prevents unauthenticated 256-entry DoS while preserving
    // zero-enumeration).
    const existingDeviceId = await this.state.storage.get<string>(WORKSTATION_PREFIX + workstationId);
    const existingDevice = existingDeviceId ? await this.cachedDevice(existingDeviceId) : null;
    if (!existingDeviceId || !existingDevice) {
      return json({
        ok: true,
        challenge_id: challengeId,
        nonce,
        workstation_id: workstationId,
        host: boundHost,
        purpose,
        issued_at_ms: now,
        expires_at_ms: expiresAtMs,
      });
    }

    const challengeIdSha256 = await sha256Hex(challengeId);
    const record: AuthChallengeRecord = {
      challenge_id_sha256: challengeIdSha256,
      nonce,
      workstation_id: workstationId,
      bound_host: boundHost,
      purpose,
      issued_at_ms: now,
      expires_at_ms: expiresAtMs,
    };

    const stored = await this.state.storage.transaction(async (tx) => {
      const existing = await tx.list<AuthChallengeRecord>({ prefix: CHALLENGE_PREFIX });
      const expiredKeys: string[] = [];
      const activeForWs: Array<{ key: string; issued_at_ms: number }> = [];
      let activeTotal = 0;

      for (const [key, item] of existing) {
        if (!item || typeof item.expires_at_ms !== "number" || item.expires_at_ms <= now) {
          expiredKeys.push(key);
          continue;
        }
        activeTotal += 1;
        if (item.workstation_id === workstationId) {
          activeForWs.push({ key, issued_at_ms: item.issued_at_ms ?? 0 });
        }
      }

      if (activeForWs.length >= MAX_CHALLENGES_PER_WORKSTATION) {
        activeForWs.sort((a, b) => a.issued_at_ms - b.issued_at_ms);
        const evictCount = activeForWs.length - MAX_CHALLENGES_PER_WORKSTATION + 1;
        for (let i = 0; i < evictCount; i += 1) {
          expiredKeys.push(activeForWs[i].key);
          activeTotal = Math.max(0, activeTotal - 1);
        }
      }

      for (let i = 0; i < expiredKeys.length; i += DO_STORAGE_DELETE_MAX_KEYS) {
        await tx.delete(expiredKeys.slice(i, i + DO_STORAGE_DELETE_MAX_KEYS));
      }

      if (activeTotal >= MAX_TOTAL_ACTIVE_CHALLENGES) {
        return { ok: false as const, code: "challenge_capacity_exceeded" as const };
      }

      await tx.put(CHALLENGE_PREFIX + challengeIdSha256, record);
      return { ok: true as const };
    });

    if (!stored.ok) {
      return json({ ok: false, code: stored.code }, 429);
    }

    return json({
      ok: true,
      challenge_id: challengeId,
      nonce,
      workstation_id: workstationId,
      host: boundHost,
      purpose,
      issued_at_ms: now,
      expires_at_ms: expiresAtMs,
    });
  }

  private async selfClaimPublicKey(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (
      !isRecord(body) ||
      !isWorkstationId(body.workstation_id) ||
      !isCredentialVerifier(body.credential_verifier_sha256) ||
      !isChallengeId(body.challenge_id) ||
      typeof body.request_host !== "string" ||
      typeof body.request_path !== "string" ||
      typeof body.body_sha256 !== "string" ||
      !/^[0-9a-f]{64}$/i.test(body.body_sha256)
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }

    const workstationId = body.workstation_id;
    const requestHost = body.request_host.trim().toLowerCase();
    const requestPath = body.request_path;
    const bodySha256 = body.body_sha256.toLowerCase();
    const challengeId = body.challenge_id;
    const pubBytes = parseEd25519PublicKeyStrict(body.public_key);
    const sigBytes = parseEd25519SignatureStrict(body.signature_b64u);
    if (!pubBytes || !sigBytes) {
      return json({ ok: false, code: "invalid_public_key_or_signature" }, 400);
    }
    const canonicalPubB64u = base64urlEncode(pubBytes);
    const attemptedFingerprint = await ed25519PublicKeyFingerprint(pubBytes);
    const challengeKey = CHALLENGE_PREFIX + await sha256Hex(challengeId);
    const now = Date.now();
    const mutated: [string, DeviceRecord][] = [];

    const outcome = await this.state.storage.transaction(async (tx) => {
      const challenge = await tx.get<AuthChallengeRecord>(challengeKey);
      if (!challenge) {
        return { ok: false as const, status: 401, code: "challenge_not_found" as const };
      }
      await tx.delete(challengeKey);
      if (challenge.expires_at_ms <= now) {
        return { ok: false as const, status: 401, code: "challenge_expired" as const };
      }
      if (challenge.bound_host !== requestHost) {
        return { ok: false as const, status: 401, code: "challenge_host_mismatch" as const };
      }
      if (challenge.purpose !== "self_claim") {
        return { ok: false as const, status: 401, code: "challenge_purpose_mismatch" as const };
      }
      if (challenge.workstation_id !== workstationId) {
        return { ok: false as const, status: 401, code: "challenge_workstation_mismatch" as const };
      }

      const deviceId = await tx.get<string>(WORKSTATION_PREFIX + workstationId);
      if (!deviceId) return { ok: false as const, status: 401, code: "device_not_found" as const };
      const device = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + deviceId));
      if (!device) return { ok: false as const, status: 409, code: "registry_corrupt" as const };
      if (device.authorization === "revoked") return { ok: false as const, status: 403, code: "device_revoked" as const };
      if (device.authorization === "suspended") return { ok: false as const, status: 403, code: "device_suspended" as const };

      if (!device.credential_id) {
        if (typeof device.public_key_b64u === "string" && device.public_key_b64u.length > 0) {
          return { ok: false as const, status: 401, code: "device_pubkey_only" as const };
        }
        return { ok: false as const, status: 401, code: "device_credential_missing" as const };
      }
      const credential = await tx.get<DeviceCredentialRecord>(CREDENTIAL_PREFIX + device.credential_id);
      if (!credential || credential.device_id !== device.device_id || credential.workstation_id !== device.workstation_id) {
        return { ok: false as const, status: 409, code: "registry_corrupt" as const };
      }
      if (!constantTimeEqual(enc.encode(credential.verifier_sha256), enc.encode(body.credential_verifier_sha256 as string))) {
        return { ok: false as const, status: 401, code: "link_auth_failed" as const };
      }

      const signingInput = buildDeviceAuthSigningInput({
        purpose: "self_claim",
        host: requestHost,
        method: "POST",
        path: requestPath,
        workstationId,
        challengeId,
        nonce: challenge.nonce,
        bodySha256,
      });
      if (!(await verifyEd25519Strict(pubBytes, sigBytes, signingInput))) {
        return { ok: false as const, status: 401, code: "bad_signature" as const };
      }

      if (device.public_key_b64u) {
        if (device.public_key_b64u === canonicalPubB64u) {
          return {
            ok: true as const,
            device_id: device.device_id,
            public_key_fingerprint: device.public_key_fingerprint ?? attemptedFingerprint,
            public_key_bound_at_ms: device.public_key_bound_at_ms ?? device.updated_at_ms,
            already_bound: true,
            idempotent_replay: true,
          };
        }
        const existingAlerts = (await tx.get<SecurityAlertRecord[]>(SECURITY_ALERTS_KEY)) ?? [];
        const alert: SecurityAlertRecord = {
          id: `alt_${randomHex(12)}`,
          kind: "self_claim_key_conflict",
          device_id: device.device_id,
          workstation_id: workstationId,
          existing_key_fingerprint: device.public_key_fingerprint ?? null,
          attempted_key_fingerprint: attemptedFingerprint,
          request_host: requestHost,
          observed_at_ms: now,
        };
        const nextAlerts = [...existingAlerts, alert].slice(-MAX_SECURITY_ALERTS);
        await tx.put(SECURITY_ALERTS_KEY, nextAlerts);
        return {
          ok: false as const,
          status: 409,
          code: "public_key_already_bound" as const,
          hijack_alert_recorded: true,
          alert_id: alert.id,
          existing_key_fingerprint: device.public_key_fingerprint ?? null,
          attempted_key_fingerprint: attemptedFingerprint,
        };
      }

      const updated: DeviceRecord = {
        ...device,
        public_key_b64u: canonicalPubB64u,
        public_key_alg: "ed25519",
        public_key_fingerprint: attemptedFingerprint,
        public_key_bound_at_ms: now,
        updated_at_ms: Math.max(now, device.updated_at_ms + 1),
      };
      await tx.put(DEVICE_PREFIX + device.device_id, updated);
      mutated.push([device.device_id, updated]);
      return {
        ok: true as const,
        device_id: device.device_id,
        public_key_fingerprint: attemptedFingerprint,
        public_key_bound_at_ms: now,
        already_bound: false,
        idempotent_replay: false,
      };
    }).catch((err) => {
      this.noteDevicesRollback();
      throw err;
    });
    if (mutated.length > 0) this.noteDevicesChanged(mutated);
    if (!outcome.ok) {
      const { status, ...payload } = outcome;
      return json(payload, status);
    }
    return json(outcome);
  }

  private async getAuthAudit(): Promise<Response> {
    const devices = [...(await this.cachedDevices()).values()];
    devices.sort((a, b) => a.device_id.localeCompare(b.device_id));
    const alerts = (await this.state.storage.get<SecurityAlertRecord[]>(SECURITY_ALERTS_KEY)) ?? [];

    let activeTotal = 0;
    let activeBearerOnly = 0;
    let activePubkeyBound = 0;
    let activeLegacyUncredentialed = 0;
    let suspendedTotal = 0;
    let revokedTotal = 0;
    let recentBearer = 0;
    let recentEd25519 = 0;
    let recentNone = 0;

    const deviceSummaries = devices.map((device) => {
      const binding = classifyDeviceAuthBinding(device);
      const observed = this.lastAuthObserved.get(device.device_id);
      const lastAuthMethod = observed && (!device.last_auth_at_ms || observed.at_ms >= device.last_auth_at_ms)
        ? observed.method
        : (device.last_auth_method ?? null);
      const lastAuthAtMs = observed && (!device.last_auth_at_ms || observed.at_ms >= device.last_auth_at_ms)
        ? observed.at_ms
        : (device.last_auth_at_ms ?? null);

      if (device.authorization === "active") {
        activeTotal += 1;
        if (binding === "pubkey_bound") activePubkeyBound += 1;
        else if (binding === "bearer_only") activeBearerOnly += 1;
        else activeLegacyUncredentialed += 1;

        if (lastAuthMethod === "bearer") recentBearer += 1;
        else if (lastAuthMethod === "ed25519") recentEd25519 += 1;
        else recentNone += 1;
      } else if (device.authorization === "suspended") {
        suspendedTotal += 1;
      } else if (device.authorization === "revoked") {
        revokedTotal += 1;
      }

      return {
        device_id: device.device_id,
        name: device.name,
        authorization: device.authorization,
        auth_binding: binding,
        public_key_fingerprint: device.public_key_fingerprint ?? null,
        public_key_bound_at_ms: device.public_key_bound_at_ms ?? null,
        last_auth_method: lastAuthMethod,
        last_auth_at_ms: lastAuthAtMs,
      };
    });

    return json({
      ok: true,
      enforce_ready: activeBearerOnly === 0 && activeLegacyUncredentialed === 0,
      counts: {
        active_total: activeTotal,
        active_bearer_only: activeBearerOnly,
        active_pubkey_bound: activePubkeyBound,
        active_legacy_uncredentialed: activeLegacyUncredentialed,
        suspended_total: suspendedTotal,
        revoked_total: revokedTotal,
        security_alerts_total: alerts.length,
      },
      recent_auth_methods: {
        bearer: recentBearer,
        ed25519: recentEd25519,
        none: recentNone,
      },
      devices: deviceSummaries,
      recent_security_alerts: alerts.slice(-16).reverse(),
    });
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
      // Atomically persist device revocation, remove its tailnet endpoint
      // binding, revoke all active direct tokens where it is caller or target,
      // and increment direct_revocation_seq in one DO transaction.
      await this.state.storage.transaction(async (tx) => {
        await tx.put(DEVICE_PREFIX + canonical, revoked);
        await tx.delete(TAILNET_PREFIX + canonical);
        const tokens = await tx.list<DirectTokenRecord>({ prefix: DIRECT_TOKEN_PREFIX });
        const expiredKeys: string[] = [];
        for (const [key, token] of tokens) {
          if (!isDirectTokenRecord(token) || token.exp_ms + DIRECT_TOKEN_CLOCK_SKEW_MS <= now) {
            expiredKeys.push(key);
            continue;
          }
          if (
            (token.caller_device_id === canonical || token.target_device_id === canonical)
            && token.revoked_at_ms === null
          ) {
            await tx.put(key, { ...token, revoked_at_ms: now });
          }
        }
        for (let i = 0; i < expiredKeys.length; i += DO_STORAGE_DELETE_MAX_KEYS) {
          await tx.delete(expiredKeys.slice(i, i + DO_STORAGE_DELETE_MAX_KEYS));
        }
        const currentSeq = normalizeSeq(await tx.get<number>(DIRECT_REVOCATION_SEQ_KEY));
        await tx.put(DIRECT_REVOCATION_SEQ_KEY, currentSeq + 1);
      }).catch((err) => {
        this.noteDevicesRollback();
        throw err;
      });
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

  private async upsertTailnetBinding(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body) || typeof body.device_id !== "string") {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const deviceId = normalizeDeviceId(body.device_id);
    if (deviceId === null || deviceId !== body.device_id) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }
    return this.applyTailnetBinding(deviceId, body);
  }

  private async upsertTailnetBindingAuthenticated(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request" }, 400);
    const auth = await this.verifyDeviceAuthPayload(body.auth, {
      allowInactive: false,
      replayMode: "memory",
      projectExecutionFence: false,
    });
    if (!auth.ok) {
      return json({ ok: false, code: auth.code, auth_failed: true }, auth.status);
    }
    if (isRecord(body.body_error) && typeof body.body_error.code === "string" && typeof body.body_error.status === "number") {
      return json({ ok: false, code: body.body_error.code }, body.body_error.status);
    }
    if (!isRecord(body.binding)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const allowedKeys = new Set([
      "device_id",
      "tailnet_node_stable_id",
      "tailnet_user_id",
      "endpoint",
      "runtime_generation",
      "instance",
      "ttl_seconds",
    ]);
    for (const key of Object.keys(body.binding)) {
      if (!allowedKeys.has(key)) return json({ ok: false, code: "bad_request" }, 400);
    }
    if (body.binding.device_id !== undefined) {
      const requestedId = typeof body.binding.device_id === "string"
        ? normalizeDeviceId(body.binding.device_id)
        : null;
      if (requestedId === null || requestedId !== auth.device_id) {
        return json({ ok: false, code: "device_id_mismatch" }, 403);
      }
    }
    if (body.binding.endpoint === null) {
      if (
        (body.binding.runtime_generation !== undefined && body.binding.runtime_generation !== null)
        || (body.binding.instance !== undefined && body.binding.instance !== null)
        || (body.binding.ttl_seconds !== undefined && body.binding.ttl_seconds !== null)
      ) {
        return json({ ok: false, code: "bad_request" }, 400);
      }
    }
    return this.applyTailnetBinding(auth.device_id, body.binding);
  }

  private async applyTailnetBinding(deviceId: string, body: Record<string, unknown>): Promise<Response> {
    const device = await this.cachedDevice(deviceId);
    if (!device) return json({ ok: false, code: "device_not_found" }, 404);
    if (device.authorization === "revoked") return json({ ok: false, code: "device_revoked" }, 403);
    if (device.authorization === "suspended") return json({ ok: false, code: "device_suspended" }, 403);
    if (device.authorization !== "active") return json({ ok: false, code: "device_unavailable" }, 403);

    const now = Date.now();
    if (body.endpoint === null) {
      const hasNodeId = body.tailnet_node_stable_id !== undefined;
      const hasUserId = body.tailnet_user_id !== undefined;
      if (!hasNodeId && !hasUserId) {
        await this.state.storage.delete(TAILNET_PREFIX + deviceId);
        return json({ ok: true, device_id: deviceId, unbound: true, binding: null });
      }
      if (!isValidTailnetIdentifier(body.tailnet_node_stable_id) || !isValidTailnetIdentifier(body.tailnet_user_id)) {
        return json({ ok: false, code: "bad_request" }, 400);
      }
      const binding: DeviceTailnetBinding = {
        device_id: deviceId,
        node_stable_id: body.tailnet_node_stable_id,
        user_id: body.tailnet_user_id,
        endpoint_ip: null,
        endpoint_port: null,
        runtime_generation: null,
        instance: null,
        published_at_ms: now,
        expires_at_ms: null,
      };
      await this.state.storage.put(TAILNET_PREFIX + deviceId, binding);
      return json({ ok: true, device_id: deviceId, unbound: true, binding });
    }

    if (!isRecord(body.endpoint)) {
      return json({ ok: false, code: "invalid_tailnet_endpoint" }, 400);
    }
    for (const key of Object.keys(body.endpoint)) {
      if (key !== "ip" && key !== "port") {
        return json({ ok: false, code: "invalid_tailnet_endpoint" }, 400);
      }
    }
    if (!isTailnetIpv4(body.endpoint.ip) || !isValidTailnetPort(body.endpoint.port)) {
      return json({ ok: false, code: "invalid_tailnet_endpoint" }, 400);
    }
    if (!isValidTailnetIdentifier(body.tailnet_node_stable_id) || !isValidTailnetIdentifier(body.tailnet_user_id)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const runtimeGeneration = normalizeNonEmptyOpaque(body.runtime_generation);
    const instance = normalizeNonEmptyOpaque(body.instance);
    if (runtimeGeneration === null || instance === null) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const ttlMs = normalizeBoundedTtlMs(
      body.ttl_seconds,
      DEFAULT_TAILNET_BINDING_TTL_MS,
      MIN_TAILNET_BINDING_TTL_MS,
      MAX_TAILNET_BINDING_TTL_MS,
    );
    if (ttlMs === null) {
      return json({ ok: false, code: "invalid_tailnet_ttl" }, 400);
    }

    const binding: DeviceTailnetBinding = {
      device_id: deviceId,
      node_stable_id: body.tailnet_node_stable_id,
      user_id: body.tailnet_user_id,
      endpoint_ip: body.endpoint.ip,
      endpoint_port: body.endpoint.port,
      runtime_generation: runtimeGeneration,
      instance,
      published_at_ms: now,
      expires_at_ms: now + ttlMs,
    };
    await this.state.storage.put(TAILNET_PREFIX + deviceId, binding);
    return json({ ok: true, device_id: deviceId, unbound: false, binding });
  }

  private async issueDirectToken(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request" }, 400);
    const callerDeviceId = typeof body.caller_device_id === "string" ? normalizeDeviceId(body.caller_device_id) : null;
    if (callerDeviceId === null || callerDeviceId !== body.caller_device_id) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }
    const targetDeviceId = typeof body.target_device_id === "string" ? normalizeDeviceId(body.target_device_id) : null;
    if (targetDeviceId === null || targetDeviceId !== body.target_device_id) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }
    if (!isValidTailnetIdentifier(body.caller_tailnet_node_id) || !isValidTailnetIdentifier(body.caller_tailnet_user_id)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const callerTailnetNodeId = body.caller_tailnet_node_id;
    const callerTailnetUserId = body.caller_tailnet_user_id;
    const ttlMs = normalizeBoundedTtlMs(
      body.ttl_seconds,
      DEFAULT_DIRECT_TOKEN_TTL_MS,
      MIN_DIRECT_TOKEN_TTL_MS,
      MAX_DIRECT_TOKEN_TTL_MS,
    );
    if (ttlMs === null) {
      return json({ ok: false, code: "invalid_direct_token_ttl" }, 400);
    }

    const now = Date.now();
    const jti = newDirectTokenId();
    const jtiSha256 = await sha256Hex(jti);

    const outcome = await this.state.storage.transaction(async (tx) => {
      const caller = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + callerDeviceId));
      if (!caller) return { ok: false as const, status: 404, code: "device_not_found" };
      if (caller.authorization === "revoked") return { ok: false as const, status: 403, code: "device_revoked" };
      if (caller.authorization === "suspended") return { ok: false as const, status: 403, code: "device_suspended" };
      if (caller.authorization !== "active") return { ok: false as const, status: 403, code: "device_unavailable" };

      const target = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + targetDeviceId));
      if (!target) return { ok: false as const, status: 404, code: "device_not_found" };
      if (target.authorization === "revoked") return { ok: false as const, status: 403, code: "device_revoked" };
      if (target.authorization === "suspended") return { ok: false as const, status: 403, code: "device_suspended" };
      if (!isRoutableDevice(target)) return { ok: false as const, status: 409, code: "device_paused" };

      const targetBinding = parseTailnetBinding(await tx.get<DeviceTailnetBinding>(TAILNET_PREFIX + targetDeviceId));
      if (
        !targetBinding
        || targetBinding.endpoint_ip === null
        || targetBinding.endpoint_port === null
        || targetBinding.runtime_generation === null
        || targetBinding.instance === null
        || targetBinding.expires_at_ms === null
        || targetBinding.expires_at_ms <= now
      ) {
        return { ok: false as const, status: 409, code: "target_tailnet_unavailable" };
      }

      // DG-2 option A: P1 only allows personal tailnet nodes belonging to the same tailnet user.
      if (targetBinding.user_id !== callerTailnetUserId) {
        return { ok: false as const, status: 403, code: "tailnet_identity_mismatch" };
      }

      const callerBinding = parseTailnetBinding(await tx.get<DeviceTailnetBinding>(TAILNET_PREFIX + callerDeviceId));
      if (callerBinding) {
        if (
          callerBinding.node_stable_id !== callerTailnetNodeId
          || callerBinding.user_id !== callerTailnetUserId
        ) {
          return { ok: false as const, status: 403, code: "tailnet_identity_mismatch" };
        }
      } else {
        const firstBind: DeviceTailnetBinding = {
          device_id: callerDeviceId,
          node_stable_id: callerTailnetNodeId,
          user_id: callerTailnetUserId,
          endpoint_ip: null,
          endpoint_port: null,
          runtime_generation: null,
          instance: null,
          published_at_ms: now,
          expires_at_ms: null,
        };
        await tx.put(TAILNET_PREFIX + callerDeviceId, firstBind);
      }

      // Opportunistically sweep expired token digests during issuance.
      const existingTokens = await tx.list<DirectTokenRecord>({ prefix: DIRECT_TOKEN_PREFIX });
      const expiredKeys: string[] = [];
      for (const [key, token] of existingTokens) {
        if (!isDirectTokenRecord(token) || token.exp_ms + DIRECT_TOKEN_CLOCK_SKEW_MS <= now) {
          expiredKeys.push(key);
        }
      }
      for (let i = 0; i < expiredKeys.length; i += DO_STORAGE_DELETE_MAX_KEYS) {
        await tx.delete(expiredKeys.slice(i, i + DO_STORAGE_DELETE_MAX_KEYS));
      }

      const revocationSeq = normalizeSeq(await tx.get<number>(DIRECT_REVOCATION_SEQ_KEY));
      const tokenRecord: DirectTokenRecord = {
        jti_sha256: jtiSha256,
        caller_device_id: callerDeviceId,
        target_device_id: targetDeviceId,
        iat_ms: now,
        exp_ms: now + ttlMs,
        revoked_at_ms: null,
      };
      await tx.put(DIRECT_TOKEN_PREFIX + jtiSha256, tokenRecord);

      return {
        ok: true as const,
        jti,
        iat_ms: tokenRecord.iat_ms,
        exp_ms: tokenRecord.exp_ms,
        min_revocation_seq: revocationSeq,
        caller_device_id: callerDeviceId,
        caller_tailnet_node_id: callerTailnetNodeId,
        caller_tailnet_user_id: callerTailnetUserId,
        target_device_id: targetDeviceId,
        target_tailnet_endpoint: {
          ip: targetBinding.endpoint_ip,
          port: targetBinding.endpoint_port,
        },
        target_runtime_generation: targetBinding.runtime_generation,
        target_instance: targetBinding.instance,
      };
    });

    return outcome.ok ? json(outcome, 200) : json({ ok: false, code: outcome.code }, outcome.status);
  }

  private async revokeDirectTokens(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request" }, 400);
    const hasDigest = body.jti_sha256 !== undefined;
    const hasDeviceId = body.device_id !== undefined;
    if (hasDigest === hasDeviceId) {
      return json({ ok: false, code: "bad_request" }, 400);
    }

    const now = Date.now();
    if (hasDigest) {
      if (typeof body.jti_sha256 !== "string" || !/^[0-9a-f]{64}$/.test(body.jti_sha256)) {
        return json({ ok: false, code: "invalid_token_id" }, 400);
      }
      const jtiSha256 = body.jti_sha256;
      const outcome = await this.state.storage.transaction(async (tx) => {
        const key = DIRECT_TOKEN_PREFIX + jtiSha256;
        const record = await tx.get<DirectTokenRecord>(key);
        if (!isDirectTokenRecord(record)) {
          return { ok: false as const, status: 404, code: "direct_token_not_found" };
        }
        const currentSeq = normalizeSeq(await tx.get<number>(DIRECT_REVOCATION_SEQ_KEY));
        if (record.revoked_at_ms !== null) {
          return {
            ok: true as const,
            revoked_count: 0,
            already_revoked: true,
            revocation_seq: currentSeq,
          };
        }
        await tx.put(key, { ...record, revoked_at_ms: now });
        const nextSeq = currentSeq + 1;
        await tx.put(DIRECT_REVOCATION_SEQ_KEY, nextSeq);
        return {
          ok: true as const,
          revoked_count: 1,
          already_revoked: false,
          revocation_seq: nextSeq,
        };
      });
      return outcome.ok ? json(outcome, 200) : json({ ok: false, code: outcome.code }, outcome.status);
    }

    const deviceId = typeof body.device_id === "string" ? normalizeDeviceId(body.device_id) : null;
    if (deviceId === null || deviceId !== body.device_id) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }
    const existingDevice = await this.cachedDevice(deviceId);
    if (!existingDevice) return json({ ok: false, code: "device_not_found" }, 404);

    const outcome = await this.state.storage.transaction(async (tx) => {
      const tokens = await tx.list<DirectTokenRecord>({ prefix: DIRECT_TOKEN_PREFIX });
      const expiredKeys: string[] = [];
      let revokedCount = 0;
      for (const [key, token] of tokens) {
        if (!isDirectTokenRecord(token) || token.exp_ms + DIRECT_TOKEN_CLOCK_SKEW_MS <= now) {
          expiredKeys.push(key);
          continue;
        }
        if (
          (token.caller_device_id === deviceId || token.target_device_id === deviceId)
          && token.revoked_at_ms === null
        ) {
          await tx.put(key, { ...token, revoked_at_ms: now });
          revokedCount += 1;
        }
      }
      for (let i = 0; i < expiredKeys.length; i += DO_STORAGE_DELETE_MAX_KEYS) {
        await tx.delete(expiredKeys.slice(i, i + DO_STORAGE_DELETE_MAX_KEYS));
      }
      const currentSeq = normalizeSeq(await tx.get<number>(DIRECT_REVOCATION_SEQ_KEY));
      const nextSeq = revokedCount > 0 ? currentSeq + 1 : currentSeq;
      if (revokedCount > 0) {
        await tx.put(DIRECT_REVOCATION_SEQ_KEY, nextSeq);
      }
      return {
        ok: true as const,
        revoked_count: revokedCount,
        revocation_seq: nextSeq,
      };
    });
    return json(outcome, 200);
  }

  private async syncDirectTokens(url: URL): Promise<Response> {
    const rawTarget = url.searchParams.get("target_device_id");
    const targetDeviceId = typeof rawTarget === "string" ? normalizeDeviceId(rawTarget) : null;
    if (targetDeviceId === null || targetDeviceId !== rawTarget) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }
    return this.buildDirectTokenSyncResponse(targetDeviceId);
  }

  private async syncDirectTokensAuthenticated(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request" }, 400);
    const auth = await this.verifyDeviceAuthPayload(body.auth, {
      allowInactive: true,
      replayMode: "memory",
      projectExecutionFence: false,
    });
    if (!auth.ok) {
      return json({ ok: false, code: auth.code, auth_failed: true }, auth.status);
    }
    if (body.requested_target_device_id !== undefined && body.requested_target_device_id !== null) {
      const normalizedTarget = typeof body.requested_target_device_id === "string"
        ? normalizeDeviceId(body.requested_target_device_id)
        : null;
      if (normalizedTarget === null || normalizedTarget !== auth.device_id) {
        return json({ ok: false, code: "device_id_mismatch" }, 403);
      }
    }
    return this.buildDirectTokenSyncResponse(auth.device_id);
  }

  private async buildDirectTokenSyncResponse(targetDeviceId: string): Promise<Response> {
    const target = await this.cachedDevice(targetDeviceId);
    if (!target) return json({ ok: false, code: "device_not_found" }, 404);

    // Read-only: periodic 60s sync polling performs zero DO storage writes.
    const now = Date.now();
    const revocationSeq = normalizeSeq(await this.state.storage.get<number>(DIRECT_REVOCATION_SEQ_KEY));
    const allDevices = [...(await this.cachedDevices()).values()];
    const revokedCallerDeviceIds = allDevices
      .filter((device) => device.authorization === "revoked" || device.authorization === "suspended")
      .map((device) => device.device_id)
      .sort((a, b) => a.localeCompare(b));

    const tokens = await this.state.storage.list<DirectTokenRecord>({ prefix: DIRECT_TOKEN_PREFIX });
    const revokedTokenDigests: string[] = [];
    for (const token of tokens.values()) {
      if (
        isDirectTokenRecord(token)
        && token.target_device_id === targetDeviceId
        && token.revoked_at_ms !== null
        && token.exp_ms + DIRECT_TOKEN_CLOCK_SKEW_MS > now
      ) {
        revokedTokenDigests.push(token.jti_sha256);
      }
    }
    revokedTokenDigests.sort((a, b) => a.localeCompare(b));

    const overflow =
      revokedTokenDigests.length > MAX_REVOKED_TOKEN_DIGESTS
      || revokedCallerDeviceIds.length > MAX_REVOKED_CALLER_DEVICE_IDS;

    return json({
      ok: true,
      snapshot: {
        target_device_id: targetDeviceId,
        target_device_active: target.authorization === "active",
        revocation_seq: revocationSeq,
        issued_at_ms: now,
        valid_until_ms: now + DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
        deny_all: overflow,
        revoked_token_digests: overflow ? [] : revokedTokenDigests,
        revoked_caller_device_ids: overflow ? [] : revokedCallerDeviceIds,
      },
    });
  }

  private async consumeUpgradeBridge(request: Request): Promise<Response> {
    let body: unknown;
    try {
      body = await request.json();
    } catch {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!isRecord(body)) return json({ ok: false, code: "bad_request" }, 400);
    const deviceId = typeof body.device_id === "string" ? normalizeDeviceId(body.device_id) : null;
    if (deviceId === null || deviceId !== body.device_id) {
      return json({ ok: false, code: "invalid_device_id" }, 400);
    }
    // Controlled identifier only: no slash, backslash or colon, so nothing path-shaped
    // reaches the record; only digests of both values are persisted below.
    const attemptId = typeof body.attempt_id === "string" && /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(body.attempt_id)
      ? body.attempt_id
      : null;
    const instance = typeof body.instance === "string" && /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/.test(body.instance)
      ? body.instance
      : null;
    const epoch = typeof body.epoch === "number" && Number.isSafeInteger(body.epoch) && body.epoch >= 1
      ? body.epoch
      : null;
    const pairDigest = typeof body.pair_digest === "string" && /^[0-9a-f]{64}$/.test(body.pair_digest)
      ? body.pair_digest
      : null;
    const phase = body.phase === undefined ? "consume" : body.phase;
    if (
      attemptId === null
      || instance === null
      || epoch === null
      || pairDigest === null
      || (phase !== "consume" && phase !== "complete")
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }

    // Only digests enter storage: the key binds the instance, the value binds the attempt.
    const instanceSha256 = await sha256Hex(instance);
    const attemptIdSha256 = await sha256Hex(attemptId);
    const storageKey = `${UPGRADE_BRIDGE_CAS_PREFIX}${deviceId}:${instanceSha256}`;
    const now = Date.now();
    const outcome = await this.state.storage.transaction(async (tx) => {
      const device = parseDeviceRecord(await tx.get<DeviceRecord>(DEVICE_PREFIX + deviceId));
      if (!device) return { status: 404, payload: { ok: false, code: "device_not_found" } };
      if (device.authorization === "revoked") return { status: 403, payload: { ok: false, code: "device_revoked" } };
      if (device.authorization === "suspended") return { status: 403, payload: { ok: false, code: "device_suspended" } };
      if (device.authorization !== "active") return { status: 403, payload: { ok: false, code: "device_unavailable" } };

      const rawExisting = await tx.get<UpgradeBridgeCasRecord>(storageKey);
      const existing = parseUpgradeBridgeCasRecord(rawExisting);
      if (rawExisting !== undefined && existing === null) {
        return { status: 409, payload: { ok: false, code: "upgrade_bridge_cas_corrupt" } };
      }

      if (phase === "consume") {
        if (!existing || epoch > existing.epoch) {
          const serial = (existing?.serial ?? 0) + 1;
          const record: UpgradeBridgeCasRecord = {
            device_id: deviceId,
            attempt_id_sha256: attemptIdSha256,
            epoch,
            pair_digest: pairDigest,
            state: "granted",
            serial,
            consumed_at_ms: now,
            completed_at_ms: null,
          };
          await tx.put(storageKey, record);
          return {
            status: 200,
            payload: {
              ok: true,
              outcome: "granted",
              idempotent_replay: false,
              serial,
              attempt_id: attemptId,
              instance,
              epoch,
              pair_digest: pairDigest,
            },
          };
        }
        if (epoch < existing.epoch) {
          return {
            status: 409,
            payload: {
              ok: false,
              outcome: "stale",
              code: "upgrade_bridge_stale",
              current_epoch: existing.epoch,
              instance,
            },
          };
        }
        if (
          existing.state === "granted"
          && existing.attempt_id_sha256 === attemptIdSha256
          && existing.pair_digest === pairDigest
        ) {
          return {
            status: 200,
            payload: {
              ok: true,
              outcome: "granted",
              idempotent_replay: true,
              serial: existing.serial,
              attempt_id: attemptId,
              instance,
              epoch,
              pair_digest: pairDigest,
            },
          };
        }
        return {
          status: 409,
          payload: {
            ok: false,
            outcome: "spent",
            code: "upgrade_bridge_spent",
            idempotent_replay: false,
            serial: existing.serial,
            instance,
            epoch: existing.epoch,
          },
        };
      }

      // phase === "complete"
      if (!existing) {
        return {
          status: 409,
          payload: {
            ok: false,
            outcome: "stale",
            code: "upgrade_bridge_stale",
            current_epoch: 0,
            instance,
          },
        };
      }
      if (epoch < existing.epoch) {
        return {
          status: 409,
          payload: {
            ok: false,
            outcome: "stale",
            code: "upgrade_bridge_stale",
            current_epoch: existing.epoch,
            instance,
          },
        };
      }
      if (
        epoch === existing.epoch
        && existing.attempt_id_sha256 === attemptIdSha256
        && existing.pair_digest === pairDigest
      ) {
        if (existing.state === "completed") {
          return {
            status: 200,
            payload: {
              ok: true,
              outcome: "spent",
              idempotent_replay: true,
              serial: existing.serial,
              attempt_id: attemptId,
              instance,
              epoch,
              pair_digest: pairDigest,
            },
          };
        }
        const completed: UpgradeBridgeCasRecord = {
          ...existing,
          state: "completed",
          completed_at_ms: now,
        };
        await tx.put(storageKey, completed);
        return {
          status: 200,
          payload: {
            ok: true,
            outcome: "spent",
            idempotent_replay: false,
            serial: existing.serial,
            attempt_id: attemptId,
            instance,
            epoch,
            pair_digest: pairDigest,
          },
        };
      }
      return {
        status: 409,
        payload: {
          ok: false,
          outcome: "spent",
          code: "upgrade_bridge_spent",
          idempotent_replay: false,
          serial: existing.serial,
          instance,
          epoch: existing.epoch,
        },
      };
    });
    return json(outcome.payload, outcome.status);
  }
}

function parseUpgradeBridgeCasRecord(value: unknown): UpgradeBridgeCasRecord | null {
  if (!isRecord(value)) return null;
  if (
    typeof value.device_id !== "string"
    || normalizeDeviceId(value.device_id) !== value.device_id
    || typeof value.attempt_id_sha256 !== "string"
    || !/^[0-9a-f]{64}$/.test(value.attempt_id_sha256)
    || typeof value.epoch !== "number"
    || !Number.isSafeInteger(value.epoch)
    || value.epoch < 1
    || typeof value.pair_digest !== "string"
    || !/^[0-9a-f]{64}$/.test(value.pair_digest)
    || (value.state !== "granted" && value.state !== "completed")
    || typeof value.serial !== "number"
    || !Number.isSafeInteger(value.serial)
    || value.serial < 1
    || typeof value.consumed_at_ms !== "number"
    || !Number.isSafeInteger(value.consumed_at_ms)
    || (value.completed_at_ms !== null && (typeof value.completed_at_ms !== "number" || !Number.isSafeInteger(value.completed_at_ms)))
  ) {
    return null;
  }
  return {
    device_id: value.device_id,
    attempt_id_sha256: value.attempt_id_sha256,
    epoch: value.epoch,
    pair_digest: value.pair_digest,
    state: value.state,
    serial: value.serial,
    consumed_at_ms: value.consumed_at_ms,
    completed_at_ms: value.completed_at_ms,
  };
}

function normalizeSeq(value: unknown): number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : 0;
}

function normalizeBoundedTtlMs(
  value: unknown,
  defaultMs: number,
  minMs: number,
  maxMs: number,
): number | null {
  if (value === undefined) return defaultMs;
  if (typeof value !== "number" || !Number.isSafeInteger(value)) return null;
  const ttlMs = value * 1000;
  return ttlMs >= minMs && ttlMs <= maxMs ? ttlMs : null;
}

function normalizeNonEmptyOpaque(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  if (trimmed.length === 0 || trimmed.length > 128) return null;
  if ([...trimmed].some((ch) => ch.charCodeAt(0) < 0x20 || ch.charCodeAt(0) === 0x7f)) return null;
  return trimmed;
}

function isDirectTokenRecord(value: unknown): value is DirectTokenRecord {
  if (!isRecord(value)) return false;
  return (
    typeof value.jti_sha256 === "string"
    && /^[0-9a-f]{64}$/.test(value.jti_sha256)
    && typeof value.caller_device_id === "string"
    && typeof value.target_device_id === "string"
    && typeof value.iat_ms === "number"
    && Number.isSafeInteger(value.iat_ms)
    && typeof value.exp_ms === "number"
    && Number.isSafeInteger(value.exp_ms)
    && (value.revoked_at_ms === null || (typeof value.revoked_at_ms === "number" && Number.isSafeInteger(value.revoked_at_ms)))
  );
}

function parseTailnetBinding(value: unknown): DeviceTailnetBinding | null {
  if (!isRecord(value)) return null;
  if (typeof value.device_id !== "string" || normalizeDeviceId(value.device_id) !== value.device_id) return null;
  if (!isValidTailnetIdentifier(value.node_stable_id) || !isValidTailnetIdentifier(value.user_id)) return null;
  if (value.endpoint_ip !== null && !isTailnetIpv4(value.endpoint_ip)) return null;
  if (value.endpoint_port !== null && !isValidTailnetPort(value.endpoint_port)) return null;
  const runtimeGeneration = value.runtime_generation === null ? null : normalizeNonEmptyOpaque(value.runtime_generation);
  if (value.runtime_generation !== null && runtimeGeneration === null) return null;
  const instance = value.instance === null ? null : normalizeNonEmptyOpaque(value.instance);
  if (value.instance !== null && instance === null) return null;
  if (typeof value.published_at_ms !== "number" || !Number.isSafeInteger(value.published_at_ms)) return null;
  if (value.expires_at_ms !== null && (typeof value.expires_at_ms !== "number" || !Number.isSafeInteger(value.expires_at_ms))) {
    return null;
  }
  return {
    device_id: value.device_id,
    node_stable_id: value.node_stable_id,
    user_id: value.user_id,
    endpoint_ip: value.endpoint_ip,
    endpoint_port: value.endpoint_port,
    runtime_generation: runtimeGeneration,
    instance,
    published_at_ms: value.published_at_ms,
    expires_at_ms: value.expires_at_ms,
  };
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
