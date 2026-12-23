import { base64urlEncode } from "./device-ed25519.js";

export const STATELESS_CHALLENGE_VERSION_BYTE = 0x53; // 'S'
export const STATELESS_CHALLENGE_MAX_TTL_SECONDS = 30;
export const STATELESS_CHALLENGE_MIN_TTL_SECONDS = 15;
export const STATELESS_CHALLENGE_FUTURE_SKEW_MS = 5_000;
export const STATELESS_CHALLENGE_DOMAIN = "herdr-stateless-challenge-v1";

const STATELESS_CHALLENGE_RE = /^chl_53[0-9a-f]{30}$/;
const enc = new TextEncoder();

export function isStatelessChallengeId(id: unknown): id is string {
  return typeof id === "string" && STATELESS_CHALLENGE_RE.test(id);
}

export function parseStatelessChallengeId(
  id: string,
): { issuedAtMs: number; ttlSeconds: number; expiresAtMs: number } | null {
  if (!isStatelessChallengeId(id)) return null;
  const hex = id.slice(4);
  if (hex.length !== 32) return null;
  const version = Number.parseInt(hex.slice(0, 2), 16);
  if (version !== STATELESS_CHALLENGE_VERSION_BYTE) return null;
  const issuedSec = Number.parseInt(hex.slice(2, 10), 16);
  const ttlSeconds = Number.parseInt(hex.slice(10, 12), 16);
  if (
    !Number.isSafeInteger(issuedSec)
    || !Number.isSafeInteger(ttlSeconds)
    || ttlSeconds < STATELESS_CHALLENGE_MIN_TTL_SECONDS
    || ttlSeconds > STATELESS_CHALLENGE_MAX_TTL_SECONDS
  ) {
    return null;
  }
  return {
    issuedAtMs: issuedSec * 1000,
    ttlSeconds,
    expiresAtMs: (issuedSec + ttlSeconds) * 1000,
  };
}

export async function deriveStatelessChallengeNonce(
  secret: string,
  input: {
    challengeId: string;
    workstationId: string;
    boundHost: string;
    purpose: "authenticate";
  },
): Promise<string> {
  const key = await crypto.subtle.importKey(
    "raw",
    enc.encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const message = `${STATELESS_CHALLENGE_DOMAIN}\n${input.challengeId}\n${input.workstationId}\n${input.boundHost.trim().toLowerCase()}\n${input.purpose}`;
  const mac = await crypto.subtle.sign("HMAC", key, enc.encode(message));
  return base64urlEncode(new Uint8Array(mac));
}

export async function issueStatelessAuthChallenge(
  secret: string,
  input: {
    workstationId: string;
    boundHost: string;
    ttlSeconds?: number;
    nowMs?: number;
  },
): Promise<{
  ok: true;
  challenge_id: string;
  nonce: string;
  workstation_id: string;
  host: string;
  purpose: "authenticate";
  issued_at_ms: number;
  expires_at_ms: number;
}> {
  const requestedTtl = input.ttlSeconds === undefined ? STATELESS_CHALLENGE_MAX_TTL_SECONDS : Math.trunc(input.ttlSeconds);
  const ttlSeconds = Math.min(
    Math.max(requestedTtl, STATELESS_CHALLENGE_MIN_TTL_SECONDS),
    STATELESS_CHALLENGE_MAX_TTL_SECONDS,
  );
  const nowMs = input.nowMs ?? Date.now();
  const issuedSec = Math.floor(nowMs / 1000);
  const buf = new Uint8Array(16);
  buf[0] = STATELESS_CHALLENGE_VERSION_BYTE;
  buf[1] = (issuedSec >>> 24) & 0xff;
  buf[2] = (issuedSec >>> 16) & 0xff;
  buf[3] = (issuedSec >>> 8) & 0xff;
  buf[4] = issuedSec & 0xff;
  buf[5] = ttlSeconds & 0xff;
  crypto.getRandomValues(buf.subarray(6));

  let hex = "";
  for (const byte of buf) {
    hex += byte.toString(16).padStart(2, "0");
  }
  const challengeId = `chl_${hex}`;
  const boundHost = input.boundHost.trim().toLowerCase();
  const nonce = await deriveStatelessChallengeNonce(secret, {
    challengeId,
    workstationId: input.workstationId,
    boundHost,
    purpose: "authenticate",
  });
  return {
    ok: true,
    challenge_id: challengeId,
    nonce,
    workstation_id: input.workstationId,
    host: boundHost,
    purpose: "authenticate",
    issued_at_ms: issuedSec * 1000,
    expires_at_ms: (issuedSec + ttlSeconds) * 1000,
  };
}
