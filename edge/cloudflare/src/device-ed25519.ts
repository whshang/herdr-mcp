/**
 * device-ed25519.ts — pure WebCrypto + BigInt strict Ed25519 verification
 * and canonical signing-input builders for Pair-Ed25519.
 *
 * Security invariants (1A):
 *  - Zero external npm dependencies; runs identically in Node 24+/26 and
 *    Cloudflare Workers (`workerd`).
 *  - Enforces strict checks equivalent to `ed25519-dalek::verify_strict`:
 *    rejects non-canonical base64url, non-canonical 32-byte y >= p, negative
 *    zero, off-curve points, all 8 low-order / torsion-subgroup points
 *    ([8]P == O) for BOTH public key A and signature R, and non-canonical
 *    scalars S >= L.
 */

export const ED25519_PUBLIC_KEY_BYTES = 32;
export const ED25519_SIGNATURE_BYTES = 64;
export const ED25519_PUBLIC_KEY_B64U_LEN = 43;
export const ED25519_SIGNATURE_B64U_LEN = 86;
export const EMPTY_BODY_SHA256 =
  "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

const B64URL_STRICT_RE = /^[A-Za-z0-9_-]+$/;
const B64URL_CHARS = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const B64URL_REV = (() => {
  const map = new Map<string, number>();
  for (let i = 0; i < B64URL_CHARS.length; i += 1) {
    map.set(B64URL_CHARS[i], i);
  }
  return map;
})();

const P = (1n << 255n) - 19n;
const L = (1n << 252n) + 27742317777372353535851937790883648493n;
const D =
  37095705934669439343138083508754565189542113879843219016388785533085940283555n;
const SQRT_M1 =
  19681161376707505956807079304988542015446066515923890162744021073123829784752n;

const enc = new TextEncoder();

export interface Ed25519ExtendedPoint {
  X: bigint;
  Y: bigint;
  Z: bigint;
  T: bigint;
}

function mod(a: bigint, m = P): bigint {
  const r = a % m;
  return r >= 0n ? r : r + m;
}

function modPow(base: bigint, exp: bigint, m = P): bigint {
  let result = 1n;
  let b = mod(base, m);
  let e = exp;
  while (e > 0n) {
    if ((e & 1n) === 1n) result = (result * b) % m;
    e >>= 1n;
    b = (b * b) % m;
  }
  return result;
}

function bytesToHex(bytes: Uint8Array): string {
  let out = "";
  for (const byte of bytes) out += byte.toString(16).padStart(2, "0");
  return out;
}

export function base64urlEncode(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

/**
 * Decode a fixed-size unpadded base64url string and verify round-trip
 * canonical encoding (rejects `=`, whitespace, wrong length, and non-zero
 * trailing unused bits).
 */
export function decodeCanonicalBase64urlFixed(
  input: unknown,
  expectedBytes: number,
): Uint8Array | null {
  if (typeof input !== "string") return null;
  const expectedLen = Math.ceil((expectedBytes * 8) / 6);
  if (input.length !== expectedLen || !B64URL_STRICT_RE.test(input)) {
    return null;
  }
  const out = new Uint8Array(expectedBytes);
  let buffer = 0;
  let bits = 0;
  let offset = 0;
  for (const ch of input) {
    const v = B64URL_REV.get(ch);
    if (v === undefined) return null;
    buffer = (buffer << 6) | v;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      if (offset >= expectedBytes) return null;
      out[offset] = (buffer >> bits) & 0xff;
      offset += 1;
    }
  }
  if (offset !== expectedBytes) return null;
  if (base64urlEncode(out) !== input) return null;
  return out;
}

function readLittleEndianBigInt(bytes: Uint8Array): bigint {
  let acc = 0n;
  for (let i = bytes.length - 1; i >= 0; i -= 1) {
    acc = (acc << 8n) | BigInt(bytes[i]);
  }
  return acc;
}

function doubleExtendedPoint(pt: Ed25519ExtendedPoint): Ed25519ExtendedPoint {
  const { X, Y, Z } = pt;
  const A = mod(X * X);
  const B = mod(Y * Y);
  const C = mod(2n * Z * Z);
  const H = mod(A + B);
  const E = mod(H - mod((X + Y) * (X + Y)));
  const G = mod(A - B);
  const F = mod(C + G);
  return {
    X: mod(E * F),
    Y: mod(G * H),
    Z: mod(F * G),
    T: mod(E * H),
  };
}

function isExtendedIdentity(pt: Ed25519ExtendedPoint): boolean {
  return mod(pt.X) === 0n && mod(pt.Y) === mod(pt.Z);
}

/**
 * Strictly decode a 32-byte compressed Edwards25519 point:
 * - rejects non-canonical y >= p
 * - rejects off-curve points
 * - rejects non-canonical negative zero (x === 0 && sign === 1)
 * - rejects all 8 torsion-subgroup / low-order points ([8]P == O)
 */
export function decodeEd25519PointStrict(
  bytes: Uint8Array,
): Ed25519ExtendedPoint | null {
  if (bytes.byteLength !== ED25519_PUBLIC_KEY_BYTES) return null;
  const sign = (bytes[31] >> 7) & 1;
  let y = 0n;
  for (let i = 31; i >= 0; i -= 1) {
    const b = i === 31 ? bytes[i] & 0x7f : bytes[i];
    y = (y << 8n) | BigInt(b);
  }
  if (y >= P) return null;

  const y2 = mod(y * y);
  const u = mod(y2 - 1n);
  const v = mod(D * y2 + 1n);
  const v3 = mod(mod(v * v) * v);
  const v7 = mod(mod(v3 * v3) * v);
  let x = mod(mod(u * v3) * modPow(mod(u * v7), (P - 5n) / 8n));
  const vx2 = mod(v * mod(x * x));
  if (vx2 !== u) {
    if (vx2 === mod(-u)) {
      x = mod(x * SQRT_M1);
    } else {
      return null;
    }
  }
  if (x === 0n && sign === 1) return null;
  if ((x & 1n) !== BigInt(sign)) {
    x = mod(P - x);
  }
  const x2 = mod(x * x);
  const lhs = mod(y2 - x2);
  const rhs = mod(1n + mod(D * x2 * y2));
  if (lhs !== rhs) return null;

  const pt: Ed25519ExtendedPoint = { X: x, Y: y, Z: 1n, T: mod(x * y) };
  const eightP = doubleExtendedPoint(
    doubleExtendedPoint(doubleExtendedPoint(pt)),
  );
  if (isExtendedIdentity(eightP)) return null;
  return pt;
}

export function isCanonicalEd25519Scalar(sBytes: Uint8Array): boolean {
  if (sBytes.byteLength !== 32) return false;
  const s = readLittleEndianBigInt(sBytes);
  return s >= 0n && s < L;
}

export function parseEd25519PublicKeyStrict(b64u: unknown): Uint8Array | null {
  const raw = decodeCanonicalBase64urlFixed(b64u, ED25519_PUBLIC_KEY_BYTES);
  if (!raw) return null;
  return decodeEd25519PointStrict(raw) !== null ? raw : null;
}

export function isValidEd25519PublicKeyB64uStrict(b64u: unknown): b64u is string {
  return parseEd25519PublicKeyStrict(b64u) !== null;
}

export function parseEd25519SignatureStrict(b64u: unknown): Uint8Array | null {
  const raw = decodeCanonicalBase64urlFixed(b64u, ED25519_SIGNATURE_BYTES);
  if (!raw) return null;
  if (decodeEd25519PointStrict(raw.subarray(0, 32)) === null) return null;
  if (!isCanonicalEd25519Scalar(raw.subarray(32, 64))) return null;
  return raw;
}

/**
 * Strict Ed25519 signature verification equivalent to
 * `ed25519-dalek::verify_strict`.
 */
export async function verifyEd25519Strict(
  pubBytes: Uint8Array,
  sigBytes: Uint8Array,
  messageBytes: Uint8Array,
): Promise<boolean> {
  if (pubBytes.byteLength !== ED25519_PUBLIC_KEY_BYTES) return false;
  if (sigBytes.byteLength !== ED25519_SIGNATURE_BYTES) return false;
  if (decodeEd25519PointStrict(pubBytes) === null) return false;
  if (decodeEd25519PointStrict(sigBytes.subarray(0, 32)) === null) return false;
  if (!isCanonicalEd25519Scalar(sigBytes.subarray(32, 64))) return false;
  try {
    const pubCopy = new Uint8Array(pubBytes);
    const sigCopy = new Uint8Array(sigBytes);
    const msgCopy = new Uint8Array(messageBytes);
    const key = await crypto.subtle.importKey(
      "raw",
      pubCopy,
      { name: "Ed25519" },
      false,
      ["verify"],
    );
    return await crypto.subtle.verify(
      { name: "Ed25519" },
      key,
      sigCopy,
      msgCopy,
    );
  } catch {
    return false;
  }
}

export async function sha256HexBytes(bytes: Uint8Array): Promise<string> {
  const copy = new Uint8Array(bytes);
  const digest = await crypto.subtle.digest("SHA-256", copy);
  return bytesToHex(new Uint8Array(digest));
}

export async function ed25519PublicKeyFingerprint(
  rawPubBytes: Uint8Array,
): Promise<string> {
  return sha256HexBytes(rawPubBytes);
}

export type DeviceAuthChallengePurpose = "authenticate" | "ws_link" | "self_claim";

export function buildDeviceAuthSigningInput(params: {
  purpose: DeviceAuthChallengePurpose;
  host: string;
  method: string;
  path: string;
  workstationId: string;
  challengeId: string;
  nonce: string;
  bodySha256: string;
}): Uint8Array {
  return enc.encode(
    [
      "herdr-device-auth-v1",
      `purpose=${params.purpose}`,
      `host=${params.host.toLowerCase()}`,
      `method=${params.method.toUpperCase()}`,
      `path=${params.path}`,
      `workstation_id=${params.workstationId}`,
      `challenge_id=${params.challengeId}`,
      `nonce=${params.nonce}`,
      `body_sha256=${params.bodySha256.toLowerCase()}`,
    ].join("\n"),
  );
}

export function buildDirectPairPopSigningInput(params: {
  host: string;
  workerContext: string;
  pairingId: string;
  publicKeyB64u: string;
}): Uint8Array {
  return enc.encode(
    [
      "herdr-direct-pair-pop-v1",
      `host=${params.host.toLowerCase()}`,
      `worker_context=${params.workerContext}`,
      `pairing_id=${params.pairingId}`,
      `public_key=${params.publicKeyB64u}`,
    ].join("\n"),
  );
}
