import type { Env } from "./env.js";
import type { MigrationPlan, MigrateRejectStage } from "./grant-migration.js";
import {
  appendMigrateAudit,
  appendMigrateRejectAudit,
  applyPlanIfFresh,
  isMigrateRejectStage,
  listActiveSiblingRows,
  listAllOrphans,
  listOrphans,
  migratePostconditionSatisfied,
  migrateRejectAuditEntry,
  migrateRejectAuditKey,
  migrationPlanDigest,
  planMigration,
} from "./grant-migration.js";
import { createLogger } from "./logger.js";
import { createOAuthIdentity, createRs256AccessTokenVerifier, hashOpaqueToken } from "./oauth-edge.js";
import { issueRs256AccessJwt, randomBase64UrlToken } from "./oauth-token-crypto.js";
import {
  boundedString,
  finiteEpoch,
  normalizeConnector,
  normalizeConnectorGrant,
  OAUTH_FAILURE_REASONS,
  normalizeOAuthApproval,
  normalizeOAuthClient,
  normalizeOAuthCode,
  normalizeOAuthCodeDiagnostic,
  normalizeOAuthToken,
  normalizePlatformAccount,
  normalizePageAssistGrants,
  normalizeWebChatControlGrants,
  record,
} from "./oauth-records.js";
import type {
  OAuthApprovalRecord,
  OAuthClientRecord,
  OAuthCodeDiagnosticRecord,
  OAuthCodeRecord,
  OAuthConnectorGrantRecord,
  OAuthConnectorRecord,
  OAuthFailureReason,
  OAuthLastFailureRecord,
  OAuthPageAssistGrant,
  OAuthTokenRecord,
  OAuthWebChatControlGrant,
} from "./oauth-records.js";

/** Provider-scoped WebChat control grant marker: every account of the provider on the endpoint. */
const WEBCHAT_CONTROL_PROVIDER_SCOPE_ACCOUNT = "*";

// Preserve the historical `./oauth-store-do.js` surface: the Durable Object
// module stays the import path for record types and for the exported
// normalizers that callers and tests already rely on. The record shapes and
// their normalization rules live in ./oauth-records.js.
export type {
  OAuthApprovalRecord,
  OAuthClientRecord,
  OAuthCodeDiagnosticRecord,
  OAuthCodeRecord,
  OAuthConnectorGrantRecord,
  OAuthConnectorRecord,
  OAuthFailureReason,
  OAuthLastFailureRecord,
  OAuthPageAssistGrant,
  OAuthTokenRecord,
  OAuthWebChatControlGrant,
} from "./oauth-records.js";
export { normalizeOAuthClient, normalizeOAuthToken, normalizeOAuthCode };

const CLIENT_PREFIX = "client:";
const ACCESS_PREFIX = "access:";
const REFRESH_PREFIX = "refresh:";
const CODE_PREFIX = "code:";
const CODE_DIAG_PREFIX = "code-diag:";
const APPROVAL_PREFIX = "approval:";
const GRANT_PREFIX = "grant:";
const CONNECTOR_PREFIX = "connector:";
const CODE_DIAG_TTL_MS = 15 * 60_000;
const MAX_CODE_DIAG_ENTRIES = 256;
const CONNECTOR_DIAGNOSTIC_RETENTION_MS = 24 * 60 * 60_000;

function shouldDeleteExpiredUnusedConnector(
  connector: OAuthConnectorRecord | null,
  nowMs: number,
): boolean {
  if (!connector || (connector.token_issue_count ?? 0) !== 0) return false;
  const hasStageEvidence =
    connector.authorization_code_issued_at_ms !== undefined ||
    connector.last_oauth_failure !== undefined;
  if (!hasStageEvidence) return true;
  return nowMs - connector.approved_at_ms >= CONNECTOR_DIAGNOSTIC_RETENTION_MS;
}

function nextActionForFailure(reason: OAuthFailureReason | null | undefined): string | null {
  switch (reason) {
    case "pkce_verifier_missing":
      return "Enable PKCE (S256) in your MCP client so token exchange sends code_verifier.";
    case "pkce_verification_failed":
      return "Check PKCE S256 settings in your MCP client; code_verifier did not match the authorize challenge.";
    case "client_auth_method_mismatch":
      return "Match the client's HTTP Basic vs POST-body authentication toggle to its registered token_endpoint_auth_method.";
    case "invalid_client_secret":
      return "Verify the Client Secret in your MCP client or rotate it via 'herdr-mcp connector client rotate <client-id> --confirm'.";
    case "invalid_client":
      return "Verify the Client ID and ensure the OAuth client has not been revoked.";
    case "redirect_uri_mismatch":
      return "Ensure the MCP client sends the exact registered Redirect URI during token exchange.";
    case "authorization_code_expired":
      return "Authorization code expired before token exchange; start a fresh Verify attempt and approve promptly.";
    case "authorization_code_consumed":
      return "Authorization code was already used once; start a fresh Verify attempt instead of replaying the callback.";
    case "resource_mismatch":
      return "Leave resource empty or set it to the canonical MCP Server URL.";
    case "scope_not_supported":
      return "Configure OAuth Scopes to 'mcp'.";
    case "grant_revoked":
      return "This Connector or OAuth client was revoked; re-authorize with an active client.";
    case "token_issue_failed":
      return "Edge failed to mint tokens; check Edge OAuth signing configuration and retry.";
    default:
      return null;
  }
}

function buildConnectorStageReport(
  connector: OAuthConnectorRecord,
  clientExists: boolean,
): {
  stages: Record<string, "observed" | "failed" | "not_observed">;
  stage_timestamps: Record<string, number | null>;
  recommended_next_action: string | null;
} {
  const tokenIssued = (connector.token_issue_count ?? 0) > 0;
  const codeIssued = tokenIssued || connector.authorization_code_issued_at_ms !== undefined;
  const exchangeReceived =
    tokenIssued ||
    connector.token_exchange_received_at_ms !== undefined ||
    connector.last_oauth_failure !== undefined;
  const tokenStage: "observed" | "failed" | "not_observed" = tokenIssued
    ? "observed"
    : connector.last_oauth_failure
      ? "failed"
      : "not_observed";
  const mcpInitialized = connector.mcp_initialized_at_ms !== undefined;
  const firstToolCall = connector.first_tool_call_at_ms !== undefined;

  let nextAction: string | null = null;
  if (connector.status === "revoked") {
    nextAction = "Connector is revoked; initiate a new OAuth authorization if access is still needed.";
  } else if (!codeIssued) {
    nextAction = "Owner approved, but authorization code redirect was not observed; keep the browser approval tab open until it redirects.";
  } else if (!exchangeReceived) {
    nextAction = "Authorization code was issued, but no /oauth/token exchange was observed at Edge; check client callback handling or Cloudflare/network reachability.";
  } else if (!tokenIssued) {
    nextAction = nextActionForFailure(connector.last_oauth_failure?.reason) ?? "Token exchange failed; start a fresh Verify attempt.";
  } else if (!mcpInitialized) {
    nextAction = "OAuth token was issued, but no MCP 'initialize' call has been observed on POST /mcp yet.";
  }

  return {
    stages: {
      client_registered: clientExists ? "observed" : "not_observed",
      approval_pending: "observed",
      approved: "observed",
      authorization_code_issued: codeIssued ? "observed" : "not_observed",
      token_exchange_received: exchangeReceived ? "observed" : "not_observed",
      token_issued: tokenStage,
      mcp_initialized: mcpInitialized ? "observed" : "not_observed",
      first_tool_call: firstToolCall ? "observed" : "not_observed",
    },
    stage_timestamps: {
      approved_at_ms: connector.approved_at_ms,
      authorization_code_issued_at_ms: connector.authorization_code_issued_at_ms ?? null,
      token_exchange_received_at_ms: connector.token_exchange_received_at_ms ?? null,
      last_token_issued_at_ms: connector.last_token_issued_at_ms ?? null,
      mcp_initialized_at_ms: connector.mcp_initialized_at_ms ?? null,
      first_tool_call_at_ms: connector.first_tool_call_at_ms ?? null,
    },
    recommended_next_action: nextAction,
  };
}
const PLANNER_PREFIX = "planner-control:";
interface PlannerControlRecord extends OAuthWebChatControlGrant {
  request_id: string;
  client_id: string;
  session_ref: string;
  space_ref: string | null;
  observation_generation: number;
  status: "pending" | "approved" | "claimed";
  expires_at_ms: number;
  claim_digest?: string;
  capability_digest?: string;
  principal: string;
  approved_by?: string;
}
const SIGNING_KEY = "signing:key:v1";
const MAX_IMPORT_BYTES = 256 * 1024;
const MAX_IMPORT_RECORDS = 512;
const MAX_ACTIVE_PENDING_TOTAL = 128;
const MAX_ACTIVE_PENDING_PER_CLIENT = 4;
const MAX_UNAPPROVED_DCR_CLIENTS = 256;
const UNAPPROVED_DCR_TTL_MS = 60 * 60_000;
const MIGRATE_IDEM_PREFIX = "migrate-idem:v1:";
const MIGRATE_IDEM_TTL_MS = 24 * 60 * 60_000;
const MIGRATE_IDEM_SWEEP_INTERVAL_MS = 60 * 60_000;
const MIGRATE_IDEM_CAP = 256;
const MIGRATE_IDEM_SWEEP_BATCH = 128;
const CONNECTOR_USAGE_TOUCH_MS = 24 * 60 * 60_000;

type StoredJwk = JsonWebKey & { kid?: string; alg?: string; use?: string };

interface SigningKeyRecord {
  kid: string;
  private_jwk: StoredJwk;
  public_jwk: StoredJwk;
  created_at: number;
}

interface IssuePairInput {
  client_id: string;
  connector_id?: string;
  grant_generation?: number;
  resource: string;
  now_sec?: number;
  access_ttl_sec?: number;
  refresh_ttl_sec?: number;
}

type ParsedIssuePairInput = Required<Omit<IssuePairInput, "connector_id" | "grant_generation">>
  & Pick<IssuePairInput, "connector_id" | "grant_generation">;

interface ImportBody {
  clients?: Record<string, unknown>;
  tokens?: Record<string, unknown>;
  refresh?: Record<string, unknown>;
  /** Optional production RS256 key pair to adopt as the signing key (continuity). */
  signing_key?: unknown;
  overwrite?: boolean;
  now_sec?: number;
}

const SIGNING_PROBE = new TextEncoder().encode("herdr-mcp-signing-key-probe");

function json(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

function validMapKey(key: string): boolean {
  return key.length > 0 && key.length <= 4096 && !key.includes("\u0000");
}

function connectorDisplayName(
  connector: OAuthConnectorRecord,
  client: OAuthClientRecord | null,
): string {
  if (connector.platform_account) return connector.platform_account;
  if (connector.alias) return connector.alias;
  if (client?.client_name) return client.client_name;
  if (connector.auth_source === "chatgpt_cimd" || connector.client_id.includes("chatgpt.com")) {
    return "ChatGPT";
  }
  try {
    const host = new URL(connector.client_id).hostname;
    if (host) return host;
  } catch {
    // Non-URL DCR client ids remain identifiable by their bounded client id.
  }
  return connector.client_id;
}

async function boundedJson(request: Request): Promise<{ ok: true; value: unknown } | { ok: false; status: number }> {
  const declared = Number(request.headers.get("content-length") ?? "0");
  if (Number.isFinite(declared) && declared > MAX_IMPORT_BYTES) return { ok: false, status: 413 };
  const text = await request.text();
  if (new TextEncoder().encode(text).byteLength > MAX_IMPORT_BYTES) return { ok: false, status: 413 };
  try {
    return { ok: true, value: JSON.parse(text) };
  } catch {
    return { ok: false, status: 400 };
  }
}

export class OAuthStoreDO {
  private signingKeyPromise: Promise<SigningKeyRecord> | undefined;
  private readonly logger = createLogger("oauth-store-do");

  constructor(private readonly state: DurableObjectState, private readonly env: Env) {
    void this.env;
  }

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    if (!url.pathname.startsWith("/internal/oauth/")) return json({ ok: false, code: "not_found" }, 404);
    if (request.method === "POST" && url.pathname === "/internal/oauth/planner-control") return this.plannerControl(request);

    if (request.method === "GET" && url.pathname === "/internal/oauth/stats") return this.stats();
    if (request.method === "POST" && url.pathname === "/internal/oauth/import") return this.importState(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/client/get") return this.getClient(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/client/put") return this.putClient(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/access/get") return this.getToken(request, ACCESS_PREFIX);
    if (request.method === "POST" && url.pathname === "/internal/oauth/access/put") return this.putToken(request, ACCESS_PREFIX);
    if (request.method === "POST" && url.pathname === "/internal/oauth/refresh/get") return this.getToken(request, REFRESH_PREFIX);
    if (request.method === "POST" && url.pathname === "/internal/oauth/refresh/put") return this.putToken(request, REFRESH_PREFIX);
    if (request.method === "POST" && url.pathname === "/internal/oauth/refresh/consume") return this.consumeRefresh(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/code/put") return this.putCode(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/code/consume") return this.consumeCode(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/approval/put") return this.putApproval(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/approval/get") return this.getApproval(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/approval/approve") return this.approveApproval(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/approval/cancel") return this.cancelApproval(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/approval/consume") return this.consumeApproval(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/get") return this.getGrant(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/webchat-control") return this.setWebChatControlGrant(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/page-assist") return this.setPageAssistGrant(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/page-assist-orphans") return this.pageAssistOrphans(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/page-assist-migrate") return this.pageAssistMigrate(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/page-assist-migrate-reject") return this.pageAssistMigrateReject(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/page-assist-migrate-alarm") return this.pageAssistMigrateAlarm();
    if (request.method === "POST" && url.pathname === "/internal/oauth/grant/revoke") return this.revokeGrant(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/get") return this.getConnector(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/label") return this.labelConnector(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/find-active") return this.findActiveConnectorByClient(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/list") return this.listConnectors();
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/inventory") return this.connectorInventory();
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/revoke") return this.revokeConnector(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/sweep-inactive") return this.sweepInactiveConnectors(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/revoke-client") return this.revokeClientConnectors(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/inspect") return this.inspectConnectorOrApproval(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/connector/observe-mcp") return this.observeConnectorMcpStage(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/token/observe-failure") return this.observeTokenFailure(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/managed-client/create") return this.createManagedClient(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/managed-client/list") return this.listManagedClients(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/managed-client/inspect") return this.inspectManagedClient(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/managed-client/rotate") return this.rotateManagedClient(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/managed-client/revoke") return this.revokeManagedClient(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/automation/create") return this.createAutomation(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/automation/list") return this.listAutomations();
    if (request.method === "POST" && url.pathname === "/internal/oauth/automation/rotate") return this.rotateAutomation(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/automation/token/issue") return this.issueAutomationAccess(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/signing/ensure") return this.signingPublicKey();
    if (request.method === "POST" && url.pathname === "/internal/oauth/access/verify") return this.verifyAccess(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/token/issue") return this.issuePair(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/token/revoke") return this.revokePresentedToken(request);
    if (request.method === "POST" && url.pathname === "/internal/oauth/refresh/exchange") return this.exchangeRefresh(request);
    return json({ ok: false, code: "not_found" }, 404);
  }

  private async body(request: Request): Promise<Record<string, unknown> | null> {
    const parsed = await boundedJson(request);
    return parsed.ok && record(parsed.value) ? parsed.value : null;
  }

  private async getClient(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    if (!boundedString(clientId, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    const value = await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + clientId);
    return value ? json({ ok: true, record: value }) : json({ ok: false, code: "not_found" }, 404);
  }

  private async putClient(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const normalized = normalizeOAuthClient(body?.record);
    if (!boundedString(clientId, 4096) || !normalized) return json({ ok: false, code: "bad_request" }, 400);
    // Use the authoritative request/handler clock so DCR cleanup and the
    // persisted issued_at share one time source (no dual-clock drift).
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();

    if (clientId.startsWith("dcr-") && !(await this.state.storage.get(CLIENT_PREFIX + clientId))) {
      const [clients, approvals, connectors, grants] = await Promise.all([
        this.state.storage.list<OAuthClientRecord>({ prefix: CLIENT_PREFIX }),
        this.state.storage.list<OAuthApprovalRecord>({ prefix: APPROVAL_PREFIX }),
        this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX }),
        this.state.storage.list<OAuthConnectorGrantRecord>({ prefix: GRANT_PREFIX }),
      ]);
      const protectedClientIds = new Set<string>();
      for (const raw of approvals.values()) {
        if (record(raw) && boundedString(raw.client_id, 4096) && finiteEpoch(raw.expires_at_ms) && raw.expires_at_ms > nowMs) {
          protectedClientIds.add(raw.client_id);
        }
      }
      for (const raw of connectors.values()) {
        const connector = normalizeConnector(raw);
        if (connector) protectedClientIds.add(connector.client_id);
      }
      for (const raw of grants.values()) {
        const grant = normalizeConnectorGrant(raw);
        if (grant) protectedClientIds.add(grant.client_id);
      }

      let retained = 0;
      for (const [key, raw] of clients) {
        const existingId = key.slice(CLIENT_PREFIX.length);
        if (!existingId.startsWith("dcr-")) continue;
        const existing = normalizeOAuthClient(raw);
        if (!existing) continue;
        const expiredUnapproved = existing.issued_at * 1000 + UNAPPROVED_DCR_TTL_MS <= nowMs
          && !protectedClientIds.has(existingId);
        if (expiredUnapproved) {
          await this.state.storage.delete(key);
          continue;
        }
        retained += 1;
      }
      if (retained >= MAX_UNAPPROVED_DCR_CLIENTS) {
        return json({ ok: false, code: "dcr_capacity_reached", retryable: true }, 429);
      }
    }

    await this.state.storage.put(CLIENT_PREFIX + clientId, normalized);
    return json({ ok: true });
  }

  private async getToken(request: Request, prefix: string): Promise<Response> {
    const body = await this.body(request);
    const hash = body?.hash;
    const nowSec = finiteEpoch(body?.now_sec) ? body!.now_sec as number : Math.floor(Date.now() / 1000);
    if (!boundedString(hash, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    const key = prefix + hash;
    const value = await this.state.storage.get<OAuthTokenRecord>(key);
    if (!value) return json({ ok: false, code: "not_found" }, 404);
    if (value.expires_at <= nowSec) {
      await this.state.storage.delete(key);
      return json({ ok: false, code: "expired" }, 404);
    }
    return json({ ok: true, record: value });
  }

  private async putToken(request: Request, prefix: string): Promise<Response> {
    const body = await this.body(request);
    const hash = body?.hash;
    const nowSec = finiteEpoch(body?.now_sec) ? body!.now_sec as number : Math.floor(Date.now() / 1000);
    const normalized = normalizeOAuthToken(body?.record, nowSec);
    if (!boundedString(hash, 4096) || !normalized) return json({ ok: false, code: "bad_request" }, 400);
    await this.state.storage.put(prefix + hash, normalized);
    return json({ ok: true });
  }

  private async consumeRefresh(request: Request): Promise<Response> {
    const body = await this.body(request);
    const hash = body?.hash;
    const nowSec = finiteEpoch(body?.now_sec) ? body!.now_sec as number : Math.floor(Date.now() / 1000);
    if (!boundedString(hash, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    const key = REFRESH_PREFIX + hash;
    let value: OAuthTokenRecord | undefined;
    await this.state.storage.transaction(async (txn) => {
      value = await txn.get<OAuthTokenRecord>(key);
      if (value !== undefined) await txn.delete(key);
    });
    if (!value) return json({ ok: false, code: "not_found" }, 404);
    if (value.expires_at <= nowSec) return json({ ok: false, code: "expired" }, 404);
    return json({ ok: true, record: value });
  }

  private async putCode(request: Request): Promise<Response> {
    const body = await this.body(request);
    const hash = body?.hash;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    const normalized = normalizeOAuthCode(body?.record, nowMs);
    if (!boundedString(hash, 4096) || !normalized) return json({ ok: false, code: "bad_request" }, 400);
    await this.state.storage.put(CODE_PREFIX + hash, normalized);
    if (normalized.connector_id && normalized.grant_generation) {
      const existingDiag = await this.state.storage.list<OAuthCodeDiagnosticRecord>({ prefix: CODE_DIAG_PREFIX });
      const activeDiag: Array<[string, OAuthCodeDiagnosticRecord]> = [];
      const expiredKeys: string[] = [];
      for (const [diagKey, rawDiag] of existingDiag) {
        const parsedDiag = normalizeOAuthCodeDiagnostic(rawDiag, nowMs);
        if (!parsedDiag) expiredKeys.push(diagKey);
        else activeDiag.push([diagKey, parsedDiag]);
      }
      if (activeDiag.length >= MAX_CODE_DIAG_ENTRIES) {
        activeDiag.sort((a, b) => a[1].issued_at_ms - b[1].issued_at_ms);
        for (const [evictKey] of activeDiag.slice(0, activeDiag.length - MAX_CODE_DIAG_ENTRIES + 1)) {
          expiredKeys.push(evictKey);
        }
      }
      if (expiredKeys.length > 0) await this.state.storage.delete(expiredKeys);
      const diagRecord: OAuthCodeDiagnosticRecord = {
        connector_id: normalized.connector_id,
        client_id: normalized.client_id,
        grant_generation: normalized.grant_generation,
        issued_at_ms: nowMs,
        expires_at_ms: nowMs + CODE_DIAG_TTL_MS,
      };
      await this.state.storage.put(CODE_DIAG_PREFIX + hash, diagRecord);
      const connectorKey = CONNECTOR_PREFIX + normalized.connector_id;
      await this.state.storage.transaction(async (txn) => {
        const current = normalizeConnector(await txn.get<OAuthConnectorRecord>(connectorKey));
        if (!current || current.status !== "active" || current.grant_generation !== normalized.grant_generation) return;
        if (current.authorization_code_issued_at_ms !== undefined) return;
        await txn.put(connectorKey, {
          ...current,
          authorization_code_issued_at_ms: nowMs,
        } satisfies OAuthConnectorRecord);
      });
    }
    return json({ ok: true });
  }

  private async consumeCode(request: Request): Promise<Response> {
    const body = await this.body(request);
    const hash = body?.hash;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (!boundedString(hash, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    const key = CODE_PREFIX + hash;
    let value: OAuthCodeRecord | undefined;
    await this.state.storage.transaction(async (txn) => {
      value = await txn.get<OAuthCodeRecord>(key);
      if (value !== undefined) await txn.delete(key);
    });
    if (!value) return json({ ok: false, code: "not_found" }, 404);
    if (value.expires_at <= nowMs) return json({ ok: false, code: "expired" }, 404);
    return json({ ok: true, record: value });
  }

  private async putApproval(request: Request): Promise<Response> {
    const body = await this.body(request);
    const requestId = body?.request_id;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    const normalized = normalizeOAuthApproval(body?.record, nowMs);
    if (!boundedString(requestId, 256) || !normalized) return json({ ok: false, code: "bad_request" }, 400);
    const key = APPROVAL_PREFIX + requestId;
    if (await this.state.storage.get(key) !== undefined) return json({ ok: false, code: "already_exists" }, 409);

    const rows = await this.state.storage.list<OAuthApprovalRecord>({ prefix: APPROVAL_PREFIX });
    let totalPending = 0;
    let clientPending = 0;
    for (const [existingKey, raw] of rows) {
      if (!record(raw) || !finiteEpoch(raw.expires_at_ms) || raw.expires_at_ms <= nowMs) {
        const connectorId = record(raw) && boundedString(raw.connector_id, 256) ? raw.connector_id : undefined;
        if (connectorId) {
          const connector = normalizeConnector(
            await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + connectorId),
          );
          if (shouldDeleteExpiredUnusedConnector(connector, nowMs)) {
            await this.state.storage.delete(CONNECTOR_PREFIX + connectorId);
          }
        }
        await this.state.storage.delete(existingKey);
        continue;
      }
      const sameAuthorizationAttempt =
        raw.client_id === normalized.client_id &&
        raw.redirect_uri === normalized.redirect_uri &&
        raw.code_challenge === normalized.code_challenge &&
        raw.resource === normalized.resource &&
        raw.scope === normalized.scope &&
        raw.state === normalized.state &&
        (raw.auth_source ?? "legacy") === (normalized.auth_source ?? "legacy");
      if (sameAuthorizationAttempt && boundedString(raw.connector_id, 256)) {
        // A retry of the exact same OAuth request gets its own resume token/page,
        // but may share the request-bound Connector identity. Never reuse an
        // identity merely because a public client_id matches: ChatGPT shares
        // one application client_id across user accounts.
        normalized.connector_id = raw.connector_id;
        if (
          raw.status === "approved" &&
          finiteEpoch(raw.approved_at_ms) &&
          boundedString(raw.approved_by, 4096)
        ) {
          normalized.status = "approved";
          normalized.approved_at_ms = raw.approved_at_ms;
          normalized.approved_by = raw.approved_by;
          await this.state.storage.put(key, normalized);
          return json({ ok: true, reused_approval: true });
        }
      }
      if (raw.status !== "pending" && raw.status !== "locked") continue;
      totalPending += 1;
      if (raw.client_id === normalized.client_id) {
        clientPending += 1;
      }
    }
    if (clientPending >= MAX_ACTIVE_PENDING_PER_CLIENT) {
      return json({ ok: false, code: "client_pending_limit", retryable: true }, 429);
    }
    if (totalPending >= MAX_ACTIVE_PENDING_TOTAL) {
      return json({ ok: false, code: "pending_capacity_reached", retryable: true }, 429);
    }

    await this.state.storage.put(key, normalized);
    return json({ ok: true });
  }

  private async getApproval(request: Request): Promise<Response> {
    const body = await this.body(request);
    const requestId = body?.request_id;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (!boundedString(requestId, 256)) return json({ ok: false, code: "bad_request" }, 400);
    const key = APPROVAL_PREFIX + requestId;
    const current = await this.state.storage.get<OAuthApprovalRecord>(key);
    if (!current) return json({ ok: false, code: "not_found" }, 404);
    if (current.expires_at_ms <= nowMs) {
      if (current.connector_id) {
        const connector = normalizeConnector(
          await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + current.connector_id),
        );
        if (shouldDeleteExpiredUnusedConnector(connector, nowMs)) {
          await this.state.storage.delete(CONNECTOR_PREFIX + current.connector_id);
        }
      }
      await this.state.storage.delete(key);
      return json({ ok: false, code: "expired" }, 404);
    }
    return json({ ok: true, record: current });
  }

  private async approveApproval(request: Request): Promise<Response> {
    const body = await this.body(request);
    const requestId = body?.request_id;
    const codeHash = body?.code_hash;
    const approver = body?.approver;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (!boundedString(requestId, 256) || !boundedString(codeHash, 256) || !boundedString(approver, 4096)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const key = APPROVAL_PREFIX + requestId;
    let result: { ok: boolean; code?: string; record?: OAuthApprovalRecord } = { ok: false, code: "not_found" };
    await this.state.storage.transaction(async (txn) => {
      const current = await txn.get<OAuthApprovalRecord>(key);
      if (!current) return;
      if (current.expires_at_ms <= nowMs) {
        if (current.connector_id) {
          const connector = normalizeConnector(
            await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + current.connector_id),
          );
          if (shouldDeleteExpiredUnusedConnector(connector, nowMs)) {
            await txn.delete(CONNECTOR_PREFIX + current.connector_id);
          }
        }
        await txn.delete(key);
        result = { ok: false, code: "expired" };
        return;
      }
      if (current.status === "locked") {
        result = { ok: false, code: "locked" };
        return;
      }
      if (current.approval_code_hash !== codeHash) {
        const attempts = Math.min(5, current.attempts + 1);
        await txn.put(key, { ...current, attempts, status: attempts >= 5 ? "locked" : current.status });
        result = { ok: false, code: attempts >= 5 ? "locked" : "invalid_code" };
        return;
      }
      if (current.status === "approved") {
        result = { ok: true, record: current };
        return;
      }
      const connectorId = current.connector_id ?? `conn_${randomBase64UrlToken().slice(0, 22)}`;
      const client = normalizeOAuthClient(
        await txn.get<OAuthClientRecord>(CLIENT_PREFIX + current.client_id),
      );
      // No platform_account is derived at approval time: the OAuth
      // client_name is client-controlled (DCR) and must never become a
      // trusted label. Labels come only from the fleet-admin label endpoint.
      const approved: OAuthApprovalRecord = {
        ...current,
        connector_id: connectorId,
        status: "approved",
        approved_at_ms: nowMs,
        approved_by: approver,
      };
      const connector: OAuthConnectorRecord = {
        connector_id: connectorId,
        client_id: current.client_id,
        status: "active",
        principal_type: "connector",
        capabilities: ["mcp_access"],
        resource: current.resource,
        scope: current.scope,
        redirect_uri: current.redirect_uri,
        auth_source: current.auth_source ?? "legacy",
        grant_generation: 1,
        request_id: requestId,
        approved_at_ms: nowMs,
        approved_by: approver,
        token_issue_count: 0,
      };
      const previousGrant = normalizeConnectorGrant(
        await txn.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + current.client_id),
      );
      const previousBrowserAuthority = previousGrant?.status === "active" ? previousGrant : null;
      const grant: OAuthConnectorGrantRecord = {
        client_id: current.client_id,
        status: "active",
        principal_type: "connector",
        can_approve_connectors: true,
        webchat_control: previousBrowserAuthority?.webchat_control ?? [],
        page_assist: previousBrowserAuthority?.page_assist ?? [],
        resource: current.resource,
        scope: current.scope,
        connector_id: connectorId,
        grant_generation: 1,
        approved_at_ms: nowMs,
        approved_by: approver,
        token_issue_count: 0,
      };
      await txn.put(key, approved);
      await txn.put(CONNECTOR_PREFIX + connectorId, connector);
      await txn.put(GRANT_PREFIX + current.client_id, grant);

      // Propagate approval to still-pending sibling approvals that share the same
      // logical connector/client/redirect/resource/scope/auth_source context,
      // preserving each sibling approval's own request-bound state, challenge, and resume hash.
      const allApprovals = await txn.list<OAuthApprovalRecord>({ prefix: APPROVAL_PREFIX });
      for (const [siblingKey, rawSibling] of allApprovals) {
        if (siblingKey === key) continue;
        const sibling = normalizeOAuthApproval(rawSibling, nowMs);
        if (
          sibling &&
          sibling.status === "pending" &&
          sibling.client_id === current.client_id &&
          sibling.redirect_uri === current.redirect_uri &&
          sibling.code_challenge === current.code_challenge &&
          sibling.resource === current.resource &&
          sibling.scope === current.scope &&
          sibling.state === current.state &&
          (sibling.auth_source ?? "legacy") === (current.auth_source ?? "legacy") &&
          sibling.connector_id === connectorId
        ) {
          const siblingApproved: OAuthApprovalRecord = {
            ...sibling,
            connector_id: connectorId,
            status: "approved",
            approved_at_ms: nowMs,
            approved_by: approver,
          };
          await txn.put(siblingKey, siblingApproved);
        }
      }
      result = { ok: true, record: approved };
    });
    if (!result.ok) {
      const status = result.code === "invalid_code" ? 403
        : result.code === "locked" ? 423
          : 404;
      return json({ ok: false, code: result.code }, status);
    }
    return json({ ok: true, record: result.record });
  }

  private async cancelApproval(request: Request): Promise<Response> {
    const body = await this.body(request);
    const requestId = body?.request_id;
    if (!boundedString(requestId, 256)) return json({ ok: false, code: "bad_request" }, 400);
    const key = APPROVAL_PREFIX + requestId;
    let result: { ok: boolean; code?: string; connector_deleted?: boolean } = {
      ok: false,
      code: "not_found",
    };
    await this.state.storage.transaction(async (txn) => {
      const current = await txn.get<OAuthApprovalRecord>(key);
      if (!current) return;
      let connectorDeleted = false;
      if (current.connector_id) {
        const connector = normalizeConnector(
          await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + current.connector_id),
        );
        if (connector && (connector.token_issue_count ?? 0) > 0) {
          result = { ok: false, code: "already_used" };
          return;
        }
        if (connector) {
          await txn.delete(CONNECTOR_PREFIX + current.connector_id);
          connectorDeleted = true;
        }
      }
      await txn.delete(key);
      result = { ok: true, connector_deleted: connectorDeleted };
    });
    if (!result.ok) {
      return json(
        { ok: false, code: result.code },
        result.code === "already_used" ? 409 : 404,
      );
    }
    return json({ ok: true, connector_deleted: result.connector_deleted === true });
  }

  private async consumeApproval(request: Request): Promise<Response> {
    const body = await this.body(request);
    const requestId = body?.request_id;
    const resumeHash = body?.resume_hash;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (!boundedString(requestId, 256) || !boundedString(resumeHash, 256)) return json({ ok: false, code: "bad_request" }, 400);
    const key = APPROVAL_PREFIX + requestId;
    let result: { ok: boolean; code?: string; record?: OAuthApprovalRecord } = { ok: false, code: "not_found" };
    await this.state.storage.transaction(async (txn) => {
      const current = await txn.get<OAuthApprovalRecord>(key);
      if (!current) return;
      if (current.expires_at_ms <= nowMs) {
        if (current.connector_id) {
          const connector = normalizeConnector(
            await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + current.connector_id),
          );
          if (shouldDeleteExpiredUnusedConnector(connector, nowMs)) {
            await txn.delete(CONNECTOR_PREFIX + current.connector_id);
          }
        }
        await txn.delete(key);
        result = { ok: false, code: "expired" };
        return;
      }
      if (current.resume_hash !== resumeHash) {
        result = { ok: false, code: "invalid_resume" };
        return;
      }
      if (current.status === "pending") {
        result = { ok: false, code: "pending" };
        return;
      }
      if (current.status === "locked") {
        result = { ok: false, code: "locked" };
        return;
      }
      if (current.status === "approved") {
        // Keep approved requests replayable by the same resume token until
        // expiry. Multiple browser tabs may poll concurrently; deleting the
        // record on the first successful poll lets a stale tab steal the
        // completion from the visible tab.
        result = { ok: true, record: current };
        return;
      }
      result = { ok: false, code: "not_found" };
    });
    if (!result.ok) {
      const status = result.code === "pending" ? 202
        : result.code === "invalid_resume" ? 403
          : result.code === "locked" ? 423
            : 404;
      return json({ ok: false, code: result.code }, status);
    }
    return json({ ok: true, record: result.record });
  }

  private async getGrant(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    if (!boundedString(clientId, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    const value = await this.state.storage.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId);
    if (value) {
      const grant = normalizeConnectorGrant(value);
      return grant ? json({ ok: true, record: grant }) : json({ ok: false, code: "invalid_record" }, 500);
    }
    const connectors = await this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX });
    for (const raw of connectors.values()) {
      const conn = normalizeConnector(raw);
      if (conn && conn.client_id === clientId && conn.status === "active") {
        const syntheticGrant: OAuthConnectorGrantRecord = {
          client_id: clientId,
          status: "active",
          principal_type: "connector",
          resource: conn.resource,
          scope: conn.scope,
          connector_id: conn.connector_id,
          grant_generation: conn.grant_generation,
          approved_at_ms: conn.approved_at_ms,
          approved_by: conn.approved_by,
          token_issue_count: conn.token_issue_count,
        };
        return json({ ok: true, record: syntheticGrant });
      }
    }
    return json({ ok: false, code: "not_found" }, 404);
  }

  private async plannerControl(request: Request): Promise<Response> {
    const input = await this.body(request);
    if (!input) return json({ ok: false, code: "bad_request" }, 400);
    const action = input.action;
    const secret = randomBase64UrlToken();
    const digest = await hashOpaqueToken(secret);
    const presented = typeof input.secret === "string" && input.secret.length <= 128
      ? await hashOpaqueToken(input.secret) : "";
    let result: Record<string, unknown> = { ok: false, code: "planner_control_denied" };
    await this.state.storage.transaction(async (txn) => {
      const rows = await txn.list<PlannerControlRecord>({ prefix: PLANNER_PREFIX });
      const now = Date.now();
      for (const [key, row] of rows) {
        if (row.expires_at_ms <= now) { await txn.delete(key); rows.delete(key); }
      }
      const publicRecord = (row: PlannerControlRecord) => {
        const { claim_digest, capability_digest, ...record } = row;
        void claim_digest; void capability_digest;
        return record;
      };
      // Owner identity is supplied exclusively by the authenticated REST route.
      if (action === "list" || action === "approve" || action === "revoke") {
        if (typeof input.owner !== "string" || !input.owner.startsWith("device:")) return;
        if (action === "list") {
          result = { ok: true, requests: [...rows.values()].map(publicRecord) };
          return;
        }
        const row = rows.get(PLANNER_PREFIX + input.request_id);
        if (!row) return;
        if (action === "revoke") {
          await txn.delete(PLANNER_PREFIX + row.request_id);
          result = { ok: true, request_id: row.request_id, status: "revoked" };
          return;
        }
        if (row.status !== "pending") return;
        const connector = await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + row.connector_id);
        const grant = await txn.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + row.client_id);
        if (!active(row, connector, grant)) return;
        row.status = "approved";
        row.approved_by = input.owner;
        await txn.put(PLANNER_PREFIX + row.request_id, row);
        result = { ok: true, request: publicRecord(row) };
        return;
      }
      const connector = await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + input.connector_id);
      const grant = await txn.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + input.client_id);
      function active(tuple: OAuthWebChatControlGrant & { client_id: string }, conn: OAuthConnectorRecord | undefined, gr: OAuthConnectorGrantRecord | undefined): boolean {
        return conn?.status === "active" && conn.client_id === tuple.client_id
          && conn.connector_id === tuple.connector_id && conn.grant_generation === tuple.grant_generation
          && gr?.status === "active" && (gr.webchat_control ?? []).some((g) =>
            g.connector_id === tuple.connector_id && g.grant_generation === tuple.grant_generation
            && g.device_id === tuple.device_id && g.endpoint_ref === tuple.endpoint_ref
            && g.provider === tuple.provider && g.account_ref === tuple.account_ref);
      }
      if (action === "request") {
        const tuple = input as unknown as PlannerControlRecord;
        if (![input.device_id, input.endpoint_ref, input.provider, input.account_ref, input.session_ref].every((v) => boundedString(v, 96))
          || !(input.space_ref === null || boundedString(input.space_ref, 96))
          || !Number.isSafeInteger(input.observation_generation) || (input.observation_generation as number) < 1
          || !active(tuple, connector, grant)) return;
        if (rows.size >= 128 || [...rows.values()].filter((r) => r.connector_id === input.connector_id).length >= 4) {
          result = { ok: false, code: "planner_control_capacity" }; return;
        }
        const requestId = `pcr_${randomBase64UrlToken()}`;
        const row: PlannerControlRecord = {
          request_id: requestId, client_id: tuple.client_id, connector_id: tuple.connector_id,
          grant_generation: tuple.grant_generation, device_id: tuple.device_id, endpoint_ref: tuple.endpoint_ref,
          provider: tuple.provider, account_ref: tuple.account_ref, session_ref: tuple.session_ref,
          space_ref: tuple.space_ref, observation_generation: tuple.observation_generation,
          status: "pending", expires_at_ms: now + 10 * 60_000,
          claim_digest: digest, principal: `controller:${randomBase64UrlToken()}`,
        };
        await txn.put(PLANNER_PREFIX + requestId, row);
        result = { ok: true, request: publicRecord(row), claim_secret: secret };
        return;
      }
      const row = action === "claim" ? rows.get(PLANNER_PREFIX + input.request_id)
        : action === "verify" ? [...rows.values()].find((r) => r.capability_digest === presented) : undefined;
      if (!row || row.client_id !== input.client_id || row.connector_id !== input.connector_id
        || row.grant_generation !== input.grant_generation || !active(row, connector, grant)) return;
      if (action === "claim" && row.status === "approved" && row.claim_digest === presented) {
        row.status = "claimed";
        delete row.claim_digest;
        row.capability_digest = digest;
        row.expires_at_ms = now + 30 * 60_000;
        await txn.put(PLANNER_PREFIX + row.request_id, row);
        result = { ok: true, controller_capability: secret, expires_at_ms: row.expires_at_ms,
          principal: row.principal, can_force_takeover: false };
      } else if (action === "verify" && row.status === "claimed" && row.capability_digest === presented) {
        result = { ok: true, authority: { principal: row.principal, can_force_takeover: false } };
      }
    });
    return json(result, result.ok ? 200 : 403);
  }

  private async setWebChatControlGrant(request: Request): Promise<Response> {
    const body = await this.body(request);
    const connectorId = body?.connector_id;
    const deviceId = body?.device_id;
    const endpointRef = body?.endpoint_ref;
    const provider = body?.provider;
    const accountRef = typeof body?.account_ref === "string" && body.account_ref
      ? body.account_ref
      : WEBCHAT_CONTROL_PROVIDER_SCOPE_ACCOUNT;
    const allowed = body?.allowed;
    const changedBy = body?.changed_by;
    if (
      typeof connectorId !== "string" || !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)
      || !boundedString(deviceId, 64)
      || !boundedString(endpointRef, 96)
      || (endpointRef === "*" && (provider !== "*" || accountRef !== "*"))
      || !boundedString(accountRef, 96)
      || !boundedString(provider, 32)
      || !(provider === "*" || /^[a-z0-9][a-z0-9._-]*$/.test(provider))
      || typeof allowed !== "boolean"
      || !boundedString(changedBy, 4096)
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    let result: { ok: boolean; code?: string; record?: OAuthConnectorGrantRecord } = { ok: false, code: "not_found" };
    await this.state.storage.transaction(async (txn) => {
      const connector = normalizeConnector(
        await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + connectorId),
      );
      if (!connector) return;
      if (connector.status !== "active") {
        result = { ok: false, code: "revoked" };
        return;
      }
      const key = GRANT_PREFIX + connector.client_id;
      const raw = await txn.get<OAuthConnectorGrantRecord>(key);
      if (!raw) return;
      const current = normalizeConnectorGrant(raw);
      if (!current) {
        result = { ok: false, code: "invalid_record" };
        return;
      }
      if (current.status !== "active") {
        result = { ok: false, code: "revoked" };
        return;
      }
      const same = (item: OAuthWebChatControlGrant) =>
        item.connector_id === connector.connector_id
        && item.grant_generation === connector.grant_generation
        && item.device_id === deviceId
        && item.endpoint_ref === endpointRef
        && item.provider === provider;
      // Provider-scoped: allow replaces and deny removes every grant for this
      // connector/device/endpoint/provider, including legacy per-account ones.
      const next = (current.webchat_control ?? []).filter((item) => !same(item));
      if (allowed) {
        if (next.length >= 32) {
          result = { ok: false, code: "capacity" };
          return;
        }
        next.push({
          connector_id: connector.connector_id,
          grant_generation: connector.grant_generation,
          device_id: deviceId,
          endpoint_ref: endpointRef,
          provider,
          account_ref: accountRef,
        });
      }
      const normalized = normalizeWebChatControlGrants(next);
      if (!normalized) {
        result = { ok: false, code: "invalid_record" };
        return;
      }
      const updated: OAuthConnectorGrantRecord = {
        ...current,
        webchat_control: normalized,
      };
      await txn.put(key, updated);
      void changedBy;
      result = { ok: true, record: updated };
    });
    if (!result.ok) {
      const status = result.code === "not_found" ? 404
        : result.code === "invalid_record" ? 500
          : 409;
      return json({ ok: false, code: result.code }, status);
    }
    return json({ ok: true, record: result.record });
  }

  /** #626: read-only. Lists orphan rows or plans a migrate dry run; never writes. */
  private async pageAssistOrphans(request: Request): Promise<Response> {
    const body = await this.body(request);
    const action = body?.action;
    if (action !== "list" && action !== "plan") return json({ ok: false, code: "bad_request" }, 400);
    const deviceId = body?.device_id;
    // #626/#630 spec A: the plan is device-scoped too. `list` stays device-scoped
    // (no unscoped listing); `plan` REQUIRES a device id and returns the filtered
    // plan plus its digest, so the owner confirms only their own rows.
    if (typeof deviceId !== "string" || !/^dev_[0-9A-HJKMNP-TV-Z]{26}$/i.test(deviceId)) {
      return json({ ok: false, code: action === "list" ? "orphans_invalid_device_id" : "migrate_invalid_device_id" }, 400);
    }
    const rows = await this.state.storage.list<OAuthConnectorGrantRecord>({ prefix: GRANT_PREFIX });
    const records = [...rows.values()].map((raw) => normalizeConnectorGrant(raw));
    // Records that fail normalization are never offered; report the count (fixed field).
    const invalidRecords = records.filter((r) => r === null).length;
    if (action === "list") {
      const connectorEntries = await this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX });
      const activeConnectorIds = new Set<string>();
      for (const raw of connectorEntries.values()) {
        const conn = normalizeConnector(raw);
        if (conn && conn.status === "active") activeConnectorIds.add(conn.connector_id);
      }
      const orphans = listAllOrphans(records, activeConnectorIds).filter((row) => row.device_id === deviceId);
      const activeConnectorRows = listActiveSiblingRows(records, activeConnectorIds).filter((row) => row.device_id === deviceId);
      return json({
        ok: true,
        orphans,
        ...(activeConnectorRows.length > 0
          ? {
              active_connector_rows: activeConnectorRows,
              orphan_accounting: {
                stranded_orphan_count: orphans.length,
                active_rotated_pointer_count: activeConnectorRows.length,
                total_non_pointer_rows: orphans.length + activeConnectorRows.length,
              },
            }
          : {}),
        invalid_records: invalidRecords,
      });
    }
    const plan = planMigration(records, body?.from, body?.to, deviceId);
    if (!plan.ok) return json({ ...plan, invalid_records: invalidRecords }, 409);
    return json({ ...plan, plan_digest: await migrationPlanDigest(plan), dry_run: true, invalid_records: invalidRecords });
  }

  /**
   * #630 `--confirm` transaction core (design doc §7.1-7.5), DO-internal only.
   * One storage.transaction: idempotency lookup, re-read, fresh-plan recompute,
   * digest compare, per-device scope, raw-record patch + audit, idempotency
   * entry, post-write verification. Any throw rolls everything back. Nothing
   * here relaxes verifiedControlGrantSnapshot or any grant check.
   */
  private async pageAssistMigrate(request: Request): Promise<Response> {
    const body = await this.body(request);
    const from = body?.from;
    const to = body?.to;
    const planDigest = body?.plan_digest;
    const idempotencyKey = body?.idempotency_key;
    const deviceId = body?.device_id;
    const by = typeof body?.by === "string" && body.by.length > 0 && body.by.length <= 128 ? body.by : null;
    if (typeof deviceId !== "string" || !/^dev_[0-9A-HJKMNP-TV-Z]{26}$/i.test(deviceId)) {
      // No authenticated device id: log the rejection only, never fabricate one.
      return this.rejectMigrate({ status: 400, code: "migrate_invalid_device_id", stage: "validate", deviceId: null, planDigest, idempotencyKey });
    }
    if (idempotencyKey === undefined || idempotencyKey === null || idempotencyKey === "") {
      return this.rejectMigrate({ status: 400, code: "migrate_idempotency_key_required", stage: "validate", deviceId, planDigest, idempotencyKey });
    }
    if (typeof idempotencyKey !== "string" || !/^[A-Za-z0-9_-]{16,64}$/.test(idempotencyKey)) {
      return this.rejectMigrate({ status: 400, code: "migrate_idempotency_key_invalid", stage: "validate", deviceId, planDigest, idempotencyKey });
    }
    if (typeof from !== "string" || typeof to !== "string") {
      return this.rejectMigrate({ status: 400, code: "bad_request", stage: "validate", deviceId, planDigest, idempotencyKey });
    }
    const idemKey = MIGRATE_IDEM_PREFIX + deviceId + ":" + idempotencyKey;

    type Outcome =
      | { ok: true; action: "connector_page_assist_migrated"; moved: number; audit_id: string }
      | { ok: false; status: number; code: string; stage: MigrateRejectStage };
    let outcome: Outcome = { ok: false, status: 500, code: "migrate_storage_failed", stage: "storage" };

    try {
      await this.state.storage.transaction(async (tx) => {
        // 1. Idempotent replay: same key + same digest returns the stored
        //    result with no further work. Same key + different digest is 409.
        const stored = await tx.get<{ v: number; plan_digest: string; result: unknown; created_at_ms: number; expires_at_ms: number }>(idemKey);
        if (stored && typeof stored.expires_at_ms === "number" && stored.expires_at_ms > Date.now()) {
          if (stored.plan_digest === planDigest) {
            outcome = stored.result as { ok: true; action: "connector_page_assist_migrated"; moved: number; audit_id: string };
            return;
          }
          outcome = { ok: false, status: 409, code: "migrate_idempotency_conflict", stage: "idempotency" };
          return;
        }
        if (stored) await tx.delete(idemKey); // expired: treat as absent

        // 2. Re-read every grant record inside the transaction.
        const rows = await tx.list<OAuthConnectorGrantRecord>({ prefix: GRANT_PREFIX });
        const rawEntries = [...rows.entries()];
        const records = rawEntries.map(([, value]) => normalizeConnectorGrant(value));

        // 3. Dry-run plan recompute from the records just read, device-scoped
        //    (spec A): any cross-device row in the matching set rejects the
        //    whole plan before digest comparison and before any write.
        const fresh = planMigration(records, from, to, deviceId);
        if (!fresh.ok) {
          // §7.1 step 2: request-shape selector errors are 400; state-dependent
          // plan failures (target/conflict/cross-device) stay 409.
          const requestShape = fresh.code === "migrate_from_required"
            || fresh.code === "migrate_to_required"
            || fresh.code === "migrate_invalid_connector_id"
            || fresh.code === "migrate_source_is_current";
          // The plan is device-scoped, so a matching row owned by another
          // device is a device-scope rejection, not a plain re-plan failure.
          const stage: MigrateRejectStage = requestShape
            ? "validate"
            : fresh.code === "migrate_cross_device_rows" ? "device_scope" : "replan";
          outcome = { ok: false, status: requestShape ? 400 : 409, code: fresh.code, stage };
          return;
        }

        // 4. Device scope re-check on the filtered plan (defense in depth: the
        //    plan is already scoped, so this never fires in practice).
        if (fresh.moves.some((move) => move.from.device_id !== deviceId)) {
          outcome = { ok: false, status: 409, code: "migrate_cross_device_rows", stage: "device_scope" };
          return;
        }

        // 5. Digest compare: the owner confirmed exactly this filtered plan.
        const freshDigest = await migrationPlanDigest(fresh);
        if (typeof planDigest !== "string" || !/^[0-9a-f]{64}$/.test(planDigest) || planDigest !== freshDigest) {
          outcome = { ok: false, status: 409, code: "migrate_plan_stale", stage: "digest" };
          return;
        }

        // 6. Patch the RAW stored record of the plan target (unknown keys survive).
        const targetKey = rawEntries.find(([key]) => {
          const normalized = normalizeConnectorGrant(rows.get(key));
          return normalized !== null && normalized.connector_id === to;
        })?.[0];
        if (targetKey === undefined) {
          outcome = { ok: false, status: 409, code: "migrate_plan_stale", stage: "replan" };
          return;
        }
        const rawTarget = await tx.get<Record<string, unknown>>(targetKey);
        if (!rawTarget || typeof rawTarget !== "object") {
          outcome = { ok: false, status: 409, code: "migrate_plan_stale", stage: "storage" };
          return;
        }
        const applied = applyPlanIfFresh(records, rawTarget, fresh, deviceId);
        if (!applied.ok) {
          outcome = { ok: false, status: 409, code: applied.code, stage: "replan" };
          return;
        }
        const auditId = `mgr_${randomBase64UrlToken().slice(0, 22)}`;
        const nowMs = Date.now();
        const withAudit = appendMigrateAudit(applied.record, fresh, by ?? `device:${deviceId}`, nowMs, auditId);

        await tx.put(targetKey, withAudit);

        // 7. Post-write verification inside the same transaction.
        const reread = normalizeConnectorGrant(await tx.get<OAuthConnectorGrantRecord>(targetKey));
        if (!migratePostconditionSatisfied(reread, fresh)) {
          throw new Error("migrate_postcondition_failed");
        }

        // 8. Idempotency entry in the same transaction (24h TTL, 256 per device;
        //    the oldest entry is evicted first when the cap is reached).
        const result = { ok: true as const, action: "connector_page_assist_migrated" as const, moved: fresh.moves.length, audit_id: auditId };
        const idemPrefix = MIGRATE_IDEM_PREFIX + deviceId + ":";
        const existing = await tx.list<{ created_at_ms?: number; expires_at_ms?: number }>({ prefix: idemPrefix });
        if (existing.size >= MIGRATE_IDEM_CAP) {
          const byAge = [...existing.entries()].sort((a, b) => (a[1].created_at_ms ?? 0) - (b[1].created_at_ms ?? 0));
          for (const [key] of byAge.slice(0, Math.max(1, existing.size - MIGRATE_IDEM_CAP + 1))) {
            await tx.delete(key);
          }
        }
        await tx.put(idemKey, { v: 1, plan_digest: planDigest, result, created_at_ms: nowMs, expires_at_ms: nowMs + MIGRATE_IDEM_TTL_MS });
        outcome = result;
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      outcome = message === "migrate_postcondition_failed"
        ? { ok: false, status: 500, code: "migrate_postcondition_failed", stage: "postcondition" }
        : { ok: false, status: 500, code: "migrate_storage_failed", stage: "storage" };
    }
    // B1: the committed idempotency entry must be covered by a scheduled alarm.
    // The sweep can only re-arm an existing alarm, so first-schedule here —
    // only after the transaction committed, and only when none is pending.
    if (outcome.ok
      && typeof this.state.storage.getAlarm === "function"
      && typeof this.state.storage.setAlarm === "function"
      && await this.state.storage.getAlarm() === null) {
      await this.state.storage.setAlarm(Date.now() + MIGRATE_IDEM_SWEEP_INTERVAL_MS);
    }

    if (!outcome.ok) {
      return this.rejectMigrate({ ...outcome, deviceId, planDigest, idempotencyKey });
    }
    return json(outcome);
  }

  /**
   * #630 §7.8 Q4: a rejected confirm keeps its original response, records one
   * slim entry in the separate per-device reject ring, and emits one structured
   * `page_assist_migrate_rejected` line. Best effort by design: neither the
   * audit write nor the log may change the rejection outcome.
   */
  private async rejectMigrate(args: {
    status: number;
    code: string;
    stage: MigrateRejectStage;
    deviceId: string | null;
    planDigest: unknown;
    idempotencyKey: unknown;
  }): Promise<Response> {
    await this.recordMigrateReject(args);
    return json({ ok: false, code: args.code }, args.status);
  }

  private async recordMigrateReject(args: {
    code: string;
    stage: MigrateRejectStage;
    deviceId: string | null;
    planDigest: unknown;
    idempotencyKey: unknown;
  }): Promise<void> {
    let planDigest: string | null = null;
    let idempotencyKeySha256_8: string | null = null;
    let rejectAuditWriteFailed = false;
    try {
      if (args.deviceId !== null) {
        const entry = await migrateRejectAuditEntry({
          atMs: Date.now(),
          code: args.code,
          stage: args.stage,
          deviceId: args.deviceId,
          planDigest: args.planDigest,
          idempotencyKey: args.idempotencyKey,
        });
        planDigest = entry.plan_digest;
        idempotencyKeySha256_8 = entry.idempotency_key_sha256_8;
        // Separate transaction, started only after the main confirm
        // transaction returned or rolled back: it never rewrites a grant
        // record and never joins the main atomicity scope.
        const key = migrateRejectAuditKey(args.deviceId);
        await this.state.storage.transaction(async (tx) => {
          await tx.put(key, appendMigrateRejectAudit(await tx.get(key), entry));
        });
      }
    } catch {
      // Nothing was stored (or it is unreadable): keep the original rejection
      // status/code and only flag the failed write.
      rejectAuditWriteFailed = true;
    }
    try {
      this.logger.warn("page_assist_migrate_rejected", {
        code: args.code,
        stage: args.stage,
        device_id: args.deviceId,
        plan_digest: planDigest,
        idempotency_key_sha256_8: idempotencyKeySha256_8,
        reject_audit_write_failed: rejectAuditWriteFailed,
      });
    } catch {
      // Logging is best effort too: it must never change the rejection outcome.
    }
  }

  /**
   * #630 §7.6/§7.8 Q4: record the reject entry for a confirm that the Edge
   * route rejected after owner auth but before the confirm transaction (shape,
   * selector, digest, or idempotency-key validation). Internal route only: it
   * carries no request body, reads no grant record, and mutates nothing beyond
   * the caller's own reject ring. The device id comes from the Edge route's
   * authenticated identity, and the entry shape is still the fixed Q4 set.
   */
  private async pageAssistMigrateReject(request: Request): Promise<Response> {
    const body = await this.body(request);
    const deviceId = body?.device_id;
    const code = body?.code;
    const stage = body?.stage;
    if (typeof deviceId !== "string" || !/^dev_[0-9A-HJKMNP-TV-Z]{26}$/i.test(deviceId)) {
      return json({ ok: false, code: "migrate_invalid_device_id" }, 400);
    }
    if (typeof code !== "string" || !/^[a-z][a-z0-9_]{0,63}$/.test(code) || !isMigrateRejectStage(stage)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    await this.recordMigrateReject({
      code,
      stage,
      deviceId,
      planDigest: body?.plan_digest,
      idempotencyKey: body?.idempotency_key,
    });
    return json({ ok: true });
  }

  /**
   * #630 idempotency sweep (design §7.3 Q2): delete expired `migrate-idem:v1:`
   * entries in batches; re-arm while any entry remains. Shared by the platform
   * `alarm()` handler and the DO-internal route; never touches grant records.
   */
  private async sweepMigrateIdempotencyEntries(): Promise<{ deleted: number; live: number }> {
    const now = Date.now();
    let deleted = 0;
    let live = 0;
    await this.state.storage.transaction(async (tx) => {
      const entries = await tx.list<{ created_at_ms?: number; expires_at_ms?: number }>({ prefix: MIGRATE_IDEM_PREFIX });
      for (const [key, value] of entries) {
        if (typeof value?.expires_at_ms === "number" && value.expires_at_ms <= now) {
          if (deleted < MIGRATE_IDEM_SWEEP_BATCH) {
            await tx.delete(key);
            deleted += 1;
          } else {
            live += 1; // batch full; next sweep run gets the rest
          }
        } else {
          live += 1;
        }
      }
    });
    // Re-arm while unexpired (or not-yet-swept) entries remain so the alarm
    // stays periodic; nothing to arm when the prefix is empty.
    if (live > 0 && typeof this.state.storage.setAlarm === "function") {
      await this.state.storage.setAlarm(now + MIGRATE_IDEM_SWEEP_INTERVAL_MS);
    }
    return { deleted, live };
  }

  /** Platform DO alarm contract: the scheduled alarm performs the TTL sweep. */
  async alarm(): Promise<void> {
    await this.sweepMigrateIdempotencyEntries();
  }

  private async pageAssistMigrateAlarm(): Promise<Response> {
    const { deleted, live } = await this.sweepMigrateIdempotencyEntries();
    return json({ ok: true, deleted, live });
  }

  private async setPageAssistGrant(request: Request): Promise<Response> {
    const body = await this.body(request);
    const connectorId = body?.connector_id;
    const deviceId = body?.device_id;
    const endpointRef = body?.endpoint_ref;
    const allowed = body?.allowed;
    const changedBy = body?.changed_by;
    if (
      typeof connectorId !== "string" || !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)
      || !boundedString(deviceId, 64)
      || !/^dev_[0-9A-HJKMNP-TV-Z]{26}$/i.test(deviceId)
      || !boundedString(endpointRef, 96)
      // Page Assist grants are per-endpoint; the wildcard endpoint is
      // rejected so it can never be stored as grant material.
      || endpointRef === "*"
      || typeof allowed !== "boolean"
      || !boundedString(changedBy, 4096)
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    let result: { ok: boolean; code?: string; record?: OAuthConnectorGrantRecord } = { ok: false, code: "not_found" };
    await this.state.storage.transaction(async (txn) => {
      const connector = normalizeConnector(
        await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + connectorId),
      );
      if (!connector) return;
      if (connector.status !== "active") {
        result = { ok: false, code: "revoked" };
        return;
      }
      const key = GRANT_PREFIX + connector.client_id;
      const raw = await txn.get<OAuthConnectorGrantRecord>(key);
      if (!raw) return;
      const current = normalizeConnectorGrant(raw);
      if (!current) {
        result = { ok: false, code: "invalid_record" };
        return;
      }
      if (current.status !== "active") {
        result = { ok: false, code: "revoked" };
        return;
      }
      const next = (current.page_assist ?? []).filter(
        (item) => item.connector_id !== connector.connector_id
          || item.grant_generation !== connector.grant_generation
          || item.device_id !== deviceId
          || item.endpoint_ref !== endpointRef,
      );
      if (allowed) {
        if (next.length >= 32) {
          result = { ok: false, code: "capacity" };
          return;
        }
        next.push({
          connector_id: connector.connector_id,
          grant_generation: connector.grant_generation,
          device_id: deviceId,
          endpoint_ref: endpointRef,
        });
      }
      const normalized = normalizePageAssistGrants(next);
      if (!normalized) {
        result = { ok: false, code: "invalid_record" };
        return;
      }
      const updated: OAuthConnectorGrantRecord = { ...current, page_assist: normalized };
      await txn.put(key, updated);
      void changedBy;
      result = { ok: true, record: updated };
    });
    if (!result.ok) {
      const status = result.code === "not_found" ? 404
        : result.code === "invalid_record" ? 500
          : 409;
      return json({ ok: false, code: result.code }, status);
    }
    return json({ ok: true, record: result.record });
  }

  private async revokeGrant(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const revokedBy = body?.revoked_by;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (!boundedString(clientId, 4096) || !boundedString(revokedBy, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    const key = GRANT_PREFIX + clientId;
    const raw = await this.state.storage.get<OAuthConnectorGrantRecord>(key);
    const current = raw ? normalizeConnectorGrant(raw) : null;
    if (raw && !current) return json({ ok: false, code: "invalid_record" }, 500);
    const [client, connectors, refresh, access] = await Promise.all([
      this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + clientId),
      this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
    ]);
    const deletes: string[] = [];
    for (const [tokenKey, token] of refresh) if (token.client_id === clientId) deletes.push(tokenKey);
    for (const [tokenKey, token] of access) if (token.client_id === clientId) deletes.push(tokenKey);
    // The legacy client_id kill-switch fences legacy pre-v0.4.6 tokens. If an
    // approved Connector instance (CONNECTOR_PREFIX) already exists for this
    // client, this is a real connector revocation (not a brand-new legacy
    // tombstone), so legacy_tombstone_created must be false.
    const hasConnector = [...connectors.values()].some((rawConnector) => {
      const connector = normalizeConnector(rawConnector);
      return connector !== null && connector.client_id === clientId;
    });
    const revoked: OAuthConnectorGrantRecord = {
      ...(current ?? { client_id: clientId }),
      status: "revoked",
      revocation_scope: "client",
      revoked_at_ms: nowMs,
      revoked_by: revokedBy,
    };
    await this.state.storage.put(key, revoked);
    if (deletes.length > 0) await Promise.all(deletes.map((tokenKey) => this.state.storage.delete(tokenKey)));
    return json({
      ok: true,
      client_id: clientId,
      revoked_at_ms: nowMs,
      deleted_tokens: deletes.length,
      legacy_tombstone_created: raw === undefined && client === undefined && !hasConnector,
    });
  }

  private async getConnector(request: Request): Promise<Response> {
    const body = await this.body(request);
    const connectorId = body?.connector_id;
    if (typeof connectorId !== "string" || !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const connector = normalizeConnector(await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + connectorId));
    if (!connector) return json({ ok: false, code: "not_found" }, 404);
    const client = normalizeOAuthClient(await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + connector.client_id));
    return json({
      ok: true,
      connector: {
        ...connector,
        client_name: client?.client_name ?? null,
        platform_account: connector.platform_account ?? null,
      },
    });
  }

  private async labelConnector(request: Request): Promise<Response> {
    const body = await this.body(request);
    const connectorId = body?.connector_id;
    const labeledBy = body?.labeled_by;
    const clear = body?.platform_account === null;
    const platformAccount = clear ? null : normalizePlatformAccount(body?.platform_account);
    if (
      typeof connectorId !== "string" || !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)
      || !boundedString(labeledBy, 4096)
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (!clear && platformAccount === null) {
      return json({ ok: false, code: "invalid_platform_account" }, 400);
    }
    const key = CONNECTOR_PREFIX + connectorId;
    const saved = await this.state.storage.transaction(async (txn) => {
      const current = normalizeConnector(await txn.get<OAuthConnectorRecord>(key));
      if (!current) return { record: null as OAuthConnectorRecord | null, code: "not_found" };
      if (current.status !== "active") return { record: null, code: "revoked" };
      const next: OAuthConnectorRecord = { ...current };
      if (clear) delete next.platform_account;
      else next.platform_account = platformAccount ?? undefined;
      const normalized = normalizeConnector(next);
      if (!normalized) return { record: null, code: "invalid_record" };
      await txn.put(key, normalized);
      return { record: normalized, code: "ok" };
    });
    if (!saved.record) {
      const status = saved.code === "not_found" ? 404 : saved.code === "invalid_record" ? 500 : 409;
      return json({ ok: false, code: saved.code }, status);
    }
    const labeled = saved.record;
    const client = normalizeOAuthClient(
      await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + labeled.client_id),
    );
    return json({
      ok: true,
      connector_id: labeled.connector_id,
      platform_account: labeled.platform_account ?? null,
      connector_name: connectorDisplayName(labeled, client),
      grant_generation: labeled.grant_generation,
      labeled_by: labeledBy,
    });
  }

  private async findActiveConnectorByClient(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    if (!boundedString(clientId, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    const rows = await this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX });
    for (const raw of rows.values()) {
      const connector = normalizeConnector(raw);
      if (connector && connector.client_id === clientId && connector.status === "active") {
        return json({ ok: true, connector });
      }
    }
    return json({ ok: false, code: "not_found" }, 404);
  }

  private async listConnectors(): Promise<Response> {
    const rows = await this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX });
    const connectors: Array<Record<string, unknown>> = [];
    for (const raw of rows.values()) {
      const connector = normalizeConnector(raw);
      if (!connector) continue;
      const client = normalizeOAuthClient(await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + connector.client_id));
      connectors.push({
        ...connector,
        connector_name: connectorDisplayName(connector, client),
        client_name: client?.client_name ?? null,
        platform_account: connector.platform_account ?? null,
      });
      if (connectors.length >= 256) break;
    }
    connectors.sort((a, b) => Number(b.approved_at_ms ?? 0) - Number(a.approved_at_ms ?? 0));
    return json({ ok: true, connectors });
  }

  private async connectorInventory(): Promise<Response> {
    const [clientRows, connectorRows, grantRows, accessRows, refreshRows] = await Promise.all([
      this.state.storage.list<OAuthClientRecord>({ prefix: CLIENT_PREFIX }),
      this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX }),
      this.state.storage.list<OAuthConnectorGrantRecord>({ prefix: GRANT_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
    ]);
    const nowSec = Math.floor(Date.now() / 1000);
    const representedClients = new Set<string>();
    const activeAccessByClient = new Map<string, number>();
    const activeRefreshByClient = new Map<string, number>();
    const activeAccessByConnector = new Map<string, number>();
    const activeRefreshByConnector = new Map<string, number>();

    const countToken = (
      token: OAuthTokenRecord,
      byClient: Map<string, number>,
      byConnector: Map<string, number>,
    ) => {
      if (!Number.isFinite(token.expires_at) || token.expires_at <= nowSec) return;
      byClient.set(token.client_id, (byClient.get(token.client_id) ?? 0) + 1);
      if (token.connector_id) {
        byConnector.set(token.connector_id, (byConnector.get(token.connector_id) ?? 0) + 1);
      }
    };
    for (const token of accessRows.values()) countToken(token, activeAccessByClient, activeAccessByConnector);
    for (const token of refreshRows.values()) countToken(token, activeRefreshByClient, activeRefreshByConnector);

    const connectors: Array<Record<string, unknown>> = [];
    for (const raw of connectorRows.values()) {
      const connector = normalizeConnector(raw);
      if (!connector) continue;
      representedClients.add(connector.client_id);
      const client = normalizeOAuthClient(await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + connector.client_id));
      connectors.push({
        ...connector,
        client_name: client?.client_name ?? null,
        connector_name: connectorDisplayName(connector, client),
        platform_account: connector.platform_account ?? null,
        created_at_ms: connector.approved_at_ms,
        last_used_at_ms: connector.last_used_at_ms ?? null,
        grant_origin: "explicit_approval",
        active_access_tokens: activeAccessByConnector.get(connector.connector_id) ?? 0,
        active_refresh_tokens: activeRefreshByConnector.get(connector.connector_id) ?? 0,
      });
      if (connectors.length >= 256) break;
    }
    connectors.sort((a, b) => Number(b.approved_at_ms ?? 0) - Number(a.approved_at_ms ?? 0));

    const attributedAccessByClient = new Map<string, number>();
    const attributedRefreshByClient = new Map<string, number>();
    for (const connector of connectors) {
      const clientId = String(connector.client_id ?? "");
      if (!clientId) continue;
      attributedAccessByClient.set(
        clientId,
        (attributedAccessByClient.get(clientId) ?? 0) + Number(connector.active_access_tokens ?? 0),
      );
      attributedRefreshByClient.set(
        clientId,
        (attributedRefreshByClient.get(clientId) ?? 0) + Number(connector.active_refresh_tokens ?? 0),
      );
    }

    const legacyClients: Array<Record<string, unknown>> = [];
    const listedLegacyClients = new Set<string>();
    for (const [key, rawClient] of clientRows) {
      const clientId = key.slice(CLIENT_PREFIX.length);
      const client = normalizeOAuthClient(rawClient);
      if (!client) continue;
      const grant = normalizeConnectorGrant(grantRows.get(GRANT_PREFIX + clientId));
      if (grant?.principal_type === "automation") continue;
      const access = Math.max(0, (activeAccessByClient.get(clientId) ?? 0) - (attributedAccessByClient.get(clientId) ?? 0));
      const refresh = Math.max(0, (activeRefreshByClient.get(clientId) ?? 0) - (attributedRefreshByClient.get(clientId) ?? 0));
      if (representedClients.has(clientId) && access === 0 && refresh === 0) continue;
      const grantStatus = grant?.status ?? null;
      const registrationState = grantStatus === "revoked"
        ? "revoked"
        : access > 0 || refresh > 0
          ? "active_credentials"
          : grantStatus === "active"
            ? "granted"
            : "registered_only";
      legacyClients.push({
        client_id: clientId,
        client_name: client.client_name ?? null,
        issued_at: client.issued_at,
        created_at_ms: client.issued_at * 1000,
        last_used_at_ms: null,
        grant_origin: "pre_v0_4_6_legacy",
        grant_status: grantStatus,
        registration_state: registrationState,
        active_access_tokens: access,
        active_refresh_tokens: refresh,
      });
      listedLegacyClients.add(clientId);
      if (legacyClients.length >= 256) break;
    }

    const tokenClientIds = new Set<string>([
      ...activeAccessByClient.keys(),
      ...activeRefreshByClient.keys(),
    ]);
    for (const clientId of tokenClientIds) {
      if (listedLegacyClients.has(clientId)) continue;
      const access = Math.max(0, (activeAccessByClient.get(clientId) ?? 0) - (attributedAccessByClient.get(clientId) ?? 0));
      const refresh = Math.max(0, (activeRefreshByClient.get(clientId) ?? 0) - (attributedRefreshByClient.get(clientId) ?? 0));
      if (access === 0 && refresh === 0) continue;
      if (legacyClients.length >= 256) break;
      legacyClients.push({
        client_id: clientId,
        client_name: null,
        issued_at: null,
        created_at_ms: null,
        last_used_at_ms: null,
        grant_origin: "unattributed_existing_credentials",
        grant_status: null,
        registration_state: "active_credentials",
        active_access_tokens: access,
        active_refresh_tokens: refresh,
      });
      listedLegacyClients.add(clientId);
    }
    legacyClients.sort((a, b) => Number(b.issued_at ?? 0) - Number(a.issued_at ?? 0));

    const sum = (values: Map<string, number>) => [...values.values()].reduce((total, value) => total + value, 0);
    return json({
      ok: true,
      connectors,
      legacy_clients: legacyClients,
      token_counts: {
        active_access: sum(activeAccessByClient),
        active_refresh: sum(activeRefreshByClient),
      },
    });
  }

  private async revokeConnector(request: Request): Promise<Response> {
    const body = await this.body(request);
    const connectorId = body?.connector_id;
    const revokedBy = body?.revoked_by;
    const revocationReason = boundedString(body?.revocation_reason, 256) ? body!.revocation_reason as string : undefined;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (
      typeof connectorId !== "string" || !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId) ||
      !boundedString(revokedBy, 4096)
    ) return json({ ok: false, code: "bad_request" }, 400);
    const key = CONNECTOR_PREFIX + connectorId;
    let outcome: OAuthConnectorRecord | null = null;
    await this.state.storage.transaction(async (txn) => {
      const current = normalizeConnector(await txn.get<OAuthConnectorRecord>(key));
      if (!current) return;
      const revoked: OAuthConnectorRecord = current.status === "revoked"
        ? current
        : {
            ...current,
            status: "revoked",
            grant_generation: current.grant_generation + 1,
            revoked_at_ms: nowMs,
            revoked_by: revokedBy,
            ...(revocationReason ? { revocation_reason: revocationReason } : {}),
          };
      if (current.status !== "revoked") await txn.put(key, revoked);
      outcome = revoked;
    });
    if (!outcome) return json({ ok: false, code: "not_found" }, 404);
    const [refresh, access] = await Promise.all([
      this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
    ]);
    const deletes: string[] = [];
    for (const [tokenKey, token] of refresh) if (token.connector_id === connectorId) deletes.push(tokenKey);
    for (const [tokenKey, token] of access) if (token.connector_id === connectorId) deletes.push(tokenKey);
    if (deletes.length > 0) await Promise.all(deletes.map((tokenKey) => this.state.storage.delete(tokenKey)));
    return json({ ok: true, connector_id: connectorId, revoked_at_ms: nowMs, deleted_tokens: deletes.length });
  }

  private async sweepInactiveConnectors(request: Request): Promise<Response> {
    const body = await this.body(request);
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    const inactiveMs = finiteEpoch(body?.inactive_ms) ? body!.inactive_ms as number : 30 * 24 * 60 * 60_000;
    const limit = Number.isSafeInteger(body?.limit) && (body!.limit as number) > 0
      ? Math.min(body!.limit as number, 64)
      : 64;
    if (inactiveMs < 24 * 60 * 60_000) return json({ ok: false, code: "bad_request" }, 400);

    const rows = await this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX });
    const stale: Array<{ connector_id: string; activity_ms: number }> = [];
    let scanned = 0;
    for (const raw of rows.values()) {
      const connector = normalizeConnector(raw);
      if (!connector || connector.status !== "active") continue;
      scanned += 1;
      const activityMs = Math.max(
        connector.approved_at_ms,
        connector.last_token_issued_at_ms ?? 0,
        connector.last_used_at_ms ?? 0,
      );
      if (nowMs - activityMs >= inactiveMs) stale.push({ connector_id: connector.connector_id, activity_ms: activityMs });
    }
    stale.sort((a, b) => a.activity_ms - b.activity_ms);

    let revoked = 0;
    let deletedTokens = 0;
    for (const candidate of stale.slice(0, limit)) {
      const response = await this.revokeConnector(new Request("https://oauth.internal/internal/oauth/connector/revoke", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          connector_id: candidate.connector_id,
          revoked_by: "worker:inactivity_gc",
          revocation_reason: "inactive_30d",
          now_ms: nowMs,
        }),
      }));
      if (!response.ok) continue;
      const result = await response.json() as { deleted_tokens?: unknown };
      revoked += 1;
      deletedTokens += Number.isSafeInteger(result.deleted_tokens) ? result.deleted_tokens as number : 0;
    }
    return json({
      ok: true,
      scanned,
      eligible: stale.length,
      revoked,
      deleted_tokens: deletedTokens,
      remaining_eligible: Math.max(0, stale.length - revoked),
      inactivity_ms: inactiveMs,
    });
  }

  private async revokeClientConnectors(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const revokedBy = body?.revoked_by;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (!boundedString(clientId, 4096) || !boundedString(revokedBy, 4096)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const rows = await this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX });
    let revokedConnectors = 0;
    for (const [key, raw] of rows) {
      const connector = normalizeConnector(raw);
      if (!connector || connector.client_id !== clientId || connector.status === "revoked") continue;
      await this.state.storage.put(key, {
        ...connector,
        status: "revoked",
        grant_generation: connector.grant_generation + 1,
        revoked_at_ms: nowMs,
        revoked_by: revokedBy,
      } satisfies OAuthConnectorRecord);
      revokedConnectors += 1;
    }

    const currentGrant = await this.state.storage.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId);
    const client = await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + clientId);
    await this.state.storage.put(GRANT_PREFIX + clientId, {
      ...(currentGrant ?? { client_id: clientId }),
      status: "revoked",
      revocation_scope: "client",
      revoked_at_ms: nowMs,
      revoked_by: revokedBy,
    } satisfies OAuthConnectorGrantRecord);

    const [refresh, access] = await Promise.all([
      this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
    ]);
    const deletes: string[] = [];
    for (const [tokenKey, token] of refresh) if (token.client_id === clientId) deletes.push(tokenKey);
    for (const [tokenKey, token] of access) if (token.client_id === clientId) deletes.push(tokenKey);
    if (deletes.length > 0) await Promise.all(deletes.map((tokenKey) => this.state.storage.delete(tokenKey)));
    return json({
      ok: true,
      client_id: clientId,
      revoked_connectors: revokedConnectors,
      deleted_tokens: deletes.length,
      legacy_tombstone_created: !client && !currentGrant && revokedConnectors === 0,
    });
  }

  private async createAutomation(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const clientSecretHash = body?.client_secret_hash;
    const clientName = body?.client_name;
    const resource = body?.resource;
    const scope = body?.scope;
    const createdBy = body?.created_by;
    const deviceId = body?.device_id;
    const deviceName = body?.device_name;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (
      !boundedString(clientId, 256) || !clientId.startsWith("svc_") ||
      !boundedString(clientSecretHash, 256) || !boundedString(clientName, 256) ||
      !boundedString(resource, 4096) || scope !== "mcp" || !boundedString(createdBy, 4096) ||
      typeof deviceId !== "string" || !/^dev_[0-9A-HJKMNP-TV-Z]{26}$/i.test(deviceId) ||
      typeof deviceName !== "string" || deviceName.length === 0 || deviceName.length > 256
    ) return json({ ok: false, code: "bad_request" }, 400);

    let created = false;
    await this.state.storage.transaction(async (txn) => {
      if (await txn.get(CLIENT_PREFIX + clientId)) return;
      const client: OAuthClientRecord = {
        client_secret_hash: clientSecretHash,
        redirect_uris: [],
        token_endpoint_auth_method: "client_secret_post",
        grant_types: ["client_credentials"],
        scope: "mcp",
        client_name: clientName,
        issued_at: Math.floor(nowMs / 1000),
      };
      const grant: OAuthConnectorGrantRecord = {
        client_id: clientId,
        status: "active",
        principal_type: "automation",
        resource,
        scope: "mcp",
        device_id: deviceId,
        device_name: deviceName,
        approved_at_ms: nowMs,
        approved_by: createdBy,
        token_issue_count: 0,
      };
      await txn.put(CLIENT_PREFIX + clientId, client);
      await txn.put(GRANT_PREFIX + clientId, grant);
      created = true;
    });
    return created
      ? json({ ok: true, client_id: clientId, client_name: clientName, device_id: deviceId, device_name: deviceName, created_at_ms: nowMs })
      : json({ ok: false, code: "automation_client_exists" }, 409);
  }

  private async listAutomations(): Promise<Response> {
    const grants = await this.state.storage.list<OAuthConnectorGrantRecord>({ prefix: GRANT_PREFIX });
    const automations: Array<Record<string, unknown>> = [];
    for (const [key, rawGrant] of grants) {
      const grant = normalizeConnectorGrant(rawGrant);
      if (!grant || grant.principal_type !== "automation") continue;
      const clientId = key.slice(GRANT_PREFIX.length);
      const client = normalizeOAuthClient(await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + clientId));
      if (!client) continue;
      automations.push({
        client_id: clientId,
        name: client.client_name ?? clientId,
        status: grant.status,
        scope: grant.scope ?? null,
        resource: grant.resource ?? null,
        device_id: grant.device_id ?? null,
        device_name: grant.device_name ?? null,
        created_at_ms: grant.approved_at_ms ?? client.issued_at * 1000,
        created_by: grant.approved_by ?? null,
        last_used_at_ms: grant.last_used_at_ms ?? null,
        last_token_issued_at_ms: grant.last_token_issued_at_ms ?? null,
        token_issue_count: grant.token_issue_count ?? 0,
        last_rotated_at_ms: grant.last_rotated_at_ms ?? null,
        last_rotated_by: grant.last_rotated_by ?? null,
        revoked_at_ms: grant.revoked_at_ms ?? null,
      });
      if (automations.length >= 256) break;
    }
    automations.sort((a, b) => Number(b.created_at_ms ?? 0) - Number(a.created_at_ms ?? 0));
    return json({ ok: true, automations });
  }

  private async rotateAutomation(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const clientSecretHash = body?.client_secret_hash;
    const rotatedBy = body?.rotated_by;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    if (!boundedString(clientId, 256) || !boundedString(clientSecretHash, 256) || !boundedString(rotatedBy, 4096)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const outcome: { value: "rotated" | "not_found" | "not_automation" | "revoked" } = { value: "not_found" };
    await this.state.storage.transaction(async (txn) => {
      const client = normalizeOAuthClient(await txn.get<OAuthClientRecord>(CLIENT_PREFIX + clientId));
      const grant = normalizeConnectorGrant(await txn.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId));
      if (!client || !grant) return;
      if (grant.principal_type !== "automation") { outcome.value = "not_automation"; return; }
      if (grant.status !== "active") { outcome.value = "revoked"; return; }
      await txn.put(CLIENT_PREFIX + clientId, { ...client, client_secret_hash: clientSecretHash });
      await txn.put(GRANT_PREFIX + clientId, {
        ...grant,
        last_rotated_at_ms: nowMs,
        last_rotated_by: rotatedBy,
      });
      outcome.value = "rotated";
    });
    if (outcome.value === "rotated") return json({ ok: true, client_id: clientId, rotated_at_ms: nowMs });
    if (outcome.value === "revoked") return json({ ok: false, code: "automation_client_revoked" }, 409);
    if (outcome.value === "not_automation") return json({ ok: false, code: "not_automation_client" }, 409);
    return json({ ok: false, code: "automation_client_not_found" }, 404);
  }

  private async issueAutomationAccess(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const resource = body?.resource;
    const nowSec = finiteEpoch(body?.now_sec) ? Math.floor(body!.now_sec as number) : Math.floor(Date.now() / 1000);
    const accessTtlSec = finiteEpoch(body?.access_ttl_sec) ? Math.floor(body!.access_ttl_sec as number) : 3600;
    if (!boundedString(clientId, 256) || !boundedString(resource, 4096) || accessTtlSec < 60 || accessTtlSec > 3600) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const initial = normalizeConnectorGrant(await this.state.storage.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId));
    if (!initial || initial.status !== "active" || initial.principal_type !== "automation" || initial.resource !== resource || initial.scope !== "mcp") {
      return json({ ok: false, code: "invalid_grant" }, 400);
    }
    const key = await this.ensureSigningKey();
    const privateKey = await crypto.subtle.importKey(
      "jwk",
      key.private_jwk,
      { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
      false,
      ["sign"],
    );
    const issuer = this.env.OAUTH_ISSUER?.replace(/\/+$/, "");
    if (!issuer) return json({ ok: false, code: "oauth_issuer_missing" }, 500);
    const deviceId = initial.device_id;
    const accessToken = await issueRs256AccessJwt(
      privateKey,
      issuer,
      resource,
      clientId,
      accessTtlSec,
      {
        nowSec,
        additionalClaims: {
          key_id: key.kid,
          principal_type: "automation",
          ...(deviceId ? { device_id: deviceId } : {}),
        },
      },
    );
    let committed = false;
    await this.state.storage.transaction(async (txn) => {
      const current = normalizeConnectorGrant(await txn.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId));
      if (!current || current.status !== "active" || current.principal_type !== "automation" || current.resource !== resource) return;
      await txn.put(GRANT_PREFIX + clientId, {
        ...current,
        last_used_at_ms: nowSec * 1000,
        last_token_issued_at_ms: nowSec * 1000,
        token_issue_count: (current.token_issue_count ?? 0) + 1,
      });
      committed = true;
    });
    if (!committed) return json({ ok: false, code: "invalid_grant" }, 400);
    return json({
      ok: true,
      token: {
        access_token: accessToken,
        token_type: "Bearer",
        expires_in: accessTtlSec,
        scope: "mcp",
        key_id: key.kid,
      },
    });
  }

  private async grantAllowsAccess(clientId: string): Promise<boolean> {
    const grant = await this.state.storage.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId);
    // Missing means a pre-v0.4.6 legacy grant. Preserve ordinary MCP access,
    // but approval authority is never inferred from a missing grant record.
    return grant?.status !== "revoked";
  }

  private async connectorAllowsAccess(
    clientId: string,
    connectorId: string | undefined,
    grantGeneration: number | undefined,
    nowMs?: number,
    mcpStage?: "mcp_initialized" | "first_tool_call",
  ): Promise<boolean> {
    if (!(await this.grantAllowsAccess(clientId))) return false;
    if (!connectorId && grantGeneration === undefined) return this.grantAllowsAccess(clientId);
    if (!connectorId || !grantGeneration) return false;
    const connector = normalizeConnector(
      await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + connectorId),
    );
    const allowed = connector?.status === "active"
      && connector.client_id === clientId
      && connector.grant_generation === grantGeneration;
    if (!allowed || nowMs === undefined || !connector) return allowed;

    const needsUsageTouch =
      connector.last_used_at_ms === undefined ||
      nowMs - connector.last_used_at_ms >= CONNECTOR_USAGE_TOUCH_MS;
    const needsInit = mcpStage === "mcp_initialized" && connector.mcp_initialized_at_ms === undefined;
    const needsTool = mcpStage === "first_tool_call" && connector.first_tool_call_at_ms === undefined;
    if (!needsUsageTouch && !needsInit && !needsTool) return true;

    await this.state.storage.transaction(async (txn) => {
      const current = normalizeConnector(await txn.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + connectorId));
      if (
        !current
        || current.status !== "active"
        || current.client_id !== clientId
        || current.grant_generation !== grantGeneration
      ) return;
      const touchNow =
        current.last_used_at_ms === undefined ||
        nowMs - current.last_used_at_ms >= CONNECTOR_USAGE_TOUCH_MS;
      const initNow =
        (mcpStage === "mcp_initialized" || mcpStage === "first_tool_call") &&
        current.mcp_initialized_at_ms === undefined;
      const toolNow = mcpStage === "first_tool_call" && current.first_tool_call_at_ms === undefined;
      if (!touchNow && !initNow && !toolNow) return;
      await txn.put(CONNECTOR_PREFIX + connectorId, {
        ...current,
        ...(touchNow ? { last_used_at_ms: nowMs } : {}),
        ...(initNow ? { mcp_initialized_at_ms: nowMs } : {}),
        ...(toolNow ? { first_tool_call_at_ms: nowMs } : {}),
      } satisfies OAuthConnectorRecord);
    });
    return true;
  }

  private async automationAllowsAccess(
    clientId: string,
    deviceId: string | undefined,
  ): Promise<boolean> {
    // An automation token is valid only while its grant is active AND still
    // bound to the exact enrolled device it was created for. Re-verified on
    // every access so revoke or re-binding immediately fences issued JWTs.
    const grant = normalizeConnectorGrant(
      await this.state.storage.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId),
    );
    return grant?.status === "active"
      && grant.principal_type === "automation"
      && grant.device_id !== undefined
      && grant.device_id === deviceId;
  }

  private async recordConnectorTokenIssue(
    connectorId: string | undefined,
    grantGeneration: number | undefined,
    nowMs: number,
  ): Promise<void> {
    if (!connectorId || !grantGeneration) return;
    const key = CONNECTOR_PREFIX + connectorId;
    await this.state.storage.transaction(async (txn) => {
      const connector = normalizeConnector(await txn.get<OAuthConnectorRecord>(key));
      if (!connector || connector.status !== "active" || connector.grant_generation !== grantGeneration) return;
      const { last_oauth_failure: _clearedFailure, ...cleanConnector } = connector;
      await txn.put(key, {
        ...cleanConnector,
        authorization_code_issued_at_ms: connector.authorization_code_issued_at_ms ?? nowMs,
        token_exchange_received_at_ms: connector.token_exchange_received_at_ms ?? nowMs,
        last_token_issued_at_ms: nowMs,
        token_issue_count: (connector.token_issue_count ?? 0) + 1,
      } satisfies OAuthConnectorRecord);
    });
  }

  private async observeTokenFailure(request: Request): Promise<Response> {
    const body = await this.body(request);
    const codeHash = body?.code_hash;
    const reason = body?.reason;
    const nowMs = finiteEpoch(body?.now_ms) ? (body!.now_ms as number) : Date.now();
    if (
      !boundedString(codeHash, 256) ||
      typeof reason !== "string" ||
      !(OAUTH_FAILURE_REASONS as readonly string[]).includes(reason)
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const diag = normalizeOAuthCodeDiagnostic(
      await this.state.storage.get<OAuthCodeDiagnosticRecord>(CODE_DIAG_PREFIX + codeHash),
      nowMs,
    );
    if (!diag) return json({ ok: true, attributed: false });
    const connectorKey = CONNECTOR_PREFIX + diag.connector_id;
    let attributed = false;
    await this.state.storage.transaction(async (txn) => {
      const connector = normalizeConnector(await txn.get<OAuthConnectorRecord>(connectorKey));
      if (!connector || connector.grant_generation !== diag.grant_generation) return;
      // Never overwrite an already settled token_issued Connector with a later failed replay.
      if ((connector.token_issue_count ?? 0) > 0) return;
      await txn.put(connectorKey, {
        ...connector,
        authorization_code_issued_at_ms: connector.authorization_code_issued_at_ms ?? diag.issued_at_ms,
        token_exchange_received_at_ms: connector.token_exchange_received_at_ms ?? nowMs,
        last_oauth_failure: {
          stage: "token_exchange",
          reason: reason as OAuthFailureReason,
          at_ms: nowMs,
        },
      } satisfies OAuthConnectorRecord);
      attributed = true;
    });
    return json({ ok: true, attributed });
  }

  private async observeConnectorMcpStage(request: Request): Promise<Response> {
    const body = await this.body(request);
    const connectorId = body?.connector_id;
    const grantGeneration = body?.grant_generation;
    const stage = body?.stage;
    const nowMs = finiteEpoch(body?.now_ms) ? (body!.now_ms as number) : Date.now();
    if (
      typeof connectorId !== "string" ||
      !/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId) ||
      !Number.isSafeInteger(grantGeneration) ||
      (grantGeneration as number) <= 0 ||
      (stage !== "mcp_initialized" && stage !== "first_tool_call")
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const key = CONNECTOR_PREFIX + connectorId;
    await this.state.storage.transaction(async (txn) => {
      const current = normalizeConnector(await txn.get<OAuthConnectorRecord>(key));
      if (!current || current.status !== "active" || current.grant_generation !== grantGeneration) return;
      if (stage === "mcp_initialized") {
        if (current.mcp_initialized_at_ms !== undefined) return;
        await txn.put(key, { ...current, mcp_initialized_at_ms: nowMs } satisfies OAuthConnectorRecord);
      } else {
        if (current.first_tool_call_at_ms !== undefined) return;
        await txn.put(key, {
          ...current,
          mcp_initialized_at_ms: current.mcp_initialized_at_ms ?? nowMs,
          first_tool_call_at_ms: nowMs,
        } satisfies OAuthConnectorRecord);
      }
    });
    return json({ ok: true });
  }

  private async createManagedClient(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const clientSecretHash = body?.client_secret_hash;
    const clientName = body?.client_name;
    const redirectUrisRaw = body?.redirect_uris;
    const authMethod = body?.token_endpoint_auth_method;
    const createdBy = body?.created_by;
    const nowMs = finiteEpoch(body?.now_ms) ? (body!.now_ms as number) : Date.now();
    if (
      typeof clientId !== "string" ||
      !/^ocl_[A-Za-z0-9_-]{12,128}$/.test(clientId) ||
      !boundedString(clientSecretHash, 256) ||
      !boundedString(clientName, 256) ||
      !boundedString(createdBy, 4096) ||
      (authMethod !== "client_secret_post" && authMethod !== "client_secret_basic") ||
      !Array.isArray(redirectUrisRaw) ||
      redirectUrisRaw.length === 0 ||
      redirectUrisRaw.length > 16 ||
      redirectUrisRaw.some((u) => !boundedString(u, 2048))
    ) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    const redirectUris = Array.from(new Set(redirectUrisRaw as string[]));
    let created = false;
    await this.state.storage.transaction(async (txn) => {
      if (await txn.get(CLIENT_PREFIX + clientId)) return;
      const clientRecord: OAuthClientRecord = {
        client_secret_hash: clientSecretHash,
        redirect_uris: redirectUris,
        token_endpoint_auth_method: authMethod,
        grant_types: ["authorization_code", "refresh_token"],
        scope: "mcp",
        client_name: clientName,
        issued_at: Math.floor(nowMs / 1000),
        client_kind: "managed",
        status: "active",
        created_by: createdBy,
        created_at_ms: nowMs,
      };
      await txn.put(CLIENT_PREFIX + clientId, clientRecord);
      created = true;
    });
    return created
      ? json({
          ok: true,
          client_id: clientId,
          client_name: clientName,
          redirect_uris: redirectUris,
          token_endpoint_auth_method: authMethod,
          grant_types: ["authorization_code", "refresh_token"],
          scope: "mcp",
          pkce_required: "S256",
          status: "active",
          created_at_ms: nowMs,
          created_by: createdBy,
        })
      : json({ ok: false, code: "oauth_client_exists" }, 409);
  }

  private async listManagedClients(request: Request): Promise<Response> {
    const body = await this.body(request);
    const includeRevoked = body?.include_revoked === true;
    const [clientRows, connectorRows, grantRows, accessRows, refreshRows] = await Promise.all([
      this.state.storage.list<OAuthClientRecord>({ prefix: CLIENT_PREFIX }),
      this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX }),
      this.state.storage.list<OAuthConnectorGrantRecord>({ prefix: GRANT_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
    ]);
    const nowSec = Math.floor(Date.now() / 1000);
    const activeConnectors = new Map<string, number>();
    const totalConnectors = new Map<string, number>();
    for (const raw of connectorRows.values()) {
      const conn = normalizeConnector(raw);
      if (!conn) continue;
      totalConnectors.set(conn.client_id, (totalConnectors.get(conn.client_id) ?? 0) + 1);
      if (conn.status === "active") {
        activeConnectors.set(conn.client_id, (activeConnectors.get(conn.client_id) ?? 0) + 1);
      }
    }
    const activeAccess = new Map<string, number>();
    const activeRefresh = new Map<string, number>();
    for (const tok of accessRows.values()) {
      if (Number.isFinite(tok.expires_at) && tok.expires_at > nowSec) {
        activeAccess.set(tok.client_id, (activeAccess.get(tok.client_id) ?? 0) + 1);
      }
    }
    for (const tok of refreshRows.values()) {
      if (Number.isFinite(tok.expires_at) && tok.expires_at > nowSec) {
        activeRefresh.set(tok.client_id, (activeRefresh.get(tok.client_id) ?? 0) + 1);
      }
    }
    const clients: Array<Record<string, unknown>> = [];
    for (const [key, raw] of clientRows) {
      const clientId = key.slice(CLIENT_PREFIX.length);
      const client = normalizeOAuthClient(raw);
      if (!client) continue;
      const grant = normalizeConnectorGrant(grantRows.get(GRANT_PREFIX + clientId));
      if (grant?.principal_type === "automation" || clientId.startsWith("svc_")) continue;
      const isManaged = client.client_kind === "managed" || clientId.startsWith("ocl_");
      if (!isManaged) continue;
      const status = client.status === "revoked" || grant?.status === "revoked" ? "revoked" : "active";
      if (!includeRevoked && status === "revoked") continue;
      clients.push({
        client_id: clientId,
        name: client.client_name ?? clientId,
        client_kind: "managed",
        status,
        token_endpoint_auth_method: client.token_endpoint_auth_method,
        grant_types: client.grant_types,
        scope: client.scope,
        pkce_required: "S256",
        redirect_uris: client.redirect_uris,
        created_at_ms: client.created_at_ms ?? client.issued_at * 1000,
        created_by: client.created_by ?? null,
        last_rotated_at_ms: client.last_rotated_at_ms ?? null,
        last_rotated_by: client.last_rotated_by ?? null,
        revoked_at_ms: client.revoked_at_ms ?? grant?.revoked_at_ms ?? null,
        revoked_by: client.revoked_by ?? grant?.revoked_by ?? null,
        active_connectors: activeConnectors.get(clientId) ?? 0,
        total_connectors: totalConnectors.get(clientId) ?? 0,
        active_access_tokens: activeAccess.get(clientId) ?? 0,
        active_refresh_tokens: activeRefresh.get(clientId) ?? 0,
      });
      if (clients.length >= 256) break;
    }
    clients.sort((a, b) => Number(b.created_at_ms ?? 0) - Number(a.created_at_ms ?? 0));
    return json({ ok: true, clients });
  }

  private async inspectManagedClient(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    if (!boundedString(clientId, 4096)) return json({ ok: false, code: "bad_request" }, 400);
    if (clientId.startsWith("svc_")) return json({ ok: false, code: "not_oauth_auth_code_client" }, 409);
    if (clientId.startsWith("http://") || clientId.startsWith("https://")) {
      return json({ ok: false, code: "unmanaged_cimd_client" }, 409);
    }
    const client = normalizeOAuthClient(await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + clientId));
    if (!client) return json({ ok: false, code: "oauth_client_not_found" }, 404);
    const grant = normalizeConnectorGrant(await this.state.storage.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId));
    if (grant?.principal_type === "automation") {
      return json({ ok: false, code: "not_oauth_auth_code_client" }, 409);
    }
    const [connectorRows, accessRows, refreshRows] = await Promise.all([
      this.state.storage.list<OAuthConnectorRecord>({ prefix: CONNECTOR_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
    ]);
    const nowSec = Math.floor(Date.now() / 1000);
    let activeAccess = 0;
    let activeRefresh = 0;
    for (const tok of accessRows.values()) {
      if (tok.client_id === clientId && Number.isFinite(tok.expires_at) && tok.expires_at > nowSec) activeAccess += 1;
    }
    for (const tok of refreshRows.values()) {
      if (tok.client_id === clientId && Number.isFinite(tok.expires_at) && tok.expires_at > nowSec) activeRefresh += 1;
    }
    const connectors: Array<Record<string, unknown>> = [];
    let activeConnectors = 0;
    for (const raw of connectorRows.values()) {
      const conn = normalizeConnector(raw);
      if (!conn || conn.client_id !== clientId) continue;
      if (conn.status === "active") activeConnectors += 1;
      const report = buildConnectorStageReport(conn, true);
      connectors.push({
        connector_id: conn.connector_id,
        status: conn.status,
        grant_generation: conn.grant_generation,
        platform_account: conn.platform_account ?? null,
        approved_at_ms: conn.approved_at_ms,
        approved_by: conn.approved_by,
        token_issue_count: conn.token_issue_count ?? 0,
        last_token_issued_at_ms: conn.last_token_issued_at_ms ?? null,
        last_used_at_ms: conn.last_used_at_ms ?? null,
        stages: report.stages,
        last_failure: conn.last_oauth_failure ?? null,
      });
    }
    connectors.sort((a, b) => Number(b.approved_at_ms ?? 0) - Number(a.approved_at_ms ?? 0));
    const clientKind = client.client_kind ?? (clientId.startsWith("ocl_") ? "managed" : "dcr");
    const status = client.status === "revoked" || grant?.status === "revoked" ? "revoked" : "active";
    return json({
      ok: true,
      client: {
        client_id: clientId,
        name: client.client_name ?? clientId,
        client_kind: clientKind,
        secret_rotatable: clientKind === "managed" && status === "active" && client.token_endpoint_auth_method !== "none",
        status,
        token_endpoint_auth_method: client.token_endpoint_auth_method,
        grant_types: client.grant_types,
        scope: client.scope,
        pkce_required: "S256",
        redirect_uris: client.redirect_uris,
        created_at_ms: client.created_at_ms ?? client.issued_at * 1000,
        created_by: client.created_by ?? null,
        last_rotated_at_ms: client.last_rotated_at_ms ?? null,
        last_rotated_by: client.last_rotated_by ?? null,
        revoked_at_ms: client.revoked_at_ms ?? grant?.revoked_at_ms ?? null,
        revoked_by: client.revoked_by ?? grant?.revoked_by ?? null,
        active_connectors: activeConnectors,
        total_connectors: connectors.length,
        active_access_tokens: activeAccess,
        active_refresh_tokens: activeRefresh,
      },
      connectors,
    });
  }

  private async rotateManagedClient(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const clientSecretHash = body?.client_secret_hash;
    const rotatedBy = body?.rotated_by;
    const nowMs = finiteEpoch(body?.now_ms) ? (body!.now_ms as number) : Date.now();
    if (!boundedString(clientId, 4096) || !boundedString(clientSecretHash, 256) || !boundedString(rotatedBy, 4096)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (clientId.startsWith("svc_")) return json({ ok: false, code: "not_oauth_auth_code_client" }, 409);
    if (clientId.startsWith("http://") || clientId.startsWith("https://")) {
      return json({ ok: false, code: "unmanaged_cimd_client" }, 409);
    }
    if (clientId.startsWith("dcr-")) return json({ ok: false, code: "unmanaged_dcr_client" }, 409);
    const outcome: {
      code: "rotated" | "not_found" | "not_managed" | "revoked" | "public_client";
      clientName: string | null;
      authMethod: string | null;
    } = { code: "not_found", clientName: null, authMethod: null };
    await this.state.storage.transaction(async (txn) => {
      const client = normalizeOAuthClient(await txn.get<OAuthClientRecord>(CLIENT_PREFIX + clientId));
      if (!client) return;
      const grant = normalizeConnectorGrant(await txn.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId));
      if (grant?.principal_type === "automation") {
        outcome.code = "not_managed";
        return;
      }
      if (client.client_kind !== "managed" && !clientId.startsWith("ocl_")) {
        outcome.code = "not_managed";
        return;
      }
      if (client.status === "revoked" || grant?.status === "revoked") {
        outcome.code = "revoked";
        return;
      }
      if (client.token_endpoint_auth_method === "none") {
        outcome.code = "public_client";
        return;
      }
      await txn.put(CLIENT_PREFIX + clientId, {
        ...client,
        client_kind: "managed",
        status: "active",
        client_secret_hash: clientSecretHash,
        last_rotated_at_ms: nowMs,
        last_rotated_by: rotatedBy,
      } satisfies OAuthClientRecord);
      outcome.clientName = client.client_name ?? clientId;
      outcome.authMethod = client.token_endpoint_auth_method;
      outcome.code = "rotated";
    });
    if (outcome.code === "rotated") {
      return json({
        ok: true,
        client_id: clientId,
        name: outcome.clientName,
        token_endpoint_auth_method: outcome.authMethod,
        rotated_at_ms: nowMs,
      });
    }
    if (outcome.code === "revoked") return json({ ok: false, code: "oauth_client_revoked" }, 409);
    if (outcome.code === "public_client") return json({ ok: false, code: "public_client_has_no_secret" }, 409);
    if (outcome.code === "not_managed") return json({ ok: false, code: "unmanaged_dcr_client" }, 409);
    return json({ ok: false, code: "oauth_client_not_found" }, 404);
  }

  private async revokeManagedClient(request: Request): Promise<Response> {
    const body = await this.body(request);
    const clientId = body?.client_id;
    const revokedBy = body?.revoked_by;
    const nowMs = finiteEpoch(body?.now_ms) ? (body!.now_ms as number) : Date.now();
    if (!boundedString(clientId, 4096) || !boundedString(revokedBy, 4096)) {
      return json({ ok: false, code: "bad_request" }, 400);
    }
    if (clientId.startsWith("svc_")) return json({ ok: false, code: "not_oauth_auth_code_client" }, 409);
    if (clientId.startsWith("http://") || clientId.startsWith("https://")) {
      return json({ ok: false, code: "unmanaged_cimd_client" }, 409);
    }
    const existing = normalizeOAuthClient(await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + clientId));
    if (!existing) return json({ ok: false, code: "oauth_client_not_found" }, 404);
    const alreadyRevoked = existing.status === "revoked";
    await this.state.storage.put(CLIENT_PREFIX + clientId, {
      ...existing,
      status: "revoked",
      revoked_at_ms: existing.revoked_at_ms ?? nowMs,
      revoked_by: existing.revoked_by ?? revokedBy,
    } satisfies OAuthClientRecord);

    const [approvals, codes] = await Promise.all([
      this.state.storage.list<OAuthApprovalRecord>({ prefix: APPROVAL_PREFIX }),
      this.state.storage.list<OAuthCodeRecord>({ prefix: CODE_PREFIX }),
    ]);
    const extraDeletes: string[] = [];
    for (const [k, raw] of approvals) {
      if (record(raw) && raw.client_id === clientId) extraDeletes.push(k);
    }
    for (const [k, raw] of codes) {
      if (record(raw) && raw.client_id === clientId) extraDeletes.push(k);
    }
    if (extraDeletes.length > 0) await this.state.storage.delete(extraDeletes);

    const cascadeResp = await this.revokeClientConnectors(new Request("https://oauth.internal/internal/oauth/connector/revoke-client", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ client_id: clientId, revoked_by: revokedBy, now_ms: nowMs }),
    }));
    const cascade = (await cascadeResp.json().catch(() => ({}))) as Record<string, unknown>;
    return json({
      ok: true,
      client_id: clientId,
      already_revoked: alreadyRevoked,
      revoked_connectors: Number(cascade.revoked_connectors ?? 0),
      deleted_tokens: Number(cascade.deleted_tokens ?? 0),
      revoked_at_ms: existing.revoked_at_ms ?? nowMs,
    });
  }

  private async inspectConnectorOrApproval(request: Request): Promise<Response> {
    const body = await this.body(request);
    const rawTarget =
      typeof body?.target_id === "string"
        ? body.target_id
        : typeof body?.connector_id === "string"
          ? body.connector_id
          : typeof body?.request_id === "string"
            ? body.request_id
            : "";
    const targetId = rawTarget.trim();
    const nowMs = finiteEpoch(body?.now_ms) ? (body!.now_ms as number) : Date.now();
    if (!boundedString(targetId, 256)) return json({ ok: false, code: "bad_request" }, 400);

    let connector = targetId.startsWith("conn_")
      ? normalizeConnector(await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + targetId))
      : null;
    let approval: OAuthApprovalRecord | null = null;
    let matchedRequestId: string | null = null;

    if (!connector) {
      const rawApproval = await this.state.storage.get<OAuthApprovalRecord>(APPROVAL_PREFIX + targetId);
      if (rawApproval && rawApproval.expires_at_ms > nowMs) {
        approval = rawApproval;
        matchedRequestId = targetId;
        if (rawApproval.connector_id) {
          connector = normalizeConnector(
            await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + rawApproval.connector_id),
          );
        }
      } else if (rawApproval && rawApproval.connector_id) {
        // Even if the 10-minute approval page expired, follow to the Connector if retained for diagnostics or active use.
        matchedRequestId = targetId;
        connector = normalizeConnector(
          await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + rawApproval.connector_id),
        );
      }
    }

    if (!connector && !approval) {
      return json({
        ok: false,
        code: targetId.startsWith("conn_") ? "connector_not_found" : "connector_approval_not_found",
      }, 404);
    }

    const clientId = connector?.client_id ?? approval!.client_id;
    const client = normalizeOAuthClient(await this.state.storage.get<OAuthClientRecord>(CLIENT_PREFIX + clientId));
    const clientExists = Boolean(client) || clientId.startsWith("https://");

    if (!connector && approval) {
      return json({
        ok: true,
        kind: "approval_request",
        request_id: matchedRequestId,
        connector_id: approval.connector_id ?? null,
        client_id: approval.client_id,
        client_name: client?.client_name ?? null,
        token_endpoint_auth_method: client?.token_endpoint_auth_method ?? null,
        redirect_uri: approval.redirect_uri,
        resource: approval.resource,
        scope: approval.scope,
        status: approval.status,
        expires_at_ms: approval.expires_at_ms,
        stages: {
          client_registered: clientExists ? "observed" : "not_observed",
          approval_pending: "observed",
          approved: approval.status === "approved" ? "observed" : "not_observed",
          authorization_code_issued: "not_observed",
          token_exchange_received: "not_observed",
          token_issued: "not_observed",
          mcp_initialized: "not_observed",
          first_tool_call: "not_observed",
        },
        last_failure: null,
        recommended_next_action:
          approval.status === "pending"
            ? 'Approve this request on an enrolled workstation: herdr-mcp connector approve ' + matchedRequestId
            : approval.status === "locked"
              ? "Approval request is locked after repeated invalid 6-digit codes; initiate a fresh Verify attempt."
              : null,
      });
    }

    const resolved = connector!;
    const [accessRows, refreshRows] = await Promise.all([
      this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
      this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
    ]);
    const nowSec = Math.floor(nowMs / 1000);
    let activeAccess = 0;
    let activeRefresh = 0;
    for (const tok of accessRows.values()) {
      if (tok.connector_id === resolved.connector_id && Number.isFinite(tok.expires_at) && tok.expires_at > nowSec) {
        activeAccess += 1;
      }
    }
    for (const tok of refreshRows.values()) {
      if (tok.connector_id === resolved.connector_id && Number.isFinite(tok.expires_at) && tok.expires_at > nowSec) {
        activeRefresh += 1;
      }
    }
    const stageReport = buildConnectorStageReport(resolved, clientExists);
    return json({
      ok: true,
      kind: "connector",
      connector_id: resolved.connector_id,
      request_id: resolved.request_id ?? matchedRequestId ?? null,
      ...(approval ? { expires_at_ms: approval.expires_at_ms } : {}),
      client_id: resolved.client_id,
      client_name: client?.client_name ?? null,
      connector_name: connectorDisplayName(resolved, client),
      platform_account: resolved.platform_account ?? null,
      token_endpoint_auth_method: client?.token_endpoint_auth_method ?? null,
      redirect_uri: resolved.redirect_uri,
      resource: resolved.resource,
      scope: resolved.scope,
      status: resolved.status,
      grant_generation: resolved.grant_generation,
      approved_at_ms: resolved.approved_at_ms,
      approved_by: resolved.approved_by,
      token_issue_count: resolved.token_issue_count ?? 0,
      active_access_tokens: activeAccess,
      active_refresh_tokens: activeRefresh,
      last_token_issued_at_ms: resolved.last_token_issued_at_ms ?? null,
      last_used_at_ms: resolved.last_used_at_ms ?? null,
      revoked_at_ms: resolved.revoked_at_ms ?? null,
      revoked_by: resolved.revoked_by ?? null,
      stages: stageReport.stages,
      stage_timestamps: stageReport.stage_timestamps,
      last_failure: resolved.last_oauth_failure ?? null,
      recommended_next_action: stageReport.recommended_next_action,
    });
  }

  private async ensureSigningKey(): Promise<SigningKeyRecord> {
    if (this.signingKeyPromise) return this.signingKeyPromise;
    this.signingKeyPromise = (async () => {
      const existing = await this.state.storage.get<SigningKeyRecord>(SIGNING_KEY);
      if (existing?.kid && existing.private_jwk && existing.public_jwk) return existing;
      const pair = await crypto.subtle.generateKey(
        {
          name: "RSASSA-PKCS1-v1_5",
          modulusLength: 2048,
          publicExponent: new Uint8Array([1, 0, 1]),
          hash: "SHA-256",
        },
        true,
        ["sign", "verify"],
      ) as CryptoKeyPair;
      const kid = randomBase64UrlToken().slice(0, 22);
      const privateJwk = await crypto.subtle.exportKey("jwk", pair.privateKey) as JsonWebKey;
      const publicJwk = await crypto.subtle.exportKey("jwk", pair.publicKey) as JsonWebKey;
      const decorate = (jwk: JsonWebKey): StoredJwk => ({ ...jwk, kid, alg: "RS256", use: "sig" } as StoredJwk);
      const record: SigningKeyRecord = {
        kid,
        private_jwk: decorate(privateJwk),
        public_jwk: decorate(publicJwk),
        created_at: Math.floor(Date.now() / 1000),
      };
      await this.state.storage.put(SIGNING_KEY, record);
      return record;
    })();
    try {
      return await this.signingKeyPromise;
    } catch (error) {
      this.signingKeyPromise = undefined;
      throw error;
    }
  }

  private async signingPublicKey(): Promise<Response> {
    const key = await this.ensureSigningKey();
    return json({ ok: true, kid: key.kid, public_jwk: key.public_jwk, created_at: key.created_at });
  }

  private async verifiedControlGrantSnapshot(
    clientId: string,
    connectorId: string | undefined,
    grantGeneration: number | undefined,
  ): Promise<{
    webchat_control: Array<{ device_id: string; endpoint_ref: string; provider: string; account_ref: string }>;
    page_assist: Array<{ device_id: string; endpoint_ref: string }>;
  }> {
    if (!connectorId || !grantGeneration) return { webchat_control: [], page_assist: [] };
    const grant = normalizeConnectorGrant(
      await this.state.storage.get<OAuthConnectorGrantRecord>(GRANT_PREFIX + clientId),
    );
    if (!grant || grant.status !== "active") return { webchat_control: [], page_assist: [] };
    return {
      webchat_control: (grant.webchat_control ?? [])
        .filter((item) => item.connector_id === connectorId && item.grant_generation === grantGeneration)
        .map((item) => ({
          device_id: item.device_id,
          endpoint_ref: item.endpoint_ref,
          provider: item.provider,
          account_ref: item.account_ref,
        })),
      page_assist: (grant.page_assist ?? [])
        .filter((item) => item.connector_id === connectorId && item.grant_generation === grantGeneration)
        .map((item) => ({ device_id: item.device_id, endpoint_ref: item.endpoint_ref })),
    };
  }

  private async verifyAccess(request: Request): Promise<Response> {
    const body = await this.body(request);
    const token = body?.token;
    const nowSec = finiteEpoch(body?.now_sec) ? body!.now_sec as number : Math.floor(Date.now() / 1000);
    const mcpStage =
      body?.mcp_stage === "mcp_initialized" || body?.mcp_stage === "first_tool_call"
        ? body.mcp_stage
        : undefined;
    if (!boundedString(token, 16384)) return json({ ok: false, code: "bad_request" }, 400);
    const issuer = this.env.OAUTH_ISSUER?.replace(/\/+$/, "");
    if (!issuer) return json({ ok: false, code: "oauth_not_configured" }, 503);

    if (token.includes(".")) {
      let publicKey: CryptoKey | undefined;
      const legacyIssuer = this.env.OAUTH_LEGACY_ISSUER?.replace(/\/+$/, "");
      const issuers = [issuer, legacyIssuer]
        .filter((value): value is string => Boolean(value))
        .filter((value, index, values) => values.indexOf(value) === index);
      try {
        const signing = await this.ensureSigningKey();
        publicKey = await crypto.subtle.importKey(
          "jwk",
          signing.public_jwk,
          { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
          false,
          ["verify"],
        );
      } catch {
        // A missing/undecodable signing key must still fall through to opaque
        // compatibility state below rather than failing the whole request.
        publicKey = undefined;
      }
      for (const candidate of issuers) {
        if (!publicKey) break;
        try {
          const verifier = createRs256AccessTokenVerifier(createOAuthIdentity(candidate), publicKey);
          const verdict = await verifier.verify(token, nowSec);
          if (!verdict.ok) continue;
          if (!verdict.clientId) return json({ ok: false, code: "invalid_token" }, 401);
          if (verdict.principalType === "automation") {
            if (!(await this.automationAllowsAccess(verdict.clientId, verdict.deviceId))) {
              return json({ ok: false, code: "invalid_token" }, 401);
            }
          } else if (!(await this.connectorAllowsAccess(verdict.clientId, verdict.connectorId, verdict.grantGeneration, nowSec * 1000, mcpStage))) {
            return json({ ok: false, code: "invalid_token" }, 401);
          }
          const controls = verdict.principalType === "automation"
            ? { webchat_control: [], page_assist: [] }
            : await this.verifiedControlGrantSnapshot(verdict.clientId, verdict.connectorId, verdict.grantGeneration);
          return json({
            ok: true,
            client_id: verdict.clientId,
            connector_id: verdict.connectorId ?? null,
            grant_generation: verdict.grantGeneration ?? null,
            principal_type: verdict.principalType ?? null,
            device_id: verdict.deviceId ?? null,
            ...(await this.connectorAccessSummary(verdict.connectorId)),
            ...controls,
            source: candidate === issuer ? "edge_jwt" : "edge_jwt_legacy_issuer",
          });
        } catch {
          // Try the next exact issuer, then opaque compatibility state.
        }
      }
    }

    const hash = await hashOpaqueToken(token);
    const key = ACCESS_PREFIX + hash;
    const legacy = await this.state.storage.get<OAuthTokenRecord>(key);
    if (!legacy) return json({ ok: false, code: "invalid_token" }, 401);
    if (legacy.expires_at <= nowSec) {
      await this.state.storage.delete(key);
      return json({ ok: false, code: "invalid_token" }, 401);
    }
    if (!(await this.connectorAllowsAccess(legacy.client_id, legacy.connector_id, legacy.grant_generation, nowSec * 1000, mcpStage))) {
      return json({ ok: false, code: "invalid_token" }, 401);
    }
    const controls = await this.verifiedControlGrantSnapshot(legacy.client_id, legacy.connector_id, legacy.grant_generation);
    return json({
      ok: true,
      client_id: legacy.client_id,
      connector_id: legacy.connector_id ?? null,
      grant_generation: legacy.grant_generation ?? null,
      ...(await this.connectorAccessSummary(legacy.connector_id)),
      ...controls,
      source: "opaque",
    });
  }

  private async connectorAccessSummary(connectorId: string | undefined): Promise<{
    platform_account: string | null;
    mcp_initialized: boolean;
    first_tool_call: boolean;
  }> {
    if (!connectorId) {
      return { platform_account: null, mcp_initialized: false, first_tool_call: false };
    }
    const connector = normalizeConnector(
      await this.state.storage.get<OAuthConnectorRecord>(CONNECTOR_PREFIX + connectorId),
    );
    return {
      platform_account: connector?.platform_account ?? null,
      mcp_initialized: Boolean(connector?.mcp_initialized_at_ms),
      first_tool_call: Boolean(connector?.first_tool_call_at_ms),
    };
  }

  private async revokePresentedToken(request: Request): Promise<Response> {
    const body = await this.body(request);
    const token = body?.token;
    const clientId = body?.client_id;
    const revokedBy = body?.revoked_by;
    const nowMs = finiteEpoch(body?.now_ms) ? body!.now_ms as number : Date.now();
    const nowSec = Math.floor(nowMs / 1000);
    if (
      !boundedString(token, 16384) ||
      !boundedString(clientId, 4096) ||
      !boundedString(revokedBy, 4096)
    ) return json({ ok: false, code: "bad_request" }, 400);

    let ownerClientId: string | undefined;
    let connectorId: string | undefined;
    let opaqueKey: string | undefined;

    if (token.includes(".")) {
      const verified = await this.verifyAccess(new Request("https://oauth.internal/internal/oauth/access/verify", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ token, now_sec: nowSec }),
      }));
      if (verified.ok) {
        const data = await verified.json() as { client_id?: unknown; connector_id?: unknown };
        if (boundedString(data.client_id, 4096)) ownerClientId = data.client_id;
        if (typeof data.connector_id === "string" && /^conn_[A-Za-z0-9_-]{8,128}$/.test(data.connector_id)) {
          connectorId = data.connector_id;
        }
      }
    } else {
      const hash = await hashOpaqueToken(token);
      for (const prefix of [REFRESH_PREFIX, ACCESS_PREFIX]) {
        const key = prefix + hash;
        const record = await this.state.storage.get<OAuthTokenRecord>(key);
        if (!record) continue;
        if (record.expires_at <= nowSec) {
          await this.state.storage.delete(key);
          continue;
        }
        ownerClientId = record.client_id;
        connectorId = record.connector_id;
        opaqueKey = key;
        break;
      }
    }

    // RFC 7009: unknown tokens and tokens owned by another client are
    // intentionally indistinguishable from successful revocation.
    if (!ownerClientId || (typeof clientId === "string" && ownerClientId !== clientId)) {
      return json({ ok: true, revoked: false });
    }

    if (connectorId) {
      const revoked = await this.revokeConnector(new Request("https://oauth.internal/internal/oauth/connector/revoke", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ connector_id: connectorId, revoked_by: revokedBy, now_ms: nowMs }),
      }));
      return json({ ok: true, revoked: revoked.ok });
    }

    // Pre-v0.4.6 credentials have no connector identity. Revoke only the
    // presented opaque credential; never infer a client-wide kill switch.
    if (opaqueKey) await this.state.storage.delete(opaqueKey);
    return json({ ok: true, revoked: Boolean(opaqueKey) });
  }

  private parseIssueInput(body: Record<string, unknown> | null): ParsedIssuePairInput | null {
    if (!body || !boundedString(body.client_id, 4096) || !boundedString(body.resource, 4096)) return null;
    const nowSec = finiteEpoch(body.now_sec) ? body.now_sec as number : Math.floor(Date.now() / 1000);
    const accessTtl = finiteEpoch(body.access_ttl_sec) ? body.access_ttl_sec as number : 86400;
    const refreshTtl = finiteEpoch(body.refresh_ttl_sec) ? body.refresh_ttl_sec as number : 2592000;
    if (accessTtl < 60 || accessTtl > 7 * 86400 || refreshTtl < 300 || refreshTtl > 90 * 86400) return null;
    const connectorId = typeof body.connector_id === "string" && /^conn_[A-Za-z0-9_-]{8,128}$/.test(body.connector_id)
      ? body.connector_id
      : undefined;
    const grantGeneration = Number.isSafeInteger(body.grant_generation) && (body.grant_generation as number) > 0
      ? body.grant_generation as number
      : undefined;
    if ((connectorId === undefined) !== (grantGeneration === undefined)) return null;
    return {
      client_id: body.client_id,
      ...(connectorId ? { connector_id: connectorId, grant_generation: grantGeneration } : {}),
      resource: body.resource,
      now_sec: nowSec,
      access_ttl_sec: accessTtl,
      refresh_ttl_sec: refreshTtl,
    };
  }

  private async createPair(input: ParsedIssuePairInput): Promise<Record<string, unknown>> {
    const key = await this.ensureSigningKey();
    const privateKey = await crypto.subtle.importKey(
      "jwk",
      key.private_jwk,
      { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
      false,
      ["sign"],
    );
    const issuer = this.env.OAUTH_ISSUER?.replace(/\/+$/, "");
    if (!issuer) throw new Error("oauth-store: OAUTH_ISSUER is required for token issuance");
    const accessToken = await issueRs256AccessJwt(
      privateKey,
      issuer,
      input.resource,
      input.client_id,
      input.access_ttl_sec,
      {
        nowSec: input.now_sec,
        additionalClaims: {
          key_id: key.kid,
          ...(input.connector_id
            ? { connector_id: input.connector_id, grant_generation: input.grant_generation }
            : {}),
        },
      },
    );
    const refreshToken = randomBase64UrlToken();
    const refreshHash = await hashOpaqueToken(refreshToken);
    const refreshRecord: OAuthTokenRecord = {
      client_id: input.client_id,
      ...(input.connector_id
        ? { connector_id: input.connector_id, grant_generation: input.grant_generation }
        : {}),
      resource: input.resource,
      scope: "mcp",
      expires_at: input.now_sec + input.refresh_ttl_sec,
    };
    await this.state.storage.put(REFRESH_PREFIX + refreshHash, refreshRecord);
    await this.recordConnectorTokenIssue(input.connector_id, input.grant_generation, input.now_sec * 1000);
    return {
      access_token: accessToken,
      token_type: "Bearer",
      expires_in: input.access_ttl_sec,
      refresh_token: refreshToken,
      scope: "mcp",
      key_id: key.kid,
    };
  }

  private async issuePair(request: Request): Promise<Response> {
    const input = this.parseIssueInput(await this.body(request));
    if (!input) return json({ ok: false, code: "bad_request" }, 400);
    if (!(await this.connectorAllowsAccess(input.client_id, input.connector_id, input.grant_generation))) {
      return json({ ok: false, code: "invalid_grant" }, 400);
    }
    if (input.connector_id) {
      const [refreshRows, accessRows] = await Promise.all([
        this.state.storage.list<OAuthTokenRecord>({ prefix: REFRESH_PREFIX }),
        this.state.storage.list<OAuthTokenRecord>({ prefix: ACCESS_PREFIX }),
      ]);
      const deletes: string[] = [];
      for (const [key, token] of refreshRows) {
        if (token.connector_id === input.connector_id) {
          deletes.push(key);
        }
      }
      for (const [key, token] of accessRows) {
        if (token.connector_id === input.connector_id) {
          deletes.push(key);
        }
      }
      if (deletes.length > 0) {
        await Promise.all(deletes.map((key) => this.state.storage.delete(key)));
      }
    }
    return json({ ok: true, token: await this.createPair(input) });
  }

  private async exchangeRefresh(request: Request): Promise<Response> {
    const body = await this.body(request);
    const hash = body?.hash;
    const input = this.parseIssueInput(body);
    if (!boundedString(hash, 4096) || !input) return json({ ok: false, code: "bad_request" }, 400);
    const key = REFRESH_PREFIX + hash;
    const legacyResource = boundedString(body?.legacy_resource, 4096)
      ? body!.legacy_resource as string
      : undefined;
    let previous: OAuthTokenRecord | undefined;
    let accepted = false;
    await this.state.storage.transaction(async (txn) => {
      previous = await txn.get<OAuthTokenRecord>(key);
      if (!previous) return;
      if (previous.expires_at <= input.now_sec) {
        await txn.delete(key);
        return;
      }
      if (previous.client_id !== input.client_id) {
        await txn.delete(key);
        return;
      }
      // A legacy alias may rotate only a refresh record bound to that exact
      // legacy resource; without an alias the record must match exactly.
      const resourceMatches = legacyResource !== undefined
        ? previous.resource === legacyResource
        : previous.resource === input.resource;
      if (!resourceMatches) {
        // Do not burn a valid refresh token merely because the caller supplied
        // an unrelated resource. This is required for safe issuer migration.
        return;
      }
      await txn.delete(key);
      accepted = true;
    });
    if (!previous || !accepted) return json({ ok: false, code: "invalid_grant" }, 400);
    if (!(await this.connectorAllowsAccess(previous.client_id, previous.connector_id, previous.grant_generation))) {
      return json({ ok: false, code: "invalid_grant" }, 400);
    }
    return json({
      ok: true,
      token: await this.createPair({
        ...input,
        ...(previous.connector_id
          ? { connector_id: previous.connector_id, grant_generation: previous.grant_generation }
          : {}),
      }),
    });
  }

  /**
   * Adopt a production RS256 signing key pair through the authenticated,
   * bounded import path. Validation happens fully before any store mutation.
   * Errors are generic and never expose kid/JWK fields/PEM/exception text.
   */
  private async importSigningKey(
    raw: unknown,
    overwrite: boolean,
    nowSec: number,
  ): Promise<{ ok: true; imported: number; skipped: number } | { ok: false }> {
    if (!record(raw)) return { ok: false };
    const kid = raw.kid;
    const privateJwk = raw.private_jwk;
    const publicJwk = raw.public_jwk;
    const created = finiteEpoch(raw.created_at) ? raw.created_at as number : nowSec;
    if (!boundedString(kid, 256) || !record(privateJwk) || !record(publicJwk)) return { ok: false };

    // Reject any JWK fields that would make this unsafe to store (we never
    // want a public key leaking a private key's presence). The store keeps
    // the private JWK internally but never returns it.
    const validRsa = (j: Record<string, unknown>, wantPrivate: boolean): boolean => {
      if (j.kty !== "RSA") return false;
      if (typeof j.n !== "string" || j.n.length === 0 || j.n.length > 1024) return false;
      if (typeof j.e !== "string" || j.e.length === 0 || j.e.length > 64) return false;
      if (j.alg !== undefined && j.alg !== "RS256") return false;
      if (j.use !== undefined && j.use !== "sig") return false;
      if (wantPrivate) {
        if (typeof j.d !== "string" || j.d.length === 0) return false;
      } else {
        if (j.d !== undefined) return false; // public key must not carry d
      }
      return true;
    };
    if (!validRsa(privateJwk, true) || !validRsa(publicJwk, false)) return { ok: false };

    // Public/private n and e must match.
    if (privateJwk.n !== publicJwk.n || privateJwk.e !== publicJwk.e) return { ok: false };

    // Verify the pair actually works: import, sign a non-secret probe, verify.
    try {
      const privateKey = await crypto.subtle.importKey(
        "jwk",
        privateJwk as unknown as JsonWebKey,
        { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
        false,
        ["sign"],
      );
      const publicKey = await crypto.subtle.importKey(
        "jwk",
        publicJwk as unknown as JsonWebKey,
        { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
        false,
        ["verify"],
      );
      const signature = new Uint8Array(
        await crypto.subtle.sign("RSASSA-PKCS1-v1_5", privateKey, SIGNING_PROBE),
      );
      const valid = await crypto.subtle.verify("RSASSA-PKCS1-v1_5", publicKey, signature, SIGNING_PROBE);
      if (!valid) return { ok: false };
    } catch {
      return { ok: false };
    }

    // Existing key and overwrite not requested → skip (preserve continuity).
    if (!overwrite) {
      const existing = await this.state.storage.get<SigningKeyRecord>(SIGNING_KEY);
      if (existing?.kid && existing.private_jwk && existing.public_jwk) {
        return { ok: true, imported: 0, skipped: 1 };
      }
    }

    const localRecord: SigningKeyRecord = {
      kid,
      private_jwk: privateJwk as unknown as StoredJwk,
      public_jwk: publicJwk as unknown as StoredJwk,
      created_at: created,
    };
    await this.state.storage.put(SIGNING_KEY, localRecord);
    // Drop any cached in-memory signing key so ensureSigningKey() re-reads the
    // newly adopted pair on the next issuance/rotation.
    this.signingKeyPromise = undefined;
    return { ok: true, imported: 1, skipped: 0 };
  }

  private async importState(request: Request): Promise<Response> {
    const parsed = await boundedJson(request);
    if (!parsed.ok) return json({ ok: false, code: parsed.status === 413 ? "payload_too_large" : "bad_request" }, parsed.status);
    if (!record(parsed.value)) return json({ ok: false, code: "bad_request" }, 400);
    const body = parsed.value as ImportBody;
    const nowSec = finiteEpoch(body.now_sec) ? body.now_sec! : Math.floor(Date.now() / 1000);
    const overwrite = body.overwrite === true;
    const maps = [body.clients ?? {}, body.tokens ?? {}, body.refresh ?? {}];
    if (!maps.every(record)) return json({ ok: false, code: "bad_request" }, 400);
    const total = maps.reduce((sum, map) => sum + Object.keys(map).length, 0)
      + (body.signing_key !== undefined ? 1 : 0);
    if (total > MAX_IMPORT_RECORDS) return json({ ok: false, code: "too_many_records" }, 413);

    const result = {
      clients: { imported: 0, skipped: 0, invalid: 0 },
      tokens: { imported: 0, skipped: 0, invalid: 0 },
      refresh: { imported: 0, skipped: 0, invalid: 0 },
      signing_key: { imported: 0, skipped: 0 },
    };

    // Adopt a production RS256 signing key pair BEFORE mutating any other
    // state so an invalid pair never leaves partially-imported records behind.
    if (body.signing_key !== undefined) {
      const signing = await this.importSigningKey(body.signing_key, overwrite, nowSec);
      if (!signing.ok) return json({ ok: false, code: "invalid_signing_key" }, 400);
      result.signing_key = { imported: signing.imported, skipped: signing.skipped };
    }

    const stage = async (
      input: Record<string, unknown>,
      prefix: string,
      kind: "clients" | "tokens" | "refresh",
    ): Promise<void> => {
      for (const [rawKey, rawValue] of Object.entries(input)) {
        if (!validMapKey(rawKey)) {
          result[kind].invalid += 1;
          continue;
        }
        const normalized = kind === "clients"
          ? normalizeOAuthClient(rawValue)
          : normalizeOAuthToken(rawValue, nowSec);
        if (!normalized) {
          result[kind].invalid += 1;
          continue;
        }
        const key = prefix + rawKey;
        if (!overwrite) {
          const existing = await this.state.storage.get(key);
          if (existing !== undefined) {
            result[kind].skipped += 1;
            continue;
          }
        }
        await this.state.storage.put(key, normalized);
        result[kind].imported += 1;
      }
    };

    await stage(body.clients ?? {}, CLIENT_PREFIX, "clients");
    await stage(body.tokens ?? {}, ACCESS_PREFIX, "tokens");
    await stage(body.refresh ?? {}, REFRESH_PREFIX, "refresh");
    return json({ ok: true, overwrite, total, result });
  }

  private async stats(): Promise<Response> {
    const [clients, access, refresh, codes, approvals, grants] = await Promise.all([
      this.state.storage.list({ prefix: CLIENT_PREFIX }),
      this.state.storage.list({ prefix: ACCESS_PREFIX }),
      this.state.storage.list({ prefix: REFRESH_PREFIX }),
      this.state.storage.list({ prefix: CODE_PREFIX }),
      this.state.storage.list({ prefix: APPROVAL_PREFIX }),
      this.state.storage.list({ prefix: GRANT_PREFIX }),
    ]);
    return json({
      ok: true,
      clients: clients.size,
      access: access.size,
      refresh: refresh.size,
      codes: codes.size,
      approvals: approvals.size,
      grants: grants.size,
    });
  }
}
