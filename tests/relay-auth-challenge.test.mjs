import assert from "node:assert/strict";
import test from "node:test";

const root = new URL("../", import.meta.url);

let cachedRelays = null;

async function loadRelays() {
  if (cachedRelays) return cachedRelays;
  const denoMod = await import(new URL("relay/deno/server.ts", root));
  let capturedServe = null;
  const previousDeno = globalThis.Deno;
  globalThis.Deno = {
    serve(handler) {
      capturedServe = handler;
      return {
        finished: Promise.resolve(),
        shutdown: () => Promise.resolve(),
        ref() {},
        unref() {},
      };
    },
  };
  let supabaseMod;
  try {
    supabaseMod = await import(new URL("relay/supabase/functions/herdr-relay/index.ts", root));
  } finally {
    if (previousDeno === undefined) delete globalThis.Deno;
    else globalThis.Deno = previousDeno;
  }
  assert.equal(typeof capturedServe, "function");
  cachedRelays = [
    {
      name: "deno",
      mod: denoMod,
      pathPrefix: undefined,
      baseUrl: "https://relay.herdr-mcp.deno.net",
      handler: (req, opts) => denoMod.handleRequest(req, opts),
    },
    {
      name: "supabase",
      mod: supabaseMod,
      pathPrefix: "/herdr-relay",
      baseUrl: "https://sppeaueojvcxifimozqx.supabase.co/herdr-relay",
      handler: (req, opts) => (opts ? supabaseMod.handleRequest(req, { ...opts, pathPrefix: "/herdr-relay" }) : capturedServe(req)),
    },
  ];
  return cachedRelays;
}

const VALID_CHALLENGE_ID = "chl_0123456789abcdef0123456789abcdef";
const VALID_SIG_B64U = "A".repeat(86);

test("user fetches host-bound Ed25519 challenge through Deno and Supabase relays | Given an allowlisted Edge host and valid challenge payload without devsec_ | When POST /v1/auth/<host>/challenge is sent through both relays | Then relays forward to /auth/challenge with bounded headers and auth-challenge.v1 response tag", async () => {
  const relays = await loadRelays();
  for (const relay of relays) {
    let calls = 0;
    let capturedUrl = "";
    let capturedMethod = "";
    let capturedRedirect = "";
    let capturedHeaders = null;
    let capturedBody = "";
    const payload = JSON.stringify({
      workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
      purpose: "authenticate",
      ttl_seconds: 60,
    });
    const req = new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer must-be-stripped",
        cookie: "session=must-be-stripped",
        "x-forwarded-for": "203.0.113.9",
        "x-forwarded-host": "evil.example",
        "x-herdr-workstation": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        "x-herdr-auth-scheme": "ed25519-v1",
        "x-herdr-auth-challenge": VALID_CHALLENGE_ID,
        "x-herdr-auth-signature": VALID_SIG_B64U,
      },
      body: payload,
    });
    const res = await relay.handler(req, {
      pairingAllowedHosts: ["allowed-edge.example"],
      pairingRateLimiter: relay.mod.createPairingRateLimiter(),
      clientIp: "198.51.100.1",
      pairingFetch: async (input, init) => {
        calls += 1;
        capturedUrl = String(input);
        capturedMethod = init?.method ?? "GET";
        capturedRedirect = init?.redirect ?? "";
        capturedHeaders = new Headers(init?.headers);
        assert.equal(init?.body instanceof ReadableStream, true);
        capturedBody = await new Response(init?.body).text();
        return new Response(JSON.stringify({ ok: true, challenge_id: VALID_CHALLENGE_ID }), {
          status: 200,
          headers: { "content-type": "application/json", "set-cookie": "drop=me" },
        });
      },
    });
    assert.equal(calls, 1, `${relay.name} must invoke upstream once`);
    assert.equal(capturedUrl, "https://allowed-edge.example/auth/challenge");
    assert.equal(capturedMethod, "POST");
    assert.equal(capturedRedirect, "manual");
    assert.equal(capturedBody, payload);
    assert.equal(capturedHeaders.get("authorization"), null);
    assert.equal(capturedHeaders.get("cookie"), null);
    assert.equal(capturedHeaders.get("x-forwarded-for"), null);
    assert.equal(capturedHeaders.get("x-forwarded-host"), null);
    assert.equal(capturedHeaders.get("x-herdr-workstation"), "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
    assert.equal(capturedHeaders.get("x-herdr-auth-scheme"), "ed25519-v1");
    assert.equal(capturedHeaders.get("x-herdr-auth-challenge"), VALID_CHALLENGE_ID);
    assert.equal(capturedHeaders.get("x-herdr-auth-signature"), VALID_SIG_B64U);
    assert.equal(res.status, 200);
    assert.equal(res.headers.get("x-herdr-relay-path"), "auth-challenge.v1");
    assert.equal(res.headers.get("cache-control"), "no-store");
    assert.equal(res.headers.get("set-cookie"), null);
  }
});

test("user is protected from SSRF, malformed Origin, scheme downgrade, bad schema, redirects, and floods on relay challenge route | Given disallowed hosts, Origin null or http downgrade, out-of-range ttl_seconds, unknown keys, or 3xx responses | When POST /v1/auth/<host>/challenge is called | Then both relays reject unsafe requests with zero upstream I/O and block 3xx or oversized responses", async () => {
  const relays = await loadRelays();
  for (const relay of relays) {
    let upstreamCalls = 0;
    const failFetch = () => {
      upstreamCalls += 1;
      throw new Error("upstream must not be called");
    };
    const baseOpts = {
      pairingAllowedHosts: ["allowed-edge.example"],
      pairingFetch: failFetch,
      pairingRateLimiter: relay.mod.createPairingRateLimiter(),
      clientIp: "198.51.100.2",
    };

    const rejected = [
      {
        label: "unlisted host",
        req: new Request(`${relay.baseUrl}/v1/auth/evil.workers.dev/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ workstation_id: "ws1" }),
        }),
        status: 403,
      },
      {
        label: "Origin null",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json", origin: "null" },
          body: JSON.stringify({ workstation_id: "ws1" }),
        }),
        status: 403,
      },
      {
        label: "http downgrade Origin on https request",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json", origin: "http://allowed-edge.example" },
          body: JSON.stringify({ workstation_id: "ws1" }),
        }),
        status: 403,
      },
      {
        label: "cross-site Origin",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json", origin: "https://evil.example" },
          body: JSON.stringify({ workstation_id: "ws1" }),
        }),
        status: 403,
      },
      {
        label: "GET method",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, { method: "GET" }),
        status: 405,
      },
      {
        label: "query string",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge?x=1`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ workstation_id: "ws1" }),
        }),
        status: 400,
      },
      {
        label: "ttl_seconds below 15",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ workstation_id: "ws1", ttl_seconds: 14 }),
        }),
        status: 400,
      },
      {
        label: "ttl_seconds above 120",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ workstation_id: "ws1", ttl_seconds: 121 }),
        }),
        status: 400,
      },
      {
        label: "unknown key",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ workstation_id: "ws1", extra: 1 }),
        }),
        status: 400,
      },
      {
        label: "oversize > 4 KiB",
        req: new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ workstation_id: "w".repeat(5000) }),
        }),
        status: 413,
      },
    ];

    for (const tc of rejected) {
      const res = await relay.handler(tc.req, baseOpts);
      assert.equal(res.status, tc.status, `${relay.name} ${tc.label}`);
      assert.equal(upstreamCalls, 0, `${relay.name} ${tc.label} must not dial upstream`);
    }

    const redirectRes = await relay.handler(
      new Request(`${relay.baseUrl}/v1/auth/allowed-edge.example/challenge`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ workstation_id: "ws1" }),
      }),
      {
        pairingAllowedHosts: ["allowed-edge.example"],
        pairingRateLimiter: relay.mod.createPairingRateLimiter(),
        pairingFetch: async () => new Response(null, { status: 302, headers: { location: "https://evil.example/" } }),
      },
    );
    assert.equal(redirectRes.status, 504);
    assert.equal(redirectRes.headers.get("location"), null);
  }
});

test("user connects WebSocket through relay with Ed25519 signature and no devsec_ | Given WS upgrade with herdr-sig.v1 subprotocol or x-herdr-auth-* headers | When validateRelayRequest checks both relays | Then Ed25519 credentials pass through without devsec_, mismatched x-herdr-workstation fails 400, and mixed credentials fail", async () => {
  const relays = await loadRelays();
  const wsUrl = new URL("https://relay.herdr-mcp.deno.net/v1/my-team.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
  const sigProto = `herdr-sig.v1.${VALID_CHALLENGE_ID}.${VALID_SIG_B64U}`;

  for (const relay of relays) {
    const modeB = relay.mod.validateRelayRequest(
      wsUrl,
      new Headers({ "sec-websocket-protocol": `herdr-link.v1, ${sigProto}` }),
    );
    assert.equal(modeB.ok, true, `${relay.name} Mode B must succeed`);
    assert.deepEqual(modeB.protocols, ["herdr-link.v1", sigProto]);

    const modeC = relay.mod.validateRelayRequest(
      wsUrl,
      new Headers({
        "sec-websocket-protocol": "herdr-link.v1",
        "x-herdr-workstation": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
        "x-herdr-auth-scheme": "ed25519-v1",
        "x-herdr-auth-challenge": VALID_CHALLENGE_ID,
        "x-herdr-auth-signature": VALID_SIG_B64U,
      }),
    );
    assert.equal(modeC.ok, true, `${relay.name} Mode C must succeed`);
    assert.deepEqual(modeC.protocols, ["herdr-link.v1", sigProto]);

    const mismatchWs = relay.mod.validateRelayRequest(
      wsUrl,
      new Headers({
        "sec-websocket-protocol": "herdr-link.v1",
        "x-herdr-workstation": "other-ws",
        "x-herdr-auth-scheme": "ed25519-v1",
        "x-herdr-auth-challenge": VALID_CHALLENGE_ID,
        "x-herdr-auth-signature": VALID_SIG_B64U,
      }),
    );
    assert.equal(mismatchWs.ok, false);
    assert.equal(mismatchWs.status, 400);
    assert.equal(mismatchWs.code, "workstation_id_mismatch");

    const mixed = relay.mod.validateRelayRequest(
      wsUrl,
      new Headers({
        "sec-websocket-protocol": `herdr-link.v1, herdr-auth.deadbeef, ${sigProto}`,
      }),
    );
    assert.equal(mixed.ok, false);
    assert.equal(mixed.status, 400);
  }
});

test("user pairing consume via relay stamps x-herdr-relay-path pairing.v1 for Edge direct-only enforcement | Given a pairing consume request routed through Deno or Supabase relay | When forwarded to Edge | Then outbound request includes x-herdr-relay-path pairing.v1", async () => {
  const relays = await loadRelays();
  for (const relay of relays) {
    let capturedRelayHeader = null;
    const req = new Request(`${relay.baseUrl}/v1/pairing/allowed-edge.example/consume`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ pairing_id: "pair_1", code: "123456" }),
    });
    const res = await relay.handler(req, {
      pairingAllowedHosts: ["allowed-edge.example"],
      pairingRateLimiter: relay.mod.createPairingRateLimiter(),
      pairingFetch: async (_input, init) => {
        capturedRelayHeader = new Headers(init?.headers).get("x-herdr-relay-path");
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      },
    });
    assert.equal(res.status, 200);
    assert.equal(capturedRelayHeader, "pairing.v1");
  }
});
