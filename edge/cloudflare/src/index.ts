/**
 * index.ts — Cloudflare Worker entry for Herdr Edge.
 *
 * Routes:
 *
 *   GET  /health                          edge health (no DO involved)
 *   GET  /info                            route/stage table for debugging
 *   GET  /status/:workstationId           DO presence snapshot (dev-open)
 *   GET  /devices                         fleet-admin device inventory
 *   POST /devices/credential-rebind      fleet-admin verifier-only credential repair
 *   POST /devices/pairings               fleet-admin pairing session creation
 *   POST /devices/pairings/consume       one-time pairing consumption by a new device
 *   GET  /semantic/status  POST /semantic/chat  optional enrolled-device semantic proxy
 *   GET  /ws/:workstationId               workstation link WSS upgrade (auth)
 *   POST /artifacts  GET|DELETE /artifacts/:id   private R2 generic artifact relay
 *   GET  /mcp  POST /mcp                  public MCP transport
 *   /.well-known/*                        OAuth / MCP discovery
 *
 * The workstation-link bearer check happens HERE (before the DO); the DO then
 * binds hello.workstationId to the route key and enforces protocol version.
 */

import { handleArtifactRequest, sweepExpiredArtifacts } from "./artifact-relay.js";
import {
  authenticateStaticMcpBearer,
  extractEd25519AuthHeaders,
  extractLinkCredential,
  isAllowedRequestOrigin,
  SharedSecretLinkAuthenticator,
  hasLinkApplicationProtocol,
} from "./auth.js";
import { resolveDeviceAuthMode, type Env } from "./env.js";
import { errorResult } from "./errors.js";
import { edgeIdentity, MCP_SERVER_VERSION } from "./version.js";
import { EPOCH2_CONTRACT } from "./contracts/epoch2.js";
import { PREVIOUS_RUNTIME_EXECUTION_CONTRACT } from "./contracts/runtime.js";
import { handleMcp } from "./mcp-handler.js";
import { handleSemanticProxy } from "./semantic-proxy.js";
import {
  createSessionlessMcpProbeResponse,
  serializeMcpResponse,
} from "./mcp-chatgpt-transport.js";
import { readBodyBounded } from "./payload.js";
import { makeLimits } from "./limits.js";
import { createLogger } from "./logger.js";
import { McpMinuteAttribution } from "./mcp-attribution.js";
import { WorkstationDO } from "./workstation-do.js";
import { OAuthStoreDO } from "./oauth-store-do.js";
import { DeviceRegistryDO } from "./device-registry-do.js";
import {
  authenticateDeviceCredential,
  authenticateDeviceCredentialForDirectSync,
  authenticateModeAwareDevice,
  consumeDeviceUpgradeBridge,
  consumePairingSession,
  createPairingSession,
  ensureLegacyDeviceRegistration,
  getDeviceAuthAudit,
  issueAuthChallenge,
  issueDeviceDirectToken,
  listPublicDevices,
  readBodyBytesAndJsonBounded,
  renameRegisteredDevice,
  rebindRegisteredDeviceCredential,
  resolveDeviceRouteWithContext,
  revokeDeviceDirectTokens,
  revokeRegisteredDevice,
  resolveDeviceRoute,
  selfClaimDevicePublicKey,
  syncDeviceDirectTokens,
  upsertDeviceTailnetBinding,
} from "./device-directory.js";
import {
  loadDirectTokenKeyring,
  signDirectRevocationSnapshot,
  signDirectToken,
  type DirectRevocationSnapshot,
  type DirectTokenClaims,
} from "./direct-token-crypto.js";
import { normalizeDeviceId } from "./device-model.js";
import {
  authenticateMcpRequest,
  type AuthPageAssistGrant,
  type AuthWebChatControlGrant,
} from "./oauth-mcp-auth.js";
import { createOAuthIdentity, hashOAuthApprovalCode } from "./oauth-edge.js";
import { createOAuthPublicStore, handleOAuthPublic } from "./oauth-public.js";
import { randomBase64UrlToken } from "./oauth-token-crypto.js";
import { sha256Hex } from "./device-crypto.js";

/** Provider-scoped WebChat control grant marker: every account of the provider on the endpoint. */
const WEBCHAT_CONTROL_PROVIDER_SCOPE_ACCOUNT = "*";

export { DeviceRegistryDO, OAuthStoreDO, WorkstationDO };

const logger = createLogger("edge-worker");
const mcpMinuteAttribution = new McpMinuteAttribution(logger);

/**
 * #630 §7.8 Q4: an auth failure has no authenticated device to key the reject
 * ring on, so it gets the structured log line only — never a fabricated id and
 * never a stored write (the flag therefore reports no failed write).
 */
function logMigrateRejectWithoutDevice(code: string): void {
  try {
    logger.warn("page_assist_migrate_rejected", {
      code,
      stage: "validate",
      device_id: null,
      plan_digest: null,
      idempotency_key_sha256_8: null,
      reject_audit_write_failed: false,
    });
  } catch {
    // Logging is best effort: it must never change the rejection response.
  }
}

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "content-type": "application/json" },
  });
}

function noStoreJsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: {
      "content-type": "application/json",
      "cache-control": "no-store",
      pragma: "no-cache",
    },
  });
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function deviceNameFromLinkRequest(request: Request): string | undefined {
  const encoded = request.headers.get("x-herdr-device-name-b64");
  if (!encoded || encoded.length > 1024 || !/^[A-Za-z0-9_-]+$/.test(encoded)) return undefined;
  try {
    const b64 = encoded.replace(/-/g, "+").replace(/_/g, "/");
    const pad = b64.length % 4 === 0 ? "" : "=".repeat(4 - (b64.length % 4));
    const binary = atob(b64 + pad);
    const bytes = new Uint8Array(binary.length);
    for (let index = 0; index < binary.length; index++) bytes[index] = binary.charCodeAt(index);
    const name = new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(bytes).trim();
    return name.length > 0 && name.length <= 128 ? name : undefined;
  } catch {
    return undefined;
  }
}

/**
 * #721: map the Durable Object's Page Assist grant failure reason to a
 * stable, specific response code. `page_assist_grant_update_failed` stays as
 * the true catch-all for an unknown reason.
 */
function mapPageAssistGrantFailure(code: string | undefined): { code: string; status: number } {
  switch (code) {
    case "not_found":
      return { code: "page_assist_grant_connector_not_found", status: 404 };
    case "revoked":
      return { code: "page_assist_grant_revoked", status: 409 };
    case "capacity":
      return { code: "page_assist_grant_capacity_reached", status: 409 };
    case "invalid_record":
      return { code: "page_assist_grant_record_invalid", status: 500 };
    // The Durable Object bounds the grant fields itself and answers 400
    // `bad_request` for a malformed connector_id / device_id / endpoint_ref /
    // allowed / changed_by. Mapping it explicitly keeps that 400 (and its
    // distinct code) instead of letting a malformed body fall through to the
    // catch-all as a 409 store failure. The catch-all stays for codes the
    // Durable Object cannot currently produce.
    case "bad_request":
      return { code: "page_assist_grant_request_invalid", status: 400 };
    default:
      return { code: "page_assist_grant_update_failed", status: 409 };
  }
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const identity = edgeIdentity({
      edgeEnv: env.EDGE_ENV,
      edgeProject: env.EDGE_PROJECT,
      edgeVersion: env.EDGE_VERSION,
    });

    // ---- Public OAuth/discovery surface. This runs before MCP auth so
    // discovery, DCR, authorize and token exchange remain reachable exactly
    // like the current localhost runtime.
    const oauthResponse = await handleEdgeOAuthPublic(request, env);
    if (oauthResponse) return oauthResponse;

    // ---- Optional semantic proxy. The Worker keeps the provider secret;
    // enrolled workstations only receive the bounded semantic result.
    if (
      (request.method === "GET" && url.pathname === "/semantic/status")
      || (request.method === "POST" && url.pathname === "/semantic/chat")
    ) {
      return handleSemanticProxy(request, env);
    }

    // ---- /health: stable edge role, no DO dependency.
    if (request.method === "GET" && url.pathname === "/health") {
      return jsonResponse({
        ok: true,
        service: identity.edgeProject,
        stage: identity.edgeEnv,
        edgeVersion: identity.edgeVersion,
        edgeEnv: identity.edgeEnv,
        contractEpoch: identity.contractEpoch,
        contractHash: identity.contractHash,
        // Two-stage rollout fence. `/health` is an admission gate, not the
        // final compatibility proof: it must stay parseable by a Link built
        // before the current runtime epoch, so the oldest still-supported
        // identity is published first (`runtimeContract*`, the frozen epoch-2
        // catalog view) and `currentRuntimeContract*` carries the
        // rollback-compatible runtime identity (the previous execution
        // contract) that a pre-upgrade Link reads first. Whether this Edge
        // actually accepts the current epoch is proven only by the
        // authenticated `hello_ack`.
        runtimeContractEpoch: EPOCH2_CONTRACT.contract_epoch,
        runtimeContractHash: EPOCH2_CONTRACT.contract_hash,
        currentRuntimeContractEpoch:
          PREVIOUS_RUNTIME_EXECUTION_CONTRACT.contract_epoch,
        currentRuntimeContractHash:
          PREVIOUS_RUNTIME_EXECUTION_CONTRACT.contract_hash,
        timestampMs: Date.now(),
      });
    }

    // ---- /info: route + stage table.
    if (request.method === "GET" && url.pathname === "/info") {
      const authMode = resolveDeviceAuthMode(env);
      return jsonResponse({
        ok: true,
        service: identity.edgeProject,
        stage: identity.edgeEnv,
        edgeVersion: identity.edgeVersion,
        deviceAuthMode: authMode.ok ? authMode.mode : "invalid",
        publicContract: { epoch: identity.contractEpoch, hash: identity.contractHash },
        runtimeContract: { epoch: identity.runtimeContractEpoch, hash: identity.runtimeContractHash },
        previousRuntimeContract: {
          epoch: PREVIOUS_RUNTIME_EXECUTION_CONTRACT.contract_epoch,
          hash: PREVIOUS_RUNTIME_EXECUTION_CONTRACT.contract_hash,
        },
        routes: [
          { path: "/health", stage: "stable" },
          { path: "/info", stage: "dev" },
          { path: "/auth/challenge", stage: "pair-ed25519 single-use host-bound challenge" },
          { path: "/ws/:workstationId", stage: "dev (WS upgrade, link auth)" },
          { path: "/status/:workstationId", stage: "dev (DO presence)" },
          { path: "/devices/self-claim", stage: "device self-claim Ed25519 public key" },
          { path: "/devices/auth-audit", stage: "fleet-admin device auth audit statistics" },
          { path: "/devices/revoke-self", stage: "device self-revoke (exact credential binding)" },
          { path: "/devices/revoke", stage: "fleet-admin revoke of any enrolled device" },
          { path: "/devices", stage: "fleet-admin device inventory" },
          { path: "/devices/pairings", stage: "fleet-admin device pairing creation" },
          { path: "/devices/pairings/consume", stage: "one-time device pairing consumption" },
          { path: "/semantic/status", stage: "optional semantic provider capability probe" },
          { path: "/semantic/chat", stage: "optional enrolled-device semantic chat proxy" },
          { path: "/mcp", stage: `public MCP epoch-${identity.contractEpoch} + sessionless ChatGPT SSE` },
          { path: "/artifacts", stage: "private R2 generic artifact relay (auth + capability)" },
          { path: "/.well-known/mcp.json", stage: "public MCP discovery" },
          { path: "/.well-known/oauth-*", stage: "public OAuth discovery" },
        ],
      });
    }

    // ---- One-time OAuth state import/admin. The route is effectively absent
    // when OAUTH_IMPORT_SECRET is unset; the secret is deleted after migration.
    if (url.pathname.startsWith("/__admin/oauth/")) {
      return handleOAuthAdmin(request, env);
    }

    // ---- Authenticated, non-sensitive OAuth state diagnostics.
    if (request.method === "GET" && url.pathname === "/status/oauth") {
      const auth = await authenticateEdgeMcpRequest(request, env);
      if (!auth.ok) return jsonResponse({ ok: false, code: "mcp_auth_failed" }, 401);
      const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
      const response = await stub.fetch(new Request("https://oauth.internal/internal/oauth/stats"));
      const stats = await response.json() as Record<string, unknown>;
      return jsonResponse({
        ok: response.ok,
        issuer: env.OAUTH_ISSUER ?? null,
        clients: stats.clients ?? 0,
        access: stats.access ?? 0,
        refresh: stats.refresh ?? 0,
        codes: stats.codes ?? 0,
        approvals: stats.approvals ?? 0,
        grants: stats.grants ?? 0,
      }, response.ok ? 200 : 503);
    }

    // ---- Connector approval bootstrap. Fleet administration belongs to an
    // enrolled Device or Worker operator credential. Approved Connectors remain
    // ordinary MCP principals and never become fleet-administration channels.
    // Pre-v0.4.6 OAuth tokens likewise keep ordinary MCP compatibility only.
    if (request.method === "GET" && url.pathname === "/connectors") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const store = createOAuthPublicStore(env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1")));
      const inventory = await store.connectorInventory();
      return inventory.ok === false
        ? noStoreJsonResponse(inventory, 503)
        : noStoreJsonResponse(inventory);
    }

    if (request.method === "POST" && url.pathname === "/connectors/inspect") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      const rawTarget =
        parsed.ok && isRecord(parsed.value)
          ? typeof parsed.value.target_id === "string"
            ? parsed.value.target_id
            : typeof parsed.value.connector_id === "string"
              ? parsed.value.connector_id
              : typeof parsed.value.request_id === "string"
                ? parsed.value.request_id
                : null
          : null;
      if (!parsed.ok || rawTarget === null) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const targetId = rawTarget.trim();
      if (!targetId || targetId.length > 256) {
        return noStoreJsonResponse({ ok: false, code: "invalid_connector_approval" }, 400);
      }
      const response = await oauthInternal(env, "/internal/oauth/connector/inspect", {
        target_id: targetId,
        now_ms: Date.now(),
      });
      const payload = (await response.json().catch(() => null)) as Record<string, unknown> | null;
      if (!response.ok || !payload || payload.ok !== true) {
        return noStoreJsonResponse(
          { ok: false, code: typeof payload?.code === "string" ? payload.code : "connector_not_found" },
          response.status === 400 ? 400 : 404,
        );
      }
      return noStoreJsonResponse(payload);
    }

    // ---- Managed third-party OAuth 2.0 Authorization Code clients (Gemini Team, enterprise MCP platforms).
    if (request.method === "GET" && url.pathname === "/connectors/clients") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const includeRevoked = url.searchParams.get("all") === "1" || url.searchParams.get("all") === "true";
      const response = await oauthInternal(env, "/internal/oauth/managed-client/list", {
        include_revoked: includeRevoked,
      });
      const payload = (await response.json().catch(() => null)) as Record<string, unknown> | null;
      return response.ok && payload
        ? noStoreJsonResponse(payload)
        : noStoreJsonResponse({ ok: false, code: "oauth_client_inventory_unavailable" }, 503);
    }

    if (request.method === "POST" && url.pathname === "/connectors/clients") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 16 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.name !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const name = parsed.value.name.trim();
      if (!name || name.length > 256 || Array.from(name).some((ch) => ch.charCodeAt(0) <= 0x1f || ch.charCodeAt(0) === 0x7f)) {
        return noStoreJsonResponse({ ok: false, code: "invalid_oauth_client_name" }, 400);
      }
      const rawRedirects = Array.isArray(parsed.value.redirect_uris) ? parsed.value.redirect_uris : [];
      if (rawRedirects.length === 0 || rawRedirects.length > 16) {
        return noStoreJsonResponse({ ok: false, code: "invalid_redirect_uri" }, 400);
      }
      const redirectUris: string[] = [];
      for (const item of rawRedirects) {
        if (typeof item !== "string" || !isValidManagedHttpsRedirectUri(item)) {
          return noStoreJsonResponse({ ok: false, code: "invalid_redirect_uri" }, 400);
        }
        if (!redirectUris.includes(item)) redirectUris.push(item);
      }
      const authMethodRaw = parsed.value.token_endpoint_auth_method ?? "client_secret_post";
      if (authMethodRaw !== "client_secret_post" && authMethodRaw !== "client_secret_basic") {
        return noStoreJsonResponse({ ok: false, code: "invalid_token_auth_method" }, 400);
      }
      const result = await createManagedOAuthClient(env, {
        name,
        redirectUris,
        tokenEndpointAuthMethod: authMethodRaw,
        createdBy: fleetAdmin,
      });
      return result.ok
        ? noStoreJsonResponse(result, 201)
        : noStoreJsonResponse({ ok: false, code: result.code }, result.code === "oauth_not_configured" ? 503 : 409);
    }

    if (request.method === "POST" && url.pathname === "/connectors/clients/inspect") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.client_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const clientId = parsed.value.client_id.trim();
      if (!clientId || clientId.length > 256) return noStoreJsonResponse({ ok: false, code: "invalid_client_id" }, 400);
      const response = await oauthInternal(env, "/internal/oauth/managed-client/inspect", { client_id: clientId });
      const payload = (await response.json().catch(() => null)) as Record<string, unknown> | null;
      return response.ok && payload
        ? noStoreJsonResponse(payload)
        : noStoreJsonResponse(
            { ok: false, code: typeof payload?.code === "string" ? payload.code : "oauth_client_not_found" },
            response.status === 404 ? 404 : response.status === 409 ? 409 : 400,
          );
    }

    if (request.method === "POST" && url.pathname === "/connectors/clients/rotate") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.client_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const clientId = parsed.value.client_id.trim();
      if (!clientId || clientId.length > 256) return noStoreJsonResponse({ ok: false, code: "invalid_client_id" }, 400);
      const result = await rotateManagedOAuthClient(env, clientId, fleetAdmin);
      return result.ok
        ? noStoreJsonResponse(result)
        : noStoreJsonResponse(
            { ok: false, code: result.code },
            result.code === "oauth_client_not_found" ? 404 : 409,
          );
    }

    if (request.method === "POST" && url.pathname === "/connectors/clients/revoke") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.client_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const clientId = parsed.value.client_id.trim();
      if (!clientId || clientId.length > 256) return noStoreJsonResponse({ ok: false, code: "invalid_client_id" }, 400);
      const response = await oauthInternal(env, "/internal/oauth/managed-client/revoke", {
        client_id: clientId,
        revoked_by: fleetAdmin,
        now_ms: Date.now(),
      });
      const payload = (await response.json().catch(() => null)) as Record<string, unknown> | null;
      return response.ok && payload
        ? noStoreJsonResponse({ ok: true, action: "oauth_client_revoke", ...payload })
        : noStoreJsonResponse(
            { ok: false, code: typeof payload?.code === "string" ? payload.code : "oauth_client_not_found" },
            response.status === 404 ? 404 : 409,
          );
    }

    if (request.method === "POST" && url.pathname === "/connectors/approve") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const requestId = typeof parsed.value.request_id === "string" ? parsed.value.request_id.trim() : "";
      const code = typeof parsed.value.code === "string" ? parsed.value.code.trim() : "";
      if (!requestId || requestId.length > 256 || !/^\d{6}$/.test(code)) {
        return noStoreJsonResponse({ ok: false, code: "invalid_connector_approval" }, 400);
      }
      const result = await approveConnectorRequest(env, requestId, code, fleetAdmin);
      return result.ok
        ? noStoreJsonResponse({ action: "connector_approve", ...result })
        : noStoreJsonResponse({ ok: false, code: result.code }, result.code === "invalid_code" ? 403 : result.code === "locked" ? 423 : 404);
    }

    if (request.method === "POST" && url.pathname === "/connectors/cancel") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.request_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const requestId = parsed.value.request_id.trim();
      if (!requestId || requestId.length > 256) {
        return noStoreJsonResponse({ ok: false, code: "invalid_connector_approval" }, 400);
      }
      const result = await cancelConnectorRequest(env, requestId);
      return result.ok
        ? noStoreJsonResponse({ action: "connector_cancel", request_id: requestId, ...result })
        : noStoreJsonResponse({ ok: false, code: result.code }, result.code === "already_used" ? 409 : 404);
    }

    if (request.method === "POST" && url.pathname === "/connectors/revoke") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const connectorId = typeof parsed.value.connector_id === "string" ? parsed.value.connector_id.trim() : "";
      const clientId = typeof parsed.value.client_id === "string" ? parsed.value.client_id.trim() : "";
      if ((connectorId.length > 0) === (clientId.length > 0)) {
        return noStoreJsonResponse({ ok: false, code: "invalid_connector_revoke" }, 400);
      }
      if (connectorId) {
        if (!/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)) {
          return noStoreJsonResponse({ ok: false, code: "invalid_connector_id" }, 400);
        }
        const result = await revokeConnectorInstance(env, connectorId, fleetAdmin);
        return result.ok
          ? noStoreJsonResponse({ ok: true, action: "connector_revoke", connector_id: connectorId })
          : noStoreJsonResponse({ ok: false, code: result.code }, result.code === "connector_not_found" ? 404 : 500);
      }
      if (clientId.length > 4096) return noStoreJsonResponse({ ok: false, code: "invalid_client_id" }, 400);
      const result = await revokeConnectorClient(env, clientId, fleetAdmin);
      return result.ok
        ? noStoreJsonResponse({ ok: true, action: "connector_client_revoke", client_id: clientId })
        : noStoreJsonResponse({ ok: false, code: result.code }, 500);
    }

    // ---- Non-interactive automation principals (GitLab CI, other CI/CD).
    // These are Worker-owned service principals, not global bearer secrets.
    // Their long-lived client_secret is returned only by create/rotate and is
    // never persisted in plaintext by the Worker. Automation principals may
    // call ordinary MCP but can never satisfy authenticateFleetAdmin().
    if (request.method === "GET" && url.pathname === "/automations") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const result = await listAutomationClients(env);
      return result.ok
        ? noStoreJsonResponse(result)
        : noStoreJsonResponse(result, 503);
    }

    if (request.method === "POST" && url.pathname === "/automations") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.name !== "string" || typeof parsed.value.device !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const name = parsed.value.name.trim();
      if (!name || name.length > 256) return noStoreJsonResponse({ ok: false, code: "invalid_automation_name" }, 400);
      const deviceSelector = parsed.value.device.trim();
      if (!deviceSelector) return noStoreJsonResponse({ ok: false, code: "invalid_automation_device" }, 400);
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const resolved = await resolveDeviceRouteWithContext(registry, {
        selector: deviceSelector,
        legacyWorkstationId: env.DEFAULT_WORKSTATION_ID ?? "dev-ws1",
      });
      if (!resolved.ok || !resolved.device_id) {
        return noStoreJsonResponse({ ok: false, code: "automation_device_not_routable" }, 400);
      }
      const result = await createAutomationClient(env, name, fleetAdmin, resolved.device_id, resolved.device_name ?? null);
      return result.ok
        ? noStoreJsonResponse(result, 201)
        : noStoreJsonResponse({ ok: false, code: result.code }, result.code === "oauth_not_configured" ? 503 : 409);
    }

    if (request.method === "POST" && url.pathname === "/automations/rotate") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.client_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const clientId = parsed.value.client_id.trim();
      if (!/^svc_[A-Za-z0-9_-]{8,128}$/.test(clientId)) return noStoreJsonResponse({ ok: false, code: "invalid_client_id" }, 400);
      const result = await rotateAutomationClient(env, clientId, fleetAdmin);
      return result.ok
        ? noStoreJsonResponse(result)
        : noStoreJsonResponse({ ok: false, code: result.code }, result.code === "automation_client_not_found" ? 404 : 409);
    }

    if (request.method === "POST" && url.pathname === "/connectors/planner-control") {
      const ownerDevice = await authenticateOwnerDevice(request, env);
      if (!ownerDevice) return noStoreJsonResponse({ ok: false, code: "connector_owner_device_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)
        || Object.keys(parsed.value).some((key) => key !== "action" && key !== "request_id")
        || !["list", "approve", "revoke"].includes(String(parsed.value.action))
        || (parsed.value.action !== "list" && (typeof parsed.value.request_id !== "string"
          || !/^pcr_[A-Za-z0-9_-]{43}$/.test(parsed.value.request_id)))) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const result = await plannerControlStore(env, { ...parsed.value, owner: `device:${ownerDevice}` });
      return noStoreJsonResponse(result, result.ok ? 200 : 403);
    }
    if (request.method === "POST" && url.pathname === "/connectors/webchat-control") {
      const ownerIdentity = await authenticateOwnerDeviceIdentity(request, env);
      if (!ownerIdentity) {
        logger.warn("connector.webchat_control_denied", {
          code: "connector_owner_device_required",
          requesterDeviceId: null,
          requesterWorkstationId: null,
          targetDeviceId: null,
          connectorId: null,
        });
        return noStoreJsonResponse({ ok: false, code: "connector_owner_device_required" }, 401);
      }
      const ownerDevice = ownerIdentity.workstationId;
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const allowedKeys = new Set(["connector_id", "device_id", "endpoint_ref", "provider", "account_ref", "allowed", "scope"]);
      if (Object.keys(parsed.value).some((key) => !allowedKeys.has(key))) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const connectorId = typeof parsed.value.connector_id === "string" ? parsed.value.connector_id.trim() : "";
      const deviceId = typeof parsed.value.device_id === "string" ? parsed.value.device_id.trim() : "";
      const explicitDeviceScope = parsed.value.scope === "device";
      if (parsed.value.scope !== undefined && !explicitDeviceScope) {
        return noStoreJsonResponse({ ok: false, code: "invalid_webchat_control_grant" }, 400);
      }
      if (explicitDeviceScope && (parsed.value.endpoint_ref !== undefined || parsed.value.provider !== undefined || parsed.value.account_ref !== undefined)) {
        return noStoreJsonResponse({ ok: false, code: "invalid_webchat_control_grant" }, 400);
      }
      const requestedEndpointRef = typeof parsed.value.endpoint_ref === "string" ? parsed.value.endpoint_ref.trim() : "";
      const requestedProvider = typeof parsed.value.provider === "string" ? parsed.value.provider.trim() : "";
      // Provider-scoped grants default to every account on the selected endpoint.
      const requestedAccountRef = typeof parsed.value.account_ref === "string" && parsed.value.account_ref.trim()
        ? parsed.value.account_ref.trim()
        : WEBCHAT_CONTROL_PROVIDER_SCOPE_ACCOUNT;
      // Classify the normalized scope before choosing its credential gate.
      // Omitted fields and whitespace must never downgrade */*/* into endpoint scope.
      const deviceWide = explicitDeviceScope
        || (requestedEndpointRef === "*" && requestedProvider === "*" && requestedAccountRef === "*");
      const endpointRef = deviceWide ? "*" : requestedEndpointRef;
      const provider = deviceWide ? "*" : requestedProvider;
      const accountRef = deviceWide ? "*" : requestedAccountRef;
      const normalizedDeviceId = normalizeDeviceId(deviceId);
      if (
        !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)
        || !normalizedDeviceId || normalizedDeviceId !== deviceId
        || !endpointRef || endpointRef.length > 96
        || (endpointRef === "*" && (provider !== "*" || accountRef !== "*"))
        || !accountRef || accountRef.length > 96
        || !provider || provider.length > 32 || !(provider === "*" || /^[a-z0-9][a-z0-9._-]*$/.test(provider))
        || typeof parsed.value.allowed !== "boolean"
      ) {
        return noStoreJsonResponse({ ok: false, code: "invalid_webchat_control_grant" }, 400);
      }
      // Same-fleet authority: owner device A can target another ACTIVE enrolled
      // device B in the same Worker fleet. Device-wide grants additionally
      // require a TRUE enrolled device credential: a legacy shared-secret
      // owner lookup is a registry correlation, not proof of device identity,
      // and can never issue */*//* device scope.
      if (deviceWide && (ownerIdentity.authSource !== "device_credential" || !ownerIdentity.deviceId)) {
        logger.warn("connector.webchat_control_denied", {
          code: "connector_owner_device_mismatch",
          requesterDeviceId: ownerIdentity.deviceId,
          requesterWorkstationId: ownerIdentity.workstationId,
          targetDeviceId: deviceId,
          connectorId,
        });
        return noStoreJsonResponse({ ok: false, code: "connector_owner_device_mismatch" }, 403);
      }
      const target = await fleetDeviceMembership(env, deviceId);
      if (target === "unavailable") {
        return noStoreJsonResponse({ ok: false, code: "connector_target_device_unresolved" }, 503);
      }
      if (!parsed.value.allowed && (target === "suspended" || target === "revoked")) {
        // A deny for an existing same-fleet device that has since been
        // suspended or revoked is a cleanup revoke, not an escalation: it
        // must stay possible so a stale grant cannot resurface when the
        // device is reactivated. It still requires a credential-verified
        // owner; a legacy shared-secret owner never writes grants, and no
        // write of any kind proceeds for unknown devices.
        if (ownerIdentity.authSource !== "device_credential" || !ownerIdentity.deviceId) {
          logger.warn("connector.webchat_control_denied", {
            code: "connector_owner_device_mismatch",
            requesterDeviceId: ownerIdentity.deviceId,
            requesterWorkstationId: ownerIdentity.workstationId,
            targetDeviceId: deviceId,
            connectorId,
          });
          return noStoreJsonResponse({ ok: false, code: "connector_owner_device_mismatch" }, 403);
        }
      } else if (target === "suspended") {
        logger.warn("connector.webchat_control_denied", {
          code: "connector_target_device_suspended",
          requesterDeviceId: ownerIdentity.deviceId,
          requesterWorkstationId: ownerIdentity.workstationId,
          targetDeviceId: deviceId,
          connectorId,
        });
        return noStoreJsonResponse({ ok: false, code: "connector_target_device_suspended" }, 403);
      } else if (target === "revoked") {
        logger.warn("connector.webchat_control_denied", {
          code: "connector_target_device_revoked",
          requesterDeviceId: ownerIdentity.deviceId,
          requesterWorkstationId: ownerIdentity.workstationId,
          targetDeviceId: deviceId,
          connectorId,
        });
        return noStoreJsonResponse({ ok: false, code: "connector_target_device_revoked" }, 403);
      } else if (target !== "member") {
        logger.warn("connector.webchat_control_denied", {
          code: "connector_owner_device_mismatch",
          requesterDeviceId: ownerIdentity.deviceId,
          requesterWorkstationId: ownerIdentity.workstationId,
          targetDeviceId: deviceId,
          connectorId,
        });
        return noStoreJsonResponse({ ok: false, code: "connector_owner_device_mismatch" }, 403);
      }
      const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
      const store = createOAuthPublicStore(stub);
      const record = await store.setWebChatControlGrant({
        connector_id: connectorId,
        device_id: deviceId,
        endpoint_ref: endpointRef,
        provider,
        account_ref: accountRef,
        allowed: parsed.value.allowed,
        changed_by: `device:${ownerIdentity.deviceId ?? ownerIdentity.workstationId}`,
      });
      if (record) {
        logger.info("connector.webchat_control_grant", {
          requesterDeviceId: ownerIdentity.deviceId,
          requesterWorkstationId: ownerIdentity.workstationId,
          targetDeviceId: deviceId,
          connectorId,
          allowed: parsed.value.allowed,
          scope: deviceWide ? "device" : "endpoint",
        });
      }
      return record
        ? noStoreJsonResponse({
          ok: true,
          action: "connector_webchat_control_set",
          connector_id: connectorId,
          device_id: deviceId,
          endpoint_ref: endpointRef,
          provider,
          account_ref: accountRef,
          allowed: parsed.value.allowed,
          scope: deviceWide ? "device" : "endpoint",
          requester_device_id: ownerIdentity.deviceId,
          grants: record.webchat_control,
        })
        : noStoreJsonResponse({ ok: false, code: "webchat_control_grant_update_failed" }, 409);
    }

    if (request.method === "POST" && url.pathname === "/connectors/label") {
      const labelAuthority = await authenticateLabelAuthority(request, env);
      if (!labelAuthority.ok) {
        return noStoreJsonResponse({ ok: false, code: labelAuthority.code }, labelAuthority.status);
      }
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const allowedKeys = new Set(["connector_id", "platform_account"]);
      if (Object.keys(parsed.value).some((key) => !allowedKeys.has(key))) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const connectorId = typeof parsed.value.connector_id === "string" ? parsed.value.connector_id.trim() : "";
      if (!/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)) {
        return noStoreJsonResponse({ ok: false, code: "invalid_connector_id" }, 400);
      }
      if (parsed.value.platform_account !== null && typeof parsed.value.platform_account !== "string") {
        return noStoreJsonResponse({ ok: false, code: "invalid_platform_account" }, 400);
      }
      const response = await oauthInternal(env, "/internal/oauth/connector/label", {
        connector_id: connectorId,
        platform_account: parsed.value.platform_account,
        labeled_by: labelAuthority.principal,
      });
      const payload = await response.json().catch(() => null) as Record<string, unknown> | null;
      return noStoreJsonResponse(payload ?? { ok: false, code: "connector_label_failed" }, response.status);
    }

    if (request.method === "POST" && url.pathname === "/connectors/page-assist/orphans") {
      // #626: read-only orphan list / migrate dry run. Same owner-device auth as allow.
      // Listing is always scoped server-side to the authenticated owner device; a client
      // device_id is only an assertion and must match it.
      const owner = await authenticateOwnerDeviceIdentity(request, env);
      if (!owner) return noStoreJsonResponse({ ok: false, code: "connector_owner_device_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)
        || Object.keys(parsed.value).some((key) => key !== "action" && key !== "from" && key !== "to" && key !== "device_id")
        || (parsed.value.action !== "list" && parsed.value.action !== "plan")) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      if (parsed.value.device_id !== undefined
        && (typeof parsed.value.device_id !== "string" || normalizeDeviceId(parsed.value.device_id) !== parsed.value.device_id)) {
        return noStoreJsonResponse({ ok: false, code: "orphans_invalid_device_id" }, 400);
      }
      let scopedDeviceId: string | undefined;
      if (parsed.value.action === "list" || parsed.value.action === "plan") {
        const authDevice = owner.deviceId === null ? null : normalizeDeviceId(owner.deviceId);
        // Fail closed: no registry device identity (legacy shared-secret auth) -> no listing, no plan.
        if (!authDevice) return noStoreJsonResponse({ ok: false, code: "orphans_device_unresolved" }, 403);
        if (parsed.value.device_id !== undefined && parsed.value.device_id !== authDevice) {
          return noStoreJsonResponse({ ok: false, code: "orphans_device_mismatch" }, 403);
        }
        scopedDeviceId = authDevice;
      }
      const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
      const result = await createOAuthPublicStore(stub).pageAssistOrphans({
        action: parsed.value.action,
        ...(typeof parsed.value.from === "string" ? { from: parsed.value.from } : {}),
        ...(typeof parsed.value.to === "string" ? { to: parsed.value.to } : {}),
        ...(scopedDeviceId !== undefined ? { device_id: scopedDeviceId } : {}),
      });
      return noStoreJsonResponse(result.body, result.status);
    }

    if (request.method === "POST" && url.pathname === "/connectors/page-assist/migrate") {
      // #630: --confirm write path. Same owner-device auth as allow; the
      // authenticated registry device scopes the whole migration (the DO
      // rejects cross-device rows before any digest comparison).
      const owner = await authenticateOwnerDeviceIdentity(request, env);
      if (!owner) {
        logMigrateRejectWithoutDevice("connector_owner_device_required");
        return noStoreJsonResponse({ ok: false, code: "connector_owner_device_required" }, 401);
      }
      const authDevice = owner.deviceId === null ? null : normalizeDeviceId(owner.deviceId);
      if (!authDevice) {
        logMigrateRejectWithoutDevice("migrate_device_unresolved");
        return noStoreJsonResponse({ ok: false, code: "migrate_device_unresolved" }, 403);
      }
      const parsed = await readBodyBounded(request, 8 * 1024);
      // #630 §7.6/§7.8 Q4: an authenticated shape rejection is still one slim
      // reject entry, recorded in the DO (§7.9 applies to nothing else). Only
      // the two fields the route would otherwise validate are forwarded, and
      // the DO normalizes them; the original status/code/body are untouched.
      const supplied: Record<string, unknown> = parsed.ok && isRecord(parsed.value) ? parsed.value : {};
      const suppliedDigest = typeof supplied.plan_digest === "string" ? supplied.plan_digest : "";
      const suppliedKey = typeof supplied.idempotency_key === "string" ? supplied.idempotency_key : "";
      const rejectMigrate = async (status: number, code: string): Promise<Response> => {
        try {
          const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
          await createOAuthPublicStore(stub).pageAssistMigrateReject({
            device_id: authDevice,
            code,
            stage: "validate",
            plan_digest: suppliedDigest,
            idempotency_key: suppliedKey,
          });
        } catch {
          // Best effort: an unreachable or failing audit write must never change
          // the rejection status, code, or response bytes.
        }
        return noStoreJsonResponse({ ok: false, code }, status);
      };
      if (!parsed.ok || !isRecord(parsed.value)
        || Object.keys(parsed.value).some((key) => key !== "from" && key !== "to" && key !== "plan_digest" && key !== "idempotency_key")) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return rejectMigrate(!parsed.ok && parsed.code === "payload_too_large" ? 413 : 400, code);
      }
      const from = typeof parsed.value.from === "string" ? parsed.value.from : "";
      const to = typeof parsed.value.to === "string" ? parsed.value.to : "";
      const planDigest = typeof parsed.value.plan_digest === "string" ? parsed.value.plan_digest : "";
      const idempotencyKey = typeof parsed.value.idempotency_key === "string" ? parsed.value.idempotency_key : "";
      if (!/^conn_[A-Za-z0-9_-]{8,128}$/.test(from) || !/^conn_[A-Za-z0-9_-]{8,128}$/.test(to)) {
        return rejectMigrate(400, "migrate_invalid_connector_id");
      }
      if (from === to) {
        // B1: same fixed code as the DO confirm path for from === to.
        return rejectMigrate(400, "migrate_source_is_current");
      }
      if (!/^[0-9a-f]{64}$/.test(planDigest)) {
        return rejectMigrate(400, "migrate_invalid_plan_digest");
      }
      if (!/^[A-Za-z0-9_-]{16,64}$/.test(idempotencyKey)) {
        return rejectMigrate(400, idempotencyKey === "" ? "migrate_idempotency_key_required" : "migrate_idempotency_key_invalid");
      }
      const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
      const result = await createOAuthPublicStore(stub).pageAssistMigrate({
        from, to, plan_digest: planDigest, idempotency_key: idempotencyKey,
        device_id: authDevice, by: `device:${authDevice}`,
      });
      return noStoreJsonResponse(result.body, result.status);
    }

    if (request.method === "POST" && url.pathname === "/connectors/page-assist") {
      const ownerDevice = await authenticateOwnerDevice(request, env);
      if (!ownerDevice) return noStoreJsonResponse({ ok: false, code: "connector_owner_device_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const allowedKeys = new Set(["connector_id", "device_id", "endpoint_ref", "allowed"]);
      if (Object.keys(parsed.value).some((key) => !allowedKeys.has(key))) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const connectorId = typeof parsed.value.connector_id === "string" ? parsed.value.connector_id.trim() : "";
      const deviceId = typeof parsed.value.device_id === "string" ? parsed.value.device_id.trim() : "";
      const endpointRef = typeof parsed.value.endpoint_ref === "string" ? parsed.value.endpoint_ref.trim() : "";
      const normalizedDeviceId = normalizeDeviceId(deviceId);
      if (
        !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)
        || !normalizedDeviceId || normalizedDeviceId !== deviceId
        || !endpointRef || endpointRef.length > 96 || /[\u0000-\u001f\u007f]/.test(endpointRef)
        // Page Assist grants are per-endpoint only. A wildcard endpoint here
        // would derive a full *//*//* WebChat device-scope grant at forward
        // time, so it is rejected at the public surface (#644 security gate).
        || endpointRef === "*"
        || typeof parsed.value.allowed !== "boolean"
      ) {
        return noStoreJsonResponse({ ok: false, code: "invalid_page_assist_grant" }, 400);
      }
      const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
      const store = createOAuthPublicStore(stub);
      const update = await store.setPageAssistGrant({
        connector_id: connectorId,
        device_id: deviceId,
        endpoint_ref: endpointRef,
        allowed: parsed.value.allowed,
        changed_by: `device:${ownerDevice}`,
      });
      if (update.ok && update.record) {
        return noStoreJsonResponse({
          ok: true,
          action: "connector_page_assist_set",
          connector_id: connectorId,
          device_id: deviceId,
          endpoint_ref: endpointRef,
          allowed: parsed.value.allowed,
          grants: update.record.page_assist,
        });
      }
      // #721: keep the Durable Object's reason instead of collapsing every
      // failure into one code, so an operator can tell a mistyped connector id
      // from a revoked connector from a full grant record.
      const mapped = mapPageAssistGrantFailure(update.code);
      return noStoreJsonResponse({ ok: false, code: mapped.code }, mapped.status);
    }

    if (request.method === "POST" && url.pathname === "/automations/revoke") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "fleet_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.client_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const clientId = parsed.value.client_id.trim();
      if (!/^svc_[A-Za-z0-9_-]{8,128}$/.test(clientId)) return noStoreJsonResponse({ ok: false, code: "invalid_client_id" }, 400);
      const result = await revokeAutomationClient(env, clientId, fleetAdmin);
      return result.ok
        ? noStoreJsonResponse({ ok: true, action: "automation_revoke", client_id: clientId })
        : noStoreJsonResponse({ ok: false, code: result.code }, result.code === "automation_client_not_found" ? 404 : 409);
    }

    // ---- Device pairing control plane. Pairing creation requires Worker-owned
    // fleet-admin auth; consumption requires only the raw pairing_id plus
    // the six-digit code, so a second workstation never needs Cloudflare
    // deploy credentials. Raw pairing material is returned once and never
    // stored or logged; the DO keeps only digest-keyed, HMAC-bound verifiers.
    // The six-digit code NEVER travels in a URL/URI/query — consumption is
    // JSON-body-only; only the pairing_id may appear in a descriptor/fragment.
    if (request.method === "POST" && url.pathname === "/auth/challenge") {
      const modeRes = resolveDeviceAuthMode(env);
      if (!modeRes.ok) return noStoreJsonResponse({ ok: false, code: modeRes.code }, 503);
      if (modeRes.mode === "off") {
        return noStoreJsonResponse({ ok: false, code: "ed25519_auth_disabled" }, 503);
      }
      const boundHost = url.hostname.toLowerCase();
      if (!isAllowedRequestOrigin(request.headers.get("origin"), url, new Set([boundHost]))) {
        return noStoreJsonResponse({ ok: false, code: "challenge_origin_mismatch" }, 403);
      }
      const parsed = await readBodyBounded(request, 4 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.workstation_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      for (const key of Object.keys(parsed.value)) {
        if (key !== "workstation_id" && key !== "purpose" && key !== "ttl_seconds") {
          return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
        }
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const issued = await issueAuthChallenge(registry, {
        workstation_id: parsed.value.workstation_id,
        bound_host: boundHost,
        ...(parsed.value.purpose !== undefined ? { purpose: parsed.value.purpose as "authenticate" | "ws_link" | "self_claim" } : {}),
        ...(parsed.value.ttl_seconds !== undefined ? { ttl_seconds: parsed.value.ttl_seconds as number } : {}),
      });
      return noStoreJsonResponse(issued.body, issued.status);
    }

    if (request.method === "GET" && url.pathname === "/devices/auth-audit") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "device_inventory_admin_required" }, 401);
      const modeRes = resolveDeviceAuthMode(env);
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const audit = await getDeviceAuthAudit(registry);
      return noStoreJsonResponse(
        {
          ...audit.body,
          auth_mode: modeRes.ok ? modeRes.mode : "invalid",
        },
        audit.status,
      );
    }

    if (request.method === "POST" && url.pathname === "/devices/self-claim") {
      const modeRes = resolveDeviceAuthMode(env);
      if (!modeRes.ok) return noStoreJsonResponse({ ok: false, code: modeRes.code }, 503);
      if (modeRes.mode === "off") {
        return noStoreJsonResponse({ ok: false, code: "ed25519_auth_disabled" }, 503);
      }
      if (modeRes.mode === "enforce") {
        return noStoreJsonResponse({ ok: false, code: "bearer_auth_disabled" }, 403);
      }
      const requestHost = url.hostname.toLowerCase();
      if (!isAllowedRequestOrigin(request.headers.get("origin"), url, new Set([requestHost]))) {
        return noStoreJsonResponse({ ok: false, code: "challenge_origin_mismatch" }, 403);
      }
      const bodyRead = await readBodyBytesAndJsonBounded(request, 4 * 1024);
      if (!bodyRead.ok) {
        return noStoreJsonResponse({ ok: false, code: bodyRead.code }, bodyRead.status);
      }
      if (!isRecord(bodyRead.value) || typeof bodyRead.value.public_key !== "string") {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      for (const key of Object.keys(bodyRead.value)) {
        if (key !== "public_key" && key !== "workstation_id") {
          return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
        }
      }
      const headerWs = request.headers.get("x-herdr-workstation")?.trim() ?? "";
      const bodyWs = typeof bodyRead.value.workstation_id === "string" ? bodyRead.value.workstation_id.trim() : null;
      if (!headerWs || !/^[A-Za-z0-9_.-]{1,64}$/.test(headerWs)) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      if (bodyWs !== null && bodyWs !== headerWs) {
        return noStoreJsonResponse({ ok: false, code: "workstation_id_mismatch" }, 400);
      }
      const bearer = extractLinkCredential(request);
      if (!bearer.ok || bearer.transport !== "authorization") {
        return noStoreJsonResponse({ ok: false, code: "link_auth_failed" }, 401);
      }
      const edHeaders = extractEd25519AuthHeaders(request);
      if (edHeaders === "absent" || !edHeaders.ok) {
        return noStoreJsonResponse({ ok: false, code: "link_auth_failed" }, 401);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const claimed = await selfClaimDevicePublicKey(registry, {
        workstation_id: headerWs,
        credential: bearer.credential,
        challenge_id: edHeaders.challengeId,
        signature_b64u: edHeaders.signatureB64u,
        public_key: bodyRead.value.public_key,
        request_host: requestHost,
        request_path: `${url.pathname}${url.search}`,
        body_sha256: bodyRead.bodySha256,
      });
      if (claimed.status === 409 && claimed.body.code === "public_key_already_bound") {
        logger.warn("device.self_claim_hijack_blocked", {
          workstation_id: headerWs,
          alert_id: claimed.body.alert_id ?? null,
          existing_key_fingerprint: claimed.body.existing_key_fingerprint ?? null,
          attempted_key_fingerprint: claimed.body.attempted_key_fingerprint ?? null,
        });
      }
      return noStoreJsonResponse(claimed.body, claimed.status);
    }

    if (request.method === "GET" && url.pathname === "/devices") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "device_inventory_admin_required" }, 401);
      const modeRes = resolveDeviceAuthMode(env);
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      try {
        const [devices, audit] = await Promise.all([
          listPublicDevices(
            registry,
            (workstationId) => env.WORKSTATION_DO.get(env.WORKSTATION_DO.idFromName(workstationId)),
          ),
          getDeviceAuthAudit(registry),
        ]);
        return noStoreJsonResponse({
          ok: true,
          devices,
          auth_audit: audit.status === 200
            ? {
                auth_mode: modeRes.ok ? modeRes.mode : "invalid",
                enforce_ready: audit.body.enforce_ready ?? false,
                counts: audit.body.counts ?? null,
                recent_auth_methods: audit.body.recent_auth_methods ?? null,
              }
            : null,
          observed_at_ms: Date.now(),
        });
      } catch {
        return noStoreJsonResponse({ ok: false, code: "device_registry_unavailable" }, 503);
      }
    }

    if (request.method === "POST" && url.pathname === "/devices/credential-rebind") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "credential_rebind_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)
        || typeof parsed.value.device_id !== "string"
        || typeof parsed.value.credential_verifier_sha256 !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const keys = Object.keys(parsed.value);
      if (keys.some((key) => key !== "device_id" && key !== "credential_verifier_sha256")) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const result = await rebindRegisteredDeviceCredential(registry, {
        device_id: parsed.value.device_id,
        credential_verifier_sha256: parsed.value.credential_verifier_sha256,
      });
      return result.ok
        ? noStoreJsonResponse({ ok: true, device_id: result.device_id, credential_id: result.credential_id, updated_at_ms: result.updated_at_ms })
        : noStoreJsonResponse({ ok: false, code: result.code }, result.status);
    }

    if (request.method === "POST" && url.pathname === "/devices/pairings") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "pairing_admin_required" }, 401);
      const modeRes = resolveDeviceAuthMode(env);
      if (!modeRes.ok) return noStoreJsonResponse({ ok: false, code: modeRes.code }, 503);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const transportPolicy = parsed.value.transport_policy === undefined ? "any" : parsed.value.transport_policy;
      if (transportPolicy !== "any" && transportPolicy !== "direct_only") {
        return noStoreJsonResponse({ ok: false, code: "invalid_transport_policy" }, 400);
      }
      if (transportPolicy === "direct_only" && modeRes.mode === "off") {
        return noStoreJsonResponse({ ok: false, code: "ed25519_auth_disabled" }, 503);
      }
      if (transportPolicy !== "direct_only" && modeRes.mode === "enforce") {
        return noStoreJsonResponse({ ok: false, code: "direct_only_pairing_required" }, 403);
      }
      const input: {
        ttl_seconds?: number;
        name?: string;
        worker_context: string;
        require_empty_fleet?: boolean;
        recover_device_id?: string;
        transport_policy?: "any" | "direct_only";
        bound_host?: string;
      } = {
        worker_context: pairingWorkerContext(env),
        transport_policy: transportPolicy,
        ...(transportPolicy === "direct_only" ? { bound_host: url.hostname.toLowerCase() } : {}),
      };
      if (parsed.value.ttl_seconds !== undefined) input.ttl_seconds = parsed.value.ttl_seconds as number;
      if (parsed.value.name !== undefined) input.name = parsed.value.name as string;
      if (parsed.value.require_empty_fleet === true) input.require_empty_fleet = true;
      if (parsed.value.recover_device_id !== undefined) {
        if (typeof parsed.value.recover_device_id !== "string") return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
        input.recover_device_id = parsed.value.recover_device_id;
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const result = await createPairingSession(registry, input);
      return result.ok
        ? noStoreJsonResponse({
            ok: true,
            pairing_id: result.pairing.pairing_id,
            code: result.pairing.code,
            expires_at_ms: result.pairing.expires_at_ms,
            worker_origin: url.origin,
            ...(result.pairing.transport_policy === "direct_only"
              ? { transport_policy: "direct_only", window_max_ttl_seconds: 600 }
              : {}),
          })
        : noStoreJsonResponse({ ok: false, code: result.code }, result.status);
    }

    if (request.method === "POST" && url.pathname === "/devices/pairings/consume") {
      const modeRes = resolveDeviceAuthMode(env);
      if (!modeRes.ok) return noStoreJsonResponse({ ok: false, code: modeRes.code }, 503);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.pairing_id !== "string" || typeof parsed.value.code !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const viaRelay = isViaRelayRequest(request);
      const hasPublicKeyField = parsed.value.public_key !== undefined || parsed.value.public_key_proof !== undefined;
      if (viaRelay && hasPublicKeyField) {
        return noStoreJsonResponse({ ok: false, code: "direct_only_pairing_required", fallback_allowed: false }, 403);
      }
      if (modeRes.mode === "off" && hasPublicKeyField) {
        return noStoreJsonResponse({ ok: false, code: "ed25519_auth_disabled", fallback_allowed: false }, 503);
      }
      const input: {
        pairing_id: string;
        code: string;
        name?: string;
        worker_context: string;
        via_relay: boolean;
        request_host: string;
        enforce_direct_only: boolean;
        public_key?: string;
        public_key_proof?: string;
      } = {
        pairing_id: parsed.value.pairing_id,
        code: parsed.value.code,
        worker_context: pairingWorkerContext(env),
        via_relay: viaRelay,
        request_host: url.hostname.toLowerCase(),
        enforce_direct_only: modeRes.mode === "enforce",
      };
      if (parsed.value.name !== undefined) input.name = parsed.value.name as string;
      if (typeof parsed.value.public_key === "string") input.public_key = parsed.value.public_key;
      if (typeof parsed.value.public_key_proof === "string") input.public_key_proof = parsed.value.public_key_proof;
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const result = await consumePairingSession(registry, input);
      const linkUpstreamOrigin = resolveWorkersDevLinkUpstreamOrigin(env);
      if (!result.ok) {
        return noStoreJsonResponse(
          {
            ok: false,
            code: result.code,
            ...(result.fallback_allowed !== undefined ? { fallback_allowed: result.fallback_allowed } : {}),
          },
          result.status,
        );
      }
      if (modeRes.mode === "enforce" && result.credential.transport_policy !== "direct_only") {
        return noStoreJsonResponse({ ok: false, code: "direct_only_pairing_required", fallback_allowed: false }, 403);
      }
      return noStoreJsonResponse({
        ok: true,
        device_id: result.credential.device_id,
        workstation_id: result.credential.workstation_id,
        credential_id: result.credential.credential_id,
        ...(result.credential.device_secret !== undefined ? { device_secret: result.credential.device_secret } : {}),
        recovered_existing: result.credential.recovered_existing,
        ...(result.credential.public_key_bound ? { public_key_bound: true } : {}),
        ...(result.credential.public_key_fingerprint ? { public_key_fingerprint: result.credential.public_key_fingerprint } : {}),
        ...(result.credential.auth_mode ? { auth_mode: result.credential.auth_mode } : {}),
        ...(result.credential.transport_policy === "direct_only" ? { transport_policy: "direct_only" } : {}),
        ...(linkUpstreamOrigin ? { link_upstream_origin: linkUpstreamOrigin } : {}),
      });
    }

    if (request.method === "POST" && url.pathname === "/devices/revoke-self") {
      const bodyRead = await readBodyBytesAndJsonBounded(request, 8 * 1024);
      if (!bodyRead.ok || !isRecord(bodyRead.value) || typeof bodyRead.value.workstation_id !== "string") {
        const code = bodyRead.ok ? "bad_request" : bodyRead.code;
        return noStoreJsonResponse({ ok: false, code }, !bodyRead.ok ? bodyRead.status : 400);
      }
      const workstationId = bodyRead.value.workstation_id.trim();
      if (!workstationId || !/^[A-Za-z0-9_.-]{1,64}$/.test(workstationId)) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const authenticated = await authenticateModeAwareDevice(request, env, {
        workstationId,
        precomputedBodySha256: bodyRead.bodySha256,
      });
      if (!authenticated.ok) {
        const status = authenticated.status === 503 || authenticated.status === 413 || authenticated.status === 400
          ? authenticated.status
          : 401;
        return noStoreJsonResponse({ ok: false, code: authenticated.code }, status);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const revoked = await revokeRegisteredDevice(registry, authenticated.device_id);
      if (revoked.ok) return noStoreJsonResponse({ ok: true, device_id: revoked.device_id });
      return noStoreJsonResponse(
        { ok: false, code: revoked.code, retryable: revoked.retryable },
        revoked.code === "revoke_teardown_failed" ? 503 : 404,
      );
    }

    if (request.method === "POST" && url.pathname === "/devices/rename-self") {
      const bodyRead = await readBodyBytesAndJsonBounded(request, 8 * 1024);
      if (!bodyRead.ok || !isRecord(bodyRead.value) || typeof bodyRead.value.workstation_id !== "string" || typeof bodyRead.value.name !== "string") {
        const code = bodyRead.ok ? "bad_request" : bodyRead.code;
        return noStoreJsonResponse({ ok: false, code }, !bodyRead.ok ? bodyRead.status : 400);
      }
      const workstationId = bodyRead.value.workstation_id.trim();
      const name = bodyRead.value.name.trim();
      if (!workstationId || !/^[A-Za-z0-9_.-]{1,64}$/.test(workstationId) || !name || name.length > 128) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const deviceAuth = await authenticateModeAwareDevice(request, env, {
        workstationId,
        precomputedBodySha256: bodyRead.bodySha256,
      });
      let authorized = deviceAuth.ok;
      // BLOCKER-2: when Ed25519 auth fails, NEVER invoke a second device auth
      // check (zero double-consumption). Only bearer failures may check operator
      // bearer or legacy DEFAULT_WORKSTATION_ID fallback.
      if (!deviceAuth.ok && (!deviceAuth.presentation?.ok || deviceAuth.presentation.kind !== "ed25519")) {
        const presentedWorkstation = request.headers.get("x-herdr-workstation")?.trim() ?? "";
        if (workstationId === env.DEFAULT_WORKSTATION_ID && presentedWorkstation === workstationId) {
          const mcp = await authenticateEdgeMcpRequest(request, env);
          if (mcp.ok && (mcp.source === "dev_bearer" || mcp.source === "static_bearer")) {
            authorized = true;
          } else if (
            deviceAuth.mode !== "enforce" &&
            deviceAuth.mode !== "invalid" &&
            (deviceAuth.code === "device_not_found" || deviceAuth.code === "device_credential_missing")
          ) {
            const legacy = new SharedSecretLinkAuthenticator({ secret: env.LINK_SHARED_SECRET });
            authorized = legacy.authenticate(request, workstationId, Date.now()).ok;
          }
        }
      }
      if (!authorized) return noStoreJsonResponse({ ok: false, code: "rename_auth_failed" }, 401);

      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const renamed = await renameRegisteredDevice(registry, workstationId, name);
      if (renamed.ok) {
        return noStoreJsonResponse({
          ok: true,
          device_id: renamed.device_id,
          name: renamed.name,
          updated_at_ms: renamed.updated_at_ms,
          wrote_registry: renamed.wrote_registry,
        });
      }
      const status = renamed.code === "device_not_found" ? 404
        : renamed.code === "device_revoked" || renamed.code === "registry_corrupt" ? 409
          : renamed.code === "invalid_device_name" ? 400
            : 503;
      return noStoreJsonResponse({ ok: false, code: renamed.code }, status);
    }

    // ---- Fleet-admin revoke of any enrolled device. The caller supplies only
    // the canonical target device_id — never a workstation_id or target secret.
    // Authorization is the same Worker-owned fleet-admin contract used for
    // pairing creation; enrolled devices have no owner/member hierarchy.
    if (request.method === "POST" && url.pathname === "/devices/revoke") {
      const fleetAdmin = await authenticateFleetAdmin(request, env);
      if (!fleetAdmin) return noStoreJsonResponse({ ok: false, code: "revoke_admin_required" }, 401);
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value) || typeof parsed.value.device_id !== "string") {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const deviceId = parsed.value.device_id.trim();
      if (!deviceId) return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const revoked = await revokeRegisteredDevice(registry, deviceId);
      if (revoked.ok) {
        return noStoreJsonResponse({ ok: true, device_id: revoked.device_id, revoked_at_ms: revoked.revoked_at_ms });
      }
      if (revoked.code === "device_not_found") return noStoreJsonResponse({ ok: false, code: "device_not_found" }, 404);
      if (revoked.code === "invalid_device_id") return noStoreJsonResponse({ ok: false, code: "invalid_device_id" }, 400);
      return noStoreJsonResponse({ ok: false, code: revoked.code, retryable: revoked.retryable }, 503);
    }

    // ---- Tailnet direct-token control plane (A5b). Edge only holds bindings
    // and issues/revokes Ed25519-signed tokens and 5-minute revocation
    // snapshots; it never carries direct tailnet traffic. All four routes
    // require real per-device credentials (or Worker operator for revoke) and
    // explicitly reject legacy LINK_SHARED_SECRET and OAuth Connector tokens.
    if (request.method === "POST" && url.pathname === "/devices/tailnet-binding") {
      const deviceAuth = await authenticateStrictDevice(request, env);
      if (!deviceAuth.ok) {
        return noStoreJsonResponse({ ok: false, code: deviceAuth.code }, deviceAuth.status);
      }
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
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
      for (const key of Object.keys(parsed.value)) {
        if (!allowedKeys.has(key)) return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      if (parsed.value.device_id !== undefined) {
        const requestedId = typeof parsed.value.device_id === "string"
          ? normalizeDeviceId(parsed.value.device_id)
          : null;
        if (requestedId === null || requestedId !== deviceAuth.device_id) {
          return noStoreJsonResponse({ ok: false, code: "device_id_mismatch" }, 403);
        }
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      if (parsed.value.endpoint === null) {
        if (
          (parsed.value.runtime_generation !== undefined && parsed.value.runtime_generation !== null)
          || (parsed.value.instance !== undefined && parsed.value.instance !== null)
          || (parsed.value.ttl_seconds !== undefined && parsed.value.ttl_seconds !== null)
        ) {
          return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
        }
        const result = await upsertDeviceTailnetBinding(registry, {
          device_id: deviceAuth.device_id,
          endpoint: null,
          ...(parsed.value.tailnet_node_stable_id !== undefined
            ? { tailnet_node_stable_id: parsed.value.tailnet_node_stable_id as string }
            : {}),
          ...(parsed.value.tailnet_user_id !== undefined
            ? { tailnet_user_id: parsed.value.tailnet_user_id as string }
            : {}),
        });
        return result.ok
          ? noStoreJsonResponse({
              ok: true,
              device_id: result.device_id,
              unbound: result.unbound,
              binding: result.binding,
            })
          : noStoreJsonResponse({ ok: false, code: result.code }, result.status);
      }

      const result = await upsertDeviceTailnetBinding(registry, {
        device_id: deviceAuth.device_id,
        tailnet_node_stable_id: parsed.value.tailnet_node_stable_id as string,
        tailnet_user_id: parsed.value.tailnet_user_id as string,
        endpoint: parsed.value.endpoint as { ip: string; port: number },
        runtime_generation: parsed.value.runtime_generation as string,
        instance: parsed.value.instance as string,
        ...(parsed.value.ttl_seconds !== undefined ? { ttl_seconds: parsed.value.ttl_seconds as number } : {}),
      });
      return result.ok
        ? noStoreJsonResponse({
            ok: true,
            device_id: result.device_id,
            unbound: result.unbound,
            binding: result.binding,
          })
        : noStoreJsonResponse({ ok: false, code: result.code }, result.status);
    }

    if (request.method === "POST" && url.pathname === "/devices/direct-tokens/issue") {
      const deviceAuth = await authenticateStrictDevice(request, env);
      if (!deviceAuth.ok) {
        return noStoreJsonResponse({ ok: false, code: deviceAuth.code }, deviceAuth.status);
      }
      const loaded = await loadDirectTokenKeyring(env);
      if (!loaded.ok) {
        return noStoreJsonResponse({ ok: false, code: loaded.code }, 503);
      }
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const allowedKeys = new Set([
        "target_device_id",
        "caller_tailnet_node_id",
        "caller_tailnet_user_id",
        "ttl_seconds",
      ]);
      for (const key of Object.keys(parsed.value)) {
        if (!allowedKeys.has(key)) return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      if (
        typeof parsed.value.target_device_id !== "string"
        || typeof parsed.value.caller_tailnet_node_id !== "string"
        || typeof parsed.value.caller_tailnet_user_id !== "string"
      ) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const issuedResult = await issueDeviceDirectToken(registry, {
        caller_device_id: deviceAuth.device_id,
        target_device_id: parsed.value.target_device_id,
        caller_tailnet_node_id: parsed.value.caller_tailnet_node_id,
        caller_tailnet_user_id: parsed.value.caller_tailnet_user_id,
        ...(parsed.value.ttl_seconds !== undefined ? { ttl_seconds: parsed.value.ttl_seconds as number } : {}),
      });
      if (!issuedResult.ok) {
        return noStoreJsonResponse({ ok: false, code: issuedResult.code }, issuedResult.status);
      }
      const issued = issuedResult.issued;
      const claims: DirectTokenClaims = {
        v: 1,
        kid: loaded.keyring.kid,
        jti: issued.jti,
        iss: directTokenIssuer(env, url),
        caller_device_id: issued.caller_device_id,
        caller_tailnet_node_id: issued.caller_tailnet_node_id,
        caller_tailnet_user_id: issued.caller_tailnet_user_id,
        target_device_id: issued.target_device_id,
        iat_ms: issued.iat_ms,
        exp_ms: issued.exp_ms,
        min_revocation_seq: issued.min_revocation_seq,
      };
      const token = await signDirectToken(loaded.keyring.signingKey, claims);
      return noStoreJsonResponse({
        ok: true,
        token,
        token_id: issued.jti,
        kid: claims.kid,
        iat_ms: claims.iat_ms,
        exp_ms: claims.exp_ms,
        min_revocation_seq: claims.min_revocation_seq,
        target_device_id: issued.target_device_id,
        target_tailnet_endpoint: issued.target_tailnet_endpoint,
        target_runtime_generation: issued.target_runtime_generation,
        target_instance: issued.target_instance,
      });
    }

    if (request.method === "POST" && url.pathname === "/devices/direct-tokens/revoke") {
      const revoker = await authenticateDirectTokenRevoker(request, env);
      if (!revoker.ok) {
        return noStoreJsonResponse({ ok: false, code: revoker.code }, revoker.status);
      }
      const loaded = await loadDirectTokenKeyring(env);
      if (!loaded.ok) {
        return noStoreJsonResponse({ ok: false, code: loaded.code }, 503);
      }
      const parsed = await readBodyBounded(request, 8 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      for (const key of Object.keys(parsed.value)) {
        if (key !== "token_id" && key !== "device_id") {
          return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
        }
      }
      const hasTokenId = parsed.value.token_id !== undefined;
      const hasDeviceId = parsed.value.device_id !== undefined;
      if (hasTokenId === hasDeviceId) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const revoked = hasTokenId
        ? typeof parsed.value.token_id === "string"
          ? await revokeDeviceDirectTokens(registry, { token_id: parsed.value.token_id })
          : { ok: false as const, code: "invalid_token_id", status: 400 }
        : typeof parsed.value.device_id === "string"
          ? await revokeDeviceDirectTokens(registry, { device_id: parsed.value.device_id })
          : { ok: false as const, code: "invalid_device_id", status: 400 };
      return revoked.ok
        ? noStoreJsonResponse({
            ok: true,
            revoked_count: revoked.revoked_count,
            revocation_seq: revoked.revocation_seq,
            ...(revoked.already_revoked !== undefined ? { already_revoked: revoked.already_revoked } : {}),
          })
        : noStoreJsonResponse({ ok: false, code: revoked.code }, revoked.status);
    }

    if (request.method === "GET" && url.pathname === "/devices/direct-tokens/sync") {
      const deviceAuth = await authenticateStrictDeviceForDirectSync(request, env);
      if (!deviceAuth.ok) {
        return noStoreJsonResponse({ ok: false, code: deviceAuth.code }, deviceAuth.status);
      }
      const requestedTarget = url.searchParams.get("target_device_id");
      if (requestedTarget !== null) {
        const normalizedTarget = normalizeDeviceId(requestedTarget);
        if (normalizedTarget === null || normalizedTarget !== deviceAuth.device_id) {
          return noStoreJsonResponse({ ok: false, code: "device_id_mismatch" }, 403);
        }
      }
      const loaded = await loadDirectTokenKeyring(env);
      if (!loaded.ok) {
        return noStoreJsonResponse({ ok: false, code: loaded.code }, 503);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const synced = await syncDeviceDirectTokens(registry, deviceAuth.device_id);
      if (!synced.ok) {
        return noStoreJsonResponse({ ok: false, code: synced.code }, synced.status);
      }
      const snapshot: DirectRevocationSnapshot = {
        v: 1,
        kid: loaded.keyring.kid,
        iss: directTokenIssuer(env, url),
        ...synced.snapshot,
      };
      const snapshotEnvelope = await signDirectRevocationSnapshot(loaded.keyring.signingKey, snapshot);
      return noStoreJsonResponse({
        ok: true,
        snapshot_envelope: snapshotEnvelope,
        snapshot,
        public_keys: loaded.keyring.publicKeys,
      });
    }

    if (request.method === "POST" && url.pathname === "/devices/upgrade-bridge/consume") {
      const deviceAuth = await authenticateStrictDevice(request, env);
      if (!deviceAuth.ok) {
        return noStoreJsonResponse({ ok: false, code: deviceAuth.code }, deviceAuth.status);
      }
      const parsed = await readBodyBounded(request, 4 * 1024);
      if (!parsed.ok || !isRecord(parsed.value)) {
        const code = parsed.ok ? "bad_request" : parsed.code;
        return noStoreJsonResponse({ ok: false, code }, !parsed.ok && parsed.code === "payload_too_large" ? 413 : 400);
      }
      const allowedKeys = new Set(["attempt_id", "instance", "epoch", "pair_digest", "phase"]);
      for (const key of Object.keys(parsed.value)) {
        if (!allowedKeys.has(key)) return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      if (
        typeof parsed.value.attempt_id !== "string"
        || typeof parsed.value.instance !== "string"
        || typeof parsed.value.epoch !== "number"
        || typeof parsed.value.pair_digest !== "string"
        || (parsed.value.phase !== undefined && parsed.value.phase !== "consume" && parsed.value.phase !== "complete")
      ) {
        return noStoreJsonResponse({ ok: false, code: "bad_request" }, 400);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const consumed = await consumeDeviceUpgradeBridge(registry, {
        device_id: deviceAuth.device_id,
        attempt_id: parsed.value.attempt_id,
        instance: parsed.value.instance,
        epoch: parsed.value.epoch,
        pair_digest: parsed.value.pair_digest,
        ...(parsed.value.phase !== undefined ? { phase: parsed.value.phase } : {}),
      });
      return noStoreJsonResponse(consumed.body, consumed.status);
    }

    // ---- /status/:workstationId — dev presence via DO.
    const statusMatch = /^\/status\/([^/]+)$/.exec(url.pathname);
    if (request.method === "GET" && statusMatch) {
      const devAuth = await authenticateEdgeMcpRequest(request, env);
      if (!devAuth.ok) return jsonResponse(errorResult("link_auth_failed", { message: "dev MCP authorization required" }), 401);
      const workstationId = decodeURIComponent(statusMatch[1]);
      const stub = env.WORKSTATION_DO.get(env.WORKSTATION_DO.idFromName(workstationId));
      try {
        const internal = new Request("https://do.internal/internal/status", { method: "GET" });
        const internalResp = await stub.fetch(internal);
        return new Response(internalResp.body, {
          status: internalResp.status,
          headers: { "content-type": "application/json" },
        });
      } catch (e) {
        logger.warn("status.do_error", { workstationId, error: String(e) });
        return jsonResponse({ ok: false, code: "internal_error", retryable: false, error: String(e) }, 503);
      }
    }

    // ---- /ws/:workstationId — workstation link WSS upgrade (auth first).
    const wsMatch = /^\/ws\/([^/]+)$/.exec(url.pathname);
    if (request.method === "GET" && wsMatch) {
      const workstationId = decodeURIComponent(wsMatch[1]);
      const upgrade = request.headers.get("Upgrade")?.toLowerCase();
      if (upgrade !== "websocket") {
        return jsonResponse(errorResult("bad_request", { message: "expected websocket upgrade" }), 400);
      }
      if (!hasLinkApplicationProtocol(request)) {
        return jsonResponse(errorResult("bad_request", { message: "missing herdr-link.v1 websocket subprotocol" }), 400);
      }
      const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
      const deviceAuth = await authenticateModeAwareDevice(request, env, {
        workstationId,
        expectedPurpose: "ws_link",
      });
      let authenticatedBy: "device" | "legacy" | null = deviceAuth.ok ? "device" : null;

      if (
        !authenticatedBy &&
        !deviceAuth.ok &&
        deviceAuth.presentation?.ok &&
        deviceAuth.presentation.kind === "bearer" &&
        deviceAuth.mode !== "enforce" &&
        deviceAuth.mode !== "invalid" &&
        env.DEFAULT_WORKSTATION_ID === workstationId
      ) {
        const legacyEligible = deviceAuth.code === "device_not_found" || deviceAuth.code === "device_credential_missing";
        if (legacyEligible) {
          const authenticator = new SharedSecretLinkAuthenticator({ secret: env.LINK_SHARED_SECRET });
          const legacyDecision = authenticator.authenticate(request, workstationId, Date.now());
          if (legacyDecision.ok) authenticatedBy = "legacy";
        }
      }

      if (!authenticatedBy) {
        const code = !deviceAuth.ok ? deviceAuth.code : "link_auth_failed";
        logger.warn("ws.upgrade.denied", { workstationId, code });
        return jsonResponse(errorResult("link_auth_failed", { message: "credential rejected", workstationId }), 401);
      }

      if (authenticatedBy === "legacy") {
        try {
          const registered = await ensureLegacyDeviceRegistration(
            registry,
            workstationId,
            deviceNameFromLinkRequest(request),
          );
          if (registered.created) {
            logger.info("device.legacy_registered", { workstationId, deviceId: registered.device_id });
          }
        } catch (error) {
          logger.warn("device.legacy_registration_failed", { workstationId, error: String(error) });
        }
      }
      // Route to the workstation DO — hibernation-safe accept happens there.
      const stub = env.WORKSTATION_DO.get(env.WORKSTATION_DO.idFromName(workstationId));
      return stub.fetch(request);
    }

    // ---- Private generic R2 artifact relay. Not an MCP tool; not public.
    const artifactResponse = await handleArtifactRequest(request, env, {
      verifyEdgeToken: (token) => verifyEdgeAccessToken(env, token),
    });
    if (artifactResponse) return artifactResponse;

    // ---- /mcp + unknown well-known fallback.
    if (url.pathname === "/mcp" || url.pathname.startsWith("/mcp/") || url.pathname.startsWith("/.well-known/")) {
      return handleMcpRouter(request, env);
    }

    return jsonResponse({ ok: false, code: "not_found", retryable: false, path: url.pathname }, 404);
  },

  async scheduled(event: ScheduledEvent, env: Env): Promise<void> {
    const nowMs = Number.isFinite(event.scheduledTime) ? event.scheduledTime : Date.now();
    if (env.ARTIFACT_BUCKET) {
      const result = await sweepExpiredArtifacts(env.ARTIFACT_BUCKET, nowMs);
      logger.info("artifact.sweep", { scanned: result.scanned, deleted: result.deleted });
    }

    // The Worker already runs every ten minutes for artifact expiry. Reuse one
    // deterministic daily tick for Connector lifecycle GC instead of adding a
    // second cron or scanning OAuth state every ten minutes.
    const scheduled = new Date(nowMs);
    if (scheduled.getUTCHours() !== 3 || scheduled.getUTCMinutes() !== 0) return;
    const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
    const response = await stub.fetch(new Request("https://oauth.internal/internal/oauth/connector/sweep-inactive", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        now_ms: nowMs,
        inactive_ms: 30 * 24 * 60 * 60_000,
        limit: 64,
      }),
    }));
    if (!response.ok) {
      logger.warn("connector.inactivity_sweep_failed", { status: response.status });
      return;
    }
    const result = await response.json() as Record<string, unknown>;
    logger.info("connector.inactivity_sweep", {
      scanned: result.scanned ?? 0,
      eligible: result.eligible ?? 0,
      revoked: result.revoked ?? 0,
      deletedTokens: result.deleted_tokens ?? 0,
      remainingEligible: result.remaining_eligible ?? 0,
    });
  },
};

/** MCP-facing router. OAuth/discovery is handled before this function. */
async function handleMcpRouter(request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  const limits = makeLimits(env);
  const isMcpPath = url.pathname === "/mcp" || url.pathname === "/mcp/";

  if (request.method === "OPTIONS" && isMcpPath) {
    return new Response(null, { status: 204, headers: mcpCorsHeaders() });
  }

  const preParsedBody =
    request.method === "POST" && isMcpPath && request.headers.has("authorization")
      ? await readBodyBounded(request.clone(), limits.maxFrameBytes)
      : null;
  const observedMcpStage: "mcp_initialized" | "first_tool_call" | undefined =
    preParsedBody?.ok && isRecord(preParsedBody.value)
      ? preParsedBody.value.method === "initialize"
        ? "mcp_initialized"
        : preParsedBody.value.method === "tools/call"
          ? "first_tool_call"
          : undefined
      : undefined;

  const devAuth = await authenticateEdgeMcpRequest(request, env, observedMcpStage);
  // #1094 P0-b: an enrolled device's own credential may also use /mcp (the
  // same-machine stdio shim fast path). It mints a bound `device:<id>`
  // principal — never fleet admin, never force takeover — so a stolen device
  // credential cannot mint identity, revoke devices, or approve connectors.
  const deviceFleetAuth = devAuth.ok ? null : await authenticateFleetDeviceIdentity(request, env);
  const deviceFleetPrincipal = deviceFleetAuth?.principal ?? null;
  if (!devAuth.ok && !deviceFleetPrincipal) {
    return mcpUnauthorized(env);
  }
  // Human operator credentials mint an operator principal. OAuth Connectors
  // never do, and device credentials mint neither: their authority is the
  // dedicated `device:<id>` fleet authority wired below.
  const mcpFleetPrincipal =
    devAuth.ok && (devAuth.source === "dev_bearer" || devAuth.source === "static_bearer")
      ? `operator:${devAuth.source}`
      : null;
  // `devAuth` may be the failure variant when a device credential carried the
  // request; `authed` narrows every field access below to the ok variant.
  const authed = devAuth.ok ? devAuth : undefined;

  if (request.method === "GET" && isMcpPath) {
    return withMcpCors(createSessionlessMcpProbeResponse({ signal: request.signal }));
  }
  if (request.method === "POST" && isMcpPath) {
    const parsed = preParsedBody ?? await readBodyBounded(request, limits.maxFrameBytes);
    if (!parsed.ok) {
      return withMcpCors(jsonResponse(
        { ok: false, code: parsed.code, retryable: false, reason: parsed.reason },
        parsed.code === "payload_too_large" ? 413 : 400,
      ));
    }
    // A `device:<id>` principal never reaches Edge-local fleet management —
    // pairing, device revoke, and connector approve/revoke — regardless of the
    // fleetAdmin gate inside the handler (defense in depth).
    if (deviceFleetPrincipal && isDevicePrincipalDeniedMcpCall(parsed.value)) {
      return withMcpCors(jsonResponse(
        {
          ok: false,
          code: "device_principal_denied",
          retryable: false,
          message: "device credentials cannot mint, revoke, or approve fleet identities; use an operator credential for Edge-local fleet administration",
        },
        403,
      ));
    }
    const attributionOperation = mcpMinuteAttribution.record(parsed.value);
    // Count only the workstation forward hop(s) this single OpenAI-visible MCP
    // request issues (normally 1; more on a bounded retry). This is NOT total
    // Cloudflare DO/subrequest amplification: device-registry, OAuth-store,
    // planner, fleet and device-resolution DO fetches are excluded. In-process
    // only, adds no requests.
    let workstationForwardCount = 0;
    const workstationId = resolveWorkstation(request, env);
    const webchatControlGrants = authed?.webchatControlGrants ?? [];
    const pageAssistGrants = authed?.pageAssistGrants ?? [];
    const dev = await handleMcp(parsed.value, workstationId, {
      edgeEnv: env.EDGE_ENV,
      crossDeviceGrantEnabled: env.CROSS_DEVICE_GRANT_ENABLED,
      limits,
      client: {
        userAgent: request.headers.get("user-agent"),
        oauthClientId: authed?.clientId ?? null,
        connectorId: authed?.connectorId ?? null,
        platformAccount: authed?.platformAccount ?? null,
        grantGeneration: authed?.grantGeneration ?? null,
        authSource: deviceFleetAuth ? deviceFleetAuth.authSource : authed?.source,
        webchatControlGrants,
        pageAssistGrants,
        // A device credential binds routing to its own device; cross-device
        // read grants are gated by the single decision point in handleMcp.
        automationDeviceId: deviceFleetAuth
          ? deviceFleetAuth.deviceId
          : authed?.principalType === "automation"
            ? (authed.deviceId ?? null)
            : null,
        fleetAdmin: Boolean(mcpFleetPrincipal),
      },
      forward: async (stub: unknown, body: string) => {
        workstationForwardCount += 1;
        const internal = new Request("https://do.internal/internal/forward", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body,
        });
        return (stub as { fetch(r: Request): Promise<Response> }).fetch(internal);
      },
      getStub: (id: string) => env.WORKSTATION_DO.get(env.WORKSTATION_DO.idFromName(id)),
      listDevices: async () => {
        const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
        return listPublicDevices(
          registry,
          (id) => env.WORKSTATION_DO.get(env.WORKSTATION_DO.idFromName(id)),
        );
      },
      createPairing: async (input) => {
        if (!mcpFleetPrincipal) {
          return { ok: false, code: "fleet_admin_required", status: 403 };
        }
        const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
        const pairingInput = {
          worker_context: pairingWorkerContext(env),
          ttl_seconds: input?.ttl_seconds,
          name: input?.name,
        };
        const result = await createPairingSession(registry, pairingInput);
        if (!result.ok) {
          return { ok: false, code: result.code, status: result.status };
        }
        const pairingAddress = `${url.origin}/pair#${result.pairing.pairing_id}`;
        return {
          ok: true,
          pairing_id: result.pairing.pairing_id,
          code: result.pairing.code,
          expires_at_ms: result.pairing.expires_at_ms,
          worker_origin: url.origin,
          pairing_address: pairingAddress,
        };
      },
      revokeDevice: async (deviceId) => {
        if (!mcpFleetPrincipal) {
          return { ok: false, code: "fleet_admin_required", retryable: false };
        }
        const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
        const result = await revokeRegisteredDevice(registry, deviceId);
        if (!result.ok) {
          return {
            ok: false,
            code: result.code,
            retryable: result.retryable,
          };
        }
        return {
          ok: true,
          device_id: result.device_id,
          revoked_at_ms: result.revoked_at_ms,
        };
      },
      plannerControl: async (action, params) => {
        if (authed?.source !== "oauth_edge" || !authed.clientId || !authed.connectorId || !authed.grantGeneration) {
          return { ok: false, code: "planner_control_denied" };
        }
        const { claim_secret, ...input } = params;
        return plannerControlStore(env, { ...input, action, secret: claim_secret,
          client_id: authed.clientId, connector_id: authed.connectorId, grant_generation: authed.grantGeneration });
      },
      fleetControl: async (method, params, capability) => {
        // Dedicated device authority (P0-b): fleet-control reads and
        // non-force mutations, structurally incapable of force takeover.
        let authority = deviceFleetPrincipal
          ? { principal: deviceFleetPrincipal, can_force_takeover: false }
          : authed
            ? fleetControllerAuthority(authed)
            : null;
        if (!authority && capability && authed?.source === "oauth_edge" && authed.connectorId && authed.grantGeneration) {
          const verified = await plannerControlStore(env, { action: "verify", secret: capability,
            client_id: authed.clientId, connector_id: authed.connectorId, grant_generation: authed.grantGeneration });
          if (verified.ok && isRecord(verified.authority) && typeof verified.authority.principal === "string"
            && verified.authority.can_force_takeover === false) {
            authority = { principal: verified.authority.principal, can_force_takeover: false };
          }
        }
        if (!authority) return { ok: false, code: "fleet_control_authorization_required", retryable: false };
        if (method === "herdr_mcp.planner_lease.takeover" && !authority.can_force_takeover) {
          return { ok: false, code: "planner_lease_takeover_forbidden", retryable: false };
        }
        const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
        const response = await registry.fetch(new Request("https://devices.internal/internal/devices/fleet-control", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ method, params, authority, now_ms: Date.now() }),
        }));
        return await response.json() as Record<string, unknown>;
      },
      approveConnector: async (input) => {
        if (!mcpFleetPrincipal) {
          return { ok: false, code: "fleet_admin_required" };
        }
        return approveConnectorRequest(
          env,
          input.request_id,
          input.code,
          mcpFleetPrincipal,
        );
      },
      revokeConnector: async (connectorId) => {
        if (!mcpFleetPrincipal) {
          return { ok: false, code: "fleet_admin_required" };
        }
        return revokeConnectorInstance(env, connectorId, mcpFleetPrincipal);
      },
      resolveDevice: async (selector, args) => {
        const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
        return resolveDeviceRouteWithContext(registry, { selector, args: args as Record<string, unknown> | undefined, legacyWorkstationId: workstationId });
      },
      logger,
    });
    mcpMinuteAttribution.recordWorkstationForward(attributionOperation, workstationForwardCount);
    const method =
      parsed.value !== null &&
      typeof parsed.value === "object" &&
      !Array.isArray(parsed.value) &&
      typeof (parsed.value as Record<string, unknown>).method === "string"
        ? ((parsed.value as Record<string, unknown>).method as string)
        : "";
    return withMcpCors(serializeMcpResponse(dev, {
      userAgent: request.headers.get("user-agent"),
      oauthClientId: authed?.clientId ?? null,
      method,
    }));
  }
  if (url.pathname.startsWith("/.well-known/")) {
    return jsonResponse({ ok: false, code: "not_found", retryable: false, path: url.pathname }, 404);
  }
  return jsonResponse({ ok: false, code: "method_not_allowed", retryable: false, path: url.pathname }, 405);
}

async function handleEdgeOAuthPublic(request: Request, env: Env): Promise<Response | null> {
  if (!env.OAUTH_ISSUER) return null;
  if (!env.LINK_SHARED_SECRET) {
    const path = new URL(request.url).pathname;
    if (path === "/oauth/authorize" || path === "/oauth/authorize/poll") {
      return noStoreJsonResponse({
        error: "server_error",
        error_description: "OAuth fleet approval is not configured",
      }, 503);
    }
  }
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const identity = createOAuthIdentity(env.OAUTH_ISSUER);
  const legacyIssuer = env.OAUTH_LEGACY_ISSUER?.trim();
  const legacyIdentity = legacyIssuer && legacyIssuer.replace(/\/+$/, "") !== identity.issuer
    ? createOAuthIdentity(legacyIssuer)
    : undefined;
  return handleOAuthPublic(request, {
    identity,
    ...(legacyIdentity ? { legacyIdentity } : {}),
    store: createOAuthPublicStore(stub),
    approvalSecret: env.LINK_SHARED_SECRET ?? "",
    fetchFn: globalThis.fetch,
    serverName: "herdr-mcp",
    serverVersion: MCP_SERVER_VERSION,
  });
}

function mcpCorsHeaders(): Headers {
  return new Headers({
    "access-control-allow-origin": "*",
    "access-control-allow-methods": "GET,HEAD,POST,OPTIONS",
    "access-control-allow-headers": "Authorization, Content-Type, Accept, Mcp-Session-Id, Mcp-Protocol-Version",
    "access-control-expose-headers": "WWW-Authenticate, Mcp-Session-Id",
    "access-control-max-age": "86400",
  });
}

function withMcpCors(response: Response): Response {
  const headers = new Headers(response.headers);
  for (const [name, value] of mcpCorsHeaders()) headers.set(name, value);
  return new Response(response.body, {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}

function mcpUnauthorized(env: Env): Response {
  const issuer = env.OAUTH_ISSUER?.replace(/\/+$/, "");
  const headers = mcpCorsHeaders();
  headers.set("content-type", "application/json");
  if (issuer) {
    headers.set(
      "www-authenticate",
      `Bearer resource_metadata="${issuer}/.well-known/oauth-protected-resource/mcp", scope="mcp"`,
    );
  }
  return new Response(
    JSON.stringify({ jsonrpc: "2.0", error: { code: -32000, message: "unauthorized" } }),
    { status: 401, headers },
  );
}

function resolveWorkstation(request: Request, env: Env): string {
  const fromHeader = request.headers.get("x-herdr-workstation");
  if (fromHeader && /^[A-Za-z0-9_.-]{1,64}$/.test(fromHeader)) return fromHeader;
  const fromQuery = new URL(request.url).searchParams.get("workstation");
  if (fromQuery && /^[A-Za-z0-9_.-]{1,64}$/.test(fromQuery)) return fromQuery;
  if (env.DEFAULT_WORKSTATION_ID && /^[A-Za-z0-9_.-]{1,64}$/.test(env.DEFAULT_WORKSTATION_ID)) {
    return env.DEFAULT_WORKSTATION_ID;
  }
  return "dev-ws1";
}

async function handleOAuthAdmin(request: Request, env: Env): Promise<Response> {
  if (!env.OAUTH_IMPORT_SECRET) return jsonResponse({ ok: false, code: "not_found" }, 404);
  if (!authenticateStaticMcpBearer(request, env.OAUTH_IMPORT_SECRET).ok) {
    return jsonResponse({ ok: false, code: "admin_auth_failed" }, 401);
  }
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const url = new URL(request.url);

  if (request.method === "GET" && url.pathname === "/__admin/oauth/stats") {
    const response = await stub.fetch(new Request("https://oauth.internal/internal/oauth/stats"));
    return new Response(response.body, {
      status: response.status,
      headers: { "content-type": "application/json", "cache-control": "no-store" },
    });
  }

  if (request.method === "POST" && url.pathname === "/__admin/oauth/import") {
    const parsed = await readBodyBounded(request, 256 * 1024);
    if (!parsed.ok) {
      return jsonResponse(
        { ok: false, code: parsed.code },
        parsed.code === "payload_too_large" ? 413 : 400,
      );
    }
    const response = await stub.fetch(new Request("https://oauth.internal/internal/oauth/import", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(parsed.value),
    }));
    return new Response(response.body, {
      status: response.status,
      headers: { "content-type": "application/json", "cache-control": "no-store" },
    });
  }

  return jsonResponse({ ok: false, code: "not_found" }, 404);
}

async function verifyEdgeAccessToken(
  env: Env,
  token: string,
  mcpStage?: "mcp_initialized" | "first_tool_call",
): Promise<{
  ok: boolean;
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
}> {
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const response = await stub.fetch(new Request("https://oauth.internal/internal/oauth/access/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      token,
      now_sec: Math.floor(Date.now() / 1000),
      ...(mcpStage ? { mcp_stage: mcpStage } : {}),
    }),
  }));
  if (!response.ok) return { ok: false };
  const payload = await response.json() as Record<string, unknown>;
  const clientId = typeof payload.client_id === "string" ? payload.client_id : undefined;
  const connectorId = typeof payload.connector_id === "string" && /^conn_[A-Za-z0-9_-]{8,128}$/.test(payload.connector_id)
    ? payload.connector_id
    : undefined;
  const grantGeneration = Number.isSafeInteger(payload.grant_generation) && Number(payload.grant_generation) > 0
    ? Number(payload.grant_generation)
    : undefined;
  const principalType = typeof payload.principal_type === "string" ? payload.principal_type : undefined;
  const deviceId = typeof payload.device_id === "string" ? payload.device_id : undefined;
  const platformAccount = typeof payload.platform_account === "string" ? payload.platform_account : null;
  if (!clientId || ((connectorId === undefined) !== (grantGeneration === undefined))) return { ok: false };

  const webchatControlGrants = Array.isArray(payload.webchat_control)
    ? payload.webchat_control.flatMap((value): AuthWebChatControlGrant[] => {
        if (!isRecord(value)) return [];
        return typeof value.device_id === "string"
          && typeof value.endpoint_ref === "string"
          && typeof value.provider === "string"
          && typeof value.account_ref === "string"
          ? [{
              device_id: value.device_id,
              endpoint_ref: value.endpoint_ref,
              provider: value.provider,
              account_ref: value.account_ref,
            }]
          : [];
      })
    : [];
  const pageAssistGrants = Array.isArray(payload.page_assist)
    ? payload.page_assist.flatMap((value): AuthPageAssistGrant[] => {
        if (!isRecord(value)) return [];
        if (typeof value.device_id !== "string" || typeof value.endpoint_ref !== "string") return [];
        // Wildcard Page Assist rows (legacy or injected) never confer
        // authority: they are dropped before they can reach the forward path.
        if (value.endpoint_ref === "*") return [];
        return [{ device_id: value.device_id, endpoint_ref: value.endpoint_ref }];
      })
    : [];
  return {
    ok: true,
    clientId,
    ...(connectorId ? { connectorId, grantGeneration } : {}),
    ...(principalType ? { principalType } : {}),
    ...(deviceId ? { deviceId } : {}),
    ...(webchatControlGrants.length > 0 ? { webchatControlGrants } : {}),
    ...(pageAssistGrants.length > 0 ? { pageAssistGrants } : {}),
    platformAccount,
    mcpInitialized: payload.mcp_initialized === true,
    firstToolCall: payload.first_tool_call === true,
  };
}

/**
 * Edge-local fleet management methods a `device:<id>` principal can never
 * invoke — minting device identity (pair), revoking devices, or
 * approving/revoking OAuth connectors. They stay reachable only through an
 * operator credential.
 */
const DEVICE_PRINCIPAL_DENIED_METHODS: ReadonlySet<string> = new Set([
  "herdr_mcp.device.pair",
  "herdr_mcp.device.revoke",
  "herdr_mcp.connector.approve",
  "herdr_mcp.connector.revoke",
]);

/** True when a parsed JSON-RPC envelope is a herdr_call to a denied fleet method. */
function isDevicePrincipalDeniedMcpCall(body: unknown): boolean {
  if (!isRecord(body) || body.method !== "tools/call") return false;
  const params = isRecord(body.params) ? body.params : null;
  if (!params || params.name !== "herdr_call") return false;
  const args = isRecord(params.arguments) ? params.arguments : null;
  if (!args || typeof args.method !== "string") return false;
  return DEVICE_PRINCIPAL_DENIED_METHODS.has(args.method);
}

async function authenticateEdgeMcpRequest(
  request: Request,
  env: Env,
  mcpStage?: "mcp_initialized" | "first_tool_call",
) {
  return authenticateMcpRequest(request, env, {
    verifyEdgeToken: (token) => verifyEdgeAccessToken(env, token, mcpStage),
    verifyLegacyClient: (clientId) => verifyLegacyOAuthClientGrantFence(env, clientId),
  });
}

async function verifyLegacyOAuthClientGrantFence(env: Env, clientId: string): Promise<boolean> {
  const response = await oauthInternal(env, "/internal/oauth/grant/get", { client_id: clientId });
  if (response.status === 404) {
    // Pre-v0.4.6 clients have no grant record and retain ordinary MCP access
    // until an explicit revoke creates a durable tombstone.
    return true;
  }
  if (!response.ok) return false;
  const payload = await response.json().catch(() => null) as { record?: { status?: string } } | null;
  return payload?.record?.status === "active";
}

/**
 * Stable per-deployment context binding for pairing verifiers. Create and
 * consume requests must carry the same derived context, so a pairing minted by
 * one Worker/deployment can never be consumed against another. Cross-Worker
 * mismatches fail closed inside the registry DO.
 */
function pairingWorkerContext(env: Env): string {
  return `${env.EDGE_PROJECT ?? "herdr-edge"}@${env.EDGE_ENV ?? "dev"}`;
}

function directTokenIssuer(env: Env, url: URL): string {
  const configured = env.OAUTH_ISSUER?.trim().replace(/\/+$/, "");
  return configured && configured.length > 0 ? configured : url.origin;
}

const WORKERS_DEV_HOST_REGEX =
  /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*\.workers\.dev$/;

function normalizeWorkersDevOrigin(raw: string | undefined): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (
    parsed.protocol !== "https:" ||
    parsed.username !== "" ||
    parsed.password !== "" ||
    parsed.port !== "" ||
    (parsed.pathname !== "/" && parsed.pathname !== "") ||
    parsed.search !== "" ||
    parsed.hash !== ""
  ) {
    return null;
  }
  const withoutScheme = trimmed.slice("https://".length);
  const authority = withoutScheme.split("/", 1)[0] ?? "";
  if (authority.includes(":")) return null;
  const host = parsed.hostname.toLowerCase();
  if (!host.endsWith(".workers.dev") || host === "workers.dev" || !WORKERS_DEV_HOST_REGEX.test(host)) {
    return null;
  }
  return `https://${host}`;
}

/**
 * Resolve this Worker's authoritative `*.workers.dev` upstream origin strictly
 * from the explicit `LINK_UPSTREAM_ORIGIN` Worker binding (never from caller
 * headers or body, OAuth issuer bindings, or request `url.origin`). Returns
 * null when unset or invalid so the response omits `link_upstream_origin`.
 */
function resolveWorkersDevLinkUpstreamOrigin(env: Env): string | null {
  return normalizeWorkersDevOrigin(env.LINK_UPSTREAM_ORIGIN);
}

function isViaRelayRequest(request: Request): boolean {
  if (request.headers.has("x-herdr-relay-path") || request.headers.has("x-herdr-relay-hop")) {
    return true;
  }
  const ua = request.headers.get("user-agent")?.trim().toLowerCase() ?? "";
  return ua.startsWith("herdr-relay-");
}

/**
 * Strict enrolled-device authentication for tailnet binding and direct token
 * issuance. Never delegates to `authenticateFleetDevice` and never accepts
 * legacy `LINK_SHARED_SECRET` or OAuth Connector bearer tokens.
 */
async function authenticateStrictDevice(
  request: Request,
  env: Env,
): Promise<
  | { ok: true; device_id: string; credential_id: string | null }
  | { ok: false; code: string; status: number }
> {
  const workstationId = request.headers.get("x-herdr-workstation")?.trim() ?? "";
  if (!workstationId || !/^[A-Za-z0-9_.-]{1,64}$/.test(workstationId)) {
    return { ok: false, code: "link_auth_failed", status: 401 };
  }
  const auth = await authenticateModeAwareDevice(request, env, { workstationId });
  if (auth.ok) {
    return { ok: true, device_id: auth.device_id, credential_id: auth.credential_id };
  }
  if (auth.code === "device_revoked" || auth.code === "device_suspended") {
    return { ok: false, code: auth.code, status: 403 };
  }
  if (auth.status === 503 || auth.status === 413 || auth.status === 400 || auth.status === 403) {
    return { ok: false, code: auth.code, status: auth.status };
  }
  return { ok: false, code: "link_auth_failed", status: 401 };
}

/**
 * Strict enrolled-device authentication for read-only revocation snapshot sync
 * (`GET /devices/direct-tokens/sync`). Allows a revoked or suspended device
 * presenting its real stored credential to pull its own signed denial snapshot
 * (`target_device_active: false`) without accepting wrong secrets, OAuth
 * tokens, or legacy `LINK_SHARED_SECRET`.
 * Single-call `allowInactive: true` ensures Ed25519 challenges are never
 * double-consumed.
 */
async function authenticateStrictDeviceForDirectSync(
  request: Request,
  env: Env,
): Promise<
  | { ok: true; device_id: string; credential_id: string | null }
  | { ok: false; code: string; status: number }
> {
  const workstationId = request.headers.get("x-herdr-workstation")?.trim() ?? "";
  if (!workstationId || !/^[A-Za-z0-9_.-]{1,64}$/.test(workstationId)) {
    return { ok: false, code: "link_auth_failed", status: 401 };
  }
  const auth = await authenticateModeAwareDevice(request, env, {
    workstationId,
    allowInactive: true,
  });
  if (auth.ok) {
    return { ok: true, device_id: auth.device_id, credential_id: auth.credential_id };
  }
  if (auth.status === 503 || auth.status === 413 || auth.status === 400 || auth.status === 403) {
    return { ok: false, code: auth.code, status: auth.status };
  }
  return { ok: false, code: "link_auth_failed", status: 401 };
}

/**
 * Strict revocation authority for `POST /devices/direct-tokens/revoke`:
 * accepts Worker operator (`dev_bearer` / `static_bearer`) or an active
 * enrolled device authenticated via `authenticateDeviceCredential`. Explicitly
 * excludes OAuth Connectors and the legacy `LINK_SHARED_SECRET` branch of
 * `authenticateFleetDevice`.
 */
async function authenticateDirectTokenRevoker(
  request: Request,
  env: Env,
): Promise<
  | { ok: true; kind: "operator"; principal: string }
  | { ok: true; kind: "device"; device_id: string }
  | { ok: false; code: string; status: number }
> {
  const mcp = await authenticateEdgeMcpRequest(request, env);
  if (mcp.ok && (mcp.source === "dev_bearer" || mcp.source === "static_bearer")) {
    return { ok: true, kind: "operator", principal: `operator:${mcp.source}` };
  }
  const device = await authenticateStrictDevice(request, env);
  if (device.ok) {
    return { ok: true, kind: "device", device_id: device.device_id };
  }
  return device;
}

/**
 * Worker-owned fleet administration. There is no owner/member device
 * hierarchy: any active enrolled device is an equivalent administration
 * channel. Worker operator credentials are also accepted. OAuth Connectors,
 * including explicitly approved v0.4.6+ instances, remain ordinary MCP
 * principals and never gain fleet administration merely by being approved.
 */
async function authenticateFleetAdmin(request: Request, env: Env): Promise<string | null> {
  const mcp = await authenticateEdgeMcpRequest(request, env);
  if (mcp.ok) {
    if (mcp.source === "dev_bearer" || mcp.source === "static_bearer") {
      return `operator:${mcp.source}`;
    }
  }
  return authenticateFleetDevice(request, env);
}


/**
 * Narrow write authority for /connectors/label. Unlike fleet administration,
 * a platform-account label steers owner connector selection (the CLI matches
 * connectors by this mutable label), so writing one is owner-only: either a
 * valid Worker operator credential (unchanged operator contract) or the
 * actual OWNER device credential. Any other enrolled fleet member and any
 * legacy shared-secret lookup are rejected; authenticateFleetAdmin keeps its
 * broader semantics for unrelated fleet tools.
 */
async function authenticateLabelAuthority(
  request: Request,
  env: Env,
): Promise<{ ok: true; principal: string } | { ok: false; code: string; status: number }> {
  const mcp = await authenticateEdgeMcpRequest(request, env);
  if (mcp.ok && (mcp.source === "dev_bearer" || mcp.source === "static_bearer")) {
    return { ok: true, principal: `operator:${mcp.source}` };
  }
  // Single-call device authentication: determines BOTH fleet membership and
  // DEFAULT_WORKSTATION_ID ownership in one DO call (never double-consumes
  // single-use Ed25519 challenges).
  const ownerIdentity = await authenticateOwnerDeviceIdentity(request, env, {
    allowNonOwnerFleetResult: true,
  });
  if (!ownerIdentity) {
    return { ok: false, code: "connector_owner_device_required", status: 401 };
  }
  if (ownerIdentity.isOwner && ownerIdentity.authSource === "device_credential" && ownerIdentity.deviceId) {
    return { ok: true, principal: `device:${ownerIdentity.deviceId}` };
  }
  return { ok: false, code: "connector_owner_device_mismatch", status: 403 };
}

async function authenticateFleetDeviceIdentity(
  request: Request,
  env: Env,
): Promise<{ principal: string; deviceId: string; authSource: "device_credential" | "legacy_secret" } | null> {
  const workstationId = request.headers.get("x-herdr-workstation")?.trim() ?? "";
  if (!workstationId || !/^[A-Za-z0-9_.-]{1,64}$/.test(workstationId)) return null;

  const deviceAuth = await authenticateModeAwareDevice(request, env, { workstationId });
  if (deviceAuth.ok) {
    return {
      principal: `device:${deviceAuth.device_id}`,
      deviceId: deviceAuth.device_id,
      authSource: "device_credential",
    };
  }
  if (
    !deviceAuth.presentation?.ok ||
    deviceAuth.presentation.kind !== "bearer" ||
    deviceAuth.mode === "enforce" ||
    deviceAuth.mode === "invalid"
  ) {
    return null;
  }
  if (deviceAuth.code !== "device_not_found" && deviceAuth.code !== "device_credential_missing") {
    return null;
  }
  if (!env.DEFAULT_WORKSTATION_ID || workstationId !== env.DEFAULT_WORKSTATION_ID) return null;
  // Pre-device-registry single-workstation installs keep the legacy shared
  // secret fallback only for the configured default workstation. Once a
  // device record exists, the per-device credential is authoritative.
  const legacy = new SharedSecretLinkAuthenticator({ secret: env.LINK_SHARED_SECRET });
  if (!legacy.authenticate(request, workstationId, Date.now()).ok) return null;
  try {
    const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
    const registered = await ensureLegacyDeviceRegistration(registry, workstationId);
    return {
      principal: `device:${registered.device_id}`,
      deviceId: registered.device_id,
      authSource: "legacy_secret",
    };
  } catch {
    return null;
  }
}

async function authenticateFleetDevice(request: Request, env: Env): Promise<string | null> {
  return (await authenticateFleetDeviceIdentity(request, env))?.principal ?? null;
}

/**
 * Same-fleet membership for a grant target. One Worker registry is one owner
 * account. A missing or unrecognized device is not that owner's device.
 * Suspended and revoked records stay distinguishable so a credential-verified
 * owner may still revoke a stale grant (deny-only, no new grants).
 */
async function fleetDeviceMembership(
  env: Env,
  deviceId: string,
): Promise<"member" | "suspended" | "revoked" | "mismatch" | "unavailable"> {
  try {
    const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
    const resp = await registry.fetch(new Request("https://registry.internal/internal/devices"));
    if (!resp.ok) return "unavailable";
    const body = await resp.json() as { devices?: Array<{ device_id?: unknown; authorization?: unknown }> };
    const hit = (body.devices ?? []).find((device) => device.device_id === deviceId);
    // Grant targets must be ACTIVE. Revoked, suspended, or any unrecognized
    // authorization state is rejected; only an explicit "active" device may
    // receive a same-fleet grant.
    if (!hit) return "mismatch";
    if (hit.authorization === "suspended") return "suspended";
    if (hit.authorization === "revoked") return "revoked";
    if (hit.authorization !== "active") return "mismatch";
    return "member";
  } catch {
    return "unavailable";
  }
}

// WebChat Control is a separate 1.0 security boundary: unlike ordinary
// v0.4.6 fleet administration, widening a WebChat grant remains restricted to
// an authenticated owner device. That owner may target any non-revoked device
// in the same fleet. Keep this check distinct from authenticateFleetAdmin.
async function authenticateOwnerDevice(request: Request, env: Env): Promise<string | null> {
  const identity = await authenticateOwnerDeviceIdentity(request, env);
  return identity?.isOwner ? identity.workstationId : null;
}

/**
 * Same checks as authenticateOwnerDevice (it delegates here), but also returns the registry
 * device_id when the owner authenticated with a device credential. Legacy shared-secret owner
 * auth has no device identity: device_id is null.
 * Single-call `ownerWorkstationId` ensures Ed25519 challenges are never double-consumed.
 */
async function authenticateOwnerDeviceIdentity(
  request: Request,
  env: Env,
  options?: { allowNonOwnerFleetResult?: boolean },
): Promise<{ workstationId: string; deviceId: string | null; authSource: "device_credential" | "legacy_secret"; isOwner: boolean } | null> {
  const workstationId = request.headers.get("x-herdr-workstation")?.trim() ?? "";
  const ownerWorkstationId = env.DEFAULT_WORKSTATION_ID?.trim() ?? "";
  if (!workstationId) return null;
  if (!ownerWorkstationId && !options?.allowNonOwnerFleetResult) return null;

  const deviceAuth = await authenticateModeAwareDevice(request, env, {
    workstationId,
    ...(ownerWorkstationId ? { ownerWorkstationId } : {}),
  });
  if (deviceAuth.ok) {
    const isOwner = Boolean(
      ownerWorkstationId &&
      (workstationId === ownerWorkstationId || deviceAuth.matches_owner_workstation === true),
    );
    if (!isOwner && !options?.allowNonOwnerFleetResult) return null;
    return {
      workstationId,
      deviceId: deviceAuth.device_id,
      authSource: "device_credential",
      isOwner,
    };
  }
  if (
    !ownerWorkstationId ||
    workstationId !== ownerWorkstationId ||
    !deviceAuth.presentation?.ok ||
    deviceAuth.presentation.kind !== "bearer" ||
    deviceAuth.mode === "enforce" ||
    deviceAuth.mode === "invalid"
  ) {
    return null;
  }
  if (deviceAuth.code !== "device_not_found" && deviceAuth.code !== "device_credential_missing") {
    return null;
  }
  // Legacy shared-secret fallback. The looked-up device_id is a registry
  // correlation, NOT proof of possessing an enrolled device credential:
  // authSource stays "legacy_secret" so device-wide grant issuance can
  // require a true credential-authenticated owner.
  const legacy = new SharedSecretLinkAuthenticator({ secret: env.LINK_SHARED_SECRET });
  if (!legacy.authenticate(request, workstationId, Date.now()).ok) return null;
  const registry = env.DEVICE_REGISTRY_DO.get(env.DEVICE_REGISTRY_DO.idFromName("devices-v1"));
  return {
    workstationId,
    deviceId: await lookupLegacyDeviceId(registry, workstationId),
    authSource: "legacy_secret",
    isOwner: true,
  };
}

/** Read-only: the registry device_id already recorded for a legacy workstation, else null. */
async function lookupLegacyDeviceId(registry: { fetch(request: Request): Promise<Response> }, workstationId: string): Promise<string | null> {
  try {
    const resp = await registry.fetch(new Request("https://registry.internal/internal/devices"));
    if (!resp.ok) return null;
    const body = await resp.json() as { devices?: Array<{ workstation_id?: unknown; device_id?: unknown }> };
    const hits = (body.devices ?? []).filter((d) => d.workstation_id === workstationId && typeof d.device_id === "string");
    return hits.length === 1 ? hits[0].device_id as string : null;
  } catch {
    return null;
  }
}

async function oauthInternal(env: Env, path: string, body: Record<string, unknown>): Promise<Response> {
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  return stub.fetch(new Request(`https://oauth.internal${path}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  }));
}

async function createAutomationClient(
  env: Env,
  name: string,
  createdBy: string,
  deviceId: string,
  deviceName: string | null,
): Promise<
  | { ok: true; action: "automation_create"; client_id: string; client_secret: string; name: string; device_id: string; device_name: string | null; token_endpoint: string; scope: "mcp" }
  | { ok: false; code: string }
> {
  if (!env.OAUTH_ISSUER) return { ok: false, code: "oauth_not_configured" };
  const identity = createOAuthIdentity(env.OAUTH_ISSUER);
  const clientId = `svc_${randomBase64UrlToken().slice(0, 22)}`;
  const clientSecret = `herdr_svc_${randomBase64UrlToken()}`;
  const response = await oauthInternal(env, "/internal/oauth/automation/create", {
    client_id: clientId,
    client_secret_hash: await sha256Hex(clientSecret),
    client_name: name,
    resource: identity.resource,
    scope: "mcp",
    created_by: createdBy,
    device_id: deviceId,
    device_name: deviceName,
    now_ms: Date.now(),
  });
  if (!response.ok) {
    const payload = await response.json().catch(() => null) as { code?: string } | null;
    return { ok: false, code: payload?.code ?? "automation_create_failed" };
  }
  return {
    ok: true,
    action: "automation_create",
    client_id: clientId,
    client_secret: clientSecret,
    name,
    device_id: deviceId,
    device_name: deviceName,
    token_endpoint: `${identity.issuer}/oauth/token`,
    scope: "mcp",
  };
}

async function listAutomationClients(
  env: Env,
): Promise<{ ok: true; automations: unknown[] } | { ok: false; code: string }> {
  const response = await oauthInternal(env, "/internal/oauth/automation/list", {});
  if (!response.ok) return { ok: false, code: "automation_list_failed" };
  const payload = await response.json().catch(() => null) as { automations?: unknown[] } | null;
  return { ok: true, automations: Array.isArray(payload?.automations) ? payload.automations : [] };
}

async function rotateAutomationClient(
  env: Env,
  clientId: string,
  rotatedBy: string,
): Promise<
  | { ok: true; action: "automation_rotate"; client_id: string; client_secret: string }
  | { ok: false; code: string }
> {
  const clientSecret = `herdr_svc_${randomBase64UrlToken()}`;
  const response = await oauthInternal(env, "/internal/oauth/automation/rotate", {
    client_id: clientId,
    client_secret_hash: await sha256Hex(clientSecret),
    rotated_by: rotatedBy,
    now_ms: Date.now(),
  });
  if (!response.ok) {
    const payload = await response.json().catch(() => null) as { code?: string } | null;
    return { ok: false, code: payload?.code ?? "automation_rotate_failed" };
  }
  return { ok: true, action: "automation_rotate", client_id: clientId, client_secret: clientSecret };
}

async function revokeAutomationClient(
  env: Env,
  clientId: string,
  revokedBy: string,
): Promise<{ ok: true } | { ok: false; code: string }> {
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const store = createOAuthPublicStore(stub);
  const grant = await store.getGrant(clientId);
  if (!grant) return { ok: false, code: "automation_client_not_found" };
  if (grant.principal_type !== "automation") return { ok: false, code: "not_automation_client" };
  if (!(await store.revokeGrant(clientId, revokedBy, Date.now()))) {
    return { ok: false, code: "automation_revoke_failed" };
  }
  return { ok: true };
}

async function plannerControlStore(env: Env, input: Record<string, unknown>): Promise<Record<string, unknown>> {
  const response = await oauthInternal(env, "/internal/oauth/planner-control", input);
  return await response.json() as Record<string, unknown>;
}

function fleetControllerAuthority(auth: { source: string; clientId?: string }): { principal: string; can_force_takeover: boolean } | null {
  if (auth.source === "dev_bearer" || auth.source === "static_bearer") {
    return { principal: `operator:${auth.source}`, can_force_takeover: true };
  }
  return null;
}

async function approveConnectorRequest(
  env: Env,
  requestId: string,
  code: string,
  approver: string,
): Promise<{ ok: true; client_id: string; approved_at_ms: number | null } | { ok: false; code: string }> {
  if (!env.LINK_SHARED_SECRET) return { ok: false, code: "connector_approval_not_configured" };
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const store = createOAuthPublicStore(stub);
  const result = await store.approveApproval(
    requestId,
    await hashOAuthApprovalCode(env.LINK_SHARED_SECRET, requestId, code),
    approver,
    Date.now(),
  );
  if (!result.ok) return { ok: false, code: result.code };
  return {
    ok: true,
    client_id: result.record.client_id,
    approved_at_ms: result.record.approved_at_ms ?? null,
  };
}

async function cancelConnectorRequest(
  env: Env,
  requestId: string,
): Promise<{ ok: true; connector_deleted: boolean } | { ok: false; code: string }> {
  const response = await oauthInternal(env, "/internal/oauth/approval/cancel", {
    request_id: requestId,
  });
  const payload = await response.json().catch(() => null) as {
    code?: string;
    connector_deleted?: boolean;
  } | null;
  if (!response.ok) return { ok: false, code: payload?.code ?? "connector_cancel_failed" };
  return { ok: true, connector_deleted: payload?.connector_deleted === true };
}

function isValidManagedHttpsRedirectUri(rawUri: string): boolean {
  if (!rawUri || rawUri.length > 2048 || rawUri.includes("*") || /\s/.test(rawUri)) return false;
  for (let i = 0; i < rawUri.length; i += 1) {
    const code = rawUri.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f) return false;
  }
  let parsed: URL;
  try {
    parsed = new URL(rawUri);
  } catch {
    return false;
  }
  return parsed.protocol === "https:" && Boolean(parsed.hostname) && !parsed.username && !parsed.password && !parsed.hash;
}

async function sha256HexString(input: string): Promise<string> {
  const bytes = new TextEncoder().encode(input);
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest))
    .map((byte) => byte.toString(16).padStart(2, "0"))
    .join("");
}

async function createManagedOAuthClient(
  env: Env,
  input: {
    name: string;
    redirectUris: string[];
    tokenEndpointAuthMethod: "client_secret_post" | "client_secret_basic";
    createdBy: string;
  },
): Promise<
  | {
      ok: true;
      action: "oauth_client_create";
      client_id: string;
      client_secret: string;
      name: string;
      redirect_uris: string[];
      token_endpoint_auth_method: "client_secret_post" | "client_secret_basic";
      grant_types: ["authorization_code", "refresh_token"];
      scope: "mcp";
      pkce_required: "S256";
      authorization_endpoint: string;
      token_endpoint: string;
      mcp_url: string;
      secret_display: "one_time";
    }
  | { ok: false; code: string }
> {
  if (!env.OAUTH_ISSUER) return { ok: false, code: "oauth_not_configured" };
  const identity = createOAuthIdentity(env.OAUTH_ISSUER);
  const clientId = `ocl_${randomBase64UrlToken().slice(0, 22)}`;
  const clientSecret = `herdr_ocl_${randomBase64UrlToken()}`;
  const response = await oauthInternal(env, "/internal/oauth/managed-client/create", {
    client_id: clientId,
    client_secret_hash: await sha256HexString(clientSecret),
    client_name: input.name,
    redirect_uris: input.redirectUris,
    token_endpoint_auth_method: input.tokenEndpointAuthMethod,
    created_by: input.createdBy,
    now_ms: Date.now(),
  });
  if (!response.ok) {
    const payload = (await response.json().catch(() => null)) as { code?: string } | null;
    return { ok: false, code: payload?.code ?? "oauth_client_create_failed" };
  }
  return {
    ok: true,
    action: "oauth_client_create",
    client_id: clientId,
    client_secret: clientSecret,
    name: input.name,
    redirect_uris: input.redirectUris,
    token_endpoint_auth_method: input.tokenEndpointAuthMethod,
    grant_types: ["authorization_code", "refresh_token"],
    scope: "mcp",
    pkce_required: "S256",
    authorization_endpoint: `${identity.issuer}/oauth/authorize`,
    token_endpoint: `${identity.issuer}/oauth/token`,
    mcp_url: identity.resource,
    secret_display: "one_time",
  };
}

async function rotateManagedOAuthClient(
  env: Env,
  clientId: string,
  rotatedBy: string,
): Promise<
  | {
      ok: true;
      action: "oauth_client_rotate";
      client_id: string;
      client_secret: string;
      name: string | null;
      token_endpoint_auth_method: string | null;
      rotated_at_ms: number;
      secret_display: "one_time";
    }
  | { ok: false; code: string }
> {
  const clientSecret = `herdr_ocl_${randomBase64UrlToken()}`;
  const nowMs = Date.now();
  const response = await oauthInternal(env, "/internal/oauth/managed-client/rotate", {
    client_id: clientId,
    client_secret_hash: await sha256HexString(clientSecret),
    rotated_by: rotatedBy,
    now_ms: nowMs,
  });
  const payload = (await response.json().catch(() => null)) as Record<string, unknown> | null;
  if (!response.ok || !payload || payload.ok !== true) {
    return { ok: false, code: typeof payload?.code === "string" ? payload.code : "oauth_client_rotate_failed" };
  }
  return {
    ok: true,
    action: "oauth_client_rotate",
    client_id: clientId,
    client_secret: clientSecret,
    name: typeof payload.name === "string" ? payload.name : null,
    token_endpoint_auth_method:
      typeof payload.token_endpoint_auth_method === "string" ? payload.token_endpoint_auth_method : null,
    rotated_at_ms: typeof payload.rotated_at_ms === "number" ? payload.rotated_at_ms : nowMs,
    secret_display: "one_time",
  };
}

async function inspectConnectorRequest(
  env: Env,
  requestId: string,
): Promise<
  | {
      ok: true;
      request_id: string;
      client_id: string;
      client_name: string | null;
      redirect_uri: string;
      resource: string;
      scope: string;
      status: string;
      expires_at_ms: number;
    }
  | { ok: false; code: string }
> {
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const store = createOAuthPublicStore(stub);
  const approval = await store.getApproval(requestId, Date.now());
  if (!approval) return { ok: false, code: "connector_approval_not_found" };
  const client = await store.getClient(approval.client_id);
  return {
    ok: true,
    request_id: requestId,
    client_id: approval.client_id,
    client_name: client?.client_name ?? null,
    redirect_uri: approval.redirect_uri,
    resource: approval.resource,
    scope: approval.scope,
    status: approval.status,
    expires_at_ms: approval.expires_at_ms,
  };
}

async function revokeConnectorInstance(
  env: Env,
  connectorId: string,
  revokedBy: string,
): Promise<{ ok: true } | { ok: false; code: string }> {
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const store = createOAuthPublicStore(stub);
  if (!(await store.getConnector(connectorId))) return { ok: false, code: "connector_not_found" };
  if (!(await store.revokeConnector(connectorId, revokedBy, Date.now()))) return { ok: false, code: "connector_revoke_failed" };
  return { ok: true };
}

async function revokeConnectorClient(
  env: Env,
  clientId: string,
  revokedBy: string,
): Promise<{ ok: true } | { ok: false; code: string }> {
  const stub = env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"));
  const store = createOAuthPublicStore(stub);
  if (!(await store.revokeClientConnectors(clientId, revokedBy, Date.now()))) {
    return { ok: false, code: "connector_client_revoke_failed" };
  }
  return { ok: true };
}
