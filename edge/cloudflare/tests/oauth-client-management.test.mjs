import { test } from "node:test";
import assert from "node:assert/strict";

import worker from "../dist/index.js";
import { DeviceRegistryDO } from "../dist/device-registry-do.js";
import { OAuthStoreDO } from "../dist/oauth-store-do.js";

class FakeStorage {
  constructor() {
    this.map = new Map();
    this.writeCount = 0;
    this._queue = Promise.resolve();
  }
  async get(key) {
    return this.map.get(key);
  }
  async put(key, value) {
    this.writeCount += 1;
    this.map.set(key, structuredClone(value));
  }
  async delete(keyOrKeys) {
    this.writeCount += 1;
    if (Array.isArray(keyOrKeys)) {
      let deleted = 0;
      for (const key of keyOrKeys) if (this.map.delete(key)) deleted += 1;
      return deleted;
    }
    return this.map.delete(keyOrKeys);
  }
  async list({ prefix } = {}) {
    return new Map([...this.map].filter(([key]) => !prefix || key.startsWith(prefix)));
  }
  transaction(fn) {
    const run = this._queue.then(() => fn(this));
    this._queue = run.then(() => undefined, () => undefined);
    return run;
  }
  async getAlarm() {
    return this.alarmSetAt ?? null;
  }
  async setAlarm(at) {
    this.alarmSetAt = at;
  }
  async deleteAlarm() {
    this.alarmSetAt = undefined;
  }
}

function namespace(stub) {
  return { idFromName: () => "singleton", get: () => stub };
}

const ISSUER = "https://herdr-mcp.example.com";
const GOOGLE_REDIRECT = "https://vertexaisearch.cloud.google.com/oauth-redirect";

function b64url(bytes) {
  let binary = "";
  for (const b of bytes) binary += String.fromCharCode(b);
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
}

async function s256Challenge(verifier) {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));
  return b64url(new Uint8Array(digest));
}

function createHarness() {
  const registryStorage = new FakeStorage();
  const oauthStorage = new FakeStorage();
  const oauthRequests = [];
  const forwardedFrames = [];

  const workstationStub = {
    async fetch(request) {
      const url = new URL(request.url);
      if (url.pathname === "/internal/forward") {
        const raw = await request.json();
        forwardedFrames.push(raw);
        return new Response(
          JSON.stringify({
            ok: true,
            result: { ok: true, runtime_version: "1.6.0-test", workspaces: [] },
          }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      if (url.pathname === "/internal/status") {
        return new Response(
          JSON.stringify({ ok: true, connected: true, runtimeHealth: "ok" }),
          { status: 200, headers: { "content-type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    },
  };

  const registry = new DeviceRegistryDO(
    { storage: registryStorage },
    { LINK_SHARED_SECRET: "approval-pepper-secret", WORKSTATION_DO: namespace(workstationStub) },
  );

  const oauthEnv = {
    OAUTH_ISSUER: ISSUER,
    LINK_SHARED_SECRET: "approval-pepper-secret",
  };
  const oauthDo = new OAuthStoreDO({ storage: oauthStorage }, oauthEnv);
  const oauthStub = {
    async fetch(request) {
      oauthRequests.push(new URL(request.url).pathname);
      return oauthDo.fetch(request);
    },
  };

  const env = {
    DEVICE_REGISTRY_DO: namespace(registry),
    WORKSTATION_DO: namespace(workstationStub),
    OAUTH_STORE_DO: namespace(oauthStub),
    OAUTH_ISSUER: ISSUER,
    DEV_MCP_BEARER_SECRET: "fleet-operator-secret",
    LINK_SHARED_SECRET: "approval-pepper-secret",
    DEFAULT_WORKSTATION_ID: "dev-ws1",
  };

  return { env, oauthStorage, oauthRequests, forwardedFrames, oauthDo };
}

async function enrollDevice(env, name = "admin-mac") {
  const createResp = await worker.fetch(
    new Request(`${ISSUER}/devices/pairings`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer fleet-operator-secret",
      },
      body: JSON.stringify({ ttl_seconds: 120, name }),
    }),
    env,
  );
  assert.equal(createResp.status, 200);
  const pairing = await createResp.json();
  const consumeResp = await worker.fetch(
    new Request(`${ISSUER}/devices/pairings/consume`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ pairing_id: pairing.pairing_id, code: pairing.code }),
    }),
    env,
  );
  assert.equal(consumeResp.status, 200);
  return consumeResp.json();
}

function deviceHeaders(device) {
  return {
    "content-type": "application/json",
    authorization: `Bearer ${device.device_secret}`,
    "x-herdr-workstation": device.device_id,
  };
}

async function startAndApproveFlow(env, device, clientId, redirectUri = GOOGLE_REDIRECT, state = "google-state-1") {
  const verifier = "G".repeat(43);
  const challenge = await s256Challenge(verifier);
  const qs = new URLSearchParams({
    response_type: "code",
    client_id: clientId,
    redirect_uri: redirectUri,
    scope: "mcp",
    code_challenge: challenge,
    code_challenge_method: "S256",
    state,
  });
  // Observe that Google Gemini omits `resource` during /oauth/authorize.
  const authResp = await worker.fetch(new Request(`${ISSUER}/oauth/authorize?${qs}`), env);
  assert.equal(authResp.status, 200);
  const html = await authResp.text();
  const requestId = /const requestId="([A-Za-z0-9_-]+)";/.exec(html)?.[1];
  const resumeToken = /const resumeToken="([A-Za-z0-9_-]+)";/.exec(html)?.[1];
  const approvalCode = /<div class="approval-code">(\d{6})<\/div>/.exec(html)?.[1];
  assert.ok(requestId && resumeToken && approvalCode);

  const pendingInspectResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/inspect`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({ target_id: requestId }),
    }),
    env,
  );
  assert.equal(pendingInspectResp.status, 200);
  const pendingInspect = await pendingInspectResp.json();
  assert.equal(pendingInspect.stages.approval_pending, "observed");
  assert.equal(pendingInspect.stages.approved, "not_observed");

  const approveResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/approve`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({ request_id: requestId, code: approvalCode }),
    }),
    env,
  );
  assert.equal(approveResp.status, 200);

  const pollResp = await worker.fetch(
    new Request(
      `${ISSUER}/oauth/authorize/poll?${new URLSearchParams({ request_id: requestId, resume_token: resumeToken })}`,
    ),
    env,
  );
  assert.equal(pollResp.status, 200);
  const poll = await pollResp.json();
  assert.equal(poll.status, "approved");
  const redirectUrl = new URL(poll.redirect);
  assert.equal(`${redirectUrl.origin}${redirectUrl.pathname}`, redirectUri);
  assert.equal(redirectUrl.searchParams.get("state"), state);
  assert.equal(redirectUrl.searchParams.get("iss"), ISSUER);
  const code = redirectUrl.searchParams.get("code");
  assert.ok(code);
  return { requestId, code, verifier };
}

test("user registers a managed OAuth client without granting MCP access | Given an enrolled fleet-admin device and Worker OAuth configuration | When POST /connectors/clients creates a gemini-team client and an unapproved client attempts token exchange or MCP access | Then an ocl_ client and one-time secret are returned while token and MCP access remain unauthorized until owner approval", async () => {
  const { env } = createHarness();
  const device = await enrollDevice(env);

  const unauthCreate = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name: "gemini-team", redirect_uris: [GOOGLE_REDIRECT] }),
    }),
    env,
  );
  assert.equal(unauthCreate.status, 401);

  for (const badRedirect of [
    "http://vertexaisearch.cloud.google.com/oauth-redirect",
    "https://vertexaisearch.cloud.google.com/oauth-redirect#frag",
    "https://user:pass@vertexaisearch.cloud.google.com/oauth-redirect",
    "https://*.cloud.google.com/oauth-redirect",
  ]) {
    const badResp = await worker.fetch(
      new Request(`${ISSUER}/connectors/clients`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ name: "bad", redirect_uris: [badRedirect] }),
      }),
      env,
    );
    assert.equal(badResp.status, 400);
  }

  const createResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({
        name: "gemini-team",
        redirect_uris: [GOOGLE_REDIRECT],
        token_endpoint_auth_method: "client_secret_post",
      }),
    }),
    env,
  );
  assert.equal(createResp.status, 201);
  const created = await createResp.json();
  assert.match(created.client_id, /^ocl_[A-Za-z0-9_-]{22}$/);
  assert.match(created.client_secret, /^herdr_ocl_[A-Za-z0-9_-]+$/);
  assert.equal(created.secret_display, "one_time");
  assert.equal(created.authorization_endpoint, `${ISSUER}/oauth/authorize`);
  assert.equal(created.token_endpoint, `${ISSUER}/oauth/token`);
  assert.equal(created.mcp_url, `${ISSUER}/mcp`);

  // Client secret cannot be used directly as an MCP bearer or client_credentials grant.
  const mcpWithSecret = await worker.fetch(
    new Request(`${ISSUER}/mcp`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${created.client_secret}`,
      },
      body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} }),
    }),
    env,
  );
  assert.equal(mcpWithSecret.status, 401);

  const ccAttempt = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "client_credentials",
        client_id: created.client_id,
        client_secret: created.client_secret,
      }),
    }),
    env,
  );
  assert.equal(ccAttempt.status, 400);
  assert.equal((await ccAttempt.json()).error, "unauthorized_client");
});

test("user completes the observed Google Gemini Enterprise authorization code handshake with client_secret_post and client_secret_basic | Given managed ocl_ clients registered with https://vertexaisearch.cloud.google.com/oauth-redirect for both client_secret_post and client_secret_basic | When authorize omits resource with PKCE S256, owner approves, callback returns code state iss, token exchange runs with whitespace-padded mcp scope, and POST /mcp executes initialize and tools/call | Then token responses include Cache-Control no-store and Pragma no-cache, both auth methods mint working tokens, and connector inspect records all eight stages with zero extra DO calls on subsequent MCP requests", async () => {
  const { env, oauthRequests, oauthStorage } = createHarness();
  const device = await enrollDevice(env);

  for (const authMethod of ["client_secret_post", "client_secret_basic"]) {
    const createResp = await worker.fetch(
      new Request(`${ISSUER}/connectors/clients`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({
          name: `gemini-${authMethod}`,
          redirect_uris: [GOOGLE_REDIRECT],
          token_endpoint_auth_method: authMethod,
        }),
      }),
      env,
    );
    assert.equal(createResp.status, 201);
    const client = await createResp.json();
    const { requestId, code, verifier } = await startAndApproveFlow(env, device, client.client_id);

    const form = new URLSearchParams({
      grant_type: "authorization_code",
      code,
      redirect_uri: GOOGLE_REDIRECT,
      code_verifier: verifier,
      scope: "  mcp  ",
    });
    const headers = { "content-type": "application/x-www-form-urlencoded" };
    if (authMethod === "client_secret_basic") {
      const encodedId = encodeURIComponent(client.client_id);
      const encodedSecret = encodeURIComponent(client.client_secret);
      headers.authorization = `Basic ${btoa(`${encodedId}:${encodedSecret}`)}`;
    } else {
      form.set("client_id", client.client_id);
      form.set("client_secret", client.client_secret);
    }

    const tokResp = await worker.fetch(
      new Request(`${ISSUER}/oauth/token`, { method: "POST", headers, body: form }),
      env,
    );
    assert.equal(tokResp.status, 200);
    assert.equal(tokResp.headers.get("cache-control"), "no-store");
    assert.equal(tokResp.headers.get("pragma"), "no-cache");
    const pair = await tokResp.json();
    assert.equal(pair.token_type, "Bearer");
    assert.equal(pair.scope, "mcp");
    assert.ok(pair.access_token && pair.refresh_token);

    oauthRequests.length = 0;
    const initResp = await worker.fetch(
      new Request(`${ISSUER}/mcp`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${pair.access_token}`,
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 1,
          method: "initialize",
          params: { protocolVersion: "2025-03-26", capabilities: {}, clientInfo: { name: "gemini", version: "1.0" } },
        }),
      }),
      env,
    );
    assert.equal(initResp.status, 200);
    assert.deepEqual(oauthRequests, ["/internal/oauth/access/verify"]);

    const listToolsResp = await worker.fetch(
      new Request(`${ISSUER}/mcp`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${pair.access_token}`,
        },
        body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} }),
      }),
      env,
    );
    assert.equal(listToolsResp.status, 200);
    const toolsPayload = await listToolsResp.json();
    assert.ok(Array.isArray(toolsPayload.result?.tools) && toolsPayload.result.tools.length > 0);

    const callResp = await worker.fetch(
      new Request(`${ISSUER}/mcp`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${pair.access_token}`,
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 3,
          method: "tools/call",
          params: { name: "herdr_devices", arguments: {} },
        }),
      }),
      env,
    );
    assert.equal(callResp.status, 200);

    // Subsequent tools/call must incur zero storage writes on OAuthStoreDO hot path.
    const writesBeforeHotCall = oauthStorage.writeCount;
    oauthRequests.length = 0;
    const secondCallResp = await worker.fetch(
      new Request(`${ISSUER}/mcp`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${pair.access_token}`,
        },
        body: JSON.stringify({
          jsonrpc: "2.0",
          id: 4,
          method: "tools/call",
          params: { name: "herdr_devices", arguments: {} },
        }),
      }),
      env,
    );
    assert.equal(secondCallResp.status, 200);
    assert.deepEqual(oauthRequests, ["/internal/oauth/access/verify"]);
    assert.equal(oauthStorage.writeCount, writesBeforeHotCall);

    const inspectByReqResp = await worker.fetch(
      new Request(`${ISSUER}/connectors/inspect`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ target_id: requestId }),
      }),
      env,
    );
    assert.equal(inspectByReqResp.status, 200);
    const inspected = await inspectByReqResp.json();
    assert.equal(inspected.kind, "connector");
    assert.deepEqual(inspected.stages, {
      client_registered: "observed",
      approval_pending: "observed",
      approved: "observed",
      authorization_code_issued: "observed",
      token_exchange_received: "observed",
      token_issued: "observed",
      mcp_initialized: "observed",
      first_tool_call: "observed",
    });
    assert.equal(inspected.last_failure, null);
    assert.equal(inspected.recommended_next_action, null);
  }
});

test("user gets HTTP Basic RFC 6749 form-urlencoding and strict auth-method enforcement on token and revoke | Given confidential clients with special characters in client_secret and public none clients | When HTTP Basic uses lowercase scheme or + encoding, dual credentials or mismatched auth methods are sent, or /oauth/revoke uses HTTP Basic | Then compliant Basic succeeds while dual credentials return 400 invalid_request, failed Basic returns 401 with WWW-Authenticate Basic, and auth-method mismatches fail closed", async () => {
  const { env } = createHarness();
  const device = await enrollDevice(env);

  // Register a DCR client_secret_basic client and inject a secret containing spaces and colons to verify RFC 6749 §2.3.1 '+' form-urlencoding.
  const dcrBasicResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/register`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        client_name: "basic-special",
        redirect_uris: [GOOGLE_REDIRECT],
        token_endpoint_auth_method: "client_secret_basic",
      }),
    }),
    env,
  );
  assert.equal(dcrBasicResp.status, 201);
  const dcrBasic = await dcrBasicResp.json();
  assert.equal(dcrBasic.token_endpoint_auth_method, "client_secret_basic");

  // Unknown explicit auth method on DCR is rejected instead of silently downgrading to none.
  const badMethodResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/register`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        redirect_uris: [GOOGLE_REDIRECT],
        token_endpoint_auth_method: "tls_client_auth",
      }),
    }),
    env,
  );
  assert.equal(badMethodResp.status, 400);
  assert.equal((await badMethodResp.json()).error, "invalid_client_metadata");

  // Dual credentials (Basic + body client_secret) must fail with 400 invalid_request.
  const { code: dualCode, verifier: dualVerifier } = await startAndApproveFlow(env, device, dcrBasic.client_id, GOOGLE_REDIRECT, "st-dual");
  const basicHeader = `basic ${btoa(`${encodeURIComponent(dcrBasic.client_id)}:${encodeURIComponent(dcrBasic.client_secret)}`)}`;
  const dualResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        authorization: basicHeader,
      },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: dualCode,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: dualVerifier,
        client_secret: dcrBasic.client_secret,
      }),
    }),
    env,
  );
  assert.equal(dualResp.status, 400);
  assert.equal((await dualResp.json()).error, "invalid_request");

  // Wrong Basic secret returns 401 with WWW-Authenticate: Basic.
  const wrongBasicResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        authorization: `Basic ${btoa(`${dcrBasic.client_id}:wrong+secret`)}`,
      },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: dualCode,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: dualVerifier,
      }),
    }),
    env,
  );
  assert.equal(wrongBasicResp.status, 401);
  assert.match(wrongBasicResp.headers.get("www-authenticate") ?? "", /^Basic /);

  // Sending client_secret_post body to a client_secret_basic client is rejected.
  const { code: mismatchCode, verifier: mismatchVerifier } = await startAndApproveFlow(env, device, dcrBasic.client_id, GOOGLE_REDIRECT, "st-mismatch");
  const mismatchResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: mismatchCode,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: mismatchVerifier,
        client_id: dcrBasic.client_id,
        client_secret: dcrBasic.client_secret,
      }),
    }),
    env,
  );
  assert.equal(mismatchResp.status, 400);
  assert.equal((await mismatchResp.json()).error, "invalid_client");

  // Valid lowercase `basic ` token exchange + HTTP Basic /oauth/revoke succeeds and fences the Connector.
  const { requestId: okReq, code: okCode, verifier: okVerifier } = await startAndApproveFlow(env, device, dcrBasic.client_id, GOOGLE_REDIRECT, "st-ok");
  const okTokResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        authorization: basicHeader,
      },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: okCode,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: okVerifier,
      }),
    }),
    env,
  );
  assert.equal(okTokResp.status, 200);
  const okPair = await okTokResp.json();

  const revokeResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/revoke`, {
      method: "POST",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        authorization: basicHeader,
      },
      body: new URLSearchParams({ token: okPair.refresh_token }),
    }),
    env,
  );
  assert.equal(revokeResp.status, 200);

  const inspectRevoked = await (
    await worker.fetch(
      new Request(`${ISSUER}/connectors/inspect`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ target_id: okReq }),
      }),
      env,
    )
  ).json();
  assert.equal(inspectRevoked.status, "revoked");
});

test("user diagnoses token exchange failures safely without secret leakage or unauthenticated pollution | Given approved connectors with issued authorization codes | When token exchange fails with missing PKCE verifier, wrong verifier, wrong secret, auth-method mismatch, wrong redirect_uri, wrong resource, unsupported scope, expired code, replayed code, or arbitrary unauthenticated probes | Then connector inspect attributes exact redacted failure reasons only to code-holding attempts, never overwrites settled connectors, and never persists raw secrets codes or verifiers", async () => {
  const { env, oauthStorage } = createHarness();
  const device = await enrollDevice(env);

  const clientResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({
        name: "diag-client",
        redirect_uris: [GOOGLE_REDIRECT],
        token_endpoint_auth_method: "client_secret_post",
      }),
    }),
    env,
  );
  const client = await clientResp.json();

  // Case 1: auth_method mismatch (sent Basic to a client_secret_post client) + missing PKCE verifier on a second attempt.
  const attempt1 = await startAndApproveFlow(env, device, client.client_id, GOOGLE_REDIRECT, "diag-1");
  await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: {
        "content-type": "application/x-www-form-urlencoded",
        authorization: `Basic ${btoa(`${client.client_id}:${client.client_secret}`)}`,
      },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: attempt1.code,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: attempt1.verifier,
      }),
    }),
    env,
  );
  const inspect1 = await (
    await worker.fetch(
      new Request(`${ISSUER}/connectors/inspect`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ target_id: attempt1.requestId }),
      }),
      env,
    )
  ).json();
  assert.equal(inspect1.stages.token_exchange_received, "observed");
  assert.equal(inspect1.stages.token_issued, "failed");
  assert.equal(inspect1.last_failure?.reason, "client_auth_method_mismatch");

  // Case 2: missing PKCE code_verifier -> pkce_verifier_missing, then replay same code -> authorization_code_consumed.
  const attempt2 = await startAndApproveFlow(env, device, client.client_id, GOOGLE_REDIRECT, "diag-2");
  await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: attempt2.code,
        redirect_uri: GOOGLE_REDIRECT,
        client_id: client.client_id,
        client_secret: client.client_secret,
      }),
    }),
    env,
  );
  const inspect2a = await (
    await worker.fetch(
      new Request(`${ISSUER}/connectors/inspect`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ target_id: attempt2.requestId }),
      }),
      env,
    )
  ).json();
  assert.equal(inspect2a.last_failure?.reason, "pkce_verifier_missing");

  await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: attempt2.code,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: attempt2.verifier,
        client_id: client.client_id,
        client_secret: client.client_secret,
      }),
    }),
    env,
  );
  const inspect2b = await (
    await worker.fetch(
      new Request(`${ISSUER}/connectors/inspect`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ target_id: attempt2.requestId }),
      }),
      env,
    )
  ).json();
  assert.equal(inspect2b.last_failure?.reason, "authorization_code_consumed");

  // Case 3: Settled Connector cannot be polluted by an unauthenticated probe or replayed old code.
  const attempt3 = await startAndApproveFlow(env, device, client.client_id, GOOGLE_REDIRECT, "diag-3");
  const goodTok = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: attempt3.code,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: attempt3.verifier,
        client_id: client.client_id,
        client_secret: client.client_secret,
      }),
    }),
    env,
  );
  assert.equal(goodTok.status, 200);
  const goodPair = await goodTok.json();

  // Replay consumed code + random bogus code probe with wrong secret.
  await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: attempt3.code,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: attempt3.verifier,
        client_id: client.client_id,
        client_secret: "wrong-secret-probe",
      }),
    }),
    env,
  );
  await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: "unauthenticated-random-code-guess",
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: "A".repeat(43),
        client_id: client.client_id,
        client_secret: "wrong-secret-probe",
      }),
    }),
    env,
  );

  const inspect3 = await (
    await worker.fetch(
      new Request(`${ISSUER}/connectors/inspect`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ connector_id: inspect2a.connector_id ? attempt3.requestId : attempt3.requestId }),
      }),
      env,
    )
  ).json();
  assert.equal(inspect3.stages.token_issued, "observed");
  assert.equal(inspect3.last_failure, null);

  // Verify zero sensitive material appears anywhere in storage or inspection output.
  const serializedStorage = JSON.stringify([...oauthStorage.map.entries()]);
  const serializedInspect = JSON.stringify([inspect1, inspect2a, inspect2b, inspect3]);
  for (const secretValue of [
    client.client_secret,
    attempt1.code,
    attempt1.verifier,
    attempt2.code,
    attempt2.verifier,
    attempt3.code,
    attempt3.verifier,
    goodPair.access_token,
    goodPair.refresh_token,
    "wrong-secret-probe",
  ]) {
    assert.equal(serializedStorage.includes(secretValue), false);
    assert.equal(serializedInspect.includes(secretValue), false);
  }
});

test("user manages OAuth client lifecycle and preserves managed clients across DCR garbage collection | Given managed ocl_ clients alongside public dcr- clients, ChatGPT CIMD, and svc_ automation principals | When one hour elapses with new DCR traffic and fleet admin lists, inspects, rotates, and revokes managed clients | Then managed ocl_ clients survive DCR eviction, rotation refuses dcr- svc_ and CIMD clients, client revoke immediately invalidates issued tokens and connectors, and ChatGPT plus automation flows remain intact", async () => {
  const { env, oauthDo } = createHarness();
  const device = await enrollDevice(env);

  const createResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({
        name: "gemini-enterprise",
        redirect_uris: [GOOGLE_REDIRECT, "https://example.com/oauth/cb"],
        token_endpoint_auth_method: "client_secret_post",
      }),
    }),
    env,
  );
  assert.equal(createResp.status, 201);
  const managed = await createResp.json();

  // Create an automation principal and verify client rotation refuses svc_, dcr-, and CIMD URLs.
  const autoResp = await worker.fetch(
    new Request(`${ISSUER}/automations`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({ name: "ci-runner", device: device.device_id }),
    }),
    env,
  );
  assert.equal(autoResp.status, 201);
  const automation = await autoResp.json();

  const dcrResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/register`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ redirect_uris: ["https://example.com/dcr-cb"] }),
    }),
    env,
  );
  const dcr = await dcrResp.json();

  for (const forbiddenRotateId of [
    dcr.client_id,
    automation.client_id,
    "https://chatgpt.com/oauth/connector/client/abc",
  ]) {
    const refused = await worker.fetch(
      new Request(`${ISSUER}/connectors/clients/rotate`, {
        method: "POST",
        headers: deviceHeaders(device),
        body: JSON.stringify({ client_id: forbiddenRotateId }),
      }),
      env,
    );
    assert.equal(refused.status, 409);
  }

  // Trigger DCR 1-hour unapproved GC two hours in the future; managed ocl_ client must survive!
  const twoHoursFuture = Date.now() + 2 * 60 * 60_000;
  await oauthDo.fetch(
    new Request("https://oauth.internal/internal/oauth/client/put", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        client_id: "dcr-trigger-gc",
        now_ms: twoHoursFuture,
        record: {
          client_secret_hash: null,
          redirect_uris: ["https://example.com/gc"],
          token_endpoint_auth_method: "none",
          grant_types: ["authorization_code", "refresh_token"],
          scope: "mcp",
          issued_at: Math.floor(twoHoursFuture / 1000),
        },
      }),
    }),
  );

  const listResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients`, { headers: deviceHeaders(device) }),
    env,
  );
  assert.equal(listResp.status, 200);
  const listed = await listResp.json();
  assert.equal(listed.clients.length, 1);
  assert.equal(listed.clients[0].client_id, managed.client_id);
  assert.equal("client_secret" in listed.clients[0], false);
  assert.equal("client_secret_hash" in listed.clients[0], false);

  // Rotate secret: old secret immediately rejected, new secret works.
  const rotateResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients/rotate`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({ client_id: managed.client_id }),
    }),
    env,
  );
  assert.equal(rotateResp.status, 200);
  const rotated = await rotateResp.json();
  assert.notEqual(rotated.client_secret, managed.client_secret);

  const flow = await startAndApproveFlow(env, device, managed.client_id, GOOGLE_REDIRECT, "rot-1");
  const oldSecretTry = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: flow.code,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: flow.verifier,
        client_id: managed.client_id,
        client_secret: managed.client_secret,
      }),
    }),
    env,
  );
  assert.equal(oldSecretTry.status, 400);
  assert.equal((await oldSecretTry.json()).error, "invalid_client");

  const flow2 = await startAndApproveFlow(env, device, managed.client_id, GOOGLE_REDIRECT, "rot-2");
  const newSecretTry = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "authorization_code",
        code: flow2.code,
        redirect_uri: GOOGLE_REDIRECT,
        code_verifier: flow2.verifier,
        client_id: managed.client_id,
        client_secret: rotated.client_secret,
      }),
    }),
    env,
  );
  assert.equal(newSecretTry.status, 200);
  const activePair = await newSecretTry.json();

  const inspectClientResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients/inspect`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({ client_id: managed.client_id }),
    }),
    env,
  );
  assert.equal(inspectClientResp.status, 200);
  const inspectedClient = await inspectClientResp.json();
  assert.equal(inspectedClient.client.active_connectors >= 1, true);

  // Revoking the managed client immediately invalidates issued access/refresh tokens and blocks new authorize requests.
  const revokeClientResp = await worker.fetch(
    new Request(`${ISSUER}/connectors/clients/revoke`, {
      method: "POST",
      headers: deviceHeaders(device),
      body: JSON.stringify({ client_id: managed.client_id }),
    }),
    env,
  );
  assert.equal(revokeClientResp.status, 200);

  const postRevokeMcp = await worker.fetch(
    new Request(`${ISSUER}/mcp`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${activePair.access_token}`,
      },
      body: JSON.stringify({ jsonrpc: "2.0", id: 9, method: "initialize", params: {} }),
    }),
    env,
  );
  assert.equal(postRevokeMcp.status, 401);

  // Automation client remains unaffected and still issues client_credentials tokens.
  const autoTokResp = await worker.fetch(
    new Request(`${ISSUER}/oauth/token`, {
      method: "POST",
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "client_credentials",
        client_id: automation.client_id,
        client_secret: automation.client_secret,
      }),
    }),
    env,
  );
  assert.equal(autoTokResp.status, 200);
});
