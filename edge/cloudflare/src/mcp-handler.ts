/** Stateless MCP/JSON-RPC handler used by both development and production Edge. */

import { PUBLIC_CONTRACT, resolvePublicContract } from "./contracts/public.js";
import { RUNTIME_EXECUTION_CONTRACT } from "./contracts/runtime.js";
import { MCP_SERVER_VERSION } from "./version.js";
import { relayErrorRequiresHuman, type RelayErrorResult } from "./errors.js";
import {
  classifyRequestOp,
  MAX_REQUEST_TIMEOUT_MS,
  REQUEST_SETTLEMENT_GRACE_MS,
  type EdgeLimits,
  type OpClass,
} from "./limits.js";
import { checkArgsBudget } from "./payload.js";
import { newRequestId } from "./pending.js";
import type { DeviceRouteResult } from "./device-directory.js";
import { extractDeviceIdFromArgs } from "./device-refs.js";
import { normalizeDeviceId } from "./device-model.js";
import { sha256Hex } from "./device-crypto.js";
import type { InternalForwardRequest, ReplayBinding } from "./workstation-do.js";
import { discoverFleetControlMethods, invalidFleetControlParam, isFleetControlMethod, type FleetControlMethod } from "./fleet-control.js";
import {
  isChatgptOAuthClientId,
  isOpenAiMcpUserAgent,
} from "./mcp-chatgpt-transport.js";
import { callToolResult, normalizeSuccessfulToolResult } from "./mcp-result.js";
import { isPageScopedLocalMethod } from "./page-scoped-methods.js";
import { applyTextReplacements, parseJsonRootObject, type JsonObjectMember } from "./json-text.js";

export const MCP_SERVER_NAME = "herdr-mcp";
export const MCP_LEGACY_PROTOCOL = "2025-11-25";
const HERDR_SERVER_INSTRUCTIONS =
  "Herdr connects this conversation to the user's enrolled workstations and keeps each request scoped to the selected device and project.";
/** ChatGPT/OpenAI connector probe version; advertised on discover only. */
export const OPENAI_PROBE_PROTOCOL = "2026-07-28" as const;
export const MCP_SUPPORTED_PROTOCOLS = [
  MCP_LEGACY_PROTOCOL,
  "2025-06-18",
  "2025-03-26",
  "2024-11-05",
  "2024-10-07",
] as const;

function stableDedupeValue(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(stableDedupeValue);
  if (value === null || typeof value !== "object") return value;
  const source = value as Record<string, unknown>;
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(source).sort()) out[key] = stableDedupeValue(source[key]);
  return out;
}

/**
 * Published `herdr_call` input schema is `{method, params}` plus the Edge
 * `device` routing selector. `idempotency_key` is a deliberate Edge relay-level
 * idempotency field: it is consumed by the Edge/WorkstationDO replay ledger
 * (scoped to the authenticated principal, routed device and connector grant
 * generation) and is not part of the runtime call schema. Every other
 * top-level argument is unknown and rejected rather than forwarded blindly.
 */
const HERDR_CALL_TOP_LEVEL_ARGS: ReadonlySet<string> = new Set([
  "method",
  "params",
  "device",
  "idempotency_key",
  // #1094: durable write dedupe key. Opaque to the Edge (forwarded to the
  // runtime untouched); accepting it here lets P0-a first-class write tools
  // also flow through the generic herdr_call surface without a whitelist
  // rejection.
  "client_request_id",
]);

/**
 * Bounded, control-character-free relay idempotency key.
 *
 * The 128 bound mirrors `MAX_IDEMPOTENCY_KEY_LEN` in
 * crates/herdr-relay/src/validation.rs, which the Link applies to the wire
 * `tool_request.idempotency_key` field (`1..=128` relay identifier grammar, so
 * no whitespace or control characters either). A key over that bound, wrapped
 * in whitespace, or carrying control characters was already forwarded as that
 * frame field and rejected there as `invalid_id`; the Edge now reports the same
 * shapes earlier and explicitly. The empty string is the only newly rejected
 * shape: it used to be omitted from the frame field and forwarded unvalidated
 * in `arguments`. Keys the Edge still accepts are unchanged.
 */
const MAX_RELAY_IDEMPOTENCY_KEY_LEN = 128;

function validRelayIdempotencyKey(value: unknown): value is string {
  return typeof value === "string"
    && value.length > 0
    && value.length <= MAX_RELAY_IDEMPOTENCY_KEY_LEN
    && value === value.trim()
    && !/[\u0000-\u001f\u007f]/.test(value);
}

/** Inner `params` object of a `herdr_call`, whether serialized or already an object. */
function herdrCallInnerParams(args: Record<string, unknown>): unknown {
  const raw = args.params;
  if (typeof raw !== "string") return raw ?? {};
  const trimmed = raw.trim();
  if (trimmed.length === 0) return {};
  try {
    return JSON.parse(trimmed) as unknown;
  } catch {
    // Malformed params are rejected by normal validation; keep the raw text so
    // the binding still distinguishes two different malformed payloads.
    return { __raw: raw };
  }
}

/**
 * Page Assist endpoint a page-scoped `herdr_call` requires. Returns the empty
 * string when the method is page-scoped but names no endpoint, which can never
 * match a real grant and therefore fails the replay gate closed.
 */
function pageScopedEndpointRefOf(args: Record<string, unknown>): string | undefined {
  if (!isPageScopedLocalMethod(args.method)) return undefined;
  const params = herdrCallInnerParams(args);
  const ref = isRecord(params) ? params.endpoint_ref : undefined;
  return typeof ref === "string" ? ref : "";
}

/**
 * Canonical payload binding for relay idempotency. The identity (principal,
 * routed device, grant generation, caller key) is owned by the WorkstationDO;
 * this hash additionally binds it to the exact inner method, canonical args and
 * Page Assist endpoint, so a key reused for a different request can never
 * return the earlier completion.
 */
async function replayRequestHash(op: string, runtimeArgs: Record<string, unknown>): Promise<string> {
  const canonical = op === "herdr_call"
    ? {
        op,
        method: typeof runtimeArgs.method === "string" ? runtimeArgs.method : null,
        params: stableDedupeValue(herdrCallInnerParams(runtimeArgs)),
        endpoint_ref: pageScopedEndpointRefOf(runtimeArgs) ?? null,
      }
    : {
        op,
        args: stableDedupeValue(plainRelayArgs(runtimeArgs)),
      };
  return sha256Hex(JSON.stringify(canonical));
}

/** Top-level args with the relay idempotency key removed. */
function plainRelayArgs(args: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(args)) {
    if (key === "idempotency_key") continue;
    out[key] = args[key];
  }
  return out;
}

async function resourcePrincipalRef(client?: McpClientContext): Promise<string> {
  const identity = client?.connectorId
    ? `connector:${client.connectorId}`
    : client?.oauthClientId
      ? `oauth_client:${client.oauthClientId}`
      : client?.authSource
        ? `auth:${client.authSource}`
        : "anonymous";
  return `principal:${await sha256Hex(identity)}`;
}

export type JsonRpcId = string | number | null;

export interface McpRequest {
  jsonrpc?: unknown;
  id?: unknown;
  method?: unknown;
  params?: unknown;
}

export interface McpResponse {
  status: number;
  body: Record<string, unknown> | null;
}

export interface WebChatControlGrant {
  device_id: string;
  endpoint_ref: string;
  provider: string;
  account_ref: string;
}

export interface PageAssistGrant {
  device_id: string;
  endpoint_ref: string;
}

export interface McpClientContext {
  userAgent?: string | null;
  oauthClientId?: string | null;
  connectorId?: string | null;
  /** Display identity only. Never used as a grant principal. */
  platformAccount?: string | null;
  grantGeneration?: number | null;
  authSource?: "dev_bearer" | "static_bearer" | "oauth_jwt" | "oauth_edge" | "device_credential" | "legacy_secret" | null;
  webchatControlGrants?: readonly WebChatControlGrant[];
  pageAssistGrants?: readonly PageAssistGrant[];
  /** Bound device_id for an automation principal; forces routing to that device. */
  automationDeviceId?: string | null;
  /** True only when the authenticated MCP principal may perform fleet-admin mutations. */
  fleetAdmin?: boolean;
}

export interface McpDeps {
  edgeEnv?: string;
  /** Raw CROSS_DEVICE_GRANT_ENABLED switch value; only exact "true" enables grants. */
  crossDeviceGrantEnabled?: string;
  limits: EdgeLimits;
  forward(stub: unknown, body: string): Promise<Response>;
  getStub(workstationId: string): unknown;
  listDevices?(): Promise<unknown>;
  createPairing?(input: { ttl_seconds?: number; name?: string }): Promise<
    | { ok: true; pairing_id: string; code: string; expires_at_ms: number; pairing_address: string; worker_origin?: string }
    | { ok: false; code: string; status?: number }
  >;
  revokeDevice?(deviceId: string): Promise<
    | { ok: true; device_id: string; revoked_at_ms: number }
    | { ok: false; code: string; retryable?: boolean; status?: number }
  >;
  approveConnector?(input: { request_id: string; code: string }): Promise<
    | { ok: true; client_id: string; approved_at_ms: number | null }
    | { ok: false; code: string }
  >;
  revokeConnector?(connectorId: string): Promise<
    | { ok: true }
    | { ok: false; code: string }
  >;
  fleetControl?(method: FleetControlMethod, params: Record<string, unknown>, capability?: string): Promise<Record<string, unknown>>;
  plannerControl?(action: "request" | "claim", params: Record<string, unknown>): Promise<Record<string, unknown>>;
  resolveDevice?(selector: string | undefined, args?: Record<string, unknown>): Promise<DeviceRouteResult>;
  logger: { warn(event: string, fields?: Record<string, unknown>): void };
  now?: () => number;
  client?: McpClientContext;
}

interface ForwardEnvelope {
  status: "ok" | "error";
  completion?:
    | { status: "ok"; result?: unknown }
    | { status: "error"; error: RelayErrorResult; servedAtMs?: number };
  error?: RelayErrorResult;
  route_device_name?: string;
}

const PUBLIC_TOOL_NAMES: ReadonlySet<string> = new Set<string>(PUBLIC_CONTRACT.tools.map((tool) => tool.name));
const TOOL_NAMESPACE_PREFIXES = [
  "mcp__herdr-mcp__",
  "mcp__herdr_mcp__",
  "mcp_herdr-mcp_",
  "mcp_herdr_mcp_",
  "herdr-mcp/",
  "herdr_mcp/",
  "herdr-mcp:",
  "herdr_mcp:",
  "herdr-mcp.",
  "herdr_mcp.",
] as const;

function canonicalPublicToolName(rawName: unknown): string | null {
  if (typeof rawName !== "string") return null;
  if (PUBLIC_TOOL_NAMES.has(rawName)) return rawName;
  for (const prefix of TOOL_NAMESPACE_PREFIXES) {
    if (rawName.startsWith(prefix)) {
      const candidate = rawName.slice(prefix.length);
      if (PUBLIC_TOOL_NAMES.has(candidate)) return candidate;
    }
  }
  return null;
}

function normalizeToolCallArguments(rawArgs: unknown): Record<string, unknown> | null {
  if (rawArgs === undefined || rawArgs === null) return {};
  let record: Record<string, unknown> | null = null;
  if (isRecord(rawArgs)) {
    record = { ...rawArgs };
  } else if (typeof rawArgs === "string") {
    const trimmed = rawArgs.trim();
    if (trimmed.length === 0) {
      record = {};
    } else {
      try {
        const parsed = JSON.parse(trimmed);
        if (isRecord(parsed)) {
          record = { ...parsed };
        }
      } catch {
        return null;
      }
    }
  }
  if (!record) return null;
  if (record.device === null) {
    delete record.device;
  }
  return record;
}

const GENERATION_SUPERSEDE_RETRY_BACKOFF_MS = [100, 400, 1_000, 1_500] as const;
const GENERATION_SUPERSEDE_CLIENT_RETRY_AFTER_MS = 1_000;
const TRANSIENT_EDGE_HTTP_RETRY_BACKOFF_MS = [100, 400] as const;
const TRANSIENT_EDGE_HTTP_RETRY_AFTER_MAX_MS = 2_000;
/**
 * Remote Link delivery is bounded; a wait inner timeout longer than this
 * would outlive the Edge request budget. Cap only an explicit,
 * valid numeric timeout above the budget; an absent or non-numeric timeout is
 * left untouched so the runtime still validates it and fails closed.
 */
const REMOTE_PANE_WAIT_TIMEOUT_MS = 20_000;
/** `terminal.wait` has a shorter runtime-owned observation budget. */
const REMOTE_TERMINAL_WAIT_TIMEOUT_MS = 15_000;
/** Default synchronous `herdr_exec` tool timeout (`utility_exec::DEFAULT_TIMEOUT_MS`). */
const HERDR_EXEC_DEFAULT_TOOL_TIMEOUT_MS = 30_000;

function remoteWaitTimeoutMs(method: unknown): number | null {
  if (method === "pane.wait_for_output") return REMOTE_PANE_WAIT_TIMEOUT_MS;
  if (method === "herdr_mcp.terminal.wait") return REMOTE_TERMINAL_WAIT_TIMEOUT_MS;
  return null;
}

/**
 * Clamp the effective `timeout_ms` of a wait params string to `timeoutMs` by
 * rewriting only the effective timeout value bytes in place
 * (#1119). Keys are matched by JSON *semantics* — escape sequences decode
 * before comparison, so `"timeout\u005fms"` is the same key as `"timeout_ms"`,
 * and duplicate keys follow the last-wins resolution every JSON decoder applies
 * (including serde_json on the runtime). Only the last (effective) occurrence
 * may change; earlier shadowed occurrences and every other byte — including
 * integers beyond 2^53 in any field — stay untouched. Returns `null` when the
 * payload cannot be parsed/rewritten losslessly; the caller must then refuse
 * rather than reserialize (a reserialization would round big integers and
 * silently rewrite the caller's request).
 */
function clampTimeoutMsInParamsText(text: string, timeoutMs: number): string | null {
  if (text.trim().length === 0) return text;
  const parsed = parseJsonRootObject(text);
  if (!parsed.ok) return null;
  if (parsed.kind === "non_object") return text;
  let effective: JsonObjectMember | null = null;
  for (const member of parsed.object.members) {
    if (member.key === "timeout_ms") effective = member;
  }
  if (effective === null || effective.value.kind !== "number") return text;
  const numeric = Number(text.slice(effective.value.start, effective.value.end));
  if (!(numeric > timeoutMs)) return text;
  return applyTextReplacements(text, [{
    start: effective.value.start,
    end: effective.value.end,
    replacement: String(timeoutMs),
  }]);
}

type NormalizedHerdrCallArgs =
  | { ok: true; args: Record<string, unknown> }
  | { ok: false; reason: string };

function normalizeRemoteHerdrCallArgs(args: Record<string, unknown>): NormalizedHerdrCallArgs {
  if (args.params === null) {
    const next = { ...args };
    delete next.params;
    return { ok: true, args: next };
  }
  // #1119: forward `params` in the exact shape the caller submitted — objects
  // stay objects, strings stay verbatim strings. The runtime normalizes both
  // forms once in `normalize_herdr_call_params`, so the `client_request_id`
  // fingerprint is identical across the Edge and loopback paths without the
  // Edge ever decoding the payload (which would round integers beyond 2^53
  // and silently rewrite the caller's request). Only wait verbs' Edge-budget
  // clamp rewrites anything, and only the timeout value bytes themselves.
  const waitTimeoutMs = remoteWaitTimeoutMs(args.method);
  if (waitTimeoutMs === null) return { ok: true, args };
  if (isRecord(args.params)) {
    const requested = args.params.timeout_ms;
    if (typeof requested !== "number" || !Number.isFinite(requested)
      || requested <= waitTimeoutMs) return { ok: true, args };
    return {
      ok: true,
      args: {
        ...args,
        params: { ...args.params, timeout_ms: waitTimeoutMs },
      },
    };
  }
  if (typeof args.params !== "string") return { ok: true, args };
  const clamped = clampTimeoutMsInParamsText(args.params, waitTimeoutMs);
  if (clamped === null) {
    // A needed clamp could not be applied without reserializing the payload
    // (which rounds integers beyond 2^53). Never send data the caller did not
    // write: refuse here, before anything is delivered.
    return {
      ok: false,
      reason: `${String(args.method)} params exceed the Edge wait budget and could not be clamped losslessly; resubmit with timeout_ms of at most ${waitTimeoutMs} or as object params`,
    };
  }
  if (clamped === args.params) return { ok: true, args };
  return { ok: true, args: { ...args, params: clamped } };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function openAiSessionFromToolCall(params: Record<string, unknown>): string | null {
  const meta = params._meta;
  if (!isRecord(meta)) return null;
  const value = meta["openai/session"];
  if (typeof value !== "string"
      || value.length === 0
      || value.length > 256
      || value !== value.trim()
      || /[\u0000-\u001f\u007f]/.test(value)) return null;
  return value;
}

function validId(value: unknown): value is JsonRpcId {
  return value === null || typeof value === "string" || (typeof value === "number" && Number.isFinite(value));
}

/**
 * Registry-free route candidate for immutable device identities. This resolves
 * only the address; execution authorization is still enforced by the
 * WorkstationDO execution fence. Names, aliases, and implicit defaults remain
 * DeviceRegistryDO-owned.
 */
function canonicalDeviceRouteCandidate(
  selector: string | undefined,
  args?: Record<string, unknown>,
): DeviceRouteResult | null {
  const extractedRef = args ? extractDeviceIdFromArgs(args) : null;
  if (extractedRef && (
    extractedRef.deviceId === "__conflict__"
    || extractedRef.deviceId === "__type_mismatch__"
    || extractedRef.deviceId === "__malformed__"
  )) {
    return { ok: false, code: "device_ref_conflict" };
  }

  if (selector !== undefined) {
    const canonical = normalizeDeviceId(selector.trim());
    if (!canonical) return null;
    if (extractedRef && extractedRef.deviceId !== canonical) return { ok: false, code: "device_ref_conflict" };
    return {
      ok: true,
      device_id: canonical,
      workstation_id: canonical,
      routing_reason: "explicit_device",
    };
  }

  if (extractedRef) {
    return {
      ok: true,
      device_id: extractedRef.deviceId,
      workstation_id: extractedRef.deviceId,
      routing_reason: "device_ref",
    };
  }
  return null;
}

function rpcResult(id: JsonRpcId, result: unknown): McpResponse {
  return {
    status: 200,
    body: { jsonrpc: "2.0", id, result },
  };
}

function rpcError(id: JsonRpcId, code: number, message: string, data?: unknown): McpResponse {
  return {
    status: 200,
    body: {
      jsonrpc: "2.0",
      id,
      error: {
        code,
        message,
        ...(data === undefined ? {} : { data }),
      },
    },
  };
}

type CrossDeviceGrantSwitchState = "enabled" | "missing" | "false" | "invalid";

interface CrossDeviceGrantSwitch {
  enabled: boolean;
  state: CrossDeviceGrantSwitchState;
}

function parseCrossDeviceGrantSwitch(raw: unknown): CrossDeviceGrantSwitch {
  if (raw === "true") return { enabled: true, state: "enabled" };
  if (raw === undefined) return { enabled: false, state: "missing" };
  if (raw === "false") return { enabled: false, state: "false" };
  return { enabled: false, state: "invalid" };
}

interface CrossDeviceTargetStatusSnapshot {
  authState: "active" | "suspended" | "revoked" | null;
  scheduling: "enabled" | "draining" | "paused" | "not_enabled" | null;
}

function targetStatusSnapshotFromRoute(route: DeviceRouteResult): CrossDeviceTargetStatusSnapshot | null {
  if (route.ok) {
    return {
      authState: route.execution_fence?.authorization ?? "active",
      scheduling: route.execution_fence?.scheduling ?? "enabled",
    };
  }
  switch (route.code) {
    case "device_revoked":
      return { authState: "revoked", scheduling: null };
    case "device_suspended":
      return { authState: "suspended", scheduling: null };
    case "device_paused":
      return { authState: "active", scheduling: "not_enabled" };
    default:
      return null;
  }
}

function automationScopeViolationResponse(
  id: JsonRpcId,
  boundDeviceId: string,
  viaSelector: boolean,
): McpResponse {
  return rpcResult(id, callToolResult({
    ok: false,
    code: "automation_device_scope_violation",
    message: viaSelector
      ? "This automation principal is bound to one device and cannot route to another enrolled device. Use the bound device id or omit the device selector."
      : "This automation principal is bound to one device and cannot route to another enrolled device via a device ref.",
    retryable: false,
    delivery_state: "not_delivered",
    failure_layer: "edge_routing",
    bound_device_id: boundDeviceId,
  }, true));
}

type CrossDeviceGrantOutcome =
  | { kind: "same_device" }
  | { kind: "allow"; route: Extract<DeviceRouteResult, { ok: true }> }
  | { kind: "deny"; response: McpResponse };

/**
 * Terminal write `herdr_call` methods used by `hm run|send|keys --on <device>`.
 * Kept as `"mutating"` in `classifyRequestOp` (no ambiguity retry, dedupe gate
 * preserved) and admitted cross-device only here under `CROSS_DEVICE_GRANT_ENABLED`.
 * Edge does not judge creation receipts; the target runtime's write gates decide.
 */
const CROSS_DEVICE_TERMINAL_WRITE_METHODS: ReadonlySet<string> = new Set([
  "herdr_mcp.terminal.run",
  "herdr_mcp.terminal.send",
  "herdr_mcp.terminal.keys",
]);

function isCrossDeviceTerminalWriteOp(tool: string, args: Record<string, unknown>): boolean {
  if (tool !== "herdr_call") return false;
  const method = args.method;
  return typeof method === "string" && CROSS_DEVICE_TERMINAL_WRITE_METHODS.has(method);
}

/**
 * Single Edge decision point for same-registry cross-device grants.
 *
 * A bound device-credential principal may target another enrolled device in
 * the same DeviceRegistryDO only when:
 *   1. caller authenticated with an enrolled `device_credential` (never legacy
 *      shared secret, OAuth client, fleet-admin, or unknown principal);
 *   2. `classifyRequestOp(...) === "read"` OR `tool === "herdr_call"` for one
 *      of `CROSS_DEVICE_TERMINAL_WRITE_METHODS` (`herdr_mcp.terminal.run`,
 *      `herdr_mcp.terminal.send`, `herdr_mcp.terminal.keys`); all other
 *      mutations (fs write/edit/patch, exec, prompt, unknown) keep the existing
 *      scope violation rejection;
 *   3. `CROSS_DEVICE_GRANT_ENABLED` is explicitly `"true"` (missing/invalid
 *      fails closed with `cross_device_grant_disabled`, zero business frames);
 *   4. the target resolves authoritatively in the same `DeviceRegistryDO` on
 *      this request and is active + enabled per `isRoutableDevice`.
 */
async function evaluateCrossDeviceGrant(params: {
  id: JsonRpcId;
  requestId: string;
  tool: string;
  args: Record<string, unknown>;
  selectorValue: string | undefined;
  boundDeviceId: string;
  opClass: OpClass;
  deps: McpDeps;
  callerBrowserDevices: () => ReadonlySet<string>;
}): Promise<CrossDeviceGrantOutcome> {
  const { id, requestId, tool, args, selectorValue, boundDeviceId, opClass, deps, callerBrowserDevices } = params;
  const ref = extractDeviceIdFromArgs(args);
  const refTarget = ref ? ref.deviceId : null;
  const trimmedSelector = selectorValue !== undefined ? selectorValue.trim() : "";
  const hasExplicitSelector = trimmedSelector !== "";
  const normalizedSelector = hasExplicitSelector ? normalizeDeviceId(trimmedSelector) : null;
  const selectorTarget = hasExplicitSelector ? (normalizedSelector ?? trimmedSelector) : null;

  const targetsOtherBySelector = hasExplicitSelector && selectorTarget !== boundDeviceId;
  const targetsOtherByRef = !hasExplicitSelector && refTarget !== null && refTarget !== boundDeviceId;
  if (!targetsOtherBySelector && !targetsOtherByRef) {
    return { kind: "same_device" };
  }

  const grantSwitch = parseCrossDeviceGrantSwitch(deps.crossDeviceGrantEnabled);
  const requestedCanonicalTargetId = hasExplicitSelector
    ? normalizedSelector
    : (refTarget !== null ? normalizeDeviceId(refTarget) : null);

  const audit = (
    decision: "allow" | "deny",
    reason: string,
    targetDeviceId: string | null,
    targetStatus: CrossDeviceTargetStatusSnapshot | null,
  ) => {
    deps.logger.warn("mcp.tools_call.cross_device_grant", {
      requestId,
      sourceDeviceId: boundDeviceId,
      targetDeviceId,
      tool,
      opClass,
      switchState: grantSwitch.state,
      decision,
      reason,
      targetStatus,
      transport: "edge_mcp",
    });
  };

  const isDeviceCredentialPrincipal =
    deps.client?.authSource === "device_credential"
    && normalizeDeviceId(boundDeviceId) === boundDeviceId;
  if (!isDeviceCredentialPrincipal) {
    audit("deny", "principal_not_eligible", requestedCanonicalTargetId, null);
    return {
      kind: "deny",
      response: automationScopeViolationResponse(id, boundDeviceId, targetsOtherBySelector),
    };
  }

  if (opClass !== "read" && !isCrossDeviceTerminalWriteOp(tool, args)) {
    audit("deny", "op_not_allowed", requestedCanonicalTargetId, null);
    return {
      kind: "deny",
      response: automationScopeViolationResponse(id, boundDeviceId, targetsOtherBySelector),
    };
  }

  if (!grantSwitch.enabled) {
    audit("deny", "cross_device_grant_disabled", requestedCanonicalTargetId, null);
    return {
      kind: "deny",
      response: rpcResult(id, callToolResult({
        ok: false,
        code: "cross_device_grant_disabled",
        message: "Cross-device grants are disabled on this Edge deployment.",
        retryable: false,
        delivery_state: "not_delivered",
        failure_layer: "edge_routing",
        bound_device_id: boundDeviceId,
      }, true)),
    };
  }

  if (!deps.resolveDevice) {
    audit("deny", "device_registry_unavailable", requestedCanonicalTargetId, null);
    return {
      kind: "deny",
      response: rpcResult(id, callToolResult({
        ok: false,
        code: "device_registry_unavailable",
        retryable: true,
        delivery_state: "not_delivered",
        failure_layer: "edge_routing",
      }, true)),
    };
  }

  let resolved: DeviceRouteResult;
  try {
    resolved = await deps.resolveDevice(hasExplicitSelector ? trimmedSelector : undefined, args);
  } catch {
    audit("deny", "device_registry_unavailable", requestedCanonicalTargetId, null);
    return {
      kind: "deny",
      response: rpcResult(id, callToolResult({
        ok: false,
        code: "device_registry_unavailable",
        retryable: true,
        delivery_state: "not_delivered",
        failure_layer: "edge_routing",
      }, true)),
    };
  }

  if (!resolved.ok) {
    const resolvedTargetId = resolved.selected_device?.device_id
      ? normalizeDeviceId(resolved.selected_device.device_id)
      : requestedCanonicalTargetId;
    audit("deny", resolved.code, resolvedTargetId, targetStatusSnapshotFromRoute(resolved));
    return {
      kind: "deny",
      response: routeErrorResponse(id, args, resolved, deps.client, callerBrowserDevices()),
    };
  }

  const resolvedTargetId = resolved.device_id ? normalizeDeviceId(resolved.device_id) : null;
  if (!resolvedTargetId || resolvedTargetId !== resolved.device_id) {
    audit("deny", "device_not_found", null, null);
    return {
      kind: "deny",
      response: routeErrorResponse(id, args, { ok: false, code: "device_not_found" }, deps.client, callerBrowserDevices()),
    };
  }

  if (
    resolved.execution_fence &&
    (resolved.execution_fence.authorization !== "active" || resolved.execution_fence.scheduling !== "enabled")
  ) {
    const code = resolved.execution_fence.authorization === "revoked"
      ? "device_revoked"
      : resolved.execution_fence.authorization === "suspended"
        ? "device_suspended"
        : "device_paused";
    const deniedRoute: Extract<DeviceRouteResult, { ok: false }> = {
      ok: false,
      code,
      ...(resolved.device_name ? { selected_device: { device_id: resolvedTargetId, name: resolved.device_name } } : {}),
    };
    audit("deny", code, resolvedTargetId, {
      authState: resolved.execution_fence.authorization,
      scheduling: resolved.execution_fence.scheduling,
    });
    return {
      kind: "deny",
      response: routeErrorResponse(id, args, deniedRoute, deps.client, callerBrowserDevices()),
    };
  }

  audit(
    "allow",
    resolvedTargetId === boundDeviceId ? "same_device_resolved" : "granted",
    resolvedTargetId,
    targetStatusSnapshotFromRoute(resolved),
  );
  return { kind: "allow", route: resolved };
}

function routeErrorResponse(
  id: JsonRpcId,
  args: Record<string, unknown>,
  route: Extract<DeviceRouteResult, { ok: false }>,
  client?: McpClientContext,
  callerBrowserDevices?: ReadonlySet<string>,
): McpResponse {
  const grantedDevices = callerBrowserDevices && callerBrowserDevices.size > 0
    ? [...callerBrowserDevices]
    : undefined;
  const recommendedDeviceId = route.code === "device_ambiguous" && grantedDevices && grantedDevices.length === 1
    ? grantedDevices[0]
    : undefined;
  return rpcResult(id, callToolResult({
    ok: false,
    code: route.code,
    retryable: false,
    delivery_state: "not_delivered",
    failure_layer: "edge_routing",
    requested_target: args.target ?? args.pane_id ?? args.pane ?? args.workspace_id ?? args.workspace ?? null,
    selected_device: route.selected_device ?? null,
    candidate_devices: route.candidate_devices ?? [],
    ...(route.code === "device_ambiguous" && client?.connectorId
      ? { connector_id: client.connectorId }
      : {}),
    ...(route.code === "device_ambiguous" && grantedDevices
      ? { granted_device_ids: grantedDevices }
      : {}),
    ...(recommendedDeviceId ? { recommended_device_id: recommendedDeviceId } : {}),
    next_action: route.code === "device_ambiguous"
      ? (recommendedDeviceId
          ? `retry with explicit device selector '${recommendedDeviceId}' (holds this connector's browser grants) or a device-aware ref`
          : "retry with an explicit device selector or a device-aware ref")
      : "inspect device routing state and retry only after selecting an enrolled routable device",
  }, true));
}

const PRIVATE_METHOD_ROUTES = [
  { method: "herdr_mcp.device.pair", route: "edge_local", next_surface: "herdr_call" },
  { method: "herdr_mcp.device.revoke", route: "edge_local", next_surface: "herdr_call" },
  { method: "herdr_mcp.connector.approve", route: "edge_local", next_surface: "herdr_call" },
  { method: "herdr_mcp.connector.revoke", route: "edge_local", next_surface: "herdr_call" },
] as const;

const EDGE_RESERVED_PRIVATE_METHOD_PREFIXES = [
  "herdr_mcp.device.",
  "herdr_mcp.connector.",
  "herdr_mcp.automation.",
  "herdr_mcp.work_chain.",
  "herdr_mcp.planner_lease.",
  "herdr_mcp.execution_lane.",
] as const;

// ChatGPT can serialize an explicitly requested private browser method through
// the generic herdr_call surface without the herdr_mcp. prefix (for example
// `browser_session.archive`). Accept only the exact browser methods that the
// workstation local registry already owns, then continue through the normal
// device / authorization / workstation-local routing path. Unknown short names
// remain untouched and therefore cannot gain private-method authority merely by
// looking browser-shaped.
const WORKSTATION_BROWSER_PRIVATE_METHOD_ALIASES = new Map<string, string>([
  ["browser_endpoint.list", "herdr_mcp.browser_endpoint.list"],
  ["browser_endpoint.inspect", "herdr_mcp.browser_endpoint.inspect"],
  ["browser_resource.list", "herdr_mcp.browser_resource.list"],
  ["browser_resource.inspect", "herdr_mcp.browser_resource.inspect"],
  ["browser_resource.resolve", "herdr_mcp.browser_resource.resolve"],
  ["browser_handoff.prepare", "herdr_mcp.browser_handoff.prepare"],
  ["browser_space.create", "herdr_mcp.browser_space.create"],
  ["browser_space.open", "herdr_mcp.browser_space.open"],
  ["browser_space.inspect", "herdr_mcp.browser_space.inspect"],
  ["browser_session.create", "herdr_mcp.browser_session.create"],
  ["browser_session.open", "herdr_mcp.browser_session.open"],
  ["browser_session.archive", "herdr_mcp.browser_session.archive"],
  ["browser_session.inspect", "herdr_mcp.browser_session.inspect"],
  ["browser_message.append", "herdr_mcp.browser_message.append"],
  ["browser_composer.set_reasoning", "herdr_mcp.browser_composer.set_reasoning"],
  ["browser_composer.set_apps", "herdr_mcp.browser_composer.set_apps"],
  ["browser_dispatch.submit", "herdr_mcp.browser_dispatch.submit"],
  ["browser_dispatch.status", "herdr_mcp.browser_dispatch.status"],
  ["browser_dispatch.stop", "herdr_mcp.browser_dispatch.stop"],
]);

function canonicalHerdrCallMethod(method: string): string {
  return WORKSTATION_BROWSER_PRIVATE_METHOD_ALIASES.get(method) ?? method;
}

function isEdgeReservedPrivateMethod(method: string): boolean {
  return EDGE_RESERVED_PRIVATE_METHOD_PREFIXES.some((prefix) => method.startsWith(prefix));
}

function privateMethodCapability(
  entry: (typeof PRIVATE_METHOD_ROUTES)[number],
  client?: McpClientContext,
): Record<string, unknown> {
  const callerRoutable = client?.fleetAdmin === true;
  return {
    ...entry,
    implemented_local: false,
    available_local: false,
    edge_route_deployed: true,
    caller_routable: callerRoutable,
    owner_device_only: true,
    scope: "edge_local",
    reason: callerRoutable ? "route_deployed" : "caller_not_authorized",
  };
}

function privateMethodRoutePreflight(
  query: unknown,
  client?: McpClientContext,
): Record<string, unknown> | null {
  if (typeof query !== "string") return null;
  const normalized = query.trim().toLowerCase();
  if (!normalized.startsWith("herdr_mcp.")) return null;
  const methods = PRIVATE_METHOD_ROUTES
    .filter((entry) => entry.method.toLowerCase().includes(normalized))
    .map((entry) => privateMethodCapability(entry, client));
  if (methods.length > 0) {
    return { ok: true, count: methods.length, methods, source: "edge_route_preflight" };
  }
  if (!isEdgeReservedPrivateMethod(query.trim())) return null;
  return {
    ok: true,
    count: 1,
    methods: [{
      method: query.trim(),
      route: "unsupported",
      available_on: null,
      next_surface: "herdr_methods",
      implemented_local: "unknown",
      available_local: "unknown",
      edge_route_deployed: false,
      caller_routable: false,
      scope: "unknown",
      reason: "edge_route_not_deployed",
    }],
    source: "edge_route_preflight",
  };
}

function relayErrorToolResult(
  error: RelayErrorResult,
  requestId: string,
  workstationId: string,
  deps?: McpDeps,
): Record<string, unknown> {
  const supersededDetails = error.code === "runtime_generation_superseded_before_dispatch" && isRecord(error.details)
    ? error.details
    : undefined;
  const staleDevConnectorOffline = deps?.edgeEnv === "dev"
    && error.code === "workstation_offline"
    && Boolean(deps.client?.connectorId);
  return callToolResult(
    {
      ok: false,
      code: error.code,
      retryable: staleDevConnectorOffline ? false : error.retryable,
      requires_human: staleDevConnectorOffline
        ? true
        : (error.requires_human ?? relayErrorRequiresHuman(error.code)),
      delivery_state: error.delivery_state,
      retry_after_ms: staleDevConnectorOffline
        ? undefined
        : (error.retry_after_ms
          ?? (supersededDetails ? GENERATION_SUPERSEDE_CLIENT_RETRY_AFTER_MS : undefined)),
      recovery: error.recovery,
      message: error.message ?? null,
      details: error.details ?? null,
      ...(staleDevConnectorOffline
        ? {
            edge_env: "dev",
            connector_id: deps?.client?.connectorId ?? null,
            stale_dev_connector: true,
            reason: "stale_dev_connector_workstation_offline",
            next_action: "stale DEV connector targets an offline workstation; switch to the production Herdr connector or revoke this stale DEV connector",
          }
        : {}),
      ...(supersededDetails
        ? {
            old_generation: supersededDetails.reserved_generation ?? null,
            current_generation: supersededDetails.current_generation ?? supersededDetails.active_generation ?? null,
            superseded_at_ms: error.atMs ?? null,
          }
        : {}),
      request_id: requestId,
      workstation_id: workstationId,
    },
    true,
  );
}

function generationSupersededRetry(error: RelayErrorResult | undefined): boolean {
  return error?.code === "runtime_generation_superseded_before_dispatch"
    && error.retryable === true
    && error.delivery_state === "not_delivered";
}

function generationSupersededRetryDelay(error: RelayErrorResult | undefined, attempt: number): number {
  const hinted = error?.retry_after_ms;
  if (typeof hinted === "number" && Number.isFinite(hinted) && hinted >= 0) {
    return Math.min(hinted, 2_000);
  }
  return GENERATION_SUPERSEDE_RETRY_BACKOFF_MS[attempt] ?? 0;
}

function transientEdgeHttpStatus(status: number): boolean {
  return status === 429 || status >= 500;
}

function retryAfterMs(response: Response, nowMs: number): number | undefined {
  const raw = response.headers.get("retry-after")?.trim();
  if (!raw) return undefined;
  const seconds = Number(raw);
  if (Number.isFinite(seconds) && seconds >= 0) {
    return Math.min(Math.ceil(seconds * 1_000), TRANSIENT_EDGE_HTTP_RETRY_AFTER_MAX_MS);
  }
  const at = Date.parse(raw);
  if (!Number.isFinite(at)) return undefined;
  return Math.min(Math.max(0, at - nowMs), TRANSIENT_EDGE_HTTP_RETRY_AFTER_MAX_MS);
}

function transientEdgeHttpRetryDelay(response: Response, attempt: number, nowMs: number): number {
  return retryAfterMs(response, nowMs) ?? TRANSIENT_EDGE_HTTP_RETRY_BACKOFF_MS[attempt] ?? 0;
}

async function waitMs(delayMs: number): Promise<void> {
  if (delayMs <= 0) return;
  await new Promise<void>((resolve) => setTimeout(resolve, delayMs));
}

function forwardEnvelopeError(forwarded: ForwardEnvelope): RelayErrorResult | undefined {
  if (forwarded.status === "ok" && forwarded.completion?.status === "error") {
    return forwarded.completion.error;
  }
  if (forwarded.status === "error") return forwarded.error;
  return undefined;
}

/**
 * Strip deprecated `#980 B6` duplicate fields (`semantic_judgment` and
 * `workstation_info.native_migration`) from `herdr_inspect` responses without
 * mutating the caller-owned object.
 */
function stripDeprecatedInspectPayload(payload: Record<string, unknown>): Record<string, unknown> {
  const next: Record<string, unknown> = { ...payload };
  delete next.semantic_judgment;
  if (isRecord(next.workstation_info)) {
    const info: Record<string, unknown> = { ...next.workstation_info };
    delete info.native_migration;
    next.workstation_info = info;
  }
  return next;
}

function stripDeprecatedInspectFields(value: unknown, toolName: string): unknown {
  if (toolName !== "herdr_inspect" || !isRecord(value)) return value;
  if (Array.isArray(value.content)) {
    const out: Record<string, unknown> = { ...value };
    if (isRecord(value.structuredContent)) {
      out.structuredContent = stripDeprecatedInspectPayload(value.structuredContent);
    }
    out.content = value.content.map((item) => {
      if (!isRecord(item) || item.type !== "text" || typeof item.text !== "string") return item;
      try {
        const parsed = JSON.parse(item.text) as unknown;
        if (!isRecord(parsed)) return item;
        return { ...item, text: JSON.stringify(stripDeprecatedInspectPayload(parsed)) };
      } catch {
        return item;
      }
    });
    return out;
  }
  return stripDeprecatedInspectPayload(value);
}

export function publicContractTools(edgeEnv?: string): readonly unknown[] {
  return resolvePublicContract(edgeEnv).tools;
}

export function publicContractIdentity(edgeEnv?: string): Record<string, unknown> {
  const publicContract = resolvePublicContract(edgeEnv);
  return {
    contract_epoch: publicContract.contract_epoch,
    contract_hash: publicContract.contract_hash,
    tool_count: publicContract.tool_count,
  };
}

function isOpenAiDiscoverClient(client?: McpClientContext): boolean {
  return isOpenAiMcpUserAgent(client?.userAgent) || isChatgptOAuthClientId(client?.oauthClientId);
}

function recordOpenAiClientLifecycle(
  method: string,
  deps: McpDeps,
  publicContract: ReturnType<typeof resolvePublicContract>,
): void {
  if (!isOpenAiDiscoverClient(deps.client)) return;
  if (!["initialize", "server/discover", "tools/list"].includes(method)) return;
  deps.logger.warn("mcp.client_lifecycle", {
    method,
    client_kind: "openai-mcp",
    connector_bound: Boolean(deps.client?.connectorId),
    connectorId: deps.client?.connectorId ?? null,
    platformAccountLabeled: Boolean(deps.client?.platformAccount),
    grant_generation: deps.client?.grantGeneration ?? null,
    auth_source: deps.client?.authSource ?? null,
    contract_epoch: publicContract.contract_epoch,
    contract_hash: publicContract.contract_hash,
    tool_count: publicContract.tool_count,
  });
}

function stampConnectorDenial(record: Record<string, unknown>, client?: McpClientContext): Record<string, unknown> {
  if (record.code !== "caller_grant_missing" || !client?.platformAccount) return record;
  return {
    ...record,
    connector_id: client.connectorId ?? null,
    platform_account: client.platformAccount,
  };
}

/** Attach the readable platform account beside connector id on grant denials. */
function annotateConnectorDenial(result: Record<string, unknown>, client?: McpClientContext): Record<string, unknown> {
  if (!client?.platformAccount) return result;
  const next: Record<string, unknown> = { ...result };
  if (isRecord(next.structuredContent)) {
    next.structuredContent = stampConnectorDenial(next.structuredContent, client);
  }
  if (Array.isArray(next.content)) {
    next.content = next.content.map((item) => {
      if (!isRecord(item) || item.type !== "text" || typeof item.text !== "string") return item;
      try {
        const parsed = JSON.parse(item.text) as unknown;
        if (!isRecord(parsed)) return item;
        const stampedText = stampConnectorDenial(parsed, client);
        if (stampedText === parsed) return item;
        return { ...item, text: JSON.stringify(stampedText) };
      } catch {
        return item;
      }
    });
  }
  return next;
}

function discoverSupportedVersions(client?: McpClientContext): string[] {
  const versions: string[] = [...MCP_SUPPORTED_PROTOCOLS];
  if (isOpenAiDiscoverClient(client) && !versions.includes(OPENAI_PROBE_PROTOCOL)) {
    versions.push(OPENAI_PROBE_PROTOCOL);
  }
  return versions;
}

function negotiateProtocolVersion(requested: unknown): string {
  if (typeof requested === "string" && (MCP_SUPPORTED_PROTOCOLS as readonly string[]).includes(requested)) {
    return requested;
  }
  return MCP_LEGACY_PROTOCOL;
}

export async function handleMcp(
  input: unknown,
  workstationId: string,
  deps: McpDeps,
): Promise<McpResponse> {
  const publicContract = resolvePublicContract(deps.edgeEnv);
  if (!isRecord(input)) return rpcError(null, -32600, "Invalid Request");

  const request = input as McpRequest;
  const id: JsonRpcId = validId(request.id) ? request.id : null;
  if (request.jsonrpc !== "2.0" || typeof request.method !== "string") {
    return rpcError(id, -32600, "Invalid Request");
  }
  recordOpenAiClientLifecycle(request.method, deps, publicContract);

  if (request.method === "notifications/initialized") {
    return { status: 204, body: null };
  }

  if (request.method === "initialize") {
    if (request.params !== undefined && !isRecord(request.params)) {
      return rpcError(id, -32602, "Invalid params");
    }
    const params = isRecord(request.params) ? request.params : {};
    return rpcResult(id, {
      protocolVersion: negotiateProtocolVersion(params.protocolVersion),
      capabilities: { tools: { listChanged: false } },
      serverInfo: { name: MCP_SERVER_NAME, version: MCP_SERVER_VERSION },
      instructions: HERDR_SERVER_INSTRUCTIONS,
      _meta: { herdr: publicContractIdentity(deps.edgeEnv) },
    });
  }

  if (request.method === "server/discover") {
    return rpcResult(id, {
      resultType: "complete",
      supportedVersions: discoverSupportedVersions(deps.client),
      capabilities: { tools: { listChanged: false } },
      instructions: HERDR_SERVER_INSTRUCTIONS,
      ttlMs: 3_600_000,
      cacheScope: "private",
      _meta: {
        "io.modelcontextprotocol/serverInfo": {
          name: MCP_SERVER_NAME,
          version: MCP_SERVER_VERSION,
        },
        herdr: publicContractIdentity(deps.edgeEnv),
      },
    });
  }

  if (request.method === "tools/list") {
    if (request.params !== undefined && !isRecord(request.params)) {
      return rpcError(id, -32602, "Invalid params");
    }
    return rpcResult(id, {
      tools: publicContract.tools,
      _meta: { herdr: publicContractIdentity(deps.edgeEnv) },
    });
  }

  if (request.method === "tools/call") {
    if (!isRecord(request.params)) return rpcError(id, -32602, "Invalid params");
    const name = canonicalPublicToolName(request.params.name);
    if (name === null) {
      return rpcError(id, -32602, "Invalid params", { reason: `tool is not in public contract epoch ${publicContract.contract_epoch}` });
    }
    const openaiSession = openAiSessionFromToolCall(request.params);
    const normalizedArgs = normalizeToolCallArguments(request.params.arguments);
    if (normalizedArgs === null) {
      return rpcError(id, -32602, "Invalid params", { reason: "arguments must be an object or null" });
    }
    const args = normalizedArgs;
    if (name === "herdr_call" && typeof args.method === "string") {
      args.method = canonicalHerdrCallMethod(args.method);
    }
    const budget = checkArgsBudget(args, deps.limits.maxFrameBytes);
    if (!budget.ok) {
      return rpcError(id, -32602, "Invalid params", {
        reason: "arguments exceed edge payload budget",
        bytes: budget.bytes,
        maxBytes: budget.maxBytes,
      });
    }

    // #774: Edge already knows the device behind each of the caller's own
    // WebChat control / Page Assist grants, so it can say which enrolled device
    // hosts the caller's browser. Derived from the caller's raw grants (not the
    // routed device's projection) and carries no identifier beyond the
    // device_id the inventory already lists. Empty means unknown: never guess.
    const callerBrowserDeviceIds = () => {
      const deviceIds = new Set<string>();
      const add = (deviceId: unknown) => {
        if (typeof deviceId === "string" && deviceId !== "") deviceIds.add(deviceId);
      };
      for (const grant of deps.client?.webchatControlGrants ?? []) add(grant.device_id);
      for (const grant of deps.client?.pageAssistGrants ?? []) add(grant.device_id);
      return deviceIds;
    };

    if (name === "herdr_methods") {
      if (typeof args.query === "string" && /work_chain|planner_lease|execution_lane|fleet/i.test(args.query)) {
        const methods = discoverFleetControlMethods(args.query);
        if (methods.length > 0) {
          return rpcResult(id, callToolResult({ ok: true, count: methods.length, methods, source: "edge_fleet_control_v1" }));
        }
      }
      const preflight = privateMethodRoutePreflight(args.query, deps.client);
      if (preflight) return rpcResult(id, callToolResult(preflight));
    }

    if (name === "herdr_devices") {
      if (!deps.listDevices) {
        return rpcResult(
          id,
          callToolResult({ ok: false, code: "device_registry_unavailable", retryable: false }, true),
        );
      }
      try {
        const allDevices = await deps.listDevices();
        const boundDeviceId = deps.client?.automationDeviceId ?? null;
        // An automation principal may only see its bound device; it must not
        // use fleet discovery to bypass its device scope.
        const devices = boundDeviceId && Array.isArray(allDevices)
          ? allDevices.filter((device) => isRecord(device) && device.device_id === boundDeviceId)
          : allDevices;
        // Output-only flag (#774): `hosts_caller_browser: true` marks the
        // enrolled device(s) the caller's browser is on. It is absent — never
        // false — when the caller holds no grant, and every other entry is
        // returned untouched.
        const callerBrowserDevices = callerBrowserDeviceIds();
        const annotatedDevices = callerBrowserDevices.size === 0 || !Array.isArray(devices)
          ? devices
          : devices.map((device) =>
              isRecord(device)
                && typeof device.device_id === "string"
                && callerBrowserDevices.has(device.device_id)
                ? { ...device, hosts_caller_browser: true }
                : device);
        return rpcResult(id, callToolResult({
          ok: true,
          devices: annotatedDevices,
          ...(boundDeviceId
            ? {
                scope: "bound_device",
                bound_device_id: boundDeviceId,
                pairing_hint: "This automation principal is bound to one enrolled device and cannot add or revoke computers. To add a computer, run `herdr-mcp worker pair` on an already-enrolled computer and `herdr-mcp worker connect` on the new one.",
              }
            : {
                pairing_hint: "To add a computer, run `herdr-mcp worker pair` on an already-enrolled computer and `herdr-mcp worker connect` on the new one. A completely new first Worker must be bootstrapped before pairing. Present the pairing address, one-time code, exact expiry, and new-device command together.",
                revoke_hint: "To permanently revoke an enrolled computer, run `herdr-mcp worker revoke <device_id>` on an already-enrolled computer. Never revoke by display name.",
              }),
        }));
      } catch {
        return rpcResult(
          id,
          callToolResult({ ok: false, code: "device_registry_unavailable", retryable: true }, true),
        );
      }
    }

    const localMethod = name === "herdr_call" && typeof args.method === "string" ? args.method : null;
    // Reserved credentials must never reach workstation routing or its logs.
    if (name === "herdr_call" && (!localMethod || !isFleetControlMethod(localMethod))) {
      let supplied = args.params;
      if (typeof supplied === "string") {
        try { supplied = JSON.parse(supplied); } catch { /* Normal validation handles malformed JSON. */ }
      }
      if (isRecord(supplied) && "_controller_capability" in supplied) {
        return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", field: "_controller_capability" }, true));
      }
    }

    const plannerAction = localMethod === "herdr_mcp.planner_control.request" ? "request"
      : localMethod === "herdr_mcp.planner_control.claim" ? "claim" : null;
    if (localMethod && (isFleetControlMethod(localMethod) || plannerAction)) {
      if (args.device !== undefined) {
        return rpcResult(id, callToolResult({ ok: false, code: "device_selector_not_allowed", retryable: false, delivery_state: "not_delivered" }, true));
      }
      for (const key of Object.keys(args)) {
        if (key !== "method" && key !== "params") {
          return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", retryable: false, message: `unknown top-level argument '${key}'` }, true));
        }
      }
      let methodParams: Record<string, unknown> = {};
      if (typeof args.params === "string") {
        const raw = args.params.trim();
        if (raw) {
          try {
            const parsed = JSON.parse(raw);
            if (!isRecord(parsed)) throw new Error("not object");
            methodParams = parsed;
          } catch {
            return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", retryable: false, message: "params must be a JSON object" }, true));
          }
        }
      } else if (args.params !== undefined && args.params !== null) {
        if (!isRecord(args.params)) return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", retryable: false }, true));
        methodParams = args.params;
      }
      if (plannerAction) {
        const fields = plannerAction === "request"
          ? ["device_id", "endpoint_ref", "provider", "account_ref", "space_ref", "session_ref", "observation_generation"]
          : ["request_id", "claim_secret"];
        if (Object.keys(methodParams).some((key) => !fields.includes(key)) || fields.some((key) => !(key in methodParams))) {
          return rpcResult(id, callToolResult({ ok: false, code: "invalid_params" }, true));
        }
        try {
          const result = await deps.plannerControl?.(plannerAction, methodParams)
            ?? { ok: false, code: "planner_control_denied" };
          return rpcResult(id, callToolResult(result, result.ok === false));
        } catch {
          return rpcResult(id, callToolResult({ ok: false, code: "planner_control_unavailable" }, true));
        }
      }
      if (!isFleetControlMethod(localMethod)) throw new Error("invalid fleet method");
      const capability = methodParams._controller_capability;
      methodParams = { ...methodParams };
      delete methodParams._controller_capability;
      if (capability !== undefined && (typeof capability !== "string" || !capability || capability.length > 128)) {
        return rpcResult(id, callToolResult({ ok: false, code: "fleet_control_authorization_required" }, true));
      }
      const invalidParam = invalidFleetControlParam(localMethod, methodParams);
      if (invalidParam) {
        return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", retryable: false, field: invalidParam }, true));
      }
      if (!deps.fleetControl) {
        return rpcResult(id, callToolResult({ ok: false, code: "fleet_control_unsupported", retryable: false, delivery_state: "not_delivered" }, true));
      }
      try {
        const result = await deps.fleetControl(localMethod, methodParams, capability as string | undefined);
        return rpcResult(id, callToolResult(result, result.ok === false));
      } catch {
        return rpcResult(id, callToolResult({ ok: false, code: "fleet_control_unavailable", retryable: true, delivery_state: "not_delivered" }, true));
      }
    }

    // Edge-local pairing creation. The operation does not route through a
    // workstation, but the current MCP principal must already have explicit
    // Worker fleet-admin authority.
    if (localMethod === "herdr_mcp.device.pair") {
      if (args.device !== undefined) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "device_selector_not_allowed",
          message: "herdr_mcp.device.pair is Edge-local and does not accept a device selector; authorization comes from the current Worker fleet-admin principal rather than a routed workstation",
          retryable: false,
          delivery_state: "not_delivered",
          failure_layer: "edge_routing",
        }, true));
      }

      for (const key of Object.keys(args)) {
        if (key !== "method" && key !== "params") {
          return rpcResult(id, callToolResult({
            ok: false,
            code: "invalid_params",
            message: `unknown top-level argument '${key}'; herdr_call with method 'herdr_mcp.device.pair' only accepts 'method' and optional 'params'`,
            retryable: false,
            delivery_state: "not_delivered",
            failure_layer: "edge_routing",
          }, true));
        }
      }
      let methodParams: Record<string, unknown> = {};
      const rawParams = args.params;
      if (rawParams !== undefined && rawParams !== null) {
        if (typeof rawParams === "string") {
          const trimmed = rawParams.trim();
          if (trimmed.length > 0) {
            try {
              const parsed = JSON.parse(trimmed);
              if (isRecord(parsed)) {
                methodParams = parsed;
              } else {
                return rpcResult(
                  id,
                  callToolResult({ ok: false, code: "invalid_params", message: "params must be a JSON object" }, true),
                );
              }
            } catch {
              return rpcResult(
                id,
                callToolResult({ ok: false, code: "invalid_params", message: "params is not valid JSON" }, true),
              );
            }
          }
        } else if (isRecord(rawParams)) {
          methodParams = rawParams;
        } else {
          return rpcResult(
            id,
            callToolResult({ ok: false, code: "invalid_params", message: "params must be an object or a JSON object string" }, true),
          );
        }
      }

      const { extractDeviceIdFromArgs } = await import("./device-refs.js");
      if (extractDeviceIdFromArgs(args) || extractDeviceIdFromArgs(methodParams)) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "device_ref_not_allowed",
          message: "herdr_mcp.device.pair is Edge-local and does not accept workstation or pane refs",
          retryable: false,
          delivery_state: "not_delivered",
          failure_layer: "edge_routing",
        }, true));
      }

      for (const key of Object.keys(methodParams)) {
        if (key !== "ttl_seconds" && key !== "name") {
          return rpcResult(
            id,
            callToolResult({
              ok: false,
              code: "invalid_params",
              message: `unknown parameter '${key}'; allowed parameters for herdr_mcp.device.pair are 'ttl_seconds' and 'name'`,
              retryable: false,
            }, true),
          );
        }
      }

      let ttlSeconds: number | undefined;
      if (methodParams.ttl_seconds !== undefined) {
        if (
          typeof methodParams.ttl_seconds !== "number" ||
          !Number.isSafeInteger(methodParams.ttl_seconds) ||
          methodParams.ttl_seconds < 60 ||
          methodParams.ttl_seconds > 600
        ) {
          return rpcResult(
            id,
            callToolResult({
              ok: false,
              code: "invalid_pairing_ttl",
              message: "ttl_seconds must be a safe integer between 60 and 600 seconds",
              retryable: false,
            }, true),
          );
        }
        ttlSeconds = methodParams.ttl_seconds;
      }

      let pairingName: string | undefined;
      if (methodParams.name !== undefined) {
        if (
          typeof methodParams.name !== "string" ||
          methodParams.name.trim().length === 0 ||
          methodParams.name.length > 128
        ) {
          return rpcResult(
            id,
            callToolResult({
              ok: false,
              code: "invalid_device_name",
              message: "name must be a non-empty string up to 128 characters",
              retryable: false,
            }, true),
          );
        }
        pairingName = methodParams.name.trim();
      }

      if (!deps.createPairing) {
        return rpcResult(
          id,
          callToolResult({ ok: false, code: "pairing_unavailable", retryable: false }, true),
        );
      }
      try {
        const result = await deps.createPairing({ ttl_seconds: ttlSeconds, name: pairingName });
        if (!result.ok) {
          return rpcResult(
            id,
            callToolResult({ ok: false, code: result.code, retryable: false }, true),
          );
        }
        const expiresAt = new Date(result.expires_at_ms).toISOString();
        return rpcResult(
          id,
          callToolResult({
            ok: true,
            pairing_id: result.pairing_id,
            code: result.code,
            expires_at_ms: result.expires_at_ms,
            expires_at: expiresAt,
            ttl_seconds: ttlSeconds ?? 600,
            pairing_address: result.pairing_address,
            worker_origin: result.worker_origin,
            new_device_command: `herdr-mcp worker connect "${result.pairing_address}"`,
            instructions: `This one-time pairing expires at ${expiresAt}. Run on the new computer: herdr-mcp worker connect "${result.pairing_address}" and enter verification code ${result.code} only when the visible CLI prompt asks for it.`,
          }),
        );
      } catch {
        return rpcResult(
          id,
          callToolResult({ ok: false, code: "pairing_create_failed", retryable: true }, true),
        );
      }
    }

    // Edge-local fleet-admin revoke: permanently revoke one enrolled immutable device
    // identity without requiring any workstation to be online. This stays under
    // the existing herdr_call public tool, so it does not change contract epoch
    // or tool count.
    if (localMethod === "herdr_mcp.device.revoke") {
      for (const key of Object.keys(args)) {
        if (key !== "method" && key !== "params") {
          return rpcResult(id, callToolResult({
            ok: false,
            code: "invalid_params",
            message: `unknown top-level argument '${key}'; herdr_call with method 'herdr_mcp.device.revoke' only accepts 'method' and 'params'`,
            retryable: false,
            delivery_state: "not_delivered",
            failure_layer: "edge_routing",
          }, true));
        }
      }

      let methodParams: Record<string, unknown> = {};
      const rawParams = args.params;
      if (typeof rawParams === "string") {
        const trimmed = rawParams.trim();
        if (trimmed.length > 0) {
          try {
            const parsed = JSON.parse(trimmed);
            if (!isRecord(parsed)) {
              return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", message: "params must be a JSON object" }, true));
            }
            methodParams = parsed;
          } catch {
            return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", message: "params is not valid JSON" }, true));
          }
        }
      } else if (isRecord(rawParams)) {
        methodParams = rawParams;
      } else {
        return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", message: "params must be an object or a JSON object string" }, true));
      }

      for (const key of Object.keys(methodParams)) {
        if (key !== "device_id" && key !== "confirm") {
          return rpcResult(id, callToolResult({
            ok: false,
            code: "invalid_params",
            message: `unknown parameter '${key}'; allowed parameters for herdr_mcp.device.revoke are 'device_id' and 'confirm'`,
            retryable: false,
          }, true));
        }
      }

      if (typeof methodParams.device_id !== "string") {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "invalid_device_id",
          message: "device_id must be one immutable enrolled device id",
          retryable: false,
        }, true));
      }
      const deviceId = normalizeDeviceId(methodParams.device_id);
      if (!deviceId) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "invalid_device_id",
          message: "device_id must be a canonical dev_<26-character ULID> identity; display names are not accepted",
          retryable: false,
        }, true));
      }
      if (methodParams.confirm !== true) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "confirmation_required",
          message: "permanent device revoke requires confirm=true",
          retryable: false,
          delivery_state: "not_delivered",
        }, true));
      }
      if (!deps.revokeDevice) {
        return rpcResult(id, callToolResult({ ok: false, code: "device_revoke_unavailable", retryable: false }, true));
      }
      try {
        const result = await deps.revokeDevice(deviceId);
        if (!result.ok) {
          return rpcResult(id, callToolResult({
            ok: false,
            code: result.code,
            retryable: result.retryable ?? false,
          }, true));
        }
        return rpcResult(id, callToolResult({
          ok: true,
          device_id: result.device_id,
          revoked: true,
          revoked_at_ms: result.revoked_at_ms,
          message: "Device authorization permanently revoked. Its old credential cannot reconnect; re-enrollment requires a new pairing and device identity.",
        }));
      } catch {
        return rpcResult(id, callToolResult({ ok: false, code: "device_revoke_failed", retryable: true }, true));
      }
    }

    if (localMethod === "herdr_mcp.connector.approve" || localMethod === "herdr_mcp.connector.revoke") {
      if (args.device !== undefined) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "device_selector_not_allowed",
          message: `${localMethod} is Edge-local and does not accept a device selector`,
          retryable: false,
          delivery_state: "not_delivered",
          failure_layer: "edge_routing",
        }, true));
      }
      for (const key of Object.keys(args)) {
        if (key !== "method" && key !== "params") {
          return rpcResult(id, callToolResult({
            ok: false,
            code: "invalid_params",
            message: `unknown top-level argument '${key}'; ${localMethod} only accepts 'method' and 'params'`,
            retryable: false,
          }, true));
        }
      }
      let methodParams: Record<string, unknown> = {};
      const rawParams = args.params;
      if (typeof rawParams === "string") {
        try {
          const parsed = rawParams.trim() ? JSON.parse(rawParams) : {};
          if (!isRecord(parsed)) throw new Error("not_object");
          methodParams = parsed;
        } catch {
          return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", message: "params must be a JSON object" }, true));
        }
      } else if (isRecord(rawParams)) {
        methodParams = rawParams;
      } else if (rawParams !== undefined && rawParams !== null) {
        return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", message: "params must be an object or JSON object string" }, true));
      }

      if (localMethod === "herdr_mcp.connector.approve") {
        for (const key of Object.keys(methodParams)) {
          if (key !== "request_id" && key !== "code") {
            return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", message: `unknown parameter '${key}'` }, true));
          }
        }
        const requestId = typeof methodParams.request_id === "string" ? methodParams.request_id.trim() : "";
        const code = typeof methodParams.code === "string" ? methodParams.code.trim() : "";
        if (!requestId || requestId.length > 256 || !/^\d{6}$/.test(code)) {
          return rpcResult(id, callToolResult({ ok: false, code: "invalid_connector_approval", retryable: false }, true));
        }
        if (!deps.approveConnector) {
          return rpcResult(id, callToolResult({ ok: false, code: "connector_approval_unavailable", retryable: false }, true));
        }
        const result = await deps.approveConnector({ request_id: requestId, code });
        if (!result.ok) return rpcResult(id, callToolResult({ ok: false, code: result.code, retryable: false }, true));
        return rpcResult(id, callToolResult({
          ok: true,
          action: "connector_approve",
          client_id: result.client_id,
          approved_at_ms: result.approved_at_ms,
          message: "Connector grant approved. The waiting authorization page can now complete the PKCE redirect.",
        }));
      }

      for (const key of Object.keys(methodParams)) {
        if (key !== "connector_id" && key !== "confirm") {
          return rpcResult(id, callToolResult({ ok: false, code: "invalid_params", message: `unknown parameter '${key}'` }, true));
        }
      }
      const connectorId = typeof methodParams.connector_id === "string" ? methodParams.connector_id.trim() : "";
      if (!/^conn_[A-Za-z0-9_-]{8,128}$/.test(connectorId)) {
        return rpcResult(id, callToolResult({ ok: false, code: "invalid_connector_id", retryable: false }, true));
      }
      if (methodParams.confirm !== true) {
        return rpcResult(id, callToolResult({ ok: false, code: "confirmation_required", message: "connector revoke requires confirm=true", retryable: false }, true));
      }
      if (!deps.revokeConnector) {
        return rpcResult(id, callToolResult({ ok: false, code: "connector_revoke_unavailable", retryable: false }, true));
      }
      const result = await deps.revokeConnector(connectorId);
      if (!result.ok) return rpcResult(id, callToolResult({ ok: false, code: result.code, retryable: false }, true));
      return rpcResult(id, callToolResult({
        ok: true,
        action: "connector_revoke",
        connector_id: connectorId,
        revoked: true,
        message: "Connector instance revoked. Existing access/refresh credentials for this connector identity are fenced immediately.",
      }));
    }

    if (localMethod === "herdr_mcp.connector.webchat_control.set") {
      return rpcResult(id, callToolResult({
        ok: false,
        code: "connector_owner_device_required",
        message: "WebChat Control grants can be changed only by an enrolled owner device.",
        retryable: false,
        delivery_state: "not_delivered",
      }, true));
    }

    if (localMethod === "herdr_mcp.connector.page_assist.set") {
      return rpcResult(id, callToolResult({
        ok: false,
        code: "connector_owner_device_required",
        message: "Page Assist grants can be changed only by an enrolled owner device.",
        retryable: false,
        delivery_state: "not_delivered",
      }, true));
    }

    // Edge-owned administration namespaces stay fail-closed at the Edge.
    // Other herdr_mcp.* methods route to the selected workstation, whose local
    // registry is the authority and rejects unknown local methods before the
    // Herdr core socket is ever called.
    if (localMethod !== null && isEdgeReservedPrivateMethod(localMethod)) {
      return rpcResult(id, callToolResult({
        ok: false,
        code: "unknown_method",
        message: `${localMethod} is not a known Edge-authority herdr_mcp private method and was not forwarded to a workstation.`,
        retryable: false,
        delivery_state: "not_delivered",
        failure_layer: "edge_routing",
        route: "unsupported",
        next_surface: "herdr_methods",
      }, true));
    }

    // The generic herdr_call path (page-scoped methods, browser methods, agent
    // tasks, exec, …) accepts only the published top-level fields plus the
    // deliberate Edge relay `idempotency_key`. Reject anything else instead of
    // forwarding an unvalidated envelope to the runtime.
    if (name === "herdr_call") {
      for (const key of Object.keys(args)) {
        if (HERDR_CALL_TOP_LEVEL_ARGS.has(key)) continue;
        return rpcResult(id, callToolResult({
          ok: false,
          code: "invalid_params",
          retryable: false,
          delivery_state: "not_delivered",
          failure_layer: "edge_routing",
          message: `unknown top-level argument '${key}'; herdr_call only accepts 'method', 'params', optional 'device', optional 'idempotency_key' and optional 'client_request_id'`,
        }, true));
      }
      if (args.params !== undefined && args.params !== null) {
        if (typeof args.params === "string") {
          const trimmed = args.params.trim();
          if (trimmed.length > 0) {
            let parsedParams: unknown;
            try {
              parsedParams = JSON.parse(trimmed);
            } catch (error) {
              return rpcResult(id, callToolResult({
                ok: false,
                code: "invalid_params_json",
                retryable: false,
                delivery_state: "not_delivered",
                failure_layer: "edge_routing",
                field: "params",
                message: error instanceof Error ? error.message : "herdr_call params must be valid JSON",
              }, true));
            }
            if (!isRecord(parsedParams)) {
              return rpcResult(id, callToolResult({
                ok: false,
                code: "invalid_params",
                retryable: false,
                delivery_state: "not_delivered",
                failure_layer: "edge_routing",
                field: "params",
                message: "herdr_call params must decode to an object",
              }, true));
            }
          }
        } else if (!isRecord(args.params)) {
          return rpcResult(id, callToolResult({
            ok: false,
            code: "invalid_params",
            retryable: false,
            delivery_state: "not_delivered",
            failure_layer: "edge_routing",
            field: "params",
            message: "herdr_call params must decode to an object",
          }, true));
        }
      }
    }
    if (args.idempotency_key !== undefined && !validRelayIdempotencyKey(args.idempotency_key)) {
      return rpcResult(id, callToolResult({
        ok: false,
        code: "invalid_params",
        retryable: false,
        delivery_state: "not_delivered",
        field: "idempotency_key",
        message: `idempotency_key must be a non-empty string of at most ${MAX_RELAY_IDEMPOTENCY_KEY_LEN} characters, without leading or trailing whitespace and without control characters (the relay link rejects the same shapes)`,
      }, true));
    }

    const selectorValue = args.device;
    if (selectorValue !== undefined && typeof selectorValue !== "string") {
      return rpcError(id, -32602, "Invalid params", { reason: "device must be a string" });
    }
    const isPageAssistPrivateMethod = isPageScopedLocalMethod(localMethod);
    const isBrowserPrivateMethod = typeof localMethod === "string"
      && localMethod.startsWith("herdr_mcp.browser_")
      && !isPageAssistPrivateMethod;
    const isAgentTaskCaller = name === "herdr_prompt"
      || localMethod === "herdr_mcp.agent.task.dispatch";
    // The WebChat control grant projection keeps PR #698's dispatch-only
    // contract: `webchat_authorization` / `browser_caller_session` may cover the
    // wider caller predicate above, but legacy `herdr_prompt` must not gain new
    // trace authority (its forwarded trace shape is unchanged).
    const isWebchatControlGrantCaller = isBrowserPrivateMethod
      || (name === "herdr_call" && localMethod === "herdr_mcp.agent.task.dispatch");
    if (isBrowserPrivateMethod || isPageAssistPrivateMethod) {
      if (typeof selectorValue !== "string" || selectorValue.trim().length === 0) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "device_required",
          retryable: false,
          delivery_state: "not_delivered",
          failure_layer: "edge_routing",
          next_action: "retry the browser operation with an explicit enrolled device selector",
        }, true));
      }
    }

    const explicitTextDevice = localMethod === "herdr_mcp.text.read" || localMethod === "herdr_mcp.text.write";
    if (explicitTextDevice) {
      if (typeof selectorValue !== "string" || selectorValue.trim().length === 0) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "device_required",
          retryable: false,
          delivery_state: "not_delivered",
          failure_layer: "edge_routing",
          next_action: "retry the text transfer with an explicit enrolled device selector",
        }, true));
      }
      const { extractDeviceIdFromArgs } = await import("./device-refs.js");
      if (extractDeviceIdFromArgs(args)) {
        return rpcResult(id, callToolResult({
          ok: false,
          code: "device_ref_not_allowed",
          retryable: false,
          delivery_state: "not_delivered",
          failure_layer: "edge_routing",
          next_action: "remove pane/workspace refs from text-transfer params and use only the explicit device selector",
        }, true));
      }
    }
    const requestId = newRequestId();
    const requestOpClass = classifyRequestOp(name, args);
    const boundAutomationDevice = deps.client?.automationDeviceId ?? null;
    let route: DeviceRouteResult;
    let usedCanonicalFastRoute = false;
    try {
      if (boundAutomationDevice) {
        const crossDeviceDecision = await evaluateCrossDeviceGrant({
          id,
          requestId,
          tool: name,
          args,
          selectorValue,
          boundDeviceId: boundAutomationDevice,
          opClass: requestOpClass,
          deps,
          callerBrowserDevices: callerBrowserDeviceIds,
        });
        if (crossDeviceDecision.kind === "deny") {
          return crossDeviceDecision.response;
        }
        if (crossDeviceDecision.kind === "allow") {
          route = crossDeviceDecision.route;
          usedCanonicalFastRoute = false;
        } else {
          const fast = canonicalDeviceRouteCandidate(boundAutomationDevice, args);
          if (fast !== null) {
            route = fast;
            usedCanonicalFastRoute = fast.ok;
          } else {
            route = await deps.resolveDevice!(boundAutomationDevice, args);
          }
        }
      } else {
        const fast = canonicalDeviceRouteCandidate(selectorValue, args);
        if (fast !== null) {
          route = fast;
          usedCanonicalFastRoute = fast.ok;
        } else {
          route = deps.resolveDevice
            ? await deps.resolveDevice(selectorValue, args)
            : {
                ok: true,
                device_id: null,
                workstation_id: workstationId,
                routing_reason: "legacy_default_device",
              };
        }
      }
    } catch {
      return rpcResult(
        id,
        callToolResult({ ok: false, code: "device_registry_unavailable", retryable: true }, true),
      );
    }
    if (!route.ok) return routeErrorResponse(id, args, route, deps.client, callerBrowserDeviceIds());

    // Capture the narrowed route identity before the retry loop mutates `route`;
    // callbacks below must not rely on TypeScript preserving a narrowing across
    // that later assignment.
    const initialRouteDeviceId = route.device_id;

    // Unwrap device-aware opaque refs before forwarding to the runtime;
    // the runtime contract remains epoch 2 without device metadata.
    const { unwrapDeviceRefsLossless, wrapResultWithDevice } = await import("./device-refs.js");
    const unwrapped = unwrapDeviceRefsLossless(args);
    if (!unwrapped.ok) {
      return rpcResult(id, callToolResult({
        ok: false,
        code: "invalid_params",
        retryable: false,
        delivery_state: "not_delivered",
        failure_layer: "edge_routing",
        field: "params",
        message: unwrapped.reason,
      }, true));
    }
    const normalized = normalizeRemoteHerdrCallArgs(unwrapped.args);
    if (!normalized.ok) {
      return rpcResult(id, callToolResult({
        ok: false,
        code: "invalid_params",
        retryable: false,
        delivery_state: "not_delivered",
        failure_layer: "edge_routing",
        field: "params",
        message: normalized.reason,
      }, true));
    }
    const runtimeArgs = normalized.args;
    // runtimeArgs already strips device and binding fields

    const now = deps.now?.() ?? Date.now();
    const opClass = classifyRequestOp(name, runtimeArgs);
    const idempotencyKey = validRelayIdempotencyKey(runtimeArgs.idempotency_key)
      ? runtimeArgs.idempotency_key
      : undefined;
    // A Page Assist endpoint grant implies WebChat control for every provider
    // on that exact device+endpoint (provider "*"). Derived at forward time, so
    // existing Page Assist grants work without migration and Page Assist deny
    // revokes it; explicitly issued per-provider grants are unaffected.
    //
    // The projection is gated by the dispatch-only caller predicate
    // (`isWebchatControlGrantCaller`), so `agent.task.dispatch` receives the
    // grants its parent-session binder reads while legacy `herdr_prompt` keeps
    // its previous trace shape. The projection stays device-scoped to the
    // routed device; this does not mint, widen, or persist any grant.
    // Both grant projections below are functions of the routed device, never of
    // the seed route alone: the `device_route_unverified` retry replaces `route`
    // with the authoritative registry answer and re-projects from that device, so
    // a seed device's grants can never travel with a call executed elsewhere.
    const projectWebchatControlGrants = (deviceId: string | null | undefined) => {
      const projected: Array<{ endpoint_ref: string; provider: string; account_ref: string }> = [];
      if (!isWebchatControlGrantCaller || !deviceId) return projected;
      const seen = new Set<string>();
      const push = (grant: { endpoint_ref: string; provider: string; account_ref: string }) => {
        const key = `${grant.endpoint_ref}\u0000${grant.provider}\u0000${grant.account_ref}`;
        if (seen.has(key) || projected.length >= 32) return;
        seen.add(key);
        projected.push(grant);
      };
      for (const grant of deps.client?.webchatControlGrants ?? []) {
        if (grant.device_id !== deviceId) continue;
        push({ endpoint_ref: grant.endpoint_ref, provider: grant.provider, account_ref: grant.account_ref });
      }
      for (const grant of deps.client?.pageAssistGrants ?? []) {
        if (grant.device_id !== deviceId) continue;
        // A wildcard Page Assist endpoint must never derive a wildcard
        // provider/account grant, which would widen it into device scope.
        // Skip the row entirely; concrete endpoints still derive their grant.
        if (grant.endpoint_ref === "*") continue;
        push({ endpoint_ref: grant.endpoint_ref, provider: "*", account_ref: "*" });
      }
      return projected;
    };
    const projectPageAssistGrants = (deviceId: string | null | undefined) => isPageAssistPrivateMethod && deviceId
      ? (deps.client?.pageAssistGrants ?? [])
        .filter((grant) => grant.device_id === deviceId)
        .map((grant) => ({ endpoint_ref: grant.endpoint_ref }))
      : [];
    // #774: only a routed `herdr_mcp.agent.task.dispatch` runs the caller's
    // source-turn binder, so only it needs the non-secret fact that the caller
    // browser is on another enrolled device. Absent means same-device or
    // unknown and leaves the runtime on its current behavior; no device or
    // account identifier travels, and browser methods and legacy `herdr_prompt`
    // keep their trace shape.
    const callerBrowserOnOtherDevice = (deviceId: string | null | undefined) => {
      if (name !== "herdr_call" || localMethod !== "herdr_mcp.agent.task.dispatch") return false;
      if (!deviceId) return false;
      const callerBrowserDevices = callerBrowserDeviceIds();
      return callerBrowserDevices.size > 0 && !callerBrowserDevices.has(deviceId);
    };
    const webchatControlGrants = projectWebchatControlGrants(initialRouteDeviceId);
    const pageAssistGrants = projectPageAssistGrants(initialRouteDeviceId);
    const callerBrowserOnOtherRouteDevice = callerBrowserOnOtherDevice(initialRouteDeviceId);
    const webchatAuthorization = (isBrowserPrivateMethod || isAgentTaskCaller)
      && deps.client?.connectorId
      && Number.isSafeInteger(deps.client.grantGeneration)
      && Number(deps.client.grantGeneration) > 0
      ? {
          // Wire stays three-field (principal_ref, connector_id,
          // grant_generation): the display-only platform_account never rides
          // the authorization header, so old runtimes keep accepting it.
          principal_ref: `connector:${deps.client.connectorId}`,
          connector_id: deps.client.connectorId,
          grant_generation: Number(deps.client.grantGeneration),
        }
      : null;
    const browserCallerSession = (isBrowserPrivateMethod || isAgentTaskCaller) && openaiSession
      ? { provider: "chatgpt", opaque_session_id: openaiSession }
      : null;
    // The short-window read dedupe key is a device-scoped identity, not just a
    // coalescing hint: the WorkstationDO replays an in-flight/recent read
    // completion keyed by it and wraps the reply with the *current*
    // `routeDeviceId`, so a key built for one routed device must never be reused
    // after the route changes to another device. Built from an explicit device so
    // the authoritative route retry below can recompute it with the same fields.
    const buildReadDedupeKey = async (deviceId: string | null | undefined) => opClass === "read"
      ? `read_${await sha256Hex(JSON.stringify(stableDedupeValue({
          op: name,
          args: runtimeArgs,
          route_device_id: deviceId ?? null,
          connector_id: deps.client?.connectorId ?? null,
          grant_generation: deps.client?.grantGeneration ?? null,
          auth_source: deps.client?.authSource ?? null,
          automation_device_id: deps.client?.automationDeviceId ?? null,
          webchat_control_grants: projectWebchatControlGrants(deviceId),
          page_assist_grants: projectPageAssistGrants(deviceId),
          browser_caller_session: browserCallerSession,
        })))}`
      : undefined;
    const readDedupeKey = await buildReadDedupeKey(route.device_id);
    const requestedToolTimeoutMs =
      typeof runtimeArgs.timeout_ms === "number" && Number.isFinite(runtimeArgs.timeout_ms)
        ? Math.max(1, runtimeArgs.timeout_ms)
        : undefined;

    // Relay idempotency binding: the WorkstationDO scopes the replay ledger to
    // the authenticated principal/connector generation and routed device, and
    // only replays when this canonical request hash matches. Page-scoped
    // completions additionally require the caller to still hold the endpoint
    // grant. Built once here so every retry attempt reuses the same binding.
    const pageScopedEndpointRef = pageScopedEndpointRefOf(runtimeArgs);
    const grantGeneration = deps.client?.grantGeneration;
    const replayBinding: ReplayBinding | undefined = idempotencyKey === undefined
      ? undefined
      : {
          requestHash: await replayRequestHash(name, runtimeArgs),
          ...(pageScopedEndpointRef !== undefined ? { pageScopedEndpointRef } : {}),
          ...(Number.isSafeInteger(grantGeneration) && Number(grantGeneration) > 0
            ? { grantGeneration: Number(grantGeneration) }
            : {}),
        };
    const browserSessionCreate = name === "herdr_call"
      && runtimeArgs.method === "herdr_mcp.browser_session.create";
    const effectiveToolTimeoutMs = requestedToolTimeoutMs
      ?? (name === "herdr_exec" ? HERDR_EXEC_DEFAULT_TOOL_TIMEOUT_MS : undefined);
    const requestBudgetMs = effectiveToolTimeoutMs === undefined
      ? (browserSessionCreate ? MAX_REQUEST_TIMEOUT_MS : deps.limits.requestTimeoutMs)
      : Math.min(
          MAX_REQUEST_TIMEOUT_MS,
          Math.max(deps.limits.requestTimeoutMs, effectiveToolTimeoutMs + REQUEST_SETTLEMENT_GRACE_MS),
        );
    const internal: InternalForwardRequest = {
      kind: "request",
      requestId,
      resourcePrincipalRef: await resourcePrincipalRef(deps.client),
      op: name,
      opClass,
      args: runtimeArgs,
      deadlineMs: now + requestBudgetMs,
      contractEpoch: RUNTIME_EXECUTION_CONTRACT.contract_epoch,
      contractHash: RUNTIME_EXECUTION_CONTRACT.contract_hash,
      idempotencyKey,
      ...(replayBinding !== undefined ? { replayBinding } : {}),
      readDedupeKey,
      ...(route.device_id ? { routeDeviceId: route.device_id } : {}),
      ...(route.execution_fence ? { executionFence: route.execution_fence } : {}),
      ...(webchatControlGrants.length > 0 || pageAssistGrants.length > 0 || webchatAuthorization || browserCallerSession || callerBrowserOnOtherRouteDevice
        ? {
          trace: {
            ...(callerBrowserOnOtherRouteDevice ? { caller_browser_on_other_device: true } : {}),
            ...(webchatControlGrants.length > 0 ? { webchat_control_grants: webchatControlGrants } : {}),
            ...(pageAssistGrants.length > 0 ? { page_assist_grants: pageAssistGrants } : {}),
            ...(webchatAuthorization ? { webchat_authorization: webchatAuthorization } : {}),
            ...(browserCallerSession ? { browser_caller_session: browserCallerSession } : {}),
          },
        }
        : {}),
    };

    deps.logger.warn("mcp.tools_call.forward", {
      requestId,
      workstationId: route.workstation_id,
      deviceId: route.device_id,
      routingReason: route.routing_reason,
      op: name,
      opClass,
      clientKind: isOpenAiDiscoverClient(deps.client) ? "openai-mcp" : "other",
      connectorBound: Boolean(deps.client?.connectorId),
      connectorId: deps.client?.connectorId ?? null,
      platformAccountLabeled: Boolean(deps.client?.platformAccount),
      grantGeneration: deps.client?.grantGeneration ?? null,
      authSource: deps.client?.authSource ?? null,
      contractEpoch: publicContract.contract_epoch,
      contractHash: publicContract.contract_hash,
    });

    let activeRequestId = requestId;
    let activeInternal = internal;
    let forwarded: ForwardEnvelope | undefined;
    for (let attempt = 0; attempt <= GENERATION_SUPERSEDE_RETRY_BACKOFF_MS.length; attempt += 1) {
      let response: Response;
      try {
        response = await deps.forward(deps.getStub(route.workstation_id), JSON.stringify(activeInternal));
      } catch (error) {
        return rpcResult(
          id,
          callToolResult(
            {
              ok: false,
              code: "edge_forward_failed",
              retryable: true,
              delivery_state: "not_delivered",
              message: String(error),
              request_id: activeRequestId,
              workstation_id: route.workstation_id,
            },
            true,
          ),
        );
      }

      try {
        forwarded = (await response.json()) as ForwardEnvelope;
      } catch {
        const transientHttp = transientEdgeHttpStatus(response.status);
        if (transientHttp && opClass === "read" && attempt < TRANSIENT_EDGE_HTTP_RETRY_BACKOFF_MS.length) {
          const retryRequestId = newRequestId();
          const retryDelayMs = transientEdgeHttpRetryDelay(response, attempt, deps.now?.() ?? Date.now());
          deps.logger.warn("mcp.tools_call.edge_http_retry", {
            requestId: activeRequestId,
            retryRequestId,
            workstationId: route.workstation_id,
            deviceId: route.device_id,
            op: name,
            opClass,
            httpStatus: response.status,
            attempt: attempt + 1,
            retryDelayMs,
          });
          await waitMs(retryDelayMs);
          activeRequestId = retryRequestId;
          activeInternal = { ...activeInternal, requestId: retryRequestId };
          continue;
        }
        const hintedRetryAfterMs = transientHttp
          ? retryAfterMs(response, deps.now?.() ?? Date.now())
          : undefined;
        return rpcResult(
          id,
          callToolResult(
            {
              ok: false,
              code: transientHttp ? "edge_http_transient" : "invalid_edge_response",
              retryable: transientHttp && opClass === "read",
              delivery_state: "delivery_unknown",
              ...(transientHttp ? { http_status: response.status } : {}),
              ...(hintedRetryAfterMs !== undefined ? { retry_after_ms: hintedRetryAfterMs } : {}),
              message: transientHttp
                ? (opClass === "read"
                    ? "temporary Edge HTTP failure; retrying this read is safe"
                    : "temporary Edge HTTP failure; mutation delivery is unknown — inspect state before replay")
                : null,
              request_id: activeRequestId,
              workstation_id: route.workstation_id,
            },
            true,
          ),
        );
      }

      const retryError = forwardEnvelopeError(forwarded);
      if (
        usedCanonicalFastRoute
        && retryError?.code === "device_route_unverified"
        && deps.resolveDevice
      ) {
        let authoritative: DeviceRouteResult;
        try {
          authoritative = await deps.resolveDevice(boundAutomationDevice ?? selectorValue, args);
        } catch {
          return rpcResult(id, callToolResult({ ok: false, code: "device_registry_unavailable", retryable: true }, true));
        }
        if (!authoritative.ok) return routeErrorResponse(id, args, authoritative, deps.client, callerBrowserDeviceIds());
        const retryRequestId = newRequestId();
        deps.logger.warn("mcp.tools_call.route_fence_bootstrap", {
          requestId: activeRequestId,
          retryRequestId,
          deviceId: authoritative.device_id,
          workstationId: authoritative.workstation_id,
        });
        route = authoritative;
        usedCanonicalFastRoute = false;
        activeRequestId = retryRequestId;
        // The authoritative route may name a different device than the seed
        // route (a canonical id the registry no longer maps to its own
        // workstation). Recompute both device-scoped grant projections from it
        // so the seed device's grants never travel with a call the workstation
        // executes for another device. Connector authorization and caller
        // session are device-independent and are carried over unchanged.
        const authoritativeWebchatControlGrants = projectWebchatControlGrants(route.device_id);
        const authoritativePageAssistGrants = projectPageAssistGrants(route.device_id);
        const authoritativeCallerBrowserOnOtherDevice = callerBrowserOnOtherDevice(route.device_id);
        const authoritativeTrace: InternalForwardRequest["trace"] = {
          ...(authoritativeCallerBrowserOnOtherDevice ? { caller_browser_on_other_device: true } : {}),
          ...(authoritativeWebchatControlGrants.length > 0 ? { webchat_control_grants: authoritativeWebchatControlGrants } : {}),
          ...(authoritativePageAssistGrants.length > 0 ? { page_assist_grants: authoritativePageAssistGrants } : {}),
          ...(webchatAuthorization ? { webchat_authorization: webchatAuthorization } : {}),
          ...(browserCallerSession ? { browser_caller_session: browserCallerSession } : {}),
        };
        activeInternal = {
          ...activeInternal,
          requestId: retryRequestId,
          ...(route.device_id ? { routeDeviceId: route.device_id } : { routeDeviceId: undefined }),
          ...(authoritativeTrace && Object.keys(authoritativeTrace).length > 0
            ? { trace: authoritativeTrace }
            : { trace: undefined }),
          // The dedupe key is device-scoped too: replaying a completion cached
          // for the seed device under a route to the authoritative device would
          // wrap another device's read result in this call's reply.
          readDedupeKey: await buildReadDedupeKey(route.device_id),
          ...(route.execution_fence ? { executionFence: route.execution_fence } : { executionFence: undefined }),
        };
        forwarded = undefined;
        continue;
      }
      if (attempt < GENERATION_SUPERSEDE_RETRY_BACKOFF_MS.length && generationSupersededRetry(retryError)) {
        const retryRequestId = newRequestId();
        const retryDelayMs = generationSupersededRetryDelay(retryError, attempt);
        deps.logger.warn("mcp.tools_call.generation_retry", {
          requestId: activeRequestId,
          retryRequestId,
          workstationId: route.workstation_id,
          deviceId: route.device_id,
          op: name,
          opClass,
          attempt: attempt + 1,
          retryDelayMs,
        });
        await waitMs(retryDelayMs);
        activeRequestId = retryRequestId;
        activeInternal = { ...activeInternal, requestId: retryRequestId };
        continue;
      }
      break;
    }

    if (!forwarded) {
      return rpcResult(
        id,
        callToolResult(
          {
            ok: false,
            code: "invalid_edge_response",
            retryable: false,
            delivery_state: "delivery_unknown",
            request_id: activeRequestId,
            workstation_id: route.workstation_id,
          },
          true,
        ),
      );
    }

    if (forwarded.status === "ok" && forwarded.completion?.status === "ok") {
      // For device-routed calls, wrap workspace/pane ids into device-aware opaque refs
      // so follow-up calls retain affinity without trusting arbitrary path strings.
      const wrapped = wrapResultWithDevice(
        forwarded.completion.result,
        route.device_id,
        route.device_name ?? forwarded.route_device_name,
      );
      return rpcResult(
        id,
        annotateConnectorDenial(
          normalizeSuccessfulToolResult(stripDeprecatedInspectFields(wrapped, name), name, args),
          deps.client,
        ),
      );
    }
    if (forwarded.status === "ok" && forwarded.completion?.status === "error") {
      return rpcResult(id, annotateConnectorDenial(relayErrorToolResult(forwarded.completion.error, activeRequestId, route.workstation_id, deps), deps.client));
    }
    if (forwarded.status === "error" && forwarded.error) {
      return rpcResult(id, annotateConnectorDenial(relayErrorToolResult(forwarded.error, activeRequestId, route.workstation_id, deps), deps.client));
    }
    return rpcResult(
      id,
      callToolResult(
        {
          ok: false,
          code: "invalid_edge_response",
          retryable: false,
          delivery_state: "delivery_unknown",
          request_id: activeRequestId,
          workstation_id: route.workstation_id,
        },
        true,
      ),
    );
  }

  return rpcError(id, -32601, "Method not found");
}
