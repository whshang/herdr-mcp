/**
 * Herdr Relay v1 — Stateless Deno Reference Reverse Proxy
 *
 * Dedicated narrow authenticated reverse proxy for Herdr Link WebSocket connections.
 * Forwards WSS traffic exclusively to verified Herdr *.workers.dev upstreams.
 *
 * Protocol & Security Contract:
 *   1. Upstream-first: The relay connects and handshakes with the upstream Worker
 *      WebSocket BEFORE upgrading the client. If upstream rejects auth or fails,
 *      the client receives HTTP 502/401, never a false 101 Switching Protocols.
 *   2. Upstream Verification: Before WS connection, performs GET https://<host>/health
 *      with redirect: manual to verify `service: "herdr-edge-prod"`.
 *   3. Strict Path: /v1/<workers.dev-host>/ws/<Herdr workstation identifier>
 *   4. Subprotocols: Exactly `herdr-link.v1` and `herdr-auth.<hex>` (even length, <= 1024 hex).
 *   5. Frame budget: Strict 1 MiB max frame size. Oversized frames trigger close 1009.
 */

export const RELAY_SERVICE_NAME = "herdr-relay-deno";
export const RELAY_SERVICE_VERSION = "0.4.5";
export const LINK_SUBPROTOCOL = "herdr-link.v1";
export const AUTH_SUBPROTOCOL_PREFIX = "herdr-auth.";
export const SIG_SUBPROTOCOL_PREFIX = "herdr-sig.v1.";
export const ED25519_AUTH_SCHEME = "ed25519-v1";
export const WORKERS_DEV_SUFFIX = ".workers.dev";
export const MAX_FRAME_BYTES = 1024 * 1024; // 1 MiB
export const MAX_AUTH_HEX_LEN = 1024; // 512 bytes * 2 hex chars
export const HEALTH_PROBE_TIMEOUT_MS = 3_000;
export const MAX_HEALTH_RESPONSE_BYTES = 64 * 1024;
export const PAIRING_RELAY_PATH_HEADER = "x-herdr-relay-path";
export const PAIRING_RELAY_PATH_VALUE = "pairing.v1";
export const AUTH_CHALLENGE_RELAY_PATH_VALUE = "auth-challenge.v1";
export const MAX_PAIRING_BODY_BYTES = 8 * 1024; // 8 KiB
export const MAX_AUTH_CHALLENGE_BODY_BYTES = 4 * 1024; // 4 KiB
export const MAX_PAIRING_RESPONSE_BYTES = 64 * 1024; // 64 KiB
export const PAIRING_UPSTREAM_TIMEOUT_MS = 15_000;
export const PAIRING_ALLOWED_HOSTS_ENV = "HERDR_RELAY_PAIRING_ALLOWED_HOSTS";
export const AUTH_ALLOWED_HOSTS_ENV = "HERDR_RELAY_AUTH_ALLOWED_HOSTS";
/**
 * Deployer-owned static allowlist of production Edge hosts served by the
 * embedded relay pool (`default_embedded_relays` consumers). Override or clear
 * via `HERDR_RELAY_PAIRING_ALLOWED_HOSTS` (comma-separated bare hostnames;
 * empty string disables the pairing route while keeping WSS unchanged).
 */
export const DEFAULT_PAIRING_ALLOWED_UPSTREAMS: readonly string[] = [
  "herdr-edge-prod.whshang.workers.dev",
  "herdr-mcp.agentforme.cc.cd",
];
export const DEFAULT_PAIRING_RATE_LIMITS = {
  windowMs: 60_000,
  maxRequestsPerIpPerWindow: 10,
  maxRequestsPerUpstreamPerWindow: 60,
  maxGlobalConcurrency: 16,
  maxUpstreamConcurrency: 8,
  maxTrackedClients: 2_048,
} as const;
export const EXPECTED_RUNTIME_CONTRACT_EPOCH = 5;
export const EXPECTED_RUNTIME_CONTRACT_HASH =
  "sha256:fb1925844e873f12b609232890788c6297474433ac4bc7f003d73b1a3a60f030";
/** Runtime baselines accepted during the Edge rollout window (epochs 7 and 6,
 *  the live v5 baseline, epoch 4, and frozen epoch 2). */
export const COMPATIBLE_RUNTIME_CONTRACTS = [
  {
    epoch: 7,
    hash:
      "sha256:6fa3ce18830cacf928fd9b5a22bcbead949510dea33c3d2e799e2c9cbad075e1",
  },
  {
    epoch: 6,
    hash:
      "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e",
  },
  {
    epoch: EXPECTED_RUNTIME_CONTRACT_EPOCH,
    hash: EXPECTED_RUNTIME_CONTRACT_HASH,
  },
  {
    epoch: 4,
    hash:
      "sha256:1f4d272cedb3334b3e17e08080793f6ed81a03dccffba2f6434f149b10e2e135",
  },
  {
    epoch: 2,
    hash:
      "sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8",
  },
] as const;
const COMPATIBLE_EPOCHS = COMPATIBLE_RUNTIME_CONTRACTS.map((c) => c.epoch);

// Relay Protocol v1 workstation identity grammar. This intentionally accepts
// legacy installed ids such as `prod-real-runtime` as well as canonical
// `dev_<ULID>` ids; the upstream Worker credential is still authoritative.
const WORKSTATION_ID_REGEX = /^[A-Za-z0-9][A-Za-z0-9._:-]{0,63}$/;
// Subdomain of workers.dev: labels containing [a-z0-9-], ending with .workers.dev
const WORKERS_DEV_HOST_REGEX =
  /^[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)*\.workers\.dev$/i;
// Valid hex string: even length, <= 1024 chars
const AUTH_HEX_REGEX = /^[0-9a-fA-F]+$/;
// Strict bare DNS hostname (no scheme, port, path, wildcards, or userinfo)
const BARE_HOSTNAME_REGEX =
  /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$/;
const PAIRING_ALLOWED_BODY_KEYS = new Set(["pairing_id", "code", "name"]);
const AUTH_CHALLENGE_ALLOWED_BODY_KEYS = new Set([
  "workstation_id",
  "purpose",
  "ttl_seconds",
]);
const EDGE_WORKSTATION_ID_REGEX = /^[A-Za-z0-9_.-]{1,64}$/;
const SIG_SUBPROTOCOL_REGEX =
  /^herdr-sig\.v1\.(chl_[0-9a-f]{32})\.([A-Za-z0-9_-]{86})$/;
const CHALLENGE_ID_REGEX = /^chl_[0-9a-f]{32}$/;
const ED25519_SIG_B64U_REGEX = /^[A-Za-z0-9_-]{86}$/;

export interface PairingRateLimitConfig {
  windowMs?: number;
  maxRequestsPerIpPerWindow?: number;
  maxRequestsPerUpstreamPerWindow?: number;
  maxGlobalConcurrency?: number;
  maxUpstreamConcurrency?: number;
  maxTrackedClients?: number;
  now?: () => number;
}

export type PairingLeaseResult =
  | { ok: true; release: () => void }
  | { ok: false; retryAfterSeconds: number };

export interface PairingRateLimiter {
  acquire(clientIp: string, upstreamHost: string): PairingLeaseResult;
}

/**
 * Create an in-memory per-IP, per-upstream, and global-concurrency limiter for
 * the narrow pairing-consume route.
 */
export function createPairingRateLimiter(
  config?: PairingRateLimitConfig,
): PairingRateLimiter {
  const windowMs = config?.windowMs ?? DEFAULT_PAIRING_RATE_LIMITS.windowMs;
  const maxPerIp = config?.maxRequestsPerIpPerWindow ??
    DEFAULT_PAIRING_RATE_LIMITS.maxRequestsPerIpPerWindow;
  const maxPerUpstream = config?.maxRequestsPerUpstreamPerWindow ??
    DEFAULT_PAIRING_RATE_LIMITS.maxRequestsPerUpstreamPerWindow;
  const maxGlobalConcurrency = config?.maxGlobalConcurrency ??
    DEFAULT_PAIRING_RATE_LIMITS.maxGlobalConcurrency;
  const maxUpstreamConcurrency = config?.maxUpstreamConcurrency ??
    DEFAULT_PAIRING_RATE_LIMITS.maxUpstreamConcurrency;
  const maxTrackedClients = config?.maxTrackedClients ??
    DEFAULT_PAIRING_RATE_LIMITS.maxTrackedClients;
  const nowFn = config?.now ?? (() => Date.now());

  const ipWindows = new Map<string, number[]>();
  const upstreamWindows = new Map<string, number[]>();
  const upstreamInFlight = new Map<string, number>();
  let globalInFlight = 0;

  function pruneWindow(timestamps: number[], cutoff: number): number[] {
    let firstValid = 0;
    while (firstValid < timestamps.length && timestamps[firstValid] <= cutoff) {
      firstValid++;
    }
    return firstValid > 0 ? timestamps.slice(firstValid) : timestamps;
  }

  function pruneIdleBuckets(cutoff: number): void {
    for (const [key, stamps] of ipWindows) {
      const active = pruneWindow(stamps, cutoff);
      if (active.length === 0) {
        ipWindows.delete(key);
      } else if (active !== stamps) {
        ipWindows.set(key, active);
      }
    }
    // Bound memory under distributed IP floods by evicting oldest buckets.
    while (ipWindows.size > maxTrackedClients) {
      const oldestKey = ipWindows.keys().next().value;
      if (oldestKey === undefined) break;
      ipWindows.delete(oldestKey);
    }
  }

  return {
    acquire(clientIp: string, upstreamHost: string): PairingLeaseResult {
      const now = nowFn();
      const cutoff = now - windowMs;

      if (globalInFlight >= maxGlobalConcurrency) {
        return { ok: false, retryAfterSeconds: 1 };
      }
      const hostInFlight = upstreamInFlight.get(upstreamHost) ?? 0;
      if (hostInFlight >= maxUpstreamConcurrency) {
        return { ok: false, retryAfterSeconds: 1 };
      }

      const ipStamps = pruneWindow(ipWindows.get(clientIp) ?? [], cutoff);
      if (ipStamps.length >= maxPerIp) {
        ipWindows.set(clientIp, ipStamps);
        const retryMs = Math.max(1_000, ipStamps[0] + windowMs - now);
        return { ok: false, retryAfterSeconds: Math.ceil(retryMs / 1_000) };
      }

      const hostStamps = pruneWindow(
        upstreamWindows.get(upstreamHost) ?? [],
        cutoff,
      );
      if (hostStamps.length >= maxPerUpstream) {
        upstreamWindows.set(upstreamHost, hostStamps);
        const retryMs = Math.max(1_000, hostStamps[0] + windowMs - now);
        return { ok: false, retryAfterSeconds: Math.ceil(retryMs / 1_000) };
      }

      if (ipWindows.size >= maxTrackedClients && !ipWindows.has(clientIp)) {
        pruneIdleBuckets(cutoff);
      }

      ipStamps.push(now);
      ipWindows.set(clientIp, ipStamps);
      hostStamps.push(now);
      upstreamWindows.set(upstreamHost, hostStamps);

      globalInFlight += 1;
      upstreamInFlight.set(upstreamHost, hostInFlight + 1);
      let released = false;
      return {
        ok: true,
        release: () => {
          if (released) return;
          released = true;
          globalInFlight = Math.max(0, globalInFlight - 1);
          const current = upstreamInFlight.get(upstreamHost) ?? 0;
          if (current <= 1) {
            upstreamInFlight.delete(upstreamHost);
          } else {
            upstreamInFlight.set(upstreamHost, current - 1);
          }
        },
      };
    },
  };
}

const defaultPairingRateLimiter = createPairingRateLimiter();
const defaultAuthChallengeRateLimiter = createPairingRateLimiter();

export function normalizeBareHostname(raw: string): string | null {
  const trimmed = raw.trim().toLowerCase();
  if (
    trimmed.length === 0 ||
    trimmed.length > 253 ||
    trimmed.includes("%") ||
    trimmed.includes(":") ||
    trimmed.includes("@") ||
    trimmed.includes("/") ||
    trimmed.includes("\\") ||
    !BARE_HOSTNAME_REGEX.test(trimmed)
  ) {
    return null;
  }
  return trimmed;
}

function readEnvSafe(name: string): string | undefined {
  try {
    if (typeof Deno !== "undefined" && typeof Deno.env?.get === "function") {
      return Deno.env.get(name);
    }
  } catch {
    // Missing --allow-env permission falls back to static compiled defaults.
  }
  return undefined;
}

/**
 * Resolve the static pairing upstream allowlist from explicit options, deployer
 * env (`HERDR_RELAY_PAIRING_ALLOWED_HOSTS`), or compiled production defaults.
 */
export function resolvePairingAllowedHosts(
  overrideHosts?: readonly string[],
): Set<string> {
  const rawList: readonly string[] = overrideHosts !== undefined
    ? overrideHosts
    : (() => {
      const envVal = readEnvSafe(PAIRING_ALLOWED_HOSTS_ENV);
      if (envVal === undefined) {
        return DEFAULT_PAIRING_ALLOWED_UPSTREAMS;
      }
      return envVal.split(",");
    })();

  const allowed = new Set<string>();
  for (const entry of rawList) {
    const normalized = normalizeBareHostname(entry);
    if (normalized !== null) {
      allowed.add(normalized);
    }
  }
  return allowed;
}

function pairingJsonResponse(
  body: Record<string, unknown>,
  status: number,
  extraHeaders?: Record<string, string>,
): Response {
  const headers = new Headers({
    "content-type": "application/json",
    "cache-control": "no-store",
    "pragma": "no-cache",
    [PAIRING_RELAY_PATH_HEADER]: PAIRING_RELAY_PATH_VALUE,
  });
  if (extraHeaders) {
    for (const [key, value] of Object.entries(extraHeaders)) {
      headers.set(key, value);
    }
  }
  return new Response(JSON.stringify(body), { status, headers });
}

function isPairingPath(pathname: string): boolean {
  return pathname === "/v1/pairing" || pathname.startsWith("/v1/pairing/");
}

function isAuthChallengePath(pathname: string): boolean {
  return pathname === "/v1/auth" || pathname.startsWith("/v1/auth/");
}

export function resolveAuthChallengeAllowedHosts(
  overrideHosts?: readonly string[],
  pairingFallbackHosts?: readonly string[],
): Set<string> {
  if (overrideHosts !== undefined) {
    return resolvePairingAllowedHosts(overrideHosts);
  }
  if (pairingFallbackHosts !== undefined) {
    return resolvePairingAllowedHosts(pairingFallbackHosts);
  }
  const envVal = readEnvSafe(AUTH_ALLOWED_HOSTS_ENV);
  if (envVal !== undefined) {
    return resolvePairingAllowedHosts(envVal.split(","));
  }
  return resolvePairingAllowedHosts(undefined);
}

function authChallengeJsonResponse(
  body: Record<string, unknown>,
  status: number,
  extraHeaders?: Record<string, string>,
): Response {
  const headers = new Headers({
    "content-type": "application/json",
    "cache-control": "no-store",
    "pragma": "no-cache",
    [PAIRING_RELAY_PATH_HEADER]: AUTH_CHALLENGE_RELAY_PATH_VALUE,
  });
  if (extraHeaders) {
    for (const [key, value] of Object.entries(extraHeaders)) {
      headers.set(key, value);
    }
  }
  return new Response(JSON.stringify(body), { status, headers });
}

function isAllowedRelayOrigin(
  originHeader: string | null,
  requestUrl: URL,
  upstreamHost: string,
  allowLoopbackForTest = false,
): boolean {
  if (originHeader === null) return true;
  const trimmed = originHeader.trim();
  if (!trimmed || trimmed.toLowerCase() === "null") return false;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return false;
  }
  if (
    parsed.origin !== trimmed ||
    parsed.username !== "" ||
    parsed.password !== "" ||
    (parsed.pathname !== "/" && parsed.pathname !== "") ||
    parsed.search !== "" ||
    parsed.hash !== ""
  ) {
    return false;
  }
  if (requestUrl.protocol === "https:") {
    if (parsed.protocol !== "https:") return false;
  } else if (requestUrl.protocol === "http:") {
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return false;
    }
    if (parsed.protocol === "http:" && !allowLoopbackForTest) return false;
  } else {
    return false;
  }
  const originHost = parsed.hostname.toLowerCase();
  return originHost === requestUrl.hostname.toLowerCase() ||
    originHost === upstreamHost;
}

function validateAuthChallengePayload(bytes: Uint8Array): boolean {
  if (bytes.byteLength === 0) return false;
  let text: string;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return false;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    return false;
  }
  if (
    parsed === null || typeof parsed !== "object" || Array.isArray(parsed)
  ) {
    return false;
  }
  const record = parsed as Record<string, unknown>;
  for (const key of Object.keys(record)) {
    if (!AUTH_CHALLENGE_ALLOWED_BODY_KEYS.has(key)) {
      return false;
    }
  }
  if (
    typeof record.workstation_id !== "string" ||
    !EDGE_WORKSTATION_ID_REGEX.test(record.workstation_id)
  ) {
    return false;
  }
  if (
    record.purpose !== undefined &&
    record.purpose !== "authenticate" &&
    record.purpose !== "ws_link" &&
    record.purpose !== "self_claim"
  ) {
    return false;
  }
  if (record.ttl_seconds !== undefined) {
    if (
      typeof record.ttl_seconds !== "number" ||
      !Number.isSafeInteger(record.ttl_seconds) ||
      record.ttl_seconds < 15 ||
      record.ttl_seconds > 120
    ) {
      return false;
    }
  }
  return true;
}

function extractOptionalEd25519ForwardHeaders(
  headers: Headers,
): { ok: true; forward: Record<string, string> } | { ok: false } {
  const forward: Record<string, string> = {};
  const ws = headers.get("x-herdr-workstation");
  if (ws !== null) {
    const trimmedWs = ws.trim();
    if (!EDGE_WORKSTATION_ID_REGEX.test(trimmedWs)) return { ok: false };
    forward["x-herdr-workstation"] = trimmedWs;
  }
  const scheme = headers.get("x-herdr-auth-scheme");
  const challenge = headers.get("x-herdr-auth-challenge");
  const signature = headers.get("x-herdr-auth-signature");
  if (scheme !== null || challenge !== null || signature !== null) {
    const s = scheme?.trim() ?? "";
    const c = challenge?.trim() ?? "";
    const g = signature?.trim() ?? "";
    if (
      s !== ED25519_AUTH_SCHEME ||
      !CHALLENGE_ID_REGEX.test(c) ||
      !ED25519_SIG_B64U_REGEX.test(g)
    ) {
      return { ok: false };
    }
    forward["x-herdr-auth-scheme"] = s;
    forward["x-herdr-auth-challenge"] = c;
    forward["x-herdr-auth-signature"] = g;
  }
  return { ok: true, forward };
}

function hasValidJsonContentType(headerValue: string | null): boolean {
  if (!headerValue) return false;
  const parts = headerValue.split(";").map((part) => part.trim()).filter(
    Boolean,
  );
  if (parts.length === 0 || parts[0].toLowerCase() !== "application/json") {
    return false;
  }
  for (let i = 1; i < parts.length; i++) {
    const eqIndex = parts[i].indexOf("=");
    if (eqIndex < 0) return false;
    const key = parts[i].slice(0, eqIndex).trim().toLowerCase();
    const rawVal = parts[i].slice(eqIndex + 1).trim();
    const val = rawVal.replace(/^"(.*)"$/, "$1").toLowerCase();
    if (key === "charset" && val !== "utf-8" && val !== "utf8") {
      return false;
    }
  }
  return true;
}

async function readStreamBounded(
  stream: ReadableStream<Uint8Array> | null,
  maxBytes: number,
): Promise<
  { ok: true; bytes: Uint8Array<ArrayBuffer> } | {
    ok: false;
    reason: "too_large" | "read_error";
  }
> {
  if (!stream) {
    return { ok: true, bytes: new Uint8Array(0) };
  }
  const reader = stream.getReader();
  const chunks: Uint8Array[] = [];
  let totalBytes = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > maxBytes) {
        await reader.cancel().catch(() => {});
        return { ok: false, reason: "too_large" };
      }
      chunks.push(value);
    }
  } catch {
    await reader.cancel().catch(() => {});
    return { ok: false, reason: "read_error" };
  } finally {
    try {
      reader.releaseLock();
    } catch {
      // ignore
    }
  }
  const result = new Uint8Array(totalBytes);
  let offset = 0;
  for (const chunk of chunks) {
    result.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return { ok: true, bytes: result };
}

function validatePairingPayload(bytes: Uint8Array): boolean {
  if (bytes.byteLength === 0) return false;
  let text: string;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return false;
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    return false;
  }
  if (
    parsed === null || typeof parsed !== "object" || Array.isArray(parsed)
  ) {
    return false;
  }
  const record = parsed as Record<string, unknown>;
  if (
    typeof record.pairing_id !== "string" || typeof record.code !== "string"
  ) {
    return false;
  }
  if (record.name !== undefined && typeof record.name !== "string") {
    return false;
  }
  for (const key of Object.keys(record)) {
    if (!PAIRING_ALLOWED_BODY_KEYS.has(key)) {
      return false;
    }
  }
  return true;
}

/**
 * Wrap a validated request body in a one-shot ReadableStream so Deno's HTTP
 * client (reqwest/hyper) treats the request as non-replayable and never
 * transparently retries a POST after a connection drops post-send.
 */
function createOneShotPairingBody(bytes: Uint8Array<ArrayBuffer>): {
  stream: ReadableStream<Uint8Array<ArrayBuffer>>;
  pullCount: () => number;
} {
  let pulls = 0;
  const stream = new ReadableStream<Uint8Array<ArrayBuffer>>({
    pull(controller) {
      pulls += 1;
      if (pulls === 1) {
        controller.enqueue(bytes);
        controller.close();
        return;
      }
      controller.error(new Error("pairing request body already consumed"));
    },
  });
  return {
    stream,
    pullCount: () => pulls,
  };
}

/**
 * Classify a fetch failure during pairing forwarding.
 *
 * Fail closed toward `"after_send_unknown"` (504 / `delivery_state: "unknown"`):
 * return `"connect_before_send"` (502 / `delivery_state: "not_delivered"`) ONLY
 * when the error proves DNS resolution failed or TCP connect was refused before
 * any HTTP request bytes could be sent, regardless of whether an ambient proxy
 * is in use. Generic `client error (Connect)`, TLS handshake errors/EOF, resets,
 * timeouts, and all other failures conservatively return `"after_send_unknown"`.
 */
export function classifyPairingUpstreamError(
  err: unknown,
): "connect_before_send" | "after_send_unknown" {
  if (!err || typeof err !== "object") {
    return "after_send_unknown";
  }
  const name = "name" in err && typeof err.name === "string" ? err.name : "";
  if (name === "AbortError" || name === "TimeoutError") {
    return "after_send_unknown";
  }
  const code = "code" in err && typeof err.code === "string"
    ? err.code.toUpperCase()
    : "";
  if (
    code === "ECONNRESET" ||
    code === "EPIPE" ||
    code === "ETIMEDOUT" ||
    code === "UND_ERR_HEADERS_TIMEOUT" ||
    code === "UND_ERR_BODY_TIMEOUT" ||
    code === "UND_ERR_SOCKET"
  ) {
    return "after_send_unknown";
  }

  const message =
    ("message" in err && typeof err.message === "string" ? err.message : "")
      .toLowerCase();
  // Strip leading Deno/reqwest URL prefix so hostnames cannot match tokens.
  const detail = message.replace(
    /^error sending request(?: from [^\s]+)? for (?:url \([^)]*\)|https?:\/\/[^\s]+(?:\s+\([^)]*\))?):\s*/,
    "",
  );
  if (
    detail.includes("client error (sendrequest)") ||
    detail.includes("connection reset") ||
    detail.includes("broken pipe") ||
    detail.includes("before message completed") ||
    detail.includes("timed out") ||
    detail.includes("timeout") ||
    detail.includes("aborted") ||
    detail.includes("tls handshake") ||
    detail.includes("handshake eof") ||
    detail.includes("invalid peer certificate") ||
    detail.includes("unknown issuer") ||
    detail.includes("unsuccessful tunnel")
  ) {
    return "after_send_unknown";
  }
  if (
    code === "ECONNREFUSED" ||
    code === "ENOTFOUND" ||
    code === "EAI_AGAIN"
  ) {
    return "connect_before_send";
  }
  if (
    detail.includes("dns error") ||
    detail.includes("failed to lookup address") ||
    detail.includes("connection refused") ||
    detail.includes("econnrefused")
  ) {
    return "connect_before_send";
  }
  return "after_send_unknown";
}

export type RelayRemoteAddr =
  | { hostname?: string }
  | { transport: string };

function resolvePairingClientIp(
  options?: {
    clientIp?: string;
    remoteAddr?: RelayRemoteAddr;
  },
): string {
  if (options?.clientIp && options.clientIp.trim().length > 0) {
    return options.clientIp.trim();
  }
  const remoteAddr = options?.remoteAddr;
  if (
    remoteAddr &&
    "hostname" in remoteAddr &&
    typeof remoteAddr.hostname === "string" &&
    remoteAddr.hostname.trim().length > 0
  ) {
    return remoteAddr.hostname.trim();
  }
  return "unknown";
}

function resolvePairingUpstreamUrl(
  upstreamHost: string,
  overrides?: Readonly<Record<string, string>>,
): string | null {
  const override = overrides?.[upstreamHost];
  if (override !== undefined) {
    let parsed: URL;
    try {
      parsed = new URL(override);
    } catch {
      return null;
    }
    if (
      parsed.protocol !== "https:" ||
      (parsed.pathname !== "/" && parsed.pathname !== "") ||
      parsed.search !== "" ||
      parsed.hash !== "" ||
      parsed.username !== "" ||
      parsed.password !== ""
    ) {
      return null;
    }
    return `${parsed.origin}/devices/pairings/consume`;
  }
  return `https://${upstreamHost}/devices/pairings/consume`;
}

export interface ValidationSuccess {
  ok: true;
  deviceId: string;
  upstreamHost: string;
  upstreamWsUrl: string;
  authProtocol: string;
  authMode: "bearer" | "ed25519";
  protocols: [string, string];
}

export interface ValidationFailure {
  ok: false;
  status: number;
  code: string;
  message: string;
}

export type ValidationResult = ValidationSuccess | ValidationFailure;

/**
 * Validate incoming Relay request parameters without logging or echoing credentials.
 */
export function validateRelayRequest(
  url: URL,
  headers: Headers,
  options?: { allowLoopbackForTest?: boolean; mockUpstreamPort?: number },
): ValidationResult {
  if (url.search !== "") {
    return {
      ok: false,
      status: 400,
      code: "query_not_allowed",
      message: "Relay target must be encoded only in the canonical path",
    };
  }

  // Path shape: /v1/<upstream-host>/ws/<device_id>
  const pathname = url.pathname.replace(/\/+$/, "");
  const segments = pathname.split("/").filter(Boolean);
  if (
    segments.length !== 4 || segments[0] !== "v1" || segments[2] !== "ws"
  ) {
    return {
      ok: false,
      status: 400,
      code: "invalid_path",
      message: "Path must match /v1/<workers.dev-host>/ws/<workstation-id>",
    };
  }

  const rawHost = segments[1].trim().toLowerCase();
  const deviceId = segments[3];

  if (!WORKSTATION_ID_REGEX.test(deviceId)) {
    return {
      ok: false,
      status: 400,
      code: "invalid_device_id",
      message: "Workstation ID format is invalid",
    };
  }

  // Validate upstream host
  const isLoopbackTest = options?.allowLoopbackForTest &&
    (rawHost === "127.0.0.1" || rawHost === "localhost");
  if (!isLoopbackTest) {
    if (
      !rawHost.endsWith(WORKERS_DEV_SUFFIX) ||
      rawHost === "workers.dev" ||
      rawHost.includes(":") ||
      rawHost.includes("@") ||
      rawHost.includes("/") ||
      !WORKERS_DEV_HOST_REGEX.test(rawHost)
    ) {
      return {
        ok: false,
        status: 403,
        code: "invalid_upstream_host",
        message:
          "Upstream host must be a valid *.workers.dev domain with no port or credentials",
      };
    }
  }

  // Subprotocols check
  const protocolHeader = headers.get("sec-websocket-protocol");
  if (!protocolHeader) {
    return {
      ok: false,
      status: 400,
      code: "missing_subprotocol",
      message: "Missing Sec-WebSocket-Protocol header",
    };
  }

  const rawProtocols = protocolHeader.split(",").map((s) => s.trim()).filter(
    Boolean,
  );
  let hasLinkProtocol = false;
  let bearerProtocol: string | null = null;
  let sigProtocol: string | null = null;
  let extraProtocols = false;

  for (const proto of rawProtocols) {
    if (proto === LINK_SUBPROTOCOL) {
      if (hasLinkProtocol) {
        extraProtocols = true; // Duplicate link protocol
      }
      hasLinkProtocol = true;
    } else if (proto.startsWith(AUTH_SUBPROTOCOL_PREFIX)) {
      if (bearerProtocol !== null) {
        extraProtocols = true; // Duplicate auth protocol
      }
      const hex = proto.slice(AUTH_SUBPROTOCOL_PREFIX.length);
      // Validate hex format, even length, bounded length (parity with decodeLinkAuthProtocol)
      if (
        hex.length === 0 ||
        hex.length % 2 !== 0 ||
        hex.length > MAX_AUTH_HEX_LEN ||
        !AUTH_HEX_REGEX.test(hex)
      ) {
        return {
          ok: false,
          status: 400,
          code: "invalid_auth_protocol_format",
          message: "Auth protocol format is invalid",
        };
      }
      bearerProtocol = proto;
    } else if (proto.startsWith(SIG_SUBPROTOCOL_PREFIX)) {
      if (sigProtocol !== null) {
        extraProtocols = true;
      }
      if (!SIG_SUBPROTOCOL_REGEX.test(proto)) {
        return {
          ok: false,
          status: 400,
          code: "invalid_auth_protocol_format",
          message: "Ed25519 signature protocol format is invalid",
        };
      }
      sigProtocol = proto;
    } else {
      extraProtocols = true;
    }
  }

  // Check optional Mode C HTTP headers (`x-herdr-auth-*`) and `x-herdr-workstation`.
  const headerWs = headers.get("x-herdr-workstation");
  if (headerWs !== null && headerWs.trim() !== deviceId) {
    return {
      ok: false,
      status: 400,
      code: "workstation_id_mismatch",
      message: "x-herdr-workstation header must match path workstation id",
    };
  }
  const hScheme = headers.get("x-herdr-auth-scheme");
  const hChallenge = headers.get("x-herdr-auth-challenge");
  const hSignature = headers.get("x-herdr-auth-signature");
  const hasAnyEdHeader = hScheme !== null || hChallenge !== null ||
    hSignature !== null;
  let headerSigProtocol: string | null = null;
  if (hasAnyEdHeader) {
    const scheme = hScheme?.trim() ?? "";
    const challenge = hChallenge?.trim() ?? "";
    const signature = hSignature?.trim() ?? "";
    if (
      scheme !== ED25519_AUTH_SCHEME ||
      !CHALLENGE_ID_REGEX.test(challenge) ||
      !ED25519_SIG_B64U_REGEX.test(signature)
    ) {
      return {
        ok: false,
        status: 400,
        code: "invalid_auth_protocol_format",
        message: "Invalid or incomplete Ed25519 auth headers",
      };
    }
    headerSigProtocol = `${SIG_SUBPROTOCOL_PREFIX}${challenge}.${signature}`;
  }

  if (
    !hasLinkProtocol ||
    extraProtocols ||
    (bearerProtocol !== null && (sigProtocol !== null || hasAnyEdHeader)) ||
    (sigProtocol !== null && hasAnyEdHeader)
  ) {
    return {
      ok: false,
      status: 400,
      code: "invalid_subprotocols",
      message:
        `Subprotocols must contain '${LINK_SUBPROTOCOL}' and exactly one valid auth credential`,
    };
  }

  const resolvedAuthProtocol = bearerProtocol ?? sigProtocol ??
    headerSigProtocol;
  if (!resolvedAuthProtocol) {
    return {
      ok: false,
      status: 400,
      code: "invalid_subprotocols",
      message:
        `Subprotocols must contain '${LINK_SUBPROTOCOL}' and a valid auth credential`,
    };
  }
  const authMode: "bearer" | "ed25519" = bearerProtocol !== null
    ? "bearer"
    : "ed25519";

  const upstreamScheme = isLoopbackTest ? "ws" : "wss";
  const upstreamPortSuffix = isLoopbackTest && options?.mockUpstreamPort
    ? `:${options.mockUpstreamPort}`
    : "";
  const upstreamWsUrl =
    `${upstreamScheme}://${rawHost}${upstreamPortSuffix}/ws/${
      encodeURIComponent(deviceId)
    }`;

  return {
    ok: true,
    deviceId,
    upstreamHost: rawHost,
    upstreamWsUrl,
    authProtocol: resolvedAuthProtocol,
    authMode,
    protocols: [LINK_SUBPROTOCOL, resolvedAuthProtocol],
  };
}

/**
 * Verify that the target workers.dev host is a genuine Herdr Edge Worker via GET /health.
 */
export async function verifyUpstreamHealth(
  upstreamHost: string,
  options?: {
    allowLoopbackForTest?: boolean;
    mockHealthPort?: number;
    mockFetch?: typeof fetch;
  },
): Promise<{ ok: true } | { ok: false; reason: string }> {
  const isLoopback = options?.allowLoopbackForTest &&
    (upstreamHost === "127.0.0.1" || upstreamHost === "localhost");
  const scheme = isLoopback ? "http" : "https";
  const portSuffix = isLoopback && options?.mockHealthPort
    ? `:${options.mockHealthPort}`
    : "";
  const healthUrl = `${scheme}://${upstreamHost}${portSuffix}/health`;

  const fetchFn = options?.mockFetch ?? fetch;
  const controller = new AbortController();
  const timeoutId = setTimeout(
    () => controller.abort(),
    HEALTH_PROBE_TIMEOUT_MS,
  );

  try {
    const res = await fetchFn(healthUrl, {
      method: "GET",
      redirect: "manual",
      signal: controller.signal,
      headers: {
        "user-agent": "herdr-relay-deno/0.4.5",
        "accept": "application/json",
      },
    });

    clearTimeout(timeoutId);

    if (res.status !== 200) {
      return {
        ok: false,
        reason: `upstream /health returned status ${res.status}`,
      };
    }

    const contentLength = res.headers.get("content-length");
    if (
      contentLength !== null &&
      Number.isFinite(Number(contentLength)) &&
      Number(contentLength) > MAX_HEALTH_RESPONSE_BYTES
    ) {
      return {
        ok: false,
        reason: "upstream /health response exceeded byte limit",
      };
    }

    const reader = res.body?.getReader();
    if (!reader) {
      return { ok: false, reason: "upstream /health response body missing" };
    }
    const chunks: Uint8Array[] = [];
    let totalBytes = 0;
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > MAX_HEALTH_RESPONSE_BYTES) {
        await reader.cancel();
        return {
          ok: false,
          reason: "upstream /health response exceeded byte limit",
        };
      }
      chunks.push(value);
    }
    const body = new Uint8Array(totalBytes);
    let offset = 0;
    for (const chunk of chunks) {
      body.set(chunk, offset);
      offset += chunk.byteLength;
    }
    const text = new TextDecoder().decode(body);

    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(text);
    } catch {
      return { ok: false, reason: "upstream /health returned non-JSON" };
    }

    // Must be a recognized Herdr Edge service
    const service = typeof parsed.service === "string" ? parsed.service : "";
    if (service !== "herdr-edge-prod") {
      return {
        ok: false,
        reason: "upstream is not a verified Herdr Edge service",
      };
    }

    const runtimeEpoch = parsed.currentRuntimeContractEpoch ??
      parsed.runtimeContractEpoch ?? parsed.contractEpoch;
    const runtimeHash = parsed.currentRuntimeContractHash ??
      parsed.runtimeContractHash ?? parsed.contractHash;
    if (
      !COMPATIBLE_RUNTIME_CONTRACTS.some(
        (contract) =>
          contract.epoch === runtimeEpoch && contract.hash === runtimeHash,
      )
    ) {
      return {
        ok: false,
        reason: "upstream runtime contract is incompatible with this relay",
      };
    }

    return { ok: true };
  } catch {
    clearTimeout(timeoutId);
    return {
      ok: false,
      reason: "upstream /health probe failed",
    };
  }
}

export function extractFrameByteLength(
  data: string | ArrayBuffer | ArrayBufferView | Blob,
): number {
  if (typeof data === "string") {
    return new TextEncoder().encode(data).length;
  }
  if (data instanceof ArrayBuffer) {
    return data.byteLength;
  }
  if (ArrayBuffer.isView(data)) {
    return data.byteLength;
  }
  if (typeof Blob !== "undefined" && data instanceof Blob) {
    return data.size;
  }
  return 0;
}

export interface UpstreamConnectResult {
  ok: boolean;
  ws?: WebSocket;
  errorReason?: string;
}

/**
 * Connect to upstream WebSocket and wait for open event before client is accepted.
 */
export function connectUpstreamWebSocket(
  upstreamWsUrl: string,
  protocols: [string, string],
  upstreamFactory: (url: string, protos: string[]) => WebSocket,
  timeoutMs = 5000,
): Promise<UpstreamConnectResult> {
  return new Promise((resolve) => {
    let settled = false;
    const ws = upstreamFactory(upstreamWsUrl, protocols);
    try {
      ws.binaryType = "arraybuffer";
    } catch {
      // ignore
    }

    const timer = setTimeout(() => {
      if (!settled) {
        settled = true;
        try {
          ws.close(1011, "upstream connect timeout");
        } catch {
          // ignore
        }
        resolve({ ok: false, errorReason: "upstream handshake timeout" });
      }
    }, timeoutMs);

    ws.onopen = () => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        // Verify selected protocol
        if (ws.protocol !== LINK_SUBPROTOCOL) {
          try {
            ws.close(1002, "protocol mismatch");
          } catch {
            // ignore
          }
          resolve({ ok: false, errorReason: "protocol mismatch" });
          return;
        }
        resolve({ ok: true, ws });
      }
    };

    ws.onerror = () => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve({ ok: false, errorReason: "upstream connection error" });
      }
    };

    ws.onclose = (event) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        resolve({
          ok: false,
          errorReason: `upstream closed before open code=${event.code}`,
        });
      }
    };
  });
}

/**
 * Wire bidirectional frames between client and already-open upstream WebSocket.
 */
export function holdRelaySocketLifetime(
  socket: Pick<WebSocket, "addEventListener">,
  waitUntil?: (promise: Promise<unknown>) => void,
): void {
  if (!waitUntil) return;
  const lifetime = new Promise<void>((resolve) => {
    const done = () => resolve();
    socket.addEventListener("close", done, { once: true });
    socket.addEventListener("error", done, { once: true });
  });
  waitUntil(lifetime);
}

export function bindRelaySockets(
  clientWs: WebSocket,
  upstreamWs: WebSocket,
): void {
  try {
    clientWs.binaryType = "arraybuffer";
  } catch {
    // ignore
  }

  let clientClosed = false;
  let upstreamClosed = false;

  function safeClose(ws: WebSocket, code: number, reason: string) {
    try {
      if (
        ws.readyState === WebSocket.OPEN ||
        ws.readyState === WebSocket.CONNECTING
      ) {
        ws.close(code, reason.slice(0, 120));
      }
    } catch {
      // ignore
    }
  }

  clientWs.onmessage = (event) => {
    const data = event.data;
    const byteLength = extractFrameByteLength(data);

    // Frame cap check: 1 MiB
    if (byteLength > MAX_FRAME_BYTES) {
      safeClose(clientWs, 1009, "frame exceeded 1 MiB limit");
      safeClose(upstreamWs, 1009, "frame exceeded 1 MiB limit");
      return;
    }

    if (upstreamWs.readyState === WebSocket.OPEN) {
      try {
        upstreamWs.send(data);
      } catch {
        safeClose(clientWs, 1011, "upstream send failed");
        safeClose(upstreamWs, 1011, "upstream send failed");
      }
    }
  };

  upstreamWs.onmessage = (event) => {
    const data = event.data;
    const byteLength = extractFrameByteLength(data);

    if (byteLength > MAX_FRAME_BYTES) {
      safeClose(clientWs, 1009, "frame exceeded 1 MiB limit");
      safeClose(upstreamWs, 1009, "frame exceeded 1 MiB limit");
      return;
    }

    if (clientWs.readyState === WebSocket.OPEN) {
      try {
        clientWs.send(data);
      } catch {
        safeClose(clientWs, 1011, "client send failed");
        safeClose(upstreamWs, 1011, "client send failed");
      }
    }
  };

  clientWs.onclose = (event) => {
    clientClosed = true;
    if (!upstreamClosed) {
      upstreamClosed = true;
      safeClose(
        upstreamWs,
        event.code || 1000,
        event.reason || "client closed",
      );
    }
  };

  upstreamWs.onclose = (event) => {
    upstreamClosed = true;
    if (!clientClosed) {
      clientClosed = true;
      safeClose(
        clientWs,
        event.code || 1000,
        event.reason || "upstream closed",
      );
    }
  };

  clientWs.onerror = () => {
    if (!upstreamClosed) {
      upstreamClosed = true;
      safeClose(upstreamWs, 1011, "client socket error");
    }
  };

  upstreamWs.onerror = () => {
    if (!clientClosed) {
      clientClosed = true;
      safeClose(clientWs, 1011, "upstream socket error");
    }
  };
}

export interface HandleRequestOptions {
  allowLoopbackForTest?: boolean;
  mockUpstreamPort?: number;
  mockHealthPort?: number;
  mockFetch?: typeof fetch;
  mockUpstreamFactory?: (url: string, protocols: string[]) => WebSocket;
  pathPrefix?: string;
  waitUntil?: (promise: Promise<unknown>) => void;
  remoteAddr?: RelayRemoteAddr;
  clientIp?: string;
  pairingAllowedHosts?: readonly string[];
  pairingUpstreamOriginOverrides?: Readonly<Record<string, string>>;
  pairingFetch?: typeof fetch;
  pairingHttpClient?: unknown;
  pairingUpstreamTimeoutMs?: number;
  pairingRateLimiter?: PairingRateLimiter;
  authAllowedHosts?: readonly string[];
  authUpstreamOriginOverrides?: Readonly<Record<string, string>>;
  authChallengeRateLimiter?: PairingRateLimiter;
}

async function handlePairingConsumeRequest(
  req: Request,
  url: URL,
  options?: HandleRequestOptions,
): Promise<Response> {
  if (req.method !== "POST") {
    await req.body?.cancel().catch(() => {});
    return pairingJsonResponse(
      {
        ok: false,
        code: "method_not_allowed",
        delivery_state: "not_delivered",
      },
      405,
      { allow: "POST" },
    );
  }

  // Reject any query string, including a bare trailing `?`.
  if (url.search !== "" || req.url.split("#")[0].includes("?")) {
    await req.body?.cancel().catch(() => {});
    return pairingJsonResponse(
      {
        ok: false,
        code: "query_not_allowed",
        delivery_state: "not_delivered",
      },
      400,
    );
  }

  // Exact path shape: /v1/pairing/<edge-host>/consume (no trailing slash or extra segments).
  const parts = url.pathname.split("/");
  if (
    parts.length !== 5 ||
    parts[0] !== "" ||
    parts[1] !== "v1" ||
    parts[2] !== "pairing" ||
    parts[3].length === 0 ||
    parts[4] !== "consume"
  ) {
    await req.body?.cancel().catch(() => {});
    return pairingJsonResponse(
      {
        ok: false,
        code: "invalid_pairing_path",
        delivery_state: "not_delivered",
      },
      400,
    );
  }

  const upstreamHost = normalizeBareHostname(parts[3]);
  const allowedHosts = resolvePairingAllowedHosts(options?.pairingAllowedHosts);
  if (upstreamHost === null || !allowedHosts.has(upstreamHost)) {
    await req.body?.cancel().catch(() => {});
    return pairingJsonResponse(
      {
        ok: false,
        code: "pairing_upstream_not_allowed",
        delivery_state: "not_delivered",
      },
      403,
    );
  }

  if (!hasValidJsonContentType(req.headers.get("content-type"))) {
    await req.body?.cancel().catch(() => {});
    return pairingJsonResponse(
      {
        ok: false,
        code: "unsupported_media_type",
        delivery_state: "not_delivered",
      },
      415,
    );
  }

  const contentLengthHeader = req.headers.get("content-length");
  if (contentLengthHeader !== null) {
    const trimmedLength = contentLengthHeader.trim();
    if (!/^\d+$/.test(trimmedLength)) {
      await req.body?.cancel().catch(() => {});
      return pairingJsonResponse(
        {
          ok: false,
          code: "bad_request",
          delivery_state: "not_delivered",
        },
        400,
      );
    }
    if (Number(trimmedLength) > MAX_PAIRING_BODY_BYTES) {
      await req.body?.cancel().catch(() => {});
      return pairingJsonResponse(
        {
          ok: false,
          code: "payload_too_large",
          delivery_state: "not_delivered",
        },
        413,
      );
    }
  }

  const bodyRead = await readStreamBounded(req.body, MAX_PAIRING_BODY_BYTES);
  if (!bodyRead.ok) {
    if (bodyRead.reason === "too_large") {
      return pairingJsonResponse(
        {
          ok: false,
          code: "payload_too_large",
          delivery_state: "not_delivered",
        },
        413,
      );
    }
    return pairingJsonResponse(
      {
        ok: false,
        code: "bad_request",
        delivery_state: "not_delivered",
      },
      400,
    );
  }

  if (!validatePairingPayload(bodyRead.bytes)) {
    return pairingJsonResponse(
      {
        ok: false,
        code: "bad_request",
        delivery_state: "not_delivered",
      },
      400,
    );
  }

  const upstreamUrl = resolvePairingUpstreamUrl(
    upstreamHost,
    options?.pairingUpstreamOriginOverrides,
  );
  if (upstreamUrl === null) {
    return pairingJsonResponse(
      {
        ok: false,
        code: "pairing_upstream_not_allowed",
        delivery_state: "not_delivered",
      },
      403,
    );
  }

  const limiter = options?.pairingRateLimiter ?? defaultPairingRateLimiter;
  const clientIp = resolvePairingClientIp(options);
  const lease = limiter.acquire(clientIp, upstreamHost);
  if (!lease.ok) {
    return pairingJsonResponse(
      {
        ok: false,
        code: "pairing_rate_limited",
        delivery_state: "not_delivered",
      },
      429,
      { "retry-after": String(lease.retryAfterSeconds) },
    );
  }

  const controller = new AbortController();
  const timeoutMs = options?.pairingUpstreamTimeoutMs ??
    PAIRING_UPSTREAM_TIMEOUT_MS;
  const timeoutId = setTimeout(
    () =>
      controller.abort(new DOMException("upstream timeout", "TimeoutError")),
    timeoutMs,
  );

  try {
    // Strict outbound header allowlist: never forward caller Authorization,
    // Cookie, X-Forwarded-*, or other caller-controlled headers.
    const outboundHeaders = new Headers({
      "content-type": "application/json",
      "accept": "application/json",
      "user-agent": `${RELAY_SERVICE_NAME}/${RELAY_SERVICE_VERSION}`,
      [PAIRING_RELAY_PATH_HEADER]: PAIRING_RELAY_PATH_VALUE,
    });

    const fetchFn = options?.pairingFetch ?? fetch;
    const oneShotBody = createOneShotPairingBody(bodyRead.bytes);
    const fetchInit: RequestInit & { client?: unknown } = {
      method: "POST",
      headers: outboundHeaders,
      body: oneShotBody.stream,
      redirect: "manual",
      signal: controller.signal,
    };
    if (options?.pairingHttpClient !== undefined) {
      fetchInit.client = options.pairingHttpClient;
    }

    let upstreamRes: Response;
    try {
      upstreamRes = await fetchFn(upstreamUrl, fetchInit);
    } catch (err) {
      const kind = classifyPairingUpstreamError(err);
      if (kind === "connect_before_send") {
        return pairingJsonResponse(
          {
            ok: false,
            code: "relay_upstream_unreachable",
            delivery_state: "not_delivered",
          },
          502,
        );
      }
      return pairingJsonResponse(
        {
          ok: false,
          code: "relay_upstream_unknown",
          delivery_state: "unknown",
        },
        504,
      );
    }

    // Defense-in-depth: if the body stream was ever pulled more than once,
    // never pass through a subsequent upstream status.
    if (oneShotBody.pullCount() > 1) {
      await upstreamRes.body?.cancel().catch(() => {});
      return pairingJsonResponse(
        {
          ok: false,
          code: "relay_upstream_unknown",
          delivery_state: "unknown",
        },
        504,
      );
    }

    // Never follow or relay 3xx redirects.
    if (upstreamRes.status >= 300 && upstreamRes.status < 400) {
      await upstreamRes.body?.cancel().catch(() => {});
      return pairingJsonResponse(
        {
          ok: false,
          code: "relay_upstream_redirect_not_allowed",
          delivery_state: "unknown",
        },
        504,
      );
    }

    const upstreamContentLength = upstreamRes.headers.get("content-length");
    if (
      upstreamContentLength !== null &&
      Number.isFinite(Number(upstreamContentLength)) &&
      Number(upstreamContentLength) > MAX_PAIRING_RESPONSE_BYTES
    ) {
      await upstreamRes.body?.cancel().catch(() => {});
      return pairingJsonResponse(
        {
          ok: false,
          code: "relay_upstream_response_too_large",
          delivery_state: "unknown",
        },
        504,
      );
    }

    const responseRead = await readStreamBounded(
      upstreamRes.body,
      MAX_PAIRING_RESPONSE_BYTES,
    );
    if (!responseRead.ok) {
      if (responseRead.reason === "too_large") {
        return pairingJsonResponse(
          {
            ok: false,
            code: "relay_upstream_response_too_large",
            delivery_state: "unknown",
          },
          504,
        );
      }
      return pairingJsonResponse(
        {
          ok: false,
          code: "relay_upstream_unknown",
          delivery_state: "unknown",
        },
        504,
      );
    }

    const responseHeaders = new Headers({
      "cache-control": "no-store",
      "pragma": "no-cache",
      [PAIRING_RELAY_PATH_HEADER]: PAIRING_RELAY_PATH_VALUE,
    });
    const upstreamContentType = upstreamRes.headers.get("content-type");
    if (upstreamContentType) {
      responseHeaders.set("content-type", upstreamContentType);
    }

    return new Response(responseRead.bytes, {
      status: upstreamRes.status,
      headers: responseHeaders,
    });
  } finally {
    clearTimeout(timeoutId);
    lease.release();
  }
}

function resolveAuthChallengeUpstreamUrl(
  upstreamHost: string,
  overrides?: Readonly<Record<string, string>>,
): string | null {
  const override = overrides?.[upstreamHost];
  if (override !== undefined) {
    let parsed: URL;
    try {
      parsed = new URL(override);
    } catch {
      return null;
    }
    if (
      parsed.protocol !== "https:" ||
      (parsed.pathname !== "/" && parsed.pathname !== "") ||
      parsed.search !== "" ||
      parsed.hash !== "" ||
      parsed.username !== "" ||
      parsed.password !== ""
    ) {
      return null;
    }
    return `${parsed.origin}/auth/challenge`;
  }
  return `https://${upstreamHost}/auth/challenge`;
}

async function handleAuthChallengeRequest(
  req: Request,
  url: URL,
  options?: HandleRequestOptions,
): Promise<Response> {
  if (req.method !== "POST") {
    await req.body?.cancel().catch(() => {});
    return authChallengeJsonResponse(
      { ok: false, code: "method_not_allowed" },
      405,
      { allow: "POST" },
    );
  }

  if (url.search !== "" || req.url.split("#")[0].includes("?")) {
    await req.body?.cancel().catch(() => {});
    return authChallengeJsonResponse(
      { ok: false, code: "query_not_allowed" },
      400,
    );
  }

  // Exact path shape: /v1/auth/<edge-host>/challenge
  const parts = url.pathname.split("/");
  if (
    parts.length !== 5 ||
    parts[0] !== "" ||
    parts[1] !== "v1" ||
    parts[2] !== "auth" ||
    parts[3].length === 0 ||
    parts[4] !== "challenge"
  ) {
    await req.body?.cancel().catch(() => {});
    return authChallengeJsonResponse(
      { ok: false, code: "invalid_auth_challenge_path" },
      400,
    );
  }

  const upstreamHost = normalizeBareHostname(parts[3]);
  const allowedHosts = resolveAuthChallengeAllowedHosts(
    options?.authAllowedHosts,
    options?.pairingAllowedHosts,
  );
  if (upstreamHost === null || !allowedHosts.has(upstreamHost)) {
    await req.body?.cancel().catch(() => {});
    return authChallengeJsonResponse(
      { ok: false, code: "auth_upstream_not_allowed" },
      403,
    );
  }

  if (
    !isAllowedRelayOrigin(
      req.headers.get("origin"),
      url,
      upstreamHost,
      options?.allowLoopbackForTest === true,
    )
  ) {
    await req.body?.cancel().catch(() => {});
    return authChallengeJsonResponse(
      { ok: false, code: "origin_not_allowed" },
      403,
    );
  }

  const forwardHeaders = extractOptionalEd25519ForwardHeaders(req.headers);
  if (!forwardHeaders.ok) {
    await req.body?.cancel().catch(() => {});
    return authChallengeJsonResponse(
      { ok: false, code: "invalid_ed25519_auth_headers" },
      400,
    );
  }

  if (!hasValidJsonContentType(req.headers.get("content-type"))) {
    await req.body?.cancel().catch(() => {});
    return authChallengeJsonResponse(
      { ok: false, code: "unsupported_media_type" },
      415,
    );
  }

  const contentLengthHeader = req.headers.get("content-length");
  if (contentLengthHeader !== null) {
    const trimmedLength = contentLengthHeader.trim();
    if (!/^\d+$/.test(trimmedLength)) {
      await req.body?.cancel().catch(() => {});
      return authChallengeJsonResponse(
        { ok: false, code: "bad_request" },
        400,
      );
    }
    if (Number(trimmedLength) > MAX_AUTH_CHALLENGE_BODY_BYTES) {
      await req.body?.cancel().catch(() => {});
      return authChallengeJsonResponse(
        { ok: false, code: "payload_too_large" },
        413,
      );
    }
  }

  const bodyRead = await readStreamBounded(
    req.body,
    MAX_AUTH_CHALLENGE_BODY_BYTES,
  );
  if (!bodyRead.ok) {
    if (bodyRead.reason === "too_large") {
      return authChallengeJsonResponse(
        { ok: false, code: "payload_too_large" },
        413,
      );
    }
    return authChallengeJsonResponse(
      { ok: false, code: "bad_request" },
      400,
    );
  }

  if (!validateAuthChallengePayload(bodyRead.bytes)) {
    return authChallengeJsonResponse(
      { ok: false, code: "bad_request" },
      400,
    );
  }

  const upstreamUrl = resolveAuthChallengeUpstreamUrl(
    upstreamHost,
    options?.authUpstreamOriginOverrides ??
      options?.pairingUpstreamOriginOverrides,
  );
  if (upstreamUrl === null) {
    return authChallengeJsonResponse(
      { ok: false, code: "auth_upstream_not_allowed" },
      403,
    );
  }

  const limiter = options?.authChallengeRateLimiter ??
    options?.pairingRateLimiter ??
    defaultAuthChallengeRateLimiter;
  const clientIp = resolvePairingClientIp(options);
  const lease = limiter.acquire(clientIp, upstreamHost);
  if (!lease.ok) {
    return authChallengeJsonResponse(
      { ok: false, code: "auth_rate_limited" },
      429,
      { "retry-after": String(lease.retryAfterSeconds) },
    );
  }

  const controller = new AbortController();
  const timeoutMs = options?.pairingUpstreamTimeoutMs ??
    PAIRING_UPSTREAM_TIMEOUT_MS;
  const timeoutId = setTimeout(
    () =>
      controller.abort(new DOMException("upstream timeout", "TimeoutError")),
    timeoutMs,
  );

  try {
    const outboundHeaders = new Headers({
      "content-type": "application/json",
      "accept": "application/json",
      "user-agent": `${RELAY_SERVICE_NAME}/${RELAY_SERVICE_VERSION}`,
      [PAIRING_RELAY_PATH_HEADER]: AUTH_CHALLENGE_RELAY_PATH_VALUE,
    });
    for (const [k, v] of Object.entries(forwardHeaders.forward)) {
      outboundHeaders.set(k, v);
    }

    const fetchFn = options?.pairingFetch ?? fetch;
    const oneShotBody = createOneShotPairingBody(bodyRead.bytes);
    const fetchInit: RequestInit & { client?: unknown } = {
      method: "POST",
      headers: outboundHeaders,
      body: oneShotBody.stream,
      redirect: "manual",
      signal: controller.signal,
    };
    if (options?.pairingHttpClient !== undefined) {
      fetchInit.client = options.pairingHttpClient;
    }

    let upstreamRes: Response;
    try {
      upstreamRes = await fetchFn(upstreamUrl, fetchInit);
    } catch (err) {
      const kind = classifyPairingUpstreamError(err);
      if (kind === "connect_before_send") {
        return authChallengeJsonResponse(
          { ok: false, code: "relay_upstream_unreachable" },
          502,
        );
      }
      return authChallengeJsonResponse(
        { ok: false, code: "relay_upstream_unknown" },
        504,
      );
    }

    if (oneShotBody.pullCount() > 1) {
      await upstreamRes.body?.cancel().catch(() => {});
      return authChallengeJsonResponse(
        { ok: false, code: "relay_upstream_unknown" },
        504,
      );
    }

    if (upstreamRes.status >= 300 && upstreamRes.status < 400) {
      await upstreamRes.body?.cancel().catch(() => {});
      return authChallengeJsonResponse(
        { ok: false, code: "relay_upstream_redirect_not_allowed" },
        504,
      );
    }

    const upstreamContentLength = upstreamRes.headers.get("content-length");
    if (
      upstreamContentLength !== null &&
      Number.isFinite(Number(upstreamContentLength)) &&
      Number(upstreamContentLength) > MAX_PAIRING_RESPONSE_BYTES
    ) {
      await upstreamRes.body?.cancel().catch(() => {});
      return authChallengeJsonResponse(
        { ok: false, code: "relay_upstream_response_too_large" },
        504,
      );
    }

    const responseRead = await readStreamBounded(
      upstreamRes.body,
      MAX_PAIRING_RESPONSE_BYTES,
    );
    if (!responseRead.ok) {
      if (responseRead.reason === "too_large") {
        return authChallengeJsonResponse(
          { ok: false, code: "relay_upstream_response_too_large" },
          504,
        );
      }
      return authChallengeJsonResponse(
        { ok: false, code: "relay_upstream_unknown" },
        504,
      );
    }

    const responseHeaders = new Headers({
      "cache-control": "no-store",
      "pragma": "no-cache",
      [PAIRING_RELAY_PATH_HEADER]: AUTH_CHALLENGE_RELAY_PATH_VALUE,
    });
    const upstreamContentType = upstreamRes.headers.get("content-type");
    if (upstreamContentType) {
      responseHeaders.set("content-type", upstreamContentType);
    }

    return new Response(responseRead.bytes, {
      status: upstreamRes.status,
      headers: responseHeaders,
    });
  } finally {
    clearTimeout(timeoutId);
    lease.release();
  }
}

/**
 * Handle incoming HTTP & WebSocket requests in Deno.
 */
export async function handleRequest(
  req: Request,
  options?: HandleRequestOptions,
): Promise<Response> {
  const url = new URL(req.url);
  if (options?.pathPrefix) {
    const prefix = options.pathPrefix.replace(/\/+$/, "");
    if (url.pathname === prefix) {
      url.pathname = "/";
    } else if (url.pathname.startsWith(`${prefix}/`)) {
      url.pathname = url.pathname.slice(prefix.length);
    }
  }

  // Health endpoint
  if (
    req.method === "GET" &&
    (url.pathname === "/health" || url.pathname === "/healthz")
  ) {
    return new Response(
      JSON.stringify({
        status: "ok",
        service: RELAY_SERVICE_NAME,
        version: RELAY_SERVICE_VERSION,
        compatibleRuntimeContractEpochs: COMPATIBLE_EPOCHS,
      }),
      {
        status: 200,
        headers: {
          "content-type": "application/json",
          "cache-control": "no-store",
        },
      },
    );
  }

  // Narrow first-time pairing consume route: POST /v1/pairing/<edge-host>/consume
  if (isPairingPath(url.pathname)) {
    return await handlePairingConsumeRequest(req, url, options);
  }

  // Narrow Ed25519 challenge route: POST /v1/auth/<edge-host>/challenge
  if (isAuthChallengePath(url.pathname)) {
    return await handleAuthChallengeRequest(req, url, options);
  }

  // Reject non-GET
  if (req.method !== "GET") {
    return new Response("Method Not Allowed", { status: 405 });
  }

  // WebSocket upgrade check
  const upgrade = req.headers.get("upgrade");
  if (!upgrade || upgrade.toLowerCase() !== "websocket") {
    return new Response("WebSocket Upgrade Required", { status: 426 });
  }

  // Validate parameters & subprotocols
  const validation = validateRelayRequest(url, req.headers, options);
  if (!validation.ok) {
    return new Response(
      JSON.stringify({
        ok: false,
        error: validation.code,
        message: validation.message,
      }),
      {
        status: validation.status,
        headers: { "content-type": "application/json" },
      },
    );
  }

  // 1. Verify upstream target is a genuine Herdr Edge via GET /health
  const healthCheck = await verifyUpstreamHealth(
    validation.upstreamHost,
    options,
  );
  if (!healthCheck.ok) {
    return new Response(
      JSON.stringify({
        ok: false,
        error: "upstream_health_failed",
        message: "Upstream health verification failed",
      }),
      {
        status: 502,
        headers: { "content-type": "application/json" },
      },
    );
  }

  // 2. Connect to upstream WebSocket first (upstream-first invariant)
  const upstreamFactory = options?.mockUpstreamFactory ??
    ((wsUrl: string, protos: string[]) => new WebSocket(wsUrl, protos));

  const upstreamResult = await connectUpstreamWebSocket(
    validation.upstreamWsUrl,
    validation.protocols,
    upstreamFactory,
  );

  if (!upstreamResult.ok || !upstreamResult.ws) {
    return new Response(
      JSON.stringify({
        ok: false,
        error: "upstream_connect_failed",
        message: upstreamResult.errorReason ||
          "Failed to establish upstream WebSocket",
      }),
      {
        status: 502,
        headers: { "content-type": "application/json" },
      },
    );
  }

  // 3. Only after upstream is successfully open and verified, upgrade the client!
  // @ts-ignore: Deno upgradeWebSocket API
  if (
    typeof Deno !== "undefined" && typeof Deno.upgradeWebSocket === "function"
  ) {
    // @ts-ignore: Deno upgradeWebSocket API
    const { response, socket: clientWs } = Deno.upgradeWebSocket(req, {
      protocol: LINK_SUBPROTOCOL,
      idleTimeout: 0, // Inbound idleTimeout=0: Herdr manages heartbeat/reconnect
    });

    bindRelaySockets(clientWs, upstreamResult.ws);
    holdRelaySocketLifetime(clientWs, options?.waitUntil);
    return response;
  }

  // If runtime cannot upgrade: clean up upstream
  try {
    upstreamResult.ws.close(1011, "server error");
  } catch {
    // ignore
  }

  return new Response("Runtime does not support Deno.upgradeWebSocket", {
    status: 500,
  });
}

// GENERATED Supabase Edge Function entrypoint.
// Source of truth: relay/deno/server.ts. Do not edit this file by hand.
const edgeRuntime = (globalThis as typeof globalThis & {
  EdgeRuntime?: { waitUntil(promise: Promise<unknown>): void };
}).EdgeRuntime;

Deno.serve((request: Request, info?: Deno.ServeHandlerInfo) =>
  handleRequest(request, {
    pathPrefix: "/herdr-relay",
    waitUntil: edgeRuntime?.waitUntil.bind(edgeRuntime),
    remoteAddr: info?.remoteAddr,
  })
);
