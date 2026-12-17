import { test } from "node:test";
import assert from "node:assert/strict";
import {
  handleOAuthPublic,
  createOAuthPublicStore,
} from "../dist/oauth-public.js";
import { OAuthStoreDO } from "../dist/oauth-store-do.js";
import {
  createOAuthIdentity,
  createRs256AccessTokenVerifier,
  hashOAuthApprovalCode,
  hashOpaqueToken,
  oauthEdgeMetadata,
  protectedResourceEdgeMetadata,
} from "../dist/oauth-edge.js";

// ---------------------------------------------------------------------------
// Harness: a REAL OAuthStoreDO over an in-memory StorageMock. The handler
// drives it through createOAuthPublicStore(stub), which proxies to the DO's
// internal HTTP API — no real files, no secondary state, no network.
// ---------------------------------------------------------------------------

class StorageMock {
  map = new Map();
  async get(key) { return this.map.get(key); }
  async put(key, value) { this.map.set(key, structuredClone(value)); }
  async delete(key) { return this.map.delete(key); }
  async list(opts = {}) {
    const out = new Map();
    const prefix = opts.prefix ?? "";
    for (const [k, v] of this.map) if (k.startsWith(prefix)) out.set(k, structuredClone(v));
    return out;
  }
  async transaction(fn) { return fn(this); }
}

const ISSUER = "https://herdr-mcp.example.com";
const IDENTITY = createOAuthIdentity(ISSUER);
const NOW_MS = 1_700_000_000_000;
const NOW_SEC = Math.floor(NOW_MS / 1000);
const APPROVAL_SECRET = "test-fleet-approval-secret-not-for-production";

function makeOptions(overrides = {}) {
  const storage = new StorageMock();
  const instance = new OAuthStoreDO({ storage }, { OAUTH_ISSUER: ISSUER });
  const stub = { fetch: (r) => instance.fetch(r) };
  const store = createOAuthPublicStore(stub);
  return {
    identity: IDENTITY,
    store,
    approvalSecret: APPROVAL_SECRET,
    nowMs: () => NOW_MS,
    serverName: "herdr-mcp",
    serverVersion: "0.3.26",
    __do: instance, // test-only access to the DO signing endpoint
    ...overrides,
  };
}

// --- request builders -------------------------------------------------------

function GET(path, opts, { headers = {} } = {}) {
  return handleOAuthPublic(new Request(`https://x.example${path}`, { headers }), opts);
}

function POST(path, body, opts, { form = false, headers = {} } = {}) {
  const init = { method: "POST", headers: { ...headers } };
  if (form) {
    init.headers["content-type"] = "application/x-www-form-urlencoded";
    init.body = new URLSearchParams(body).toString();
  } else {
    init.headers["content-type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  return handleOAuthPublic(new Request(`https://x.example${path}`, init), opts);
}

// --- crypto helpers ---------------------------------------------------------

const enc = new TextEncoder();

function b64url(bytes) {
  let s = "";
  for (const b of bytes) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

async function sha256Hex(s) {
  const d = await crypto.subtle.digest("SHA-256", enc.encode(s));
  return Array.from(new Uint8Array(d)).map((b) => b.toString(16).padStart(2, "0")).join("");
}

async function s256Challenge(verifier) {
  if (!/^[A-Za-z0-9\-._~]{43,128}$/.test(verifier)) throw new Error("bad verifier");
  const d = await crypto.subtle.digest("SHA-256", enc.encode(verifier));
  return b64url(new Uint8Array(d));
}

/** DCR a client, return { client_id, client_secret }. */
async function registerClient(opts, overrides = {}) {
  const resp = await POST("/oauth/register", {
    redirect_uris: ["https://app.example/cb"],
    token_endpoint_auth_method: "client_secret_post",
    ...overrides,
  }, opts);
  assert.equal(resp.status, 201);
  return resp.json();
}

async function pendingAuthorization(opts, client_id, redirect_uri = "https://app.example/cb", state = "st") {
  const verifier = "E".repeat(43) + "zZ-._";
  const challenge = await s256Challenge(verifier);
  const qs = new URLSearchParams({
    client_id, redirect_uri, response_type: "code",
    code_challenge: challenge, code_challenge_method: "S256", state,
  });
  const resp = await GET(`/oauth/authorize?${qs}`, opts);
  const unexpectedBody = resp.status === 200 ? "" : await resp.clone().text();
  assert.equal(
    resp.status,
    200,
    `unapproved connector should receive the approval page, not an OAuth code; body=${unexpectedBody}`,
  );
  assert.match(resp.headers.get("content-type") ?? "", /^text\/html/);
  const html = await resp.text();
  const requestId = /const requestId="([A-Za-z0-9_-]+)";/.exec(html)?.[1];
  const resumeToken = /const resumeToken="([A-Za-z0-9_-]+)";/.exec(html)?.[1];
  const approvalCode = /<div class="approval-code">(\d{6})<\/div>/.exec(html)?.[1];
  assert.ok(requestId, "approval page should expose request id");
  assert.ok(resumeToken, "approval page should carry an opaque resume token for same-page polling");
  assert.ok(approvalCode, "approval page should expose the one-time six-digit code");
  assert.ok(html.includes(`herdr-mcp connector approve ${requestId}`));
  assert.match(html, /id="copy-command"/);
  assert.match(html, /id="continue-link"/);
  assert.match(html, /Return to (?:this app|<strong>[^<]*<\/strong>|[A-Za-z][A-Za-z0-9 .]*(?: · )?)/);
  assert.match(html, /window\.location\.assign\(approvedRedirect\)/);
  assert.match(html, /navigator\.clipboard/);
  assert.match(html, /document\.execCommand\('copy'\)/);
  assert.match(html, /computer already enrolled in this Worker/);
  assert.match(html, /visible CLI prompt/);
  assert.match(html, /unknown command (?:'|&#39;)connector(?:'|&#39;), update herdr-mcp/);
  assert.doesNotMatch(html, /no-echo prompt/);
  assert.match(html, /Approval grants ordinary MCP access|Approving grants ordinary MCP access/);
  assert.match(html, /If you didn(?:'|&#39;)t start this request, close this page\./);
  assert.doesNotMatch(html, /another Herdr WebChat/);
  assert.match(resp.headers.get("content-security-policy") ?? "", /frame-ancestors 'none'/);
  assert.match(resp.headers.get("content-security-policy") ?? "", /style-src 'unsafe-inline'/);
  assert.match(resp.headers.get("content-security-policy") ?? "", /script-src 'self' 'unsafe-inline'/);
  assert.equal(resp.headers.get("x-frame-options"), "DENY");
  return { requestId, resumeToken, approvalCode, verifier, challenge, state };
}

async function approvePending(opts, pending, approver = "device:dev_owner") {
  const approved = await opts.store.approveApproval(
    pending.requestId,
    await hashOAuthApprovalCode(APPROVAL_SECRET, pending.requestId, pending.approvalCode),
    approver,
    NOW_MS,
  );
  assert.equal(approved.ok, true, "fleet approval should succeed");
  const poll = await GET(`/oauth/authorize/poll?${new URLSearchParams({
    request_id: pending.requestId,
    resume_token: pending.resumeToken,
  })}`, opts);
  assert.equal(poll.status, 200);
  const body = await poll.json();
  assert.equal(body.status, "approved");
  const loc = new URL(body.redirect);
  return { code: loc.searchParams.get("code"), location: loc };
}

/** Authorize for a client through the explicit fleet-approval flow. */
let authSequence = 0;
async function makeAuthCode(opts, client_id, redirect_uri = "https://app.example/cb") {
  const pending = await pendingAuthorization(opts, client_id, redirect_uri, `auth-${++authSequence}`);
  const approved = await approvePending(opts, pending);
  return { code: approved.code, verifier: pending.verifier };
}

/** Exchange an auth code; body may be partially overridden. */
function tokenBody(client_id, code, verifier, extra = {}) {
  return {
    grant_type: "authorization_code",
    code,
    redirect_uri: "https://app.example/cb",
    client_id,
    code_verifier: verifier,
    resource: IDENTITY.resource,
    ...extra,
  };
}

/** Import the DO's signing public JWK and build a verifier. */
async function doVerifier(opts) {
  const resp = await opts.__do.fetch(new Request("https://do.internal/internal/oauth/signing/ensure", { method: "POST", body: "{}" }));
  const { public_jwk } = await resp.json();
  const key = await crypto.subtle.importKey(
    "jwk", public_jwk, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, false, ["verify"],
  );
  return createRs256AccessTokenVerifier(IDENTITY, key);
}

// ---------------------------------------------------------------------------
// 1. CORS / OPTIONS
// ---------------------------------------------------------------------------

test("OPTIONS on any owned path returns 204 with exact CORS headers", async () => {
  const opts = makeOptions();
  for (const path of ["/.well-known/oauth-authorization-server", "/oauth/register", "/oauth/token", "/oauth/revoke", "/.well-known/mcp.json"]) {
    const resp = await handleOAuthPublic(new Request(`https://x.example${path}`, { method: "OPTIONS" }), opts);
    assert.equal(resp.status, 204);
    assert.equal(resp.headers.get("access-control-allow-origin"), "*");
    assert.equal(resp.headers.get("access-control-allow-methods"), "GET,HEAD,POST,OPTIONS");
    assert.ok(resp.headers.get("access-control-allow-headers").includes("Authorization"));
    assert.ok(resp.headers.get("access-control-allow-headers").includes("Mcp-Session-Id"));
    assert.equal(resp.headers.get("access-control-expose-headers"), "WWW-Authenticate, Mcp-Session-Id");
    assert.equal(resp.headers.get("access-control-max-age"), "86400");
  }
});

test("every handled response carries CORS headers", async () => {
  const opts = makeOptions();
  const metadata = await GET("/.well-known/oauth-authorization-server", opts);
  assert.equal(metadata.headers.get("access-control-allow-origin"), "*");
  const reg = await POST("/oauth/register", { redirect_uris: ["https://x/cb"] }, opts);
  assert.equal(reg.headers.get("access-control-allow-origin"), "*");
  const token = await POST("/oauth/token", { grant_type: "x" }, opts);
  assert.equal(token.headers.get("access-control-allow-origin"), "*");
});

test("approval page auto-detects supported browser languages and fails back to English", async () => {
  for (const [acceptLanguage, htmlLang, step1, step2, failed] of [
    ["en-US,en;q=0.9", "en", "Open Terminal and run this command", "Enter the six-digit code when the CLI asks", "Approval failed or expired."],
    ["zh-CN,zh;q=0.9,en;q=0.8", "zh-CN", "打开终端并运行这条命令", "CLI 提示后输入 6 位验证码", "批准失败或已过期。"],
    ["zh-Hant-TW,zh;q=0.9,en;q=0.8", "zh-CN", "打开终端并运行这条命令", "CLI 提示后输入 6 位验证码", "批准失败或已过期。"],
    ["ja-JP,ja;q=0.9,en;q=0.8", "ja", "ターミナルを開いてこのコマンドを実行", "CLI に求められたら 6 桁のコードを入力", "承認に失敗したか、有効期限が切れました。"],
    ["fr-FR,fr;q=0.9", "en", "Open Terminal and run this command", "Enter the six-digit code when the CLI asks", "Approval failed or expired."],
  ]) {
    const opts = makeOptions();
    const client = await registerClient(opts, { client_name: "Herdr language test" });
    const verifier = "L".repeat(43) + "zZ-._";
    const challenge = await s256Challenge(verifier);
    const qs = new URLSearchParams({
      client_id: client.client_id,
      redirect_uri: "https://app.example/cb",
      response_type: "code",
      code_challenge: challenge,
      code_challenge_method: "S256",
      state: `lang-${htmlLang}`,
    });
    const resp = await GET(`/oauth/authorize?${qs}`, opts, {
      headers: { "accept-language": acceptLanguage },
    });
    assert.equal(resp.status, 200);
    const html = await resp.text();
    assert.match(html, new RegExp(`<html lang="${htmlLang}">`));
    assert.ok(html.includes(step1));
    assert.ok(html.includes(step2));
    assert.ok(html.includes(failed));
    assert.match(
      html,
      /local herdr-mcp service and Herdr server are ready|本机 herdr-mcp 服务和 Herdr server|ローカルの herdr-mcp サービスと Herdr server/,
    );
  }
});

// ---------------------------------------------------------------------------
// 2. RFC 8414 metadata + aliases
// ---------------------------------------------------------------------------

test("all six authorization-server metadata paths serve the same document", async () => {
  const opts = makeOptions();
  const expected = oauthEdgeMetadata(IDENTITY);
  const paths = [
    "/.well-known/oauth-authorization-server",
    "/.well-known/openid-configuration",
    "/.well-known/oauth-authorization-server/mcp",
    "/.well-known/openid-configuration/mcp",
    "/mcp/.well-known/oauth-authorization-server",
    "/mcp/.well-known/openid-configuration",
  ];
  for (const path of paths) {
    const resp = await GET(path, opts);
    assert.equal(resp.status, 200);
    assert.deepEqual(await resp.json(), expected);
  }
});

test("metadata document is RFC8414 OAuth (no OIDC-only claims)", async () => {
  const opts = makeOptions();
  const doc = await (await GET("/.well-known/openid-configuration", opts)).json();
  assert.equal(doc.issuer, ISSUER);
  assert.equal(doc.token_endpoint, `${ISSUER}/oauth/token`);
  assert.equal(doc.revocation_endpoint, `${ISSUER}/oauth/revoke`);
  assert.deepEqual(doc.scopes_supported, ["mcp"]);
  assert.deepEqual(doc.token_endpoint_auth_methods_supported, ["none", "private_key_jwt", "client_secret_post", "client_secret_basic"]);
  assert.deepEqual(doc.revocation_endpoint_auth_methods_supported, ["none", "private_key_jwt", "client_secret_post", "client_secret_basic"]);
  assert.equal(doc.authorization_response_iss_parameter_supported, true);
  assert.equal(doc.client_id_metadata_document_supported, true);
  assert.equal("userinfo_endpoint" in doc, false);
  assert.equal("id_token_signing_alg_values_supported" in doc, false);
});

// ---------------------------------------------------------------------------
// 3. RFC 9728 protected-resource metadata (root + /mcp aliases)
// ---------------------------------------------------------------------------

test("protected-resource metadata: root serves issuer; /mcp forms serve canonical", async () => {
  const opts = makeOptions();
  const root = await GET("/.well-known/oauth-protected-resource", opts);
  assert.deepEqual(await root.json(), protectedResourceEdgeMetadata(IDENTITY, IDENTITY.issuer));
  for (const path of ["/.well-known/oauth-protected-resource/mcp", "/mcp/.well-known/oauth-protected-resource"]) {
    const resp = await GET(path, opts);
    assert.deepEqual(await resp.json(), protectedResourceEdgeMetadata(IDENTITY, IDENTITY.resource));
  }
});

// ---------------------------------------------------------------------------
// 4. mcp.json
// ---------------------------------------------------------------------------

test("mcp.json serves server card with serverUrl=resource", async () => {
  const opts = makeOptions({ serverName: "herdr-mcp", serverVersion: "1.2.3" });
  const card = await (await GET("/.well-known/mcp.json", opts)).json();
  assert.deepEqual(card, { serverUrl: IDENTITY.resource, name: "herdr-mcp", version: "1.2.3" });
});

// ---------------------------------------------------------------------------
// 5. DCR aliases + persisted client lookup
// ---------------------------------------------------------------------------

test("all six DCR aliases register and the client persists via the DO", async () => {
  const paths = ["/oauth/register", "/register", "/register/", "/mcp/register", "/mcp/register/", "/mcp/oauth/register"];
  for (const path of paths) {
    const opts = makeOptions();
    const resp = await POST(path, { redirect_uris: ["https://app.example/cb"] }, opts);
    assert.equal(resp.status, 201, `alias ${path}`);
    assert.equal(resp.headers.get("cache-control"), "no-store");
    const data = await resp.json();
    assert.ok(data.client_id.startsWith("dcr-"));
    assert.ok(typeof data.client_secret === "string" && data.client_secret.length >= 32);
    assert.deepEqual(data.grant_types, ["authorization_code", "refresh_token"]);
    assert.equal(data.token_endpoint_auth_method, "none");
    assert.equal(data.client_secret_expires_at, 0);
    // Resolved from the DO (not synthesised).
    const found = await opts.store.getClient(data.client_id);
    assert.ok(found);
    assert.equal(found.client_secret_hash.length, 64, "store holds hex hash not raw secret");
    assert.notEqual(found.client_secret_hash, data.client_secret);
  }
});

test("multiple fresh DCR clients remain resolvable under a fixed handler clock", async () => {
  // Regression: DCR cleanup must use the same authoritative request/handler
  // clock as issued_at. A fixed injected nowMs must not make a freshly
  // registered sibling look expired and delete it.
  const opts = makeOptions();
  const a = await registerClient(opts, { client_name: "client-a" });
  const b = await registerClient(opts, { client_name: "client-b" });
  const c = await registerClient(opts, { client_name: "client-c" });
  for (const { client_id } of [a, b, c]) {
    const found = await opts.store.getClient(client_id);
    assert.ok(found, `client ${client_id} must remain resolvable`);
    assert.equal(found.client_secret_hash.length, 64);
  }
});

test("DCR rejects missing redirect_uris; no client is created", async () => {
  const opts = makeOptions();
  const resp = await POST("/oauth/register", { scope: "mcp" }, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error, "invalid_client_metadata");
  assert.equal(resp.headers.get("cache-control"), "no-store");
});

test("DCR client_secret_post stores SHA-256 hash, not the raw secret", async () => {
  const opts = makeOptions();
  const { client_id, client_secret } = await registerClient(opts, { token_endpoint_auth_method: "client_secret_post" });
  const stored = await opts.store.getClient(client_id);
  assert.equal(stored.token_endpoint_auth_method, "client_secret_post");
  assert.equal(stored.client_secret_hash, await sha256Hex(client_secret));
  assert.notEqual(stored.client_secret_hash, client_secret);
});

// ---------------------------------------------------------------------------
// 6. Authorization endpoint
// ---------------------------------------------------------------------------

test("authorize: first use requires fleet approval, then issues RFC9207 one-use code", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const pending = await pendingAuthorization(opts, client_id, "https://app.example/cb", "st123");
  const storedApproval = await opts.store.getApproval(pending.requestId, NOW_MS);
  assert.ok(storedApproval);
  assert.equal(
    storedApproval.approval_code_hash,
    await hashOAuthApprovalCode(APPROVAL_SECRET, pending.requestId, pending.approvalCode),
  );
  assert.notEqual(
    storedApproval.approval_code_hash,
    await hashOpaqueToken(`${pending.requestId}:${pending.approvalCode}`),
    "a DO storage snapshot must not expose an offline-verifiable six-digit code hash",
  );
  const approved = await approvePending(opts, pending);
  const loc = approved.location;
  assert.equal(loc.origin + loc.pathname, "https://app.example/cb");
  assert.ok(loc.searchParams.get("code"));
  assert.equal(loc.searchParams.get("state"), "st123");
  assert.equal(loc.searchParams.get("iss"), ISSUER); // RFC 9207

  // Exchange with the correct verifier (no secret needed — auth_method none).
  const tok = await POST("/oauth/token", tokenBody(client_id, loc.searchParams.get("code"), pending.verifier), opts);
  assert.equal(tok.status, 200);
  const pair = await tok.json();
  assert.equal(pair.token_type, "Bearer");
  assert.ok(pair.access_token.includes("."));
  assert.ok(pair.refresh_token);
  assert.equal(pair.scope, "mcp");
  assert.equal("key_id" in pair, false, "DO-only key_id must be stripped");

  // Issued access JWT verifies with the DO signing key.
  const verifierDo = await doVerifier(opts);
  const verdict = await verifierDo.verify(pair.access_token, NOW_SEC + 10);
  assert.equal(verdict.ok, true);
  assert.equal(verdict.clientId, client_id);

  // One-use: replay identical exchange fails.
  const replay = await POST("/oauth/token", tokenBody(client_id, loc.searchParams.get("code"), pending.verifier), opts);
  assert.equal(replay.status, 400);
  assert.equal((await replay.json()).error, "invalid_grant");
});

test("authorize: identical pending retry gets an independently pollable page and shares only the exact attempt", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts, {
    token_endpoint_auth_method: "none",
    client_name: "Retrying WebChat",
  });
  const pending = await pendingAuthorization(opts, client_id, "https://app.example/cb", "same-state");
  const qs = new URLSearchParams({
    client_id,
    redirect_uri: "https://app.example/cb",
    response_type: "code",
    code_challenge: pending.challenge,
    code_challenge_method: "S256",
    state: pending.state,
  });

  const retry = await GET(`/oauth/authorize?${qs}`, opts);
  assert.equal(retry.status, 200);
  assert.match(retry.headers.get("content-type") ?? "", /^text\/html/);
  assert.equal(retry.headers.get("cache-control"), "no-store");
  assert.match(retry.headers.get("content-security-policy") ?? "", /frame-ancestors 'none'/);
  assert.match(retry.headers.get("content-security-policy") ?? "", /script-src 'self' 'unsafe-inline'/);
  assert.match(retry.headers.get("content-security-policy") ?? "", /connect-src 'self'/);
  const html = await retry.text();
  const retryRequestId = /const requestId="([A-Za-z0-9_-]+)";/.exec(html)?.[1];
  const retryResumeToken = /const resumeToken="([A-Za-z0-9_-]+)";/.exec(html)?.[1];
  assert.ok(retryRequestId);
  assert.ok(retryResumeToken);
  assert.notEqual(retryRequestId, pending.requestId, "retry owns a distinct resumable request");
  assert.match(html, /class="approval-code"/);
  assert.match(html, /Return to Retrying WebChat/);
  assert.doesNotMatch(html, /ChatGPT/);

  const approvals = await opts.store.getApproval(pending.requestId, NOW_MS);
  assert.ok(approvals, "the original pending approval must remain authoritative");

  await opts.store.approveApproval(
    pending.requestId,
    await hashOAuthApprovalCode(APPROVAL_SECRET, pending.requestId, pending.approvalCode),
    "device:owner",
    NOW_MS,
  );
  const retryPoll = await GET(`/oauth/authorize/poll?${new URLSearchParams({
    request_id: retryRequestId,
    resume_token: retryResumeToken,
  })}`, opts);
  assert.equal(retryPoll.status, 200, "approving either exact-attempt page completes its sibling without a second approval");
  assert.equal((await retryPoll.json()).status, "approved");
});

test("authorize: unknown client returns 400 JSON, no redirect", async () => {
  const opts = makeOptions();
  const qs = new URLSearchParams({ client_id: "unknown", redirect_uri: "https://app.example/cb", code_challenge: "a".repeat(43) });
  const resp = await GET(`/oauth/authorize?${qs}`, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error, "invalid_request");
  assert.equal(resp.headers.get("location"), null);
});

test("authorize: ChatGPT bare issuer fails before approval and points to /mcp", async () => {
  const opts = makeOptions();
  const client_id = "https://chatgpt.com/oauth/client.json";
  const redirect_uri = "https://chatgpt.com/connector_platform_oauth_redirect";
  const verifier = "E".repeat(43) + "zZ-._";
  const challenge = await s256Challenge(verifier);
  const before = await opts.store.listConnectors();
  const qs = new URLSearchParams({
    client_id,
    redirect_uri,
    response_type: "code",
    code_challenge: challenge,
    code_challenge_method: "S256",
    state: "wrong-mcp-endpoint",
    resource: ISSUER,
  });

  const resp = await GET(`/oauth/authorize?${qs}`, opts);
  assert.equal(resp.status, 400);
  assert.match(resp.headers.get("content-type") ?? "", /^text\/html/);
  assert.equal(resp.headers.get("location"), null);
  assert.equal(resp.headers.get("cache-control"), "no-store");
  const html = await resp.text();
  assert.match(html, /Check the MCP server URL/);
  assert.match(html, /missing the MCP endpoint path/);
  assert.match(html, /ChatGPT reached the Herdr site/);
  assert.match(html, /Return to the app and set the MCP Server URL/);
  assert.doesNotMatch(html, /Return to ChatGPT/);
  assert.match(html, new RegExp(`${ISSUER.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}\\/mcp`));
  assert.doesNotMatch(html, /approval-code/);
  assert.deepEqual(await opts.store.listConnectors(), before, "wrong endpoint must not create a Connector grant");
});

test("authorize: unregistered redirect_uri is rejected (no redirect)", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts);
  const qs = new URLSearchParams({ client_id, redirect_uri: "https://evil.example.com/cb", code_challenge: "a".repeat(43) });
  const resp = await GET(`/oauth/authorize?${qs}`, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error_description, "redirect_uri is not registered for this client");
});

test("authorize: unsupported response_type / scope / resource → error redirects with iss", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts);
  const challenge = await s256Challenge("B".repeat(44));
  const base = `client_id=${encodeURIComponent(client_id)}&redirect_uri=${encodeURIComponent("https://app.example/cb")}&state=s&code_challenge=${challenge}&code_challenge_method=S256`;

  const badType = await GET(`/oauth/authorize?${base}&response_type=token`, opts);
  assert.equal(badType.status, 302);
  assert.equal(new URL(badType.headers.get("location")).searchParams.get("error"), "unsupported_response_type");

  const badScope = await GET(`/oauth/authorize?${base}&scope=admin`, opts);
  assert.equal(new URL(badScope.headers.get("location")).searchParams.get("error"), "invalid_scope");

  const badResource = await GET(`/oauth/authorize?${base}&resource=${encodeURIComponent("https://evil.example.com/x")}`, opts);
  assert.equal(new URL(badResource.headers.get("location")).searchParams.get("error"), "invalid_target");

  for (const resp of [badType, badScope, badResource]) {
    assert.equal(new URL(resp.headers.get("location")).searchParams.get("iss"), ISSUER); // RFC 9207
  }
});

test("authorize: PKCE code_challenge required and S256 only", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts);
  const base = `client_id=${encodeURIComponent(client_id)}&redirect_uri=${encodeURIComponent("https://app.example/cb")}`;
  const noChallenge = await GET(`/oauth/authorize?${base}`, opts);
  assert.equal(new URL(noChallenge.headers.get("location")).searchParams.get("error_description"), "PKCE code_challenge is required (S256)");
  const plain = await GET(`/oauth/authorize?${base}&code_challenge=${encodeURIComponent("a".repeat(43))}&code_challenge_method=plain`, opts);
  assert.equal(new URL(plain.headers.get("location")).searchParams.get("error_description"), "only code_challenge_method=S256 is supported");
});

// ---------------------------------------------------------------------------
// 7. CIMD authorization
// ---------------------------------------------------------------------------

test("authorize: ChatGPT CIMD client_id accepted with allowlisted redirect", async () => {
  const opts = makeOptions();
  const cimd = "https://chatgpt.com/oauth/connector/client/xyz";
  const redirect = "https://chatgpt.com/connector_platform_oauth_redirect";
  const { code, verifier } = await makeAuthCode(opts, cimd, redirect);
  assert.ok(code);
  // CIMD client can then exchange the code (no secret needed).
  const resp = await POST("/oauth/token", {
    grant_type: "authorization_code", code,
    redirect_uri: redirect, client_id: cimd, code_verifier: verifier, resource: IDENTITY.resource,
  }, opts);
  assert.equal(resp.status, 200);
  assert.ok((await resp.json()).access_token);
});

test("authorize: CIMD redirect NOT on allowlist is rejected", async () => {
  const opts = makeOptions();
  const cimd = "https://chatgpt.com/oauth/connector/client/xyz";
  const challenge = await s256Challenge("D".repeat(44));
  const qs = new URLSearchParams({ client_id: cimd, redirect_uri: "https://evil.com/cb", code_challenge: challenge });
  const resp = await GET(`/oauth/authorize?${qs}`, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error_description, "redirect_uri is not registered for this client");
});

test("authorize+token: Claude URL client_id resolves its CIMD metadata without DCR", async () => {
  const cimd = "https://claude.ai/oauth/mcp-oauth-client-metadata";
  const redirect = "https://claude.ai/api/mcp/auth_callback";
  let metadataFetches = 0;
  const fetchFn = async (input, init = {}) => {
    assert.equal(String(input), cimd);
    assert.equal(init.method, "GET");
    assert.equal(init.redirect, "manual");
    metadataFetches += 1;
    return new Response(JSON.stringify({
      client_id: cimd,
      client_name: "Claude",
      redirect_uris: [redirect],
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
      token_endpoint_auth_method: "none",
    }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };
  const opts = makeOptions({ fetchFn });

  const { code, verifier } = await makeAuthCode(opts, cimd, redirect);
  assert.ok(code);
  const token = await POST("/oauth/token", {
    grant_type: "authorization_code",
    code,
    redirect_uri: redirect,
    client_id: cimd,
    code_verifier: verifier,
    resource: IDENTITY.resource,
  }, opts);
  assert.equal(token.status, 200);
  assert.ok((await token.json()).access_token);
  assert.equal(metadataFetches, 2, "authorize and token each validate current CIMD metadata");
});

test("authorize+token: Notion CIMD public client works with form-encoded PKCE exchange", async () => {
  const cimd = "https://app.notion.com/oauth/mcp-client-metadata.json";
  const redirect = "https://app.notion.com/workflows/mcp/oauth/callback";
  let metadataFetches = 0;
  const fetchFn = async (input, init = {}) => {
    assert.equal(String(input), cimd);
    assert.equal(init.method, "GET");
    assert.equal(init.redirect, "manual");
    metadataFetches += 1;
    return new Response(JSON.stringify({
      client_id: cimd,
      client_name: "Notion",
      client_uri: "https://app.notion.com",
      redirect_uris: [redirect],
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
      token_endpoint_auth_method: "none",
      application_type: "web",
    }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };
  const opts = makeOptions({ fetchFn });

  const { code, verifier } = await makeAuthCode(opts, cimd, redirect);
  assert.ok(code);
  const token = await POST("/oauth/token", {
    grant_type: "authorization_code",
    code,
    redirect_uri: redirect,
    client_id: cimd,
    code_verifier: verifier,
    resource: IDENTITY.resource,
  }, opts, { form: true });
  assert.equal(token.status, 200);
  const payload = await token.json();
  assert.ok(payload.access_token);
  assert.ok(payload.refresh_token);
  assert.equal(metadataFetches, 2, "authorize and token each validate current Notion CIMD metadata");
});

test("authorize: generic CIMD keeps redirects manual and rejects 3xx metadata", async () => {
  const cimd = "https://client.example/oauth/client-metadata";
  const redirect = "https://client.example/oauth/callback";
  const challenge = await s256Challenge("R".repeat(44));
  const qs = new URLSearchParams({ client_id: cimd, redirect_uri: redirect, code_challenge: challenge });
  const opts = makeOptions({
    fetchFn: async (input, init = {}) => {
      assert.equal(String(input), cimd);
      assert.equal(init.redirect, "manual");
      return new Response(null, {
        status: 302,
        headers: { location: "https://redirect.example/oauth/client-metadata" },
      });
    },
  });

  const resp = await GET(`/oauth/authorize?${qs}`, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error_description, "unknown client_id");
});

test("authorize: generic CIMD requires exact client_id and forbids shared-secret auth", async () => {
  const cimd = "https://client.example/oauth/client-metadata";
  const redirect = "https://client.example/oauth/callback";
  const challenge = await s256Challenge("G".repeat(44));
  const qs = new URLSearchParams({ client_id: cimd, redirect_uri: redirect, code_challenge: challenge });

  const mismatched = makeOptions({
    fetchFn: async () => new Response(JSON.stringify({
      client_id: `${cimd}/other`,
      redirect_uris: [redirect],
      token_endpoint_auth_method: "none",
    }), { status: 200, headers: { "content-type": "application/json" } }),
  });
  const mismatchResp = await GET(`/oauth/authorize?${qs}`, mismatched);
  assert.equal(mismatchResp.status, 400);
  assert.equal((await mismatchResp.json()).error_description, "unknown client_id");

  const sharedSecret = makeOptions({
    fetchFn: async () => new Response(JSON.stringify({
      client_id: cimd,
      redirect_uris: [redirect],
      token_endpoint_auth_method: "client_secret_post",
    }), { status: 200, headers: { "content-type": "application/json" } }),
  });
  const secretResp = await GET(`/oauth/authorize?${qs}`, sharedSecret);
  assert.equal(secretResp.status, 400);
  assert.equal((await secretResp.json()).error_description, "unknown client_id");
});

test("authorize: unsafe CIMD hosts are rejected before fetch", async () => {
  let fetched = false;
  const opts = makeOptions({ fetchFn: async () => { fetched = true; throw new Error("must not fetch"); } });
  const challenge = await s256Challenge("H".repeat(44));
  const qs = new URLSearchParams({
    client_id: "https://127.0.0.1/oauth/client-metadata",
    redirect_uri: "https://127.0.0.1/callback",
    code_challenge: challenge,
  });
  const resp = await GET(`/oauth/authorize?${qs}`, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error_description, "unknown client_id");
  assert.equal(fetched, false);
});

// ---------------------------------------------------------------------------
// 8. Token endpoint: authorization_code + client auth
// ---------------------------------------------------------------------------

test("token: authorization_code with client_secret_post succeeds (no-store)", async () => {
  const opts = makeOptions();
  const { client_id, client_secret } = await registerClient(opts);
  const { code, verifier } = await makeAuthCode(opts, client_id);
  const resp = await POST("/oauth/token", tokenBody(client_id, code, verifier, { client_secret }), opts);
  assert.equal(resp.status, 200);
  assert.equal(resp.headers.get("cache-control"), "no-store");
  assert.ok((await resp.json()).access_token.includes("."));
});

test("public Connector access and refresh are fenced immediately by conn_ instance revoke", async () => {
  const opts = makeOptions();
  const { client_id, client_secret } = await registerClient(opts);
  const pending = await pendingAuthorization(opts, client_id);
  const approved = await approvePending(opts, pending);
  const response = await POST("/oauth/token", tokenBody(client_id, approved.code, pending.verifier, { client_secret }), opts);
  assert.equal(response.status, 200);
  const issued = await response.json();
  assert.equal(typeof issued.access_token, "string");
  assert.equal(typeof issued.refresh_token, "string");

  const connectors = await opts.store.listConnectors();
  assert.equal(connectors.length, 1);
  const connectorId = connectors[0].connector_id;
  assert.match(connectorId, /^conn_[A-Za-z0-9_-]+$/);

  const before = await opts.__do.fetch(new Request("https://do.internal/internal/oauth/access/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token: issued.access_token, now_sec: NOW_SEC + 1 }),
  }));
  assert.equal(before.status, 200);
  const refreshHash = await hashOpaqueToken(issued.refresh_token);
  assert.equal((await opts.__do.fetch(new Request("https://do.internal/internal/oauth/refresh/get", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ hash: refreshHash, now_sec: NOW_SEC + 1 }),
  }))).status, 200);

  assert.equal(await opts.store.revokeConnector(connectorId, "device:owner", NOW_MS + 2_000), true);
  const after = await opts.__do.fetch(new Request("https://do.internal/internal/oauth/access/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token: issued.access_token, now_sec: NOW_SEC + 3 }),
  }));
  assert.equal(after.status, 401);
  assert.equal((await opts.__do.fetch(new Request("https://do.internal/internal/oauth/refresh/get", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ hash: refreshHash, now_sec: NOW_SEC + 3 }),
  }))).status, 404);
});

test("authorization_code failures: client / redirect / resource / PKCE / secret", async () => {
  const opts = makeOptions();
  // Use auth_method none so the code ownership/redirect/resource/PKCE checks
  // are actually reached (client auth already covered elsewhere).
  const { client_id } = await registerClient(opts, { token_endpoint_auth_method: "none" });

  // wrong client: unknown client_id → invalid_client (auth check fires before code check)
  const { code: c0, verifier: v0 } = await makeAuthCode(opts, client_id);
  const badClient = await POST("/oauth/token", tokenBody("no-such-client", c0, v0), opts);
  assert.equal((await badClient.json()).error, "invalid_client");

  // wrong redirect
  const { code: c1, verifier: v1 } = await makeAuthCode(opts, client_id);
  const badRedirect = await POST("/oauth/token", tokenBody(client_id, c1, v1, { redirect_uri: "https://app.example/other" }), opts);
  assert.equal((await badRedirect.json()).error, "invalid_grant");

  // wrong resource (foreign — not just trailing-slash variant)
  const { code: c2, verifier: v2 } = await makeAuthCode(opts, client_id);
  const badResource = await POST("/oauth/token", tokenBody(client_id, c2, v2, { resource: "https://evil.example.com/x" }), opts);
  assert.equal((await badResource.json()).error, "invalid_target");

  // wrong PKCE
  const { code: c3, verifier: v3 } = await makeAuthCode(opts, client_id);
  const badPkce = await POST("/oauth/token", tokenBody(client_id, c3, v3, { code_verifier: "x".repeat(44) }), opts);
  assert.equal((await badPkce.json()).error, "invalid_grant");

  // wrong secret: needs a client_secret_post client so the secret is actually checked
  const { client_id: sc, client_secret: sc_secret } = await registerClient(opts, { token_endpoint_auth_method: "client_secret_post" });
  const { code: c5, verifier: v5 } = await makeAuthCode(opts, sc);
  const badSecret = await POST("/oauth/token", tokenBody(sc, c5, v5, { client_secret: "wrong" }), opts);
  assert.equal((await badSecret.json()).error, "invalid_client");
  // And the CORRECT secret for that client succeeds.
  const goodSecret = await POST("/oauth/token", tokenBody(sc, c5, v5, { client_secret: sc_secret }), opts);
  assert.equal(goodSecret.status, 200);
});

test("authorization_code: code issued to client A rejected when exchanged by known client B", async () => {
  const opts = makeOptions();
  const { client_id: cA } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const { client_id: cB } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const { code, verifier } = await makeAuthCode(opts, cA);

  const asB = await POST("/oauth/token", tokenBody(cB, code, verifier), opts);
  assert.equal(asB.status, 400);
  const asBData = await asB.json();
  assert.equal(asBData.error, "invalid_grant");
  assert.equal(asBData.error_description, "code was issued to a different client");

  // The code was consumed one-use by the failed exchange — replay by the real
  // owner must also fail.
  const ownerRetry = await POST("/oauth/token", tokenBody(cA, code, verifier), opts);
  assert.equal(ownerRetry.status, 400);
  assert.equal((await ownerRetry.json()).error, "invalid_grant");
});

test("token: HTTP Basic fallback authenticates when form fields absent", async () => {
  const opts = makeOptions();
  const { client_id, client_secret } = await registerClient(opts, { token_endpoint_auth_method: "client_secret_basic" });
  const { code, verifier } = await makeAuthCode(opts, client_id);
  const basic = btoa(`${client_id}:${client_secret}`);
  const params = new URLSearchParams({
    grant_type: "authorization_code", code,
    redirect_uri: "https://app.example/cb", code_verifier: verifier, resource: IDENTITY.resource,
  });
  const resp = await POST("/oauth/token", params, opts, { form: true, headers: { authorization: `Basic ${basic}` } });
  assert.equal(resp.status, 200);
  assert.ok((await resp.json()).access_token);
});

test("token: auth_method none requires no secret", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const { code, verifier } = await makeAuthCode(opts, client_id);
  const resp = await POST("/oauth/token", tokenBody(client_id, code, verifier), opts);
  assert.equal(resp.status, 200);
});

test("token: client_credentials is reserved for approved automation clients and returns short-lived access only", async () => {
  const opts = makeOptions();
  const client_id = "svc_gitlab_pipeline_01";
  const client_secret = "herdr_svc_test-secret";
  const create = await opts.__do.fetch(new Request("https://oauth.internal/internal/oauth/automation/create", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      client_id,
      client_secret_hash: await sha256Hex(client_secret),
      client_name: "gitlab:group/project:prod",
      resource: IDENTITY.resource,
      scope: "mcp",
      created_by: "device:admin",
      device_id: "dev_01J9Z6P8G2K4M6N8Q0RSTVWXYZ",
      device_name: "ci-bound-mac",
      now_ms: NOW_MS,
    }),
  }));
  assert.equal(create.status, 200);

  const wrongSecret = await POST("/oauth/token", {
    grant_type: "client_credentials",
    client_id,
    client_secret: "wrong",
    resource: IDENTITY.resource,
  }, opts);
  assert.equal(wrongSecret.status, 400);
  assert.equal((await wrongSecret.json()).error, "invalid_client");
  const afterFailedAuth = await opts.__do.fetch(new Request("https://oauth.internal/internal/oauth/automation/list", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: "{}",
  }));
  const failedInventory = await afterFailedAuth.json();
  assert.equal(
    failedInventory.automations[0].last_used_at_ms,
    null,
    "failed client authentication must not update last_used_at",
  );

  const response = await POST("/oauth/token", {
    grant_type: "client_credentials",
    client_id,
    client_secret,
    resource: IDENTITY.resource,
    scope: "mcp",
  }, opts);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("cache-control"), "no-store");
  const token = await response.json();
  assert.equal(token.expires_in, 3600);
  assert.equal(token.scope, "mcp");
  assert.equal(token.refresh_token, undefined);
  assert.ok(token.access_token.includes("."));
  const afterSuccessfulAuth = await opts.__do.fetch(new Request("https://oauth.internal/internal/oauth/automation/list", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: "{}",
  }));
  const successfulInventory = await afterSuccessfulAuth.json();
  assert.equal(
    successfulInventory.automations[0].last_used_at_ms,
    NOW_SEC * 1000,
    "successful client authentication updates last_used_at",
  );

  const verify = await opts.__do.fetch(new Request("https://oauth.internal/internal/oauth/access/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token: token.access_token, now_sec: NOW_SEC + 1 }),
  }));
  assert.equal(verify.status, 200);

  assert.equal(await opts.store.revokeGrant(client_id, "device:admin", NOW_MS + 2000), true);
  const afterRevoke = await POST("/oauth/token", {
    grant_type: "client_credentials",
    client_id,
    client_secret,
    resource: IDENTITY.resource,
  }, opts);
  assert.equal(afterRevoke.status, 400);
  assert.equal((await afterRevoke.json()).error, "invalid_grant");
  const verifyRevoked = await opts.__do.fetch(new Request("https://oauth.internal/internal/oauth/access/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token: token.access_token, now_sec: NOW_SEC + 2 }),
  }));
  assert.equal(verifyRevoked.status, 401);
});

test("DCR cannot self-register a client_credentials automation principal", async () => {
  const opts = makeOptions();
  const registered = await registerClient(opts, {
    grant_types: ["client_credentials"],
    token_endpoint_auth_method: "client_secret_post",
  });
  const response = await POST("/oauth/token", {
    grant_type: "client_credentials",
    client_id: registered.client_id,
    client_secret: registered.client_secret,
    resource: IDENTITY.resource,
  }, opts);
  assert.equal(response.status, 400);
  assert.equal((await response.json()).error, "unauthorized_client");
});

test("token: unknown client_id is invalid_client", async () => {
  const opts = makeOptions();
  const resp = await POST("/oauth/token", {
    grant_type: "authorization_code", code: "x", client_id: "no-such-client",
    code_verifier: "a".repeat(44), resource: IDENTITY.resource,
  }, opts);
  assert.equal((await resp.json()).error, "invalid_client");
});

test("token: unsupported_grant_type", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const resp = await POST("/oauth/token", { grant_type: "implicit", client_id }, opts);
  assert.equal((await resp.json()).error, "unsupported_grant_type");
});

test("token: invalid foreign resource on any grant → invalid_target", async () => {
  const opts = makeOptions();
  const resp = await POST("/oauth/token", { grant_type: "refresh_token", resource: "https://evil.example.com/x" }, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error, "invalid_target");
});

// ---------------------------------------------------------------------------
// 9. Refresh token rotation
// ---------------------------------------------------------------------------

test("refresh_token rotates: new pair issued, old token rejected on replay", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const { code, verifier } = await makeAuthCode(opts, client_id);
  const first = await POST("/oauth/token", tokenBody(client_id, code, verifier), opts);
  const { refresh_token, access_token } = await first.json();

  const rotated = await POST("/oauth/token", { grant_type: "refresh_token", refresh_token, client_id, resource: IDENTITY.resource }, opts);
  assert.equal(rotated.status, 200);
  assert.equal(rotated.headers.get("cache-control"), "no-store");
  const rot = await rotated.json();
  assert.notEqual(rot.refresh_token, refresh_token);
  assert.notEqual(rot.access_token, access_token);

  // Old refresh token is consumed → replay fails.
  const replay = await POST("/oauth/token", { grant_type: "refresh_token", refresh_token, client_id, resource: IDENTITY.resource }, opts);
  assert.equal(replay.status, 400);
  assert.equal((await replay.json()).error, "invalid_grant");

  // New refresh token still works.
  const again = await POST("/oauth/token", { grant_type: "refresh_token", refresh_token: rot.refresh_token, client_id, resource: IDENTITY.resource }, opts);
  assert.equal(again.status, 200);
});

test("refresh_token: missing token is invalid_grant", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const resp = await POST("/oauth/token", { grant_type: "refresh_token", client_id, resource: IDENTITY.resource }, opts);
  assert.equal((await resp.json()).error, "invalid_grant");
});

test("refresh_token: wrong client for an active refresh is rejected", async () => {
  const opts = makeOptions();
  const { client_id: cA } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const { client_id: cB } = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const { code, verifier } = await makeAuthCode(opts, cA);
  const first = await POST("/oauth/token", tokenBody(cA, code, verifier), opts);
  const { refresh_token } = await first.json();
  const resp = await POST("/oauth/token", { grant_type: "refresh_token", refresh_token, client_id: cB, resource: IDENTITY.resource }, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error, "invalid_grant");
});

// ---------------------------------------------------------------------------
// Custom-domain OAuth migration (proven legacy workers.dev alias)
// ---------------------------------------------------------------------------

const LEGACY_ISSUER = "https://herdr-edge-example.herdr-sub.workers.dev";
const LEGACY_IDENTITY = createOAuthIdentity(LEGACY_ISSUER);

/**
 * One DO/store observed through the pre-1.0 workers.dev deployment and the
 * canonical custom-domain deployment that carries it as a migration alias.
 */
function makeMigrationPair() {
  const shared = makeOptions();
  return {
    legacy: { ...shared, identity: LEGACY_IDENTITY },
    canonical: { ...shared, legacyIdentity: LEGACY_IDENTITY },
  };
}

test("user keeps an existing Connector across the custom-domain cutover | Given a refresh token and access JWT issued by the proven legacy workers.dev identity | When the deployment serves the custom domain as canonical | Then the legacy JWT still verifies as an alias and the refresh mints the canonical pair", async () => {
  const { legacy, canonical } = makeMigrationPair();
  // Issue while the deployment still served the legacy workers.dev identity.
  canonical.__do.env.OAUTH_ISSUER = LEGACY_ISSUER;
  const { client_id } = await registerClient(legacy, { token_endpoint_auth_method: "none" });
  const { code, verifier } = await makeAuthCode(legacy, client_id);
  const issued = await POST("/oauth/token", tokenBody(client_id, code, verifier, { resource: LEGACY_IDENTITY.resource }), legacy);
  assert.equal(issued.status, 200);
  const { access_token, refresh_token } = await issued.json();

  // Cut over to the custom domain, carrying the proven legacy identity only as
  // an alias. The already-issued legacy access JWT stays usable and is tagged
  // as a legacy-issuer token.
  canonical.__do.env.OAUTH_ISSUER = ISSUER;
  canonical.__do.env.OAUTH_LEGACY_ISSUER = LEGACY_ISSUER;
  const legacyAccess = await canonical.__do.fetch(new Request("https://do.internal/internal/oauth/access/verify", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token: access_token, now_sec: NOW_SEC + 1 }),
  }));
  assert.equal(legacyAccess.status, 200);
  assert.equal((await legacyAccess.json()).source, "edge_jwt_legacy_issuer");

  // Refreshing against the legacy resource mints the canonical-domain pair.
  const rotated = await POST("/oauth/token", {
    grant_type: "refresh_token",
    refresh_token,
    client_id,
    resource: LEGACY_IDENTITY.resource,
  }, canonical);
  assert.equal(rotated.status, 200);
  const pair = await rotated.json();
  assert.ok(pair.access_token && pair.refresh_token);
  const verifierCanonical = await doVerifier(canonical);
  assert.equal((await verifierCanonical.verify(pair.access_token, NOW_SEC + 1)).ok, true);
});

test("user cannot exchange a canonical refresh token through the legacy alias | Given a refresh token bound to the canonical custom-domain resource | When it is presented with the legacy workers.dev resource or a foreign resource | Then the exchange is rejected and the still-valid token is not burned", async () => {
  const { legacy, canonical } = makeMigrationPair();
  const { client_id } = await registerClient(legacy, { token_endpoint_auth_method: "none" });
  const { code, verifier } = await makeAuthCode(legacy, client_id);
  const issued = await POST("/oauth/token", tokenBody(client_id, code, verifier, { resource: LEGACY_IDENTITY.resource }), legacy);
  assert.equal(issued.status, 200);
  const { refresh_token } = await issued.json();

  const rejected = await POST("/oauth/token", {
    grant_type: "refresh_token",
    refresh_token,
    client_id,
    resource: "https://foreign.example.com/mcp",
  }, canonical);
  assert.equal(rejected.status, 400);
  assert.equal((await rejected.json()).error, "invalid_target");

  const refreshHash = await hashOpaqueToken(refresh_token);
  const stillThere = await canonical.__do.fetch(new Request("https://do.internal/internal/oauth/refresh/get", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ hash: refreshHash, now_sec: NOW_SEC + 1 }),
  }));
  assert.equal(stillThere.status, 200);

  // A canonical-resource refresh token must not be exchangeable through the
  // legacy alias: the alias only ever matches its own exact resource.
  canonical.__do.env.OAUTH_ISSUER = ISSUER;
  const fresh = await makeAuthCode(canonical, client_id);
  const canonicalPair = await POST("/oauth/token", tokenBody(client_id, fresh.code, fresh.verifier), canonical);
  assert.equal(canonicalPair.status, 200);
  const { refresh_token: canonicalRefresh } = await canonicalPair.json();
  const crossExchange = await POST("/oauth/token", {
    grant_type: "refresh_token",
    refresh_token: canonicalRefresh,
    client_id,
    resource: LEGACY_IDENTITY.resource,
  }, canonical);
  assert.equal(crossExchange.status, 400);
  assert.equal((await crossExchange.json()).error, "invalid_grant");
  const canonicalHash = await hashOpaqueToken(canonicalRefresh);
  const canonicalStillThere = await canonical.__do.fetch(new Request("https://do.internal/internal/oauth/refresh/get", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ hash: canonicalHash, now_sec: NOW_SEC + 1 }),
  }));
  assert.equal(canonicalStillThere.status, 200);
});

// ---------------------------------------------------------------------------
// 10. RFC 7009 Connector-instance revocation
// ---------------------------------------------------------------------------

test("revoke endpoint retires only the Connector owning the presented refresh token", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts, { token_endpoint_auth_method: "none" });

  const firstAuth = await makeAuthCode(opts, client_id);
  const firstToken = await POST("/oauth/token", tokenBody(client_id, firstAuth.code, firstAuth.verifier), opts);
  assert.equal(firstToken.status, 200);
  const firstPair = await firstToken.json();
  const firstConnector = (await opts.store.listConnectors()).find((c) => c.status === "active");
  assert.ok(firstConnector);

  const missingClient = await POST(
    "/oauth/revoke",
    { token: firstPair.refresh_token, token_type_hint: "refresh_token" },
    opts,
    { form: true },
  );
  assert.equal(missingClient.status, 400);
  assert.equal((await missingClient.json()).error, "invalid_request");
  assert.equal((await opts.store.getConnector(firstConnector.connector_id)).status, "active");

  const secondAuth = await makeAuthCode(opts, client_id);
  const secondToken = await POST("/oauth/token", tokenBody(client_id, secondAuth.code, secondAuth.verifier), opts);
  assert.equal(secondToken.status, 200);
  const secondPair = await secondToken.json();
  const activeBefore = (await opts.store.listConnectors()).filter((c) => c.status === "active");
  assert.equal(activeBefore.length, 2);
  const secondConnector = activeBefore.find((c) => c.connector_id !== firstConnector.connector_id);
  assert.ok(secondConnector);

  const other = await registerClient(opts, { token_endpoint_auth_method: "none" });
  const wrongOwner = await POST(
    "/oauth/revoke",
    { token: firstPair.refresh_token, token_type_hint: "refresh_token", client_id: other.client_id },
    opts,
    { form: true },
  );
  assert.equal(wrongOwner.status, 200);
  assert.deepEqual(await wrongOwner.json(), {});
  assert.equal((await opts.store.getConnector(firstConnector.connector_id)).status, "active");

  const revoked = await POST(
    "/oauth/revoke",
    { token: firstPair.refresh_token, token_type_hint: "refresh_token", client_id },
    opts,
    { form: true },
  );
  assert.equal(revoked.status, 200);
  assert.equal(revoked.headers.get("cache-control"), "no-store");
  assert.deepEqual(await revoked.json(), {});

  assert.equal((await opts.store.getConnector(firstConnector.connector_id)).status, "revoked");
  assert.equal((await opts.store.getConnector(secondConnector.connector_id)).status, "active");

  const oldRefresh = await POST(
    "/oauth/token",
    { grant_type: "refresh_token", refresh_token: firstPair.refresh_token, client_id, resource: IDENTITY.resource },
    opts,
  );
  assert.equal(oldRefresh.status, 400);
  assert.equal((await oldRefresh.json()).error, "invalid_grant");

  const siblingRefresh = await POST(
    "/oauth/token",
    { grant_type: "refresh_token", refresh_token: secondPair.refresh_token, client_id, resource: IDENTITY.resource },
    opts,
  );
  assert.equal(siblingRefresh.status, 200);

  const unknown = await POST(
    "/oauth/revoke",
    { token: "unknown-token-that-does-not-exist", client_id },
    opts,
    { form: true },
  );
  assert.equal(unknown.status, 200);
  assert.deepEqual(await unknown.json(), {});
  assert.equal((await opts.store.getConnector(secondConnector.connector_id)).status, "active");
});

test("revoke endpoint authenticates confidential clients before token retirement", async () => {
  const opts = makeOptions();
  const { client_id, client_secret } = await registerClient(opts);
  const { code, verifier } = await makeAuthCode(opts, client_id);
  const issued = await POST("/oauth/token", tokenBody(client_id, code, verifier, { client_secret }), opts);
  assert.equal(issued.status, 200);
  const pair = await issued.json();
  const connector = (await opts.store.listConnectors()).find((c) => c.status === "active");
  assert.ok(connector);

  const missingSecret = await POST(
    "/oauth/revoke",
    { token: pair.refresh_token, client_id },
    opts,
    { form: true },
  );
  assert.equal(missingSecret.status, 401);
  assert.equal((await missingSecret.json()).error, "invalid_client");
  assert.equal((await opts.store.getConnector(connector.connector_id)).status, "active");

  const revoked = await POST(
    "/oauth/revoke",
    { token: pair.refresh_token, client_id, client_secret },
    opts,
    { form: true },
  );
  assert.equal(revoked.status, 200);
  assert.equal((await opts.store.getConnector(connector.connector_id)).status, "revoked");
});

// ---------------------------------------------------------------------------
// 11. ChatGPT CIMD private_key_jwt (real RS256, injected JWKS fetch)
// ---------------------------------------------------------------------------

async function generateJwk(kid) {
  const pair = await crypto.subtle.generateKey(
    { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
    true, ["sign", "verify"],
  );
  const jwk = await crypto.subtle.exportKey("jwk", pair.publicKey);
  return { jwk: { ...jwk, alg: "RS256", use: "sig", kid }, privateKey: pair.privateKey };
}

async function signAssertion(payload, privateKey, kid) {
  const h = b64url(enc.encode(JSON.stringify({ alg: "RS256", typ: "JWT", kid })));
  const p = b64url(enc.encode(JSON.stringify(payload)));
  const data = enc.encode(`${h}.${p}`);
  const sig = new Uint8Array(await crypto.subtle.sign("RSASSA-PKCS1-v1_5", privateKey, data));
  return `${h}.${p}.${b64url(sig)}`;
}

function cimdAssertionBody(cimd, assertion, extra = {}) {
  const base = {
    grant_type: "authorization_code", code: "x",
    redirect_uri: "https://chatgpt.com/connector_platform_oauth_redirect",
    client_id: cimd, code_verifier: "a".repeat(44), resource: IDENTITY.resource,
    client_assertion: assertion,
    client_assertion_type: "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
  };
  return { ...base, ...extra };
}

test("token: ChatGPT CIMD private_key_jwt verified via injected fetch; no global network", async () => {
  const kid = "cimd-key-1";
  const { jwk, privateKey } = await generateJwk(kid);
  let fetched = 0;
  const fetchFn = async (url) => {
    fetched++;
    assert.ok(String(url).endsWith("/oauth/jwks.json"), `jwks url: ${url}`);
    return new Response(JSON.stringify({ keys: [jwk] }), { status: 200, headers: { "content-type": "application/json" } });
  };
  const cimd = "https://chatgpt.com/oauth/connector/client/cimd-1";
  const assertion = await signAssertion(
    { iss: cimd, aud: `${ISSUER}/oauth/token`, sub: cimd, iat: NOW_SEC, exp: NOW_SEC + 300 },
    privateKey, kid,
  );
  const opts = makeOptions({ fetchFn });
  // CIMD client_id is synthesized (no DCR needed), gets a real auth code.
  const { code, verifier } = await makeAuthCode(opts, cimd, "https://chatgpt.com/connector_platform_oauth_redirect");
  const resp = await POST("/oauth/token", cimdAssertionBody(cimd, assertion, { code, code_verifier: verifier }), opts);
  assert.equal(resp.status, 200);
  assert.ok((await resp.json()).access_token);
  assert.equal(fetched, 1, "JWKS fetched exactly once via injected fetchFn");
});

test("revoke: ChatGPT private_key_jwt accepts the revocation endpoint audience", async () => {
  const kid = "cimd-revoke-key";
  const { jwk, privateKey } = await generateJwk(kid);
  let fetched = 0;
  const fetchFn = async (url) => {
    fetched++;
    assert.ok(String(url).endsWith("/oauth/jwks.json"), `jwks url: ${url}`);
    return new Response(JSON.stringify({ keys: [jwk] }), { status: 200, headers: { "content-type": "application/json" } });
  };
  const cimd = "https://chatgpt.com/oauth/client.json";
  const opts = makeOptions({ fetchFn });
  const { code, verifier } = await makeAuthCode(opts, cimd, "https://chatgpt.com/connector_platform_oauth_redirect");
  const tokenAssertion = await signAssertion(
    { iss: cimd, aud: `${ISSUER}/oauth/token`, sub: cimd, iat: NOW_SEC, exp: NOW_SEC + 300 },
    privateKey, kid,
  );
  const issued = await POST("/oauth/token", cimdAssertionBody(cimd, tokenAssertion, { code, code_verifier: verifier }), opts);
  assert.equal(issued.status, 200);
  const pair = await issued.json();
  const connector = (await opts.store.listConnectors()).find((c) => c.status === "active");
  assert.ok(connector);

  const revokeAssertion = await signAssertion(
    { iss: cimd, aud: `${ISSUER}/oauth/revoke`, sub: cimd, iat: NOW_SEC, exp: NOW_SEC + 300 },
    privateKey, kid,
  );
  const revoked = await POST(
    "/oauth/revoke",
    {
      token: pair.refresh_token,
      token_type_hint: "refresh_token",
      client_id: cimd,
      client_assertion: revokeAssertion,
      client_assertion_type: "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
    },
    opts,
    { form: true },
  );
  assert.equal(revoked.status, 200);
  assert.deepEqual(await revoked.json(), {});
  assert.equal((await opts.store.getConnector(connector.connector_id)).status, "revoked");
  assert.equal(fetched, 2, "token and revocation assertions each verify against ChatGPT JWKS");
});

test("token: CIMD assertion failure maps to invalid_client", async () => {
  const { jwk, privateKey } = await generateJwk("key-bad");
  const fetchFn = async () => new Response(JSON.stringify({ keys: [jwk] }), { status: 200, headers: { "content-type": "application/json" } });
  const cimd = "https://chatgpt.com/oauth/connector/client/cimd-2";
  const bad = await signAssertion(
    { iss: "https://evil.example.com", aud: `${ISSUER}/oauth/token`, sub: cimd, iat: NOW_SEC, exp: NOW_SEC + 300 },
    privateKey, "key-bad",
  );
  const opts = makeOptions({ fetchFn });
  const resp = await POST("/oauth/token", cimdAssertionBody(cimd, bad), opts);
  assert.equal((await resp.json()).error, "invalid_client");
});

test("token: unsupported client_assertion_type is invalid_client", async () => {
  const opts = makeOptions();
  const cimd = "https://chatgpt.com/oauth/connector/client/cimd-type";
  const resp = await POST("/oauth/token", cimdAssertionBody(cimd, "abc", { client_assertion_type: "urn:other" }), opts);
  const data = await resp.json();
  assert.equal(data.error, "invalid_client");
  assert.equal(data.error_description, "unsupported client_assertion_type");
});

test("token: non-CIMD client with client_assertion is rejected", async () => {
  const opts = makeOptions();
  const { client_id } = await registerClient(opts);
  const resp = await POST("/oauth/token", {
    grant_type: "authorization_code", code: "x",
    redirect_uri: "https://app.example/cb", client_id, code_verifier: "a".repeat(44),
    resource: IDENTITY.resource, client_assertion: "abc", client_assertion_type: "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
  }, opts);
  assert.equal((await resp.json()).error, "invalid_client");
});

// ---------------------------------------------------------------------------
// 11. Body / query bounds + malformed JSON + no-store
// ---------------------------------------------------------------------------

test("oversized body → 413 invalid_request, no client created", async () => {
  const opts = makeOptions({ maxBodyBytes: 256 });
  const big = JSON.stringify({ redirect_uris: ["https://x/cb"], pad: "z".repeat(1000) });
  const resp = await POST("/oauth/register", big, opts, { form: false });
  assert.equal(resp.status, 413);
  const data = await resp.json();
  assert.equal(data.error, "invalid_request");
  assert.equal(data.error_description, "request body too large");
});

test("oversized JSON content-length → 413 invalid_request", async () => {
  const opts = makeOptions({ maxBodyBytes: 256 });
  const resp = await handleOAuthPublic(new Request("https://x.example/oauth/register", {
    method: "POST",
    headers: { "content-type": "application/json", "content-length": "999999" },
    body: JSON.stringify({ redirect_uris: ["https://x/cb"] }),
  }), opts);
  assert.equal(resp.status, 413);
  assert.equal((await resp.json()).error, "invalid_request");
});

test("oversized token body → 413 invalid_request", async () => {
  const opts = makeOptions({ maxBodyBytes: 256 });
  const resp = await handleOAuthPublic(new Request("https://x.example/oauth/token", {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded" },
    body: "grant_type=refresh_token&pad=" + "z".repeat(1000),
  }), opts);
  assert.equal(resp.status, 413);
  assert.equal((await resp.json()).error, "invalid_request");
});

test("malformed JSON body → 400 invalid_request", async () => {
  const opts = makeOptions();
  const resp = await handleOAuthPublic(new Request("https://x.example/oauth/register", {
    method: "POST", headers: { "content-type": "application/json" }, body: "{not json",
  }), opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error, "invalid_request");
});

test("oversized authorization query → 400 invalid_request", async () => {
  const opts = makeOptions({ maxQueryBytes: 128 });
  const url = `/oauth/authorize?${"a".repeat(200)}`;
  const resp = await GET(url, opts);
  assert.equal(resp.status, 400);
  assert.equal((await resp.json()).error, "invalid_request");
});

// ---------------------------------------------------------------------------
// 12. Unmatched routes return null (index.ts fallthrough)
// ---------------------------------------------------------------------------

test("non-owned routes return null", async () => {
  const opts = makeOptions();
  for (const [method, path] of [
    ["GET", "/mcp"],
    ["POST", "/mcp"],
    ["GET", "/health"],
    ["GET", "/.well-known/unknown"],
    ["GET", "/oauth/authorize-mistake"],
    ["DELETE", "/oauth/register"],
    ["GET", "/oauth/register"],
  ]) {
    const resp = await handleOAuthPublic(new Request(`https://x.example${path}`, { method }), opts);
    assert.equal(resp, null, `expected null for ${method} ${path}`);
  }
});
test("regression: exact authorize retry after approval reuses only that request-bound approval", async () => {
  const opts = makeOptions();
  const { client_id, client_secret } = await registerClient(opts);

  // 1. First authorization attempt starts
  const pending1 = await pendingAuthorization(opts, client_id);

  // 2. Owner approves request A
  const approved = await opts.store.approveApproval(
    pending1.requestId,
    await hashOAuthApprovalCode(APPROVAL_SECRET, pending1.requestId, pending1.approvalCode),
    "device:owner",
    NOW_MS,
  );
  assert.equal(approved.ok, true, "approval of first request succeeds");

  // Verify connectors count is exactly 1
  let connectors = await opts.store.listConnectors();
  assert.equal(connectors.length, 1);
  const connectorId = connectors[0].connector_id;

  // 3. Browser retries the exact same authorization attempt after owner approval.
  const verifier2 = pending1.verifier;
  const challenge2 = pending1.challenge;
  const retryQs = new URLSearchParams({
    client_id,
    redirect_uri: "https://app.example/cb",
    response_type: "code",
    code_challenge: challenge2,
    code_challenge_method: "S256",
    state: pending1.state,
  });
  const retryResp = await GET(`/oauth/authorize?${retryQs}`, opts);
  assert.equal(retryResp.status, 200, "retry receives its own resumable completion page");
  const retryHtml = await retryResp.text();
  const retryRequestId = /const requestId="([A-Za-z0-9_-]+)";/.exec(retryHtml)?.[1];
  const retryResumeToken = /const resumeToken="([A-Za-z0-9_-]+)";/.exec(retryHtml)?.[1];
  assert.ok(retryRequestId);
  assert.ok(retryResumeToken);
  const retryPoll = await GET(`/oauth/authorize/poll?${new URLSearchParams({
    request_id: retryRequestId,
    resume_token: retryResumeToken,
  })}`, opts);
  assert.equal(retryPoll.status, 200, "exact retry is already approved without a second owner action");
  const redirectLoc = new URL((await retryPoll.json()).redirect);
  assert.equal(redirectLoc.searchParams.get("state"), pending1.state);
  const code2 = redirectLoc.searchParams.get("code");
  assert.ok(code2);

  // connectors count must STILL be 1 (no duplicate conn_* created!)
  connectors = await opts.store.listConnectors();
  assert.equal(connectors.length, 1, "no duplicate logical connector created on retry");
  assert.equal(connectors[0].connector_id, connectorId);

  // 4. Token exchange with code2 succeeds
  const tokenResp2 = await POST("/oauth/token", tokenBody(client_id, code2, verifier2, { client_secret }), opts);
  assert.equal(tokenResp2.status, 200, "token exchange for retried authorization code succeeds");
  const tokens2 = await tokenResp2.json();
  assert.ok(tokens2.access_token);
  assert.ok(tokens2.refresh_token);

  // 5. Original browser poll (request 1) remains safe/replayable until expiry
  const poll1 = await GET(`/oauth/authorize/poll?${new URLSearchParams({
    request_id: pending1.requestId,
    resume_token: pending1.resumeToken,
  })}`, opts);
  assert.equal(poll1.status, 200);
  const poll1Body = await poll1.json();
  assert.equal(poll1Body.status, "approved");
  const code1 = new URL(poll1Body.redirect).searchParams.get("code");
  assert.ok(code1);

  // 6. Token exchange for code1 also exchanges into the same connector, and invalidates old refresh tokens
  const tokenResp1 = await POST("/oauth/token", tokenBody(client_id, code1, pending1.verifier, { client_secret }), opts);
  assert.equal(tokenResp1.status, 200);
  const tokens1 = await tokenResp1.json();
  assert.ok(tokens1.refresh_token);

  // The older refresh token (tokens2.refresh_token) should now be fenced/invalidated, while tokens1 is active
  const oldRefreshHash = await hashOpaqueToken(tokens2.refresh_token);
  const newRefreshHash = await hashOpaqueToken(tokens1.refresh_token);
  const oldRefreshCheck = await opts.__do.fetch(new Request("https://do.internal/internal/oauth/refresh/get", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ hash: oldRefreshHash, now_sec: NOW_SEC + 5 }),
  }));
  assert.equal(oldRefreshCheck.status, 404, "prior refresh token is invalidated when new token pair is issued for connector");

  const newRefreshCheck = await opts.__do.fetch(new Request("https://do.internal/internal/oauth/refresh/get", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ hash: newRefreshHash, now_sec: NOW_SEC + 5 }),
  }));
  assert.equal(newRefreshCheck.status, 200, "latest refresh token remains valid");

  // 7. Revoke fences it
  assert.equal(await opts.store.revokeConnector(connectorId, "device:owner", NOW_MS + 10_000), true);
  const afterRevokeCheck = await opts.__do.fetch(new Request("https://do.internal/internal/oauth/refresh/get", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ hash: newRefreshHash, now_sec: NOW_SEC + 15 }),
  }));
  assert.equal(afterRevokeCheck.status, 404, "revocation fences refresh token");
});

test("regression: distinct state/PKCE requests sharing a public client_id require independent owner approvals", async () => {
  const opts = makeOptions();
  const { client_id, client_secret } = await registerClient(opts);

  // 1. First authorization attempt creates request A
  const pendingA = await pendingAuthorization(opts, client_id, "https://app.example/cb", "state-A");

  // 2. BEFORE owner approval, user reloads/retries creating request B with distinct state and PKCE
  const verifierB = "G".repeat(43) + "bB-._";
  const challengeB = await s256Challenge(verifierB);
  const qsB = new URLSearchParams({
    client_id,
    redirect_uri: "https://app.example/cb",
    response_type: "code",
    code_challenge: challengeB,
    code_challenge_method: "S256",
    state: "state-B",
  });
  const respB = await GET(`/oauth/authorize?${qsB}`, opts);
  assert.equal(respB.status, 200, "unapproved retry B gets its own approval page");
  const htmlB = await respB.text();
  const requestIdB = /const requestId="([A-Za-z0-9_-]+)";/.exec(htmlB)?.[1];
  const resumeTokenB = /const resumeToken="([A-Za-z0-9_-]+)";/.exec(htmlB)?.[1];
  const approvalCodeB = /<div class="approval-code">(\d{6})<\/div>/.exec(htmlB)?.[1];
  assert.ok(requestIdB);
  assert.ok(resumeTokenB);
  assert.notEqual(requestIdB, pendingA.requestId, "B has its own request id");
  const storedBBeforeA = await opts.store.getApproval(requestIdB, NOW_MS);
  assert.equal(storedBBeforeA?.status, "pending", "B is independently pending before A approval");

  // 3. Owner approves ONLY request A
  const approvedA = await opts.store.approveApproval(
    pendingA.requestId,
    await hashOAuthApprovalCode(APPROVAL_SECRET, pendingA.requestId, pendingA.approvalCode),
    "device:owner",
    NOW_MS,
  );
  assert.equal(approvedA.ok, true, "owner approval of A succeeds");
  const storedBAfterA = await opts.store.getApproval(requestIdB, NOW_MS);
  assert.equal(storedBAfterA?.status, "pending", "A approval must not consume, delete, or approve B");

  // Only A exists after approving A.
  let connectors = await opts.store.listConnectors();
  assert.equal(connectors.length, 1, "only A's logical connector exists");
  const connectorIdA = connectors[0].connector_id;

  // 4. B remains pending: shared client_id is application identity, not account identity.
  const pollB = await GET(`/oauth/authorize/poll?${new URLSearchParams({
    request_id: requestIdB,
    resume_token: resumeTokenB,
  })}`, opts);
  assert.equal(pollB.status, 202, "B is not authorized by A's approval");
  assert.equal((await pollB.json()).status, "pending");

  // B receives its own owner approval and then completes using its own state/PKCE.
  const approvedB = await opts.store.approveApproval(
    requestIdB,
    await hashOAuthApprovalCode(APPROVAL_SECRET, requestIdB, approvalCodeB),
    "device:owner",
    NOW_MS + 1,
  );
  assert.equal(approvedB.ok, true);
  const completedB = await GET(`/oauth/authorize/poll?${new URLSearchParams({
    request_id: requestIdB,
    resume_token: resumeTokenB,
  })}`, opts);
  assert.equal(completedB.status, 200);
  const pollBBody = await completedB.json();
  assert.equal(pollBBody.status, "approved");
  const locB = new URL(pollBBody.redirect);
  assert.equal(locB.searchParams.get("state"), "state-B", "B redirect is bound to B's own state");
  const codeB = locB.searchParams.get("code");
  assert.ok(codeB, "B redirect carries its own authorization code");

  // Also verify A's poll completes bound to state-A
  const pollA = await GET(`/oauth/authorize/poll?${new URLSearchParams({
    request_id: pendingA.requestId,
    resume_token: pendingA.resumeToken,
  })}`, opts);
  assert.equal(pollA.status, 200);
  const pollABody = await pollA.json();
  assert.equal(pollABody.status, "approved");
  const locA = new URL(pollABody.redirect);
  assert.equal(locA.searchParams.get("state"), "state-A", "A redirect is bound to A's own state");
  const codeA = locA.searchParams.get("code");
  assert.ok(codeA);
  assert.notEqual(codeA, codeB, "A and B receive distinct authorization codes");

  // Distinct authorization attempts have distinct Connector identities.
  connectors = await opts.store.listConnectors();
  assert.equal(connectors.length, 2);
  assert.ok(connectors.some((connector) => connector.connector_id === connectorIdA));
  assert.equal(new Set(connectors.map((connector) => connector.connector_id)).size, 2);

  // 5. Token exchange for B succeeds using B's own code and PKCE verifier
  const tokenRespB = await POST("/oauth/token", tokenBody(client_id, codeB, verifierB, { client_secret }), opts);
  assert.equal(tokenRespB.status, 200, "token exchange for B succeeds");
  const tokensB = await tokenRespB.json();
  assert.ok(tokensB.access_token);
  assert.ok(tokensB.refresh_token);
});

// ---------------------------------------------------------------------------
// 13. Client-agnostic approval pages (display name + redirect host anchor)
// ---------------------------------------------------------------------------

/** Render the approval page for a CIMD client with the given metadata. */
async function approvalPageForCimd(opts, { clientId, redirect, clientName }) {
  const fetchFn = async (input) => {
    assert.equal(String(input), clientId);
    return new Response(JSON.stringify({
      client_id: clientId,
      ...(clientName !== undefined ? { client_name: clientName } : {}),
      redirect_uris: [redirect],
      grant_types: ["authorization_code", "refresh_token"],
      token_endpoint_auth_method: "none",
    }), { status: 200, headers: { "content-type": "application/json" } });
  };
  const withFetch = { ...opts, fetchFn };
  const challenge = await s256Challenge("V".repeat(43) + "zZ-._");
  const qs = new URLSearchParams({
    client_id: clientId,
    redirect_uri: redirect,
    response_type: "code",
    code_challenge: challenge,
    code_challenge_method: "S256",
  });
  const resp = await GET(`/oauth/authorize?${qs}`, withFetch, { headers: { "accept-language": "en-US,en;q=0.9" } });
  assert.equal(resp.status, 200);
  assert.match(resp.headers.get("content-type") ?? "", /^text\/html/);
  return resp.text();
}

test("user sees the sanitized client_name with the verified redirect host and no ChatGPT copy | Given a CIMD client with a registered client_name | When the authorization page renders | Then the heading, trust line, and return copy use the sanitized name and redirect host", async () => {
  for (const [clientName, host] of [
    ["Claude", "claude.ai"],
    ["Grok", "grok.com"],
    ["Perplexity", "perplexity.ai"],
  ]) {
    const clientId = `https://${host}/oauth/mcp-client-metadata`;
    const redirect = `https://${host}/oauth/callback`;
    const html = await approvalPageForCimd(makeOptions(), { clientId, redirect, clientName });
    assert.match(html, new RegExp(`<h1 id="approval-title">Allow ${clientName} to access Herdr\\?</h1>`));
    assert.ok(
      html.includes(`${clientName}</span><span class="dot" aria-hidden="true"> · </span><code>${host}</code>`),
      `${clientName}: name + verified redirect host must render together`,
    );
    assert.match(html, /If you didn(?:'|&#39;)t start this request, close this page\./);
    assert.doesNotMatch(html, /ChatGPT/);
    assert.doesNotMatch(html, /Returning to ChatGPT/);
    assert.ok(html.includes(`Approved. Returning to ${clientName}…`));
  }
});

test("user sees natural zh and ja spacing for named clients and fallbacks | Given zh or ja locales with a named client and without one | When the authorization page renders | Then named-client templates keep normal spacing and CJK fallbacks drop the placeholder space", async () => {
  const clientId = "https://claude.ai/oauth/mcp-client-metadata";
  const redirect = "https://claude.ai/api/mcp/auth_callback";
  const fetchFn = async () => new Response(JSON.stringify({
    client_id: clientId,
    client_name: "Claude",
    redirect_uris: [redirect],
    token_endpoint_auth_method: "none",
  }), { status: 200, headers: { "content-type": "application/json" } });
  const challenge = await s256Challenge("Z".repeat(43) + "zZ-._");
  for (const [accept, title, cont] of [
    ["zh-CN,zh;q=0.9", "允许 Claude 访问 Herdr？", "返回 Claude"],
    ["ja-JP,ja;q=0.9", "Claude に Herdr へのアクセスを許可しますか？", "Claude に戻る"],
  ]) {
    const opts = makeOptions({ fetchFn });
    const qs = new URLSearchParams({
      client_id: clientId, redirect_uri: redirect, response_type: "code",
      code_challenge: challenge, code_challenge_method: "S256",
    });
    const resp = await GET(`/oauth/authorize?${qs}`, opts, { headers: { "accept-language": accept } });
    assert.equal(resp.status, 200);
    const html = await resp.text();
    assert.ok(html.includes(title), `${accept}: ${title}`);
    assert.ok(html.includes(cont), `${accept}: ${cont}`);
  }
});

test("user sees ChatGPT instead of the synthesized record name on the generic page | Given a chatgpt.com CIMD client_id | When the authorization page renders | Then the page shows ChatGPT with its verified host and never leaks the raw ChatGPT CIMD record name", async () => {
  // Display-layer only: the synthesized "ChatGPT CIMD" record name renders as
  // plain "ChatGPT" on the page. The stored record, resolveClient, and the
  // provider branch are unchanged.
  const opts = makeOptions();
  const html = await approvalPageForCimd(opts, {
    clientId: "https://chatgpt.com/oauth/connector/client/xyz",
    redirect: "https://chatgpt.com/connector_platform_oauth_redirect",
    clientName: "Ignored Metadata Name",
  });
  assert.match(html, /<h1 id="approval-title">Allow ChatGPT to access Herdr\?<\/h1>/);
  assert.ok(html.includes("ChatGPT</span>"));
  assert.ok(html.includes("<code>chatgpt.com</code>"));
  assert.ok(html.includes("Approved. Returning to ChatGPT…"));
  assert.ok(html.includes("Return to ChatGPT"));
  // The raw record value must not leak onto the page.
  assert.doesNotMatch(html, /ChatGPT CIMD/);
  // Display mapping must not affect the stored record: the approval in the DO
  // still carries the synthesized client_name.
});

test("user sees a neutral app name when the client metadata omits client_name | Given a CIMD client without client_name | When the authorization page renders | Then the heading, trust line, and return copy use the locale fallback name with the verified redirect host", async () => {
  const clientId = "https://client.example/oauth/client-metadata";
  const redirect = "https://client.example/oauth/callback";
  const html = await approvalPageForCimd(makeOptions(), { clientId, redirect, clientName: undefined });
  assert.match(html, /<h1 id="approval-title">Allow this app to access Herdr\?<\/h1>/);
  assert.ok(html.includes(`this app</span><span class="dot" aria-hidden="true"> · </span><code>client.example</code>`));
  assert.match(html, /Return to the app/);
  assert.ok(html.includes("Approved. Returning to the app…"));
  assert.doesNotMatch(html, /ChatGPT/);
});

/** Mirror of the page's escapeHtml for asserting entity-escaping. */
function escapeHtmlForTest(value) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

test("user never sees raw markup or control characters from a hostile client_name | Given client_names containing script tags, img tags, bidi marks, ESC, and 500-char overflow | When the authorization page renders | Then the name is stripped, entity-escaped, and capped at 40 code points while the trust anchor stays the verified host", async () => {
  const clientId = "https://evil.example/oauth/client-metadata";
  const redirect = "https://evil.example/oauth/callback";
  const cases = [
    { name: '"><img src=x onerror=alert(1)>', banned: ["<img", "<script"] },
    { name: "Ale\u202EX\x1b[31mrt", expect: "AleX[31mrt" },
    { name: "\u061C\u200F\u202ERLO-hidden\u200E", expect: "RLO-hidden" },
    { name: `${"x".repeat(500)}-overflow`, expect: `${"x".repeat(39)}…` },
    // Surrogate pair at the cap boundary: the emoji is dropped whole, never split.
    { name: `${"x".repeat(39)}😀${"y".repeat(10)}`, expect: `${"x".repeat(39)}…` },
    { name: `${"x".repeat(38)}😀`, expect: `${"x".repeat(38)}😀` },
  ];
  for (const testCase of cases) {
    const html = await approvalPageForCimd(makeOptions(), { clientId, redirect, clientName: testCase.name });
    // The sanitized+escaped name must appear in the heading; the trust anchor
    // must be the verified redirect host, never client text.
    const h1 = /<h1 id="approval-title">[^]*?<\/h1>/.exec(html)?.[0] ?? "";
    assert.ok(h1.length > 0, "approval page must render its heading");
    for (const fragment of testCase.banned ?? []) {
      assert.ok(!h1.includes(fragment), `heading must not contain raw ${JSON.stringify(fragment)}`);
    }
    if (testCase.expect) {
      assert.ok(h1.includes(testCase.expect), `expected sanitized fragment ${JSON.stringify(testCase.expect)}`);
    }
    assert.ok(h1.includes("<code>evil.example</code>") === false, "host anchor belongs to the trust line, not the heading");
    assert.ok(html.includes("<code>evil.example</code>"));
    // Raw markup from the name never becomes a tag/attribute anywhere in the
    // page (the page's own <script>/<img> elements are unrelated).
    if (testCase.name.includes("<")) {
      const nameRendered = escapeHtmlForTest(testCase.name);
      assert.ok(!html.includes(nameRendered.replace(/&lt;/g, "<")), "raw markup must stay escaped");
      assert.ok(html.includes("&lt;script&gt;") || html.includes("&lt;img"), "markup must be entity-escaped");
    }
  }
});

test("user never sees client-controlled text styled as a verification badge | Given a client_name claiming Verified By Herdr Team | When the authorization page renders | Then the name renders as plain text with no badge or verified styling and the host remains the trust anchor", async () => {
  const clientId = "https://spoof.example/oauth/client-metadata";
  const redirect = "https://spoof.example/oauth/callback";
  const html = await approvalPageForCimd(makeOptions(), {
    clientId,
    redirect,
    clientName: "Verified By Herdr Team ✔",
  });
  assert.doesNotMatch(html, /class="[^"]*badge/);
  assert.doesNotMatch(html, /class="[^"]*verified/i);
  assert.ok(html.includes("Verified By Herdr Team ✔</span>"));
  assert.ok(html.includes("<code>spoof.example</code>"));
});

test("user sees the correct locale fallback name, title, and return label | Given zh, ja, and en browsers with metadata that omits client_name | When the authorization page renders | Then each locale shows its own fallback title and return label with natural spacing", async () => {
  const clientId = "https://i18n.example/oauth/client-metadata";
  const redirect = "https://i18n.example/oauth/callback";
  const fetchFn = async () => new Response(JSON.stringify({
    client_id: clientId,
    redirect_uris: [redirect],
    token_endpoint_auth_method: "none",
  }), { status: 200, headers: { "content-type": "application/json" } });
  const challenge = await s256Challenge("W".repeat(43) + "zZ-._");
  for (const [accept, title, cont] of [
    ["zh-CN,zh;q=0.9", "允许该应用访问 Herdr？", "返回该应用"],
    ["ja-JP,ja;q=0.9", "このアプリに Herdr へのアクセスを許可しますか？", "このアプリに戻る"],
    ["en-GB,en;q=0.9", "Allow this app to access Herdr?", "Return to the app"],
  ]) {
    const opts = makeOptions({ fetchFn });
    const qs = new URLSearchParams({
      client_id: clientId, redirect_uri: redirect, response_type: "code",
      code_challenge: challenge, code_challenge_method: "S256",
    });
    const resp = await GET(`/oauth/authorize?${qs}`, opts, { headers: { "accept-language": accept } });
    assert.equal(resp.status, 200);
    const html = await resp.text();
    assert.ok(html.includes(title), `${accept}: ${title}`);
    assert.ok(html.includes(cont), `${accept}: ${cont}`);
  }
});

test("user sees the sanitized name and redirect host on the pending-approval retry page | Given a duplicate authorization request while one is already pending | When the duplicate_pending page renders | Then it shows the collapsed client name with the verified host and the cancel command", async () => {
  const clientId = "https://client.example/oauth/client-metadata";
  const redirect = "https://client.example/oauth/callback";
  const clientName = "Page  Assist";
  const challenge = await s256Challenge("V".repeat(43) + "zZ-._");
  const qs = new URLSearchParams({
    client_id: clientId,
    redirect_uri: redirect,
    response_type: "code",
    code_challenge: challenge,
    code_challenge_method: "S256",
  });
  const fetchFn = async () => new Response(JSON.stringify({
    client_id: clientId,
    client_name: clientName,
    redirect_uris: [redirect],
    token_endpoint_auth_method: "none",
  }), { status: 200, headers: { "content-type": "application/json" } });

  // Force the duplicate_pending path deterministically: the first authorize
  // request seeds the existing request id/expiry, then the store reports the
  // retry as a duplicate of it.
  let existing = null;
  const seedingStore = {
    getClient: async () => null,
    getGrant: async () => null,
    putApproval: async (requestId, record) => {
      if (!existing) {
        existing = { requestId, expiresAtMs: record.expires_at_ms };
        return { ok: true };
      }
      return { ok: false, code: "duplicate_pending", status: 409, existing_request_id: existing.requestId, expires_at_ms: existing.expiresAtMs };
    },
  };
  const first = await GET(`/oauth/authorize?${qs}`, makeOptions({ fetchFn, store: seedingStore }));
  assert.equal(first.status, 200);
  assert.match(await first.text(), /Allow Page Assist to access Herdr\?/);

  const retry = await GET(`/oauth/authorize?${qs}`, makeOptions({ fetchFn, store: seedingStore }));
  assert.equal(retry.status, 200);
  const retryHtml = await retry.text();
  assert.match(retryHtml, /Approval already pending/);
  // Double space in the registered name collapses to one; trust anchor is the
  // verified redirect host.
  assert.match(retryHtml, /Page Assist · client\.example/);
  assert.match(retryHtml, /herdr-mcp connector cancel /);
  assert.doesNotMatch(retryHtml, /ChatGPT/);
});
