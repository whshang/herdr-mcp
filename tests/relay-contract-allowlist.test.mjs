import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const root = new URL("../", import.meta.url);

const EXPECTED_CONTRACTS = [
  {
    epoch: 7,
    hash: "sha256:6fa3ce18830cacf928fd9b5a22bcbead949510dea33c3d2e799e2c9cbad075e1",
  },
  {
    epoch: 6,
    hash: "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e",
  },
  {
    epoch: 5,
    hash: "sha256:fb1925844e873f12b609232890788c6297474433ac4bc7f003d73b1a3a60f030",
  },
  {
    epoch: 4,
    hash: "sha256:1f4d272cedb3334b3e17e08080793f6ed81a03dccffba2f6434f149b10e2e135",
  },
  {
    epoch: 2,
    hash: "sha256:7da23ad2ec8e7703d6380062126ba797218bde9e7711138c6b3e0ca6592efbf8",
  },
];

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
    supabaseMod = await import(
      new URL("relay/supabase/functions/herdr-relay/index.ts", root)
    );
  } finally {
    if (previousDeno === undefined) {
      delete globalThis.Deno;
    } else {
      globalThis.Deno = previousDeno;
    }
  }
  assert.equal(
    typeof capturedServe,
    "function",
    "Supabase relay bundle must register a Deno.serve handler",
  );

  cachedRelays = [
    {
      name: "deno",
      mod: denoMod,
      pathPrefix: undefined,
      baseUrl: "https://relay.herdr-mcp.deno.net",
      healthHandler: (req) => denoMod.handleRequest(req),
    },
    {
      name: "supabase",
      mod: supabaseMod,
      pathPrefix: "/herdr-relay",
      baseUrl: "https://sppeaueojvcxifimozqx.supabase.co/herdr-relay",
      healthHandler: (req) => capturedServe(req),
    },
  ];
  return cachedRelays;
}

function makeHealthFetch(body, captured) {
  return async (input, init) => {
    if (captured) {
      captured.url = String(input);
      captured.redirect = init?.redirect;
    }
    return new Response(JSON.stringify(body), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  };
}

function makeFakeUpstreamSocket(onClose) {
  const ws = {
    binaryType: "blob",
    protocol: "",
    readyState: 0,
    onopen: null,
    onmessage: null,
    onclose: null,
    onerror: null,
    close(code, reason) {
      ws.readyState = 3;
      onClose?.(code, reason);
    },
  };
  queueMicrotask(() => {
    ws.readyState = 1;
    ws.protocol = "herdr-link.v1";
    ws.onopen?.(new Event("open"));
  });
  return ws;
}

test("user connects through Deno and Supabase relays across rollout epochs | Given Edge health advertises any compatible contract in {7, 6, 5, 4, 2} | When verifyUpstreamHealth checks both relays | Then every valid epoch and sha256 pair is accepted", async () => {
  const relays = await loadRelays();
  const repoDescriptors = await Promise.all(
    [
      "contracts/runtime-exec-v6.json",
      "contracts/runtime-exec-v5.json",
      "contracts/runtime-exec-v4.json",
      "contracts/epoch2.json",
    ].map(async (relPath) => JSON.parse(await readFile(new URL(relPath, root), "utf8"))),
  );

  for (const descriptor of repoDescriptors) {
    const pinned = EXPECTED_CONTRACTS.find((c) => c.epoch === descriptor.contract_epoch);
    assert.ok(pinned, `expected contract entry for epoch ${descriptor.contract_epoch}`);
    assert.equal(pinned.hash, descriptor.contract_hash);
  }

  for (const relay of relays) {
    assert.deepEqual(
      relay.mod.COMPATIBLE_RUNTIME_CONTRACTS,
      EXPECTED_CONTRACTS,
      `${relay.name} allowlist must equal {7, 6, 5, 4, 2}`,
    );

    for (const contract of EXPECTED_CONTRACTS) {
      const captured = {};
      const twoStage = await relay.mod.verifyUpstreamHealth("target.workers.dev", {
        mockFetch: makeHealthFetch(
          {
            service: "herdr-edge-prod",
            runtimeContractEpoch: 2,
            runtimeContractHash: EXPECTED_CONTRACTS[4].hash,
            currentRuntimeContractEpoch: contract.epoch,
            currentRuntimeContractHash: contract.hash,
          },
          captured,
        ),
      });
      assert.deepEqual(
        twoStage,
        { ok: true },
        `${relay.name} must accept two-stage epoch ${contract.epoch}`,
      );
      assert.equal(captured.url, "https://target.workers.dev/health");
      assert.equal(captured.redirect, "manual");

      const legacy = await relay.mod.verifyUpstreamHealth("target.workers.dev", {
        mockFetch: makeHealthFetch({
          service: "herdr-edge-prod",
          runtimeContractEpoch: contract.epoch,
          runtimeContractHash: contract.hash,
        }),
      });
      assert.deepEqual(
        legacy,
        { ok: true },
        `${relay.name} must accept legacy runtimeContractEpoch ${contract.epoch}`,
      );
    }
  }
});

test("user is protected from mismatched or unsupported Edge contracts | Given Edge health advertises a wrong sha256 hash or an unsupported epoch | When verifyUpstreamHealth checks both relays | Then both relays reject the upstream", async () => {
  const relays = await loadRelays();
  const v3Descriptor = JSON.parse(
    await readFile(new URL("contracts/runtime-exec-v3.json", root), "utf8"),
  );

  const rejectedCases = [
    {
      label: "epoch 7 with epoch 6 hash",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: 7,
        currentRuntimeContractHash: EXPECTED_CONTRACTS[1].hash,
      },
    },
    {
      label: "epoch 6 with epoch 5 hash",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: 6,
        currentRuntimeContractHash: EXPECTED_CONTRACTS[2].hash,
      },
    },
    {
      label: "epoch 5 with epoch 7 hash",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: 5,
        currentRuntimeContractHash: EXPECTED_CONTRACTS[0].hash,
      },
    },
    {
      label: "epoch 7 with bogus hash",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: 7,
        currentRuntimeContractHash: "sha256:deadbeef",
      },
    },
    {
      label: "retired epoch 3 with historical v3 hash",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: v3Descriptor.contract_epoch,
        currentRuntimeContractHash: v3Descriptor.contract_hash,
      },
    },
    {
      label: "unsupported future epoch 8",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: 8,
        currentRuntimeContractHash: EXPECTED_CONTRACTS[0].hash,
      },
    },
    {
      label: "unsupported epoch 1",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: 1,
        currentRuntimeContractHash: EXPECTED_CONTRACTS[4].hash,
      },
    },
    {
      label: "string epoch 7 instead of number",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: "7",
        currentRuntimeContractHash: EXPECTED_CONTRACTS[0].hash,
      },
    },
    {
      label: "missing contract hash",
      body: {
        service: "herdr-edge-prod",
        currentRuntimeContractEpoch: 7,
      },
    },
  ];

  for (const relay of relays) {
    for (const tc of rejectedCases) {
      const result = await relay.mod.verifyUpstreamHealth("target.workers.dev", {
        mockFetch: makeHealthFetch(tc.body),
      });
      assert.equal(
        result.ok,
        false,
        `${relay.name} must reject ${tc.label}`,
      );
      assert.equal(
        result.reason,
        "upstream runtime contract is incompatible with this relay",
      );
    }
  }
});

test("user reaches upstream WebSocket gate through handleRequest on both relays | Given an Edge upstream upgrading through epoch 6 and epoch 7 | When handleRequest processes a WebSocket upgrade | Then compatible health proceeds to upstream connect and incompatible health fails closed with 502 before connect", async () => {
  const relays = await loadRelays();
  const wsHeaders = {
    upgrade: "websocket",
    "sec-websocket-protocol": "herdr-link.v1, herdr-auth.deadbeef0123",
  };

  for (const relay of relays) {
    const reqUrl = `${relay.baseUrl}/v1/my-team.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV`;

    for (const contract of [EXPECTED_CONTRACTS[0], EXPECTED_CONTRACTS[1]]) {
      let upstreamCalls = 0;
      let capturedWsUrl = "";
      let capturedProtos = [];
      let closedCode = null;

      const res = await relay.mod.handleRequest(
        new Request(reqUrl, { method: "GET", headers: wsHeaders }),
        {
          pathPrefix: relay.pathPrefix,
          mockFetch: makeHealthFetch({
            service: "herdr-edge-prod",
            runtimeContractEpoch: 2,
            runtimeContractHash: EXPECTED_CONTRACTS[4].hash,
            currentRuntimeContractEpoch: contract.epoch,
            currentRuntimeContractHash: contract.hash,
          }),
          mockUpstreamFactory: (wsUrl, protos) => {
            upstreamCalls += 1;
            capturedWsUrl = wsUrl;
            capturedProtos = protos;
            return makeFakeUpstreamSocket((code) => {
              closedCode = code;
            });
          },
        },
      );

      assert.equal(
        upstreamCalls,
        1,
        `${relay.name} must pass health gate and dial upstream for epoch ${contract.epoch}`,
      );
      assert.equal(
        capturedWsUrl,
        "wss://my-team.workers.dev/ws/dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
      );
      assert.deepEqual(capturedProtos, [
        "herdr-link.v1",
        "herdr-auth.deadbeef0123",
      ]);
      assert.equal(closedCode, 1011);
      assert.equal(res.status, 500);
    }

    let rejectedUpstreamCalls = 0;
    const blockedRes = await relay.mod.handleRequest(
      new Request(reqUrl, { method: "GET", headers: wsHeaders }),
      {
        pathPrefix: relay.pathPrefix,
        mockFetch: makeHealthFetch({
          service: "herdr-edge-prod",
          currentRuntimeContractEpoch: 8,
          currentRuntimeContractHash: EXPECTED_CONTRACTS[0].hash,
        }),
        mockUpstreamFactory: () => {
          rejectedUpstreamCalls += 1;
          return makeFakeUpstreamSocket();
        },
      },
    );

    assert.equal(rejectedUpstreamCalls, 0);
    assert.equal(blockedRes.status, 502);
    const blockedJson = await blockedRes.json();
    assert.equal(blockedJson.ok, false);
    assert.equal(blockedJson.error, "upstream_health_failed");
  }
});

test("user inspects relay health diagnostics before Edge rollout | Given Deno and Supabase relays serve GET /health | When an operator queries the health endpoint | Then both relays report compatibleRuntimeContractEpochs [7, 6, 5, 4, 2]", async () => {
  const relays = await loadRelays();

  for (const relay of relays) {
    const res = await relay.healthHandler(
      new Request(`${relay.baseUrl}/health`, { method: "GET" }),
    );
    assert.equal(res.status, 200);
    const json = await res.json();
    assert.equal(json.status, "ok");
    assert.equal(json.service, relay.mod.RELAY_SERVICE_NAME);
    assert.deepEqual(
      json.compatibleRuntimeContractEpochs,
      [7, 6, 5, 4, 2],
      `${relay.name} /health must advertise [7, 6, 5, 4, 2]`,
    );
  }
});
