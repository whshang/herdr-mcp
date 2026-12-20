import { isValidEd25519PublicKeyB64uStrict } from "./device-ed25519.js";

export const DEVICE_ID_PREFIX = "dev_" as const;

const DEVICE_ULID_RE = /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/i;
const WORKSTATION_ID_RE = /^[A-Za-z0-9_.-]{1,64}$/;
const FINGERPRINT_SHA256_RE = /^[0-9a-f]{64}$/;
const CROCKFORD_BASE32 = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const MAX_ULID_TIME_MS = 0xffffffffffff;

export type DeviceAuthorization = "active" | "suspended" | "revoked";
export type DeviceScheduling = "enabled" | "draining" | "paused";
export type DevicePublicKeyAlgorithm = "ed25519";
export type DeviceAuthMethod = "bearer" | "ed25519";
export type DeviceAuthBindingKind = "pubkey_bound" | "bearer_only" | "legacy_uncredentialed";

/** Durable identity/desired-state record. Realtime connection state belongs to WorkstationDO. */
export interface DeviceRecord {
  device_id: string;
  workstation_id: string;
  name: string;
  /** Bounded compatibility aliases retained across explicit display-name changes. */
  aliases?: string[];
  authorization: DeviceAuthorization;
  scheduling: DeviceScheduling;
  credential_id: string | null;
  enrolled_at_ms: number;
  updated_at_ms: number;
  revoked_at_ms: number | null;
  /** Incremental Pair-Ed25519 fields (optional for 1.6.0 / r5c 1.5.4 compatibility). */
  public_key_b64u?: string;
  public_key_alg?: DevicePublicKeyAlgorithm;
  public_key_fingerprint?: string;
  public_key_bound_at_ms?: number;
  last_auth_method?: DeviceAuthMethod;
  last_auth_at_ms?: number;
}

export function classifyDeviceAuthBinding(
  record: Pick<DeviceRecord, "public_key_b64u" | "credential_id">,
): DeviceAuthBindingKind {
  if (typeof record.public_key_b64u === "string" && record.public_key_b64u.length > 0) {
    return "pubkey_bound";
  }
  if (typeof record.credential_id === "string" && record.credential_id.length > 0) {
    return "bearer_only";
  }
  return "legacy_uncredentialed";
}

/**
 * Minimal execution-state projection copied from DeviceRegistryDO into the
 * target WorkstationDO. Directory metadata (name/aliases) deliberately stays
 * registry-owned; this fence only answers whether an already-addressed device
 * may execute work. `revision` is registry-monotonic and rejects stale writes.
 */
export interface DeviceExecutionFence {
  device_id: string;
  workstation_id: string;
  /** Non-authoritative display snapshot; never used for execution permission. */
  device_name?: string;
  authorization: DeviceAuthorization;
  scheduling: DeviceScheduling;
  revision: number;
}

export function executionFenceForDevice(record: DeviceRecord): DeviceExecutionFence {
  return {
    device_id: record.device_id,
    workstation_id: record.workstation_id,
    ...(typeof record.name === "string" && record.name.trim().length > 0 && record.name.length <= 128 ? { device_name: record.name } : {}),
    authorization: record.authorization,
    scheduling: record.scheduling,
    revision: Number.isSafeInteger(record.updated_at_ms) && record.updated_at_ms >= 0 ? record.updated_at_ms : 0,
  };
}

export function parseDeviceExecutionFence(value: unknown): DeviceExecutionFence | null {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return null;
  const record = value as Record<string, unknown>;
  const deviceId = typeof record.device_id === "string" ? normalizeDeviceId(record.device_id) : null;
  if (deviceId === null || deviceId !== record.device_id) return null;
  if (!isWorkstationId(record.workstation_id)) return null;
  if (record.device_name !== undefined && (typeof record.device_name !== "string" || record.device_name.trim().length === 0 || record.device_name.length > 128)) return null;
  if (record.authorization !== "active" && record.authorization !== "suspended" && record.authorization !== "revoked") return null;
  if (record.scheduling !== "enabled" && record.scheduling !== "draining" && record.scheduling !== "paused") return null;
  if (!Number.isSafeInteger(record.revision) || (record.revision as number) < 0) return null;
  return {
    device_id: deviceId,
    workstation_id: record.workstation_id,
    ...(typeof record.device_name === "string" ? { device_name: record.device_name } : {}),
    authorization: record.authorization,
    scheduling: record.scheduling,
    revision: record.revision as number,
  };
}

export function normalizeDeviceId(value: string): string | null {
  const trimmed = value.trim();
  if (!trimmed.startsWith(DEVICE_ID_PREFIX)) return null;
  const suffix = trimmed.slice(DEVICE_ID_PREFIX.length);
  if (!DEVICE_ULID_RE.test(suffix)) return null;
  return `${DEVICE_ID_PREFIX}${suffix.toUpperCase()}`;
}

function encodeBase32(value: bigint, length: number): string {
  let encoded = "";
  for (let i = 0; i < length; i += 1) {
    encoded = CROCKFORD_BASE32[Number(value & 31n)] + encoded;
    value >>= 5n;
  }
  return encoded;
}

export function newDeviceId(nowMs = Date.now(), randomBytes?: Uint8Array): string {
  if (!Number.isSafeInteger(nowMs) || nowMs < 0 || nowMs > MAX_ULID_TIME_MS) {
    throw new Error("device id timestamp is outside the ULID range");
  }
  const bytes = randomBytes ?? crypto.getRandomValues(new Uint8Array(10));
  if (bytes.length !== 10) throw new Error("device id randomness must be exactly 10 bytes");
  let random = 0n;
  for (const byte of bytes) random = (random << 8n) | BigInt(byte);
  return `${DEVICE_ID_PREFIX}${encodeBase32(BigInt(nowMs), 10)}${encodeBase32(random, 16)}`;
}

export function isDeviceId(value: unknown): value is string {
  return typeof value === "string" && normalizeDeviceId(value) !== null;
}

export function isWorkstationId(value: unknown): value is string {
  return typeof value === "string" && WORKSTATION_ID_RE.test(value);
}

export function isRoutableDevice(record: DeviceRecord): boolean {
  return record.authorization === "active" && record.scheduling === "enabled";
}

export function validateDeviceRecord(record: DeviceRecord): string | null {
  const normalizedId = normalizeDeviceId(record.device_id);
  if (normalizedId === null || normalizedId !== record.device_id) return "invalid_device_id";
  if (!isWorkstationId(record.workstation_id)) return "invalid_workstation_id";
  if (record.name.trim().length === 0 || record.name.length > 128) return "invalid_device_name";
  if (record.aliases !== undefined) {
    if (!Array.isArray(record.aliases) || record.aliases.length > 32) return "invalid_device_aliases";
    const seen = new Set<string>();
    for (const alias of record.aliases) {
      if (typeof alias !== "string" || alias.trim() !== alias || alias.length === 0 || alias.length > 128) {
        return "invalid_device_alias";
      }
      if (alias === record.name || seen.has(alias)) return "invalid_device_alias";
      seen.add(alias);
    }
  }
  if (!Number.isSafeInteger(record.enrolled_at_ms) || record.enrolled_at_ms < 0) return "invalid_enrolled_at";
  if (!Number.isSafeInteger(record.updated_at_ms) || record.updated_at_ms < record.enrolled_at_ms) {
    return "invalid_updated_at";
  }
  if (record.revoked_at_ms !== null && (!Number.isSafeInteger(record.revoked_at_ms) || record.revoked_at_ms < 0)) {
    return "invalid_revoked_at";
  }
  if (record.authorization === "revoked" && record.revoked_at_ms === null) return "missing_revoked_at";
  if (record.authorization !== "revoked" && record.revoked_at_ms !== null) return "unexpected_revoked_at";
  if (record.public_key_b64u !== undefined) {
    if (!isValidEd25519PublicKeyB64uStrict(record.public_key_b64u)) return "invalid_public_key";
    if (record.public_key_alg !== undefined && record.public_key_alg !== "ed25519") {
      return "invalid_public_key_alg";
    }
    if (
      record.public_key_fingerprint !== undefined &&
      (typeof record.public_key_fingerprint !== "string" || !FINGERPRINT_SHA256_RE.test(record.public_key_fingerprint))
    ) {
      return "invalid_public_key_fingerprint";
    }
    if (
      record.public_key_bound_at_ms !== undefined &&
      (!Number.isSafeInteger(record.public_key_bound_at_ms) || record.public_key_bound_at_ms < 0)
    ) {
      return "invalid_public_key_bound_at";
    }
  } else if (
    record.public_key_alg !== undefined ||
    record.public_key_fingerprint !== undefined ||
    record.public_key_bound_at_ms !== undefined
  ) {
    return "unexpected_public_key_metadata";
  }
  if (record.last_auth_method !== undefined && record.last_auth_method !== "bearer" && record.last_auth_method !== "ed25519") {
    return "invalid_last_auth_method";
  }
  if (
    record.last_auth_at_ms !== undefined &&
    (!Number.isSafeInteger(record.last_auth_at_ms) || record.last_auth_at_ms < 0)
  ) {
    return "invalid_last_auth_at";
  }
  return null;
}
