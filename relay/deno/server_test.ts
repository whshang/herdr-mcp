import {
  bindRelaySockets,
  classifyPairingUpstreamError,
  COMPATIBLE_RUNTIME_CONTRACTS,
  connectUpstreamWebSocket,
  createPairingRateLimiter,
  DEFAULT_PAIRING_ALLOWED_UPSTREAMS,
  EXPECTED_RUNTIME_CONTRACT_EPOCH,
  EXPECTED_RUNTIME_CONTRACT_HASH,
  extractFrameByteLength,
  handleRequest,
  holdRelaySocketLifetime,
  MAX_FRAME_BYTES,
  MAX_PAIRING_BODY_BYTES,
  MAX_PAIRING_RESPONSE_BYTES,
  PAIRING_RELAY_PATH_HEADER,
  PAIRING_RELAY_PATH_VALUE,
  RELAY_SERVICE_NAME,
  resolvePairingAllowedHosts,
  validateRelayRequest,
  verifyUpstreamHealth,
} from "./server.ts";

function assertEquals(
  actual: unknown,
  expected: unknown,
  message?: string,
): void {
  const actualJson = JSON.stringify(actual);
  const expectedJson = JSON.stringify(expected);
  if (actualJson !== expectedJson) {
    throw new Error(
      message ??
        `assertEquals failed: expected ${expectedJson}, got ${actualJson}`,
    );
  }
}

Deno.test("deno.json locks dynamic deploy runtime and entrypoint", async () => {
  const text = await Deno.readTextFile(new URL("./deno.json", import.meta.url));
  const config = JSON.parse(text);
  assertEquals(config.deploy?.org, "herdr-mcp");
  assertEquals(config.deploy?.app, "relay");
  assertEquals(config.deploy?.runtime?.type, "dynamic");
  assertEquals(config.deploy?.runtime?.entrypoint, "./server.ts");
});

Deno.test("health endpoint returns ok JSON", async () => {
  const req = new Request("https://relay.herdr-mcp.deno.net/health", {
    method: "GET",
  });
  const res = await handleRequest(req);
  assertEquals(res.status, 200);
  const json = await res.json();
  assertEquals(json.status, "ok");
  assertEquals(json.service, RELAY_SERVICE_NAME);
  assertEquals(json.compatibleRuntimeContractEpochs, [7, 6, 5, 4, 2]);
});

Deno.test("rejects non-GET methods", async () => {
  const req = new Request(
    "https://relay.herdr-mcp.deno.net/v1/worker.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    {
      method: "POST",
    },
  );
  const res = await handleRequest(req);
  assertEquals(res.status, 405);
});

Deno.test("rejects non-WebSocket requests without Upgrade header", async () => {
  const req = new Request(
    "https://relay.herdr-mcp.deno.net/v1/worker.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    {
      method: "GET",
    },
  );
  const res = await handleRequest(req);
  assertEquals(res.status, 426);
});

Deno.test("validateRelayRequest accepts canonical and legacy workstation ids with path-based host", () => {
  const url = new URL(
    "https://relay.herdr-mcp.deno.net/v1/my-team.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
  );
  const headers = new Headers({
    "sec-websocket-protocol": "herdr-link.v1, herdr-auth.deadbeef0123",
  });
  const res = validateRelayRequest(url, headers);
  assertEquals(res.ok, true);
  if (res.ok) {
    assertEquals(res.deviceId, "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV");
    assertEquals(res.upstreamHost, "my-team.workers.dev");
    assertEquals(
      res.upstreamWsUrl,
      "wss://my-team.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    );
    assertEquals(res.protocols, ["herdr-link.v1", "herdr-auth.deadbeef0123"]);
  }

  const legacy = validateRelayRequest(
    new URL(
      "https://relay.herdr-mcp.deno.net/v1/my-team.workers.dev/ws/prod-real-runtime",
    ),
    headers,
  );
  assertEquals(legacy.ok, true);
  if (legacy.ok) assertEquals(legacy.deviceId, "prod-real-runtime");
});

Deno.test("validateRelayRequest rejects non-workers.dev upstream hosts in path", () => {
  const headers = new Headers({
    "sec-websocket-protocol": "herdr-link.v1, herdr-auth.deadbeef0123",
  });

  const disallowed = [
    "https://relay.herdr-mcp.deno.net/v1/evil.com/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    "https://relay.herdr-mcp.deno.net/v1/workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    "https://relay.herdr-mcp.deno.net/v1/192.168.1.1/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    "https://relay.herdr-mcp.deno.net/v1/target.workers.dev:8443/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
  ];

  for (const raw of disallowed) {
    const res = validateRelayRequest(new URL(raw), headers);
    assertEquals(res.ok, false, `Expected rejection for: ${raw}`);
    if (!res.ok) {
      assertEquals(res.code, "invalid_upstream_host");
    }
  }
});

Deno.test("validateRelayRequest rejects query-string target overrides", () => {
  const headers = new Headers({
    "sec-websocket-protocol": "herdr-link.v1, herdr-auth.deadbeef0123",
  });
  const url = new URL(
    "https://relay.herdr-mcp.deno.net/v1/target.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV?upstream=evil.workers.dev",
  );
  const res = validateRelayRequest(url, headers);
  assertEquals(res.ok, false);
  if (!res.ok) assertEquals(res.code, "query_not_allowed");
});

Deno.test("validateRelayRequest rejects invalid workstation IDs", () => {
  const headers = new Headers({
    "sec-websocket-protocol": "herdr-link.v1, herdr-auth.deadbeef0123",
  });

  const badIds = [
    "-starts-with-dash",
    "contains space",
    "contains@userinfo",
    "x".repeat(65),
  ];

  for (const id of badIds) {
    const url = new URL(
      `https://relay.herdr-mcp.deno.net/v1/target.workers.dev/ws/${id}`,
    );
    const res = validateRelayRequest(url, headers);
    assertEquals(res.ok, false);
    if (!res.ok) {
      assertEquals(res.code, "invalid_device_id");
    }
  }
});

Deno.test("validateRelayRequest rejects malformed auth protocol formats without echoing secret", () => {
  const url = new URL(
    "https://relay.herdr-mcp.deno.net/v1/target.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
  );

  const badAuth = [
    "herdr-link.v1, herdr-auth.", // empty suffix
    "herdr-link.v1, herdr-auth.abc", // odd length (3 chars)
    "herdr-link.v1, herdr-auth.deadbeefg1", // non-hex character 'g'
    `herdr-link.v1, herdr-auth.${"a".repeat(1026)}`, // exceeds 1024 hex length
  ];

  for (const p of badAuth) {
    const headers = new Headers({ "sec-websocket-protocol": p });
    const res = validateRelayRequest(url, headers);
    assertEquals(res.ok, false, `Expected rejection for: ${p}`);
    if (!res.ok) {
      assertEquals(res.code, "invalid_auth_protocol_format");
      // Security: verify error message does not echo the input credentials
      assertEquals(res.message.includes("deadbeef"), false);
      assertEquals(res.message.includes("herdr-auth."), false);
    }
  }
});

Deno.test("validateRelayRequest rejects missing, duplicate, or extra subprotocols", () => {
  const url = new URL(
    "https://relay.herdr-mcp.deno.net/v1/target.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
  );

  const badProtocols = [
    undefined,
    "",
    "herdr-link.v1", // missing auth
    "herdr-auth.0123", // missing link
    "herdr-link.v1, herdr-auth.0123, extra.protocol", // 3 protocols
    "herdr-link.v1, herdr-link.v1, herdr-auth.0123", // duplicate link
    "herdr-link.v1, herdr-auth.0123, herdr-auth.4567", // duplicate auth
    "other-link.v1, herdr-auth.0123",
  ];

  for (const p of badProtocols) {
    const headers = new Headers();
    if (p !== undefined) {
      headers.set("sec-websocket-protocol", p);
    }
    const res = validateRelayRequest(url, headers);
    assertEquals(res.ok, false, `Expected rejection for protocol: ${p}`);
  }
});

Deno.test("verifyUpstreamHealth requires status 200 and verified service name", async () => {
  // 1. Success mock
  const mockSuccess = () =>
    new Response(
      JSON.stringify({
        service: "herdr-edge-prod",
        runtimeContractEpoch: 2,
        runtimeContractHash:
          "sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8",
        currentRuntimeContractEpoch: EXPECTED_RUNTIME_CONTRACT_EPOCH,
        currentRuntimeContractHash: EXPECTED_RUNTIME_CONTRACT_HASH,
      }),
      { status: 200 },
    );
  const okResult = await verifyUpstreamHealth("target.workers.dev", {
    mockFetch: mockSuccess as any,
  });
  assertEquals(okResult.ok, true);

  // 2. Non-Herdr service rejected
  const mockWrongService = () =>
    new Response(
      JSON.stringify({
        service: "some-other-app",
        contractEpoch: 2,
        contractHash: "sha256:abc",
      }),
      { status: 200 },
    );
  const badServiceResult = await verifyUpstreamHealth("target.workers.dev", {
    mockFetch: mockWrongService as any,
  });
  assertEquals(badServiceResult.ok, false);

  // 3. Herdr-shaped service with an incompatible runtime contract is rejected.
  const mockWrongContract = () =>
    new Response(
      JSON.stringify({
        service: "herdr-edge-prod",
        runtimeContractEpoch: EXPECTED_RUNTIME_CONTRACT_EPOCH,
        runtimeContractHash: "sha256:incompatible",
      }),
      { status: 200 },
    );
  const badContractResult = await verifyUpstreamHealth("target.workers.dev", {
    mockFetch: mockWrongContract as any,
  });
  assertEquals(badContractResult.ok, false);

  // 4. HTTP 500 / 404 rejected
  const mock500 = () => new Response("Internal Error", { status: 500 });
  const fail500Result = await verifyUpstreamHealth("target.workers.dev", {
    mockFetch: mock500 as any,
  });
  assertEquals(fail500Result.ok, false);
});

Deno.test("extractFrameByteLength handles string, ArrayBuffer, ArrayBufferView, and Blob correctly", () => {
  assertEquals(extractFrameByteLength("hello"), 5);
  assertEquals(extractFrameByteLength(new Uint8Array([1, 2, 3])), 3);
  assertEquals(extractFrameByteLength(new ArrayBuffer(8)), 8);
  const blob = new Blob(["test_blob_content"]);
  assertEquals(extractFrameByteLength(blob), 17);
});

class MockWebSocket {
  binaryType = "blob";
  protocol = "";
  readyState = WebSocket.CONNECTING;
  sentMessages: (string | ArrayBuffer | ArrayBufferView | Blob)[] = [];
  closed = false;
  closeCode?: number;
  closeReason?: string;

  onopen: ((e: Event) => void) | null = null;
  onmessage: ((e: MessageEvent) => void) | null = null;
  onclose: ((e: CloseEvent) => void) | null = null;
  onerror: ((e: Event) => void) | null = null;

  send(data: string | ArrayBuffer | ArrayBufferView | Blob) {
    this.sentMessages.push(data);
  }

  close(code?: number, reason?: string) {
    this.closed = true;
    this.closeCode = code;
    this.closeReason = reason;
  }
}

Deno.test("connectUpstreamWebSocket fails if upstream rejects connection or protocols", async () => {
  const upstreamWs = new MockWebSocket();

  const promise = connectUpstreamWebSocket(
    "wss://target.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    ["herdr-link.v1", "herdr-auth.0123"],
    () => upstreamWs as unknown as WebSocket,
  );

  // Simulate upstream error / close before open
  upstreamWs.onerror?.(new Event("error"));
  upstreamWs.onclose?.(new CloseEvent("close", { code: 1006 }));

  const res = await promise;
  assertEquals(res.ok, false);

  const missingProtocolWs = new MockWebSocket();
  const missingProtocolPromise = connectUpstreamWebSocket(
    "wss://target.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    ["herdr-link.v1", "herdr-auth.0123"],
    () => missingProtocolWs as unknown as WebSocket,
  );
  missingProtocolWs.readyState = WebSocket.OPEN;
  missingProtocolWs.onopen?.(new Event("open"));
  const missingProtocolResult = await missingProtocolPromise;
  assertEquals(missingProtocolResult.ok, false);
});

Deno.test("bindRelaySockets forwards bidirectionally and enforces 1 MiB frame limit", () => {
  const clientWs = new MockWebSocket();
  clientWs.readyState = WebSocket.OPEN;

  const upstreamWs = new MockWebSocket();
  upstreamWs.readyState = WebSocket.OPEN;

  bindRelaySockets(
    clientWs as unknown as WebSocket,
    upstreamWs as unknown as WebSocket,
  );

  // 1. Normal bidirectional message
  clientWs.onmessage?.(
    new MessageEvent("message", { data: '{"kind":"hello"}' }),
  );
  assertEquals(upstreamWs.sentMessages, ['{"kind":"hello"}']);

  upstreamWs.onmessage?.(
    new MessageEvent("message", { data: '{"kind":"hello_ack"}' }),
  );
  assertEquals(clientWs.sentMessages, ['{"kind":"hello_ack"}']);

  // 2. Oversized frame trigger close 1009
  const oversized = "x".repeat(MAX_FRAME_BYTES + 10);
  clientWs.onmessage?.(new MessageEvent("message", { data: oversized }));
  assertEquals(clientWs.closed, true);
  assertEquals(clientWs.closeCode, 1009);
  assertEquals(upstreamWs.closed, true);
  assertEquals(upstreamWs.closeCode, 1009);
});

Deno.test("health endpoint supports a provider path prefix", async () => {
  const response = await handleRequest(
    new Request("https://relay.example/herdr-relay/health"),
    { pathPrefix: "/herdr-relay" },
  );
  assertEquals(response.status, 200);
  const body = await response.json();
  assertEquals(body.status, "ok");
  assertEquals(body.service, RELAY_SERVICE_NAME);
  assertEquals(body.compatibleRuntimeContractEpochs, [7, 6, 5, 4, 2]);
});

Deno.test("provider path prefix preserves Relay v1 validation", async () => {
  let healthUrl: string | undefined;
  const response = await handleRequest(
    new Request(
      "https://relay.example/herdr-relay/v1/my-team.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
      {
        headers: {
          upgrade: "websocket",
          "sec-websocket-protocol": "herdr-link.v1, herdr-auth.deadbeef0123",
        },
      },
    ),
    {
      pathPrefix: "/herdr-relay",
      mockFetch: ((input: RequestInfo | URL) => {
        healthUrl = String(input);
        return Promise.resolve(
          new Response(JSON.stringify({ service: "not-herdr-edge" }), {
            status: 200,
          }),
        );
      }) as typeof fetch,
    },
  );
  assertEquals(response.status, 502);
  assertEquals(healthUrl, "https://my-team.workers.dev/health");
});

Deno.test("Deno default routing does not treat provider-prefixed health as health", async () => {
  const response = await handleRequest(
    new Request("https://relay.example/herdr-relay/health"),
  );
  assertEquals(response.status, 426);
});

Deno.test("relay socket lifetime hook resolves on close", async () => {
  const socket = new EventTarget();
  let held: Promise<unknown> | undefined;
  holdRelaySocketLifetime(
    socket as unknown as Pick<WebSocket, "addEventListener">,
    (promise) => {
      held = promise;
    },
  );
  if (!held) throw new Error("waitUntil hook was not called");
  let resolved = false;
  held.then(() => {
    resolved = true;
  });
  await Promise.resolve();
  assertEquals(resolved, false);
  socket.dispatchEvent(new Event("close"));
  await held;
  assertEquals(resolved, true);
});

Deno.test("relay socket lifetime hook resolves on error", async () => {
  const socket = new EventTarget();
  let held: Promise<unknown> | undefined;
  holdRelaySocketLifetime(
    socket as unknown as Pick<WebSocket, "addEventListener">,
    (promise) => {
      held = promise;
    },
  );
  if (!held) throw new Error("waitUntil hook was not called");
  socket.dispatchEvent(new Event("error"));
  await held;
});

Deno.test("relay expected runtime contract matches authoritative contracts/runtime-exec-v5.json", async () => {
  const text = await Deno.readTextFile(
    new URL("../../contracts/runtime-exec-v5.json", import.meta.url),
  );
  const fixture = JSON.parse(text);
  assertEquals(EXPECTED_RUNTIME_CONTRACT_EPOCH, fixture.contract_epoch);
  assertEquals(EXPECTED_RUNTIME_CONTRACT_HASH, fixture.contract_hash);
});

Deno.test("verifyUpstreamHealth accepts compatible runtime contracts {7, 6, 5, 4, 2} and rejects mismatched hashes or unsupported epochs", async () => {
  const expectedContracts = [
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
      epoch: 5,
      hash:
        "sha256:fb1925844e873f12b609232890788c6297474433ac4bc7f003d73b1a3a60f030",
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
  ];
  assertEquals(COMPATIBLE_RUNTIME_CONTRACTS, expectedContracts);

  for (const entry of expectedContracts) {
    const twoStageFetch: typeof fetch = () =>
      Promise.resolve(
        new Response(
          JSON.stringify({
            service: "herdr-edge-prod",
            runtimeContractEpoch: 2,
            runtimeContractHash:
              "sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8",
            currentRuntimeContractEpoch: entry.epoch,
            currentRuntimeContractHash: entry.hash,
          }),
          { status: 200 },
        ),
      );
    const twoStageRes = await verifyUpstreamHealth("target.workers.dev", {
      mockFetch: twoStageFetch,
    });
    assertEquals(twoStageRes.ok, true);

    const legacyFetch: typeof fetch = () =>
      Promise.resolve(
        new Response(
          JSON.stringify({
            service: "herdr-edge-prod",
            runtimeContractEpoch: entry.epoch,
            runtimeContractHash: entry.hash,
          }),
          { status: 200 },
        ),
      );
    const legacyRes = await verifyUpstreamHealth("target.workers.dev", {
      mockFetch: legacyFetch,
    });
    assertEquals(legacyRes.ok, true);
  }

  const rejectedPayloads = [
    {
      epoch: 7,
      hash:
        "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e",
    },
    {
      epoch: 6,
      hash:
        "sha256:fb1925844e873f12b609232890788c6297474433ac4bc7f003d73b1a3a60f030",
    },
    {
      epoch: 3,
      hash:
        "sha256:05350993b3e964ab28c8b586c3fdbffa5fa615025bc7f3e93eb6aa960c901fc5",
    },
    {
      epoch: 8,
      hash:
        "sha256:6fa3ce18830cacf928fd9b5a22bcbead949510dea33c3d2e799e2c9cbad075e1",
    },
  ];
  for (const bad of rejectedPayloads) {
    const badFetch: typeof fetch = () =>
      Promise.resolve(
        new Response(
          JSON.stringify({
            service: "herdr-edge-prod",
            currentRuntimeContractEpoch: bad.epoch,
            currentRuntimeContractHash: bad.hash,
          }),
          { status: 200 },
        ),
      );
    const badRes = await verifyUpstreamHealth("target.workers.dev", {
      mockFetch: badFetch,
    });
    assertEquals(badRes.ok, false);
  }
});

Deno.test("relay compatible runtime contracts match authoritative repo descriptors for epochs 6, 5, 4, and 2", async () => {
  const descriptorPaths = [
    "../../contracts/runtime-exec-v6.json",
    "../../contracts/runtime-exec-v5.json",
    "../../contracts/runtime-exec-v4.json",
    "../../contracts/epoch2.json",
  ];
  for (const relPath of descriptorPaths) {
    const text = await Deno.readTextFile(new URL(relPath, import.meta.url));
    const fixture = JSON.parse(text);
    const matched = COMPATIBLE_RUNTIME_CONTRACTS.find(
      (entry) => entry.epoch === fixture.contract_epoch,
    );
    assertEquals(matched?.hash, fixture.contract_hash);
  }
});

Deno.test("pairing static allowlist ships with default production Edge hosts and rejects wildcards", () => {
  const defaults = resolvePairingAllowedHosts(
    DEFAULT_PAIRING_ALLOWED_UPSTREAMS,
  );
  assertEquals(defaults.has("herdr-edge-prod.whshang.workers.dev"), true);
  assertEquals(defaults.has("herdr-mcp.agentforme.cc.cd"), true);

  // Calling without arguments under --allow-read (no --allow-env) safely falls
  // back to compiled defaults instead of throwing PermissionDenied.
  const noEnvDefaults = resolvePairingAllowedHosts();
  assertEquals(noEnvDefaults.has("herdr-edge-prod.whshang.workers.dev"), true);
  assertEquals(noEnvDefaults.has("herdr-mcp.agentforme.cc.cd"), true);

  const custom = resolvePairingAllowedHosts([
    "ALLOWED.Example.com",
    "*.workers.dev",
    "https://bad.example.com",
    "bad.example.com:8443",
    "user@bad.example.com",
  ]);
  assertEquals([...custom], ["allowed.example.com"]);
  assertEquals([...resolvePairingAllowedHosts([])], []);
});

Deno.test("pairing consume forwards valid POST byte-for-byte once, strips caller headers, disables caching, and works with Supabase pathPrefix", async () => {
  const testCode = "TEST_PAIRING_CODE_UNIT_9f8e7d";
  const testSecret = "TEST_DEVICE_SECRET_UNIT_1a2b3c";
  const rawPayload =
    `{  "code": "${testCode}",   "pairing_id": "pair_unit_1", "name": "linux-box" }`;
  const upstreamResponseBody = JSON.stringify({
    ok: true,
    device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    workstation_id: "ws_unit_1",
    credential_id: "cred_unit_1",
    device_secret: testSecret,
    recovered_existing: false,
  });

  for (
    const variant of [
      {
        url:
          "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
        pathPrefix: undefined,
      },
      {
        url:
          "https://sppeaueojvcxifimozqx.supabase.co/herdr-relay/v1/pairing/allowed-edge.example/consume",
        pathPrefix: "/herdr-relay",
      },
    ]
  ) {
    let fetchCount = 0;
    let capturedUrl = "";
    let capturedMethod = "";
    let capturedRedirect: RequestRedirect | undefined;
    let capturedHeaders = new Headers();
    let capturedBodyText = "";

    const mockFetch: typeof fetch = async (input, init) => {
      fetchCount += 1;
      capturedUrl = String(input);
      capturedMethod = init?.method ?? "GET";
      capturedRedirect = init?.redirect;
      capturedHeaders = new Headers(init?.headers);
      assertEquals(init?.body instanceof ReadableStream, true);
      capturedBodyText = await new Response(init?.body).text();
      return new Response(upstreamResponseBody, {
        status: 200,
        headers: {
          "content-type": "application/json; charset=utf-8",
          "cache-control": "public, max-age=3600",
          "set-cookie": "session=should-not-pass",
        },
      });
    };

    const req = new Request(variant.url, {
      method: "POST",
      headers: {
        "content-type": "application/json; charset=utf-8",
        "authorization": "Bearer caller-secret-should-strip",
        "cookie": "sid=caller-cookie-should-strip",
        "x-forwarded-for": "203.0.113.99",
        "x-forwarded-host": "evil.example",
        "x-forwarded-proto": "http",
      },
      body: rawPayload,
    });

    const res = await handleRequest(req, {
      pathPrefix: variant.pathPrefix,
      pairingAllowedHosts: ["allowed-edge.example"],
      pairingFetch: mockFetch,
      pairingRateLimiter: createPairingRateLimiter(),
      clientIp: "198.51.100.10",
    });

    assertEquals(fetchCount, 1);
    assertEquals(
      capturedUrl,
      "https://allowed-edge.example/devices/pairings/consume",
    );
    assertEquals(capturedMethod, "POST");
    assertEquals(capturedRedirect, "manual");
    assertEquals(capturedBodyText, rawPayload);
    assertEquals(capturedHeaders.get("authorization"), null);
    assertEquals(capturedHeaders.get("cookie"), null);
    assertEquals(capturedHeaders.get("x-forwarded-for"), null);
    assertEquals(capturedHeaders.get("x-forwarded-host"), null);
    assertEquals(capturedHeaders.get("x-forwarded-proto"), null);
    assertEquals(capturedHeaders.get("content-type"), "application/json");

    assertEquals(res.status, 200);
    assertEquals(
      res.headers.get(PAIRING_RELAY_PATH_HEADER),
      PAIRING_RELAY_PATH_VALUE,
    );
    assertEquals(res.headers.get("cache-control"), "no-store");
    assertEquals(res.headers.get("set-cookie"), null);
    assertEquals(await res.text(), upstreamResponseBody);
  }
});

Deno.test("pairing consume rejects unmapped upstream, wrong method, oversize, query string, bad content-type, and bad path with zero upstream I/O", async () => {
  let upstreamCalls = 0;
  const failIfCalled: typeof fetch = () => {
    upstreamCalls += 1;
    throw new Error("upstream fetch must not be invoked");
  };
  const baseOptions = {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: failIfCalled,
    pairingRateLimiter: createPairingRateLimiter(),
    clientIp: "198.51.100.20",
  };
  const validBody = JSON.stringify({ pairing_id: "p1", code: "c1" });

  // 1. Unmapped upstream (including arbitrary *.workers.dev)
  for (const host of ["forbidden-edge.example", "other.workers.dev"]) {
    const res = await handleRequest(
      new Request(
        `https://relay.herdr-mcp.deno.net/v1/pairing/${host}/consume`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: validBody,
        },
      ),
      baseOptions,
    );
    assertEquals(res.status, 403);
    const json = await res.json();
    assertEquals(json.code, "pairing_upstream_not_allowed");
    assertEquals(json.delivery_state, "not_delivered");
  }

  // 2. Wrong method (GET / PUT)
  for (const method of ["GET", "PUT"]) {
    const res = await handleRequest(
      new Request(
        "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
        { method },
      ),
      baseOptions,
    );
    assertEquals(res.status, 405);
    assertEquals(res.headers.get("allow"), "POST");
  }

  // 3. Query string (non-empty and bare '?')
  for (
    const rawUrl of [
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume?target=evil.example",
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume?",
    ]
  ) {
    const res = await handleRequest(
      new Request(rawUrl, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: validBody,
      }),
      baseOptions,
    );
    assertEquals(res.status, 400);
    const json = await res.json();
    assertEquals(json.code, "query_not_allowed");
  }

  // 4. Oversize body (> 8 KiB) via both string body and streaming body without Content-Length
  const oversizedBody = JSON.stringify({
    pairing_id: "p1",
    code: "x".repeat(MAX_PAIRING_BODY_BYTES + 32),
  });
  const resOversize = await handleRequest(
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: oversizedBody,
      },
    ),
    baseOptions,
  );
  assertEquals(resOversize.status, 413);

  const oversizedStream = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new Uint8Array(MAX_PAIRING_BODY_BYTES + 1).fill(65));
      controller.close();
    },
  });
  const resOversizeStream = await handleRequest(
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: oversizedStream,
      },
    ),
    baseOptions,
  );
  assertEquals(resOversizeStream.status, 413);

  // 5. Wrong content-type, invalid path, and unexpected body field
  const resMedia = await handleRequest(
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
      {
        method: "POST",
        headers: { "content-type": "text/plain" },
        body: validBody,
      },
    ),
    baseOptions,
  );
  assertEquals(resMedia.status, 415);

  const resBadPath = await handleRequest(
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume/extra",
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: validBody,
      },
    ),
    baseOptions,
  );
  assertEquals(resBadPath.status, 400);

  const resExtraField = await handleRequest(
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          pairing_id: "p1",
          code: "c1",
          unexpected: true,
        }),
      },
    ),
    baseOptions,
  );
  assertEquals(resExtraField.status, 400);

  assertEquals(upstreamCalls, 0);
});

Deno.test("pairing consume splits 502 (pre-send connect failure) vs 504 (post-send reset/timeout) and rejects redirects", async () => {
  const makeReq = () =>
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ pairing_id: "p1", code: "secret-code-1" }),
      },
    );

  // 1. Pre-send connect failure -> 502 not_delivered
  const res502 = await handleRequest(makeReq(), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingRateLimiter: createPairingRateLimiter(),
    pairingFetch: () =>
      Promise.reject(
        new TypeError(
          "error sending request for url (https://allowed-edge.example/devices/pairings/consume): client error (Connect): tcp connect error: Connection refused (os error 61)",
        ),
      ),
  });
  assertEquals(res502.status, 502);
  assertEquals(await res502.json(), {
    ok: false,
    code: "relay_upstream_unreachable",
    delivery_state: "not_delivered",
  });

  // 2. Post-send reset -> 504 unknown
  const res504Reset = await handleRequest(makeReq(), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingRateLimiter: createPairingRateLimiter(),
    pairingFetch: () =>
      Promise.reject(
        new TypeError(
          "error sending request: client error (SendRequest): connection error: Connection reset by peer (os error 54)",
        ),
      ),
  });
  assertEquals(res504Reset.status, 504);
  assertEquals(await res504Reset.json(), {
    ok: false,
    code: "relay_upstream_unknown",
    delivery_state: "unknown",
  });

  // 3. Post-send timeout -> 504 unknown
  const res504Timeout = await handleRequest(makeReq(), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingRateLimiter: createPairingRateLimiter(),
    pairingUpstreamTimeoutMs: 25,
    pairingFetch: (_input, init) =>
      new Promise((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          reject(
            init.signal?.reason ?? new DOMException("aborted", "AbortError"),
          );
        });
      }),
  });
  assertEquals(res504Timeout.status, 504);
  assertEquals(await res504Timeout.json(), {
    ok: false,
    code: "relay_upstream_unknown",
    delivery_state: "unknown",
  });

  // 4. Upstream 307 redirect -> rejected with 504 unknown, no Location forwarded
  const resRedirect = await handleRequest(makeReq(), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingRateLimiter: createPairingRateLimiter(),
    pairingFetch: () =>
      Promise.resolve(
        new Response(null, {
          status: 307,
          headers: {
            location: "https://forbidden-edge.example/devices/pairings/consume",
          },
        }),
      ),
  });
  assertEquals(resRedirect.status, 504);
  assertEquals(resRedirect.headers.get("location"), null);
  assertEquals(await resRedirect.json(), {
    ok: false,
    code: "relay_upstream_redirect_not_allowed",
    delivery_state: "unknown",
  });

  // 4b. Upstream oversize response (header and streamed) -> 504 unknown
  const resOversizeHeader = await handleRequest(makeReq(), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingRateLimiter: createPairingRateLimiter(),
    pairingFetch: () =>
      Promise.resolve(
        new Response("x", {
          status: 200,
          headers: {
            "content-type": "application/json",
            "content-length": String(MAX_PAIRING_RESPONSE_BYTES + 1),
          },
        }),
      ),
  });
  assertEquals(resOversizeHeader.status, 504);
  assertEquals(await resOversizeHeader.json(), {
    ok: false,
    code: "relay_upstream_response_too_large",
    delivery_state: "unknown",
  });

  const resOversizeStream = await handleRequest(makeReq(), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingRateLimiter: createPairingRateLimiter(),
    pairingFetch: () =>
      Promise.resolve(
        new Response(
          new ReadableStream<Uint8Array>({
            start(controller) {
              controller.enqueue(
                new Uint8Array(MAX_PAIRING_RESPONSE_BYTES + 1).fill(65),
              );
              controller.close();
            },
          }),
          {
            status: 200,
            headers: { "content-type": "application/json" },
          },
        ),
      ),
  });
  assertEquals(resOversizeStream.status, 504);
  assertEquals(await resOversizeStream.json(), {
    ok: false,
    code: "relay_upstream_response_too_large",
    delivery_state: "unknown",
  });

  // 5. Pure classifier checks: only provably pre-send DNS / TCP refused return
  // connect_before_send; proxy/TLS/generic Connect errors fail closed to after_send_unknown.
  assertEquals(
    classifyPairingUpstreamError(new Error("unknown socket failure")),
    "after_send_unknown",
  );
  assertEquals(
    classifyPairingUpstreamError(
      new TypeError(
        "error sending request for url (https://allowed-edge.example/devices/pairings/consume): client error (Connect): dns error: failed to lookup address information: Name or service not known",
      ),
    ),
    "connect_before_send",
  );
  assertEquals(
    classifyPairingUpstreamError(
      new TypeError(
        "error sending request for url (https://timeout-edge.example/devices/pairings/consume): client error (Connect): tcp connect error: Connection refused (os error 61)",
      ),
    ),
    "connect_before_send",
  );
  assertEquals(
    classifyPairingUpstreamError(
      new TypeError(
        "error sending request for url (https://allowed-edge.example/devices/pairings/consume): client error (Connect): tls handshake eof",
      ),
    ),
    "after_send_unknown",
  );
  assertEquals(
    classifyPairingUpstreamError(
      new TypeError(
        "error sending request for url (https://allowed-edge.example/devices/pairings/consume): client error (Connect)",
      ),
    ),
    "after_send_unknown",
  );
  assertEquals(
    classifyPairingUpstreamError(
      new TypeError(
        "error sending request for url (https://allowed-edge.example/devices/pairings/consume): client error (Connect): invalid peer certificate: BadSignature",
      ),
    ),
    "after_send_unknown",
  );
  assertEquals(
    classifyPairingUpstreamError(
      new TypeError(
        "error sending request for url (https://allowed-edge.example/devices/pairings/consume): client error (Connect): error trying to connect: unsuccessful tunnel",
      ),
    ),
    "after_send_unknown",
  );
  assertEquals(
    classifyPairingUpstreamError(
      Object.assign(new Error("cert mismatch"), {
        code: "ERR_TLS_CERT_ALTNAME_INVALID",
      }),
    ),
    "after_send_unknown",
  );
  assertEquals(
    classifyPairingUpstreamError(
      Object.assign(new Error("refused"), { code: "ECONNREFUSED" }),
    ),
    "connect_before_send",
  );
  assertEquals(
    classifyPairingUpstreamError(
      Object.assign(new Error("not found"), { code: "ENOTFOUND" }),
    ),
    "connect_before_send",
  );
});

Deno.test("pairing consume enforces per-IP, per-upstream, and global concurrency limits with 429 not_delivered", async () => {
  let nowMs = 1_000_000;
  let upstreamCalls = 0;
  const limiter = createPairingRateLimiter({
    windowMs: 60_000,
    maxRequestsPerIpPerWindow: 2,
    maxRequestsPerUpstreamPerWindow: 3,
    maxGlobalConcurrency: 2,
    maxUpstreamConcurrency: 2,
    now: () => nowMs,
  });

  const makeReq = (spoofedXff: string) =>
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
      {
        method: "POST",
        headers: {
          "content-type": "application/json",
          "x-forwarded-for": spoofedXff,
        },
        body: JSON.stringify({ pairing_id: "p1", code: "c1" }),
      },
    );

  const okFetch: typeof fetch = () => {
    upstreamCalls += 1;
    return Promise.resolve(
      new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { "content-type": "application/json" },
      }),
    );
  };

  // Same remote IP with different spoofed X-Forwarded-For headers hits per-IP limit on 3rd call
  const r1 = await handleRequest(makeReq("203.0.113.1"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: okFetch,
    pairingRateLimiter: limiter,
    remoteAddr: { transport: "tcp", hostname: "198.51.100.5" } as Deno.NetAddr,
  });
  const r2 = await handleRequest(makeReq("203.0.113.2"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: okFetch,
    pairingRateLimiter: limiter,
    remoteAddr: { transport: "tcp", hostname: "198.51.100.5" } as Deno.NetAddr,
  });
  const r3 = await handleRequest(makeReq("203.0.113.3"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: okFetch,
    pairingRateLimiter: limiter,
    remoteAddr: { transport: "tcp", hostname: "198.51.100.5" } as Deno.NetAddr,
  });
  assertEquals(r1.status, 200);
  assertEquals(r2.status, 200);
  assertEquals(r3.status, 429);
  assertEquals(await r3.json(), {
    ok: false,
    code: "pairing_rate_limited",
    delivery_state: "not_delivered",
  });
  assertEquals(upstreamCalls, 2);

  // Different IP can consume the 3rd per-upstream slot, then 4th hits per-upstream limit
  const r4 = await handleRequest(makeReq("203.0.113.4"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: okFetch,
    pairingRateLimiter: limiter,
    clientIp: "198.51.100.6",
  });
  const r5 = await handleRequest(makeReq("203.0.113.5"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: okFetch,
    pairingRateLimiter: limiter,
    clientIp: "198.51.100.7",
  });
  assertEquals(r4.status, 200);
  assertEquals(r5.status, 429);
  assertEquals(upstreamCalls, 3);

  // Advance clock past window and test global concurrency limit
  nowMs += 61_000;
  let releaseFirst!: () => void;
  let releaseSecond!: () => void;
  const gate1 = new Promise<void>((r) => (releaseFirst = r));
  const gate2 = new Promise<void>((r) => (releaseSecond = r));
  let callIndex = 0;
  const slowFetch: typeof fetch = async () => {
    upstreamCalls += 1;
    const idx = ++callIndex;
    await (idx === 1 ? gate1 : gate2);
    return new Response(JSON.stringify({ ok: true }), { status: 200 });
  };

  const p1 = handleRequest(makeReq("1.1.1.1"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: slowFetch,
    pairingRateLimiter: limiter,
    clientIp: "198.51.100.11",
  });
  const p2 = handleRequest(makeReq("1.1.1.2"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: slowFetch,
    pairingRateLimiter: limiter,
    clientIp: "198.51.100.12",
  });
  // Allow both in-flight requests to enter slowFetch
  await Promise.resolve();
  await Promise.resolve();

  const p3 = await handleRequest(makeReq("1.1.1.3"), {
    pairingAllowedHosts: ["allowed-edge.example"],
    pairingFetch: slowFetch,
    pairingRateLimiter: limiter,
    clientIp: "198.51.100.13",
  });
  assertEquals(p3.status, 429);
  assertEquals(await p3.json(), {
    ok: false,
    code: "pairing_rate_limited",
    delivery_state: "not_delivered",
  });

  releaseFirst();
  releaseSecond();
  assertEquals((await p1).status, 200);
  assertEquals((await p2).status, 200);
  assertEquals(upstreamCalls, 5);
});

Deno.test("auth challenge route forwards allowlisted requests, enforces strict Origin/schema, and supports Ed25519 WS passthrough", async () => {
  const challengeId = "chl_0123456789abcdef0123456789abcdef";
  const sigB64u = "A".repeat(86);
  let capturedUrl = "";
  let capturedHeaders = new Headers();

  const res = await handleRequest(
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/auth/allowed-edge.example/challenge",
      {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: "Bearer strip-me",
          "x-herdr-workstation": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
          "x-herdr-auth-scheme": "ed25519-v1",
          "x-herdr-auth-challenge": challengeId,
          "x-herdr-auth-signature": sigB64u,
        },
        body: JSON.stringify({
          workstation_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
          purpose: "authenticate",
          ttl_seconds: 60,
        }),
      },
    ),
    {
      pairingAllowedHosts: ["allowed-edge.example"],
      pairingRateLimiter: createPairingRateLimiter(),
      pairingFetch: (input, init) => {
        capturedUrl = String(input);
        capturedHeaders = new Headers(init?.headers);
        return Promise.resolve(
          new Response(
            JSON.stringify({ ok: true, challenge_id: challengeId }),
            {
              status: 200,
              headers: { "content-type": "application/json" },
            },
          ),
        );
      },
    },
  );
  assertEquals(res.status, 200);
  assertEquals(capturedUrl, "https://allowed-edge.example/auth/challenge");
  assertEquals(capturedHeaders.get("authorization"), null);
  assertEquals(capturedHeaders.get("x-herdr-auth-scheme"), "ed25519-v1");
  assertEquals(res.headers.get("x-herdr-relay-path"), "auth-challenge.v1");

  const badOrigin = await handleRequest(
    new Request(
      "https://relay.herdr-mcp.deno.net/v1/auth/allowed-edge.example/challenge",
      {
        method: "POST",
        headers: {
          "content-type": "application/json",
          origin: "http://allowed-edge.example",
        },
        body: JSON.stringify({ workstation_id: "ws1" }),
      },
    ),
    {
      pairingAllowedHosts: ["allowed-edge.example"],
      pairingRateLimiter: createPairingRateLimiter(),
    },
  );
  assertEquals(badOrigin.status, 403);

  const wsModeC = validateRelayRequest(
    new URL(
      "https://relay.herdr-mcp.deno.net/v1/my-team.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
    ),
    new Headers({
      "sec-websocket-protocol": "herdr-link.v1",
      "x-herdr-workstation": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
      "x-herdr-auth-scheme": "ed25519-v1",
      "x-herdr-auth-challenge": challengeId,
      "x-herdr-auth-signature": sigB64u,
    }),
  );
  assertEquals(wsModeC.ok, true);
  if (wsModeC.ok) {
    assertEquals(wsModeC.protocols, [
      "herdr-link.v1",
      `herdr-sig.v1.${challengeId}.${sigB64u}`,
    ]);
  }
});
