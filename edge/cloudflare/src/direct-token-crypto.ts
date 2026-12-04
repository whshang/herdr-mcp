/**
 * direct-token-crypto.ts — pure WebCrypto Ed25519 signing/verification and
 * validation primitives for tailnet direct tokens (`dt1.*`) and revocation
 * snapshots (`ds1.*`).
 *
 * Completely self-contained: zero external dependencies, no `node:crypto`,
 * runs identically under Node 24+ and Cloudflare Workers.
 *
 * Security invariants:
 *  - Dedicated Ed25519 key material isolated from OAuth RS256 keys (DG-5).
 *  - Domain-separated signing inputs: `dt1.<payloadB64>` for direct tokens and
 *    `ds1.<snapshotB64>` for revocation snapshots.
 *  - Never logs or echoes private key material in error paths.
 *  - Missing or malformed signing/rotation key config fails closed with
 *    `direct_tokens_unconfigured`.
 */

import { randomHex, sha256Hex } from "./device-crypto.js";
import { normalizeDeviceId } from "./device-model.js";
import { base64urlDecode } from "./oauth-edge.js";

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

export const DIRECT_TOKEN_PREFIX_TAG = "dt1" as const;
export const DIRECT_SNAPSHOT_PREFIX_TAG = "ds1" as const;
export const DIRECT_TOKEN_ID_PREFIX = "dtok_" as const;

export const MIN_DIRECT_TOKEN_TTL_MS = 60 * 1000;
export const DEFAULT_DIRECT_TOKEN_TTL_MS = 15 * 60 * 1000;
export const MAX_DIRECT_TOKEN_TTL_MS = 60 * 60 * 1000;

export const DIRECT_REVOCATION_SNAPSHOT_TTL_MS = 5 * 60 * 1000;
export const DIRECT_TOKEN_CLOCK_SKEW_MS = 60 * 1000;

export const MIN_TAILNET_BINDING_TTL_MS = 60 * 1000;
export const DEFAULT_TAILNET_BINDING_TTL_MS = 10 * 60 * 1000;
export const MAX_TAILNET_BINDING_TTL_MS = 15 * 60 * 1000;

/** Upper bound on un-expired revoked token digests included before fail-closed `deny_all`. */
export const MAX_REVOKED_TOKEN_DIGESTS = 256;
/** Upper bound on revoked/suspended caller device ids included before fail-closed `deny_all`. */
export const MAX_REVOKED_CALLER_DEVICE_IDS = 1024;

const KID_RE = /^[A-Za-z0-9._-]{1,64}$/;
const DIRECT_TOKEN_ID_RE = /^dtok_[0-9a-f]{32}$/;
const TAILNET_ID_RE = /^[^\s\x00-\x1f\x7f]{1,128}$/;
const B64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64URL_RE = /^[A-Za-z0-9_-]+$/;
const ED25519_RAW_PUBLIC_KEY_BYTES = 32;
const ED25519_SIGNATURE_BYTES = 64;

const enc = new TextEncoder();
const dec = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false });

// ---------------------------------------------------------------------------
// Wire data structures
// ---------------------------------------------------------------------------

export interface DirectTokenClaims {
  v: 1;
  kid: string;
  jti: string;
  iss: string;
  caller_device_id: string;
  caller_tailnet_node_id: string;
  caller_tailnet_user_id: string;
  target_device_id: string;
  iat_ms: number;
  exp_ms: number;
  min_revocation_seq: number;
}

export interface DirectRevocationSnapshot {
  v: 1;
  kid: string;
  iss: string;
  target_device_id: string;
  target_device_active: boolean;
  revocation_seq: number;
  issued_at_ms: number;
  valid_until_ms: number;
  deny_all: boolean;
  revoked_token_digests: string[];
  revoked_caller_device_ids: string[];
}

export interface DirectTokenKeyring {
  kid: string;
  signingKey: CryptoKey;
  /** Map of `kid` → base64url(raw 32-byte Ed25519 public key). */
  publicKeys: Record<string, string>;
}

export type DirectTokenKeyringResult =
  | { ok: true; keyring: DirectTokenKeyring }
  | { ok: false; code: "direct_tokens_unconfigured" };

export type DirectTokenVerifyResult =
  | { ok: true; claims: DirectTokenClaims }
  | {
      ok: false;
      code:
        | "malformed"
        | "bad_kid"
        | "bad_signature"
        | "expired"
        | "not_yet_valid"
        | "invalid_claims";
    };

export type DirectRevocationSnapshotVerifyResult =
  | { ok: true; snapshot: DirectRevocationSnapshot }
  | {
      ok: false;
      code: "malformed" | "bad_kid" | "bad_signature" | "expired" | "invalid_snapshot";
    };

// ---------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------

export function base64urlEncode(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function newDirectTokenId(): string {
  return `${DIRECT_TOKEN_ID_PREFIX}${randomHex(16)}`;
}

export function isDirectTokenId(value: unknown): value is string {
  return typeof value === "string" && DIRECT_TOKEN_ID_RE.test(value);
}

export function isValidKeyId(value: unknown): value is string {
  return typeof value === "string" && KID_RE.test(value);
}

export function isValidTailnetIdentifier(value: unknown): value is string {
  return typeof value === "string" && TAILNET_ID_RE.test(value);
}

/**
 * Tailscale IPv4 CGNAT range `100.64.0.0/10` (`octets[0] == 100 && (octets[1] & 0xc0) == 64`).
 * Strict decimal octets only (no leading zeros, no IPv6, no RFC1918/loopback/wildcard).
 */
export function isTailnetIpv4(value: unknown): value is string {
  if (typeof value !== "string") return false;
  const parts = value.split(".");
  if (parts.length !== 4) return false;
  const octets: number[] = [];
  for (const part of parts) {
    if (!/^(0|[1-9][0-9]{0,2})$/.test(part)) return false;
    const n = Number(part);
    if (!Number.isInteger(n) || n < 0 || n > 255) return false;
    octets.push(n);
  }
  return octets[0] === 100 && (octets[1] & 0xc0) === 64;
}

export function isValidTailnetPort(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 1 && value <= 65535;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function pemToDer(pem: string, label: string): Uint8Array | null {
  const begin = `-----BEGIN ${label}-----`;
  const end = `-----END ${label}-----`;
  const start = pem.indexOf(begin);
  const stop = pem.indexOf(end);
  if (start < 0 || stop <= start) return null;
  const b64 = pem.slice(start + begin.length, stop).replace(/\s+/g, "");
  if (!b64) return null;
  const out: number[] = [];
  let buffer = 0;
  let bits = 0;
  for (const ch of b64.replace(/=+$/, "")) {
    const val = B64_ALPHABET.indexOf(ch);
    if (val < 0) return null;
    buffer = (buffer << 6) | val;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out.push((buffer >> bits) & 0xff);
    }
  }
  return Uint8Array.from(out);
}

async function deriveDeterministicKid(rawPublicKeyB64u: string): Promise<string> {
  const digest = await sha256Hex(`herdr-direct-token-kid-v1:${rawPublicKeyB64u}`);
  return `dtk-${digest.slice(0, 16)}`;
}

async function verifyRawPublicKeyBytes(rawBytes: Uint8Array): Promise<boolean> {
  if (rawBytes.byteLength !== ED25519_RAW_PUBLIC_KEY_BYTES) return false;
  try {
    await crypto.subtle.importKey("raw", rawBytes, { name: "Ed25519" }, false, ["verify"]);
    return true;
  } catch {
    return false;
  }
}

async function normalizePublicKeyToRawB64u(input: unknown): Promise<string | null> {
  if (typeof input === "string") {
    const trimmed = input.trim();
    if (!trimmed) return null;
    if (trimmed.includes("-----BEGIN PUBLIC KEY-----")) {
      const der = pemToDer(trimmed, "PUBLIC KEY");
      if (!der) return null;
      try {
        const key = await crypto.subtle.importKey("spki", der, { name: "Ed25519" }, true, ["verify"]);
        const exported = await crypto.subtle.exportKey("raw", key);
        if (!(exported instanceof ArrayBuffer)) return null;
        const raw = new Uint8Array(exported);
        if (raw.byteLength !== ED25519_RAW_PUBLIC_KEY_BYTES) return null;
        return base64urlEncode(raw);
      } catch {
        return null;
      }
    }
    if (!B64URL_RE.test(trimmed)) return null;
    let raw: Uint8Array;
    try {
      raw = base64urlDecode(trimmed);
    } catch {
      return null;
    }
    if (!(await verifyRawPublicKeyBytes(raw))) return null;
    return base64urlEncode(raw);
  }
  if (isRecord(input) && input.kty === "OKP" && input.crv === "Ed25519" && typeof input.x === "string") {
    if ("d" in input && input.d !== undefined) return null; // public key config must never accept private key material
    return normalizePublicKeyToRawB64u(input.x);
  }
  return null;
}

// ---------------------------------------------------------------------------
// Keyring loading (signing private key + optional rotation verify public keys)
// ---------------------------------------------------------------------------

async function importSigningPrivateKeyFromPem(
  pem: string,
  explicitKid?: string,
): Promise<{ kid: string; signingKey: CryptoKey; rawPublicKeyB64u: string } | null> {
  const der = pemToDer(pem, "PRIVATE KEY");
  if (!der) return null;
  try {
    // Extractable import solely to derive the corresponding Ed25519 public key `x`,
    // followed by a non-extractable import for actual signing use.
    const probeKey = await crypto.subtle.importKey("pkcs8", der, { name: "Ed25519" }, true, ["sign"]);
    const exported = (await crypto.subtle.exportKey("jwk", probeKey)) as JsonWebKey;
    if (exported.kty !== "OKP" || exported.crv !== "Ed25519" || typeof exported.x !== "string") {
      return null;
    }
    const rawPublicKeyB64u = await normalizePublicKeyToRawB64u(exported.x);
    if (!rawPublicKeyB64u) return null;
    const signingKey = await crypto.subtle.importKey("pkcs8", der, { name: "Ed25519" }, false, ["sign"]);
    const kid = explicitKid ?? await deriveDeterministicKid(rawPublicKeyB64u);
    if (!isValidKeyId(kid)) return null;
    return { kid, signingKey, rawPublicKeyB64u };
  } catch {
    return null;
  }
}

async function importSigningPrivateKeyFromJwk(
  jwk: Record<string, unknown>,
): Promise<{ kid: string; signingKey: CryptoKey; rawPublicKeyB64u: string } | null> {
  if (jwk.kty !== "OKP" || jwk.crv !== "Ed25519" || typeof jwk.d !== "string") return null;
  const explicitKid = jwk.kid !== undefined ? jwk.kid : undefined;
  if (explicitKid !== undefined && !isValidKeyId(explicitKid)) return null;
  const jwkInput: JsonWebKey = {
    kty: "OKP",
    crv: "Ed25519",
    d: jwk.d,
    ...(typeof jwk.x === "string" ? { x: jwk.x } : {}),
  };
  try {
    const probeKey = await crypto.subtle.importKey("jwk", jwkInput, { name: "Ed25519" }, true, ["sign"]);
    const exported = (await crypto.subtle.exportKey("jwk", probeKey)) as JsonWebKey;
    if (typeof exported.x !== "string") return null;
    const derivedPub = await normalizePublicKeyToRawB64u(exported.x);
    if (!derivedPub) return null;
    if (typeof jwk.x === "string") {
      const suppliedPub = await normalizePublicKeyToRawB64u(jwk.x);
      if (suppliedPub !== derivedPub) return null;
    }
    const signingKey = await crypto.subtle.importKey(
      "jwk",
      { kty: "OKP", crv: "Ed25519", d: jwk.d, x: derivedPub },
      { name: "Ed25519" },
      false,
      ["sign"],
    );
    const kid = typeof explicitKid === "string" ? explicitKid : await deriveDeterministicKid(derivedPub);
    return { kid, signingKey, rawPublicKeyB64u: derivedPub };
  } catch {
    return null;
  }
}

async function parseAdditionalVerifyKeys(raw: string | undefined): Promise<Record<string, string> | null> {
  if (raw === undefined) return {};
  const trimmed = raw.trim();
  if (trimmed.length === 0) return {};
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  const out: Record<string, string> = {};
  if (Array.isArray(parsed)) {
    if (parsed.length > 16) return null;
    for (const item of parsed) {
      if (!isRecord(item) || !isValidKeyId(item.kid)) return null;
      const pub = item.public_key !== undefined
        ? await normalizePublicKeyToRawB64u(item.public_key)
        : await normalizePublicKeyToRawB64u(item);
      if (!pub) return null;
      if (out[item.kid] !== undefined && out[item.kid] !== pub) return null;
      out[item.kid] = pub;
    }
    return out;
  }
  if (isRecord(parsed)) {
    const entries = Object.entries(parsed);
    if (entries.length > 16) return null;
    for (const [kid, val] of entries) {
      if (!isValidKeyId(kid)) return null;
      const pub = await normalizePublicKeyToRawB64u(val);
      if (!pub) return null;
      out[kid] = pub;
    }
    return out;
  }
  return null;
}

/**
 * Load the dedicated Ed25519 direct-token signing key and optional rotation
 * verification keys. Any missing or invalid configuration fails closed with
 * `direct_tokens_unconfigured`.
 */
export async function loadDirectTokenKeyring(config: {
  DIRECT_TOKEN_SIGNING_PRIVATE_KEY?: string;
  DIRECT_TOKEN_VERIFY_PUBLIC_KEYS?: string;
}): Promise<DirectTokenKeyringResult> {
  const rawPrivate = config.DIRECT_TOKEN_SIGNING_PRIVATE_KEY?.trim() ?? "";
  if (rawPrivate.length === 0) {
    return { ok: false, code: "direct_tokens_unconfigured" };
  }

  let primary: { kid: string; signingKey: CryptoKey; rawPublicKeyB64u: string } | null = null;
  if (rawPrivate.startsWith("{")) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(rawPrivate);
    } catch {
      return { ok: false, code: "direct_tokens_unconfigured" };
    }
    if (!isRecord(parsed)) {
      return { ok: false, code: "direct_tokens_unconfigured" };
    }
    if (parsed.kty === "OKP") {
      primary = await importSigningPrivateKeyFromJwk(parsed);
    } else if (typeof parsed.private_key_pem === "string" || typeof parsed.pem === "string") {
      const pem = typeof parsed.private_key_pem === "string" ? parsed.private_key_pem : (parsed.pem as string);
      const explicitKid = parsed.kid !== undefined ? parsed.kid : undefined;
      if (explicitKid !== undefined && !isValidKeyId(explicitKid)) {
        return { ok: false, code: "direct_tokens_unconfigured" };
      }
      primary = await importSigningPrivateKeyFromPem(pem, explicitKid);
    }
  } else if (rawPrivate.includes("-----BEGIN PRIVATE KEY-----")) {
    primary = await importSigningPrivateKeyFromPem(rawPrivate);
  }

  if (!primary) {
    return { ok: false, code: "direct_tokens_unconfigured" };
  }

  const extra = await parseAdditionalVerifyKeys(config.DIRECT_TOKEN_VERIFY_PUBLIC_KEYS);
  if (extra === null) {
    return { ok: false, code: "direct_tokens_unconfigured" };
  }

  if (extra[primary.kid] !== undefined && extra[primary.kid] !== primary.rawPublicKeyB64u) {
    return { ok: false, code: "direct_tokens_unconfigured" };
  }

  const publicKeys: Record<string, string> = {
    ...extra,
    [primary.kid]: primary.rawPublicKeyB64u,
  };

  return {
    ok: true,
    keyring: {
      kid: primary.kid,
      signingKey: primary.signingKey,
      publicKeys,
    },
  };
}

// ---------------------------------------------------------------------------
// Signing & Verification: Direct Tokens (`dt1.<payload>.<sig>`)
// ---------------------------------------------------------------------------

export function validateDirectTokenClaims(value: unknown): DirectTokenClaims | null {
  if (!isRecord(value)) return null;
  if (value.v !== 1) return null;
  if (!isValidKeyId(value.kid)) return null;
  if (!isDirectTokenId(value.jti)) return null;
  if (typeof value.iss !== "string" || value.iss.trim().length === 0 || value.iss.length > 256) return null;
  const callerDevice = typeof value.caller_device_id === "string" ? normalizeDeviceId(value.caller_device_id) : null;
  if (callerDevice === null || callerDevice !== value.caller_device_id) return null;
  const targetDevice = typeof value.target_device_id === "string" ? normalizeDeviceId(value.target_device_id) : null;
  if (targetDevice === null || targetDevice !== value.target_device_id) return null;
  if (!isValidTailnetIdentifier(value.caller_tailnet_node_id)) return null;
  if (!isValidTailnetIdentifier(value.caller_tailnet_user_id)) return null;
  if (typeof value.iat_ms !== "number" || !Number.isSafeInteger(value.iat_ms) || value.iat_ms < 0) return null;
  if (typeof value.exp_ms !== "number" || !Number.isSafeInteger(value.exp_ms) || value.exp_ms <= value.iat_ms) return null;
  if (value.exp_ms - value.iat_ms > MAX_DIRECT_TOKEN_TTL_MS) return null;
  if (
    typeof value.min_revocation_seq !== "number"
    || !Number.isSafeInteger(value.min_revocation_seq)
    || value.min_revocation_seq < 0
  ) {
    return null;
  }
  return {
    v: 1,
    kid: value.kid,
    jti: value.jti,
    iss: value.iss,
    caller_device_id: callerDevice,
    caller_tailnet_node_id: value.caller_tailnet_node_id,
    caller_tailnet_user_id: value.caller_tailnet_user_id,
    target_device_id: targetDevice,
    iat_ms: value.iat_ms,
    exp_ms: value.exp_ms,
    min_revocation_seq: value.min_revocation_seq,
  };
}

export async function signDirectToken(
  signingKey: CryptoKey,
  claims: DirectTokenClaims,
): Promise<string> {
  const validated = validateDirectTokenClaims(claims);
  if (!validated) throw new Error("invalid direct token claims");
  const payloadB64 = base64urlEncode(enc.encode(JSON.stringify(validated)));
  const signingInput = `${DIRECT_TOKEN_PREFIX_TAG}.${payloadB64}`;
  const signature = new Uint8Array(
    await crypto.subtle.sign({ name: "Ed25519" }, signingKey, enc.encode(signingInput)),
  );
  return `${signingInput}.${base64urlEncode(signature)}`;
}

export async function verifyDirectToken(
  token: string,
  publicKeys: Readonly<Record<string, string>>,
  options?: { nowMs?: number },
): Promise<DirectTokenVerifyResult> {
  if (typeof token !== "string") return { ok: false, code: "malformed" };
  const parts = token.split(".");
  if (parts.length !== 3 || parts[0] !== DIRECT_TOKEN_PREFIX_TAG) {
    return { ok: false, code: "malformed" };
  }
  if (!B64URL_RE.test(parts[1]) || !B64URL_RE.test(parts[2])) {
    return { ok: false, code: "malformed" };
  }

  let parsed: unknown;
  let sigBytes: Uint8Array;
  try {
    parsed = JSON.parse(dec.decode(base64urlDecode(parts[1])));
    sigBytes = base64urlDecode(parts[2]);
  } catch {
    return { ok: false, code: "malformed" };
  }
  if (sigBytes.byteLength !== ED25519_SIGNATURE_BYTES) {
    return { ok: false, code: "malformed" };
  }

  const claims = validateDirectTokenClaims(parsed);
  if (!claims) return { ok: false, code: "invalid_claims" };

  const rawPubB64u = Object.prototype.hasOwnProperty.call(publicKeys, claims.kid)
    ? publicKeys[claims.kid]
    : undefined;
  if (typeof rawPubB64u !== "string") return { ok: false, code: "bad_kid" };

  let verifyKey: CryptoKey;
  try {
    const pubBytes = base64urlDecode(rawPubB64u);
    if (pubBytes.byteLength !== ED25519_RAW_PUBLIC_KEY_BYTES) return { ok: false, code: "bad_kid" };
    verifyKey = await crypto.subtle.importKey("raw", pubBytes, { name: "Ed25519" }, false, ["verify"]);
  } catch {
    return { ok: false, code: "bad_kid" };
  }

  const signingInput = enc.encode(`${DIRECT_TOKEN_PREFIX_TAG}.${parts[1]}`);
  const valid = await crypto.subtle.verify({ name: "Ed25519" }, verifyKey, sigBytes, signingInput);
  if (!valid) return { ok: false, code: "bad_signature" };

  if (options?.nowMs !== undefined) {
    if (options.nowMs < claims.iat_ms - DIRECT_TOKEN_CLOCK_SKEW_MS) {
      return { ok: false, code: "not_yet_valid" };
    }
    if (options.nowMs >= claims.exp_ms) {
      return { ok: false, code: "expired" };
    }
  }

  return { ok: true, claims };
}

// ---------------------------------------------------------------------------
// Signing & Verification: Revocation Snapshots (`ds1.<snapshot>.<sig>`)
// ---------------------------------------------------------------------------

export function validateDirectRevocationSnapshot(value: unknown): DirectRevocationSnapshot | null {
  if (!isRecord(value)) return null;
  if (value.v !== 1) return null;
  if (!isValidKeyId(value.kid)) return null;
  if (typeof value.iss !== "string" || value.iss.trim().length === 0 || value.iss.length > 256) return null;
  const targetDevice = typeof value.target_device_id === "string" ? normalizeDeviceId(value.target_device_id) : null;
  if (targetDevice === null || targetDevice !== value.target_device_id) return null;
  if (typeof value.target_device_active !== "boolean") return null;
  if (
    typeof value.revocation_seq !== "number"
    || !Number.isSafeInteger(value.revocation_seq)
    || value.revocation_seq < 0
  ) {
    return null;
  }
  if (typeof value.issued_at_ms !== "number" || !Number.isSafeInteger(value.issued_at_ms) || value.issued_at_ms < 0) {
    return null;
  }
  if (
    typeof value.valid_until_ms !== "number"
    || value.valid_until_ms !== value.issued_at_ms + DIRECT_REVOCATION_SNAPSHOT_TTL_MS
  ) {
    return null;
  }
  if (typeof value.deny_all !== "boolean") return null;
  if (!Array.isArray(value.revoked_token_digests) || value.revoked_token_digests.length > MAX_REVOKED_TOKEN_DIGESTS) {
    return null;
  }
  const revokedTokenDigests: string[] = [];
  for (const digest of value.revoked_token_digests) {
    if (typeof digest !== "string" || !/^[0-9a-f]{64}$/.test(digest)) return null;
    revokedTokenDigests.push(digest);
  }
  if (
    !Array.isArray(value.revoked_caller_device_ids)
    || value.revoked_caller_device_ids.length > MAX_REVOKED_CALLER_DEVICE_IDS
  ) {
    return null;
  }
  const revokedCallerDeviceIds: string[] = [];
  for (const id of value.revoked_caller_device_ids) {
    const normalized = typeof id === "string" ? normalizeDeviceId(id) : null;
    if (normalized === null || normalized !== id) return null;
    revokedCallerDeviceIds.push(normalized);
  }

  return {
    v: 1,
    kid: value.kid,
    iss: value.iss,
    target_device_id: targetDevice,
    target_device_active: value.target_device_active,
    revocation_seq: value.revocation_seq,
    issued_at_ms: value.issued_at_ms,
    valid_until_ms: value.valid_until_ms,
    deny_all: value.deny_all,
    revoked_token_digests: revokedTokenDigests,
    revoked_caller_device_ids: revokedCallerDeviceIds,
  };
}

export async function signDirectRevocationSnapshot(
  signingKey: CryptoKey,
  snapshot: DirectRevocationSnapshot,
): Promise<string> {
  const validated = validateDirectRevocationSnapshot(snapshot);
  if (!validated) throw new Error("invalid direct revocation snapshot");
  const payloadB64 = base64urlEncode(enc.encode(JSON.stringify(validated)));
  const signingInput = `${DIRECT_SNAPSHOT_PREFIX_TAG}.${payloadB64}`;
  const signature = new Uint8Array(
    await crypto.subtle.sign({ name: "Ed25519" }, signingKey, enc.encode(signingInput)),
  );
  return `${signingInput}.${base64urlEncode(signature)}`;
}

export async function verifyDirectRevocationSnapshot(
  envelope: string,
  publicKeys: Readonly<Record<string, string>>,
  options?: { nowMs?: number },
): Promise<DirectRevocationSnapshotVerifyResult> {
  if (typeof envelope !== "string") return { ok: false, code: "malformed" };
  const parts = envelope.split(".");
  if (parts.length !== 3 || parts[0] !== DIRECT_SNAPSHOT_PREFIX_TAG) {
    return { ok: false, code: "malformed" };
  }
  if (!B64URL_RE.test(parts[1]) || !B64URL_RE.test(parts[2])) {
    return { ok: false, code: "malformed" };
  }

  let parsed: unknown;
  let sigBytes: Uint8Array;
  try {
    parsed = JSON.parse(dec.decode(base64urlDecode(parts[1])));
    sigBytes = base64urlDecode(parts[2]);
  } catch {
    return { ok: false, code: "malformed" };
  }
  if (sigBytes.byteLength !== ED25519_SIGNATURE_BYTES) {
    return { ok: false, code: "malformed" };
  }

  const snapshot = validateDirectRevocationSnapshot(parsed);
  if (!snapshot) return { ok: false, code: "invalid_snapshot" };

  const rawPubB64u = Object.prototype.hasOwnProperty.call(publicKeys, snapshot.kid)
    ? publicKeys[snapshot.kid]
    : undefined;
  if (typeof rawPubB64u !== "string") return { ok: false, code: "bad_kid" };

  let verifyKey: CryptoKey;
  try {
    const pubBytes = base64urlDecode(rawPubB64u);
    if (pubBytes.byteLength !== ED25519_RAW_PUBLIC_KEY_BYTES) return { ok: false, code: "bad_kid" };
    verifyKey = await crypto.subtle.importKey("raw", pubBytes, { name: "Ed25519" }, false, ["verify"]);
  } catch {
    return { ok: false, code: "bad_kid" };
  }

  const signingInput = enc.encode(`${DIRECT_SNAPSHOT_PREFIX_TAG}.${parts[1]}`);
  const valid = await crypto.subtle.verify({ name: "Ed25519" }, verifyKey, sigBytes, signingInput);
  if (!valid) return { ok: false, code: "bad_signature" };

  if (options?.nowMs !== undefined && options.nowMs > snapshot.valid_until_ms) {
    return { ok: false, code: "expired" };
  }

  return { ok: true, snapshot };
}
