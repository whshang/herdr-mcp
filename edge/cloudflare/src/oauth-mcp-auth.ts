import { authenticateStaticMcpBearer } from "./auth.js";
import {
  createOAuthIdentity,
  createRs256AccessTokenVerifier,
  type AccessTokenInfo,
} from "./oauth-edge.js";

export interface OAuthMcpAuthEnv {
  DEV_MCP_BEARER_SECRET?: string;
  STATIC_MCP_BEARER_SECRET?: string;
  STATIC_MCP_BEARER_EXPIRES_AT_MS?: string;
  OAUTH_ISSUER?: string;
  OAUTH_LEGACY_ISSUER?: string;
  OAUTH_JWT_PUBLIC_PEM?: string;
}

export interface AuthWebChatControlGrant {
  device_id: string;
  endpoint_ref: string;
  provider: string;
  account_ref: string;
}

export interface AuthPageAssistGrant {
  device_id: string;
  endpoint_ref: string;
}

export type McpAuthResult =
  | {
      ok: true;
      source: "dev_bearer" | "static_bearer" | "oauth_jwt" | "oauth_edge";
      clientId?: string;
      connectorId?: string;
      grantGeneration?: number;
      principalType?: string;
      deviceId?: string;
      webchatControlGrants?: readonly AuthWebChatControlGrant[];
      pageAssistGrants?: readonly AuthPageAssistGrant[];
      platformAccount?: string | null;
      mcpInitialized?: boolean;
      firstToolCall?: boolean;
    }
  | { ok: false; code: "mcp_auth_failed" };

export interface OAuthMcpAuthDeps {
  verifyEdgeToken?: (token: string) => Promise<{
    ok: boolean;
    clientId?: string;
    connectorId?: string;
    grantGeneration?: number;
    principalType?: string;
    deviceId?: string;
    platformAccount?: string | null;
    mcpInitialized?: boolean;
    firstToolCall?: boolean;
    webchatControlGrants?: readonly AuthWebChatControlGrant[];
    pageAssistGrants?: readonly AuthPageAssistGrant[];
  }>;
  verifyLegacyClient?: (clientId: string) => Promise<boolean>;
}

let cachedPublicPem = "";
let cachedPublicKey: CryptoKey | undefined;

function presentedBearer(request: Request): string | null {
  const raw = request.headers.get("authorization") ?? "";
  const match = /^Bearer\s+([^\s]+)$/i.exec(raw.trim());
  return match ? match[1] : null;
}

function pemDer(pem: string, label: string): Uint8Array {
  const begin = `-----BEGIN ${label}-----`;
  const end = `-----END ${label}-----`;
  const start = pem.indexOf(begin);
  const stop = pem.indexOf(end);
  if (start < 0 || stop <= start) throw new Error(`oauth-mcp-auth: invalid ${label} PEM`);
  const b64 = pem.slice(start + begin.length, stop).replace(/\s+/g, "");
  if (!b64) throw new Error(`oauth-mcp-auth: empty ${label} PEM`);
  const alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  const out: number[] = [];
  let buffer = 0;
  let bits = 0;
  for (const ch of b64.replace(/=+$/, "")) {
    const value = alphabet.indexOf(ch);
    if (value < 0) throw new Error(`oauth-mcp-auth: invalid ${label} base64`);
    buffer = (buffer << 6) | value;
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out.push((buffer >> bits) & 0xff);
    }
  }
  return Uint8Array.from(out);
}

export async function importRs256PublicKeyPem(pem: string): Promise<CryptoKey> {
  const der = pemDer(pem, "PUBLIC KEY");
  return crypto.subtle.importKey(
    "spki",
    der,
    { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
    false,
    ["verify"],
  );
}

async function publicKeyFor(pem: string): Promise<CryptoKey> {
  if (cachedPublicKey && cachedPublicPem === pem) return cachedPublicKey;
  const key = await importRs256PublicKeyPem(pem);
  cachedPublicPem = pem;
  cachedPublicKey = key;
  return key;
}

/**
 * Phase-4 transition auth for /mcp.
 *
 * - Temporary dev bearer remains accepted for operator smoke tests.
 * - A production-issuer RS256 JWT is accepted using the migrated public key.
 * - Opaque legacy access tokens are intentionally not accepted here yet; the
 *   OAuthStateDO integration adds that fallback before Phase 5.
 * - Missing OAuth config fails closed for JWTs and never weakens the dev gate.
 */
export async function authenticateMcpRequest(
  request: Request,
  env: OAuthMcpAuthEnv,
  deps: OAuthMcpAuthDeps = {},
): Promise<McpAuthResult> {
  const dev = authenticateStaticMcpBearer(request, env.DEV_MCP_BEARER_SECRET);
  if (dev.ok) return { ok: true, source: "dev_bearer" };

  const staticExpiryRaw = env.STATIC_MCP_BEARER_EXPIRES_AT_MS?.trim();
  const staticExpiry = staticExpiryRaw ? Number(staticExpiryRaw) : undefined;
  const staticBearerActive = staticExpiry === undefined
    ? true
    : Number.isSafeInteger(staticExpiry) && staticExpiry > Date.now();
  if (staticBearerActive) {
    const staticBearer = authenticateStaticMcpBearer(request, env.STATIC_MCP_BEARER_SECRET);
    if (staticBearer.ok) return { ok: true, source: "static_bearer" };
  }

  const token = presentedBearer(request);
  if (!token) return { ok: false, code: "mcp_auth_failed" };
  const issuer = env.OAUTH_ISSUER?.trim();
  const legacyIssuer = env.OAUTH_LEGACY_ISSUER?.trim();
  const pem = env.OAUTH_JWT_PUBLIC_PEM;
  if (token.includes(".") && issuer && pem) {
    let publicKey: CryptoKey | undefined;
    try {
      publicKey = await publicKeyFor(pem);
    } catch {
      // A corrupt/invalid PEM must not throw out of authentication; fall
      // through to the Edge-issued / opaque-compatible verification below.
      publicKey = undefined;
    }
    const issuers = [issuer, legacyIssuer]
      .filter((value): value is string => Boolean(value))
      .filter((value, index, values) => values.indexOf(value) === index);
    for (const candidate of issuers) {
      if (!publicKey) break;
      try {
        const identity = createOAuthIdentity(candidate);
        const verifier = createRs256AccessTokenVerifier(identity, publicKey);
        const verdict = await verifier.verify(token, Math.floor(Date.now() / 1000));
        if (!verdict.ok) continue;
        const legacyShape = verdict.principalType === undefined
          && verdict.deviceId === undefined
          && verdict.connectorId === undefined
          && verdict.grantGeneration === undefined;
        if (legacyShape && deps.verifyLegacyClient) {
          if (!verdict.clientId) return { ok: false, code: "mcp_auth_failed" };
          try {
            if (!(await deps.verifyLegacyClient(verdict.clientId))) {
              return { ok: false, code: "mcp_auth_failed" };
            }
          } catch {
            return { ok: false, code: "mcp_auth_failed" };
          }
        }
        if (legacyShape) {
          const result: AccessTokenInfo = verdict.clientId
            ? { ok: true, clientId: verdict.clientId }
            : { ok: true };
          return result.clientId
            ? { ok: true, source: "oauth_jwt", clientId: result.clientId }
            : { ok: true, source: "oauth_jwt" };
        }
      } catch {
        // Try the next exact, deployment-proven issuer. Edge-issued JWTs fall
        // through to the Durable Object verifier below.
      }
    }
  }

  if (deps.verifyEdgeToken) {
    try {
      const edge = await deps.verifyEdgeToken(token);
      if (edge.ok) {
        if (!edge.clientId) return { ok: false, code: "mcp_auth_failed" };
        return {
          ok: true,
          source: "oauth_edge",
          clientId: edge.clientId,
          ...(edge.connectorId
            ? { connectorId: edge.connectorId, grantGeneration: edge.grantGeneration }
            : {}),
          ...(edge.platformAccount ? { platformAccount: edge.platformAccount } : {}),
          ...(edge.mcpInitialized !== undefined ? { mcpInitialized: edge.mcpInitialized } : {}),
          ...(edge.firstToolCall !== undefined ? { firstToolCall: edge.firstToolCall } : {}),
          ...(edge.principalType ? { principalType: edge.principalType } : {}),
          ...(edge.deviceId ? { deviceId: edge.deviceId } : {}),
          ...(edge.webchatControlGrants ? { webchatControlGrants: edge.webchatControlGrants } : {}),
          ...(edge.pageAssistGrants ? { pageAssistGrants: edge.pageAssistGrants } : {}),
        };
      }
    } catch {
      // Fail closed below.
    }
  }
  return { ok: false, code: "mcp_auth_failed" };
}
