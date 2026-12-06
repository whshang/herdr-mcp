#!/usr/bin/env node
// single-host-matrix.mjs — P1-2 isolated lifecycle/fault matrix and
// memory/supervision benchmark comparing old split mode
// (candidate + link run + herdr-supervisor run) against single-host (`host run`).
//
// Strictly isolated: uses a temp HOME/config/state dir, named instance for
// candidate/host/link, non-default ephemeral ports, fake Edge WS/HTTP server,
// and fake Herdr Unix socket server. Never touches production services,
// LaunchAgents, runtime/current, TCC, or the user's live Herdr Core.

import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { execFile, execFileSync, spawn } from "node:child_process";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const execFileAsync = promisify(execFile);
const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, "..", "..");

const CONTRACT_EPOCH = 6;
const CONTRACT_HASH =
  "sha256:9221eb8c46009ed68f447b00fd3581ad7c9bd02d69053bd799f541937047ba6e";
const DEVICE_ID = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
const RUNTIME_TOKEN = "p12-matrix-runtime-token-isolated";
const LINK_TOKEN = "p12-matrix-link-token-isolated";

const BUDGET_IDLE_FOOTPRINT_MIB = 24.0;
const BUDGET_STEADY_RSS_RATIO = 0.8;

function parseArgs(argv) {
  const opts = {
    bin: path.join(REPO_ROOT, "target", "release-fast", "herdr-mcp"),
    out: null,
    idleSettleSec: 60,
    idleSamples: 30,
    idleIntervalMs: 1000,
    steadyRequests: 100,
    loadRoundsPerLevel: 50,
    keepWorkdir: false,
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--bin" && argv[i + 1]) {
      opts.bin = path.resolve(argv[++i]);
    } else if (arg === "--out" && argv[i + 1]) {
      opts.out = path.resolve(argv[++i]);
    } else if (arg === "--idle-settle-s" && argv[i + 1]) {
      opts.idleSettleSec = Number(argv[++i]);
    } else if (arg === "--idle-samples" && argv[i + 1]) {
      opts.idleSamples = Number(argv[++i]);
    } else if (arg === "--steady-requests" && argv[i + 1]) {
      opts.steadyRequests = Number(argv[++i]);
    } else if (arg === "--load-rounds" && argv[i + 1]) {
      opts.loadRoundsPerLevel = Number(argv[++i]);
    } else if (arg === "--quick") {
      opts.idleSettleSec = 5;
      opts.idleSamples = 5;
      opts.steadyRequests = 40;
      opts.loadRoundsPerLevel = 15;
    } else if (arg === "--keep-workdir") {
      opts.keepWorkdir = true;
    } else if (arg === "--help" || arg === "-h") {
      console.log(
        [
          "Usage: node scripts/perf/single-host-matrix.mjs [options]",
          "  --bin <path>            Path to herdr-mcp binary (default: target/release-fast/herdr-mcp)",
          "  --out <path>            Write JSON report to file",
          "  --idle-settle-s <n>     Idle settle seconds before sampling (default: 60)",
          "  --idle-samples <n>      Idle sample count at 1s interval (default: 30)",
          "  --steady-requests <n>   Read-only MCP requests in steady scenario (default: 100)",
          "  --load-rounds <n>       Rounds per concurrency level 1/4/8 (default: 50)",
          "  --quick                 Fast smoke preset (5s idle, 5 samples, 40 steady, 15 load)",
          "  --keep-workdir          Keep isolated temp dir after exit",
        ].join("\n"),
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${arg}`);
    }
  }
  return opts;
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

function sha256File(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return `sha256:${hash.digest("hex")}`;
}

function percentile(values, p) {
  const clean = values.filter((v) => typeof v === "number" && Number.isFinite(v));
  if (clean.length === 0) return null;
  clean.sort((a, b) => a - b);
  const idx = Math.min(clean.length - 1, Math.max(0, Math.ceil((p / 100) * clean.length) - 1));
  return +clean[idx].toFixed(2);
}

function summarizeSeries(values) {
  const clean = values.filter((v) => typeof v === "number" && Number.isFinite(v));
  if (clean.length === 0) {
    return { count: 0, min: null, p50: null, p95: null, peak: null };
  }
  clean.sort((a, b) => a - b);
  return {
    count: clean.length,
    min: +clean[0].toFixed(2),
    p50: percentile(clean, 50),
    p95: percentile(clean, 95),
    peak: +clean[clean.length - 1].toFixed(2),
  };
}

function summarizeResourceSamples(samples) {
  return {
    sample_count: samples.length,
    phys_footprint_mib: summarizeSeries(samples.map((s) => s.phys_footprint_mib)),
    phys_footprint_peak_mib: summarizeSeries(samples.map((s) => s.phys_footprint_peak_mib)),
    rss_mib: summarizeSeries(samples.map((s) => s.rss_mib)),
    threads: summarizeSeries(samples.map((s) => s.threads)),
    fds: summarizeSeries(samples.map((s) => s.fds)),
    sockets: summarizeSeries(samples.map((s) => s.sockets)),
  };
}

async function allocateFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

function encodeWsTextFrame(text) {
  const payload = Buffer.from(text, "utf8");
  const len = payload.length;
  let header;
  if (len < 126) {
    header = Buffer.from([0x81, len]);
  } else if (len < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  return Buffer.concat([header, payload]);
}

function tryDecodeWsFrame(buf) {
  if (buf.length < 2) return null;
  const opcode = buf[0] & 0x0f;
  const masked = (buf[1] & 0x80) !== 0;
  let len = buf[1] & 0x7f;
  let offset = 2;
  if (len === 126) {
    if (buf.length < 4) return null;
    len = buf.readUInt16BE(2);
    offset = 4;
  } else if (len === 127) {
    if (buf.length < 10) return null;
    len = Number(buf.readBigUInt64BE(2));
    offset = 10;
  }
  const maskLen = masked ? 4 : 0;
  if (buf.length < offset + maskLen + len) return null;
  const mask = masked ? buf.subarray(offset, offset + 4) : null;
  offset += maskLen;
  const payload = Buffer.from(buf.subarray(offset, offset + len));
  if (mask) {
    for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i % 4];
  }
  return { opcode, payload, rest: buf.subarray(offset + len) };
}

class FakeHerdrController {
  constructor(sockPath, projDir) {
    this.sockPath = sockPath;
    this.realProj = fs.realpathSync(projDir);
    this.server = null;
    this.sockets = new Set();
    this.pingCount = 0;
    this.snapshotCount = 0;
  }

  async start() {
    if (this.server) return;
    if (fs.existsSync(this.sockPath)) fs.unlinkSync(this.sockPath);
    const server = net.createServer((socket) => {
      this.sockets.add(socket);
      socket.on("close", () => this.sockets.delete(socket));
      socket.on("error", () => this.sockets.delete(socket));
      let buffer = "";
      socket.on("data", (chunk) => {
        buffer += chunk.toString("utf8");
        while (true) {
          const idx = buffer.indexOf("\n");
          if (idx < 0) break;
          const line = buffer.slice(0, idx).trim();
          buffer = buffer.slice(idx + 1);
          if (!line) continue;
          let req;
          try {
            req = JSON.parse(line);
          } catch {
            continue;
          }
          let result = {};
          if (req.method === "ping") {
            this.pingCount += 1;
            result = { ok: true, version: "0.9.1-fake" };
          } else if (req.method === "session.snapshot") {
            this.snapshotCount += 1;
            result = {
              workspaces: [{ id: "w1", name: "p12", cwd: this.realProj }],
              panes: [{ pane_id: "w1:p1", workspace_id: "w1", cwd: this.realProj }],
              agents: [],
            };
          } else if (req.method === "events.poll" || req.method === "events.since") {
            result = { cursor: 1, events: [] };
          }
          socket.write(JSON.stringify({ id: req.id, result }) + "\n");
        }
      });
    });
    await new Promise((resolve, reject) => {
      server.on("error", reject);
      server.listen(this.sockPath, resolve);
    });
    this.server = server;
  }

  async stop() {
    if (!this.server) return;
    for (const s of [...this.sockets]) {
      s.destroy();
    }
    this.sockets.clear();
    const srv = this.server;
    this.server = null;
    await new Promise((resolve) => srv.close(resolve));
    try {
      if (fs.existsSync(this.sockPath)) fs.unlinkSync(this.sockPath);
    } catch {}
  }
}

async function startFakeEdgeServer() {
  const activeSockets = new Set();
  let connectionCount = 0;
  let helloCount = 0;
  let heartbeatCount = 0;
  let maxConcurrentConnections = 0;
  let maxConcurrentHellos = 0;
  const activeHelloSockets = new Set();

  const server = http.createServer((req, res) => {
    if (req.url === "/health") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(
        JSON.stringify({
          ok: true,
          service: "fake-edge-p12",
          currentRuntimeContractEpoch: CONTRACT_EPOCH,
          currentRuntimeContractHash: CONTRACT_HASH,
          runtimeContractEpoch: CONTRACT_EPOCH,
          runtimeContractHash: CONTRACT_HASH,
        }),
      );
      return;
    }
    res.writeHead(404);
    res.end("not found");
  });

  server.on("upgrade", (req, socket) => {
    const key = req.headers["sec-websocket-key"];
    const proto = req.headers["sec-websocket-protocol"] || "";
    const chosenProto = proto
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean)[0];
    const accept = crypto
      .createHash("sha1")
      .update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
      .digest("base64");
    const headers = [
      "HTTP/1.1 101 Switching Protocols",
      "Upgrade: websocket",
      "Connection: Upgrade",
      `Sec-WebSocket-Accept: ${accept}`,
    ];
    if (chosenProto) headers.push(`Sec-WebSocket-Protocol: ${chosenProto}`);
    socket.write(headers.join("\r\n") + "\r\n\r\n");

    connectionCount += 1;
    activeSockets.add(socket);
    if (activeSockets.size > maxConcurrentConnections) {
      maxConcurrentConnections = activeSockets.size;
    }
    let rx = Buffer.alloc(0);

    socket.on("data", (chunk) => {
      rx = Buffer.concat([rx, chunk]);
      while (true) {
        const frame = tryDecodeWsFrame(rx);
        if (!frame) break;
        rx = frame.rest;
        if (frame.opcode === 0x08) {
          socket.end();
          break;
        }
        if (frame.opcode === 0x09) {
          const pong = Buffer.concat([
            Buffer.from([0x8a, frame.payload.length]),
            frame.payload,
          ]);
          socket.write(pong);
          continue;
        }
        if (frame.opcode === 0x01) {
          let msg;
          try {
            msg = JSON.parse(frame.payload.toString("utf8"));
          } catch {
            continue;
          }
          if (msg.kind === "hello") {
            helloCount += 1;
            activeHelloSockets.add(socket);
            if (activeHelloSockets.size > maxConcurrentHellos) {
              maxConcurrentHellos = activeHelloSockets.size;
            }
            const ack = {
              protocol_version: 1,
              kind: "hello_ack",
              workstation_id: msg.workstation_id || DEVICE_ID,
              ok: true,
              reconnect: helloCount > 1,
              server_version: "fake-edge-p12",
            };
            socket.write(encodeWsTextFrame(JSON.stringify(ack)));
          } else if (msg.kind === "heartbeat") {
            heartbeatCount += 1;
            const status = {
              protocol_version: 1,
              kind: "status",
              workstation_id: msg.workstation_id || DEVICE_ID,
              state: "online",
            };
            socket.write(encodeWsTextFrame(JSON.stringify(status)));
          }
        }
      }
    });
    const cleanup = () => {
      activeSockets.delete(socket);
      activeHelloSockets.delete(socket);
    };
    socket.on("end", () => {
      cleanup();
      socket.destroy();
    });
    socket.on("close", cleanup);
    socket.on("error", cleanup);
  });

  await new Promise((resolve, reject) => {
    server.on("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });

  return {
    server,
    port: server.address().port,
    resetConcurrencyHighWater() {
      maxConcurrentConnections = activeSockets.size;
      maxConcurrentHellos = activeHelloSockets.size;
    },
    stats() {
      return {
        connectionCount,
        helloCount,
        heartbeatCount,
        active: activeSockets.size,
        activeHellos: activeHelloSockets.size,
        maxConcurrentConnections,
        maxConcurrentHellos,
      };
    },
    killActiveConnections() {
      let killed = 0;
      for (const s of [...activeSockets]) {
        s.destroy();
        killed += 1;
      }
      return killed;
    },
  };
}

async function httpJson(port, reqPath, { method = "GET", headers = {}, body = null } = {}) {
  const start = performance.now();
  return new Promise((resolve, reject) => {
    const req = http.request(
      { hostname: "127.0.0.1", port, path: reqPath, method, headers },
      (res) => {
        let data = "";
        res.on("data", (c) => (data += c));
        res.on("end", () => {
          const latencyMs = +(performance.now() - start).toFixed(3);
          try {
            resolve({ status: res.statusCode, body: JSON.parse(data), latencyMs });
          } catch {
            resolve({ status: res.statusCode, raw: data, latencyMs });
          }
        });
      },
    );
    req.on("error", reject);
    if (body) req.write(body);
    req.end();
  });
}

async function waitFor(fn, timeoutMs = 15000, intervalMs = 100) {
  const deadline = Date.now() + timeoutMs;
  let lastErr;
  while (Date.now() < deadline) {
    try {
      const val = await fn();
      if (val) return val;
    } catch (e) {
      lastErr = e;
    }
    await sleep(intervalMs);
  }
  throw new Error(`waitFor timed out${lastErr ? `: ${lastErr.message}` : ""}`);
}

async function measureProcess(pid) {
  const isMac = process.platform === "darwin";
  let fpBytes = null;
  let fpPeakBytes = null;
  if (isMac) {
    try {
      const { stdout: out } = await execFileAsync(
        "/usr/bin/footprint",
        ["--noCategories", "-f", "bytes", String(pid)],
        { encoding: "utf8" },
      );
      const parseBytes = (re) => {
        const m = out.match(re);
        if (!m) return null;
        const val = parseFloat(m[1]);
        const unit = (m[2] || "B").toUpperCase();
        const mult =
          unit === "GB" ? 1024 ** 3 : unit === "MB" ? 1024 ** 2 : unit === "KB" ? 1024 : 1;
        return Math.round(val * mult);
      };
      fpBytes =
        parseBytes(/phys_footprint:\s+([0-9]+)\s*(B)/i) ??
        parseBytes(/phys_footprint:\s+([0-9.]+)\s*([KMG]?B)/i);
      fpPeakBytes =
        parseBytes(/phys_footprint_peak:\s+([0-9]+)\s*(B)/i) ??
        parseBytes(/phys_footprint_peak:\s+([0-9.]+)\s*([KMG]?B)/i);
    } catch {}
  }

  const { stdout: psOut } = await execFileAsync(
    "/bin/ps",
    ["-o", "rss=", "-p", String(pid)],
    { encoding: "utf8" },
  );
  const rssKb = parseInt(psOut.trim(), 10) || 0;

  let threads = null;
  if (isMac) {
    try {
      const { stdout: mOut } = await execFileAsync("/bin/ps", ["-M", "-p", String(pid)], {
        encoding: "utf8",
      });
      const lines = mOut.trim().split("\n");
      threads = Math.max(0, lines.length - 1);
    } catch {}
  }

  let fds = null;
  let sockets = null;
  try {
    const { stdout: lsofOut } = await execFileAsync(
      "/usr/sbin/lsof",
      ["-nP", "-a", "-p", String(pid), "-F", "ft"],
      { encoding: "utf8" },
    );
    let fdCount = 0;
    let sockCount = 0;
    let currentFdNumeric = false;
    for (const line of lsofOut.split("\n")) {
      if (line.startsWith("f")) {
        const fd = line.slice(1);
        currentFdNumeric = /^\d+$/.test(fd);
        if (currentFdNumeric) fdCount += 1;
      } else if (line.startsWith("t") && currentFdNumeric) {
        const typ = line.slice(1);
        if (typ === "IPv4" || typ === "IPv6" || typ === "unix") {
          sockCount += 1;
        }
      }
    }
    fds = fdCount;
    sockets = sockCount;
  } catch {}

  return {
    pid,
    phys_footprint_mib: fpBytes != null ? +(fpBytes / (1024 * 1024)).toFixed(3) : null,
    phys_footprint_peak_mib:
      fpPeakBytes != null ? +(fpPeakBytes / (1024 * 1024)).toFixed(3) : null,
    rss_mib: +(rssKb / 1024).toFixed(3),
    threads,
    fds,
    sockets,
  };
}

async function measureProcessGroup(pids) {
  const perPid = await Promise.all(pids.map((pid) => measureProcess(pid)));
  const sumNullable = (key) => {
    const vals = perPid.map((p) => p[key]);
    if (vals.some((v) => v == null)) return null;
    return +vals.reduce((a, b) => a + b, 0).toFixed(3);
  };
  return {
    pids,
    per_pid: perPid,
    phys_footprint_mib: sumNullable("phys_footprint_mib"),
    phys_footprint_peak_mib: sumNullable("phys_footprint_peak_mib"),
    rss_mib: sumNullable("rss_mib"),
    threads: sumNullable("threads"),
    fds: sumNullable("fds"),
    sockets: sumNullable("sockets"),
  };
}

function listChildren(pid) {
  try {
    const out = execFileSync("/usr/bin/pgrep", ["-P", String(pid)], {
      encoding: "utf8",
    }).trim();
    return out ? out.split(/\s+/).map(Number) : [];
  } catch {
    return [];
  }
}

async function stopChild(child, signal = "SIGTERM") {
  if (!child || child.exitCode !== null) return;
  try {
    child.kill(signal);
  } catch {}
  await new Promise((resolve) => {
    const timer = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {}
      resolve();
    }, 5000);
    child.once("exit", () => {
      clearTimeout(timer);
      resolve();
    });
  });
}

async function mcpReadRequest(port, id, realSample, seqNonce) {
  const useFsRead = id % 2 === 0;
  const payload = JSON.stringify({
    jsonrpc: "2.0",
    id,
    method: "tools/call",
    params: useFsRead
      ? { name: "herdr_fs_read", arguments: { path: realSample, sample_nonce: seqNonce } }
      : { name: "herdr_inspect", arguments: { sample_nonce: seqNonce } },
  });
  const resp = await httpJson(port, "/mcp", {
    method: "POST",
    headers: {
      "content-type": "application/json",
      accept: "application/json",
      authorization: `Bearer ${RUNTIME_TOKEN}`,
    },
    body: payload,
  });
  let ok = false;
  if (resp.status === 200 && resp.body?.jsonrpc === "2.0" && resp.body?.id === id && resp.body?.result && !resp.body?.error) {
    const text = resp.body.result?.content?.[0]?.text;
    if (typeof text === "string") {
      try {
        const inner = JSON.parse(text);
        ok = inner.ok !== false;
      } catch {
        ok = true;
      }
    } else {
      ok = true;
    }
  }
  return { ok, status: resp.status, latencyMs: resp.latencyMs };
}

async function runModeBenchmarks({
  modeName,
  port,
  pids,
  realSample,
  fakeEdge,
  fakeHerdr,
  opts,
  isSingleHost,
}) {
  // 1. Idle
  if (opts.idleSettleSec > 0) {
    await sleep(opts.idleSettleSec * 1000);
  }
  const idleSamples = [];
  for (let i = 0; i < opts.idleSamples; i++) {
    idleSamples.push(await measureProcessGroup(pids));
    if (i + 1 < opts.idleSamples) await sleep(opts.idleIntervalMs);
  }

  // 2. Steady: N read-only MCP requests + health probe + Link status check
  const steadyLatencies = [];
  let steadyErrors = 0;
  const steadySamples = [];
  const sampleEvery = Math.max(1, Math.floor(opts.steadyRequests / 10));
  for (let i = 1; i <= opts.steadyRequests; i++) {
    const r = await mcpReadRequest(port, i, realSample, `${modeName}-steady-${i}`);
    if (r.ok) {
      steadyLatencies.push(r.latencyMs);
    } else {
      steadyErrors += 1;
    }
    if (i % sampleEvery === 0 || i === opts.steadyRequests) {
      steadySamples.push(await measureProcessGroup(pids));
    }
  }
  const steadyHealth = await httpJson(port, "/health");

  // 3. Load: concurrency 1 / 4 / 8 x loadRoundsPerLevel + Link reconnect + Herdr reconnect
  const loadLatencies = [];
  let loadErrors = 0;
  const loadSamples = [];
  let reqId = 10_000;
  let linkReconnectMs = null;
  let herdrReconnectMs = null;

  for (const concurrency of [1, 4, 8]) {
    for (let round = 0; round < opts.loadRoundsPerLevel; round++) {
      // Mid-load: inject 1 Link disconnect during concurrency=4
      if (concurrency === 4 && round === Math.floor(opts.loadRoundsPerLevel / 2)) {
        const beforeHellos = fakeEdge.stats().helloCount;
        const dropStart = performance.now();
        fakeEdge.killActiveConnections();
        // Keep issuing MCP requests while Link reconnects
        const duringDrop = await mcpReadRequest(
          port,
          ++reqId,
          realSample,
          `${modeName}-during-link-drop`,
        );
        if (duringDrop.ok) loadLatencies.push(duringDrop.latencyMs);
        else loadErrors += 1;

        await waitFor(async () => {
          const st = fakeEdge.stats();
          if (st.helloCount <= beforeHellos || st.activeHellos < 1) return null;
          if (isSingleHost) {
            const h = await httpJson(port, "/health");
            if (h.body?.single_host?.subsystems?.link?.state !== "ready") return null;
          }
          return true;
        }, 15000, 50);
        linkReconnectMs = +(performance.now() - dropStart).toFixed(1);
      }

      // Mid-load: inject 1 Herdr disconnect/restart during concurrency=8
      if (concurrency === 8 && round === Math.floor(opts.loadRoundsPerLevel / 2)) {
        await fakeHerdr.stop();
        await sleep(1200);
        const herdrDownStart = performance.now();
        await fakeHerdr.start();
        await waitFor(async () => {
          if (isSingleHost) {
            const h = await httpJson(port, "/health");
            if (h.body?.single_host?.subsystems?.supervisor?.state !== "ready") return null;
          }
          const check = await mcpReadRequest(
            port,
            ++reqId,
            realSample,
            `${modeName}-herdr-recover-${Date.now()}`,
          );
          return check.ok ? true : null;
        }, 15000, 100);
        herdrReconnectMs = +(performance.now() - herdrDownStart).toFixed(1);
      }

      const batch = [];
      for (let c = 0; c < concurrency; c++) {
        const id = ++reqId;
        batch.push(mcpReadRequest(port, id, realSample, `${modeName}-load-c${concurrency}-r${round}-${c}`));
      }
      const batchRes = await Promise.all(batch);
      for (const r of batchRes) {
        if (r.ok) loadLatencies.push(r.latencyMs);
        else loadErrors += 1;
      }
      if (round % Math.max(1, Math.floor(opts.loadRoundsPerLevel / 5)) === 0) {
        loadSamples.push(await measureProcessGroup(pids));
      }
    }
    loadSamples.push(await measureProcessGroup(pids));
  }

  return {
    pids,
    idle: summarizeResourceSamples(idleSamples),
    steady: {
      requests: opts.steadyRequests,
      errors: steadyErrors,
      error_rate: +(steadyErrors / Math.max(1, opts.steadyRequests)).toFixed(4),
      latency_ms: summarizeSeries(steadyLatencies),
      health_status: steadyHealth.status,
      resources: summarizeResourceSamples(steadySamples),
    },
    load: {
      concurrency_levels: [1, 4, 8],
      rounds_per_level: opts.loadRoundsPerLevel,
      total_requests: loadLatencies.length + loadErrors,
      errors: loadErrors,
      error_rate: +(loadErrors / Math.max(1, loadLatencies.length + loadErrors)).toFixed(4),
      latency_ms: summarizeSeries(loadLatencies),
      link_reconnect_ms: linkReconnectMs,
      herdr_reconnect_ms: herdrReconnectMs,
      resources: summarizeResourceSamples(loadSamples),
    },
    edge_stats: fakeEdge.stats(),
  };
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (!fs.existsSync(opts.bin)) {
    throw new Error(`Binary not found: ${opts.bin} (build with cargo build --profile release-fast)`);
  }
  const binaryHash = sha256File(opts.bin);

  const workdir = fs.mkdtempSync(path.join(os.tmpdir(), "herdr-p12-matrix-"));
  const homeDir = path.join(workdir, "home");
  const projDir = path.join(workdir, "proj");
  const fakeHerdrSock = path.join(workdir, "fake-herdr.sock");
  const fakeHerdrBin = path.join(workdir, "fake-herdr-bin.sh");
  fs.mkdirSync(homeDir, { recursive: true });
  fs.mkdirSync(projDir, { recursive: true });
  const sampleFile = path.join(projDir, "sample.txt");
  fs.writeFileSync(sampleFile, "p12-matrix-sample-ok\n");
  const realSample = fs.realpathSync(sampleFile);

  // Harmless stub HERDR_BIN for isolated split-mode supervisor so it never
  // discovers or spawns the user's real herdr binary when fake Herdr drops.
  fs.writeFileSync(fakeHerdrBin, "#!/bin/sh\nexit 1\n", { mode: 0o755 });

  const fakeHerdr = new FakeHerdrController(fakeHerdrSock, projDir);
  await fakeHerdr.start();
  const fakeEdge = await startFakeEdgeServer();
  const edgeWsUrl = `ws://127.0.0.1:${fakeEdge.port}/ws`;

  const procs = [];
  try {
    // =========================================================================
    // A. Old split mode: candidate + link run + herdr-supervisor run (3 PIDs)
    // =========================================================================
    const splitPort = await allocateFreePort();
    const splitCfgDir = path.join(workdir, "split-config");
    const splitStateDir = path.join(workdir, "split-state");
    const splitSupCfgDir = path.join(workdir, "split-sup-config");
    fs.mkdirSync(splitCfgDir, { recursive: true });
    fs.mkdirSync(splitStateDir, { recursive: true });
    fs.mkdirSync(splitSupCfgDir, { recursive: true });
    fs.writeFileSync(
      path.join(splitCfgDir, "config.json"),
      JSON.stringify({
        runtime: { port: splitPort, backend: "tui" },
        edge: { device_id: DEVICE_ID },
      }),
    );

    const splitBaseEnv = {
      PATH: process.env.PATH,
      HOME: homeDir,
      USER: process.env.USER || "runner",
      TMPDIR: workdir,
      HERDR_MCP_INSTANCE: "p12split",
      HERDR_MCP_CONFIG_DIR: splitCfgDir,
      HERDR_MCP_STATE_DIR: splitStateDir,
      HERDR_SOCKET_PATH: fakeHerdrSock,
      HERDR_MCP_TOKEN: RUNTIME_TOKEN,
      HERDR_MCP_RUNTIME_BACKEND: "tui",
    };

    const candLog = fs.openSync(path.join(workdir, "split-candidate.log"), "w");
    const candProc = spawn(opts.bin, ["candidate", "--port", String(splitPort)], {
      env: splitBaseEnv,
      stdio: ["ignore", candLog, candLog],
    });
    procs.push(candProc);

    await waitFor(async () => {
      const r = await httpJson(splitPort, "/health");
      return r.status === 200 && r.body?.ok === true ? r.body : null;
    }, 10000);

    fakeEdge.resetConcurrencyHighWater();
    const beforeSplitHellos = fakeEdge.stats().helloCount;
    const linkLog = fs.openSync(path.join(workdir, "split-link.log"), "w");
    const linkProc = spawn(opts.bin, ["link", "run"], {
      env: {
        ...splitBaseEnv,
        HERDR_MCP_ENDPOINT: `http://127.0.0.1:${splitPort}/mcp`,
        HERDR_EDGE_URL: edgeWsUrl,
        HERDR_WORKSTATION_ID: DEVICE_ID,
        HERDR_LINK_TOKEN: LINK_TOKEN,
        HERDR_RUNTIME_CONTROL_DIR: splitCfgDir,
      },
      stdio: ["ignore", linkLog, linkLog],
    });
    procs.push(linkProc);
    await waitFor(async () => fakeEdge.stats().helloCount > beforeSplitHellos, 10000);

    const splitPids = [candProc.pid, linkProc.pid];
    let supProc = null;
    if (process.platform === "darwin") {
      // Run standalone herdr-supervisor in its own isolated temp HOME/config/socket
      // with stub HERDR_BIN so it never touches production files or real Herdr.
      const supLog = fs.openSync(path.join(workdir, "split-supervisor.log"), "w");
      supProc = spawn(opts.bin, ["herdr-supervisor", "run"], {
        env: {
          PATH: "/usr/bin:/bin",
          HOME: homeDir,
          USER: process.env.USER || "runner",
          TMPDIR: workdir,
          HERDR_MCP_CONFIG_DIR: splitSupCfgDir,
          HERDR_SOCKET_PATH: fakeHerdrSock,
          HERDR_BIN: fakeHerdrBin,
        },
        stdio: ["ignore", supLog, supLog],
      });
      procs.push(supProc);
      await waitFor(async () => {
        const stFile = path.join(splitSupCfgDir, "herdr-supervisor-state.json");
        if (!fs.existsSync(stFile)) return null;
        const st = JSON.parse(fs.readFileSync(stFile, "utf8"));
        return st.health_state === "healthy" ? st : null;
      }, 10000);
      splitPids.push(supProc.pid);
    }

    const splitMetrics = await runModeBenchmarks({
      modeName: "split",
      port: splitPort,
      pids: splitPids,
      realSample,
      fakeEdge,
      fakeHerdr,
      opts,
      isSingleHost: false,
    });

    await stopChild(linkProc);
    await stopChild(supProc);
    await stopChild(candProc);

    // =========================================================================
    // B. Single-host mode: `host run` (1 PID for MCP + Link + Supervisor + TCC)
    // =========================================================================
    const hostPort = await allocateFreePort();
    const handoffPort = await allocateFreePort();
    const hostCfgDir = path.join(workdir, "host-config");
    const hostStateDir = path.join(workdir, "host-state");
    fs.mkdirSync(hostCfgDir, { recursive: true });
    fs.mkdirSync(hostStateDir, { recursive: true });
    fs.writeFileSync(
      path.join(hostCfgDir, "config.json"),
      JSON.stringify({
        runtime: { port: hostPort, backend: "tui" },
        edge: { device_id: DEVICE_ID },
      }),
    );

    const hostEnv = {
      PATH: process.env.PATH,
      HOME: homeDir,
      USER: process.env.USER || "runner",
      TMPDIR: workdir,
      HERDR_MCP_INSTANCE: "p12host",
      HERDR_MCP_CONFIG_DIR: hostCfgDir,
      HERDR_MCP_STATE_DIR: hostStateDir,
      HERDR_SOCKET_PATH: fakeHerdrSock,
      HERDR_MCP_TOKEN: RUNTIME_TOKEN,
      HERDR_EDGE_URL: edgeWsUrl,
      HERDR_WORKSTATION_ID: DEVICE_ID,
      HERDR_LINK_TOKEN: LINK_TOKEN,
      HERDR_MCP_RUNTIME_BACKEND: "tui",
    };

    fakeEdge.resetConcurrencyHighWater();
    const hostLog = fs.openSync(path.join(workdir, "single-host.log"), "w");
    const hostProc = spawn(opts.bin, ["host", "run", "--port", String(hostPort)], {
      env: hostEnv,
      stdio: ["ignore", hostLog, hostLog],
    });
    procs.push(hostProc);

    await waitFor(async () => {
      const r = await httpJson(hostPort, "/health");
      if (
        r.status === 200 &&
        r.body?.single_host?.subsystems?.mcp?.state === "ready" &&
        r.body?.single_host?.subsystems?.link?.state === "ready" &&
        r.body?.single_host?.subsystems?.supervisor?.state === "ready"
      ) {
        return r.body;
      }
      return null;
    }, 10000);

    const singleHostChildren = listChildren(hostProc.pid);
    const singleHostMetrics = await runModeBenchmarks({
      modeName: "single_host",
      port: hostPort,
      pids: [hostProc.pid],
      realSample,
      fakeEdge,
      fakeHerdr,
      opts,
      isSingleHost: true,
    });

    // =========================================================================
    // C. Update handoff (old host on hostPort -> new host on handoffPort)
    //    Verifies ZERO duplicate Link connections and single owner after cutover
    // =========================================================================
    fakeEdge.resetConcurrencyHighWater();
    const handoffLog = fs.openSync(path.join(workdir, "handoff-host.log"), "w");
    const handoffProc = spawn(opts.bin, ["host", "run", "--port", String(handoffPort)], {
      env: hostEnv,
      stdio: ["ignore", handoffLog, handoffLog],
    });
    procs.push(handoffProc);

    const stagedHealth = await waitFor(async () => {
      const r = await httpJson(handoffPort, "/health");
      if (
        r.status === 200 &&
        r.body?.single_host?.subsystems?.mcp?.state === "ready" &&
        String(r.body?.single_host?.subsystems?.link?.reason || "").startsWith(
          `link_owner_held_by_pid:${hostProc.pid}`,
        )
      ) {
        return r.body;
      }
      return null;
    }, 10000);

    const handoffOverlapSample = await measureProcessGroup([hostProc.pid, handoffProc.pid]);
    const overlapEdgeStats = fakeEdge.stats();

    // Stop old host -> new host must take Link ownership cleanly without overlap
    const handoffCutoverStart = performance.now();
    await stopChild(hostProc);
    const afterHandoffHealth = await waitFor(async () => {
      const r = await httpJson(handoffPort, "/health");
      if (
        r.status === 200 &&
        r.body?.single_host?.subsystems?.link?.state === "ready" &&
        r.body?.single_host?.subsystems?.supervisor?.state === "ready"
      ) {
        return r.body;
      }
      return null;
    }, 10000, 50);
    const handoffCutoverMs = +(performance.now() - handoffCutoverStart).toFixed(1);
    const handoffAfterSample = await measureProcessGroup([handoffProc.pid]);
    const postHandoffEdgeStats = fakeEdge.stats();

    // =========================================================================
    // D. Host abrupt crash (SIGKILL) -> restart -> strictly 1 PID / 1 owner
    // =========================================================================
    const killedPid = handoffProc.pid;
    await stopChild(handoffProc, "SIGKILL");
    await waitFor(async () => (fakeEdge.stats().active === 0 ? true : null), 3000, 20);
    fakeEdge.resetConcurrencyHighWater();
    const restartStart = performance.now();
    const restartedLog = fs.openSync(path.join(workdir, "restarted-host.log"), "w");
    const restartedProc = spawn(opts.bin, ["host", "run", "--port", String(hostPort)], {
      env: hostEnv,
      stdio: ["ignore", restartedLog, restartedLog],
    });
    procs.push(restartedProc);

    const restartedHealth = await waitFor(async () => {
      const r = await httpJson(hostPort, "/health");
      if (
        r.status === 200 &&
        r.body?.single_host?.pid === restartedProc.pid &&
        r.body?.single_host?.subsystems?.mcp?.state === "ready" &&
        r.body?.single_host?.subsystems?.link?.state === "ready" &&
        r.body?.single_host?.subsystems?.supervisor?.state === "ready"
      ) {
        return r.body;
      }
      return null;
    }, 10000, 50);
    const crashRestartMs = +(performance.now() - restartStart).toFixed(1);

    // Also verify standalone `link run` refuses duplicate Link while host owns lock
    let dupLinkExitCode = null;
    let dupLinkStderr = "";
    try {
      await execFileAsync(opts.bin, ["link", "run"], {
        env: {
          ...hostEnv,
          HERDR_MCP_ENDPOINT: `http://127.0.0.1:${hostPort}/mcp`,
          HERDR_RUNTIME_CONTROL_DIR: hostCfgDir,
        },
        timeout: 5000,
        encoding: "utf8",
      });
      dupLinkExitCode = 0;
    } catch (e) {
      dupLinkExitCode = e.code ?? 1;
      dupLinkStderr = String(e.stderr || e.message || "");
    }

    // Verify doctor --json sees strictly 1 PID & single_host owner
    let doctorRaw = "";
    try {
      const { stdout } = await execFileAsync(opts.bin, ["doctor", "--json"], {
        env: hostEnv,
        encoding: "utf8",
      });
      doctorRaw = stdout;
    } catch (e) {
      doctorRaw = e.stdout?.toString("utf8") || "";
    }
    const doctorSingleHost = JSON.parse(doctorRaw).single_host;
    const postCrashEdgeStats = fakeEdge.stats();
    const restartedChildren = listChildren(restartedProc.pid);

    await stopChild(restartedProc);

    // =========================================================================
    // E. Budget evaluation (P1-design §3 + §6)
    // =========================================================================
    const singleIdleFpP50 = singleHostMetrics.idle.phys_footprint_mib.p50;
    const singleIdleFpP95 = singleHostMetrics.idle.phys_footprint_mib.p95;
    const singleSteadyRssP50 = singleHostMetrics.steady.resources.rss_mib.p50;
    const splitSteadyRssP50 = splitMetrics.steady.resources.rss_mib.p50;
    const steadyRssRatio =
      singleSteadyRssP50 != null && splitSteadyRssP50
        ? +(singleSteadyRssP50 / splitSteadyRssP50).toFixed(3)
        : null;
    const singleLoadPeakFp = singleHostMetrics.load.resources.phys_footprint_mib.peak;
    const splitLoadPeakFp = splitMetrics.load.resources.phys_footprint_mib.peak;
    const singleLoadPeakRss = singleHostMetrics.load.resources.rss_mib.peak;
    const splitLoadPeakRss = splitMetrics.load.resources.rss_mib.peak;

    const budgets = {
      idle_footprint_le_24_mib: {
        limit_mib: BUDGET_IDLE_FOOTPRINT_MIB,
        observed_p50_mib: singleIdleFpP50,
        observed_p95_mib: singleIdleFpP95,
        pass:
          singleIdleFpP50 != null &&
          singleIdleFpP95 != null &&
          singleIdleFpP50 <= BUDGET_IDLE_FOOTPRINT_MIB &&
          singleIdleFpP95 <= BUDGET_IDLE_FOOTPRINT_MIB,
      },
      steady_rss_le_80pct_split: {
        limit_ratio: BUDGET_STEADY_RSS_RATIO,
        single_host_p50_mib: singleSteadyRssP50,
        split_sum_p50_mib: splitSteadyRssP50,
        observed_ratio: steadyRssRatio,
        pass: steadyRssRatio != null && steadyRssRatio <= BUDGET_STEADY_RSS_RATIO,
      },
      load_peak_footprint_le_split: {
        single_host_peak_mib: singleLoadPeakFp,
        split_sum_peak_mib: splitLoadPeakFp,
        pass:
          singleLoadPeakFp != null &&
          splitLoadPeakFp != null &&
          singleLoadPeakFp <= splitLoadPeakFp,
      },
      load_peak_rss_le_split: {
        single_host_peak_mib: singleLoadPeakRss,
        split_sum_peak_mib: splitLoadPeakRss,
        pass:
          singleLoadPeakRss != null &&
          splitLoadPeakRss != null &&
          singleLoadPeakRss <= splitLoadPeakRss,
      },
      no_duplicate_link_on_handoff: {
        overlap_max_concurrent_links: overlapEdgeStats.maxConcurrentConnections,
        post_handoff_max_concurrent_links: postHandoffEdgeStats.maxConcurrentConnections,
        standalone_link_refused: dupLinkExitCode !== 0 && dupLinkStderr.includes("refusing duplicate Link"),
        pass:
          overlapEdgeStats.maxConcurrentConnections <= 1 &&
          postHandoffEdgeStats.maxConcurrentConnections <= 1 &&
          dupLinkExitCode !== 0 &&
          dupLinkStderr.includes("refusing duplicate Link"),
      },
      single_pid_owner_after_crash_restart: {
        killed_pid: killedPid,
        restarted_pid: restartedProc.pid,
        child_pids: restartedChildren,
        doctor_host_pid: doctorSingleHost?.host_pid ?? null,
        doctor_owner_mode: doctorSingleHost?.owner?.mode ?? null,
        pass:
          restartedProc.pid !== killedPid &&
          restartedChildren.length === 0 &&
          doctorSingleHost?.host_pid === restartedProc.pid &&
          doctorSingleHost?.owner?.mode === "single_host" &&
          postCrashEdgeStats.maxConcurrentConnections <= 1,
      },
      zero_mcp_errors_steady_and_load: {
        steady_errors: singleHostMetrics.steady.errors,
        load_errors: singleHostMetrics.load.errors,
        pass: singleHostMetrics.steady.errors === 0 && singleHostMetrics.load.errors === 0,
      },
    };

    const report = {
      schema_version: 1,
      timestamp: new Date().toISOString(),
      platform: process.platform,
      arch: process.arch,
      binary_sha256: binaryHash,
      config: {
        idle_settle_s: opts.idleSettleSec,
        idle_samples: opts.idleSamples,
        steady_requests: opts.steadyRequests,
        load_rounds_per_level: opts.loadRoundsPerLevel,
      },
      split_mode: {
        process_count: splitPids.length,
        components:
          process.platform === "darwin"
            ? ["candidate", "link run", "herdr-supervisor run"]
            : ["candidate", "link run"],
        ...splitMetrics,
      },
      single_host: {
        process_count: 1,
        child_pids: singleHostChildren,
        ...singleHostMetrics,
      },
      update_handoff: {
        old_pid: hostProc.pid,
        new_pid: handoffProc.pid,
        staged_link_reason: stagedHealth.single_host.subsystems.link.reason,
        cutover_ms: handoffCutoverMs,
        after_handoff_link_state: afterHandoffHealth.single_host.subsystems.link.state,
        overlap_resources: handoffOverlapSample,
        post_handoff_resources: handoffAfterSample,
        overlap_edge_stats: overlapEdgeStats,
        post_handoff_edge_stats: postHandoffEdgeStats,
      },
      crash_restart: {
        killed_pid: killedPid,
        restarted_pid: restartedProc.pid,
        restart_ready_ms: crashRestartMs,
        restarted_child_pids: restartedChildren,
        restarted_subsystems: restartedHealth.single_host.subsystems,
        doctor_single_host: {
          host_pid: doctorSingleHost?.host_pid ?? null,
          owner: doctorSingleHost?.owner ?? null,
        },
        duplicate_standalone_link_exit_code: dupLinkExitCode,
        post_crash_edge_stats: postCrashEdgeStats,
      },
      budgets,
      all_budgets_passed: Object.values(budgets).every((b) => b.pass),
    };

    const serialized = JSON.stringify(report, null, 2);
    if (opts.out) {
      fs.mkdirSync(path.dirname(opts.out), { recursive: true });
      fs.writeFileSync(opts.out, serialized + "\n");
    }
    console.log(serialized);
    if (!report.all_budgets_passed) {
      process.exitCode = 1;
    }
  } finally {
    for (const p of procs) await stopChild(p);
    await fakeHerdr.stop();
    await new Promise((resolve) => fakeEdge.server.close(resolve));
    if (!opts.keepWorkdir) {
      fs.rmSync(workdir, { recursive: true, force: true });
    }
  }
}

main().catch((err) => {
  console.error("SINGLE_HOST_MATRIX_FAILED:", err);
  process.exit(1);
});
