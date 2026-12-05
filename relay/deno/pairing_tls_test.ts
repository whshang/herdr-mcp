import {
  createPairingRateLimiter,
  handleRequest as handleDenoRequest,
  MAX_PAIRING_BODY_BYTES,
  MAX_PAIRING_RESPONSE_BYTES,
  PAIRING_RELAY_PATH_HEADER,
  PAIRING_RELAY_PATH_VALUE,
  RELAY_SERVICE_NAME,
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

// --- Ephemeral ECDSA P-256 self-signed X.509 v3 certificate generator ---
// Pure WebCrypto + DER so TLS tests need no external binary and commit no keys.

function concatBytes(...parts: Uint8Array[]): Uint8Array<ArrayBuffer> {
  const total = parts.reduce((acc, p) => acc + p.byteLength, 0);
  const out = new Uint8Array(total);
  let offset = 0;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.byteLength;
  }
  return out;
}

function derLength(length: number): Uint8Array {
  if (length < 0x80) return new Uint8Array([length]);
  const bytes: number[] = [];
  let n = length;
  while (n > 0) {
    bytes.unshift(n & 0xff);
    n >>= 8;
  }
  return new Uint8Array([0x80 | bytes.length, ...bytes]);
}

function derTag(tag: number, content: Uint8Array): Uint8Array {
  return concatBytes(new Uint8Array([tag]), derLength(content.length), content);
}

function derSequence(...items: Uint8Array[]): Uint8Array {
  return derTag(0x30, concatBytes(...items));
}

function derSet(...items: Uint8Array[]): Uint8Array {
  return derTag(0x31, concatBytes(...items));
}

function derInteger(bytes: Uint8Array): Uint8Array {
  let start = 0;
  while (start < bytes.length - 1 && bytes[start] === 0) {
    start++;
  }
  const trimmed = bytes.slice(start);
  const prefixed = (trimmed[0] & 0x80) !== 0
    ? concatBytes(new Uint8Array([0x00]), trimmed)
    : trimmed;
  return derTag(0x02, prefixed);
}

function derOid(oid: string): Uint8Array {
  const arcs = oid.split(".").map((n) => Number(n));
  const out: number[] = [arcs[0] * 40 + arcs[1]];
  for (let i = 2; i < arcs.length; i++) {
    let val = arcs[i];
    const encoded: number[] = [val & 0x7f];
    val >>>= 7;
    while (val > 0) {
      encoded.unshift((val & 0x7f) | 0x80);
      val >>>= 7;
    }
    out.push(...encoded);
  }
  return derTag(0x06, new Uint8Array(out));
}

function derBitString(bytes: Uint8Array, unusedBits = 0): Uint8Array {
  return derTag(0x03, concatBytes(new Uint8Array([unusedBits]), bytes));
}

function derOctetString(bytes: Uint8Array): Uint8Array {
  return derTag(0x04, bytes);
}

function derUtf8String(value: string): Uint8Array {
  return derTag(0x0c, new TextEncoder().encode(value));
}

function derUtcTime(date: Date): Uint8Array {
  const pad = (n: number) => String(n).padStart(2, "0");
  const yy = pad(date.getUTCFullYear() % 100);
  const mm = pad(date.getUTCMonth() + 1);
  const dd = pad(date.getUTCDate());
  const hh = pad(date.getUTCHours());
  const mi = pad(date.getUTCMinutes());
  const ss = pad(date.getUTCSeconds());
  return derTag(
    0x17,
    new TextEncoder().encode(`${yy}${mm}${dd}${hh}${mi}${ss}Z`),
  );
}

function toPem(label: string, der: Uint8Array): string {
  let binary = "";
  for (const byte of der) {
    binary += String.fromCharCode(byte);
  }
  const b64 = btoa(binary);
  const lines = b64.match(/.{1,64}/g) ?? [];
  return `-----BEGIN ${label}-----\n${
    lines.join("\n")
  }\n-----END ${label}-----\n`;
}

async function signX509Cert(params: {
  issuerCn: string;
  subjectCn: string;
  subjectSpki: Uint8Array;
  signerKey: CryptoKey;
  extensions: Uint8Array[];
}): Promise<string> {
  const serial = new Uint8Array(8);
  crypto.getRandomValues(serial);
  serial[0] = (serial[0] & 0x7f) | 0x01;

  // ecdsa-with-SHA256 (1.2.840.10045.4.3.2), parameters omitted per RFC 5758.
  const sigAlg = derSequence(derOid("1.2.840.10045.4.3.2"));
  const mkCn = (cn: string) =>
    derSequence(derSet(derSequence(derOid("2.5.4.3"), derUtf8String(cn))));

  const now = Date.now();
  const validity = derSequence(
    derUtcTime(new Date(now - 3600_000)),
    derUtcTime(new Date(now + 24 * 3600_000)),
  );

  const extensionsTag = derTag(0xa3, derSequence(...params.extensions));
  const tbsCertificate = derSequence(
    derTag(0xa0, derInteger(new Uint8Array([2]))), // v3
    derInteger(serial),
    sigAlg,
    mkCn(params.issuerCn),
    validity,
    mkCn(params.subjectCn),
    params.subjectSpki,
    extensionsTag,
  );

  const rawSig = new Uint8Array(
    await crypto.subtle.sign(
      { name: "ECDSA", hash: "SHA-256" },
      params.signerKey,
      new Uint8Array(tbsCertificate),
    ),
  );
  const derSig = derSequence(
    derInteger(rawSig.slice(0, 32)),
    derInteger(rawSig.slice(32, 64)),
  );
  const certDer = derSequence(tbsCertificate, sigAlg, derBitString(derSig, 0));
  return toPem("CERTIFICATE", certDer);
}

async function generateLoopbackTlsCert(): Promise<
  { caCertPem: string; certPem: string; keyPem: string }
> {
  const caPair = await crypto.subtle.generateKey(
    { name: "ECDSA", namedCurve: "P-256" },
    true,
    ["sign", "verify"],
  );
  const leafPair = await crypto.subtle.generateKey(
    { name: "ECDSA", namedCurve: "P-256" },
    true,
    ["sign", "verify"],
  );
  const caSpki = new Uint8Array(
    await crypto.subtle.exportKey("spki", caPair.publicKey),
  );
  const leafSpki = new Uint8Array(
    await crypto.subtle.exportKey("spki", leafPair.publicKey),
  );
  const leafPkcs8 = new Uint8Array(
    await crypto.subtle.exportKey("pkcs8", leafPair.privateKey),
  );

  const caCertPem = await signX509Cert({
    issuerCn: "Herdr Test CA",
    subjectCn: "Herdr Test CA",
    subjectSpki: caSpki,
    signerKey: caPair.privateKey,
    extensions: [
      // BasicConstraints: critical, CA=TRUE
      derSequence(
        derOid("2.5.29.19"),
        derTag(0x01, new Uint8Array([0xff])),
        derOctetString(derSequence(derTag(0x01, new Uint8Array([0xff])))),
      ),
      // KeyUsage: critical, keyCertSign (bit 5)
      derSequence(
        derOid("2.5.29.15"),
        derTag(0x01, new Uint8Array([0xff])),
        derOctetString(derBitString(new Uint8Array([0x04]), 2)),
      ),
    ],
  });

  const certPem = await signX509Cert({
    issuerCn: "Herdr Test CA",
    subjectCn: "127.0.0.1",
    subjectSpki: leafSpki,
    signerKey: caPair.privateKey,
    extensions: [
      // BasicConstraints: critical, CA=FALSE
      derSequence(
        derOid("2.5.29.19"),
        derTag(0x01, new Uint8Array([0xff])),
        derOctetString(derSequence()),
      ),
      // KeyUsage: critical, digitalSignature (bit 0)
      derSequence(
        derOid("2.5.29.15"),
        derTag(0x01, new Uint8Array([0xff])),
        derOctetString(derBitString(new Uint8Array([0x80]), 7)),
      ),
      // ExtKeyUsage: id-kp-serverAuth (1.3.6.1.5.5.7.3.1)
      derSequence(
        derOid("2.5.29.37"),
        derOctetString(derSequence(derOid("1.3.6.1.5.5.7.3.1"))),
      ),
      // SubjectAltName: IP 127.0.0.1 ([7]) and DNS localhost ([2])
      derSequence(
        derOid("2.5.29.17"),
        derOctetString(
          derSequence(
            derTag(0x87, new Uint8Array([127, 0, 0, 1])),
            derTag(0x82, new TextEncoder().encode("localhost")),
          ),
        ),
      ),
    ],
  });

  return {
    caCertPem,
    certPem,
    keyPem: toPem("PRIVATE KEY", leafPkcs8),
  };
}

// --- Capture the real generated Supabase Edge Function module without binding :8000 ---

interface CapturedSupabaseModule {
  handleRequest: typeof handleDenoRequest;
  serveHandler: (
    req: Request,
    info?: Deno.ServeHandlerInfo,
  ) => Response | Promise<Response>;
}

let cachedSupabaseModule: CapturedSupabaseModule | null = null;

async function loadSupabaseRelayModule(): Promise<CapturedSupabaseModule> {
  if (cachedSupabaseModule) return cachedSupabaseModule;

  const originalServe = Deno.serve;
  let capturedHandler:
    | ((
      req: Request,
      info?: Deno.ServeHandlerInfo,
    ) => Response | Promise<Response>)
    | null = null;

  (Deno as { serve: unknown }).serve = (
    handler: (
      req: Request,
      info?: Deno.ServeHandlerInfo,
    ) => Response | Promise<Response>,
  ) => {
    capturedHandler = handler;
    return {
      finished: Promise.resolve(),
      shutdown: () => Promise.resolve(),
      ref: () => {},
      unref: () => {},
    };
  };

  try {
    const mod = await import("../supabase/functions/herdr-relay/index.ts");
    if (!capturedHandler) {
      throw new Error(
        "Supabase relay index.ts did not register a Deno.serve handler",
      );
    }
    cachedSupabaseModule = {
      handleRequest: mod.handleRequest as typeof handleDenoRequest,
      serveHandler: capturedHandler,
    };
    return cachedSupabaseModule;
  } finally {
    (Deno as { serve: unknown }).serve = originalServe;
  }
}

interface CapturedUpstreamRequest {
  method: string;
  pathname: string;
  search: string;
  bodyText: string;
  headers: Headers;
}

interface LoopbackConnectProxy {
  port: number;
  close(): Promise<void>;
}

/**
 * Minimal loopback HTTP CONNECT proxy for deterministic proxy-path TLS tests.
 * Passing this proxy to `Deno.createHttpClient({ proxy: { url } })` also
 * overrides any ambient `https_proxy` in the host environment.
 */
function startLoopbackConnectProxy(
  options?: { dropBeforeTls?: boolean },
): LoopbackConnectProxy {
  const listener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const port = listener.addr.port;
  let closed = false;
  const activeConns = new Set<Deno.Conn>();
  const connTasks = new Set<Promise<void>>();

  const acceptTask = (async () => {
    while (!closed) {
      let clientConn: Deno.Conn;
      try {
        clientConn = await listener.accept();
      } catch {
        break;
      }
      activeConns.add(clientConn);
      const task = (async () => {
        let upstreamConn: Deno.TcpConn | null = null;
        try {
          const buf = new Uint8Array(4096);
          const n = await clientConn.read(buf);
          if (!n) return;
          const headerText = new TextDecoder().decode(buf.subarray(0, n));
          const reqLine = headerText.split("\r\n")[0] ?? "";
          const match = /^CONNECT ([^:]+):(\d+) HTTP\/1\.[01]$/.exec(reqLine);
          if (!match) {
            await clientConn.write(
              new TextEncoder().encode("HTTP/1.1 400 Bad Request\r\n\r\n"),
            );
            return;
          }
          if (options?.dropBeforeTls) {
            await clientConn.write(
              new TextEncoder().encode(
                "HTTP/1.1 200 Connection Established\r\n\r\n",
              ),
            );
            return;
          }
          try {
            upstreamConn = await Deno.connect({
              hostname: match[1],
              port: Number(match[2]),
            });
          } catch {
            // Simulate a proxy that accepts CONNECT and then closes the tunnel,
            // surfacing as `client error (Connect): tls handshake eof`.
            await clientConn.write(
              new TextEncoder().encode(
                "HTTP/1.1 200 Connection Established\r\n\r\n",
              ),
            );
            return;
          }
          activeConns.add(upstreamConn);
          await clientConn.write(
            new TextEncoder().encode(
              "HTTP/1.1 200 Connection Established\r\n\r\n",
            ),
          );
          const pump = async (src: Deno.Conn, dst: Deno.Conn) => {
            const chunk = new Uint8Array(16_384);
            try {
              while (true) {
                const readBytes = await src.read(chunk);
                if (readBytes === null || readBytes === 0) break;
                let offset = 0;
                while (offset < readBytes) {
                  const written = await dst.write(
                    chunk.subarray(offset, readBytes),
                  );
                  if (written <= 0) return;
                  offset += written;
                }
              }
            } catch {
              // ignore socket close errors
            } finally {
              try {
                await dst.closeWrite();
              } catch {
                // ignore
              }
              try {
                dst.close();
              } catch {
                // ignore
              }
            }
          };
          await Promise.allSettled([
            pump(clientConn, upstreamConn),
            pump(upstreamConn, clientConn),
          ]);
        } catch {
          // ignore tunnel close errors during teardown
        } finally {
          if (upstreamConn) {
            try {
              upstreamConn.close();
            } catch {
              // ignore
            }
            activeConns.delete(upstreamConn);
          }
          try {
            clientConn.close();
          } catch {
            // ignore
          }
          activeConns.delete(clientConn);
        }
      })();
      connTasks.add(task);
      task.finally(() => connTasks.delete(task));
    }
  })();

  return {
    port,
    async close() {
      closed = true;
      try {
        listener.close();
      } catch {
        // ignore
      }
      for (const conn of activeConns) {
        try {
          await conn.closeWrite();
        } catch {
          // ignore
        }
        try {
          conn.close();
        } catch {
          // ignore
        }
      }
      await acceptTask;
      await Promise.allSettled([...connTasks]);
    },
  };
}

/**
 * Read a complete HTTP/1.1 POST request (supporting both Content-Length and
 * chunked transfer encoding) from a raw TLS connection.
 */
async function readFullHttpRequest(
  conn: Deno.TlsConn,
  bodySentinel: string,
): Promise<string> {
  const decoder = new TextDecoder();
  const buf = new Uint8Array(8192);
  let raw = "";
  while (true) {
    let n: number | null;
    try {
      n = await conn.read(buf);
    } catch {
      break;
    }
    if (n === null || n === 0) break;
    raw += decoder.decode(buf.subarray(0, n), { stream: true });
    const headerEnd = raw.indexOf("\r\n\r\n");
    if (headerEnd < 0) continue;
    const headersLower = raw.slice(0, headerEnd).toLowerCase();
    const bodyPart = raw.slice(headerEnd + 4);
    if (headersLower.includes("transfer-encoding: chunked")) {
      if (bodyPart.includes("0\r\n\r\n") && raw.includes(bodySentinel)) {
        break;
      }
      continue;
    }
    const clMatch = /content-length:\s*(\d+)/.exec(headersLower);
    if (clMatch) {
      const expectedLen = Number(clMatch[1]);
      if (new TextEncoder().encode(bodyPart).byteLength >= expectedLen) {
        break;
      }
      continue;
    }
    if (raw.includes(bodySentinel)) break;
  }
  return raw;
}

Deno.test("E1a dual local TLS fake upstreams: Deno and Supabase relays enforce allowlist, byte-for-byte single POST, no-cache, redirect block, 502/504 split, rate limits, and zero secret logging", async () => {
  const testPairingCode = "TEST_PAIRING_CODE_SENTINEL_9f8e7d";
  const testDeviceSecret = "TEST_DEVICE_SECRET_SENTINEL_1a2b3c";

  // Capture all console output to assert zero test secrets ever appear in logs.
  const capturedLogs: string[] = [];
  const originalConsole = {
    log: console.log,
    info: console.info,
    warn: console.warn,
    error: console.error,
    debug: console.debug,
  };
  const intercept = (...args: unknown[]) => {
    capturedLogs.push(args.map((a) => String(a)).join(" "));
  };
  console.log = intercept;
  console.info = intercept;
  console.warn = intercept;
  console.error = intercept;
  console.debug = intercept;

  const allowedTls = await generateLoopbackTlsCert();
  const untrustedTls = await generateLoopbackTlsCert();

  const allowedHits: CapturedUpstreamRequest[] = [];
  const forbiddenHits: CapturedUpstreamRequest[] = [];
  let allowedMode:
    | "ok"
    | "edge_401"
    | "redirect_to_forbidden"
    | "oversize"
    | "hold_gate" = "ok";
  const holdState: {
    release: (() => void) | null;
    onEntered: (() => void) | null;
  } = {
    release: null,
    onEntered: null,
  };

  let forbiddenPort = 0;

  const allowedServer = Deno.serve(
    {
      hostname: "127.0.0.1",
      port: 0,
      cert: allowedTls.certPem,
      key: allowedTls.keyPem,
      onListen: () => {},
    },
    async (req: Request) => {
      const url = new URL(req.url);
      if (req.method === "GET" && url.pathname === "/__probe") {
        return new Response(null, { status: 204 });
      }
      const bodyText = await req.text();
      allowedHits.push({
        method: req.method,
        pathname: url.pathname,
        search: url.search,
        bodyText,
        headers: new Headers(req.headers),
      });

      if (allowedMode === "redirect_to_forbidden") {
        return new Response(null, {
          status: 307,
          headers: {
            location:
              `https://127.0.0.1:${forbiddenPort}/devices/pairings/consume`,
          },
        });
      }
      if (allowedMode === "oversize") {
        return new Response("X".repeat(MAX_PAIRING_RESPONSE_BYTES + 64), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      if (allowedMode === "edge_401") {
        return new Response(
          JSON.stringify({ ok: false, code: "invalid_pairing_code" }),
          {
            status: 401,
            headers: { "content-type": "application/json" },
          },
        );
      }
      if (allowedMode === "hold_gate") {
        holdState.onEntered?.();
        await new Promise<void>((resolve) => {
          holdState.release = resolve;
        });
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }

      return new Response(
        JSON.stringify({
          ok: true,
          device_id: "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
          workstation_id: "ws_tls_test",
          credential_id: "cred_tls_test",
          device_secret: testDeviceSecret,
          recovered_existing: false,
        }),
        {
          status: 200,
          headers: {
            "content-type": "application/json",
            "cache-control": "public, max-age=600",
          },
        },
      );
    },
  );

  const forbiddenServer = Deno.serve(
    {
      hostname: "127.0.0.1",
      port: 0,
      cert: allowedTls.certPem,
      key: allowedTls.keyPem,
      onListen: () => {},
    },
    async (req: Request) => {
      const url = new URL(req.url);
      forbiddenHits.push({
        method: req.method,
        pathname: url.pathname,
        search: url.search,
        bodyText: await req.text(),
        headers: new Headers(req.headers),
      });
      return new Response(JSON.stringify({ ok: true, forbidden: true }), {
        status: 200,
      });
    },
  );

  // Untrusted-cert TLS server to prove TLS handshake failure -> 502 not_delivered
  const untrustedServer = Deno.serve(
    {
      hostname: "127.0.0.1",
      port: 0,
      cert: untrustedTls.certPem,
      key: untrustedTls.keyPem,
      onListen: () => {},
    },
    () => new Response("should not be reached", { status: 200 }),
  );

  // Reserve and immediately close a local port to prove TCP connect refused -> 502 not_delivered
  const tempListener = Deno.listen({ hostname: "127.0.0.1", port: 0 });
  const closedPort = tempListener.addr.port;
  tempListener.close();

  const allowedPort = allowedServer.addr.port;
  forbiddenPort = forbiddenServer.addr.port;
  const untrustedPort = untrustedServer.addr.port;

  const ambientTlsClient = Deno.createHttpClient({
    caCerts: [allowedTls.caCertPem],
  });
  let fallbackProxy: LoopbackConnectProxy | null = null;
  let tlsClient = ambientTlsClient;

  // Probe whether the ambient client (which inherits any env https_proxy) can
  // reach our local loopback TLS server. If an unreachable env proxy is set
  // (e.g. https_proxy=http://127.0.0.1:7890 with no daemon listening), verify
  // that the relay fails pre-send with 502 not_delivered and zero upstream I/O,
  // then override the client with a loopback CONNECT proxy so the full TLS
  // suite still runs cleanly.
  let ambientLoopbackReachable = false;
  try {
    const probeController = new AbortController();
    const probeTimer = setTimeout(() => probeController.abort(), 1_000);
    try {
      const probeRes = await fetch(`https://127.0.0.1:${allowedPort}/__probe`, {
        method: "GET",
        client: ambientTlsClient,
        signal: probeController.signal,
      });
      await probeRes.body?.cancel().catch(() => {});
      ambientLoopbackReachable = probeRes.status === 204;
    } finally {
      clearTimeout(probeTimer);
    }
  } catch {
    ambientLoopbackReachable = false;
  }

  try {
    if (!ambientLoopbackReachable) {
      const deadProxyRes = await handleDenoRequest(
        new Request(
          "https://relay.herdr-mcp.deno.net/v1/pairing/allowed-edge.example/consume",
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({
              pairing_id: "pair_dead_proxy",
              code: testPairingCode,
            }),
          },
        ),
        {
          pairingAllowedHosts: ["allowed-edge.example"],
          pairingUpstreamOriginOverrides: {
            "allowed-edge.example": `https://127.0.0.1:${allowedPort}`,
          },
          pairingHttpClient: ambientTlsClient,
          pairingRateLimiter: createPairingRateLimiter(),
          pairingUpstreamTimeoutMs: 1_500,
        },
      );
      assertEquals(allowedHits.length, 0);
      if (deadProxyRes.status !== 502 && deadProxyRes.status !== 504) {
        throw new Error(
          `expected 502 or 504 on unreachable ambient proxy, got ${deadProxyRes.status}`,
        );
      }
      await deadProxyRes.body?.cancel().catch(() => {});

      fallbackProxy = startLoopbackConnectProxy();
      tlsClient = Deno.createHttpClient({
        caCerts: [allowedTls.caCertPem],
        proxy: { url: `http://127.0.0.1:${fallbackProxy.port}` },
        poolMaxIdlePerHost: 0,
      });
    }

    const supabaseMod = await loadSupabaseRelayModule();

    // Verify Supabase's real generated Deno.serve callback directly (no port bind).
    const supaHealth = await supabaseMod.serveHandler(
      new Request("https://relay.example/herdr-relay/health"),
    );
    assertEquals(supaHealth.status, 200);
    assertEquals((await supaHealth.json()).service, RELAY_SERVICE_NAME);

    const supaForbidden = await supabaseMod.serveHandler(
      new Request(
        "https://relay.example/herdr-relay/v1/pairing/forbidden-edge.example/consume",
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ pairing_id: "p0", code: testPairingCode }),
        },
      ),
    );
    assertEquals(supaForbidden.status, 403);
    assertEquals(
      (await supaForbidden.json()).code,
      "pairing_upstream_not_allowed",
    );
    assertEquals(forbiddenHits.length, 0);

    const targets = [
      {
        name: "deno",
        handler: handleDenoRequest,
        pathPrefix: undefined as string | undefined,
        baseUrl: "https://relay.herdr-mcp.deno.net",
      },
      {
        name: "supabase",
        handler: supabaseMod.handleRequest,
        pathPrefix: "/herdr-relay" as string | undefined,
        baseUrl: "https://sppeaueojvcxifimozqx.supabase.co/herdr-relay",
      },
    ];

    const allowedHost = "allowed-edge.example";
    const forbiddenHost = "forbidden-edge.example";

    for (const target of targets) {
      allowedHits.length = 0;
      forbiddenHits.length = 0;
      allowedMode = "ok";

      const commonOpts = {
        pathPrefix: target.pathPrefix,
        pairingAllowedHosts: [allowedHost],
        pairingUpstreamOriginOverrides: {
          [allowedHost]: `https://127.0.0.1:${allowedPort}`,
          [forbiddenHost]: `https://127.0.0.1:${forbiddenPort}`,
        },
        pairingHttpClient: tlsClient,
        pairingRateLimiter: createPairingRateLimiter(),
        clientIp: "198.51.100.42",
      };

      // 1. Legit request forwarded over real TLS exactly once, byte-for-byte, not cached
      const exactBody =
        `{  "pairing_id": "pair_${target.name}_1",  "code": "${testPairingCode}", "name": "dsw-linux" }`;
      const okRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: {
              "content-type": "application/json",
              "authorization": "Bearer leaked-auth-token",
              "cookie": "session=leaked-cookie",
              "x-forwarded-for": "203.0.113.7",
              "x-forwarded-host": "spoofed.example",
            },
            body: exactBody,
          },
        ),
        commonOpts,
      );
      assertEquals(okRes.status, 200, `${target.name}: expected 200`);
      assertEquals(
        okRes.headers.get(PAIRING_RELAY_PATH_HEADER),
        PAIRING_RELAY_PATH_VALUE,
      );
      assertEquals(okRes.headers.get("cache-control"), "no-store");
      const okJson = await okRes.json();
      assertEquals(okJson.ok, true);
      assertEquals(okJson.device_secret, testDeviceSecret);
      assertEquals(allowedHits.length, 1);
      assertEquals(forbiddenHits.length, 0);
      assertEquals(allowedHits[0].method, "POST");
      assertEquals(allowedHits[0].pathname, "/devices/pairings/consume");
      assertEquals(allowedHits[0].search, "");
      assertEquals(allowedHits[0].bodyText, exactBody);
      assertEquals(allowedHits[0].headers.get("authorization"), null);
      assertEquals(allowedHits[0].headers.get("cookie"), null);
      assertEquals(allowedHits[0].headers.get("x-forwarded-for"), null);
      assertEquals(allowedHits[0].headers.get("x-forwarded-host"), null);

      // 1b. Upstream business rejection (401) passed through unchanged with relay header
      allowedMode = "edge_401";
      const rejectRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({
              pairing_id: "pair_bad",
              code: testPairingCode,
            }),
          },
        ),
        commonOpts,
      );
      assertEquals(rejectRes.status, 401);
      assertEquals(
        rejectRes.headers.get(PAIRING_RELAY_PATH_HEADER),
        PAIRING_RELAY_PATH_VALUE,
      );
      assertEquals(rejectRes.headers.get("cache-control"), "no-store");
      assertEquals(await rejectRes.json(), {
        ok: false,
        code: "invalid_pairing_code",
      });
      assertEquals(allowedHits.length, 2);
      assertEquals(forbiddenHits.length, 0);

      // 2. Unmapped upstream -> 403 pairing_upstream_not_allowed, zero upstream I/O
      const hitsBeforeRejects = allowedHits.length;
      const unmappedRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${forbiddenHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        commonOpts,
      );
      assertEquals(unmappedRes.status, 403);
      assertEquals(await unmappedRes.json(), {
        ok: false,
        code: "pairing_upstream_not_allowed",
        delivery_state: "not_delivered",
      });

      // 3. Wrong method, oversize, query string -> zero upstream I/O
      const wrongMethodRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          { method: "GET" },
        ),
        commonOpts,
      );
      assertEquals(wrongMethodRes.status, 405);

      const oversizeRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({
              pairing_id: "p1",
              code: "A".repeat(MAX_PAIRING_BODY_BYTES + 16),
            }),
          },
        ),
        commonOpts,
      );
      assertEquals(oversizeRes.status, 413);

      const queryRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume?redirect=1`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        commonOpts,
      );
      assertEquals(queryRes.status, 400);

      assertEquals(allowedHits.length, hitsBeforeRejects);
      assertEquals(forbiddenHits.length, 0);

      // 4. Upstream 307 redirect pointing at forbidden TLS upstream -> NOT followed (zero I/O to forbidden), 504 unknown
      allowedMode = "redirect_to_forbidden";
      const redirectRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        commonOpts,
      );
      assertEquals(redirectRes.status, 504);
      assertEquals(redirectRes.headers.get("location"), null);
      assertEquals(await redirectRes.json(), {
        ok: false,
        code: "relay_upstream_redirect_not_allowed",
        delivery_state: "unknown",
      });
      assertEquals(forbiddenHits.length, 0);

      // 4b. Upstream oversize response (> 64 KiB) -> 504 unknown
      allowedMode = "oversize";
      const oversizeUpstreamRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        commonOpts,
      );
      assertEquals(oversizeUpstreamRes.status, 504);
      assertEquals(await oversizeUpstreamRes.json(), {
        ok: false,
        code: "relay_upstream_response_too_large",
        delivery_state: "unknown",
      });

      // 5a. TCP connection refused before sending -> 502 not_delivered directly
      // (or conservative 504 unknown when an ambient/fallback proxy obscures ECONNREFUSED).
      let closedPortErrMsg = "";
      const refusedRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingUpstreamOriginOverrides: {
            [allowedHost]: `https://127.0.0.1:${closedPort}`,
          },
          pairingUpstreamTimeoutMs: 1_500,
          pairingFetch: async (input, init) => {
            try {
              return await fetch(input, init);
            } catch (err) {
              closedPortErrMsg = err instanceof Error
                ? err.message.toLowerCase()
                : String(err).toLowerCase();
              throw err;
            }
          },
        },
      );
      if (closedPortErrMsg.includes("connection refused")) {
        assertEquals(refusedRes.status, 502);
        assertEquals(await refusedRes.json(), {
          ok: false,
          code: "relay_upstream_unreachable",
          delivery_state: "not_delivered",
        });
      } else {
        assertEquals(refusedRes.status, 504);
        assertEquals(await refusedRes.json(), {
          ok: false,
          code: "relay_upstream_unknown",
          delivery_state: "unknown",
        });
      }

      // 5b. Untrusted TLS cert -> conservative 504 unknown (never 502 not_delivered)
      const tlsFailRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingUpstreamOriginOverrides: {
            [allowedHost]: `https://127.0.0.1:${untrustedPort}`,
          },
        },
      );
      assertEquals(tlsFailRes.status, 504);
      assertEquals(await tlsFailRes.json(), {
        ok: false,
        code: "relay_upstream_unknown",
        delivery_state: "unknown",
      });

      // 5c. 504 unknown on timeout after upstream received POST (exactly 1 POST, no retry)
      const stallTlsListener = Deno.listenTls({
        hostname: "127.0.0.1",
        port: 0,
        cert: allowedTls.certPem,
        key: allowedTls.keyPem,
      });
      const stallTlsPort = stallTlsListener.addr.port;
      let stallReadCount = 0;
      let releaseStall!: () => void;
      const stallDone = new Promise<void>((r) => (releaseStall = r));
      const stallServerTask = (async () => {
        const conn = await stallTlsListener.accept();
        const buf = new Uint8Array(4096);
        const n = await conn.read(buf);
        if (n !== null && n > 0) {
          stallReadCount += 1;
        }
        await stallDone;
        try {
          conn.close();
        } catch {
          // ignore
        }
        stallTlsListener.close();
      })();

      const timeoutRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingUpstreamOriginOverrides: {
            [allowedHost]: `https://127.0.0.1:${stallTlsPort}`,
          },
          pairingUpstreamTimeoutMs: 60,
        },
      );
      releaseStall();
      await stallServerTask;
      assertEquals(stallReadCount, 1);
      assertEquals(timeoutRes.status, 504);
      assertEquals(await timeoutRes.json(), {
        ok: false,
        code: "relay_upstream_unknown",
        delivery_state: "unknown",
      });

      // 5d. 504 unknown on TLS connection reset/close after upstream read the full POST
      const resetTlsListener = Deno.listenTls({
        hostname: "127.0.0.1",
        port: 0,
        cert: allowedTls.certPem,
        key: allowedTls.keyPem,
      });
      const resetTlsPort = resetTlsListener.addr.port;
      let resetReadCount = 0;
      const resetServerTask = (async () => {
        const conn = await resetTlsListener.accept();
        const raw = await readFullHttpRequest(conn, testPairingCode);
        if (raw.includes(testPairingCode)) {
          resetReadCount += 1;
        }
        try {
          conn.close();
        } catch {
          // ignore
        }
        await new Promise((r) => setTimeout(r, 50));
        resetTlsListener.close();
      })();

      const resetRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingUpstreamOriginOverrides: {
            [allowedHost]: `https://127.0.0.1:${resetTlsPort}`,
          },
        },
      );
      await resetServerTask;
      assertEquals(resetReadCount, 1);
      assertEquals(resetRes.status, 504);
      assertEquals(await resetRes.json(), {
        ok: false,
        code: "relay_upstream_unknown",
        delivery_state: "unknown",
      });

      // 5e. At-most-once invariant: upstream reads full POST, closes conn 1,
      // and keeps listening (would reply 401 on a 2nd connection). Relay MUST
      // NOT replay the POST and MUST return 504 unknown (never 401 or 502).
      const retryTlsListener = Deno.listenTls({
        hostname: "127.0.0.1",
        port: 0,
        cert: allowedTls.certPem,
        key: allowedTls.keyPem,
      });
      const retryTlsPort = retryTlsListener.addr.port;
      let retryPostCount = 0;
      let retryServerStopping = false;
      const retryServerTask = (async () => {
        while (!retryServerStopping) {
          let conn: Deno.TlsConn;
          try {
            conn = await retryTlsListener.accept();
          } catch {
            break;
          }
          const raw = await readFullHttpRequest(conn, testPairingCode);
          if (raw.startsWith("POST /devices/pairings/consume ")) {
            retryPostCount += 1;
          }
          if (retryPostCount === 1) {
            try {
              conn.close();
            } catch {
              // ignore
            }
            continue;
          }
          const payload = JSON.stringify({
            ok: false,
            code: "invalid_pairing_code",
          });
          const resp =
            `HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: ${payload.length}\r\nconnection: close\r\n\r\n${payload}`;
          try {
            await conn.write(new TextEncoder().encode(resp));
          } catch {
            // ignore
          }
          try {
            conn.close();
          } catch {
            // ignore
          }
        }
      })();

      const retryRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingUpstreamOriginOverrides: {
            [allowedHost]: `https://127.0.0.1:${retryTlsPort}`,
          },
          pairingUpstreamTimeoutMs: 3_000,
        },
      );
      await new Promise((r) => setTimeout(r, 80));
      retryServerStopping = true;
      try {
        retryTlsListener.close();
      } catch {
        // ignore
      }
      await retryServerTask;
      assertEquals(
        retryPostCount,
        1,
        `${target.name}: relay replayed pairing POST (${retryPostCount} upstream POSTs)`,
      );
      assertEquals(retryRes.status, 504);
      assertEquals(await retryRes.json(), {
        ok: false,
        code: "relay_upstream_unknown",
        delivery_state: "unknown",
      });

      // 6. Rate limits (per-IP & global concurrency) -> 429 not_delivered, zero extra upstream I/O
      allowedMode = "hold_gate";
      const tightLimiter = createPairingRateLimiter({
        windowMs: 60_000,
        maxRequestsPerIpPerWindow: 2,
        maxRequestsPerUpstreamPerWindow: 10,
        maxGlobalConcurrency: 1,
        maxUpstreamConcurrency: 1,
      });
      const hitsBeforeRate = allowedHits.length;
      const enteredPromise = new Promise<void>((resolve) => {
        holdState.onEntered = resolve;
      });
      const inFlightPromise = target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingRateLimiter: tightLimiter,
          clientIp: "198.51.100.77",
        },
      );
      await enteredPromise;

      // Second concurrent request hits global concurrency cap -> 429, zero upstream I/O
      const concurrent429 = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingRateLimiter: tightLimiter,
          clientIp: "198.51.100.78",
        },
      );
      assertEquals(concurrent429.status, 429);
      assertEquals(await concurrent429.json(), {
        ok: false,
        code: "pairing_rate_limited",
        delivery_state: "not_delivered",
      });

      holdState.release?.();
      assertEquals((await inFlightPromise).status, 200);
      assertEquals(allowedHits.length, hitsBeforeRate + 1);

      // Complete 2nd request for same IP, then 3rd hits per-IP rate limit -> 429
      allowedMode = "ok";
      const secondIpOk = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingRateLimiter: tightLimiter,
          clientIp: "198.51.100.77",
        },
      );
      assertEquals(secondIpOk.status, 200);

      const thirdIp429 = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/${allowedHost}/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: exactBody,
          },
        ),
        {
          ...commonOpts,
          pairingRateLimiter: tightLimiter,
          clientIp: "198.51.100.77",
        },
      );
      assertEquals(thirdIp429.status, 429);
      assertEquals(await thirdIp429.json(), {
        ok: false,
        code: "pairing_rate_limited",
        delivery_state: "not_delivered",
      });
      assertEquals(allowedHits.length, hitsBeforeRate + 2);
      assertEquals(forbiddenHits.length, 0);
    }

    // 7. Assert ZERO captured logs contain any test secret
    const allLogs = capturedLogs.join("\n");
    assertEquals(
      allLogs.includes(testPairingCode),
      false,
      "pairing code sentinel leaked into console logs",
    );
    assertEquals(
      allLogs.includes(testDeviceSecret),
      false,
      "device secret sentinel leaked into console logs",
    );
  } finally {
    console.log = originalConsole.log;
    console.info = originalConsole.info;
    console.warn = originalConsole.warn;
    console.error = originalConsole.error;
    console.debug = originalConsole.debug;
    if (tlsClient !== ambientTlsClient) {
      tlsClient.close();
    }
    ambientTlsClient.close();
    await allowedServer.shutdown();
    await forbiddenServer.shutdown();
    await untrustedServer.shutdown();
    if (fallbackProxy) {
      await fallbackProxy.close();
    }
  }
});

Deno.test("E1a pairing consume through HTTP CONNECT proxy: at-most-once POST and conservative 504 unknown on tunnel drop / tls handshake eof", async () => {
  const testPairingCode = "TEST_PROXY_PAIRING_CODE_44a5b6";
  const tls = await generateLoopbackTlsCert();
  const supabaseMod = await loadSupabaseRelayModule();
  const normalProxy = startLoopbackConnectProxy();
  const dropProxy = startLoopbackConnectProxy({ dropBeforeTls: true });
  const proxiedClient = Deno.createHttpClient({
    caCerts: [tls.caCertPem],
    proxy: { url: `http://127.0.0.1:${normalProxy.port}` },
    poolMaxIdlePerHost: 0,
  });
  const dropProxiedClient = Deno.createHttpClient({
    caCerts: [tls.caCertPem],
    proxy: { url: `http://127.0.0.1:${dropProxy.port}` },
    poolMaxIdlePerHost: 0,
  });

  const targets = [
    {
      name: "deno",
      handler: handleDenoRequest,
      pathPrefix: undefined as string | undefined,
      baseUrl: "https://relay.herdr-mcp.deno.net",
    },
    {
      name: "supabase",
      handler: supabaseMod.handleRequest,
      pathPrefix: "/herdr-relay" as string | undefined,
      baseUrl: "https://sppeaueojvcxifimozqx.supabase.co/herdr-relay",
    },
  ];

  try {
    for (const target of targets) {
      // A. Through CONNECT proxy: upstream reads full POST, closes conn 1,
      // listener stays accepting (would reply 401 on conn 2) -> 1 POST & 504 unknown.
      const listener = Deno.listenTls({
        hostname: "127.0.0.1",
        port: 0,
        cert: tls.certPem,
        key: tls.keyPem,
      });
      const port = listener.addr.port;
      let postCount = 0;
      let stopping = false;
      const serverTask = (async () => {
        while (!stopping) {
          let conn: Deno.TlsConn;
          try {
            conn = await listener.accept();
          } catch {
            break;
          }
          const raw = await readFullHttpRequest(conn, testPairingCode);
          if (raw.startsWith("POST /devices/pairings/consume ")) {
            postCount += 1;
          }
          if (postCount === 1) {
            try {
              conn.close();
            } catch {
              // ignore
            }
            continue;
          }
          const payload = JSON.stringify({
            ok: false,
            code: "invalid_pairing_code",
          });
          const resp =
            `HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: ${payload.length}\r\nconnection: close\r\n\r\n${payload}`;
          try {
            await conn.write(new TextEncoder().encode(resp));
          } catch {
            // ignore
          }
          try {
            conn.close();
          } catch {
            // ignore
          }
        }
      })();

      const postBody = JSON.stringify({
        pairing_id: `pair_proxy_${target.name}`,
        code: testPairingCode,
      });
      const res = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/allowed-edge.example/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: postBody,
          },
        ),
        {
          pathPrefix: target.pathPrefix,
          pairingAllowedHosts: ["allowed-edge.example"],
          pairingUpstreamOriginOverrides: {
            "allowed-edge.example": `https://127.0.0.1:${port}`,
          },
          pairingHttpClient: proxiedClient,
          pairingRateLimiter: createPairingRateLimiter(),
          pairingUpstreamTimeoutMs: 3_000,
        },
      );
      await new Promise((r) => setTimeout(r, 80));
      stopping = true;
      try {
        listener.close();
      } catch {
        // ignore
      }
      await serverTask;

      assertEquals(postCount, 1);
      assertEquals(res.status, 504);
      assertEquals(await res.json(), {
        ok: false,
        code: "relay_upstream_unknown",
        delivery_state: "unknown",
      });

      // B. Proxy accepts CONNECT then closes before TLS handshake (`tls handshake eof`)
      // -> conservative 504 unknown (NEVER 502 not_delivered).
      const eofRes = await target.handler(
        new Request(
          `${target.baseUrl}/v1/pairing/allowed-edge.example/consume`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: postBody,
          },
        ),
        {
          pathPrefix: target.pathPrefix,
          pairingAllowedHosts: ["allowed-edge.example"],
          pairingUpstreamOriginOverrides: {
            "allowed-edge.example": "https://127.0.0.1:443",
          },
          pairingHttpClient: dropProxiedClient,
          pairingRateLimiter: createPairingRateLimiter(),
          pairingUpstreamTimeoutMs: 3_000,
        },
      );
      assertEquals(eofRes.status, 504);
      assertEquals(await eofRes.json(), {
        ok: false,
        code: "relay_upstream_unknown",
        delivery_state: "unknown",
      });
    }
  } finally {
    proxiedClient.close();
    dropProxiedClient.close();
    await normalProxy.close();
    await dropProxy.close();
  }
});
