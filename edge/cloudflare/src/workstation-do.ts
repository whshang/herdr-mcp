/**
 * workstation-do.ts — Durable Object per workstation identity.
 *
 * One DO per workstation_id (deterministic idFromName mapping, plan §11). It
 * owns:
 *  - the inbound, hibernatable workstation WSS (server-side acceptWebSocket);
 *  - hello protocol-version gate (bearer check ran at the Worker upgrade edge);
 *  - heartbeat/last_seen presence persisted to DO storage;
 *  - request_id correlation via the bounded PendingRequestRegistry, persisted;
 *  - forwarding tool requests onto the link socket with deadline alarms;
 *  - offline / reconnecting / delivery_uncertain classification.
 *
 * WIRE KINDS (canonical Relay Protocol v1):
 *   Edge → link: hello_ack, tool_request, cancel, status (query=true)
 *   Link → edge: hello, heartbeat, status, tool_result, tool_error, cancel_ack
 *
 * Pre-hello: only "hello" is accepted. Non-hello before hello → WS close 1008.
 * Exactly one active link per workstation after validation.
 * Draining/upgrade state is local DO state only — no wire kind for them.
 *
 * HIBERNATION RULES:
 *  - Storage is authoritative. The in-memory registry/resolvers are caches.
 *  - Timers (setTimeout) may not fire while hibernated — deadlines are backed
 *    by Durable Object alarms.
 *  - On restart, state is rebuilt from storage; any resolver lost is
 *    reconciled by the alarm sweep from persisted state (never replays a
 *    mutating request).
 *  - RFC WebSocket ping/pong is handled by the Cloudflare runtime without
 *    calling webSocketMessage or waking a hibernated isolate. Application JSON
 *    heartbeats are throttled on the Link side; steady-state beats update
 *    in-memory last_seen only and avoid Durable Object storage writes.
 */

import type { Env } from "./env.js";
import { parseDeviceExecutionFence, type DeviceExecutionFence } from "./device-model.js";
import {
  errorResult,
  mapLinkErrorCode,
  offlineResult,
  reconnectingResult,
  drainingResult,
  timeoutResult,
  capacityResult,
  classifyAmbiguousDelivery,
  type RelayErrorCode,
  type RelayErrorResult,
} from "./errors.js";
import {
  classifyOp,
  classifyRequestOp,
  makeLimits,
  MAX_LINK_REQUEST_TIMEOUT_MS,
  HEARTBEAT_PERSIST_THROTTLE_MS,
  EDGE_STATUS_REPLY_INTERVAL_MS,
  LIVENESS_PROBE_INTERVAL_MS,
  LIVENESS_PROBE_TIMEOUT_MS,
  PASSIVE_TIMEOUT_DEGRADE_THRESHOLD,
} from "./limits.js";
import { checkArgsBudget, parseJsonFrame, readBodyBounded } from "./payload.js";
import {
  PendingRequestRegistry,
  decodeStoredPendingRequest,
  newRequestId,
  idempotencyRecordFor,
  LEGACY_PRINCIPAL_REF,
  type Completion,
  type IdempotencyRecord,
  type PendingRequest,
} from "./pending.js";
import {
  decodeWire,
  encodeWire,
  validateHello,
  POST_HELLO_KINDS,
  EDGE_OUTBOUND_KINDS,
  RELAY_PROTOCOL_VERSION,
  type HelloMessage,
  type HelloAckMessage,
  type HeartbeatMessage,
  type StatusMessage,
  type ToolRequestMessage,
  type ToolResultMessage,
  type ToolErrorMessage,
  type CancelMessage,
  type CancelAckMessage,
  type RelayMessage,
} from "./relay-adapter.js";
import {
  applyRuntimeStatusGlimpse,
  parseSession,
  serializeSession,
  sessionFromClaims,
  sessionSummary,
  makeEmptySession,
  isStale,
  type WorkstationSession,
} from "./state.js";
import { createLogger } from "./logger.js";
import { LINK_APPLICATION_PROTOCOL } from "./auth.js";
import { filterWebChatGrantsForRuntime } from "./webchat-grant-capability.js";
import {
  hasAdvertisedDedupeCapability,
  requiredDedupeCapability,
} from "./dedupe-capability.js";
import { EPOCH2_CONTRACT } from "./contracts/epoch2.js";
import {
  COMPATIBLE_RUNTIME_CONTRACTS,
  RUNTIME_EXECUTION_CONTRACT,
  isCompatibleRuntimeContract,
} from "./contracts/runtime.js";

const PREFIX_PENDING = "pending:";
const PREFIX_COMPLETED = "completed:";
const PREFIX_IDEM = "idem:";
const KEY_SESSION = "session";
/** Immutable revocation tombstone. Written once on first revoke; never cleared. */
const KEY_REVOKED = "revoked";
const KEY_EXECUTION_FENCE = "device_execution_fence";
/** Policy close code for a revoked device link. */
const REVOKED_CLOSE_CODE = 4401;
/**
 * Completed rows are replay/dedup evidence, not latency-sensitive work. Group
 * their cleanup alarms into one-minute buckets so high request volume does not
 * turn housekeeping into one billable Durable Object alarm invocation per
 * completed request. Pending request deadlines remain exact.
 */
const COMPLETED_CLEANUP_ALARM_GRANULARITY_MS = 60_000;
/** Suppress immediate identical host-generated read calls without any DO writes. */
const READ_DUPLICATE_COALESCE_WINDOW_MS = 3_000;
const MAX_RECENT_READ_DEDUPE_RESULTS = 128;
const MIN_V7_CONTRACT_EPOCH = 7;
const V7_ONLY_TOOL_PARAMS: Readonly<Record<string, readonly string[]>> = {
  herdr_inspect: ["workspace", "since_cursor", "view"],
  herdr_exec: ["max_output_bytes"],
  herdr_fs_read: ["reads"],
};

function unsupportedV7Params(op: string, args: unknown): string[] {
  const gatedParams = V7_ONLY_TOOL_PARAMS[op];
  if (!gatedParams || args === null || typeof args !== "object" || Array.isArray(args)) {
    return [];
  }
  const record = args as Record<string, unknown>;
  const present: string[] = [];
  for (const key of gatedParams) {
    if (Object.prototype.hasOwnProperty.call(record, key) && record[key] !== undefined) {
      present.push(key);
    }
  }
  return present;
}

/**
 * Durable settlement row (completed:<id>). The completed row is the
 * authoritative, self-contained settlement record: it carries the completion
 * AND the full idempotency binding (scoped identity + payload hash + page
 * scope) for that request. This is what makes settlement crash-recoverable
 * without relying on write ordering: even if the separate idem:<key> row is
 * lost to a crash/failure, the binding is recovered from the completed row on
 * init, so an authorized same-key retry returns the prior completion and the
 * mutation is never re-executed. Legacy rows written before this shape store
 * the bare Completion (or a pre-scope flat idempotency key) and are tolerated
 * on load but are never replayable, because they carry no payload binding.
 */
interface CompletedRow {
  completion: Completion;
  /** Full idempotency binding embedded for crash recovery. */
  idem?: IdempotencyRecord;
  /** Legacy flat binding (pre-scope releases); never replayable. */
  idempotencyKey?: string;
  op?: string;
  /** Settled-at evidence for legacy idem reconstruction. */
  settledAtMs?: number;
}

function encodeCompletedRow(
  entry: PendingRequest | undefined,
  completion: Completion,
): CompletedRow {
  const idem = entry === undefined ? undefined : idempotencyRecordFor(entry, completion.servedAtMs);
  return idem === undefined ? { completion } : { completion, idem };
}

function releasesIdempotencyBinding(completion: Completion): boolean {
  return completion.status === "error"
    && completion.error.code === "runtime_generation_superseded_before_dispatch"
    && completion.error.retryable === true
    && completion.error.delivery_state === "not_delivered";
}

function decodeIdempotencyRecord(value: unknown): IdempotencyRecord | undefined {
  if (value === null || typeof value !== "object") return undefined;
  const v = value as Record<string, unknown>;
  if (typeof v.idempotencyKey !== "string" || typeof v.requestId !== "string") return undefined;
  return {
    idempotencyKey: v.idempotencyKey,
    requestId: v.requestId,
    op: typeof v.op === "string" ? v.op : "",
    settledAtMs: typeof v.settledAtMs === "number" ? v.settledAtMs : 0,
    ...(typeof v.callerKey === "string" ? { callerKey: v.callerKey } : {}),
    ...(typeof v.principalRef === "string" ? { principalRef: v.principalRef } : {}),
    ...(typeof v.routeDeviceId === "string" ? { routeDeviceId: v.routeDeviceId } : {}),
    ...(typeof v.grantGeneration === "number" ? { grantGeneration: v.grantGeneration } : {}),
    ...(typeof v.requestHash === "string" ? { requestHash: v.requestHash } : {}),
    ...(typeof v.pageScopedEndpointRef === "string" ? { pageScopedEndpointRef: v.pageScopedEndpointRef } : {}),
  };
}

/** Tolerate the current envelope, a pre-scope flat binding, and bare-Completion rows. */
function decodeCompletedRow(value: unknown): CompletedRow | null {
  if (value === null || typeof value !== "object") return null;
  const v = value as Record<string, unknown>;
  if (v.completion !== undefined && typeof v.completion === "object" && v.completion !== null) {
    return {
      completion: v.completion as Completion,
      ...(v.idem !== undefined ? { idem: decodeIdempotencyRecord(v.idem) } : {}),
      ...(typeof v.idempotencyKey === "string" ? { idempotencyKey: v.idempotencyKey } : {}),
      ...(typeof v.op === "string" ? { op: v.op } : {}),
      ...(typeof v.settledAtMs === "number" ? { settledAtMs: v.settledAtMs } : {}),
    };
  }
  // Legacy: bare Completion value.
  if (typeof v.status === "string") return { completion: v as unknown as Completion };
  return null;
}

export interface InternalForwardRequest {
  kind: "request";
  requestId?: string;
  /** Trusted Edge-only ownership key. Never forwarded to the workstation Link. */
  resourcePrincipalRef?: string;
  op: string;
  opClass?: "read" | "mutating" | "unknown";
  args?: unknown;
  deadlineMs?: number;
  contractEpoch?: number;
  contractHash?: string;
  idempotencyKey?: string;
  /**
   * Trusted Edge-only relay idempotency binding. The authenticated principal,
   * routed device and connector grant generation scope the ledger identity;
   * this hash binds that identity to the exact request payload so a reused
   * key can never return a completion produced for a different request. A
   * request without a binding is never replayed (fails closed). Never
   * forwarded to the workstation Link.
   */
  replayBinding?: ReplayBinding;
  /** Edge-generated hash for short-window coalescing of identical read calls. */
  readDedupeKey?: string;
  trace?: Record<string, unknown>;
  /** Trusted Edge-only route identity. Never forwarded to the workstation Link. */
  routeDeviceId?: string;
  /** Authoritative registry snapshot used to bootstrap/refresh the local fence. */
  executionFence?: DeviceExecutionFence;
}

/** Edge-canonical idempotency payload binding for one forwarded request. */
export interface ReplayBinding {
  /** Hash of inner method + canonical args + endpoint_ref. */
  requestHash: string;
  /** Page Assist endpoint this request requires, when the method is scoped. */
  pageScopedEndpointRef?: string;
  /** Authenticated connector grant generation at this request. */
  grantGeneration?: number;
}

/**
 * Page Assist endpoints the *current* caller is authorized for on this routed
 * device (the Edge filtered them by device and connector generation). Used to
 * refuse replaying a page-scoped completion whose grant no longer exists.
 */
function authorizedPageAssistEndpoints(trace: Record<string, unknown> | undefined): string[] {
  const grants = trace?.page_assist_grants;
  if (!Array.isArray(grants)) return [];
  const out: string[] = [];
  for (const grant of grants) {
    if (grant === null || typeof grant !== "object") continue;
    const ref = (grant as Record<string, unknown>).endpoint_ref;
    // Wildcard endpoint rows are not per-endpoint authority; drop them.
    if (typeof ref === "string" && ref.length > 0 && ref !== "*") out.push(ref);
  }
  return out;
}

export type ForwardOutcome =
  | { status: "ok"; completion: Completion }
  | { status: "error"; error: RelayErrorCode };

interface LinkAttachment {
  active: boolean;
  registered: boolean;
  bootId?: string;
  /**
   * Contract epoch and capabilities from the hello this exact socket
   * validated. Frames are shaped against these at send time — never from the
   * session's latest hello, which may belong to a different connection
   * (#1119 round 3).
   */
  contractEpoch?: number;
  capabilities?: string[];
  lastLivenessProbeAtMs?: number;
  pendingLivenessProbeSentAtMs?: number;
  consecutiveRequestTimeouts?: number;
  acceptedAtMs?: number;
}

interface EphemeralReadRequest {
  requestId: string;
  workstationId: string;
  resourcePrincipalRef: string;
  op: string;
  state: "queued" | "sent";
  createdAtMs: number;
  sentAtMs?: number;
  deadlineMs: number;
  readDedupeKey?: string;
  timer?: ReturnType<typeof setTimeout>;
}

type BuildWireResult =
  | { ok: true; wire: ToolRequestMessage }
  | { ok: false; reason: "unavailable" | "unverified_hello" | "deadline_expired" }
  | { ok: false; reason: "dedupe_capability_unsupported"; requiredCapability: string }
  | {
      ok: false;
      reason: "runtime_contract_upgrade_required";
      activeContractEpoch: number;
      requiredContractEpoch: number;
      unsupportedParams: string[];
    };

type SendToolRequestResult =
  | { sent: true }
  | { sent: false; reason: "unavailable" | "unverified_hello" | "deadline_expired" | "oversize" }
  | { sent: false; reason: "dedupe_capability_unsupported"; requiredCapability: string }
  | {
      sent: false;
      reason: "runtime_contract_upgrade_required";
      activeContractEpoch: number;
      requiredContractEpoch: number;
      unsupportedParams: string[];
    };

export class WorkstationDO {
  private readonly state: DurableObjectState;
  private readonly env: Env;
  private readonly limits: ReturnType<typeof makeLimits>;
  private readonly logger = createLogger("workstation-do");
  private readonly registry: PendingRequestRegistry;
  private session: WorkstationSession | undefined;
  private initialized = false;
  private initPromise: Promise<void> | undefined;
  private lastSeenPersistedAtMs = 0;
  private lastEdgeStatusReplyAtMs = 0;
  private livenessHydrated = false;
  private lastLivenessProbeAtMs = 0;
  private pendingLivenessProbeSentAtMs: number | undefined;
  private consecutiveRequestTimeouts = 0;
  private activeLinkAcceptedAtMs: number | undefined;
  private sameIsolateHelloRan = false;
  private readonly currentConnectionRequestIds = new Set<string>();
  /**
   * In-memory revocation fence. Set immediately on revoke so no new work is
   * admitted even if a later storage write fails. Fail-closed once set.
   */
  private revoked = false;
  private revokedAtMs: number | undefined;
  /** True only after the tombstone has been durably persisted (or was loaded
   *  from storage on init). A revoke without a persisted tombstone must not
   *  report success; retries keep re-attempting persistence. */
  private revokedPersisted = false;
  /** Registry-owned execution permission projected into this WorkstationDO. */
  private executionFence: DeviceExecutionFence | undefined;
  /** Known-safe reads are correlated only in memory and never enter DO storage. */
  private readonly ephemeralReads = new Map<string, EphemeralReadRequest>();
  /** Process-local duplicate suppression only; never persisted across hibernation. */
  private readonly inFlightReadDedupe = new Map<string, Promise<Completion>>();
  private readonly recentReadDedupe = new Map<string, { completion: Completion; settledAtMs: number }>();
  /** In-memory resolver cache only; storage remains authoritative. */
  private readonly resolvers = new Map<string, (completion: Completion) => void>();
  /**
   * Durable requests admitted by this isolate and still occupying downstream
   * capacity. Rehydrated pending rows are deliberately absent because they are
   * never replayed onto the current Link.
   */
  private readonly activeDurableAdmissions = new Set<string>();
  /** Brief reconnect grace waiters. Process-local only: zero DO storage/alarm writes. */
  private readonly linkWaiters = new Set<() => void>();
  /**
   * Test seam (undefined in production): when set, a durable mutation's
   * forwardInternal awaits it at the pre-send seam — after the pre-send
   * durability fence has persisted the pending row and before the
   * stillOwned/revoked re-check and the actual socket send — so a test can
   * deterministically interleave a revoke that must be caught by the
   * pre-send revoked gate. Production always proceeds immediately.
   */
  beforeDurableSendHook: (() => Promise<void>) | undefined;

  constructor(state: DurableObjectState, env: Env) {
    this.state = state;
    this.env = env;
    this.limits = makeLimits(env);
    this.registry = new PendingRequestRegistry({ limits: this.limits });
    if (
      typeof state.setWebSocketAutoResponse === "function"
      && typeof WebSocketRequestResponsePair === "function"
    ) {
      state.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
    }
  }

  // ------------------------------------------------------------------ init

  private ensureInit(): Promise<void> {
    if (this.initialized) return Promise.resolve();
    if (this.initPromise) return this.initPromise;
    this.initPromise = this.state.blockConcurrencyWhile(async () => {
      const sessionRaw = await this.state.storage.get<string>(KEY_SESSION);
      if (sessionRaw !== undefined) {
        const parsed = parseSession(sessionRaw);
        if (parsed.ok) this.session = parsed.session;
      }
      const revokedRaw = await this.state.storage.get<{ revoked_at_ms: number }>(KEY_REVOKED);
      if (revokedRaw && typeof revokedRaw.revoked_at_ms === "number") {
        this.revoked = true;
        this.revokedPersisted = true;
        this.revokedAtMs = revokedRaw.revoked_at_ms;
      }
      const fenceRaw = await this.state.storage.get<unknown>(KEY_EXECUTION_FENCE);
      const parsedFence = parseDeviceExecutionFence(fenceRaw);
      if (parsedFence) this.executionFence = parsedFence;
      const workstationId = this.workstationId();
      if (this.session === undefined) this.session = makeEmptySession(workstationId, Date.now());
      this.lastSeenPersistedAtMs = this.session.lastSeenAtMs ?? 0;
      const pending = await this.loadPending();
      const completed = await this.loadCompleted();
      const idem = await this.loadIdem();
      this.registry.restore({
        pending,
        completed: completed.map(({ requestId, completion }) => ({ requestId, completion })),
      });
      // Rebuild the idempotency index from BOTH the durable idem:<key> rows and
      // the idempotency bindings embedded in completed:<id> rows. A crash
      // between writing completed:<id> and idem:<key> (or after idem:<key> but
      // before the pending delete) therefore still recovers the full
      // completion + binding: an authorized same-key retry returns the prior
      // completion and never re-executes a mutation that may already have run.
      const restoredCompletionIds = new Set(
        this.registry.completedEntries().map(({ requestId }) => requestId),
      );
      const idemByKey = new Map<string, IdempotencyRecord>();
      for (const idemRecord of idem) {
        if (restoredCompletionIds.has(idemRecord.requestId)) {
          idemByKey.set(idemRecord.idempotencyKey, idemRecord);
        }
      }
      for (const row of completed) {
        if (!restoredCompletionIds.has(row.requestId)) continue;
        if (row.idem === undefined) continue;
        // Prefer the durable idem:<key> row when present (it is the freshest
        // evidence); otherwise reconstruct the binding from the completed row.
        if (!idemByKey.has(row.idem.idempotencyKey)) idemByKey.set(row.idem.idempotencyKey, row.idem);
      }
      this.registry.restoreIdem([...idemByKey.values()]);
      // Initialization is deliberately read-only. A storage write quota must
      // never make inspect/fs-read/etc unavailable before business logic runs.
      // Durable mutation reconciliation is performed lazily before the next
      // mutation is admitted; known reads are never restored at all.
      this.initialized = true;
    });
    return this.initPromise;
  }

  private async loadPending(): Promise<PendingRequest[]> {
    const map = await this.state.storage.list<unknown>({ prefix: PREFIX_PENDING });
    const completedIds = new Set<string>();
    const completedMap = await this.state.storage.list<Completion>({ prefix: PREFIX_COMPLETED });
    for (const key of completedMap.keys()) completedIds.add(key.slice(PREFIX_COMPLETED.length));
    const out: PendingRequest[] = [];
    for (const [key, value] of map) {
      const requestId = key.slice(PREFIX_PENDING.length);
      const decoded = decodeStoredPendingRequest(value);
      if (!decoded) continue;
      // Completed-wins on restart: if a completed row already settled this
      // request, the pending row is stale (a crash after completed was written
      // but before the pending delete). Skip it and delete it best-effort so a
      // fully-settled request can never resurrect as active.
      if (completedIds.has(requestId)) {
        try { await this.state.storage.delete(PREFIX_PENDING + requestId); } catch { /* best-effort */ }
        continue;
      }
      // Pre-fix releases persisted safe reads. Never rehydrate or resume them:
      // after a restart their caller no longer has an in-memory waiter and a
      // read is safe to retry. Leave historical rows untouched for now rather
      // than spending scarce write quota cleaning them up.
      const opClass = classifyOp(decoded.op);
      if (opClass === "read") continue;
      decoded.opClass = opClass;
      out.push(decoded);
    }
    return out;
  }

  private async loadCompleted(): Promise<Array<{ requestId: string; completion: Completion; idem?: IdempotencyRecord }>> {
    const map = await this.state.storage.list<unknown>({ prefix: PREFIX_COMPLETED });
    const out: Array<{ requestId: string; completion: Completion; idem?: IdempotencyRecord }> = [];
    for (const [key, value] of map) {
      const row = decodeCompletedRow(value);
      if (!row) continue;
      out.push({
        requestId: key.slice(PREFIX_COMPLETED.length),
        completion: row.completion,
        ...(row.idem !== undefined ? { idem: row.idem } : {}),
      });
    }
    return out;
  }

  private async loadIdem(): Promise<IdempotencyRecord[]> {
    const map = await this.state.storage.list<IdempotencyRecord>({ prefix: PREFIX_IDEM });
    const out: IdempotencyRecord[] = [];
    for (const value of map.values()) if (value !== undefined) out.push(value);
    return out;
  }

  private workstationId(): string {
    return this.state.id.name as string;
  }

  // ---------------------------------------------------------------- fetch

  async fetch(request: Request): Promise<Response> {
    await this.ensureInit();
    const url = new URL(request.url);
    const upgrade = request.headers.get("Upgrade")?.toLowerCase();

    if (upgrade === "websocket") {
      const pair = new WebSocketPair();
      const server = pair[1];
      this.state.acceptWebSocket(server, ["link"]);
      server.serializeAttachment({ active: false, registered: false } satisfies LinkAttachment);
      this.logger.info("ws.upgrade.accepted", { workstationId: this.session?.workstationId });
      return new Response(null, {
        status: 101,
        webSocket: pair[0],
        headers: { "Sec-WebSocket-Protocol": LINK_APPLICATION_PROTOCOL },
      });
    }

    if (request.method === "GET" && url.pathname === "/internal/status") {
      return this.handleStatus();
    }
    if (request.method === "POST" && url.pathname === "/internal/forward") {
      return this.handleForward(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/execution-fence") {
      return this.handleExecutionFence(request);
    }
    if (request.method === "POST" && url.pathname === "/internal/revoke") {
      return this.handleRevoke();
    }
    return this.json({ ok: false, code: "not_found", retryable: false }, 404);
  }

  private json(body: unknown, status = 200): Response {
    return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
  }

  private async handleStatus(): Promise<Response> {
    const now = Date.now();
    const activeSocket = this.activeLinkSocket();
    const hasActiveLink = activeSocket !== undefined;
    this.syncLivenessStateFromSocket(activeSocket);
    // Fail closed: a revoked device, or a device whose session is offline
    // (cold start, post-revoke, expired presence), is never reported online.
    const revoked = this.revoked;
    const sessionOffline = this.session === undefined || this.session.status === "offline";
    const stale = this.session !== undefined && isStale(this.limits, this.session, now);
    const online = !revoked && !sessionOffline && (hasActiveLink || !stale);
    const payload = sessionSummary(this.session, {
      now,
      linkStaleAfterMs: this.limits.linkStaleAfterMs,
      activeRequests: this.registry.activeCount() + this.ephemeralReads.size,
      edgeVersion: this.env.EDGE_VERSION ?? "0.1.0-dev",
    });
    const probeTimedOut =
      hasActiveLink &&
      this.pendingLivenessProbeSentAtMs !== undefined &&
      now - this.pendingLivenessProbeSentAtMs >= LIVENESS_PROBE_TIMEOUT_MS;
    const runtimeHealth = probeTimedOut ? "degraded" : payload.runtimeHealth;
    const connected = !revoked && payload.connected;
    const status = revoked ? "offline" : payload.status;
    return this.json({ ...payload, runtimeHealth, online, connected, status });
  }

  // ------------------------------------------------- internal revoke

  /**
   * Kill switch: tear down the live link and settle all in-flight work for a
   * revoked device. Idempotent — a repeated revoke performs no additional
   * tombstone/session writes but still re-closes any lingering sockets.
   */
  private async handleRevoke(): Promise<Response> {
    const now = Date.now();
    // The in-memory fence is set immediately so no new work is admitted even if
    // a later storage write fails. Durability is tracked separately: success is
    // reported only after the tombstone is persisted.
    if (!this.revoked) {
      this.revoked = true;
      this.revokedAtMs = now;
    }
    let tombstonePersisted = this.revokedPersisted;
    if (!tombstonePersisted) {
      try {
        await this.state.storage.put(KEY_REVOKED, { revoked_at_ms: this.revokedAtMs ?? now });
        this.revokedPersisted = true;
        tombstonePersisted = true;
      } catch (persistErr) {
        this.logger.warn("ws.revoke.tombstone_persist_failed", {
          workstationId: this.session?.workstationId,
          reason: persistErr instanceof Error ? persistErr.message : "storage_put_failed",
        });
      }
    }

    // Mark every link socket inactive before closing, so isActiveLink() is
    // false and no later frame can be treated as a live link. This runs even
    // when the tombstone write failed: the live link is always torn down.
    for (const ws of this.state.getWebSockets("link")) {
      ws.serializeAttachment({ ...this.readLinkAttachment(ws), active: false });
      try { ws.close(REVOKED_CLOSE_CODE, "device revoked"); } catch { /* already closed */ }
    }

    // Wake every reconnect-grace waiter immediately: revoke is not a transient
    // link blip, so waits must fail fast instead of running to their timeout.
    this.notifyLinkAvailable();

    // Settle in-flight work immediately (ephemeral reads + durable mutations)
    // without relying on a later close callback. Each settlement persists
    // durably first and keeps a retryable state on failure, so no waiter hangs.
    let ephemeralSettled = 0;
    for (const read of [...this.ephemeralReads.values()]) {
      const err: RelayErrorResult = {
        ok: false,
        code: "link_auth_failed",
        retryable: false,
        message: "device revoked; request not delivered",
        requestId: read.requestId,
        workstationId: read.workstationId,
        atMs: now,
      };
      this.settleEphemeralRead(read.requestId, { status: "error", error: err, servedAtMs: now });
      ephemeralSettled += 1;
    }
    const classifications = this.registry.classifyAllOnClose(now);
    let pendingTotal = 0;
    let pendingSettled = 0;
    for (const [requestId, err] of classifications) {
      pendingTotal += 1;
      const settled = await this.persistSettlement(requestId, { status: "error", error: err, servedAtMs: now });
      if (settled) pendingSettled += 1;
    }

    if (this.session && this.session.status !== "offline") {
      this.session.status = "offline";
      this.session.disconnectedAtMs = now;
      try {
        await this.state.storage.put(KEY_SESSION, serializeSession(this.session));
      } catch (persistErr) {
        this.logger.warn("ws.revoke.session_persist_failed", {
          workstationId: this.session.workstationId,
          reason: persistErr instanceof Error ? persistErr.message : "storage_put_failed",
        });
      }
    }

    this.logger.warn("ws.revoke.teardown", {
      workstationId: this.session?.workstationId,
      tombstonePersisted,
      pendingSettled,
      pendingTotal,
      ephemeralSettled,
    });

    // Never report success before the tombstone is durable: a restart must
    // fail closed from the persisted tombstone, and a retry must keep trying
    // to persist rather than short-circuiting on the in-memory fence.
    if (!tombstonePersisted) {
      return this.json(
        {
          ok: false,
          code: "revoke_tombstone_pending",
          retryable: true,
          revoked: true,
          revoked_at_ms: this.revokedAtMs ?? now,
        },
        503,
      );
    }
    // Partial settlement: some durable settlement writes failed, so the full
    // teardown is not complete. The retained pending entries are retryable and
    // a subsequent revoke retry re-classifies and re-persists them.
    if (pendingTotal > 0 && pendingSettled < pendingTotal) {
      return this.json(
        {
          ok: false,
          code: "revoke_settlement_pending",
          retryable: true,
          revoked: true,
          revoked_at_ms: this.revokedAtMs ?? now,
          pending_settled: pendingSettled,
          pending_total: pendingTotal,
        },
        503,
      );
    }
    return this.json({ ok: true, revoked: true, revoked_at_ms: this.revokedAtMs ?? now });
  }

  // --------------------------------------------- execution route fence

  private async applyExecutionFence(next: DeviceExecutionFence): Promise<"updated" | "unchanged" | "stale" | "conflict"> {
    if (next.workstation_id !== this.workstationId()) return "conflict";
    const current = this.executionFence;
    if (current) {
      if (next.device_id !== current.device_id || next.workstation_id !== current.workstation_id) return "conflict";
      if (next.revision < current.revision) return "stale";
      if (next.revision === current.revision) {
        return next.authorization === current.authorization && next.scheduling === current.scheduling
          ? "unchanged"
          : "conflict";
      }
    }
    this.executionFence = next;
    await this.state.storage.put(KEY_EXECUTION_FENCE, next);
    return "updated";
  }

  private async handleExecutionFence(request: Request): Promise<Response> {
    const parsed = await readBodyBounded(request, 4 * 1024);
    if (!parsed.ok) return this.json({ ok: false, code: parsed.code }, parsed.code === "payload_too_large" ? 413 : 400);
    const fence = parseDeviceExecutionFence(parsed.value);
    if (!fence) return this.json({ ok: false, code: "invalid_execution_fence" }, 400);
    const applied = await this.applyExecutionFence(fence);
    if (applied === "conflict") return this.json({ ok: false, code: "execution_fence_conflict" }, 409);
    return this.json({ ok: true, applied, revision: this.executionFence?.revision ?? fence.revision });
  }

  private async enforceExecutionFence(req: InternalForwardRequest, requestId: string, workstationId: string): Promise<Response | null> {
    if (!req.routeDeviceId) return null;
    if (req.executionFence) {
      const parsed = parseDeviceExecutionFence(req.executionFence);
      if (!parsed || parsed.device_id !== req.routeDeviceId || parsed.workstation_id !== workstationId) {
        return this.json({ status: "error", error: errorResult("device_route_unverified", {
          requestId, workstationId, delivery_state: "not_delivered", message: "device route fence bootstrap was invalid",
        }) }, 409);
      }
      const applied = await this.applyExecutionFence(parsed);
      if (applied === "conflict") {
        return this.json({ status: "error", error: errorResult("device_route_unverified", {
          requestId, workstationId, delivery_state: "not_delivered", message: "device route fence conflicted with newer workstation state",
        }) }, 409);
      }
    }
    if (this.revoked) {
      return this.json({ status: "error", error: errorResult("device_revoked", {
        requestId, workstationId, delivery_state: "not_delivered", message: "device is revoked",
      }) }, 403);
    }
    const fence = this.executionFence;
    if (!fence || fence.device_id !== req.routeDeviceId || fence.workstation_id !== workstationId) {
      return this.json({ status: "error", error: errorResult("device_route_unverified", {
        requestId, workstationId, delivery_state: "not_delivered", message: "device execution fence is not initialized",
      }) }, 428);
    }
    if (fence.authorization === "revoked") {
      return this.json({ status: "error", error: errorResult("device_revoked", {
        requestId, workstationId, delivery_state: "not_delivered", message: "device is revoked",
      }) }, 403);
    }
    if (fence.authorization === "suspended") {
      return this.json({ status: "error", error: errorResult("device_suspended", {
        requestId, workstationId, delivery_state: "not_delivered", message: "device is suspended",
      }) }, 403);
    }
    if (fence.scheduling !== "enabled") {
      return this.json({ status: "error", error: errorResult("device_paused", {
        requestId, workstationId, delivery_state: "not_delivered", message: `device scheduling is ${fence.scheduling}`,
      }) }, 409);
    }
    return null;
  }

  private successfulForwardResponse(completion: Completion, routeDeviceId?: string): Response {
    const routeDeviceName = routeDeviceId
      && this.executionFence?.device_id === routeDeviceId
      ? this.executionFence.device_name
      : undefined;
    return this.json({
      status: "ok",
      completion,
      ...(routeDeviceName ? { route_device_name: routeDeviceName } : {}),
    });
  }

  // ------------------------------------------------- internal forward

  private async handleForward(request: Request): Promise<Response> {
    const parsedBody = await readBodyBounded(request, this.limits.maxFrameBytes);
    if (!parsedBody.ok) {
      return this.json(
        { status: "error", error: errorResult(parsedBody.code, { retryable: false }) },
        parsedBody.code === "payload_too_large" ? 413 : 400,
      );
    }
    const body = parsedBody.value as Partial<InternalForwardRequest> & { kind?: string };
    if (body?.kind !== "request") {
      return this.json({ status: "error", error: errorResult("bad_request", { retryable: false }) }, 400);
    }
    return this.forwardInternal(body as InternalForwardRequest);
  }

  private async forwardInternal(req: InternalForwardRequest): Promise<Response> {
    const now = Date.now();
    const workstationId = this.workstationId();
    const requestId = req.requestId ?? newRequestId();
    const resourcePrincipalRef = req.resourcePrincipalRef ?? LEGACY_PRINCIPAL_REF;
    const principalLimit = Math.min(this.limits.maxPendingPerPrincipal, this.limits.maxPendingRequests);
    if (req.routeDeviceId) {
      const fenceError = await this.enforceExecutionFence(req, requestId, workstationId);
      if (fenceError) return fenceError;
    }

    // Fail closed after revocation: reject immediately, without reconnect-grace
    // waiting, so a stolen link can never continue tool requests.
    if (this.revoked) {
      return this.json(
        {
          status: "error",
          error: errorResult("link_auth_failed", {
            requestId,
            workstationId,
            atMs: now,
            retryable: false,
            message: "device revoked; workstation link is no longer authorized",
          }),
        },
        401,
      );
    }

    const deadlineMs = req.deadlineMs ?? now + this.limits.requestTimeoutMs;
    const opClass = classifyRequestOp(req.op, req.args);
    const requiredDedupeCap = requiredDedupeCapability(req.op, req.args, opClass);
    const v7OnlyParams = unsupportedV7Params(req.op, req.args);
    // #1119 round 3: nothing about the recipient decides frame shape or
    // dedupe admission here. The params form (object verbatim vs string for an
    // epoch-2 peer), the per-tool `client_request_id` dedupe capability gate,
    // the trace grant projection, and the link timeout are all bound at the
    // actual send point to the socket that carries the frame, using the hello
    // that socket itself validated — never the previous connection's session,
    // and never a guess when the peer's hello is unknown.
    const buildWireForSocket = (ws: WebSocket): BuildWireResult => {
      const attachment = this.readLinkAttachment(ws);
      if (!attachment.active || !attachment.registered) {
        return { ok: false, reason: "unavailable" };
      }
      if (attachment.contractEpoch === undefined) {
        this.logger.warn("ws.send.hello_unverified", { workstationId, requestId });
        return { ok: false, reason: "unverified_hello" };
      }
      if (v7OnlyParams.length > 0 && attachment.contractEpoch < MIN_V7_CONTRACT_EPOCH) {
        this.logger.warn("ws.send.runtime_contract_upgrade_required", {
          workstationId,
          requestId,
          op: req.op,
          activeContractEpoch: attachment.contractEpoch,
          requiredContractEpoch: MIN_V7_CONTRACT_EPOCH,
          unsupportedParams: v7OnlyParams,
        });
        return {
          ok: false,
          reason: "runtime_contract_upgrade_required",
          activeContractEpoch: attachment.contractEpoch,
          requiredContractEpoch: MIN_V7_CONTRACT_EPOCH,
          unsupportedParams: v7OnlyParams,
        };
      }
      if (
        requiredDedupeCap !== null
        && !hasAdvertisedDedupeCapability(attachment.capabilities, requiredDedupeCap)
      ) {
        this.logger.warn("ws.send.dedupe_capability_unsupported", {
          workstationId,
          requestId,
          op: req.op,
          requiredCapability: requiredDedupeCap,
        });
        return {
          ok: false,
          reason: "dedupe_capability_unsupported",
          requiredCapability: requiredDedupeCap,
        };
      }
      const sendNowMs = Date.now();
      const remainingMs = deadlineMs - sendNowMs;
      // Send-time budget recompute: the frame carries the
      // real remaining milliseconds, never a padded minimum. An expired
      // deadline means zero bytes leave.
      if (remainingMs <= 0) {
        this.logger.warn("ws.send.deadline_expired", { workstationId, requestId, remainingMs });
        return { ok: false, reason: "deadline_expired" };
      }
      let wireArguments = req.args as Record<string, unknown> | undefined;
      if (wireArguments
        && req.op === "herdr_call"
        && attachment.contractEpoch === EPOCH2_CONTRACT.contract_epoch
        && wireArguments.params !== null
        && typeof wireArguments.params === "object"
        && !Array.isArray(wireArguments.params)) {
        wireArguments = { ...wireArguments, params: JSON.stringify(wireArguments.params) };
      }
      return {
        ok: true,
        wire: {
          protocol_version: RELAY_PROTOCOL_VERSION,
          kind: "tool_request",
          workstation_id: workstationId,
          request_id: requestId,
          operation: req.op,
          timeout_ms: Math.min(MAX_LINK_REQUEST_TIMEOUT_MS, remainingMs),
          contract_epoch: req.contractEpoch,
          contract_hash: req.contractHash,
          idempotency_key: req.idempotencyKey,
          arguments: wireArguments,
          // Provider "*" WebChat grants only reach runtimes that advertise
          // support — and the capability set is read from the same verified
          // hello as the params shape, so a reconnect can never inherit the
          // previous peer's projection.
          trace: filterWebChatGrantsForRuntime(req.trace, attachment.capabilities),
        },
      };
    };

    if (this.session?.status === "draining") {
      return this.json({ status: "error", error: drainingResult({ requestId, workstationId, atMs: now }) }, 503);
    }

    if (!this.hasActiveLink()) {
      const waited = await this.waitForActiveLink(deadlineMs);
      // Re-check revocation after waiting: a revoke that woke the waiter must
      // fail fast with a non-retryable auth error, not a retryable offline.
      if (this.revoked) {
        return this.json(
          {
            status: "error",
            error: errorResult("link_auth_failed", {
              requestId,
              workstationId,
              atMs: Date.now(),
              retryable: false,
              message: "device revoked; workstation link is no longer authorized",
            }),
          },
          401,
        );
      }
      if (!waited) {
        return this.json({ status: "error", error: offlineResult({ requestId, workstationId, atMs: now }) }, 503);
      }
    }

    const budget = checkArgsBudget(req.args as Record<string, unknown> | undefined, this.limits.maxFrameBytes);
    if (!budget.ok) {
      return this.json(
        { status: "error", error: errorResult("payload_too_large", { requestId, workstationId, atMs: now }) },
        413,
      );
    }

    // Known reads are safe to retry after ambiguity. Keep their request
    // lifecycle process-local so read-heavy traffic consumes zero Durable
    // Storage rows and zero Durable Object alarm writes.
    if (opClass === "read") {
      return this.forwardEphemeralRead({
        requestId,
        workstationId,
        resourcePrincipalRef,
        principalLimit,
        op: req.op,
        deadlineMs,
        buildWire: buildWireForSocket,
        now,
        routeDeviceId: req.routeDeviceId,
        readDedupeKey: req.readDedupeKey,
      });
    }

    // A mutation is a state boundary. Reads after it must observe fresh state.
    this.inFlightReadDedupe.clear();
    this.recentReadDedupe.clear();

    if (req.idempotencyKey !== undefined && req.replayBinding !== undefined) {
      const replayBinding = req.replayBinding;
      const replay = this.registry.replay({
        principalRef: resourcePrincipalRef,
        ...(req.routeDeviceId !== undefined ? { routeDeviceId: req.routeDeviceId } : {}),
        ...(replayBinding.grantGeneration !== undefined
          ? { grantGeneration: replayBinding.grantGeneration }
          : {}),
        callerKey: req.idempotencyKey,
        requestHash: replayBinding.requestHash,
        ...(replayBinding.pageScopedEndpointRef !== undefined
          ? { pageScopedEndpointRef: replayBinding.pageScopedEndpointRef }
          : {}),
        authorizedPageAssistEndpoints: authorizedPageAssistEndpoints(req.trace),
      }, req.op);
      if (replay.status === "hit") {
        return this.successfulForwardResponse(replay.completion, req.routeDeviceId);
      }
      if (replay.status === "payload_mismatch") {
        return this.json(
          { status: "error", error: errorResult("idempotency_key_payload_mismatch", {
            requestId,
            workstationId,
            atMs: now,
            retryable: false,
            delivery_state: "not_delivered",
            message: "idempotency key is already bound to a different request for this caller; repeat the original request or verify live state before issuing a new key",
          }) },
          409,
        );
      }
      if (replay.status === "grant_required") {
        // The cached page-scoped completion required a Page Assist endpoint the
        // caller no longer holds; never serve its content or re-send it.
        return this.json(
          { status: "error", error: errorResult("idempotency_replay_unauthorized", {
            requestId,
            workstationId,
            atMs: now,
            retryable: false,
            delivery_state: "not_delivered",
            message: "cached completion requires a Page Assist grant this caller no longer holds",
            details: { endpoint_ref: replay.endpointRef ?? null },
          }) },
          403,
        );
      }
      if (replay.status === "binding_unavailable") {
        // Upgrade window: the key is already spent on a settled mutation whose
        // record predates replay binding. The completion cannot be served (it
        // cannot be proven to belong to this request) and the mutation must not
        // be forwarded again (it already ran). Fail closed, deterministically.
        return this.json(
          { status: "error", error: errorResult("idempotency_replay_unavailable", {
            requestId,
            workstationId,
            atMs: now,
            retryable: false,
            delivery_state: "not_delivered",
            message: "an earlier mutation for this idempotency key already settled, but its record predates request binding, so its outcome cannot be replayed and the mutation must not be re-sent; verify live state instead of repeating it with a new key",
          }) },
          409,
        );
      }
    }

    // Reconcile any durable mutation left past deadline by a previous isolate
    // before admitting a new mutation. If storage is over quota this fails
    // before the new mutation is sent, preserving fail-closed semantics.
    for (const expired of this.registry.expired(now)) {
      const err = timeoutResult({
        requestId: expired.requestId,
        workstationId: expired.workstationId,
        atMs: now,
        opClass: expired.opClass,
      });
      await this.persistSettlement(expired.requestId, { status: "error", error: err, servedAtMs: now });
    }

    const principalActive = this.activeCountForPrincipal(resourcePrincipalRef);
    if (principalActive >= principalLimit) {
      return this.json({ status: "error", error: capacityResult({
        requestId,
        workstationId,
        atMs: now,
        resourceKey: resourcePrincipalRef,
        limit: principalLimit,
        active: principalActive,
      }) }, 429);
    }

    // Preserve the original global in-flight bound when ephemeral reads are
    // present. With no reads, registry.add keeps its existing queued-eviction
    // behavior at the durable capacity limit.
    if (
      this.ephemeralReads.size > 0 &&
      this.registry.activeCount() + this.ephemeralReads.size >= this.limits.maxPendingRequests
    ) {
      return this.json({ status: "error", error: capacityResult({ requestId, workstationId, atMs: now }) }, 429);
    }

    const add = this.registry.add({
      requestId,
      workstationId,
      resourcePrincipalRef,
      ...(req.routeDeviceId !== undefined ? { routeDeviceId: req.routeDeviceId } : {}),
      op: req.op,
      opClass,
      argsSummary: { argKeys: Object.keys((req.args ?? {}) as Record<string, unknown>).slice(0, 32) },
      deadlineMs,
      idempotencyKey: req.idempotencyKey,
      ...(req.replayBinding !== undefined
        ? {
            requestHash: req.replayBinding.requestHash,
            ...(req.replayBinding.pageScopedEndpointRef !== undefined
              ? { pageScopedEndpointRef: req.replayBinding.pageScopedEndpointRef }
              : {}),
            ...(req.replayBinding.grantGeneration !== undefined
              ? { grantGeneration: req.replayBinding.grantGeneration }
              : {}),
          }
        : {}),
      contractEpoch: req.contractEpoch,
    });

    if (add.status === "capacity_full") {
      return this.json({ status: "error", error: capacityResult({ requestId, workstationId, atMs: now }) }, 429);
    }
    if (add.status === "evicted_oldest") {
      this.logger.warn("pending.evicted", {
        workstationId,
        evictedRequestId: add.evicted.requestId,
        evictedOp: add.evicted.op,
        requestId,
      });
      await this.persistEvictedSettlement(add.evicted, {
        status: "error",
        error: reconnectingResult({ requestId: add.evicted.requestId, workstationId, atMs: now }),
        servedAtMs: now,
      });
    }
    const entry = add.entry;
    this.activeDurableAdmissions.add(entry.requestId);


    // Pre-send durability fence: persist the request conservatively as "sent"
    // and arm its deadline before any Link delivery is attempted. If Durable
    // Storage is at quota, the mutation fails closed here and is never sent.
    // This also removes the former second pending-row write after socket send.
    this.registry.markSent(entry.requestId, now);
    try {
      await this.state.storage.put(PREFIX_PENDING + entry.requestId, entry);
      await this.armAlarm();
    } catch (persistErr) {
      this.activeDurableAdmissions.delete(entry.requestId);
      throw persistErr;
    }

    // Test seam: deterministic pre-send interleave point. A test can pause a
    // durable mutation here (after the pre-send durability fence, before the
    // stillOwned/revoked re-check and actual socket send) and run a revoke to
    // prove the revoked gate below never delivers a mutation to a revoked
    // device. Production always proceeds immediately.
    if (this.beforeDurableSendHook) await this.beforeDurableSendHook();

    // Storage/alarm awaits may yield. Re-confirm the durable request is still
    // active before sending; if another event already settled it, do not send.
    // Also re-gate on revoke: a revoke that landed between the pre-send storage
    // await and this point must prevent delivery of the mutation to the (now)
    // revoked device.
    const stillOwned = this.registry.get(entry.requestId) === entry;
    if (!stillOwned) {
      const settledCompletion = this.registry.completedFor(entry.requestId);
      if (settledCompletion) {
        return this.successfulForwardResponse(settledCompletion, req.routeDeviceId);
      }
      this.activeDurableAdmissions.delete(entry.requestId);
      return this.json(
        { status: "error", error: reconnectingResult({ requestId: entry.requestId, workstationId, atMs: now }) },
        503,
      );
    }
    if (this.revoked) {
      const revokeErr: RelayErrorResult = {
        ok: false,
        code: "link_auth_failed",
        retryable: false,
        message: "device revoked; mutation not delivered",
        requestId: entry.requestId,
        workstationId,
        atMs: Date.now(),
      };
      // Persist the denial durably (completed-first ordering) and settle the
      // waiter so it does not hang; the pending row is removed last. The entry
      // stays in the registry so persistSettlement (not removeActive) both
      // persists and resolves the waiter; settle() is idempotent against a
      // concurrent revoke settlement.
      const settled = await this.persistSettlement(entry.requestId, { status: "error", error: revokeErr, servedAtMs: Date.now() });
      if (settled) {
        return this.json(
          {
            status: "error",
            error: errorResult("link_auth_failed", {
              requestId: entry.requestId,
              workstationId,
              atMs: now,
              retryable: false,
              message: "device revoked; mutation not delivered",
            }),
          },
          401,
        );
      }
      return this.json(
        {
          status: "error",
          error: errorResult("link_auth_failed", {
            requestId: entry.requestId,
            workstationId,
            atMs: now,
            retryable: true,
            message: "device revoked; settlement persistence pending, retry required",
          }),
        },
        503,
      );
    }

    const sendResult = this.sendToolRequestToActiveLink(buildWireForSocket);
    if (!sendResult.sent) {
      if (sendResult.reason === "unavailable") {
        await this.handleLinkGone("ws.send.race", { requestId: entry.requestId });
        return this.json({ status: "error", error: offlineResult({ requestId: entry.requestId, workstationId, atMs: Date.now() }) }, 503);
      }
      if (sendResult.reason === "oversize") {
        this.activeDurableAdmissions.delete(entry.requestId);
        this.registry.removeActive(entry.requestId);
        return this.json(
          { status: "error", error: errorResult("payload_too_large", { requestId: entry.requestId, workstationId, atMs: now }) },
          413,
        );
      }
      if (sendResult.reason === "dedupe_capability_unsupported") {
        this.activeDurableAdmissions.delete(entry.requestId);
        this.registry.removeActive(entry.requestId);
        try {
          await this.state.storage.delete(PREFIX_PENDING + entry.requestId);
          await this.armAlarm();
        } catch (cleanupErr) {
          this.logger.warn("pending.dedupe_refusal_cleanup_failed", {
            requestId: entry.requestId,
            op: req.op,
            reason: cleanupErr instanceof Error ? cleanupErr.message : "storage_delete_failed",
          });
        }
        return this.dedupeCapabilityUnsupportedResponse({
          requestId: entry.requestId,
          workstationId,
          op: req.op,
          requiredCapability: sendResult.requiredCapability,
        });
      }
      if (sendResult.reason === "runtime_contract_upgrade_required") {
        this.activeDurableAdmissions.delete(entry.requestId);
        this.registry.removeActive(entry.requestId);
        try {
          await this.state.storage.delete(PREFIX_PENDING + entry.requestId);
          await this.armAlarm();
        } catch (cleanupErr) {
          this.logger.warn("pending.contract_upgrade_refusal_cleanup_failed", {
            requestId: entry.requestId,
            op: req.op,
            reason: cleanupErr instanceof Error ? cleanupErr.message : "storage_delete_failed",
          });
        }
        return this.runtimeContractUpgradeRequiredResponse({
          requestId: entry.requestId,
          workstationId,
          op: req.op,
          activeContractEpoch: sendResult.activeContractEpoch,
          requiredContractEpoch: sendResult.requiredContractEpoch,
          unsupportedParams: sendResult.unsupportedParams,
        });
      }
      // #1119 round 3: an unverified hello or an expired deadline means zero
      // bytes left — never a frame built for the wrong peer or padded with a
      // fabricated budget.
      return this.json(
        {
          status: "error",
          error: errorResult("workstation_reconnecting", {
            requestId: entry.requestId,
            workstationId,
            atMs: Date.now(),
            retryable: true,
            delivery_state: "not_delivered",
            message: sendResult.reason === "unverified_hello"
              ? "the active link has no verified contract hello; nothing was sent"
              : "the request deadline expired before the link send; nothing was sent",
          }),
        },
        503,
      );
    }
    this.currentConnectionRequestIds.add(entry.requestId);
    const completion = await this.awaitCompletion(entry.requestId, deadlineMs);
    return this.successfulForwardResponse(completion, req.routeDeviceId);
  }

  private hasActiveLink(): boolean {
    return this.state.getWebSockets("link").some((ws) => this.isActiveLink(ws));
  }

  private waitForActiveLink(deadlineMs: number): Promise<boolean> {
    if (this.hasActiveLink()) return Promise.resolve(true);
    const now = Date.now();
    const recentlyConnected = this.session?.connectedAtMs !== undefined
      && (this.session.status === "online"
        || this.session.status === "connecting"
        || (this.session.disconnectedAtMs !== undefined
          && now - this.session.disconnectedAtMs <= this.limits.linkReconnectGraceMs));
    if (!recentlyConnected) return Promise.resolve(false);
    const waitMs = Math.max(0, Math.min(this.limits.linkReconnectGraceMs, deadlineMs - now));
    if (waitMs === 0) return Promise.resolve(false);
    return new Promise<boolean>((resolve) => {
      let settled = false;
      const finish = (online: boolean) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        this.linkWaiters.delete(onLink);
        resolve(online);
      };
      const onLink = () => finish(this.hasActiveLink());
      const timer = setTimeout(() => finish(this.hasActiveLink()), waitMs);
      this.linkWaiters.add(onLink);
      if (this.hasActiveLink()) finish(true);
    });
  }

  private notifyLinkAvailable(): void {
    for (const waiter of [...this.linkWaiters]) waiter();
  }

  private activeCountForPrincipal(resourcePrincipalRef: string): number {
    let active = 0;
    for (const requestId of this.activeDurableAdmissions) {
      const entry = this.registry.get(requestId);
      if (entry?.resourcePrincipalRef === resourcePrincipalRef) active += 1;
    }
    for (const read of this.ephemeralReads.values()) {
      if (read.resourcePrincipalRef === resourcePrincipalRef) active += 1;
    }
    return active;
  }

  private async forwardEphemeralRead(opts: {
    requestId: string;
    workstationId: string;
    resourcePrincipalRef: string;
    principalLimit: number;
    op: string;
    deadlineMs: number;
    buildWire: (ws: WebSocket) => BuildWireResult;
    now: number;
    routeDeviceId?: string;
    readDedupeKey?: string;
  }): Promise<Response> {
    const { requestId, workstationId, resourcePrincipalRef, principalLimit, op, deadlineMs, buildWire, now, readDedupeKey } = opts;
    this.pruneRecentReadDedupe(now);
    if (readDedupeKey) {
      const inFlight = this.inFlightReadDedupe.get(readDedupeKey);
      if (inFlight) return this.successfulForwardResponse(await inFlight, opts.routeDeviceId);
      const recent = this.recentReadDedupe.get(readDedupeKey);
      if (recent && now - recent.settledAtMs <= READ_DUPLICATE_COALESCE_WINDOW_MS) {
        return this.successfulForwardResponse(recent.completion, opts.routeDeviceId);
      }
    }
    const principalActive = this.activeCountForPrincipal(resourcePrincipalRef);
    if (principalActive >= principalLimit) {
      return this.json({ status: "error", error: capacityResult({
        requestId,
        workstationId,
        atMs: now,
        resourceKey: resourcePrincipalRef,
        limit: principalLimit,
        active: principalActive,
      }) }, 429);
    }
    // Preserve one coherent live-request capacity bound, but exclude expired
    // durable rows so historical mutation backlog cannot starve fresh reads.
    if (this.registry.liveCount(now) + this.ephemeralReads.size >= this.limits.maxPendingRequests) {
      return this.json({ status: "error", error: capacityResult({ requestId, workstationId, atMs: now }) }, 429);
    }
    if (this.ephemeralReads.has(requestId) || this.registry.get(requestId)) {
      return this.json(
        { status: "error", error: errorResult("bad_request", { requestId, workstationId, atMs: now }) },
        400,
      );
    }

    const entry: EphemeralReadRequest = {
      requestId,
      workstationId,
      resourcePrincipalRef,
      op,
      state: "queued",
      createdAtMs: now,
      deadlineMs,
      readDedupeKey,
    };
    this.ephemeralReads.set(requestId, entry);


    const sendResult = this.sendToolRequestToActiveLink(buildWire);
    if (!sendResult.sent) {
      this.ephemeralReads.delete(requestId);
      if (sendResult.reason === "unavailable") {
        await this.handleLinkGone("ws.send.race", { requestId });
        return this.json({ status: "error", error: offlineResult({ requestId, workstationId, atMs: now }) }, 503);
      }
      if (sendResult.reason === "oversize") {
        return this.json(
          { status: "error", error: errorResult("payload_too_large", { requestId, workstationId, atMs: now }) },
          413,
        );
      }
      if (sendResult.reason === "dedupe_capability_unsupported") {
        return this.dedupeCapabilityUnsupportedResponse({
          requestId,
          workstationId,
          op,
          requiredCapability: sendResult.requiredCapability,
        });
      }
      if (sendResult.reason === "runtime_contract_upgrade_required") {
        return this.runtimeContractUpgradeRequiredResponse({
          requestId,
          workstationId,
          op,
          activeContractEpoch: sendResult.activeContractEpoch,
          requiredContractEpoch: sendResult.requiredContractEpoch,
          unsupportedParams: sendResult.unsupportedParams,
        });
      }
      return this.json(
        {
          status: "error",
          error: errorResult("workstation_reconnecting", {
            requestId,
            workstationId,
            atMs: Date.now(),
            retryable: true,
            delivery_state: "not_delivered",
            message: sendResult.reason === "unverified_hello"
              ? "the active link has no verified contract hello; nothing was sent"
              : "the request deadline expired before the link send; nothing was sent",
          }),
        },
        503,
      );
    }
    entry.state = "sent";
    entry.sentAtMs = now;
    this.currentConnectionRequestIds.add(requestId);
    const completionPromise = this.awaitEphemeralRead(requestId, deadlineMs);
    if (readDedupeKey) this.inFlightReadDedupe.set(readDedupeKey, completionPromise);
    const completion = await completionPromise;
    if (readDedupeKey) {
      const stillCurrent = this.inFlightReadDedupe.get(readDedupeKey) === completionPromise;
      if (stillCurrent) {
        this.inFlightReadDedupe.delete(readDedupeKey);
        if (completion.status === "ok") this.rememberRecentReadDedupe(readDedupeKey, completion, Date.now());
      }
    }
    return this.successfulForwardResponse(completion, opts.routeDeviceId);
  }

  private pruneRecentReadDedupe(now: number): void {
    for (const [key, entry] of this.recentReadDedupe) {
      if (now - entry.settledAtMs > READ_DUPLICATE_COALESCE_WINDOW_MS) this.recentReadDedupe.delete(key);
    }
  }

  private rememberRecentReadDedupe(key: string, completion: Completion, settledAtMs: number): void {
    this.recentReadDedupe.set(key, { completion, settledAtMs });
    if (this.recentReadDedupe.size <= MAX_RECENT_READ_DEDUPE_RESULTS) return;
    let oldestKey: string | undefined;
    let oldestAt = Number.POSITIVE_INFINITY;
    for (const [candidate, entry] of this.recentReadDedupe) {
      if (entry.settledAtMs < oldestAt) {
        oldestAt = entry.settledAtMs;
        oldestKey = candidate;
      }
    }
    if (oldestKey) this.recentReadDedupe.delete(oldestKey);
  }

  private awaitEphemeralRead(requestId: string, deadlineMs: number): Promise<Completion> {
    return new Promise<Completion>((resolve) => {
      this.resolvers.set(requestId, resolve);
      const entry = this.ephemeralReads.get(requestId);
      const remaining = deadlineMs - Date.now();
      if (remaining <= 0) {
        void this.settleAsTimeout(requestId);
        return;
      }
      const timer = setTimeout(() => {
        if (this.ephemeralReads.has(requestId)) void this.settleAsTimeout(requestId);
      }, remaining);
      if (entry) entry.timer = timer;
    });
  }

  private settleEphemeralRead(requestId: string, completion: Completion): EphemeralReadRequest | undefined {
    const entry = this.ephemeralReads.get(requestId);
    if (!entry) return undefined;
    this.ephemeralReads.delete(requestId);
    if (entry.timer !== undefined) clearTimeout(entry.timer);
    const resolve = this.resolvers.get(requestId);
    if (resolve) {
      this.resolvers.delete(requestId);
      resolve(completion);
    }
    return entry;
  }

  /** Wait for a settled completion or timeout classification. */
  private awaitCompletion(requestId: string, deadlineMs: number): Promise<Completion> {
    const existing = this.registry.completedFor(requestId);
    if (existing) return Promise.resolve(existing);
    return new Promise<Completion>((resolve) => {
      this.resolvers.set(requestId, resolve);
      const remaining = deadlineMs - Date.now();
      if (remaining <= 0) {
        void this.settleAsTimeout(requestId);
        return;
      }
      setTimeout(() => {
        if (this.resolvers.has(requestId)) void this.settleAsTimeout(requestId);
      }, remaining);
    });
  }

  private async settleAsTimeout(requestId: string): Promise<void> {
    const read = this.ephemeralReads.get(requestId);
    if (read) {
      const now = Date.now();
      const currentConn = this.isRequestFromCurrentConnection(requestId, read.sentAtMs);
      this.currentConnectionRequestIds.delete(requestId);
      const err = timeoutResult({
        requestId,
        workstationId: read.workstationId,
        atMs: now,
        opClass: "read",
      });
      const wasSent = read.state === "sent";
      this.settleEphemeralRead(requestId, { status: "error", error: err, servedAtMs: now });
      if (wasSent) {
        const cancel: CancelMessage = {
          protocol_version: RELAY_PROTOCOL_VERSION,
          kind: "cancel",
          workstation_id: read.workstationId,
          request_id: read.requestId,
          reason: "deadline exceeded",
        };
        this.sendToActiveLink(cancel);
      }
      if (currentConn) {
        await this.recordForwardedRequestOutcome("request_timeout");
      }
      return;
    }
    const entry = this.registry.get(requestId);
    if (!entry || entry.state === "settled") return;
    const currentConn = this.isRequestFromCurrentConnection(requestId, entry.sentAtMs);
    const wasSent = entry.state === "sent";
    const now = Date.now();
    const err = timeoutResult({
      requestId,
      workstationId: entry.workstationId,
      atMs: now,
      opClass: entry.opClass,
    });
    const settled = await this.persistSettlement(requestId, { status: "error", error: err, servedAtMs: now });
    // The normal in-memory deadline timer must propagate cancellation too.
    // Otherwise the Edge waiter is settled while Link/local HTTP work keeps
    // running until its own longer timeout and continues occupying runtime
    // generation in-flight capacity.
    if (wasSent) {
      const cancel: CancelMessage = {
        protocol_version: RELAY_PROTOCOL_VERSION,
        kind: "cancel",
        workstation_id: entry.workstationId,
        request_id: entry.requestId,
        reason: "deadline exceeded",
      };
      this.sendToActiveLink(cancel);
    }
    if (settled) {
      this.currentConnectionRequestIds.delete(requestId);
      if (currentConn) {
        await this.recordForwardedRequestOutcome("request_timeout");
      }
    }
  }

  /**
   * Persist a durable settlement and resolve its waiter. Returns true only when
   * the settlement was durably persisted and the waiter resolved.
   *
   * Durable ordering is recoverable: the completed row (and any idempotency
   * evidence) are written FIRST, and the pending row is deleted LAST. A crash
   * or write failure mid-sequence therefore never leaves a state with neither
   * pending nor completed (which would be an unrecoverable hole). On restart,
   * completed-wins: loadPending skips any pending row whose completed twin
   * exists and deletes the stale row best-effort. With a partial failure the
   * pending entry and resolver are retained (retryable state), so a retry
   * (revoke retry, alarm sweep, or a later forward's expired reconciliation)
   * can converge and no waiter hangs.
   */
  private async deletePrunedSettlements(
    pruned: Array<{ requestId: string; idempotencyKey?: string }>,
  ): Promise<void> {
    for (const row of pruned) {
      try {
        await this.state.storage.delete(PREFIX_COMPLETED + row.requestId);
        if (row.idempotencyKey !== undefined) {
          await this.state.storage.delete(PREFIX_IDEM + row.idempotencyKey);
        }
      } catch (persistErr) {
        this.logger.warn("completed.retention_prune_failed", {
          requestId: row.requestId,
          reason: persistErr instanceof Error ? persistErr.message : "storage_write_failed",
        });
      }
    }
  }

  /**
   * Durable settlement commit. The completed row and its idempotency evidence
   * are written in a single multi-key put (atomic in Durable Object storage),
   * so either both rows commit or neither does. The pending row is deleted
   * only after that commit succeeds, preserving completed-before-pending-delete.
   */
  private async commitSettlementRows(entry: PendingRequest, completion: Completion): Promise<void> {
    const completedKey = PREFIX_COMPLETED + entry.requestId;
    const completedRow = encodeCompletedRow(entry, completion);
    const idemRecord = idempotencyRecordFor(entry, completion.servedAtMs);
    if (idemRecord === undefined) {
      await this.state.storage.put(completedKey, completedRow);
    } else {
      await this.state.storage.put<unknown>({
        [completedKey]: completedRow,
        [PREFIX_IDEM + idemRecord.idempotencyKey]: idemRecord,
      });
    }
    await this.state.storage.delete(PREFIX_PENDING + entry.requestId);
  }

  private async persistSettlement(requestId: string, completion: Completion): Promise<boolean> {
    const candidate = this.registry.get(requestId);
    if (candidate && candidate.opClass === "read") {
      this.logger.warn("pending.read_rejected_from_durable_settlement", { requestId, op: candidate.op });
      this.activeDurableAdmissions.delete(requestId);
      this.registry.removeActive(requestId);
      const resolve = this.resolvers.get(requestId);
      if (resolve) {
        this.resolvers.delete(requestId);
        resolve(completion);
      }
      return true;
    }
    const entry = this.registry.get(requestId);
    if (!entry || entry.state === "settled") return false;
    const releaseIdempotency = releasesIdempotencyBinding(completion);
    const settlementEntry = releaseIdempotency
      ? { ...entry, idempotencyKey: undefined }
      : entry;

    // Persist durably FIRST (completed + idem evidence in one atomic commit,
    // then the pending delete). Only after every write succeeds do we settle
    // the in-memory entry and resolve the waiter. A failure leaves the pending
    // entry and resolver intact so a retry can converge; on restart the
    // completed twin wins and the stale pending row is cleaned up.
    try {
      await this.commitSettlementRows(settlementEntry, completion);
    } catch (persistErr) {
      this.logger.warn("pending.settlement_persist_failed", {
        requestId,
        op: entry.op,
        reason: persistErr instanceof Error ? persistErr.message : "storage_write_failed",
      });
      return false;
    }

    if (releaseIdempotency) entry.idempotencyKey = undefined;
    const settled = this.registry.settle(requestId, completion);
    this.activeDurableAdmissions.delete(requestId);
    if (settled) await this.deletePrunedSettlements(settled.pruned);
    const resolve = this.resolvers.get(requestId);
    if (resolve) {
      this.resolvers.delete(requestId);
      resolve(completion);
    }
    void this.armAlarm();
    return true;
  }

  /**
   * Close out a request that was evicted from the capacity-bound pending map
   * (its registry entry no longer exists, so settle() would no-op). Records the
   * completion + idempotency without re-occupying pending capacity, deletes the
   * durable pending:<id> key so the evicted request can never resurrect on
   * rehydrate, and resolves any waiter. Mirrors persistSettlement but takes the
   * explicit evicted entry.
   */
  private async persistEvictedSettlement(entry: PendingRequest, completion: Completion): Promise<boolean> {
    const requestId = entry.requestId;
    if (entry.opClass === "read") {
      this.logger.warn("pending.read_rejected_from_durable_eviction", { requestId, op: entry.op });
      const resolve = this.resolvers.get(requestId);
      if (resolve) {
        this.resolvers.delete(requestId);
        resolve(completion);
      }
      return true;
    }
    // Persist durably FIRST (completed + idem evidence in one atomic commit,
    // then the pending delete); on failure retain the evicted entry's
    // completion state so a retry can converge without dropping the waiter.
    try {
      await this.commitSettlementRows(entry, completion);
    } catch (persistErr) {
      this.logger.warn("pending.evicted_settlement_persist_failed", {
        requestId,
        op: entry.op,
        reason: persistErr instanceof Error ? persistErr.message : "storage_write_failed",
      });
      return false;
    }
    const pruned = this.registry.recordSettlement(entry, completion);
    this.activeDurableAdmissions.delete(requestId);
    await this.deletePrunedSettlements(pruned);
    const resolve = this.resolvers.get(requestId);
    if (resolve) {
      this.resolvers.delete(requestId);
      resolve(completion);
    }
    void this.armAlarm();
    return true;
  }

  // ---------------------------------------------------- ws lifecycle

  private readLinkAttachment(ws: WebSocket): LinkAttachment {
    try {
      const value = ws.deserializeAttachment() as Partial<LinkAttachment> | null;
      return {
        active: value?.active === true,
        registered: value?.registered === true,
        ...(typeof value?.bootId === "string" ? { bootId: value.bootId } : {}),
        ...(typeof value?.contractEpoch === "number" ? { contractEpoch: value.contractEpoch } : {}),
        ...(Array.isArray(value?.capabilities) ? { capabilities: value.capabilities.filter((entry): entry is string => typeof entry === "string") } : {}),
        ...(typeof value?.lastLivenessProbeAtMs === "number" && Number.isFinite(value.lastLivenessProbeAtMs)
          ? { lastLivenessProbeAtMs: value.lastLivenessProbeAtMs }
          : {}),
        ...(typeof value?.pendingLivenessProbeSentAtMs === "number" && Number.isFinite(value.pendingLivenessProbeSentAtMs)
          ? { pendingLivenessProbeSentAtMs: value.pendingLivenessProbeSentAtMs }
          : {}),
        ...(typeof value?.consecutiveRequestTimeouts === "number" && Number.isFinite(value.consecutiveRequestTimeouts)
          ? { consecutiveRequestTimeouts: value.consecutiveRequestTimeouts }
          : {}),
        ...(typeof value?.acceptedAtMs === "number" && Number.isFinite(value.acceptedAtMs)
          ? { acceptedAtMs: value.acceptedAtMs }
          : {}),
      };
    } catch {
      return { active: false, registered: false };
    }
  }

  private isActiveLink(ws: WebSocket): boolean {
    const attachment = this.readLinkAttachment(ws);
    return attachment.active && attachment.registered;
  }

  private activeLinkSocket(): WebSocket | undefined {
    for (const ws of this.state.getWebSockets("link")) {
      if (this.isActiveLink(ws)) return ws;
    }
    return undefined;
  }

  private syncLivenessStateFromSocket(ws: WebSocket | undefined): void {
    if (this.livenessHydrated || !ws) return;
    this.livenessHydrated = true;
    const attachment = this.readLinkAttachment(ws);
    if (attachment.lastLivenessProbeAtMs !== undefined) {
      this.lastLivenessProbeAtMs = attachment.lastLivenessProbeAtMs;
    }
    if (attachment.pendingLivenessProbeSentAtMs !== undefined) {
      this.pendingLivenessProbeSentAtMs = attachment.pendingLivenessProbeSentAtMs;
    }
    if (attachment.consecutiveRequestTimeouts !== undefined) {
      this.consecutiveRequestTimeouts = attachment.consecutiveRequestTimeouts;
    }
    if (attachment.acceptedAtMs !== undefined) {
      this.activeLinkAcceptedAtMs = attachment.acceptedAtMs;
    }
  }

  private persistLivenessAttachment(ws: WebSocket | undefined): void {
    if (!ws || typeof ws.serializeAttachment !== "function") return;
    const current = this.readLinkAttachment(ws);
    if (
      current.lastLivenessProbeAtMs === this.lastLivenessProbeAtMs &&
      current.pendingLivenessProbeSentAtMs === this.pendingLivenessProbeSentAtMs &&
      current.consecutiveRequestTimeouts === this.consecutiveRequestTimeouts &&
      current.acceptedAtMs === this.activeLinkAcceptedAtMs
    ) {
      return;
    }
    const next: LinkAttachment = {
      active: current.active,
      registered: current.registered,
      ...(current.bootId !== undefined ? { bootId: current.bootId } : {}),
      ...(current.contractEpoch !== undefined ? { contractEpoch: current.contractEpoch } : {}),
      ...(current.capabilities !== undefined ? { capabilities: current.capabilities } : {}),
      lastLivenessProbeAtMs: this.lastLivenessProbeAtMs,
      ...(this.pendingLivenessProbeSentAtMs !== undefined
        ? { pendingLivenessProbeSentAtMs: this.pendingLivenessProbeSentAtMs }
        : {}),
      consecutiveRequestTimeouts: this.consecutiveRequestTimeouts,
      ...(this.activeLinkAcceptedAtMs !== undefined
        ? { acceptedAtMs: this.activeLinkAcceptedAtMs }
        : {}),
    };
    try {
      ws.serializeAttachment(next);
    } catch {
      /* test fake sockets may omit or reject attachment writes */
    }
  }

  private async setRuntimeHealth(health: "ok" | "degraded", persist: boolean): Promise<boolean> {
    if (!this.session) return false;
    const previousHealth = this.session.runtimeStatus?.health;
    if (previousHealth === health) return false;
    this.session.runtimeStatus = {
      ...(this.session.runtimeStatus ?? {}),
      health,
    };
    if (persist) {
      try {
        await this.state.storage.put(KEY_SESSION, serializeSession(this.session));
      } catch (persistErr) {
        this.logger.warn("ws.health.session_persist_failed", {
          workstationId: this.session.workstationId,
          health,
          reason: persistErr instanceof Error ? persistErr.message : "storage_put_failed",
        });
      }
    }
    return true;
  }

  private isRequestFromCurrentConnection(requestId: string, sentAtMs: number | undefined): boolean {
    const activeSocket = this.activeLinkSocket();
    if (!activeSocket) return false;
    this.syncLivenessStateFromSocket(activeSocket);
    if (this.currentConnectionRequestIds.has(requestId)) return true;
    if (this.sameIsolateHelloRan) return false;
    if (this.activeLinkAcceptedAtMs !== undefined) {
      return sentAtMs !== undefined && sentAtMs >= this.activeLinkAcceptedAtMs;
    }
    return sentAtMs !== undefined;
  }

  private async recordForwardedRequestOutcome(
    outcome: "ok" | "request_timeout" | "other_error",
  ): Promise<void> {
    if (!this.session) return;
    const activeSocket = this.activeLinkSocket();
    this.syncLivenessStateFromSocket(activeSocket);
    const previousTimeouts = this.consecutiveRequestTimeouts;
    const previousPending = this.pendingLivenessProbeSentAtMs;
    if (outcome === "ok") {
      this.consecutiveRequestTimeouts = 0;
      this.pendingLivenessProbeSentAtMs = undefined;
      if (this.session.runtimeStatus?.health === "degraded") {
        await this.setRuntimeHealth("ok", true);
      }
    } else if (outcome === "request_timeout") {
      this.consecutiveRequestTimeouts += 1;
      if (this.consecutiveRequestTimeouts >= PASSIVE_TIMEOUT_DEGRADE_THRESHOLD) {
        await this.setRuntimeHealth("degraded", true);
      }
    } else {
      this.consecutiveRequestTimeouts = 0;
    }
    if (
      this.consecutiveRequestTimeouts !== previousTimeouts ||
      this.pendingLivenessProbeSentAtMs !== previousPending
    ) {
      this.persistLivenessAttachment(activeSocket);
    }
  }

  private sendToSocket(ws: WebSocket, message: RelayMessage): boolean {
    const encoded = encodeWire(message, this.limits.maxFrameBytes);
    if (!encoded.ok) {
      this.logger.warn("ws.send.encode_failed", { reason: encoded.reason });
      return false;
    }
    try {
      ws.send(encoded.text);
      return true;
    } catch {
      this.logger.warn("ws.send.failed", { workstationId: this.session?.workstationId });
      return false;
    }
  }

  /** Send to the one active link only. Returns true if at least one socket
   *  received the message. */
  private sendToActiveLink(message: RelayMessage): boolean {
    for (const ws of this.state.getWebSockets("link")) {
      if (!this.isActiveLink(ws)) continue;
      return this.sendToSocket(ws, message);
    }
    return false;
  }

  private dedupeCapabilityUnsupportedResponse(opts: {
    requestId: string;
    workstationId: string;
    op: string;
    requiredCapability: string;
  }): Response {
    return this.json(
      {
        status: "error",
        error: errorResult("dedupe_capability_unsupported", {
          requestId: opts.requestId,
          workstationId: opts.workstationId,
          atMs: Date.now(),
          retryable: false,
          delivery_state: "not_delivered",
          message: `active workstation link does not advertise ${opts.requiredCapability}; refusing ${opts.op} with client_request_id without sending`,
          details: {
            operation: opts.op,
            required_capability: opts.requiredCapability,
          },
        }),
      },
      412,
    );
  }

  private runtimeContractUpgradeRequiredResponse(opts: {
    requestId: string;
    workstationId: string;
    op: string;
    activeContractEpoch: number;
    requiredContractEpoch: number;
    unsupportedParams: readonly string[];
  }): Response {
    return this.json(
      {
        status: "error",
        error: {
          ok: false,
          code: "runtime_contract_upgrade_required",
          retryable: false,
          delivery_state: "not_delivered",
          requestId: opts.requestId,
          workstationId: opts.workstationId,
          atMs: Date.now(),
          message: `active workstation link uses runtime contract epoch ${opts.activeContractEpoch}, which does not support ${opts.op} parameter(s) ${opts.unsupportedParams.join(", ")}; upgrade workstation runtime to contract epoch ${opts.requiredContractEpoch} or retry without those parameters`,
          details: {
            operation: opts.op,
            active_contract_epoch: opts.activeContractEpoch,
            required_contract_epoch: opts.requiredContractEpoch,
            unsupported_params: [...opts.unsupportedParams],
          },
        },
      },
      412,
    );
  }

  /**
   * Shape and send a tool_request against the socket that actually carries
   * it (#1119 round 3). `buildWire` reads the recipient socket's own
   * verified hello (contract epoch, capabilities), checks the per-tool dedupe
   * capability gate for keyed writes, and recomputes the remaining budget at
   * this instant; a non-ok result means nothing may leave — no frame shaped
   * for a stale peer, no keyed write to an incapable peer, and no fabricated
   * timeout. Distinguishes "no active socket" (a reconnect race) from a
   * present-but-unusable one and from a frame that cannot be encoded within
   * the wire budget.
   */
  private sendToolRequestToActiveLink(
    buildWire: (ws: WebSocket) => BuildWireResult,
  ): SendToolRequestResult {
    for (const ws of this.state.getWebSockets("link")) {
      if (!this.isActiveLink(ws)) continue;
      const built = buildWire(ws);
      if (!built.ok) {
        if (built.reason === "unavailable") continue;
        if (built.reason === "dedupe_capability_unsupported") {
          return {
            sent: false,
            reason: "dedupe_capability_unsupported",
            requiredCapability: built.requiredCapability,
          };
        }
        if (built.reason === "runtime_contract_upgrade_required") {
          return {
            sent: false,
            reason: "runtime_contract_upgrade_required",
            activeContractEpoch: built.activeContractEpoch,
            requiredContractEpoch: built.requiredContractEpoch,
            unsupportedParams: built.unsupportedParams,
          };
        }
        return { sent: false, reason: built.reason };
      }
      // The exact frame for this recipient — including any epoch-specific
      // params stringification — must fit the wire budget; an oversize frame
      // is a payload error, never a reconnect race.
      const encoded = encodeWire(built.wire, this.limits.maxFrameBytes);
      if (!encoded.ok) return { sent: false, reason: "oversize" };
      // Re-read the attachment immediately before the bytes leave: a
      // supersede that landed between build and send invalidates the frame.
      if (!this.isActiveLink(ws)) return { sent: false, reason: "unavailable" };
      try {
        ws.send(encoded.text);
        return { sent: true };
      } catch {
        this.logger.warn("ws.send.failed", { workstationId: this.session?.workstationId });
        return { sent: false, reason: "unavailable" };
      }
    }
    return { sent: false, reason: "unavailable" };
  }


  async webSocketMessage(ws: WebSocket, message: string | ArrayBuffer): Promise<void> {
    await this.ensureInit();
    // Defense in depth: a revoked DO rejects every frame (including heartbeat
    // and tool_result) so a stolen link cannot mutate session or settle requests.
    if (this.revoked) {
      try { ws.close(REVOKED_CLOSE_CODE, "device revoked"); } catch { /* already closed */ }
      return;
    }
    const raw = typeof message === "string" ? message : new TextDecoder().decode(message);
    const decoded = decodeWire(raw);
    if (!decoded.ok) {
      // Pre-hello: close the socket with a protocol error. No wire "error" kind.
      if (!this.isActiveLink(ws)) {
        try { ws.close(1008, "close_rejected"); } catch { /* already closed */ }
        return;
      }
      this.logger.warn("ws.frame.invalid", { code: decoded.code, workstationId: this.session?.workstationId });
      try { ws.close(1008, "close_rejected"); } catch { /* already closed */ }
      return;
    }
    const msg = decoded.message;

    // Pre-hello: only "hello" is accepted.
    if (!this.isActiveLink(ws) && msg.kind !== "hello") {
      try { ws.close(1008, "close_rejected"); } catch { /* already closed */ }
      return;
    }

    // Post-hello: validate against allowed link→edge kinds.
    if (msg.kind !== "hello" && !POST_HELLO_KINDS.has(msg.kind)) {
      this.logger.warn("ws.kind.unexpected", { kind: msg.kind, workstationId: this.session?.workstationId });
      try { ws.close(1008, "close_rejected"); } catch { /* already closed */ }
      return;
    }

    switch (msg.kind) {
      case "hello":
        await this.handleHello(msg, ws);
        break;
      case "heartbeat":
        await this.handleHeartbeat(msg, ws);
        break;
      case "status":
        await this.handleLinkStatus(msg, ws);
        break;
      case "tool_result":
        await this.handleToolResult(msg);
        break;
      case "tool_error":
        await this.handleToolError(msg);
        break;
      case "cancel_ack":
        await this.handleCancelAck(msg);
        break;
    }
  }

  private async handleHello(hello: HelloMessage, ws: WebSocket): Promise<void> {
    // Defense in depth: the Worker upgrade already returns 401 from the registry
    // check, but a revoked DO must never accept a hello either.
    if (this.revoked) {
      try { ws.close(REVOKED_CLOSE_CODE, "device revoked"); } catch { /* already closed */ }
      return;
    }
    const expected = this.workstationId();
    if (hello.workstation_id !== expected) {
      this.logger.warn("ws.hello.mismatch", { workstationId: expected, claimedId: hello.workstation_id });
      try { ws.close(1008, "close_rejected"); } catch { /* already closed */ }
      return;
    }

    if (!isCompatibleRuntimeContract(hello.runtime?.contract_epoch, hello.runtime?.contract_hash)) {
      const ack: HelloAckMessage = {
        protocol_version: RELAY_PROTOCOL_VERSION,
        kind: "hello_ack",
        workstation_id: expected,
        ok: false,
        code: "contract_mismatch",
        message: `edge requires runtime contract epoch ${RUNTIME_EXECUTION_CONTRACT.contract_epoch} or a compatible baseline (${COMPATIBLE_RUNTIME_CONTRACTS.map((contract) => contract.contract_epoch).join("/")})`,
      };
      this.sendToSocket(ws, ack);
      this.logger.warn("ws.hello.contract_mismatch", {
        workstationId: expected,
        claimedEpoch: hello.runtime?.contract_epoch,
        claimedHash: hello.runtime?.contract_hash,
      });
      try { ws.close(1008, "contract mismatch"); } catch { /* already closed */ }
      return;
    }

    const now = Date.now();
    this.livenessHydrated = true;
    this.lastLivenessProbeAtMs = now;
    this.pendingLivenessProbeSentAtMs = now;
    this.consecutiveRequestTimeouts = 0;
    this.activeLinkAcceptedAtMs = now;
    this.sameIsolateHelloRan = true;
    this.currentConnectionRequestIds.clear();
    this.inFlightReadDedupe.clear();
    this.recentReadDedupe.clear();

    // Exactly one active link per workstation.
    ws.serializeAttachment({
      active: true,
      registered: true,
      bootId: hello.boot_id,
      // The contract facts this exact connection validated. They travel with
      // the socket so a later reconnect of a different runtime generation can
      // never inherit them.
      ...(typeof hello.runtime?.contract_epoch === "number" ? { contractEpoch: hello.runtime.contract_epoch } : {}),
      ...(Array.isArray(hello.capabilities) ? { capabilities: [...hello.capabilities] } : {}),
      lastLivenessProbeAtMs: now,
      pendingLivenessProbeSentAtMs: now,
      consecutiveRequestTimeouts: 0,
      acceptedAtMs: now,
    } satisfies LinkAttachment);
    for (const other of this.state.getWebSockets("link")) {
      if (other === ws) continue;
      other.serializeAttachment({ ...this.readLinkAttachment(other), active: false });
      try { other.close(4409, "superseded by newer workstation link"); } catch { /* already closed */ }
    }
    this.notifyLinkAvailable();

    const previousDisconnectedAtMs = this.session?.disconnectedAtMs;
    const previousLastRecoveredAtMs = this.session?.lastRecoveredAtMs;
    const previousLastReconnectDurationMs = this.session?.lastReconnectDurationMs;
    const previousReconnectCount = this.session?.reconnectCount ?? 0;
    this.session = sessionFromClaims({
      workstationId: hello.workstation_id,
      linkVersion: hello.link_version,
      bootId: hello.boot_id,
      protocolVersion: String(RELAY_PROTOCOL_VERSION),
      connectedAtMs: hello.connected_at_ms ?? now,
      runtimeVersion: hello.runtime?.runtime_version,
      runtimeCommit: hello.runtime?.runtime_commit ?? undefined,
      runtimeGeneration: hello.runtime?.runtime_generation ?? undefined,
      herdProtocolVersion: hello.runtime?.herdr_protocol ?? undefined,
      contractHash: hello.runtime?.contract_hash ?? undefined,
      contractEpoch: hello.runtime?.contract_epoch ?? undefined,
      capabilities: hello.capabilities,
    });
    if (previousLastRecoveredAtMs !== undefined) {
      this.session.lastRecoveredAtMs = previousLastRecoveredAtMs;
    }
    if (previousLastReconnectDurationMs !== undefined) {
      this.session.lastReconnectDurationMs = previousLastReconnectDurationMs;
    }
    if (previousReconnectCount > 0) {
      this.session.reconnectCount = previousReconnectCount;
    }
    if (previousDisconnectedAtMs !== undefined && previousDisconnectedAtMs <= now) {
      this.session.lastRecoveredAtMs = now;
      this.session.lastReconnectDurationMs = now - previousDisconnectedAtMs;
      this.session.reconnectCount = previousReconnectCount + 1;
    }
    await this.state.storage.put(KEY_SESSION, serializeSession(this.session));
    this.lastSeenPersistedAtMs = now;

    const resume = this.registry.resumeSummaries(now).map((p) => ({
      request_id: p.requestId,
      operation: p.op,
      state: p.state as "queued" | "sent" | "settled",
      deadline_ms: p.deadlineMs,
    }));

    const ack: HelloAckMessage = {
      protocol_version: RELAY_PROTOCOL_VERSION,
      kind: "hello_ack",
      workstation_id: expected,
      ok: true,
      server_version: this.env.EDGE_VERSION ?? "0.1.0-dev",
      reconnect: resume.length > 0,
      resume,
      completed: [],
    };
    this.sendToSocket(ws, ack);
    const healthQuery: StatusMessage = {
      protocol_version: RELAY_PROTOCOL_VERSION,
      kind: "status",
      workstation_id: expected,
      query: true,
      sent_at_ms: now,
    };
    this.sendToSocket(ws, healthQuery);
    this.logger.info("ws.hello.accepted", {
      workstationId: hello.workstation_id,
      linkVersion: hello.link_version,
      bootId: hello.boot_id,
      reconnectDurationMs: this.session.lastReconnectDurationMs,
      reconnectCount: this.session.reconnectCount ?? 0,
    });
  }

  private async handleHeartbeat(msg: HeartbeatMessage, ws: WebSocket): Promise<void> {
    const now = Date.now();
    this.syncLivenessStateFromSocket(ws);
    let runtimeChanged = false;
    let healthChanged = false;
    let persisted = false;
    let statusReplied = false;
    if (this.session) {
      this.session.lastSeenAtMs = now;
      runtimeChanged = applyRuntimeStatusGlimpse(this.session, msg.runtime);
      if (
        this.pendingLivenessProbeSentAtMs !== undefined &&
        now - this.pendingLivenessProbeSentAtMs >= LIVENESS_PROBE_TIMEOUT_MS
      ) {
        healthChanged = await this.setRuntimeHealth("degraded", false);
        this.pendingLivenessProbeSentAtMs = undefined;
      }
      const probeDue =
        this.pendingLivenessProbeSentAtMs === undefined &&
        now - this.lastLivenessProbeAtMs >= LIVENESS_PROBE_INTERVAL_MS;
      if (runtimeChanged || healthChanged || now - this.lastSeenPersistedAtMs >= HEARTBEAT_PERSIST_THROTTLE_MS) {
        this.lastSeenPersistedAtMs = now;
        await this.state.storage.put(KEY_SESSION, serializeSession(this.session));
        persisted = true;
      }
      if (probeDue) {
        this.lastLivenessProbeAtMs = now;
        this.pendingLivenessProbeSentAtMs = now;
        this.lastEdgeStatusReplyAtMs = now;
        statusReplied = true;
        const probe: StatusMessage = {
          protocol_version: RELAY_PROTOCOL_VERSION,
          kind: "status",
          workstation_id: this.workstationId(),
          query: true,
          sent_at_ms: now,
        };
        this.sendToSocket(ws, probe);
      } else if (runtimeChanged || now - this.lastEdgeStatusReplyAtMs >= EDGE_STATUS_REPLY_INTERVAL_MS) {
        this.lastEdgeStatusReplyAtMs = now;
        statusReplied = true;
        const edgeSeen: StatusMessage = {
          protocol_version: RELAY_PROTOCOL_VERSION,
          kind: "status",
          workstation_id: this.workstationId(),
          healthy: true,
          sent_at_ms: now,
        };
        this.sendToSocket(ws, edgeSeen);
      }
      this.persistLivenessAttachment(ws);
    }
    if (runtimeChanged || healthChanged || persisted || statusReplied) {
      this.logger.info("ws.heartbeat", {
        workstationId: this.session?.workstationId,
        bootId: msg.boot_id,
        runtimeChanged,
        healthChanged,
        persisted,
        statusReplied,
      });
    }
  }

  private async handleLinkStatus(msg: StatusMessage, ws: WebSocket): Promise<void> {
    if (!this.session) return;
    this.syncLivenessStateFromSocket(ws);
    this.pendingLivenessProbeSentAtMs = undefined;
    const previous = this.session.runtimeStatus;
    const previousRuntimeVersion = previous?.runtimeVersion;
    const previousRuntimeGeneration = previous?.runtimeGeneration;
    const previousHerdProtocolVersion = previous?.herdProtocolVersion;
    const previousHealth = previous?.health;
    const nextHealth: "ok" | "degraded" | undefined =
      msg.healthy === false ? "degraded" : msg.healthy === true ? "ok" : previousHealth;
    if (nextHealth === "ok") {
      this.consecutiveRequestTimeouts = 0;
    }
    this.persistLivenessAttachment(ws);
    // Workstation status report: update runtime info from the link.
    const nextRuntimeStatus = {
      ...(previous ?? {}),
      ...(msg.runtime
        ? {
            runtimeVersion: msg.runtime.runtime_version ?? undefined,
            runtimeGeneration: msg.runtime.runtime_generation ?? undefined,
            herdProtocolVersion: msg.runtime.herdr_protocol ?? undefined,
          }
        : {}),
      ...(msg.runtime_generation !== undefined
        ? {
            runtimeGeneration: msg.runtime_generation ?? undefined,
          }
        : {}),
      ...(nextHealth !== undefined ? { health: nextHealth } : {}),
    };
    if (
      nextRuntimeStatus.runtimeVersion !== undefined ||
      nextRuntimeStatus.runtimeGeneration !== undefined ||
      nextRuntimeStatus.herdProtocolVersion !== undefined ||
      nextRuntimeStatus.health !== undefined
    ) {
      this.session.runtimeStatus = nextRuntimeStatus;
    }
    const current = this.session.runtimeStatus;
    const runtimeChanged =
      previousRuntimeVersion !== current?.runtimeVersion ||
      previousRuntimeGeneration !== current?.runtimeGeneration ||
      previousHerdProtocolVersion !== current?.herdProtocolVersion ||
      previousHealth !== current?.health;
    if (runtimeChanged) {
      await this.state.storage.put(KEY_SESSION, serializeSession(this.session));
    }
    this.logger.info("ws.status", {
      workstationId: this.session.workstationId,
      healthy: msg.healthy,
      runtimeGeneration: msg.runtime_generation,
    });
  }

  private async handleToolResult(msg: ToolResultMessage): Promise<void> {
    const requestId = msg.request_id;
    const read = this.ephemeralReads.get(requestId);
    if (read) {
      this.currentConnectionRequestIds.delete(requestId);
      const completion: Completion = {
        status: "ok",
        result: msg.result ?? null,
        servedAtMs: msg.served_at_ms,
        runtimeGeneration: msg.runtime_generation ?? undefined,
      };
      this.settleEphemeralRead(requestId, completion);
      await this.recordForwardedRequestOutcome("ok");
      this.logger.info("ws.tool_result.read_settled", {
        requestId,
        workstationId: read.workstationId,
        op: read.op,
      });
      return;
    }
    const entry = this.registry.get(requestId);
    if (!entry) {
      this.logger.warn("ws.tool_result.orphan", { requestId });
      return;
    }
    const completion: Completion = {
      status: "ok",
      result: msg.result ?? null,
      servedAtMs: msg.served_at_ms,
      runtimeGeneration: msg.runtime_generation ?? undefined,
    };
    const settled = await this.persistSettlement(requestId, completion);
    if (settled) {
      this.currentConnectionRequestIds.delete(requestId);
      await this.recordForwardedRequestOutcome("ok");
    }
    this.logger.info("ws.tool_result.settled", {
      requestId,
      workstationId: entry.workstationId,
      op: entry.op,
    });
  }

  private async handleToolError(msg: ToolErrorMessage): Promise<void> {
    const requestId = msg.request_id;
    const mappedCode = mapLinkErrorCode(msg.code);
    const read = this.ephemeralReads.get(requestId);
    if (read) {
      const currentConn = this.isRequestFromCurrentConnection(requestId, read.sentAtMs);
      this.currentConnectionRequestIds.delete(requestId);
      const err: RelayErrorResult = {
        ok: false,
        code: mappedCode,
        retryable: msg.retryable,
        message: msg.message,
        details: msg.details,
        delivery_state: msg.delivery_state,
        requestId,
        workstationId: read.workstationId,
        atMs: msg.served_at_ms ?? Date.now(),
      };
      this.settleEphemeralRead(requestId, { status: "error", error: err, servedAtMs: Date.now() });
      if (mappedCode !== "request_timeout" || currentConn) {
        await this.recordForwardedRequestOutcome(
          mappedCode === "request_timeout" ? "request_timeout" : "other_error",
        );
      }
      this.logger.info("ws.tool_error.read_settled", {
        requestId,
        code: msg.code,
        retryable: msg.retryable,
        deliveryState: msg.delivery_state,
      });
      return;
    }
    const entry = this.registry.get(requestId);
    if (!entry || entry.state === "settled") {
      this.logger.warn("ws.tool_error.orphan_or_stale", { requestId });
      return;
    }
    const currentConn = this.isRequestFromCurrentConnection(requestId, entry.sentAtMs);
    const err: RelayErrorResult = {
      ok: false,
      code: mappedCode,
      retryable: msg.retryable,
      message: msg.message,
      details: msg.details,
      delivery_state: msg.delivery_state,
      requestId,
      workstationId: entry.workstationId,
      atMs: msg.served_at_ms ?? Date.now(),
    };
    const settled = await this.persistSettlement(requestId, { status: "error", error: err, servedAtMs: Date.now() });
    if (settled) {
      this.currentConnectionRequestIds.delete(requestId);
      if (mappedCode !== "request_timeout" || currentConn) {
        await this.recordForwardedRequestOutcome(
          mappedCode === "request_timeout" ? "request_timeout" : "other_error",
        );
      }
    }
    this.logger.info("ws.tool_error.settled", {
      requestId,
      code: msg.code,
      retryable: msg.retryable,
      deliveryState: msg.delivery_state,
    });
  }

  private async handleCancelAck(msg: CancelAckMessage): Promise<void> {
    this.logger.info("ws.cancel_ack", {
      requestId: msg.request_id,
      accepted: msg.accepted,
      cancelledAtMs: msg.cancelled_at_ms,
    });
    // Cancel acknowledged — the link handled it. The alarm will settle
    // the timeout; no explicit settlement needed here.
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string, wasClean: boolean): Promise<void> {
    await this.ensureInit();
    // With compatibility dates before 2026-04-07, Cloudflare Hibernation
    // WebSockets require the handler to reciprocate the peer Close frame.
    // Calling close() is also safe on newer dates where the runtime auto-replies.
    try { ws.close(code, reason); } catch { /* already closed */ }
    if (!this.isActiveLink(ws)) {
      this.logger.info("ws.close.inactive", { code });
      return;
    }
    await this.handleLinkGone("ws.close", { code });
  }

  async webSocketError(ws: WebSocket, error: unknown): Promise<void> {
    await this.ensureInit();
    if (!this.isActiveLink(ws)) {
      this.logger.info("ws.error.inactive", {});
      return;
    }
    await this.handleLinkGone("ws.error", {});
  }

  /** Unified drop path: mark offline, classify in-flight, resolve caches. */
  private async handleLinkGone(event: string, fields: Record<string, unknown>): Promise<void> {
    const now = Date.now();
    this.livenessHydrated = false;
    this.lastLivenessProbeAtMs = 0;
    this.pendingLivenessProbeSentAtMs = undefined;
    this.consecutiveRequestTimeouts = 0;
    this.activeLinkAcceptedAtMs = undefined;
    this.sameIsolateHelloRan = false;
    this.currentConnectionRequestIds.clear();
    // Settle ephemeral reads before any Durable Storage write. Under a
    // rows_written quota breach, session/mutation persistence may throw;
    // known reads must still resolve with zero request-ledger writes.
    let ephemeralSettled = 0;
    for (const read of [...this.ephemeralReads.values()]) {
      const classification = classifyAmbiguousDelivery(read.state, "read");
      const err: RelayErrorResult = {
        ok: false,
        code: classification.code,
        retryable: classification.retryable,
        message: classification.retryable
          ? "connection lost before a confirmed read result; safe to retry"
          : "connection lost; delivery outcome unknown",
        requestId: read.requestId,
        workstationId: read.workstationId,
        atMs: now,
      };
      this.settleEphemeralRead(read.requestId, { status: "error", error: err, servedAtMs: now });
      ephemeralSettled += 1;
    }
    if (this.session && this.session.status !== "offline") {
      this.session.status = "offline";
      this.session.disconnectedAtMs = now;
      try {
        await this.state.storage.put(KEY_SESSION, serializeSession(this.session));
      } catch (persistErr) {
        this.logger.warn("ws.link_gone.session_persist_failed", {
          workstationId: this.session.workstationId,
          reason: persistErr instanceof Error ? persistErr.message : "storage_put_failed",
        });
      }
    }
    const classifications = this.registry.classifyAllOnClose(now);
    for (const [requestId, err] of classifications) {
      await this.persistSettlement(requestId, { status: "error", error: err, servedAtMs: now });
    }
    this.logger.warn(event, {
      workstationId: this.session?.workstationId,
      pendingSettled: classifications.size,
      ephemeralSettled,
      ...fields,
    });
  }

  // --------------------------------------------------------------- alarm

  async alarm(): Promise<void> {
    await this.ensureInit();
    const now = Date.now();
    for (const entry of this.registry.expired(now)) {
      await this.settleAsTimeout(entry.requestId);
    }
    for (const requestId of this.registry.completedExpired(now)) {
      // The idempotency index owns the scoped ledger key; the raw caller key
      // is never a storage key in the current format.
      const idemKey = this.registry.idempotencyKeyFor(requestId);
      this.registry.dropCompleted(requestId, idemKey);
      await this.state.storage.delete(PREFIX_COMPLETED + requestId);
      if (idemKey !== undefined) await this.state.storage.delete(PREFIX_IDEM + idemKey);
    }
    await this.armAlarm();
  }

  /** Keep the next exact deadline / coalesced completion cleanup armed. */
  private async armAlarm(): Promise<void> {
    const pendingAt = this.registry.nextDeadlineMs();
    const completedExpiryAt = this.registry.completedExpiryAtMs();
    const cleanupAt = completedExpiryAt === undefined
      ? undefined
      : Math.ceil(completedExpiryAt / COMPLETED_CLEANUP_ALARM_GRANULARITY_MS)
        * COMPLETED_CLEANUP_ALARM_GRANULARITY_MS;
    let next: number | undefined;
    if (pendingAt !== undefined && cleanupAt !== undefined) next = Math.min(pendingAt, cleanupAt);
    else next = pendingAt ?? cleanupAt;

    // Storage alarm operations are input-gated. Reconcile to the actual next
    // work item in both directions: after a request settles, leaving its old
    // (earlier) deadline armed would create a billable no-op alarm invocation.
    const current = await this.state.storage.getAlarm();
    if (next === undefined) {
      if (current !== null) await this.state.storage.deleteAlarm();
      return;
    }
    if (current !== next) {
      await this.state.storage.setAlarm(next);
    }
  }
}