/**
 * env.ts — typed Cloudflare bindings for Herdr Edge.
 *
 * Bindings are declared by the dev/prod wrangler configs; local secret
 * overrides come from `.dev.vars`, while remote deployments use Worker secrets.
 */

export interface Env {
  /** Durable Object binding (class WorkstationDO). */
  WORKSTATION_DO: DurableObjectNamespace;
  /** Global OAuth state Durable Object binding (class OAuthStoreDO). */
  OAUTH_STORE_DO: DurableObjectNamespace;
  /** Worker-global durable device identity/desired-state registry. */
  DEVICE_REGISTRY_DO: DurableObjectNamespace;
  /**
   * Private R2 bucket for short-lived generic artifact relay. Absent binding
   * fails closed; the bucket is never a public r2.dev asset store.
   */
  ARTIFACT_BUCKET?: R2Bucket;
  /** Shared workstation-link secret. Fail closed when absent. */
  LINK_SHARED_SECRET?: string;
  /** Optional development-only static MCP bearer fallback. */
  DEV_MCP_BEARER_SECRET?: string;
  /** Optional static bearer compatibility with the current localhost runtime. */
  STATIC_MCP_BEARER_SECRET?: string;
  /** Optional absolute Unix-ms expiry fence for a temporary static bearer. */
  STATIC_MCP_BEARER_EXPIRES_AT_MS?: string;
  /** Canonical production OAuth issuer. Custom Domain wins when configured. */
  OAUTH_ISSUER?: string;
  /**
   * Proven pre-1.0 workers.dev OAuth issuer retained only as a migration
   * alias. New discovery/token issuance never uses this value; it only lets
   * already-issued Connector credentials migrate without re-add.
   */
  OAUTH_LEGACY_ISSUER?: string;
  /**
   * Authoritative `https://<worker>.<subdomain>.workers.dev` origin for this
   * Worker when served behind a Custom Domain. Returned on
   * `POST /devices/pairings/consume` so newly paired devices can record
   * `edge.link_upstream_origin` for Link SharedRelay fallback without trusting
   * caller-supplied values.
   */
  LINK_UPSTREAM_ORIGIN?: string;
  /** Existing production OAuth RS256 public key, supplied as a Worker secret. */
  OAUTH_JWT_PUBLIC_PEM?: string;
  /** Temporary one-time admin bearer used only while importing OAuth state. */
  OAUTH_IMPORT_SECRET?: string;
  /** Edge environment label surfaced on /health and /info. */
  EDGE_ENV?: string;
  /** Deployment/project identity surfaced in diagnostics. */
  EDGE_PROJECT?: string;
  /** Edge version shown on /health (overridable for local builds). */
  EDGE_VERSION?: string;
  /** Optional string overrides for limits (see limits.ts makeLimits). */
  EDGE_MAX_FRAME_BYTES?: string;
  DEFAULT_REQUEST_TIMEOUT_MS?: string;
  LINK_STALE_AFTER_MS?: string;
  /** Default workstation target when a request does not carry an explicit id. */
  DEFAULT_WORKSTATION_ID?: string;
  /**
   * Optional worker-wide semantic route pool as one JSON secret. Every route
   * uses the same name/protocol/url/model/api_key object schema as
   * workstation config.json. Credentials stay at Edge and are never returned.
   */
  HERDR_SEMANTIC_ROUTES?: string;
  /**
   * Optional dedicated Ed25519 signing private key (PKCS#8 PEM, Ed25519 JWK,
   * or JSON `{ kid, private_key_pem }`) for tailnet direct tokens and
   * revocation snapshots. Missing/invalid fails closed on
   * `/devices/direct-tokens/*` with 503 `direct_tokens_unconfigured` and has
   * zero impact on existing Edge traffic.
   */
  DIRECT_TOKEN_SIGNING_PRIVATE_KEY?: string;
  /**
   * Optional additional Ed25519 verification public keys published alongside
   * the active signing key during rotation (`{ "<kid>": "<b64url|spki-pem|jwk>" }`
   * or JSON array of `{ kid, public_key }` / JWK entries).
   */
  DIRECT_TOKEN_VERIFY_PUBLIC_KEYS?: string;
  /**
   * Global kill switch for same-registry cross-device read grants by enrolled
   * device-credential principals. Only the exact string "true" enables grants;
   * missing, empty, or any other value fails closed (disabled).
   */
  CROSS_DEVICE_GRANT_ENABLED?: string;
  /**
   * Pair-Ed25519 device authentication rollout mode:
   *  - "off": legacy bearer-only (`devsec_` + DEFAULT_WORKSTATION_ID)
   *  - "accept": dual-track (default when unset/empty; accepts both bearer and Ed25519)
   *  - "enforce": Ed25519-only for devices (rejects device bearer & LINK_SHARED_SECRET)
   * Any other non-empty value fails closed.
   */
  DEVICE_AUTH_MODE?: string;
}

export type DeviceAuthMode = "off" | "accept" | "enforce";

export type DeviceAuthModeResolution =
  | { ok: true; mode: DeviceAuthMode }
  | { ok: false; code: "invalid_device_auth_mode" };

export function resolveDeviceAuthMode(
  env: Pick<Env, "DEVICE_AUTH_MODE">,
): DeviceAuthModeResolution {
  const raw = env.DEVICE_AUTH_MODE;
  if (raw === undefined) return { ok: true, mode: "accept" };
  const normalized = raw.trim();
  if (normalized === "") return { ok: true, mode: "accept" };
  if (normalized === "off" || normalized === "accept" || normalized === "enforce") {
    return { ok: true, mode: normalized };
  }
  return { ok: false, code: "invalid_device_auth_mode" };
}