/**
 * oauth-public.ts — public OAuth HTTP compatibility handler (Phase 4).
 *
 * This module turns the EXTERNAL HTTP behavior of `src/oauth.ts` (RFC 8414 /
 * RFC 9728 discovery, RFC 7591 DCR, authorization-code + PKCE, rotating
 * refresh, ChatGPT CIMD private_key_jwt) into a single, self-contained
 * Cloudflare-Worker-callable handler:
 *
 *     const response = await handleOAuthPublic(request, options);
 *     if (response) return response;   // owned by this handler
 *     // else: falls through to index.ts routing
 *
 * Design boundaries:
 *  - NO secondary state. All OAuth state (clients, authorization codes,
 *    refresh tokens, signing key) lives in the existing `OAUTH_STORE_DO`
 *    Durable Object, reached exclusively through its internal HTTP API via
 *    the injected `OAuthPublicStore` adapter `createOAuthPublicStore(stub)`.
 *  - Access tokens are issued by the DO (`/internal/oauth/token/issue`) as
 *    RS256 JWTs aud=resource, mirroring `src/oauth.ts` `issueTokens`.
 *  - Refresh rotation uses the DO's atomic `/internal/oauth/refresh/exchange`
 *    (consume + ownership check + new issue), never a fiddly two-step.
 *  - Generic public-client CIMD metadata and ChatGPT private_key_jwt JWKS are
 *    fetched through the injected `fetchFn`; PKCE and assertion verification
 *    use `oauth-token-crypto.ts` (zero-dep Web Crypto).
 *  - No filesystem, no process env, no jose, no node:crypto — runs
 *    identically under Node tests and the Workers runtime.
 *
 * Route set and error strings mirror `src/oauth.ts` as closely as a durable
 * store allows. Unavoidable differences (reported):
 *  - Authorization codes are stored/consumed under `hashOpaqueToken(code)` in
 *    the DO instead of raw strings in a process-memory map.
 *  - Refresh-token failures (missing / expired / wrong client / wrong
 *    resource) collapse to the DO's generic `invalid_grant` — the atomic
 *    exchange does not distinguish them the way the in-memory handler did.
 *  - Explicit body/query/param bounds add 413/400 behavior that the older
 *    Express handler (10 MB body limit, no query cap) did not enforce.
 *  - The DO returns an internal `key_id` on issued token pairs; it is
 *    stripped so the public payload matches the old HTTP response exactly.
 */

import {
  OAUTH_SCOPE,
  hashOAuthApprovalCode,
  hashOpaqueToken,
  mcpServerCardMetadata,
  normalizeResource,
  oauthEdgeMetadata,
  protectedResourceEdgeMetadata,
  type OAuthEdgeIdentity,
} from "./oauth-edge.js";
import {
  isChatgptOAuthClientId,
  randomBase64UrlToken,
  verifyChatgptPrivateKeyJwt,
  verifyPkceS256,
} from "./oauth-token-crypto.js";
import type {
  OAuthApprovalRecord,
  OAuthClientRecord,
  OAuthCodeRecord,
  OAuthConnectorRecord,
  OAuthConnectorGrantRecord,
  OAuthFailureReason,
} from "./oauth-store-do.js";
import { MCP_SERVER_VERSION } from "./version.js";

// ---------------------------------------------------------------------------
// Options / dependency types
// ---------------------------------------------------------------------------

/** A minimal durable-object stub: anything exposing `.fetch(Request)` works. */
export interface DoStub {
  fetch(request: Request): Promise<Response>;
}

/** Result of consuming a one-use authorization code from the DO. */
export type ConsumeCodeResult =
  | { ok: true; record: OAuthCodeRecord }
  | { ok: false; code: "not_found" | "expired" };

export type ConsumeApprovalResult =
  | { ok: true; record: OAuthApprovalRecord }
  | { ok: false; code: "not_found" | "expired" | "pending" | "locked" | "invalid_resume" };

export type ApproveApprovalResult =
  | { ok: true; record: OAuthApprovalRecord }
  | { ok: false; code: "not_found" | "expired" | "invalid_code" | "locked" };

export type PutClientResult =
  | { ok: true }
  | { ok: false; code: string; status: number };

export type PutApprovalResult =
  | { ok: true }
  | { ok: false; code: string; status: number; existing_request_id?: string; expires_at_ms?: number };

/** Public token response — identical shape to src/oauth.ts `issueTokens`. */
export interface IssuedTokenPair {
  access_token: string;
  token_type: string;
  expires_in: number;
  refresh_token: string;
  scope: string;
}

export interface IssuedAccessToken {
  access_token: string;
  token_type: string;
  expires_in: number;
  scope: string;
}

export interface TokenIssueInput {
  client_id: string;
  connector_id?: string;
  grant_generation?: number;
  resource: string;
  now_sec: number;
  access_ttl_sec: number;
  refresh_ttl_sec: number;
}

export type RefreshExchangeInput = TokenIssueInput & {
  hash: string;
  /** Exact old protected resource accepted once for custom-domain migration. */
  legacy_resource?: string;
};

/**
 * The full store surface this handler needs. Backed by `createOAuthPublicStore`
 * in production; tests may inject their own in-memory implementation, but the
 * recommended harness wraps a real `OAuthStoreDO` instance over a StorageMock
 * so the internal HTTP API itself is exercised.
 */
/**
 * #721: the outcome of a Page Assist grant update. `code` carries the
 * Durable Object's precise reason so the route can map it to a specific
 * response code instead of a single catch-all.
 */
export interface PageAssistGrantUpdate {
  ok: boolean;
  status: number;
  code?: string;
  record?: OAuthConnectorGrantRecord;
}

export interface OAuthPublicStore {
  getClient(clientId: string): Promise<OAuthClientRecord | null>;
  putClient(clientId: string, record: OAuthClientRecord, nowMs: number): Promise<PutClientResult>;
  putCode(hash: string, record: OAuthCodeRecord, nowMs: number): Promise<boolean>;
  consumeCode(hash: string, nowMs: number): Promise<ConsumeCodeResult>;
  putApproval(requestId: string, record: OAuthApprovalRecord, nowMs: number): Promise<PutApprovalResult>;
  getApproval(requestId: string, nowMs: number): Promise<OAuthApprovalRecord | null>;
  approveApproval(requestId: string, codeHash: string, approver: string, nowMs: number): Promise<ApproveApprovalResult>;
  consumeApproval(requestId: string, resumeHash: string, nowMs: number): Promise<ConsumeApprovalResult>;
  getGrant(clientId: string): Promise<OAuthConnectorGrantRecord | null>;
  setWebChatControlGrant(input: {
    connector_id: string;
    device_id: string;
    endpoint_ref: string;
    provider: string;
    account_ref: string;
    allowed: boolean;
    changed_by: string;
  }): Promise<OAuthConnectorGrantRecord | null>;
  pageAssistOrphans(input: { action: "list" | "plan"; from?: string; to?: string; device_id?: string }): Promise<{ status: number; body: Record<string, unknown> }>;
  pageAssistMigrate(input: { from: string; to: string; plan_digest: string; idempotency_key: string; device_id: string; by: string }): Promise<{ status: number; body: Record<string, unknown> }>;
  /** #630 Q4: record one slim reject entry for an Edge-side authenticated rejection. */
  pageAssistMigrateReject(input: { device_id: string; code: string; stage: string; plan_digest: string; idempotency_key: string }): Promise<{ status: number; body: Record<string, unknown> }>;
  setPageAssistGrant(input: {
    connector_id: string;
    device_id: string;
    endpoint_ref: string;
    allowed: boolean;
    changed_by: string;
  }): Promise<PageAssistGrantUpdate>;
  revokeGrant(clientId: string, revokedBy: string, nowMs: number): Promise<boolean>;
  getConnector(connectorId: string): Promise<OAuthConnectorRecord | null>;
  findActiveConnectorByClient(clientId: string): Promise<OAuthConnectorRecord | null>;
  listConnectors(): Promise<OAuthConnectorRecord[]>;
  connectorInventory(): Promise<Record<string, unknown>>;
  revokeConnector(connectorId: string, revokedBy: string, nowMs: number): Promise<boolean>;
  revokeClientConnectors(clientId: string, revokedBy: string, nowMs: number): Promise<boolean>;
  revokeToken(token: string, clientId: string, revokedBy: string, nowMs: number): Promise<boolean>;
  issueTokens(input: TokenIssueInput): Promise<IssuedTokenPair | null>;
  issueAutomationAccess(input: Omit<TokenIssueInput, "refresh_ttl_sec" | "connector_id" | "grant_generation">): Promise<IssuedAccessToken | null>;
  exchangeRefresh(input: RefreshExchangeInput): Promise<IssuedTokenPair | null>;
  recordTokenExchangeFailure?(codeHash: string, reason: OAuthFailureReason, nowMs: number): Promise<void>;
}

export interface OAuthPublicOptions {
  /** Canonical production issuer/resource identity (see createOAuthIdentity). */
  identity: OAuthEdgeIdentity;
  /** Proven workers.dev identity accepted only for credential migration. */
  legacyIdentity?: OAuthEdgeIdentity;
  store: OAuthPublicStore;
  /** Existing deployment secret used only to HMAC short fleet-approval codes. */
  approvalSecret: string;
  /** Injected fetch for CIMD metadata + ChatGPT JWKS (default globalThis.fetch). */
  fetchFn?: typeof globalThis.fetch;
  /** Injectable clock, default Date.now. */
  nowMs?: () => number;
  serverName?: string;
  serverVersion?: string;
  accessTokenTtlSec?: number;
  refreshTokenTtlSec?: number;
  codeTtlMs?: number;
  maxBodyBytes?: number;
  maxQueryBytes?: number;
  maxParamBytes?: number;
}

// ---------------------------------------------------------------------------
// Defaults (mirror src/oauth.ts constants)
// ---------------------------------------------------------------------------

const DEFAULT_SERVER_NAME = "herdr-mcp";
const DEFAULT_SERVER_VERSION = MCP_SERVER_VERSION;
const DEFAULT_ACCESS_TTL_S = 86400;
const DEFAULT_REFRESH_TTL_S = 2592000; // 30 days
const DEFAULT_CODE_TTL_MS = 5 * 60_000;
const DEFAULT_APPROVAL_TTL_MS = 10 * 60_000;
const AUTOMATION_ACCESS_TTL_S = 60 * 60;
const DEFAULT_MAX_BODY_BYTES = 256 * 1024;
const DEFAULT_MAX_QUERY_BYTES = 16 * 1024;
const DEFAULT_MAX_PARAM_BYTES = 4096;
const DEFAULT_MAX_CIMD_BYTES = 64 * 1024;
const JWT_BEARER = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

// Route table (exact paths from src/oauth.ts).
const METADATA_PATHS = new Set<string>([
  "/.well-known/oauth-authorization-server",
  "/.well-known/oauth-authorization-server/mcp",
  "/.well-known/openid-configuration",
  "/.well-known/openid-configuration/mcp",
  "/mcp/.well-known/oauth-authorization-server",
  "/mcp/.well-known/openid-configuration",
]);

/** Which resource each protected-resource path serves (RFC 9728 §3.3). */
const PROTECTED_RESOURCE_PATHS = new Map<string, "issuer" | "resource">([
  ["/.well-known/oauth-protected-resource", "issuer"],
  ["/.well-known/oauth-protected-resource/mcp", "resource"],
  ["/mcp/.well-known/oauth-protected-resource", "resource"],
]);

const REGISTER_PATHS = new Set<string>([
  "/oauth/register",
  "/register",
  "/register/",
  "/mcp/register",
  "/mcp/register/",
  "/mcp/oauth/register",
]);

const MCP_JSON_PATH = "/.well-known/mcp.json";
const AUTHORIZE_PATH = "/oauth/authorize";
const AUTHORIZE_POLL_PATH = "/oauth/authorize/poll";
const TOKEN_PATH = "/oauth/token";
const REVOKE_PATH = "/oauth/revoke";

function isOwnedPath(path: string): boolean {
  return (
    METADATA_PATHS.has(path) ||
    PROTECTED_RESOURCE_PATHS.has(path) ||
    REGISTER_PATHS.has(path) ||
    path === MCP_JSON_PATH ||
    path === AUTHORIZE_PATH ||
    path === AUTHORIZE_POLL_PATH ||
    path === TOKEN_PATH ||
    path === REVOKE_PATH
  );
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

const enc = new TextEncoder();

function corsHeaders(): Record<string, string> {
  return {
    "access-control-allow-origin": "*",
    "access-control-allow-methods": "GET,HEAD,POST,OPTIONS",
    "access-control-allow-headers":
      "Authorization, Content-Type, Accept, Mcp-Session-Id, Mcp-Protocol-Version",
    "access-control-expose-headers": "WWW-Authenticate, Mcp-Session-Id",
    "access-control-max-age": "86400",
  };
}

function timingSafeStringEqual(a: string, b: string): boolean {
  const aBytes = enc.encode(a);
  const bBytes = enc.encode(b);
  if (aBytes.length !== bBytes.length) return false;
  let diff = 0;
  for (let i = 0; i < aBytes.length; i++) diff |= aBytes[i] ^ bBytes[i];
  return diff === 0;
}

async function sha256Hex(s: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", enc.encode(s));
  return Array.from(new Uint8Array(digest))
    .map((b) => b.toString(16).padStart(2, "0"))
    .join("");
}

function randomHex(bytes: number): string {
  const buf = new Uint8Array(bytes);
  crypto.getRandomValues(buf);
  return Array.from(buf)
    .map((b) => b.toString(16).padStart(2, "0"))
    .join("");
}

function randomApprovalCode(): string {
  const max = 0x1_0000_0000;
  const bucket = 1_000_000;
  const limit = Math.floor(max / bucket) * bucket;
  const value = new Uint32Array(1);
  do {
    crypto.getRandomValues(value);
  } while (value[0] >= limit);
  return String(value[0] % bucket).padStart(6, "0");
}

function escapeHtml(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

/**
 * JSON.stringify for inline <script> contexts: escapes "<" so client-derived
 * strings can never close the script element or emit markup.
 */
function safeJson(value: unknown): string {
  return JSON.stringify(value).replaceAll("<", "\\u003c");
}

/**
 * Upper bound for client-supplied display names rendered on approval pages.
 * Long names are truncated with an ellipsis; the redirect host stays the
 * trust anchor regardless of what the client claims.
 */
const CLIENT_NAME_MAX_CHARS = 40;

/**
 * Sanitize a client-supplied display name: strip control, bidi (RLO/LRO/…)
 * and zero-width/invisible characters, collapse whitespace, cap length.
 * Output is plain text — callers must still HTML-escape before rendering.
 */
function sanitizeClientName(raw: string): string {
  const stripped = raw.replace(
    /[\u0000-\u001f\u007f-\u009f\u00ad\u061c\u06dd\u070f\u08e2\u180e\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u206f\ufeff\ufff9-\ufffb]/g,
    "",
  );
  const collapsed = stripped.replace(/\s+/g, " ").trim();
  if (!collapsed) return "";
  // Cap by code points so a surrogate pair (emoji) is never split.
  const chars = Array.from(collapsed);
  return chars.length > CLIENT_NAME_MAX_CHARS
    ? `${chars.slice(0, CLIENT_NAME_MAX_CHARS - 1).join("")}…`
    : collapsed;
}

/**
 * Page display name: sanitized registered name, with the synthesized ChatGPT
 * CIMD record shown as plain "ChatGPT". Display-layer only — the stored
 * record, resolveClient, and all provider logic are unchanged. Returns ""
 * when no name is registered; callers apply the locale fallback.
 */
function pageClientName(clientName: string | undefined): string {
  const sanitized = clientName ? sanitizeClientName(clientName) : "";
  return sanitized === "ChatGPT CIMD" ? "ChatGPT" : sanitized;
}

/** Hostname of an already-validated redirect_uri (empty string if unparseable). */
function redirectUriHost(redirectUri: string): string {
  try {
    return new URL(redirectUri).hostname.toLowerCase();
  } catch {
    return "";
  }
}

/**
 * Display name plus verified redirect host as the trust anchor, e.g.
 * "Claude · claude.ai". The separator and host are omitted when the host
 * cannot be parsed (empty anchor must never render as "Name · ").
 */
function clientTrustLabel(displayName: string, redirectUri: string): string {
  const host = redirectUriHost(redirectUri);
  return host ? `${displayName} · ${host}` : displayName;
}

function mcpEndpointErrorPage(issuer: string, clientName?: string): Response {
  const endpoint = `${issuer}/mcp`;
  const client = pageClientName(clientName) || "this app";
  const html = `<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Check the Herdr MCP server URL</title>
<style>
:root{color-scheme:light dark;--card:#fff;--text:#16181d;--muted:#69707d;--line:#e5e7eb;--soft:#f7f8fa;--bad:#a43228;--badSoft:#fff0ef;--shadow:0 24px 70px rgba(20,24,32,.12)}
*{box-sizing:border-box}body{margin:0;min-height:100vh;min-height:100dvh;padding:32px 20px;background:radial-gradient(circle at 50% -10%,#fff 0,#f5f6f8 52%,#eef0f3 100%);color:var(--text);font:15px/1.55 ui-sans-serif,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;display:grid;place-items:center}.shell{width:min(680px,100%)}.brand{display:flex;align-items:center;gap:10px;margin:0 0 14px 4px;color:#4d5562;font-size:13px;font-weight:650;letter-spacing:.08em;text-transform:uppercase}.mark{display:grid;place-items:center;width:28px;height:28px;border-radius:9px;background:#17191f;color:#fff;font-weight:800}.card{background:var(--card);border:1px solid rgba(20,24,32,.08);border-radius:24px;box-shadow:var(--shadow);overflow:hidden}.main{padding:34px 36px 30px}h1{margin:0;font-size:clamp(27px,5vw,38px);line-height:1.12;letter-spacing:-.035em}.lead{margin:13px 0;color:var(--muted);font-size:16px}.notice{margin:24px 0;padding:16px 18px;border-radius:15px;background:var(--badSoft);color:var(--bad);font-weight:650}.endpoint{margin:18px 0;padding:14px 16px;border:1px solid var(--line);border-radius:13px;background:var(--soft);overflow-wrap:anywhere}.endpoint code{font:13px/1.5 ui-monospace,SFMono-Regular,Menlo,Monaco,Consolas,monospace}.footer{padding:15px 36px;border-top:1px solid var(--line);background:var(--soft);color:var(--muted);font-size:12px}@media(max-width:560px){body{padding:16px 12px}.main{padding:26px 20px}.footer{padding:14px 20px}}@media(prefers-color-scheme:dark){:root{--card:#15181d;--text:#f4f5f7;--muted:#9aa2af;--line:#2a2f37;--soft:#111419;--bad:#ff9a8f;--badSoft:#3a1c1a;--shadow:0 28px 80px rgba(0,0,0,.45)}body{background:radial-gradient(circle at 50% -10%,#22262d 0,#111419 48%,#0b0d10 100%)}.brand{color:#b2b8c2}.mark{background:#f4f5f7;color:#111318}.card{border-color:#292e36}}
</style></head><body><main class="shell">
<div class="brand"><span class="mark" aria-hidden="true">H</span><span>Herdr secure access</span></div>
<section class="card"><div class="main">
<h1>Check the MCP server URL</h1>
<p class="lead">${escapeHtml(client)} reached the Herdr site, but the configured server URL is missing the MCP endpoint path.</p>
<div class="notice" role="alert">Do not approve this request. Return to the app and set the MCP Server URL to the full <code>/mcp</code> endpoint.</div>
<div class="endpoint"><code>${escapeHtml(endpoint)}</code></div>
<p class="lead">The site root <code>${escapeHtml(issuer)}</code> is not the MCP server endpoint. No Herdr approval or Connector grant was created for this request.</p>
</div><div class="footer">After correcting the URL in the app, reconnect Herdr and continue the normal approval flow.</div></section>
</main></body></html>`;
  return new Response(html, {
    status: 400,
    headers: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "no-store",
      "content-security-policy": "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
      "x-frame-options": "DENY",
      "referrer-policy": "no-referrer",
      "x-content-type-options": "nosniff",
    },
  });
}

type ApprovalLocale = "en" | "zh" | "ja";

/**
 * Client-agnostic approval copy. `{client}` in allowTitle is replaced with the
 * sanitized client display name (or fallbackName); `{name}` in approved/
 * continue is replaced the same way before the strings reach the page or the
 * inline poll script.
 */
const APPROVAL_COPY = {
  en: {
    htmlLang: "en",
    brand: "Herdr secure access",
    eyebrow: "Connector authorization",
    waiting: "Waiting for approval",
    allowTitle: "Allow {client} to access Herdr?",
    fallbackName: "this app",
    fallbackReturnName: "the app",
    grant: "Approving grants ordinary MCP access to the devices enrolled in this Herdr Worker. It does not grant fleet administration.",
    denyNotice: "If you didn't start this request, close this page.",
    step1Title: "Open Terminal and run this command",
    step1Help: "Run it on a computer already enrolled in this Worker. The CLI checks that the local herdr-mcp service and Herdr server are ready, then asks for the code. If the CLI says unknown command 'connector', update herdr-mcp and retry.",
    copy: "Copy",
    copied: "Copied",
    copyFailed: "Copy failed",
    step2Title: "Enter the six-digit code when the CLI asks",
    codeLabel: "Approval code",
    codeHelp: "Enter this code only at the visible CLI prompt on the enrolled computer.",
    pending: "Waiting for approval…",
    approved: "Approved. Returning to {name}…",
    failed: "Approval failed or expired.",
    unavailable: "Approval status could not be checked. Reload the original Connector flow and try again.",
    continue: "Return to {name}",
    continueHelp: "Use this if the automatic return is blocked.",
    details: "Request details",
    connector: "App",
    requestId: "Request ID",
    expires: "Expires",
    securityLabel: "Security check:",
    security: " Approve only requests you just started. The six-digit code works only in the Herdr CLI on an enrolled computer.",
    footer: "The enrolled computer approves this request; the authorization result returns only to the original OAuth callback.",
  },
  zh: {
    htmlLang: "zh-CN",
    brand: "Herdr 安全授权",
    eyebrow: "Connector 授权",
    waiting: "等待批准",
    allowTitle: "允许 {client} 访问 Herdr？",
    fallbackName: "该应用",
    fallbackReturnName: "该应用",
    grant: "批准后仅授予普通 MCP 访问权限，可访问本 Herdr Worker 已登记的设备；不授予设备管理权限。",
    denyNotice: "如果这不是你发起的请求，请直接关闭本页。",
    step1Title: "打开终端并运行这条命令",
    step1Help: "在已登记的电脑上运行。CLI 会先确认本机 herdr-mcp 服务和 Herdr server 可用，再要求输入验证码。如果 CLI 提示 unknown command 'connector'，请先更新 herdr-mcp 后重试。",
    copy: "复制",
    copied: "已复制",
    copyFailed: "复制失败",
    step2Title: "CLI 提示后输入 6 位验证码",
    codeLabel: "批准验证码",
    codeHelp: "只在已登记电脑的 CLI 提示处输入这个验证码。",
    pending: "正在等待批准…",
    approved: "已批准，正在返回 {name}…",
    failed: "批准失败或已过期。",
    unavailable: "暂时无法检查批准状态。请重新打开原来的 Connector 授权流程后重试。",
    continue: "返回 {name}",
    continueHelp: "自动返回被阻止时使用。",
    details: "请求详情",
    connector: "应用",
    requestId: "请求 ID",
    expires: "过期时间",
    securityLabel: "安全检查：",
    security: "只批准你刚刚发起的请求。6 位验证码只在已登记电脑的 Herdr CLI 中有效。",
    footer: "由已登记的电脑批准此请求；授权结果只返回原始 OAuth callback。",
  },
  ja: {
    htmlLang: "ja",
    brand: "Herdr セキュアアクセス",
    eyebrow: "Connector 認証",
    waiting: "承認待ち",
    allowTitle: "{client} に Herdr へのアクセスを許可しますか？",
    fallbackName: "このアプリ",
    fallbackReturnName: "このアプリ",
    grant: "承認すると、この Herdr Worker に登録済みの端末への通常の MCP アクセスだけが許可されます。端末管理権限は付与されません。",
    denyNotice: "身に覚えのないリクエストの場合は、このページを閉じてください。",
    step1Title: "ターミナルを開いてこのコマンドを実行",
    step1Help: "登録済みのコンピュータで実行します。CLI はローカルの herdr-mcp サービスと Herdr server を確認してからコードを要求します。unknown command 'connector' と表示された場合は herdr-mcp を更新して再試行してください。",
    copy: "コピー",
    copied: "コピー済み",
    copyFailed: "コピー失敗",
    step2Title: "CLI に求められたら 6 桁のコードを入力",
    codeLabel: "承認コード",
    codeHelp: "このコードは、登録済みコンピュータの CLI プロンプトにのみ入力してください。",
    pending: "承認を待っています…",
    approved: "承認されました。{name} に戻ります…",
    failed: "承認に失敗したか、有効期限が切れました。",
    unavailable: "承認状態を確認できません。元の Connector 認証フローを開き直して再試行してください。",
    continue: "{name} に戻る",
    continueHelp: "自動で戻らない場合に使用します。",
    details: "リクエスト詳細",
    connector: "アプリ",
    requestId: "リクエスト ID",
    expires: "有効期限",
    securityLabel: "セキュリティ確認：",
    security: "直前に自分で開始したリクエストだけを承認してください。6 桁のコードは登録済みコンピュータの Herdr CLI でのみ有効です。",
    footer: "登録済みの端末がこのリクエストを承認し、認証結果だけを元の OAuth callback に返します。",
  },
} as const;

/**
 * Natural-spacing substitution for zh/ja templates: CJK text takes no space
 * around a placeholder, so after replacing {client}/{name} drop a space that
 * ends up between two CJK characters (e.g. "允许 该应用 访问" → "允许该应用访问").
 * en templates keep their Latin spacing (plain replacement only).
 */
function fillTemplate(template: string, name: string, locale: ApprovalLocale): string {
  const filled = template.replaceAll("{client}", name).replaceAll("{name}", name);
  if (locale === "en") return filled;
  return filled.replace(/([\u3000-\u9fff\uf900-\ufaff\uff00-\uffef]) ([\u3000-\u9fff\uf900-\ufaff\uff00-\uffef])/g, "$1$2");
}

function approvalLocale(acceptLanguage: string | null): ApprovalLocale {
  for (const part of (acceptLanguage ?? "").split(",")) {
    const tag = part.split(";", 1)[0]?.trim().toLowerCase() ?? "";
    if (tag === "zh" || tag.startsWith("zh-")) return "zh";
    if (tag === "ja" || tag.startsWith("ja-")) return "ja";
    if (tag === "en" || tag.startsWith("en-")) return "en";
  }
  return "en";
}

function approvalPage(input: {
  issuer: string;
  requestId: string;
  code: string;
  resumeToken: string;
  expiresAtMs: number;
  clientName?: string;
  redirectUri: string;
  locale: ApprovalLocale;
}): Response {
  const poll = `${input.issuer}${AUTHORIZE_POLL_PATH}`;
  const expiresAt = new Date(input.expiresAtMs).toISOString();
  const copy = APPROVAL_COPY[input.locale];
  // Display name: sanitized registered name (synthesized "ChatGPT CIMD"
  // renders as "ChatGPT") or neutral locale fallback. The verified redirect
  // host is the trust anchor and is never client-controlled text.
  const displayName = pageClientName(input.clientName) || copy.fallbackName;
  const clientLabel = clientTrustLabel(displayName, input.redirectUri);
  const redirectHost = redirectUriHost(input.redirectUri);
  const title = fillTemplate(copy.allowTitle, displayName, input.locale);
  const approvalCommand = `herdr-mcp connector approve ${input.requestId}`;
  const scriptCopy = {
    copy: copy.copy,
    copied: copy.copied,
    copyFailed: copy.copyFailed,
    approved: fillTemplate(copy.approved, displayName === copy.fallbackName ? copy.fallbackReturnName : displayName, input.locale),
    failed: copy.failed,
    unavailable: copy.unavailable,
  };
  const html = `<!doctype html>
<html lang="${copy.htmlLang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>${escapeHtml(title)}</title>
<style>
:root{color-scheme:light dark;--bg:#fafafa;--card:#fff;--text:#171717;--muted:#666;--line:#e6e6e6;--soft:#f6f6f6;--accent:#006bff;--accentText:#fff;--good:#137333;--goodSoft:#edf7ef;--bad:#b42318;--badSoft:#fff0ee;--shadow:0 18px 60px rgba(0,0,0,.09)}
*{box-sizing:border-box}body{margin:0;min-height:100vh;background:var(--bg);color:var(--text);font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;padding:40px 16px}.shell{width:min(680px,100%);margin:0 auto}.brand{display:flex;align-items:center;gap:9px;margin:0 0 14px 4px;font-size:13px;font-weight:650;color:#4d4d4d}.brand-mark{display:grid;place-items:center;width:25px;height:25px;border-radius:7px;background:#171717;color:#fff;font-size:13px;font-weight:800}.card{overflow:hidden;border:1px solid var(--line);border-radius:16px;background:var(--card);box-shadow:var(--shadow)}.main{padding:32px}.eyebrow{display:flex;align-items:center;justify-content:space-between;gap:12px;margin-bottom:18px}.eyebrow-label{font-size:12px;font-weight:700;letter-spacing:.03em;color:var(--muted);text-transform:uppercase}.pill{display:inline-flex;align-items:center;gap:7px;border-radius:999px;background:var(--soft);padding:6px 9px;font-size:12px;color:var(--muted)}.pill-dot,.status-dot{width:7px;height:7px;border-radius:50%;background:var(--accent)}h1{font-size:30px;line-height:1.16;letter-spacing:-.025em;margin:0 0 10px}.trust{margin:0 0 14px;font-size:15px;display:flex;align-items:center;gap:6px;flex-wrap:wrap}.trust .connector{color:var(--text);font-weight:650}.trust code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:13px;background:var(--soft);border:1px solid var(--line);border-radius:7px;padding:2px 8px}.lead{margin:0 0 8px;color:var(--muted);font-size:15px;line-height:1.6}.deny{margin:0 0 24px;color:var(--muted);font-size:13px}.steps{display:grid;gap:14px}.step{display:grid;grid-template-columns:30px minmax(0,1fr);gap:12px;border:1px solid var(--line);border-radius:13px;padding:16px;background:var(--soft)}.step-number{display:grid;place-items:center;width:28px;height:28px;border-radius:9px;background:var(--text);color:var(--card);font-weight:800;font-size:13px}.step-title{font-weight:720;font-size:15px;margin:3px 0 10px}.helper{margin:9px 0 0;color:var(--muted);font-size:12px;line-height:1.55}.command-row{display:flex;align-items:center;gap:10px;border:1px solid var(--line);border-radius:10px;background:var(--card);padding:8px}.command-row code{min-width:0;flex:1;overflow-wrap:anywhere;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12px}.copy{border:0;border-radius:8px;background:var(--text);color:var(--card);padding:8px 10px;font-weight:700;cursor:pointer}.code-card{display:flex;align-items:center;justify-content:space-between;gap:16px;border:1px solid var(--line);border-radius:10px;background:var(--card);padding:12px 14px}.code-label{color:var(--muted);font-size:12px}.approval-code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:28px;letter-spacing:.15em;font-weight:760}.status{display:flex;align-items:center;gap:9px;margin-top:16px;border-radius:11px;background:var(--soft);padding:11px 13px;color:var(--muted);font-size:13px}.status.success{background:var(--goodSoft);color:var(--good)}.status.success .status-dot{background:var(--good)}.status.error{background:var(--badSoft);color:var(--bad)}.status.error .status-dot{background:var(--bad)}.continue-row{margin-top:12px;display:flex;align-items:center;gap:10px}.continue-row[hidden]{display:none!important}.continue-link{display:inline-flex;align-items:center;justify-content:center;padding:10px 14px;border-radius:10px;background:var(--accent);color:var(--accentText);font-weight:750;text-decoration:none}.continue-help{color:var(--muted);font-size:12px}details{margin-top:20px;border-top:1px solid var(--line);padding-top:16px;color:var(--muted)}summary{cursor:pointer;font-size:13px;font-weight:700}.details-grid{display:grid;grid-template-columns:100px minmax(0,1fr);gap:7px 14px;margin-top:12px;font-size:12px}.details-grid dd{margin:0;min-width:0;overflow-wrap:anywhere}.security{margin:18px 0 0;padding-top:16px;border-top:1px solid var(--line);color:var(--muted);font-size:12px;line-height:1.55}.security strong{color:var(--text)}.footer{padding:14px 32px;border-top:1px solid var(--line);background:var(--soft);color:var(--muted);font-size:12px;line-height:1.5}
@media(max-width:560px){body{padding:16px 10px}.main{padding:23px 18px}.footer{padding:13px 18px}.eyebrow{align-items:flex-start;flex-direction:column}.command-row,.code-card{align-items:stretch;flex-direction:column}.copy{width:100%}.approval-code{font-size:25px}.details-grid{grid-template-columns:1fr;gap:2px}.details-grid dd{margin-bottom:7px}}
@media(prefers-color-scheme:dark){:root{--bg:#0d0f12;--card:#15181d;--text:#f4f5f7;--muted:#9aa2af;--line:#2a2f37;--soft:#111419;--accent:#4c9aff;--accentText:#07111f;--good:#70d79d;--goodSoft:#123524;--bad:#ff9a8f;--badSoft:#3a1c1a;--shadow:0 28px 80px rgba(0,0,0,.45)}.brand{color:#b2b8c2}.brand-mark{background:#f4f5f7;color:#111318}}
</style></head>
<body><main class="shell">
<div class="brand"><span class="brand-mark" aria-hidden="true">H</span><span>${escapeHtml(copy.brand)}</span></div>
<section class="card" aria-labelledby="approval-title"><div class="main">
<div class="eyebrow"><span class="eyebrow-label">${escapeHtml(copy.eyebrow)}</span><span class="pill" id="status-pill"><span class="pill-dot" aria-hidden="true"></span>${escapeHtml(copy.waiting)}</span></div>
<h1 id="approval-title">${escapeHtml(title)}</h1>
<p class="trust"><span class="connector">${escapeHtml(displayName)}</span>${redirectHost ? `<span class="dot" aria-hidden="true"> · </span><code>${escapeHtml(redirectHost)}</code>` : ""}</p>
<p class="lead">${escapeHtml(copy.grant)}</p>
<p class="deny">${escapeHtml(copy.denyNotice)}</p>
<div class="steps">
  <div class="step"><div class="step-number" aria-hidden="true">1</div><div>
    <div class="step-title">${escapeHtml(copy.step1Title)}</div>
    <div class="command-row"><code id="approval-command">${escapeHtml(approvalCommand)}</code><button class="copy" type="button" id="copy-command" aria-label="${escapeHtml(copy.copy)}">${escapeHtml(copy.copy)}</button></div>
    <p class="helper">${escapeHtml(copy.step1Help)}</p>
  </div></div>
  <div class="step"><div class="step-number" aria-hidden="true">2</div><div>
    <div class="step-title">${escapeHtml(copy.step2Title)}</div>
    <div class="code-card"><div class="code-label">${escapeHtml(copy.codeLabel)}</div><div class="approval-code">${escapeHtml(input.code)}</div></div>
    <p class="helper">${escapeHtml(copy.codeHelp)}</p>
  </div></div>
</div>
<div class="status" id="status-wrap" role="status" aria-live="polite"><span class="status-dot" aria-hidden="true"></span><span id="status">${escapeHtml(copy.pending)}</span></div>
<div class="continue-row" id="continue-row" hidden><a class="continue-link" id="continue-link" href="#">${escapeHtml(fillTemplate(copy.continue, displayName === copy.fallbackName ? copy.fallbackReturnName : displayName, input.locale))}</a><span class="continue-help">${escapeHtml(copy.continueHelp)}</span></div>
<details><summary>${escapeHtml(copy.details)}</summary><dl class="details-grid"><dt>${escapeHtml(copy.connector)}</dt><dd>${escapeHtml(clientLabel)}</dd><dt>${escapeHtml(copy.requestId)}</dt><dd><code>${escapeHtml(input.requestId)}</code></dd><dt>${escapeHtml(copy.expires)}</dt><dd>${escapeHtml(expiresAt)}</dd></dl></details>
<p class="security"><strong>${escapeHtml(copy.securityLabel)}</strong>${escapeHtml(copy.security)}</p>
</div><div class="footer">${escapeHtml(copy.footer)}</div></section></main>
<script>
const endpoint=${safeJson(poll)};
const requestId=${safeJson(input.requestId)};
const resumeToken=${safeJson(input.resumeToken)};
const approvalCommand=${safeJson(approvalCommand)};
const ui=${safeJson(scriptCopy)};
const statusWrap=document.getElementById('status-wrap');
const statusText=document.getElementById('status');
const copyButton=document.getElementById('copy-command');
const continueRow=document.getElementById('continue-row');
const continueLink=document.getElementById('continue-link');
let approvedRedirect='';
function setStatus(message,state){statusText.textContent=message;statusWrap.className='status'+(state?' '+state:'')}
async function copyApprovalCommand(){
  let copied=false;
  try{if(window.isSecureContext&&navigator.clipboard&&navigator.clipboard.writeText){await navigator.clipboard.writeText(approvalCommand);copied=true}}catch{}
  if(!copied){try{const area=document.createElement('textarea');area.value=approvalCommand;area.setAttribute('readonly','');area.style.position='fixed';area.style.opacity='0';area.style.pointerEvents='none';document.body.appendChild(area);area.select();copied=document.execCommand('copy');area.remove()}catch{}}
  copyButton.textContent=copied?ui.copied:ui.copyFailed;
  setTimeout(()=>{copyButton.textContent=ui.copy},1600);
}
copyButton.addEventListener('click',copyApprovalCommand);
continueLink.addEventListener('click',(event)=>{if(!approvedRedirect)event.preventDefault()});
async function poll(){
  poll.failures=poll.failures||0;
  try{
    const u=new URL(endpoint);u.searchParams.set('request_id',requestId);u.searchParams.set('resume_token',resumeToken);
    const r=await fetch(u.toString(),{cache:'no-store'});const p=await r.json();poll.failures=0;
    if(p.status==='approved'&&p.redirect){approvedRedirect=p.redirect;continueLink.href=approvedRedirect;continueRow.hidden=false;setStatus(ui.approved,'success');try{window.location.assign(approvedRedirect)}catch{};return}
    if(p.status==='pending'){setTimeout(poll,1500);return}
    setStatus(p.message||ui.failed,'error');
  }catch{poll.failures++;if(poll.failures>=5){setStatus(ui.unavailable,'error');return}setTimeout(poll,2500)}
}poll();
</script></body></html>`;
  return new Response(html, {
    status: 200,
    headers: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "no-store",
      "content-security-policy": "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'",
      "x-frame-options": "DENY",
      "referrer-policy": "no-referrer",
      "x-content-type-options": "nosniff",
    },
  });
}

function pendingApprovalPage(input: {
  requestId: string;
  expiresAtMs: number;
  nowMs: number;
  clientName?: string;
  redirectUri: string;
}): Response {
  const expiresAt = new Date(input.expiresAtMs).toISOString();
  const retryAfterMs = Math.max(250, input.expiresAtMs - input.nowMs + 250);
  const retryAfterSec = Math.max(1, Math.ceil(retryAfterMs / 1000));
  const displayName = pageClientName(input.clientName) || "this app";
  const clientLabel = clientTrustLabel(displayName, input.redirectUri);
  const html = `<!doctype html>
<html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>Connector approval already pending</title>
<style>
:root{color-scheme:light dark;--card:#fff;--text:#16181d;--muted:#69707d;--line:#e5e7eb;--soft:#f7f8fa;--warn:#8a5a00;--warnSoft:#fff6df;--shadow:0 24px 70px rgba(20,24,32,.12)}
*{box-sizing:border-box}body{margin:0;min-height:100vh;min-height:100dvh;padding:32px 20px;background:radial-gradient(circle at 50% -10%,#fff 0,#f5f6f8 52%,#eef0f3 100%);color:var(--text);font:15px/1.55 ui-sans-serif,-apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif;display:grid;place-items:center}.shell{width:min(680px,100%)}.brand{display:flex;align-items:center;gap:10px;margin:0 0 14px 4px;color:#4d5562;font-size:13px;font-weight:650;letter-spacing:.08em;text-transform:uppercase}.mark{display:grid;place-items:center;width:28px;height:28px;border-radius:9px;background:#17191f;color:#fff;font-weight:800}.card{background:var(--card);border:1px solid rgba(20,24,32,.08);border-radius:24px;box-shadow:var(--shadow);overflow:hidden}.main{padding:34px 36px 30px}h1{margin:0;font-size:clamp(27px,5vw,38px);line-height:1.12;letter-spacing:-.035em}.lead{margin:13px 0;color:var(--muted);font-size:16px}.notice{margin:24px 0;padding:16px 18px;border-radius:15px;background:var(--warnSoft);color:var(--warn);font-weight:650}.details{margin-top:22px;padding-top:18px;border-top:1px solid var(--line);display:grid;grid-template-columns:100px minmax(0,1fr);gap:8px 14px;font-size:13px}.details span:nth-child(odd){color:var(--muted)}code{overflow-wrap:anywhere}.footer{padding:15px 36px;border-top:1px solid var(--line);background:var(--soft);color:var(--muted);font-size:12px}@media(max-width:560px){body{padding:16px 12px}.main{padding:26px 20px}.footer{padding:14px 20px}.details{grid-template-columns:1fr;gap:3px}.details span:nth-child(even){margin-bottom:8px}}@media(prefers-color-scheme:dark){:root{--card:#15181d;--text:#f4f5f7;--muted:#9aa2af;--line:#2a2f37;--soft:#111419;--warn:#f0c46d;--warnSoft:#352812;--shadow:0 28px 80px rgba(0,0,0,.45)}body{background:radial-gradient(circle at 50% -10%,#22262d 0,#111419 48%,#0b0d10 100%)}.brand{color:#b2b8c2}.mark{background:#f4f5f7;color:#111318}.card{border-color:#292e36}}
</style></head><body><main class="shell">
<div class="brand"><span class="mark" aria-hidden="true">H</span><span>Herdr secure access</span></div>
<section class="card"><div class="main">
<h1>Approval already pending</h1>
<p class="lead"><strong>${escapeHtml(clientLabel)}</strong> retried the same OAuth authorization request while its first Herdr approval page is still active.</p>
<div class="notice" id="status" role="status">Use the original approval page if it is still open. If that page was closed, run <code>herdr-mcp connector cancel ${escapeHtml(input.requestId)}</code> on the enrolled computer, then restart the Connector authorization. The page below retries automatically after the original request expires.</div>
<div class="details"><span>Request ID</span><code>${escapeHtml(input.requestId)}</code><span>Expires</span><code>${escapeHtml(expiresAt)}</code><span>Retry</span><span id="countdown">after expiry</span></div>
</div><div class="footer">No approval code, resume token, access token or client secret is recovered or exposed on this page.</div></section></main>
<script>
const retryAfterMs=${safeJson(retryAfterMs)};
const deadline=Date.now()+retryAfterMs;
const countdown=document.getElementById('countdown');
function tick(){const left=Math.max(0,deadline-Date.now());countdown.textContent=left>0?'in '+Math.ceil(left/1000)+'s':'retrying…';if(left>0)setTimeout(tick,1000)}
tick();setTimeout(()=>location.reload(),retryAfterMs);
</script></body></html>`;
  return new Response(html, {
    status: 200,
    headers: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "no-store",
      "retry-after": String(retryAfterSec),
      "content-security-policy": "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'",
      "x-frame-options": "DENY",
      "referrer-policy": "no-referrer",
      "x-content-type-options": "nosniff",
    },
  });
}

function firstOf(v: unknown): string {
  if (Array.isArray(v)) return typeof v[0] === "string" ? v[0] : "";
  return typeof v === "string" ? v : "";
}

/** Build an object with same first-value semantics as Express req.query/body. */
function paramsObject(entries: Iterable<[string, string]>): Record<string, string | string[]> {
  const out: Record<string, string | string[]> = {};
  for (const [k, v] of entries) {
    if (k in out) {
      const cur = out[k];
      if (Array.isArray(cur)) cur.push(v);
      else out[k] = [cur, v];
    } else {
      out[k] = v;
    }
  }
  return out;
}

type BodyResult =
  | { ok: true; value: Record<string, unknown> }
  | { ok: false; code: "payload_too_large" | "bad_request" };

/**
 * Read a bounded request body with Express-shaped semantics: empty body → {},
 * `application/json` → parsed JSON, `application/x-www-form-urlencoded` →
 * first-value object, unknown content-type → {}. Oversized → payload_too_large.
 */
async function readRequestBody(request: Request, maxBytes: number): Promise<BodyResult> {
  const declared = request.headers.get("content-length");
  if (declared !== null) {
    const n = Number.parseInt(declared, 10);
    if (Number.isFinite(n) && n > maxBytes) return { ok: false, code: "payload_too_large" };
  }
  let text: string;
  try {
    text = await request.text();
  } catch {
    return { ok: false, code: "bad_request" };
  }
  if (new TextEncoder().encode(text).byteLength > maxBytes) {
    return { ok: false, code: "payload_too_large" };
  }
  if (text.trim() === "") return { ok: true, value: {} };
  const ctype = (request.headers.get("content-type") ?? "").toLowerCase();
  if (ctype.includes("application/json") || ctype.includes("+json")) {
    try {
      const value = JSON.parse(text) as unknown;
      if (value !== null && typeof value === "object" && !Array.isArray(value)) {
        return { ok: true, value: value as Record<string, unknown> };
      }
      return { ok: false, code: "bad_request" };
    } catch {
      return { ok: false, code: "bad_request" };
    }
  }
  if (
    ctype.includes("application/x-www-form-urlencoded") ||
    ctype === "" ||
    ctype.includes("text/plain")
  ) {
    try {
      const params = new URLSearchParams(text);
      return { ok: true, value: paramsObject(params) };
    } catch {
      return { ok: false, code: "bad_request" };
    }
  }
  return { ok: true, value: {} };
}

// ---------------------------------------------------------------------------
// Client resolution + redirect allowlist (mirrors src/oauth.ts)
// ---------------------------------------------------------------------------

/** ChatGPT CIMD redirect allowlist (OpenAI connector / platform callbacks). */
function isChatgptRedirectUri(uri: string): boolean {
  try {
    const u = new URL(uri);
    if (u.protocol !== "https:") return false;
    const host = u.hostname.toLowerCase();
    if (host !== "chatgpt.com" && host !== "www.chatgpt.com") return false;
    return (
      u.pathname === "/connector_platform_oauth_redirect" ||
      u.pathname.startsWith("/connector/oauth") ||
      u.pathname.startsWith("/oauth/")
    );
  } catch {
    return false;
  }
}

function redirectUriAllowed(clientId: string, client: OAuthClientRecord, redirectUri: string): boolean {
  if (client.redirect_uris.includes(redirectUri)) return true;
  if (client.redirect_uris.length === 0 && isChatgptOAuthClientId(clientId) && isChatgptRedirectUri(redirectUri)) {
    return true;
  }
  return false;
}

function isSafeCimdClientId(clientId: string): boolean {
  try {
    const u = new URL(clientId);
    if (u.protocol !== "https:" || u.username || u.password) return false;
    if (u.port && u.port !== "443") return false;
    const host = u.hostname.toLowerCase().replace(/\.$/, "");
    if (!host || host === "localhost" || host.endsWith(".localhost") || host.endsWith(".local") || host.endsWith(".internal")) {
      return false;
    }
    // Client metadata is an internet identity document. Reject IP literals so
    // the authorization endpoint cannot be used as a private-network fetcher.
    if (/^\d{1,3}(?:\.\d{1,3}){3}$/.test(host) || host.includes(":")) return false;
    return true;
  } catch {
    return false;
  }
}

function isJsonContentType(contentType: string): boolean {
  const mime = contentType.split(";", 1)[0]?.trim().toLowerCase() ?? "";
  return mime === "application/json" || (mime.startsWith("application/") && mime.endsWith("+json"));
}

async function resolveCimdClient(
  clientId: string,
  fetchFn: typeof globalThis.fetch,
  nowSec: number,
  maxParamBytes: number,
): Promise<OAuthClientRecord | null> {
  if (!isSafeCimdClientId(clientId)) return null;
  let response: Response;
  try {
    response = await fetchFn(clientId, {
      method: "GET",
      headers: { accept: "application/json, application/*+json" },
      // Workers does not implement redirect:"error". Manual keeps the 3xx
      // response visible so the status===200 gate below still fails closed.
      redirect: "manual",
    });
  } catch {
    return null;
  }
  if (response.status !== 200 || !isJsonContentType(response.headers.get("content-type") ?? "")) return null;
  const declaredLength = Number(response.headers.get("content-length") ?? "0");
  if (Number.isFinite(declaredLength) && declaredLength > DEFAULT_MAX_CIMD_BYTES) return null;

  let text: string;
  try {
    text = await response.text();
  } catch {
    return null;
  }
  if (enc.encode(text).byteLength > DEFAULT_MAX_CIMD_BYTES) return null;

  let metadata: Record<string, unknown>;
  try {
    const parsed = JSON.parse(text) as unknown;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
    metadata = parsed as Record<string, unknown>;
  } catch {
    return null;
  }

  // CIMD requires exact string equality between the requested URL and the
  // document's client_id. Shared-secret authentication is forbidden.
  if (metadata.client_id !== clientId) return null;
  if (metadata.client_secret !== undefined || metadata.client_secret_expires_at !== undefined) return null;
  if (metadata.token_endpoint_auth_method !== "none") return null;

  const redirects = metadata.redirect_uris;
  if (!Array.isArray(redirects) || redirects.length === 0 || redirects.length > 32) return null;
  const redirectUris: string[] = [];
  for (const uri of redirects) {
    if (typeof uri !== "string" || uri.length === 0 || uri.length > maxParamBytes) return null;
    redirectUris.push(uri);
  }

  const grantsRaw = metadata.grant_types;
  const grantTypes = Array.isArray(grantsRaw)
    ? grantsRaw.filter((g): g is string => g === "authorization_code" || g === "refresh_token")
    : ["authorization_code", "refresh_token"];
  if (!grantTypes.includes("authorization_code")) return null;

  return {
    client_secret_hash: "",
    redirect_uris: redirectUris,
    token_endpoint_auth_method: "none",
    grant_types: grantTypes,
    scope: OAUTH_SCOPE,
    ...(typeof metadata.client_name === "string" && metadata.client_name.length <= maxParamBytes
      ? { client_name: metadata.client_name }
      : {}),
    issued_at: nowSec,
  };
}

function validateRegistrationRedirectUri(rawUri: string, allowLoopbackHttp: boolean): boolean {
  if (!rawUri || rawUri.includes("*") || /\s/.test(rawUri)) return false;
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
  if (parsed.username || parsed.password || parsed.hash) return false;
  if (parsed.protocol === "https:") {
    return Boolean(parsed.hostname);
  }
  if (allowLoopbackHttp && parsed.protocol === "http:") {
    return parsed.hostname === "127.0.0.1" || parsed.hostname === "[::1]";
  }
  return false;
}

function decodeFormUrlComponent(raw: string): string | null {
  try {
    return decodeURIComponent(raw.replace(/\+/g, "%20"));
  } catch {
    return null;
  }
}

type ExtractedClientCredentials =
  | {
      ok: true;
      clientId: string;
      secret: string;
      method: "basic" | "post" | "assertion" | "none";
      hasBasic: boolean;
      assertion: string;
      assertionType: string;
    }
  | {
      ok: false;
      hasBasic: boolean;
      oauthError: "invalid_request" | "invalid_client";
      description: string;
      failureReason: OAuthFailureReason;
    };

function extractClientCredentials(
  request: Request,
  first: (key: string) => string,
  maxParamBytes: number,
): ExtractedClientCredentials {
  const bodyClientId = first("client_id");
  const bodySecret = first("client_secret");
  const assertion = first("client_assertion");
  const assertionType = first("client_assertion_type");
  const rawAuth = (request.headers.get("authorization") ?? "").trim();
  const hasBasic = /^basic(?:$|\s)/i.test(rawAuth);

  if (hasBasic) {
    const match = /^basic\s+([A-Za-z0-9+/=]+)$/i.exec(rawAuth);
    if (!match) {
      return {
        ok: false,
        hasBasic: true,
        oauthError: "invalid_client",
        description: "malformed HTTP Basic authorization header",
        failureReason: "invalid_client",
      };
    }
    let decoded: string;
    try {
      decoded = atob(match[1]);
    } catch {
      return {
        ok: false,
        hasBasic: true,
        oauthError: "invalid_client",
        description: "malformed HTTP Basic authorization header",
        failureReason: "invalid_client",
      };
    }
    const colon = decoded.indexOf(":");
    if (colon < 0) {
      return {
        ok: false,
        hasBasic: true,
        oauthError: "invalid_client",
        description: "malformed HTTP Basic credentials",
        failureReason: "invalid_client",
      };
    }
    const basicClientId = decodeFormUrlComponent(decoded.slice(0, colon));
    const basicSecret = decodeFormUrlComponent(decoded.slice(colon + 1));
    if (
      basicClientId === null ||
      basicSecret === null ||
      !basicClientId ||
      basicClientId.length > maxParamBytes ||
      basicSecret.length > maxParamBytes
    ) {
      return {
        ok: false,
        hasBasic: true,
        oauthError: "invalid_client",
        description: "invalid HTTP Basic client credentials",
        failureReason: "invalid_client",
      };
    }
    // RFC 6749 §2.3: clients MUST NOT use more than one authentication method.
    if (bodySecret !== "" || assertion !== "") {
      return {
        ok: false,
        hasBasic: true,
        oauthError: "invalid_request",
        description: "multiple client authentication methods are not allowed",
        failureReason: "client_auth_method_mismatch",
      };
    }
    if (bodyClientId !== "" && bodyClientId !== basicClientId) {
      return {
        ok: false,
        hasBasic: true,
        oauthError: "invalid_request",
        description: "conflicting client_id between HTTP Basic and request body",
        failureReason: "invalid_client",
      };
    }
    return {
      ok: true,
      clientId: basicClientId,
      secret: basicSecret,
      method: "basic",
      hasBasic: true,
      assertion: "",
      assertionType: "",
    };
  }

  if (assertion !== "" && bodySecret !== "") {
    return {
      ok: false,
      hasBasic: false,
      oauthError: "invalid_request",
      description: "multiple client authentication methods are not allowed",
      failureReason: "client_auth_method_mismatch",
    };
  }

  if (bodyClientId.length > maxParamBytes || bodySecret.length > maxParamBytes) {
    return {
      ok: false,
      hasBasic: false,
      oauthError: "invalid_client",
      description: "client credential exceeds maximum size",
      failureReason: "invalid_client",
    };
  }

  return {
    ok: true,
    clientId: bodyClientId,
    secret: bodySecret,
    method: assertion !== "" ? "assertion" : bodySecret !== "" ? "post" : "none",
    hasBasic: false,
    assertion,
    assertionType,
  };
}

function normalizeRequestedScope(scopeParam: string): { ok: true; scope: string } | { ok: false } {
  const trimmed = scopeParam.trim();
  if (!trimmed) return { ok: true, scope: OAUTH_SCOPE };
  const tokens = trimmed.split(/\s+/).filter(Boolean);
  if (tokens.length === 0 || tokens.some((token) => token !== OAUTH_SCOPE)) {
    return { ok: false };
  }
  return { ok: true, scope: OAUTH_SCOPE };
}

/** Resolve DCR / managed clients plus URL-based Client ID Metadata Documents (CIMD). */
async function resolveClient(
  clientId: string,
  store: OAuthPublicStore,
  nowSec: number,
  fetchFn: typeof globalThis.fetch,
  maxParamBytes: number,
): Promise<OAuthClientRecord | null> {
  const existing = await store.getClient(clientId);
  if (existing) {
    if (existing.status === "revoked") return null;
    return existing;
  }

  // Preserve ChatGPT's established private_key_jwt flow without an extra
  // metadata fetch; its redirect URI remains constrained by the allowlist.
  if (isChatgptOAuthClientId(clientId)) {
    return {
      client_secret_hash: "",
      redirect_uris: [],
      token_endpoint_auth_method: "none",
      grant_types: ["authorization_code", "refresh_token"],
      scope: OAUTH_SCOPE,
      client_name: "ChatGPT CIMD",
      issued_at: nowSec,
    };
  }

  return resolveCimdClient(clientId, fetchFn, nowSec, maxParamBytes);
}

async function verifyClientSecretAuth(
  client: OAuthClientRecord,
  creds: Extract<ExtractedClientCredentials, { ok: true }>,
): Promise<{ ok: true } | { ok: false; description: string; failureReason: OAuthFailureReason }> {
  if (client.token_endpoint_auth_method === "none") {
    if (creds.method !== "none") {
      return {
        ok: false,
        description: "public client registered with auth_method 'none' must not present a client_secret",
        failureReason: "client_auth_method_mismatch",
      };
    }
    return { ok: true };
  }
  if (client.token_endpoint_auth_method === "client_secret_basic") {
    if (creds.method !== "basic") {
      return {
        ok: false,
        description: "client requires HTTP Basic authentication (client_secret_basic)",
        failureReason: "client_auth_method_mismatch",
      };
    }
  } else if (client.token_endpoint_auth_method === "client_secret_post") {
    if (creds.method !== "post") {
      return {
        ok: false,
        description: "client requires form/body secret authentication (client_secret_post)",
        failureReason: "client_auth_method_mismatch",
      };
    }
  }
  if (!creds.secret || !client.client_secret_hash) {
    return {
      ok: false,
      description: "client authentication failed",
      failureReason: "invalid_client_secret",
    };
  }
  const hash = await sha256Hex(creds.secret);
  if (!timingSafeStringEqual(client.client_secret_hash, hash)) {
    return {
      ok: false,
      description: "client authentication failed",
      failureReason: "invalid_client_secret",
    };
  }
  return { ok: true };
}

// ---------------------------------------------------------------------------
// Endpoint handlers
// ---------------------------------------------------------------------------

interface HandlerCtx {
  identity: OAuthEdgeIdentity;
  legacyIdentity?: OAuthEdgeIdentity;
  store: OAuthPublicStore;
  approvalSecret: string;
  fetchFn: typeof globalThis.fetch;
  nowMs: () => number;
  accessTtlSec: number;
  refreshTtlSec: number;
  codeTtlMs: number;
  maxBodyBytes: number;
  maxQueryBytes: number;
  maxParamBytes: number;
  cors: Record<string, string>;
  json: (payload: unknown, status?: number, extraHeaders?: Record<string, string>) => Response;
}

function tokenError(
  ctx: HandlerCtx,
  error: string,
  description: string,
  status = 400,
  extraHeaders: Record<string, string> = {},
): Response {
  return ctx.json(
    { error, error_description: description },
    status,
    { "cache-control": "no-store", "pragma": "no-cache", ...extraHeaders },
  );
}

function invalidClientResponse(
  ctx: HandlerCtx,
  description: string,
  hasBasic: boolean,
): Response {
  return hasBasic
    ? tokenError(ctx, "invalid_client", description, 401, { "www-authenticate": 'Basic realm="oauth"' })
    : tokenError(ctx, "invalid_client", description, 400);
}

/** Unexpected store/issuance failure — never leaks internal response details. */
function serverError(ctx: HandlerCtx, description: string): Response {
  return ctx.json({ error: "server_error", error_description: description }, 500, { "cache-control": "no-store" });
}

/** RFC 7591 dynamic client registration. */
async function handleRegister(request: Request, ctx: HandlerCtx): Promise<Response> {
  const bodyResult = await readRequestBody(request, ctx.maxBodyBytes);
  if (!bodyResult.ok) {
    return tokenError(
      ctx,
      "invalid_request",
      bodyResult.code === "payload_too_large" ? "request body too large" : "invalid request body",
      bodyResult.code === "payload_too_large" ? 413 : 400,
    );
  }
  const body = bodyResult.value;
  const redirectUrisRaw = body["redirect_uris"];
  const redirectUris = Array.isArray(redirectUrisRaw)
    ? redirectUrisRaw
        .filter((u): u is string => typeof u === "string" && u.length > 0 && u.length <= ctx.maxParamBytes)
        .slice(0, 32) // DO normalizer caps at 32
    : [];
  if (redirectUris.length === 0) {
    return tokenError(ctx, "invalid_client_metadata", "redirect_uris is required");
  }
  for (const uri of redirectUris) {
    if (!validateRegistrationRedirectUri(uri, true)) {
      return tokenError(
        ctx,
        "invalid_client_metadata",
        "redirect_uris must be exact HTTPS URLs (or RFC 8252 127.0.0.1/[::1] loopback) with no fragments, credentials, or wildcards",
      );
    }
  }
  const requestedGrants = Array.isArray(body["grant_types"])
    ? (body["grant_types"] as unknown[]).filter((g): g is string => typeof g === "string")
    : ["authorization_code", "refresh_token"];
  const grantTypes = requestedGrants.filter(
    (g) => g === "authorization_code" || g === "refresh_token",
  );
  const rawAuthMethod = body["token_endpoint_auth_method"];
  if (
    rawAuthMethod !== undefined &&
    rawAuthMethod !== "none" &&
    rawAuthMethod !== "client_secret_post" &&
    rawAuthMethod !== "client_secret_basic"
  ) {
    return tokenError(
      ctx,
      "invalid_client_metadata",
      "token_endpoint_auth_method must be none, client_secret_post, or client_secret_basic",
    );
  }
  const authMethod: "none" | "client_secret_post" | "client_secret_basic" =
    rawAuthMethod === "client_secret_post"
      ? "client_secret_post"
      : rawAuthMethod === "client_secret_basic"
        ? "client_secret_basic"
        : "none";
  const scope =
    typeof body["scope"] === "string" && body["scope"] !== "" && body["scope"].length <= ctx.maxParamBytes
      ? body["scope"]
      : OAUTH_SCOPE;
  const clientName =
    typeof body["client_name"] === "string" && body["client_name"].length <= ctx.maxParamBytes
      ? body["client_name"]
      : undefined;

  const clientId = `dcr-${randomHex(8)}`;
  const clientSecret = randomBase64UrlToken();
  const nowSec = Math.floor(ctx.nowMs() / 1000);
  const persisted = await ctx.store.putClient(clientId, {
    client_secret_hash: await sha256Hex(clientSecret),
    redirect_uris: redirectUris,
    token_endpoint_auth_method: authMethod,
    grant_types: grantTypes,
    scope,
    ...(clientName !== undefined ? { client_name: clientName } : {}),
    issued_at: nowSec,
  }, ctx.nowMs());
  if (!persisted.ok) {
    if (persisted.status === 429) {
      return tokenError(ctx, "temporarily_unavailable", "dynamic client registration capacity reached", 429);
    }
    return serverError(ctx, "client registration failed");
  }

  return ctx.json(
    {
      client_id: clientId,
      client_secret: clientSecret,
      ...(clientName !== undefined ? { client_name: clientName } : {}),
      redirect_uris: redirectUris,
      grant_types: grantTypes,
      token_endpoint_auth_method: authMethod,
      scope,
      client_id_issued_at: nowSec,
      client_secret_expires_at: 0, // never expires
    },
    201,
    { "cache-control": "no-store" },
  );
}

async function issueAuthorizationRedirect(
  ctx: HandlerCtx,
  input: {
    clientId: string;
    connectorId: string;
    grantGeneration: number;
    redirectUri: string;
    codeChallenge: string;
    resource: string;
    state: string;
    nowMs: number;
  },
): Promise<Response> {
  const code = randomBase64UrlToken();
  const codeHash = await hashOpaqueToken(code);
  const persisted = await ctx.store.putCode(
    codeHash,
    {
      client_id: input.clientId,
      connector_id: input.connectorId,
      grant_generation: input.grantGeneration,
      redirect_uri: input.redirectUri,
      code_challenge: input.codeChallenge,
      resource: input.resource,
      expires_at: input.nowMs + ctx.codeTtlMs,
    },
    input.nowMs,
  );
  if (!persisted) return serverError(ctx, "authorization code issuance failed");
  const params = new URLSearchParams({ code, iss: ctx.identity.issuer });
  if (input.state) params.set("state", input.state);
  const sep = input.redirectUri.includes("?") ? "&" : "?";
  return new Response(null, {
    status: 302,
    headers: { ...ctx.cors, location: `${input.redirectUri}${sep}${params.toString()}` },
  });
}

/**
 * Authorization endpoint. Registered/DCR clients do not self-authorize: an
 * unknown grant becomes a short-lived pending fleet-approval request.
 */
async function handleAuthorize(url: URL, ctx: HandlerCtx, acceptLanguage: string | null): Promise<Response> {
  if (url.search.length > ctx.maxQueryBytes) {
    return ctx.json({ error: "invalid_request", error_description: "authorization request too large" }, 400);
  }
  const q = paramsObject(url.searchParams);
  const get = (k: string): string => firstOf(q[k]);
  const redirectUri = get("redirect_uri");
  const state = get("state");
  const clientId = get("client_id");
  const responseType = get("response_type") || "code";
  const codeChallenge = get("code_challenge");
  const codeChallengeMethod = get("code_challenge_method") || "S256";
  const scopeParam = get("scope");
  const resourceParam = get("resource");

  // Bounds on anything echoed into a redirect or matched against a client.
  if (
    redirectUri.length > ctx.maxParamBytes ||
    state.length > ctx.maxParamBytes ||
    clientId.length > ctx.maxParamBytes ||
    codeChallenge.length > ctx.maxParamBytes
  ) {
    return ctx.json({ error: "invalid_request", error_description: "authorization parameter too large" }, 400);
  }

  const nowMs = ctx.nowMs();
  const nowSec = Math.floor(nowMs / 1000);
  const client = await resolveClient(clientId, ctx.store, nowSec, ctx.fetchFn, ctx.maxParamBytes);
  if (!client) {
    // RFC 6749 §4.1.2.1: unknown client / unverifiable redirect_uri → no redirect.
    return ctx.json({ error: "invalid_request", error_description: "unknown client_id" }, 400);
  }
  if (!client.grant_types.includes("authorization_code")) {
    return ctx.json({ error: "unauthorized_client", error_description: "client does not support authorization_code" }, 400);
  }
  if (!redirectUri || !redirectUriAllowed(clientId, client, redirectUri)) {
    return ctx.json(
      { error: "invalid_request", error_description: "redirect_uri is not registered for this client" },
      400,
    );
  }

  const redirect = (params: URLSearchParams): Response => {
    const sep = redirectUri.includes("?") ? "&" : "?";
    return new Response(null, {
      status: 302,
      headers: { ...ctx.cors, location: `${redirectUri}${sep}${params.toString()}` },
    });
  };
  const redirectError = (error: string, description: string): Response => {
    const params = new URLSearchParams({ error, error_description: description });
    if (state) params.set("state", state);
    params.set("iss", ctx.identity.issuer); // RFC 9207 §4 also covers error responses
    return redirect(params);
  };

  if (responseType !== "code") {
    return redirectError("unsupported_response_type", "only response_type=code is supported");
  }
  if (!codeChallenge) {
    return redirectError("invalid_request", "PKCE code_challenge is required (S256)");
  }
  if (codeChallengeMethod !== "S256") {
    return redirectError("invalid_request", "only code_challenge_method=S256 is supported");
  }
  if (scopeParam && scopeParam !== OAUTH_SCOPE) {
    return redirectError("invalid_scope", `unsupported scope '${scopeParam}'`);
  }
  if (
    isChatgptOAuthClientId(clientId)
    && resourceParam
    && resourceParam.replace(/\/+$/, "") === ctx.identity.issuer
  ) {
    return mcpEndpointErrorPage(ctx.identity.issuer, client.client_name);
  }
  const resource = normalizeResource(ctx.identity, resourceParam ?? "");
  if (!resource) {
    return redirectError("invalid_target", "unsupported resource");
  }

  const existingGrant = await ctx.store.getGrant(clientId);
  if (existingGrant?.status === "revoked") {
    // Revoked grant rows are client-wide kill switches. Older rows predate the
    // explicit revocation_scope field, so keep treating them conservatively as
    // client revocations. Connector-instance revoke never writes this row.
    return redirectError("access_denied", "client grant is revoked");
  }

  // A public OAuth client_id identifies an application, not a ChatGPT account.
  // Every fresh authorization request therefore enters owner approval. Exact
  // request retries are reconciled only by request-bound state/PKCE identity.

  const requestId = randomBase64UrlToken();
  const connectorId = `conn_${randomBase64UrlToken().slice(0, 22)}`;
  const authSource = isChatgptOAuthClientId(clientId)
    ? "chatgpt_cimd" as const
    : clientId.startsWith("dcr-")
      ? "dcr" as const
      : "cimd" as const;
  const approvalCode = randomApprovalCode();
  const resumeToken = randomBase64UrlToken();
  const expiresAtMs = nowMs + DEFAULT_APPROVAL_TTL_MS;
  const persisted = await ctx.store.putApproval(
    requestId,
    {
      client_id: clientId,
      connector_id: connectorId,
      auth_source: authSource,
      redirect_uri: redirectUri,
      code_challenge: codeChallenge,
      resource,
      scope: OAUTH_SCOPE,
      state,
      approval_code_hash: await hashOAuthApprovalCode(ctx.approvalSecret, requestId, approvalCode),
      resume_hash: await hashOpaqueToken(`${requestId}:${resumeToken}`),
      created_at_ms: nowMs,
      expires_at_ms: expiresAtMs,
      attempts: 0,
      status: "pending",
    },
    nowMs,
  );
  if (!persisted.ok) {
    if (persisted.code === "duplicate_pending") {
      const existingRequestId = persisted.existing_request_id;
      const existingExpiresAtMs = persisted.expires_at_ms;
      if (existingRequestId && typeof existingExpiresAtMs === "number") {
        return pendingApprovalPage({
          requestId: existingRequestId,
          expiresAtMs: existingExpiresAtMs,
          nowMs,
          clientName: client.client_name,
          redirectUri,
        });
      }
      return serverError(ctx, "duplicate Connector approval could not be resolved safely");
    }
    if (persisted.status === 429) {
      return ctx.json({
        error: "temporarily_unavailable",
        error_description: "Connector approval capacity reached; retry after existing requests expire or are handled",
      }, 429, { "cache-control": "no-store" });
    }
    return serverError(ctx, "connector approval request creation failed");
  }
  return approvalPage({
    issuer: ctx.identity.issuer,
    requestId,
    code: approvalCode,
    resumeToken,
    expiresAtMs,
    clientName: client.client_name,
    redirectUri: redirectUri,
    locale: approvalLocale(acceptLanguage),
  });
}

async function handleAuthorizePoll(url: URL, ctx: HandlerCtx): Promise<Response> {
  const requestId = url.searchParams.get("request_id") ?? "";
  const resumeToken = url.searchParams.get("resume_token") ?? "";
  if (!requestId || !resumeToken || requestId.length > ctx.maxParamBytes || resumeToken.length > ctx.maxParamBytes) {
    return ctx.json({ status: "error", message: "invalid approval resume request" }, 400, { "cache-control": "no-store" });
  }
  const nowMs = ctx.nowMs();
  const result = await ctx.store.consumeApproval(
    requestId,
    await hashOpaqueToken(`${requestId}:${resumeToken}`),
    nowMs,
  );
  if (!result.ok) {
    if (result.code === "pending") return ctx.json({ status: "pending" }, 202, { "cache-control": "no-store" });
    const status = result.code === "invalid_resume" ? 403 : result.code === "locked" ? 423 : 410;
    return ctx.json({ status: "error", code: result.code, message: "approval failed, expired, or was already consumed" }, status, { "cache-control": "no-store" });
  }
  if (!result.record.connector_id) return serverError(ctx, "approved Connector identity is missing");
  const connector = await ctx.store.getConnector(result.record.connector_id);
  if (!connector || connector.status !== "active" || connector.client_id !== result.record.client_id) {
    return serverError(ctx, "approved Connector grant is unavailable");
  }
  const redirect = await issueAuthorizationRedirect(ctx, {
    clientId: result.record.client_id,
    connectorId: connector.connector_id,
    grantGeneration: connector.grant_generation,
    redirectUri: result.record.redirect_uri,
    codeChallenge: result.record.code_challenge,
    resource: result.record.resource,
    state: result.record.state,
    nowMs,
  });
  const location = redirect.headers.get("location");
  if (!location) return serverError(ctx, "authorization redirect creation failed");
  return ctx.json({ status: "approved", redirect: location }, 200, { "cache-control": "no-store" });
}

/** RFC 6749 token endpoint: authorization_code + refresh_token (rotating) + client_credentials. */
async function handleToken(request: Request, ctx: HandlerCtx): Promise<Response> {
  const bodyResult = await readRequestBody(request, ctx.maxBodyBytes);
  if (!bodyResult.ok) {
    return tokenError(
      ctx,
      "invalid_request",
      bodyResult.code === "payload_too_large" ? "request body too large" : "invalid request body",
      bodyResult.code === "payload_too_large" ? 413 : 400,
    );
  }
  const body = bodyResult.value;
  const first = (k: string): string => firstOf(body[k]);
  const grantType = first("grant_type");
  const nowMs = ctx.nowMs();
  const nowSec = Math.floor(nowMs / 1000);
  const rawCodeForDiag = grantType === "authorization_code" ? first("code") : "";
  const codeHashForDiagPromise =
    rawCodeForDiag && rawCodeForDiag.length <= ctx.maxParamBytes
      ? hashOpaqueToken(rawCodeForDiag)
      : null;

  const recordDiagFailure = async (reason: OAuthFailureReason): Promise<void> => {
    if (!codeHashForDiagPromise || !ctx.store.recordTokenExchangeFailure) return;
    try {
      await ctx.store.recordTokenExchangeFailure(await codeHashForDiagPromise, reason, nowMs);
    } catch {
      // Diagnostic recording is best-effort and never masks OAuth responses.
    }
  };

  const creds = extractClientCredentials(request, first, ctx.maxParamBytes);
  if (!creds.ok) {
    await recordDiagFailure(creds.failureReason);
    return creds.oauthError === "invalid_client"
      ? invalidClientResponse(ctx, creds.description, creds.hasBasic)
      : tokenError(ctx, "invalid_request", creds.description, 400);
  }
  const clientId = creds.clientId;

  const requestedResource = first("resource") ?? "";
  let resource = normalizeResource(ctx.identity, requestedResource);
  let legacyResource: string | undefined;
  if (!resource && grantType === "refresh_token" && ctx.legacyIdentity) {
    // An existing Connector may still refresh against its pre-1.0 workers.dev
    // resource. Accept only that exact proven alias, then mint the replacement
    // pair for the canonical custom-domain resource so it migrates in place.
    if (normalizeResource(ctx.legacyIdentity, requestedResource)) {
      resource = ctx.identity.resource;
      legacyResource = ctx.legacyIdentity.resource;
    }
  }
  if (!resource) {
    await recordDiagFailure("resource_mismatch");
    return tokenError(
      ctx,
      "invalid_target",
      `resource must be ${ctx.identity.issuer} or ${ctx.identity.resource}`,
    );
  }

  const client = clientId ? await resolveClient(clientId, ctx.store, nowSec, ctx.fetchFn, ctx.maxParamBytes) : null;
  if (!clientId || !client) {
    await recordDiagFailure("invalid_client");
    return invalidClientResponse(ctx, "unknown client_id", creds.hasBasic);
  }

  // CIMD private_key_jwt (OpenAI): verify client_assertion against ChatGPT JWKS.
  if (creds.method === "assertion") {
    if (creds.assertionType && creds.assertionType !== JWT_BEARER) {
      await recordDiagFailure("client_auth_method_mismatch");
      return invalidClientResponse(ctx, "unsupported client_assertion_type", false);
    }
    if (creds.assertion.length > ctx.maxParamBytes || clientId.length > ctx.maxParamBytes) {
      await recordDiagFailure("invalid_client");
      return invalidClientResponse(ctx, "client_assertion too large", false);
    }
    if (!isChatgptOAuthClientId(clientId)) {
      await recordDiagFailure("client_auth_method_mismatch");
      return invalidClientResponse(ctx, "client_assertion requires CIMD client_id", false);
    }
    const verdict = await verifyChatgptPrivateKeyJwt(
      creds.assertion,
      clientId,
      ctx.identity.issuer,
      nowSec,
      ctx.fetchFn,
      grantType === "refresh_token" && ctx.legacyIdentity
        ? [ctx.legacyIdentity.issuer, `${ctx.legacyIdentity.issuer}/oauth/token`]
        : [],
    );
    if (!verdict.ok) {
      await recordDiagFailure("invalid_client_secret");
      return invalidClientResponse(ctx, "client_assertion verification failed", false);
    }
  } else {
    const secretVerdict = await verifyClientSecretAuth(client, creds);
    if (!secretVerdict.ok) {
      await recordDiagFailure(secretVerdict.failureReason);
      return invalidClientResponse(ctx, secretVerdict.description, creds.hasBasic);
    }
  }

  const tokenHeaders = { "cache-control": "no-store", "pragma": "no-cache" };

  if (grantType === "client_credentials") {
    const scopeCheck = normalizeRequestedScope(first("scope"));
    if (!client.grant_types.includes("client_credentials")) {
      return tokenError(ctx, "unauthorized_client", "client_credentials is not enabled for this client");
    }
    if (client.token_endpoint_auth_method !== "client_secret_post" || creds.method === "assertion") {
      return invalidClientResponse(ctx, "automation clients require client_secret authentication", creds.hasBasic);
    }
    if (!scopeCheck.ok) {
      return tokenError(ctx, "invalid_scope", `unsupported scope '${first("scope")}'`);
    }
    const token = await ctx.store.issueAutomationAccess({
      client_id: clientId,
      resource,
      now_sec: nowSec,
      access_ttl_sec: Math.min(ctx.accessTtlSec, AUTOMATION_ACCESS_TTL_S),
    });
    if (!token) return tokenError(ctx, "invalid_grant", "automation client is revoked or not authorized");
    return ctx.json(token, 200, tokenHeaders);
  }

  if (grantType === "authorization_code") {
    if (!client.grant_types.includes("authorization_code")) {
      await recordDiagFailure("invalid_client");
      return tokenError(ctx, "unauthorized_client", "client does not support authorization_code");
    }
    const code = first("code");
    const redirectUri = first("redirect_uri");
    const codeVerifier = first("code_verifier");
    const scopeParam = first("scope");
    const scopeCheck = normalizeRequestedScope(scopeParam);
    if (!scopeCheck.ok) {
      await recordDiagFailure("scope_not_supported");
      return tokenError(ctx, "invalid_scope", `unsupported scope '${scopeParam}'`);
    }
    if (!code || code.length > ctx.maxParamBytes) {
      return tokenError(ctx, "invalid_grant", "code is required");
    }
    const codeHash = await (codeHashForDiagPromise ?? hashOpaqueToken(code));
    const consumed = await ctx.store.consumeCode(codeHash, nowMs); // one-use: consumed before validation
    if (!consumed.ok) {
      await recordDiagFailure(
        consumed.code === "expired" ? "authorization_code_expired" : "authorization_code_consumed",
      );
      return tokenError(
        ctx,
        "invalid_grant",
        consumed.code === "expired" ? "authorization code expired" : "unknown or already-used authorization code",
      );
    }
    const entry = consumed.record;
    if (nowMs > entry.expires_at) {
      await recordDiagFailure("authorization_code_expired");
      return tokenError(ctx, "invalid_grant", "authorization code expired");
    }
    if (!timingSafeStringEqual(entry.client_id, clientId)) {
      await recordDiagFailure("invalid_client");
      return tokenError(ctx, "invalid_grant", "code was issued to a different client");
    }
    if (!timingSafeStringEqual(entry.redirect_uri, redirectUri)) {
      await recordDiagFailure("redirect_uri_mismatch");
      return tokenError(ctx, "invalid_grant", "redirect_uri mismatch");
    }
    if (!timingSafeStringEqual(entry.resource, resource)) {
      await recordDiagFailure("resource_mismatch");
      return tokenError(ctx, "invalid_target", "resource mismatch");
    }
    if (!codeVerifier) {
      await recordDiagFailure("pkce_verifier_missing");
      return tokenError(ctx, "invalid_grant", "PKCE verification failed");
    }
    if (!(await verifyPkceS256(codeVerifier, entry.code_challenge))) {
      await recordDiagFailure("pkce_verification_failed");
      return tokenError(ctx, "invalid_grant", "PKCE verification failed");
    }
    if (!entry.connector_id || !entry.grant_generation) {
      await recordDiagFailure("token_issue_failed");
      return tokenError(ctx, "invalid_grant", "authorization code is missing Connector grant identity");
    }
    const pair = await ctx.store.issueTokens({
      client_id: clientId,
      connector_id: entry.connector_id,
      grant_generation: entry.grant_generation,
      resource,
      now_sec: nowSec,
      access_ttl_sec: ctx.accessTtlSec,
      refresh_ttl_sec: ctx.refreshTtlSec,
    });
    if (!pair) {
      const conn = await ctx.store.getConnector(entry.connector_id);
      await recordDiagFailure(conn?.status === "revoked" ? "grant_revoked" : "token_issue_failed");
      return tokenError(ctx, "server_error", "token issuance failed");
    }
    return ctx.json(pair, 200, tokenHeaders);
  }

  if (grantType === "refresh_token") {
    if (!client.grant_types.includes("refresh_token")) {
      return tokenError(ctx, "unauthorized_client", "client does not support refresh_token");
    }
    const rt = first("refresh_token");
    if (!rt) {
      return tokenError(ctx, "invalid_grant", "refresh_token is required");
    }
    const rtHash = await hashOpaqueToken(rt);
    // Atomic rotate + ownership check + issue inside the DO; old token is
    // rejected on replay. Failures collapse to the DO's generic invalid_grant.
    const pair = await ctx.store.exchangeRefresh({
      hash: rtHash,
      client_id: clientId,
      resource,
      now_sec: nowSec,
      access_ttl_sec: ctx.accessTtlSec,
      refresh_ttl_sec: ctx.refreshTtlSec,
      ...(legacyResource ? { legacy_resource: legacyResource } : {}),
    });
    if (!pair) {
      return tokenError(ctx, "invalid_grant", "unknown, expired or already-used refresh_token");
    }
    return ctx.json(pair, 200, tokenHeaders);
  }

  return tokenError(ctx, "unsupported_grant_type", `unsupported grant_type '${grantType}'`);
}

/** RFC 7009 token revocation. Token possession identifies the exact Connector instance. */
async function handleRevoke(request: Request, ctx: HandlerCtx): Promise<Response> {
  const bodyResult = await readRequestBody(request, ctx.maxBodyBytes);
  if (!bodyResult.ok) {
    return ctx.json(
      {
        error: "invalid_request",
        error_description: bodyResult.code === "payload_too_large" ? "request body too large" : "invalid request body",
      },
      bodyResult.code === "payload_too_large" ? 413 : 400,
      { "cache-control": "no-store" },
    );
  }

  const first = (k: string): string => firstOf(bodyResult.value[k]);
  const token = first("token");
  const creds = extractClientCredentials(request, first, ctx.maxParamBytes);
  if (!creds.ok) {
    return creds.oauthError === "invalid_client"
      ? ctx.json(
          { error: "invalid_client", error_description: creds.description },
          401,
          { "cache-control": "no-store", ...(creds.hasBasic ? { "www-authenticate": 'Basic realm="oauth"' } : {}) },
        )
      : ctx.json(
          { error: "invalid_request", error_description: creds.description },
          400,
          { "cache-control": "no-store" },
        );
  }
  const clientId = creds.clientId;
  if (!token || !clientId || token.length > 16384 || clientId.length > ctx.maxParamBytes) {
    return ctx.json(
      { error: "invalid_request", error_description: "token and client_id are required" },
      400,
      { "cache-control": "no-store" },
    );
  }

  const nowSec = Math.floor(ctx.nowMs() / 1000);
  const client = await resolveClient(clientId, ctx.store, nowSec, ctx.fetchFn, ctx.maxParamBytes);
  if (!client) {
    return ctx.json(
      { error: "invalid_client" },
      401,
      { "cache-control": "no-store", ...(creds.hasBasic ? { "www-authenticate": 'Basic realm="oauth"' } : {}) },
    );
  }
  if (creds.method === "assertion") {
    if (
      (creds.assertionType && creds.assertionType !== JWT_BEARER) ||
      !isChatgptOAuthClientId(clientId) ||
      creds.assertion.length > ctx.maxParamBytes
    ) {
      return ctx.json({ error: "invalid_client" }, 401, { "cache-control": "no-store" });
    }
    const verdict = await verifyChatgptPrivateKeyJwt(
      creds.assertion,
      clientId,
      ctx.identity.issuer,
      nowSec,
      ctx.fetchFn,
      [`${ctx.identity.issuer}/oauth/revoke`],
    );
    if (!verdict.ok) {
      return ctx.json({ error: "invalid_client" }, 401, { "cache-control": "no-store" });
    }
  } else {
    const secretVerdict = await verifyClientSecretAuth(client, creds);
    if (!secretVerdict.ok) {
      return ctx.json(
        { error: "invalid_client" },
        401,
        { "cache-control": "no-store", ...(creds.hasBasic ? { "www-authenticate": 'Basic realm="oauth"' } : {}) },
      );
    }
  }

  // RFC 7009 requires unknown/already-revoked tokens to be indistinguishable
  // from successful revocation. The DO verifies client_id against token
  // ownership before mutating anything.
  await ctx.store.revokeToken(
    token,
    clientId,
    `oauth:revocation:${clientId}`,
    ctx.nowMs(),
  );
  return ctx.json({}, 200, { "cache-control": "no-store" });
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/**
 * Handle one public OAuth HTTP request. Returns a Response for paths this
 * handler owns (discovery, DCR aliases, /oauth/authorize, /oauth/token, plus
 * CORS OPTIONS on those paths) and `null` for everything else so a caller
 * (index.ts) can fall through to its own routing.
 */
export async function handleOAuthPublic(
  request: Request,
  options: OAuthPublicOptions,
): Promise<Response | null> {
  const url = new URL(request.url);
  const path = url.pathname;
  if (!isOwnedPath(path)) return null;

  const identity = options.identity;
  const store = options.store;
  const cors = corsHeaders();
  const maxBodyBytes = options.maxBodyBytes ?? DEFAULT_MAX_BODY_BYTES;
  const nowMs = options.nowMs ?? Date.now;
  const fetchFn = options.fetchFn ?? globalThis.fetch;
  const serverName = options.serverName ?? DEFAULT_SERVER_NAME;
  const serverVersion = options.serverVersion ?? DEFAULT_SERVER_VERSION;
  const accessTtlSec = options.accessTokenTtlSec ?? DEFAULT_ACCESS_TTL_S;
  const refreshTtlSec = options.refreshTokenTtlSec ?? DEFAULT_REFRESH_TTL_S;
  const codeTtlMs = options.codeTtlMs ?? DEFAULT_CODE_TTL_MS;
  const maxQueryBytes = options.maxQueryBytes ?? DEFAULT_MAX_QUERY_BYTES;
  const maxParamBytes = options.maxParamBytes ?? DEFAULT_MAX_PARAM_BYTES;
  const hctx: HandlerCtx = {
    identity,
    ...(options.legacyIdentity ? { legacyIdentity: options.legacyIdentity } : {}),
    store,
    approvalSecret: options.approvalSecret,
    fetchFn,
    nowMs,
    accessTtlSec,
    refreshTtlSec,
    codeTtlMs,
    maxBodyBytes,
    maxQueryBytes,
    maxParamBytes,
    cors,
    json: (payload, status = 200, extra = {}) =>
      new Response(JSON.stringify(payload), {
        status,
        headers: { ...cors, "content-type": "application/json", ...extra },
      }),
  };

  // CORS preflight on any owned path.
  if (request.method === "OPTIONS") {
    return new Response(null, { status: 204, headers: cors });
  }

  if (request.method === "GET") {
    if (METADATA_PATHS.has(path)) {
      return hctx.json(oauthEdgeMetadata(identity));
    }
    if (PROTECTED_RESOURCE_PATHS.has(path)) {
      const which = PROTECTED_RESOURCE_PATHS.get(path)!;
      const resource = which === "issuer" ? identity.issuer : identity.resource;
      return hctx.json(protectedResourceEdgeMetadata(identity, resource));
    }
    if (path === MCP_JSON_PATH) {
      return hctx.json(mcpServerCardMetadata(identity, serverName, serverVersion));
    }
    if (path === AUTHORIZE_PATH) {
      return handleAuthorize(url, hctx, request.headers.get("accept-language"));
    }
    if (path === AUTHORIZE_POLL_PATH) {
      return handleAuthorizePoll(url, hctx);
    }
    return null;
  }

  if (request.method === "POST") {
    if (REGISTER_PATHS.has(path)) {
      return handleRegister(request, hctx);
    }
    if (path === TOKEN_PATH) {
      return handleToken(request, hctx);
    }
    if (path === REVOKE_PATH) {
      return handleRevoke(request, hctx);
    }
    return null;
  }

  return null;
}

// ---------------------------------------------------------------------------
// Store adapter over the OAUTH_STORE_DO internal HTTP API
// ---------------------------------------------------------------------------

/**
 * Adapter that drives the existing `OAUTH_STORE_DO` internal HTTP API. Pass a
 * DO stub (`env.OAUTH_STORE_DO.get(env.OAUTH_STORE_DO.idFromName("oauth-v1"))`)
 * or any object whose `.fetch` routes these paths. No secondary state.
 */
export function createOAuthPublicStore(stub: DoStub): OAuthPublicStore {
  const internal = async (path: string, body: unknown): Promise<Response> => {
    return stub.fetch(
      new Request(`https://oauth.internal${path}`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(body),
      }),
    );
  };

  const tokenPair = async (resp: Response): Promise<IssuedTokenPair | null> => {
    if (!resp.ok) return null;
    const data = (await resp.json()) as {
      ok?: boolean;
      token?: IssuedTokenPair & { key_id?: string };
    };
    if (!data.ok || !data.token) return null;
    const { key_id: _keyId, ...pair } = data.token; // strip DO-only key_id
    return pair;
  };

  const accessToken = async (resp: Response): Promise<IssuedAccessToken | null> => {
    if (!resp.ok) return null;
    const data = (await resp.json()) as {
      ok?: boolean;
      token?: IssuedAccessToken & { key_id?: string };
    };
    if (!data.ok || !data.token) return null;
    const { key_id: _keyId, ...token } = data.token;
    return token;
  };

  return {
    async getClient(clientId) {
      const resp = await internal("/internal/oauth/client/get", { client_id: clientId });
      if (!resp.ok) return null;
      const data = (await resp.json()) as { ok?: boolean; record?: OAuthClientRecord };
      return data.record ?? null;
    },
    async putClient(clientId, record, nowMs) {
      const resp = await internal("/internal/oauth/client/put", { client_id: clientId, record, now_ms: nowMs });
      if (resp.ok) return { ok: true };
      const data = (await resp.json().catch(() => null)) as { code?: string } | null;
      return { ok: false, code: data?.code ?? "client_put_failed", status: resp.status };
    },
    async putCode(hash, record, nowMs) {
      const resp = await internal("/internal/oauth/code/put", { hash, record, now_ms: nowMs });
      return resp.ok;
    },
    async consumeCode(hash, nowMs) {
      const resp = await internal("/internal/oauth/code/consume", { hash, now_ms: nowMs });
      if (!resp.ok) {
        const data = (await resp.json().catch(() => null)) as { code?: string } | null;
        return { ok: false, code: data?.code === "expired" ? "expired" : "not_found" };
      }
      const data = (await resp.json()) as { ok?: boolean; record?: OAuthCodeRecord };
      return data.record ? { ok: true, record: data.record } : { ok: false, code: "not_found" };
    },
    async putApproval(requestId, record, nowMs) {
      const resp = await internal("/internal/oauth/approval/put", {
        request_id: requestId,
        record,
        now_ms: nowMs,
      });
      if (resp.ok) return { ok: true };
      const data = (await resp.json().catch(() => null)) as {
        code?: string;
        existing_request_id?: string;
        expires_at_ms?: number;
      } | null;
      return {
        ok: false,
        code: data?.code ?? "approval_put_failed",
        status: resp.status,
        ...(typeof data?.existing_request_id === "string" ? { existing_request_id: data.existing_request_id } : {}),
        ...(typeof data?.expires_at_ms === "number" ? { expires_at_ms: data.expires_at_ms } : {}),
      };
    },
    async getApproval(requestId, nowMs) {
      const resp = await internal("/internal/oauth/approval/get", {
        request_id: requestId,
        now_ms: nowMs,
      });
      if (!resp.ok) return null;
      const data = (await resp.json()) as { ok?: boolean; record?: OAuthApprovalRecord };
      return data.record ?? null;
    },
    async approveApproval(requestId, codeHash, approver, nowMs) {
      const resp = await internal("/internal/oauth/approval/approve", {
        request_id: requestId,
        code_hash: codeHash,
        approver,
        now_ms: nowMs,
      });
      if (!resp.ok) {
        const data = (await resp.json().catch(() => null)) as { code?: string } | null;
        const allowed = new Set(["expired", "invalid_code", "locked"]);
        const code = data?.code && allowed.has(data.code) ? data.code : "not_found";
        return { ok: false, code } as ApproveApprovalResult;
      }
      const data = (await resp.json()) as { ok?: boolean; record?: OAuthApprovalRecord };
      return data.record ? { ok: true, record: data.record } : { ok: false, code: "not_found" };
    },
    async consumeApproval(requestId, resumeHash, nowMs) {
      const resp = await internal("/internal/oauth/approval/consume", {
        request_id: requestId,
        resume_hash: resumeHash,
        now_ms: nowMs,
      });
      const data = (await resp.json().catch(() => null)) as {
        ok?: boolean;
        code?: string;
        record?: OAuthApprovalRecord;
      } | null;
      if (data?.record) return { ok: true, record: data.record };
      // 202 is intentionally used by the DO for a still-pending approval, but
      // Fetch classifies every 2xx response as ok=true. Preserve the semantic
      // status instead of accidentally collapsing 202 into not_found/410.
      const allowed = new Set(["expired", "pending", "locked", "invalid_resume"]);
      const code = data?.code && allowed.has(data.code) ? data.code : "not_found";
      return { ok: false, code } as ConsumeApprovalResult;
    },
    async getGrant(clientId) {
      const resp = await internal("/internal/oauth/grant/get", { client_id: clientId });
      if (!resp.ok) return null;
      const data = (await resp.json()) as { ok?: boolean; record?: OAuthConnectorGrantRecord };
      return data.record ?? null;
    },
    async setWebChatControlGrant(input) {
      const resp = await internal("/internal/oauth/grant/webchat-control", input);
      if (!resp.ok) return null;
      const data = (await resp.json()) as { ok?: boolean; record?: OAuthConnectorGrantRecord };
      return data.record ?? null;
    },
    async pageAssistOrphans(input) {
      const resp = await internal("/internal/oauth/grant/page-assist-orphans", input);
      const body = (await resp.json().catch(() => ({ ok: false, code: "invalid_response" }))) as Record<string, unknown>;
      return { status: resp.status, body };
    },
    async pageAssistMigrate(input) {
      const resp = await internal("/internal/oauth/grant/page-assist-migrate", input);
      const body = (await resp.json().catch(() => ({ ok: false, code: "invalid_response" }))) as Record<string, unknown>;
      return { status: resp.status, body };
    },
    async pageAssistMigrateReject(input) {
      const resp = await internal("/internal/oauth/grant/page-assist-migrate-reject", input);
      const body = (await resp.json().catch(() => ({ ok: false, code: "invalid_response" }))) as Record<string, unknown>;
      return { status: resp.status, body };
    },
    async setPageAssistGrant(input) {
      const resp = await internal("/internal/oauth/grant/page-assist", input);
      // #721: the DO answers with a precise reason (not_found / revoked /
      // capacity / invalid_record). Collapsing every non-2xx into null made a
      // mistyped connector id indistinguishable from a revoked grant or a full
      // grant record, so keep the status and the code.
      const body = (await resp.json().catch(() => ({ ok: false, code: "invalid_response" }))) as Record<string, unknown>;
      if (!resp.ok) {
        return {
          ok: false,
          status: resp.status,
          code: typeof body.code === "string" ? body.code : "page_assist_grant_update_failed",
        };
      }
      const record = (body as { record?: OAuthConnectorGrantRecord }).record;
      if (!record) {
        return { ok: false, status: 502, code: "page_assist_grant_update_failed" };
      }
      return { ok: true, status: resp.status, record };
    },
    async revokeGrant(clientId, revokedBy, nowMs) {
      const resp = await internal("/internal/oauth/grant/revoke", {
        client_id: clientId,
        revoked_by: revokedBy,
        now_ms: nowMs,
      });
      return resp.ok;
    },
    async getConnector(connectorId) {
      const resp = await internal("/internal/oauth/connector/get", { connector_id: connectorId });
      if (!resp.ok) return null;
      const data = (await resp.json()) as { connector?: OAuthConnectorRecord };
      return data.connector ?? null;
    },
    async findActiveConnectorByClient(clientId) {
      const resp = await internal("/internal/oauth/connector/find-active", { client_id: clientId });
      if (!resp.ok) return null;
      const data = (await resp.json()) as { connector?: OAuthConnectorRecord };
      return data.connector ?? null;
    },
    async listConnectors() {
      const resp = await internal("/internal/oauth/connector/list", {});
      if (!resp.ok) return [];
      const data = (await resp.json()) as { connectors?: OAuthConnectorRecord[] };
      return Array.isArray(data.connectors) ? data.connectors : [];
    },
    async connectorInventory() {
      const resp = await internal("/internal/oauth/connector/inventory", {});
      if (!resp.ok) return { ok: false, code: "connector_inventory_unavailable" };
      return await resp.json() as Record<string, unknown>;
    },
    async revokeConnector(connectorId, revokedBy, nowMs) {
      const resp = await internal("/internal/oauth/connector/revoke", {
        connector_id: connectorId,
        revoked_by: revokedBy,
        now_ms: nowMs,
      });
      return resp.ok;
    },
    async revokeClientConnectors(clientId, revokedBy, nowMs) {
      const resp = await internal("/internal/oauth/connector/revoke-client", {
        client_id: clientId,
        revoked_by: revokedBy,
        now_ms: nowMs,
      });
      return resp.ok;
    },
    async revokeToken(token, clientId, revokedBy, nowMs) {
      const resp = await internal("/internal/oauth/token/revoke", {
        token,
        ...(clientId ? { client_id: clientId } : {}),
        revoked_by: revokedBy,
        now_ms: nowMs,
      });
      return resp.ok;
    },
    async issueTokens(input) {
      const resp = await internal("/internal/oauth/token/issue", {
        client_id: input.client_id,
        ...(input.connector_id
          ? { connector_id: input.connector_id, grant_generation: input.grant_generation }
          : {}),
        resource: input.resource,
        now_sec: input.now_sec,
        access_ttl_sec: input.access_ttl_sec,
        refresh_ttl_sec: input.refresh_ttl_sec,
      });
      return tokenPair(resp);
    },
    async issueAutomationAccess(input) {
      const resp = await internal("/internal/oauth/automation/token/issue", {
        client_id: input.client_id,
        resource: input.resource,
        now_sec: input.now_sec,
        access_ttl_sec: input.access_ttl_sec,
      });
      return accessToken(resp);
    },
    async exchangeRefresh(input) {
      const resp = await internal("/internal/oauth/refresh/exchange", {
        hash: input.hash,
        client_id: input.client_id,
        resource: input.resource,
        now_sec: input.now_sec,
        access_ttl_sec: input.access_ttl_sec,
        refresh_ttl_sec: input.refresh_ttl_sec,
        ...(input.legacy_resource ? { legacy_resource: input.legacy_resource } : {}),
      });
      return tokenPair(resp);
    },
    async recordTokenExchangeFailure(codeHash, reason, nowMs) {
      await internal("/internal/oauth/token/observe-failure", {
        code_hash: codeHash,
        reason,
        now_ms: nowMs,
      });
    },
  };
}