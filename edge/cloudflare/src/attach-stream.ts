/**
 * attach-stream.ts — Edge `attach_stream_v1` schema, capability negotiation,
 * error/close reason table, and strict frame encode/decode/validation.
 *
 * Wire-identical TypeScript counterpart of `crates/herdr-relay/src/attach_stream.rs`,
 * driven by the shared fixture `tests/fixtures/attach-stream-v1-shared.json`.
 * Pure schema & validation layer only: owns no WebSocket, Durable Object,
 * Link transport, or Core socket wiring (those land in slices A6-1+).
 *
 * Simplified personal-use ownership model (per H1-A6 decisions):
 * - Single owner principal; auth reuses existing owner OAuth session and
 *   existing device credential/route/revocation.
 * - Read/observe works on all terminals; write is restricted to herdr-mcp-created
 *   (receipt) terminals with a single writer lease at a time.
 * - Enabled by default with one global kill switch (`edge_enabled`); no
 *   multi-user grant, role-table, or canary cohort schemas.
 */

import {
  DEFAULT_MAX_FRAME_BYTES,
  MAX_CAPABILITY_LEN,
  utf8ByteLength,
} from "./canonical-imports.js";
import type { DeliveryState } from "./canonical-imports.js";

// ─────────────────────────────────────────────────────────────────────────────
// Constants & Hard Caps
// ─────────────────────────────────────────────────────────────────────────────

export const ATTACH_STREAM_PROTOCOL_VERSION = 1 as const;
export const ATTACH_STREAM_PROTOCOL_VERSION_STRING = "1";
export const ATTACH_STREAM_CAPABILITY_NAME = "attach_stream_v1";

export const ABSOLUTE_MAX_ATTACH_FRAME_BYTES = DEFAULT_MAX_FRAME_BYTES; // 1 MiB
export const DEFAULT_MAX_ATTACH_FRAME_BYTES = 65_536; // 64 KiB
export const MIN_ATTACH_FRAME_BYTES = 4_096; // 4 KiB
export const DEFAULT_MAX_INPUT_RATE_BPS = 65_536;
export const MIN_INPUT_RATE_BPS = 1_024;
export const ABSOLUTE_MAX_INPUT_RATE_BPS = 262_144;
export const DEFAULT_MAX_CONCURRENT_STREAMS = 4;
export const ABSOLUTE_MAX_CONCURRENT_STREAMS = 16;
export const DEFAULT_MAX_LIFETIME_MS = 1_800_000; // 30 minutes
export const DEFAULT_IDLE_TIMEOUT_MS = 300_000; // 5 minutes
export const MAX_CREDIT_BYTES = 4_194_304; // 4 MiB

export const MAX_STREAM_ID_LEN = 128;
export const MAX_OBJECT_GENERATION_LEN = 256;
export const MAX_TERMINAL_ADDRESS_LEN = 128;
export const MAX_CLOSE_MESSAGE_LEN = 512;
export const MAX_FACTS_REASON_LEN = 128;

const CANONICAL_MAX_DEPTH = 16;
const CHECKSUM_PREFIX = "crc32:";
const CHECKSUM_RE = /^crc32:[0-9a-f]{8}$/;
const STREAM_ID_RE = /^[A-Za-z0-9][A-Za-z0-9._:-]*$/;
const OBJECT_GEN_RE = /^[A-Za-z0-9][A-Za-z0-9._:/-]*$/;
const TERMINAL_ADDR_RE = /^[A-Za-z0-9][A-Za-z0-9._:/-]*$/;
const STRICT_UINT_RE = /^(?:0|[1-9][0-9]*)$/;
const I32_MIN = -2_147_483_648;
const I32_MAX = 2_147_483_647;
const U16_MAX = 65_535;

export const ATTACH_FRAME_KINDS = [
  "DATA",
  "RESIZE",
  "FOCUS",
  "CREDIT",
  "CLOSE",
  "OUTPUT",
  "FACTS",
  "GAP",
] as const;
export type AttachFrameKind = (typeof ATTACH_FRAME_KINDS)[number];

export const ATTACH_DIRECTIONS = ["client_to_link", "link_to_client"] as const;
export type AttachDirection = (typeof ATTACH_DIRECTIONS)[number];

export const CLIENT_TO_LINK_KINDS = [
  "DATA",
  "RESIZE",
  "FOCUS",
  "CREDIT",
  "CLOSE",
] as const;
export const LINK_TO_CLIENT_KINDS = [
  "OUTPUT",
  "RESIZE",
  "FACTS",
  "CLOSE",
  "GAP",
] as const;

const CLIENT_TO_LINK_KIND_SET: ReadonlySet<string> = new Set(CLIENT_TO_LINK_KINDS);
const LINK_TO_CLIENT_KIND_SET: ReadonlySet<string> = new Set(LINK_TO_CLIENT_KINDS);
const ATTACH_FRAME_KIND_SET: ReadonlySet<string> = new Set(ATTACH_FRAME_KINDS);

export const ATTACH_STREAM_MODES = ["writer", "observer"] as const;
export type AttachStreamMode = (typeof ATTACH_STREAM_MODES)[number];

export const ATTACH_OUTPUT_STAGES = [
  "initial_paint",
  "replacement_paint",
  "live",
] as const;
export type AttachOutputStage = (typeof ATTACH_OUTPUT_STAGES)[number];

export const ATTACH_GAP_REASONS = [
  "possible_output_gap",
  "screen_inexact",
] as const;
export type AttachGapReason = (typeof ATTACH_GAP_REASONS)[number];

export type AttachTerminalState = "live" | "finished";
export type AttachScreenExactness = "exact" | "inexact";

export const ATTACH_VALIDATION_CODES = [
  "not_json",
  "not_object",
  "missing_header",
  "invalid_header",
  "missing_payload",
  "invalid_payload",
  "missing_version",
  "unsupported_version",
  "missing_kind",
  "unknown_kind",
  "missing_stream_id",
  "invalid_stream_id",
  "stream_id_mismatch",
  "missing_seq",
  "invalid_seq",
  "seq_regression",
  "missing_direction",
  "invalid_direction",
  "invalid_direction_for_kind",
  "direction_mismatch",
  "missing_object_generation",
  "invalid_object_generation",
  "generation_mismatch",
  "missing_length",
  "invalid_length",
  "length_mismatch",
  "missing_checksum",
  "invalid_checksum",
  "checksum_mismatch",
  "frame_too_large",
  "payload_too_large",
  "unknown_field",
  "invalid_base64",
  "invalid_enum",
  "invalid_number",
  "invalid_boolean",
  "invalid_string",
] as const;
export type AttachValidationCode = (typeof ATTACH_VALIDATION_CODES)[number];

const HEADER_FIELD_SET: ReadonlySet<string> = new Set([
  "version",
  "kind",
  "stream_id",
  "seq",
  "direction",
  "object_generation",
  "length",
  "checksum",
]);

// ─────────────────────────────────────────────────────────────────────────────
// Error / Close Reason Table
// ─────────────────────────────────────────────────────────────────────────────

export type AttachErrorCategory =
  | "lifecycle"
  | "capability"
  | "auth"
  | "ownership"
  | "protocol"
  | "capacity"
  | "transport"
  | "core";

export type AttachErrorCode =
  | "client_detach"
  | "idle_timeout"
  | "expired"
  | "disabled"
  | "terminal_finished"
  | "runtime_capability_unsupported"
  | "unknown_capability"
  | "capability_negotiation_failed"
  | "auth_rejected"
  | "device_revoked"
  | "device_route_unverified"
  | "write_refused"
  | "attach_writer_busy"
  | "protocol_violation"
  | "unknown_kind"
  | "frame_too_large"
  | "generation_mismatch"
  | "seq_regression"
  | "stream_id_mismatch"
  | "edge_limit"
  | "credit_exhausted"
  | "workstation_offline"
  | "link_disconnected"
  | "transport_error"
  | "core_not_found"
  | "core_unavailable"
  | "core_needs_framed"
  | "internal_error";

export interface AttachErrorSpec {
  readonly code: AttachErrorCode;
  readonly category: AttachErrorCategory;
  readonly default_delivery_state: DeliveryState;
  readonly retryable: boolean;
  readonly closes_stream: boolean;
  readonly ws_close_code: number;
}

export const ATTACH_ERROR_TABLE: readonly AttachErrorSpec[] = [
  { code: "client_detach", category: "lifecycle", default_delivery_state: "delivered", retryable: false, closes_stream: true, ws_close_code: 1000 },
  { code: "idle_timeout", category: "lifecycle", default_delivery_state: "delivered", retryable: true, closes_stream: true, ws_close_code: 1000 },
  { code: "expired", category: "lifecycle", default_delivery_state: "delivered", retryable: true, closes_stream: true, ws_close_code: 1000 },
  { code: "disabled", category: "lifecycle", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "terminal_finished", category: "lifecycle", default_delivery_state: "delivered", retryable: false, closes_stream: true, ws_close_code: 1000 },
  { code: "runtime_capability_unsupported", category: "capability", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "unknown_capability", category: "capability", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "capability_negotiation_failed", category: "capability", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "auth_rejected", category: "auth", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "device_revoked", category: "auth", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "device_route_unverified", category: "auth", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "write_refused", category: "ownership", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "attach_writer_busy", category: "ownership", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "protocol_violation", category: "protocol", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "unknown_kind", category: "protocol", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "frame_too_large", category: "protocol", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1009 },
  { code: "generation_mismatch", category: "protocol", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "seq_regression", category: "protocol", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "stream_id_mismatch", category: "protocol", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "edge_limit", category: "capacity", default_delivery_state: "not_delivered", retryable: true, closes_stream: true, ws_close_code: 1013 },
  { code: "credit_exhausted", category: "capacity", default_delivery_state: "not_delivered", retryable: true, closes_stream: true, ws_close_code: 1013 },
  { code: "workstation_offline", category: "transport", default_delivery_state: "not_delivered", retryable: true, closes_stream: true, ws_close_code: 1013 },
  { code: "link_disconnected", category: "transport", default_delivery_state: "delivery_unknown", retryable: false, closes_stream: true, ws_close_code: 1011 },
  { code: "transport_error", category: "transport", default_delivery_state: "delivery_unknown", retryable: false, closes_stream: true, ws_close_code: 1011 },
  { code: "core_not_found", category: "core", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "core_unavailable", category: "core", default_delivery_state: "not_delivered", retryable: true, closes_stream: true, ws_close_code: 1013 },
  { code: "core_needs_framed", category: "core", default_delivery_state: "not_delivered", retryable: false, closes_stream: true, ws_close_code: 1008 },
  { code: "internal_error", category: "transport", default_delivery_state: "delivery_unknown", retryable: false, closes_stream: true, ws_close_code: 1011 },
] as const;

const ATTACH_ERROR_BY_CODE: ReadonlyMap<string, AttachErrorSpec> = new Map(
  ATTACH_ERROR_TABLE.map((entry) => [entry.code, entry]),
);

export function lookupAttachError(code: string): AttachErrorSpec | undefined {
  return ATTACH_ERROR_BY_CODE.get(code);
}

export function mapValidationCodeToAttachError(
  validationCode: AttachValidationCode | string,
): AttachErrorCode {
  switch (validationCode) {
    case "unknown_kind":
      return "unknown_kind";
    case "frame_too_large":
    case "payload_too_large":
      return "frame_too_large";
    case "generation_mismatch":
      return "generation_mismatch";
    case "seq_regression":
      return "seq_regression";
    case "stream_id_mismatch":
      return "stream_id_mismatch";
    default:
      return "protocol_violation";
  }
}

export function isKindAllowedForDirection(
  kind: AttachFrameKind,
  direction: AttachDirection,
): boolean {
  return direction === "client_to_link"
    ? CLIENT_TO_LINK_KIND_SET.has(kind)
    : LINK_TO_CLIENT_KIND_SET.has(kind);
}

// ─────────────────────────────────────────────────────────────────────────────
// Capability Token & Negotiation (fail-closed)
// ─────────────────────────────────────────────────────────────────────────────

export interface AttachCapabilityToken {
  version: typeof ATTACH_STREAM_PROTOCOL_VERSION;
  max_frame_bytes: number;
  max_input_bps: number;
  max_streams: number;
  output_cursor: boolean;
}

export interface AttachNegotiationPolicy {
  /** Single global kill switch (enabled by default per personal-use decision). */
  edge_enabled: boolean;
  max_frame_bytes: number;
  max_input_bps: number;
  max_streams: number;
  /** Phase 1 does not provide a lossless output cursor. */
  output_cursor: boolean;
  max_lifetime_ms: number;
  idle_timeout_ms: number;
}

export const DEFAULT_ATTACH_NEGOTIATION_POLICY: Readonly<AttachNegotiationPolicy> = {
  edge_enabled: true,
  max_frame_bytes: DEFAULT_MAX_ATTACH_FRAME_BYTES,
  max_input_bps: DEFAULT_MAX_INPUT_RATE_BPS,
  max_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
  output_cursor: false,
  max_lifetime_ms: DEFAULT_MAX_LIFETIME_MS,
  idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
};

export interface NegotiatedAttachCapability {
  version: typeof ATTACH_STREAM_PROTOCOL_VERSION;
  capability_token: string;
  max_frame_bytes: number;
  max_input_bps: number;
  max_streams: number;
  output_cursor: boolean;
  max_lifetime_ms: number;
  idle_timeout_ms: number;
}

export type CapabilityParseResult =
  | { ok: true; capability: AttachCapabilityToken }
  | { ok: false; code: AttachErrorCode; reason: string };

export type CapabilityNegotiationResult =
  | { ok: true; negotiated: NegotiatedAttachCapability }
  | { ok: false; code: AttachErrorCode; reason: string };

export function defaultAttachCapabilityToken(): AttachCapabilityToken {
  return {
    version: ATTACH_STREAM_PROTOCOL_VERSION,
    max_frame_bytes: DEFAULT_MAX_ATTACH_FRAME_BYTES,
    max_input_bps: DEFAULT_MAX_INPUT_RATE_BPS,
    max_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
    output_cursor: false,
  };
}

export function formatAttachCapabilityToken(cap: AttachCapabilityToken): string {
  return `${ATTACH_STREAM_CAPABILITY_NAME};max_frame=${cap.max_frame_bytes};max_input_bps=${cap.max_input_bps};max_streams=${cap.max_streams};output_cursor=${cap.output_cursor ? 1 : 0}`;
}

function parseStrictUint(raw: string): number | null {
  if (!STRICT_UINT_RE.test(raw)) return null;
  const num = Number(raw);
  if (!Number.isSafeInteger(num)) return null;
  return num;
}

export function parseAttachCapabilityToken(token: string): CapabilityParseResult {
  if (typeof token !== "string" || token.length === 0 || token.length > MAX_CAPABILITY_LEN) {
    return {
      ok: false,
      code: "capability_negotiation_failed",
      reason: `capability token length must be 1..=${MAX_CAPABILITY_LEN}`,
    };
  }

  const parts = token.split(";");
  const name = parts[0] ?? "";
  if (name !== ATTACH_STREAM_CAPABILITY_NAME) {
    return {
      ok: false,
      code: "unknown_capability",
      reason: `unknown attach capability '${name}'`,
    };
  }

  let maxFrameBytes: number | undefined;
  let maxInputBps: number | undefined;
  let maxStreams: number | undefined;
  let outputCursor: boolean | undefined;

  for (let i = 1; i < parts.length; i += 1) {
    const segment = parts[i] ?? "";
    const eq = segment.indexOf("=");
    if (eq < 0) {
      return {
        ok: false,
        code: "capability_negotiation_failed",
        reason: `malformed capability parameter '${segment}'`,
      };
    }
    const key = segment.slice(0, eq);
    const val = segment.slice(eq + 1);
    switch (key) {
      case "max_frame": {
        if (maxFrameBytes !== undefined) {
          return { ok: false, code: "capability_negotiation_failed", reason: "duplicate max_frame parameter" };
        }
        const parsed = parseStrictUint(val);
        if (parsed === null || parsed < MIN_ATTACH_FRAME_BYTES || parsed > ABSOLUTE_MAX_ATTACH_FRAME_BYTES) {
          return {
            ok: false,
            code: "capability_negotiation_failed",
            reason: `max_frame outside ${MIN_ATTACH_FRAME_BYTES}..=${ABSOLUTE_MAX_ATTACH_FRAME_BYTES}`,
          };
        }
        maxFrameBytes = parsed;
        break;
      }
      case "max_input_bps": {
        if (maxInputBps !== undefined) {
          return { ok: false, code: "capability_negotiation_failed", reason: "duplicate max_input_bps parameter" };
        }
        const parsed = parseStrictUint(val);
        if (parsed === null || parsed < MIN_INPUT_RATE_BPS || parsed > ABSOLUTE_MAX_INPUT_RATE_BPS) {
          return {
            ok: false,
            code: "capability_negotiation_failed",
            reason: `max_input_bps outside ${MIN_INPUT_RATE_BPS}..=${ABSOLUTE_MAX_INPUT_RATE_BPS}`,
          };
        }
        maxInputBps = parsed;
        break;
      }
      case "max_streams": {
        if (maxStreams !== undefined) {
          return { ok: false, code: "capability_negotiation_failed", reason: "duplicate max_streams parameter" };
        }
        const parsed = parseStrictUint(val);
        if (parsed === null || parsed < 1 || parsed > ABSOLUTE_MAX_CONCURRENT_STREAMS) {
          return {
            ok: false,
            code: "capability_negotiation_failed",
            reason: `max_streams outside 1..=${ABSOLUTE_MAX_CONCURRENT_STREAMS}`,
          };
        }
        maxStreams = parsed;
        break;
      }
      case "output_cursor": {
        if (outputCursor !== undefined) {
          return { ok: false, code: "capability_negotiation_failed", reason: "duplicate output_cursor parameter" };
        }
        if (val === "0") {
          outputCursor = false;
        } else if (val === "1") {
          outputCursor = true;
        } else {
          return {
            ok: false,
            code: "capability_negotiation_failed",
            reason: "output_cursor must be 0 or 1",
          };
        }
        break;
      }
      default:
        return {
          ok: false,
          code: "unknown_capability",
          reason: `unknown attach capability parameter '${key}'`,
        };
    }
  }

  if (
    maxFrameBytes === undefined ||
    maxInputBps === undefined ||
    maxStreams === undefined ||
    outputCursor === undefined
  ) {
    return {
      ok: false,
      code: "capability_negotiation_failed",
      reason: "missing required attach_stream_v1 capability parameter",
    };
  }

  return {
    ok: true,
    capability: {
      version: ATTACH_STREAM_PROTOCOL_VERSION,
      max_frame_bytes: maxFrameBytes,
      max_input_bps: maxInputBps,
      max_streams: maxStreams,
      output_cursor: outputCursor,
    },
  };
}

function isAttachStreamNamespace(token: string): boolean {
  const head = token.split(";", 1)[0] ?? "";
  return head === "attach_stream" || head.startsWith("attach_stream_");
}

export function negotiateAttachCapabilities(
  requestedCapabilities: readonly string[],
  linkCapabilities: readonly string[],
  policy: AttachNegotiationPolicy = DEFAULT_ATTACH_NEGOTIATION_POLICY,
): CapabilityNegotiationResult {
  if (!policy.edge_enabled) {
    return {
      ok: false,
      code: "disabled",
      reason: "edge attach_stream_v1 is disabled by global kill switch",
    };
  }

  if (
    !Number.isSafeInteger(policy.max_frame_bytes) ||
    policy.max_frame_bytes < MIN_ATTACH_FRAME_BYTES ||
    policy.max_frame_bytes > ABSOLUTE_MAX_ATTACH_FRAME_BYTES ||
    !Number.isSafeInteger(policy.max_input_bps) ||
    policy.max_input_bps < MIN_INPUT_RATE_BPS ||
    policy.max_input_bps > ABSOLUTE_MAX_INPUT_RATE_BPS ||
    !Number.isSafeInteger(policy.max_streams) ||
    policy.max_streams < 1 ||
    policy.max_streams > ABSOLUTE_MAX_CONCURRENT_STREAMS ||
    !Number.isSafeInteger(policy.max_lifetime_ms) ||
    policy.max_lifetime_ms <= 0 ||
    !Number.isSafeInteger(policy.idle_timeout_ms) ||
    policy.idle_timeout_ms <= 0 ||
    policy.idle_timeout_ms > policy.max_lifetime_ms
  ) {
    return {
      ok: false,
      code: "capability_negotiation_failed",
      reason: "invalid edge attach negotiation policy bounds",
    };
  }

  if (!Array.isArray(requestedCapabilities) || requestedCapabilities.length === 0) {
    return {
      ok: false,
      code: "runtime_capability_unsupported",
      reason: "caller did not request attach_stream_v1 capability",
    };
  }

  let clientCap: AttachCapabilityToken | undefined;
  for (const token of requestedCapabilities) {
    const parsed = parseAttachCapabilityToken(token);
    if (!parsed.ok) return parsed;
    if (clientCap !== undefined) {
      return {
        ok: false,
        code: "capability_negotiation_failed",
        reason: "duplicate attach_stream_v1 capability requested",
      };
    }
    clientCap = parsed.capability;
  }
  if (clientCap === undefined) {
    return {
      ok: false,
      code: "runtime_capability_unsupported",
      reason: "caller did not request attach_stream_v1 capability",
    };
  }

  let linkCap: AttachCapabilityToken | undefined;
  for (const token of linkCapabilities) {
    if (!isAttachStreamNamespace(token)) continue;
    const parsed = parseAttachCapabilityToken(token);
    if (!parsed.ok) return parsed;
    if (linkCap !== undefined) {
      return {
        ok: false,
        code: "capability_negotiation_failed",
        reason: "link advertised duplicate attach_stream_v1 capability",
      };
    }
    linkCap = parsed.capability;
  }
  if (linkCap === undefined) {
    return {
      ok: false,
      code: "runtime_capability_unsupported",
      reason: "target link did not advertise attach_stream_v1 capability",
    };
  }

  const negotiatedToken: AttachCapabilityToken = {
    version: ATTACH_STREAM_PROTOCOL_VERSION,
    max_frame_bytes: Math.min(clientCap.max_frame_bytes, linkCap.max_frame_bytes, policy.max_frame_bytes),
    max_input_bps: Math.min(clientCap.max_input_bps, linkCap.max_input_bps, policy.max_input_bps),
    max_streams: Math.min(clientCap.max_streams, linkCap.max_streams, policy.max_streams),
    output_cursor: clientCap.output_cursor && linkCap.output_cursor && policy.output_cursor,
  };

  return {
    ok: true,
    negotiated: {
      version: negotiatedToken.version,
      capability_token: formatAttachCapabilityToken(negotiatedToken),
      max_frame_bytes: negotiatedToken.max_frame_bytes,
      max_input_bps: negotiatedToken.max_input_bps,
      max_streams: negotiatedToken.max_streams,
      output_cursor: negotiatedToken.output_cursor,
      max_lifetime_ms: policy.max_lifetime_ms,
      idle_timeout_ms: policy.idle_timeout_ms,
    },
  };
}

// ─────────────────────────────────────────────────────────────────────────────
// Frame Types, Canonical JSON + CRC32, Validation, Encode/Decode
// ─────────────────────────────────────────────────────────────────────────────

export interface AttachFrameHeader {
  version: typeof ATTACH_STREAM_PROTOCOL_VERSION;
  kind: AttachFrameKind;
  stream_id: string;
  seq: number;
  direction: AttachDirection;
  object_generation: string;
  length: number;
  checksum: string;
}

export interface AttachDataPayload {
  data_b64: string;
}

export interface AttachResizePayload {
  cols: number;
  rows: number;
  before_replacement_paint?: boolean;
}

export interface AttachFocusPayload {
  focused: boolean;
}

export interface AttachCreditPayload {
  bytes: number;
}

export interface AttachClosePayload {
  reason: AttachErrorCode;
  delivery_state: DeliveryState;
  message?: string;
}

export interface AttachOutputPayload {
  stage: AttachOutputStage;
  data_b64: string;
}

export interface AttachFactsPayload {
  address: string;
  state: AttachTerminalState;
  screen: AttachScreenExactness;
  cols: number;
  rows: number;
  object_generation: string;
  mode: AttachStreamMode;
  exit_code?: number | null;
  reason?: string | null;
}

export interface AttachGapPayload {
  reason: AttachGapReason;
  resumed: boolean;
  history_lines?: number;
  message?: string;
}

export type AttachFrame =
  | { header: AttachFrameHeader & { kind: "DATA" }; payload: AttachDataPayload }
  | { header: AttachFrameHeader & { kind: "RESIZE" }; payload: AttachResizePayload }
  | { header: AttachFrameHeader & { kind: "FOCUS" }; payload: AttachFocusPayload }
  | { header: AttachFrameHeader & { kind: "CREDIT" }; payload: AttachCreditPayload }
  | { header: AttachFrameHeader & { kind: "CLOSE" }; payload: AttachClosePayload }
  | { header: AttachFrameHeader & { kind: "OUTPUT" }; payload: AttachOutputPayload }
  | { header: AttachFrameHeader & { kind: "FACTS" }; payload: AttachFactsPayload }
  | { header: AttachFrameHeader & { kind: "GAP" }; payload: AttachGapPayload };

export interface AttachValidationOptions {
  max_frame_bytes?: number;
  max_payload_bytes?: number;
}

export interface AttachStreamContext {
  expected_stream_id?: string;
  expected_direction?: AttachDirection;
  expected_object_generation?: string;
  last_seq?: number;
}

export type AttachValidationResult =
  | { ok: true }
  | { ok: false; validation_code: AttachValidationCode; error_code: AttachErrorCode; reason: string };

export type AttachDecodeResult =
  | { ok: true; frame: AttachFrame }
  | { ok: false; validation_code: AttachValidationCode; error_code: AttachErrorCode; reason: string };

export type AttachEncodeResult =
  | { ok: true; raw: string; bytes: number }
  | { ok: false; validation_code: AttachValidationCode; error_code: AttachErrorCode; reason: string };

const TEXT_ENCODER = new TextEncoder();

function fail(
  validationCode: AttachValidationCode,
  reason: string,
): { ok: false; validation_code: AttachValidationCode; error_code: AttachErrorCode; reason: string } {
  return {
    ok: false,
    validation_code: validationCode,
    error_code: mapValidationCodeToAttachError(validationCode),
    reason,
  };
}

/** Standard IEEE 802.3 CRC-32 checksum (polynomial 0xEDB88320). */
export function crc32Ieee(bytes: Uint8Array): number {
  let crc = 0xffffffff;
  for (let i = 0; i < bytes.length; i += 1) {
    crc ^= bytes[i]!;
    for (let bit = 0; bit < 8; bit += 1) {
      const mask = -(crc & 1);
      crc = (crc >>> 1) ^ (0xedb88320 & mask);
    }
  }
  return (~crc) >>> 0;
}

export function formatCrc32(bytes: Uint8Array): string {
  return CHECKSUM_PREFIX + crc32Ieee(bytes).toString(16).padStart(8, "0");
}

function canonicalJson(value: unknown, depth: number): string {
  if (depth > CANONICAL_MAX_DEPTH) {
    throw new Error(`nesting exceeds max depth ${CANONICAL_MAX_DEPTH}`);
  }
  if (value === null) return "null";
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new Error("non-finite number");
    return Object.is(value, -0) ? "0" : JSON.stringify(value);
  }
  if (typeof value === "string") return JSON.stringify(value);
  if (Array.isArray(value)) {
    return "[" + value.map((item) => canonicalJson(item, depth + 1)).join(",") + "]";
  }
  if (typeof value === "object") {
    const obj = value as Record<string, unknown>;
    const keys = Object.keys(obj)
      .filter((key) => obj[key] !== undefined)
      .sort((a, b) => (a < b ? -1 : a > b ? 1 : 0));
    return (
      "{" +
      keys.map((key) => `${JSON.stringify(key)}:${canonicalJson(obj[key], depth + 1)}`).join(",") +
      "}"
    );
  }
  throw new Error("unsupported JSON value");
}

export function computePayloadLengthAndChecksum(
  payload: unknown,
): { ok: true; length: number; checksum: string } | { ok: false; validation_code: AttachValidationCode; error_code: AttachErrorCode; reason: string } {
  try {
    const text = canonicalJson(payload, 0);
    const bytes = TEXT_ENCODER.encode(text);
    return {
      ok: true,
      length: bytes.byteLength,
      checksum: formatCrc32(bytes),
    };
  } catch (err) {
    return fail("invalid_payload", `canonicalize payload: ${err instanceof Error ? err.message : String(err)}`);
  }
}

function isBase64Code(code: number): boolean {
  return (
    (code >= 65 && code <= 90) || // A-Z
    (code >= 97 && code <= 122) || // a-z
    (code >= 48 && code <= 57) || // 0-9
    code === 43 || // +
    code === 47 // /
  );
}

function base64Sextet(code: number): number {
  if (code >= 65 && code <= 90) return code - 65;
  if (code >= 97 && code <= 122) return code - 97 + 26;
  if (code >= 48 && code <= 57) return code - 48 + 52;
  if (code === 43) return 62;
  if (code === 47) return 63;
  return -1;
}

/**
 * Strictly validates canonical RFC 4648 standard base64 and returns the
 * decoded byte count, or null if invalid.
 */
export function validateStandardBase64(input: string): number | null {
  if (input.length === 0) return 0;
  if (input.length % 4 !== 0) return null;
  const len = input.length;
  for (let i = 0; i < len - 2; i += 1) {
    if (!isBase64Code(input.charCodeAt(i))) return null;
  }
  const cLast = input.charCodeAt(len - 1);
  const cPrev = input.charCodeAt(len - 2);
  let pad = 0;
  if (cLast === 61) {
    if (cPrev === 61) {
      const s2 = base64Sextet(input.charCodeAt(len - 3));
      if (s2 < 0 || (s2 & 0x0f) !== 0) return null;
      pad = 2;
    } else {
      if (!isBase64Code(cPrev)) return null;
      const s3 = base64Sextet(cPrev);
      if (s3 < 0 || (s3 & 0x03) !== 0) return null;
      pad = 1;
    }
  } else {
    if (!isBase64Code(cPrev) || !isBase64Code(cLast)) return null;
  }
  return (len / 4) * 3 - pad;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function effectiveLimits(options?: AttachValidationOptions): { maxFrameBytes: number; maxPayloadBytes: number } {
  const rawFrame = options?.max_frame_bytes ?? DEFAULT_MAX_ATTACH_FRAME_BYTES;
  const maxFrameBytes = Math.min(rawFrame, ABSOLUTE_MAX_ATTACH_FRAME_BYTES);
  const rawPayload = options?.max_payload_bytes ?? maxFrameBytes;
  const maxPayloadBytes = Math.min(rawPayload, maxFrameBytes, ABSOLUTE_MAX_ATTACH_FRAME_BYTES);
  return { maxFrameBytes, maxPayloadBytes };
}

function checkAllowedKeys(
  obj: Record<string, unknown>,
  allowed: ReadonlySet<string>,
  context: string,
): { ok: true } | { ok: false; validation_code: AttachValidationCode; error_code: AttachErrorCode; reason: string } {
  for (const key of Object.keys(obj)) {
    if (obj[key] !== undefined && !allowed.has(key)) {
      return fail("unknown_field", `unknown field '${key}' in ${context}`);
    }
  }
  return { ok: true };
}

function checkSafeIntRange(value: unknown, min: number, max: number): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= min && value <= max;
}

const DATA_KEYS = new Set(["data_b64"]);
const RESIZE_C2L_KEYS = new Set(["cols", "rows"]);
const RESIZE_L2C_KEYS = new Set(["cols", "rows", "before_replacement_paint"]);
const FOCUS_KEYS = new Set(["focused"]);
const CREDIT_KEYS = new Set(["bytes"]);
const CLOSE_KEYS = new Set(["reason", "delivery_state", "message"]);
const OUTPUT_KEYS = new Set(["stage", "data_b64"]);
const FACTS_KEYS = new Set([
  "address",
  "state",
  "screen",
  "cols",
  "rows",
  "object_generation",
  "mode",
  "exit_code",
  "reason",
]);
const GAP_KEYS = new Set(["reason", "resumed", "history_lines", "message"]);
const ROOT_KEYS = new Set(["header", "payload"]);

function parseHeader(
  raw: Record<string, unknown>,
  maxPayloadBytes: number,
): { ok: true; header: AttachFrameHeader } | { ok: false; validation_code: AttachValidationCode; error_code: AttachErrorCode; reason: string } {
  const unknownCheck = checkAllowedKeys(raw, HEADER_FIELD_SET, "header");
  if (!unknownCheck.ok) return unknownCheck;

  if (raw.version === undefined) return fail("missing_version", "header.version required");
  if (typeof raw.version !== "number" || !Number.isSafeInteger(raw.version) || raw.version !== ATTACH_STREAM_PROTOCOL_VERSION) {
    return fail("unsupported_version", `unsupported attach_stream version ${String(raw.version)}`);
  }

  if (raw.kind === undefined) return fail("missing_kind", "header.kind required");
  if (typeof raw.kind !== "string" || !ATTACH_FRAME_KIND_SET.has(raw.kind)) {
    return fail("unknown_kind", "unknown attach frame kind");
  }
  const kind = raw.kind as AttachFrameKind;

  if (raw.stream_id === undefined) return fail("missing_stream_id", "header.stream_id required");
  if (
    typeof raw.stream_id !== "string" ||
    raw.stream_id.length === 0 ||
    raw.stream_id.length > MAX_STREAM_ID_LEN ||
    !STREAM_ID_RE.test(raw.stream_id)
  ) {
    return fail("invalid_stream_id", "header.stream_id invalid");
  }

  if (raw.seq === undefined) return fail("missing_seq", "header.seq required");
  if (!checkSafeIntRange(raw.seq, 1, Number.MAX_SAFE_INTEGER)) {
    return fail("invalid_seq", "header.seq must be a positive safe integer");
  }

  if (raw.direction === undefined) return fail("missing_direction", "header.direction required");
  if (raw.direction !== "client_to_link" && raw.direction !== "link_to_client") {
    return fail("invalid_direction", "header.direction invalid");
  }
  const direction: AttachDirection = raw.direction;

  if (!isKindAllowedForDirection(kind, direction)) {
    return fail(
      "invalid_direction_for_kind",
      `frame kind ${kind} is not allowed in direction ${direction}`,
    );
  }

  if (raw.object_generation === undefined) {
    return fail("missing_object_generation", "header.object_generation required");
  }
  if (
    typeof raw.object_generation !== "string" ||
    raw.object_generation.length === 0 ||
    raw.object_generation.length > MAX_OBJECT_GENERATION_LEN ||
    !OBJECT_GEN_RE.test(raw.object_generation)
  ) {
    return fail("invalid_object_generation", "header.object_generation invalid");
  }

  if (raw.length === undefined) return fail("missing_length", "header.length required");
  if (!checkSafeIntRange(raw.length, 0, Number.MAX_SAFE_INTEGER)) {
    return fail("invalid_length", "header.length must be a non-negative integer");
  }
  if (raw.length > maxPayloadBytes) {
    return fail("payload_too_large", `header.length ${raw.length} exceeds budget ${maxPayloadBytes}`);
  }

  if (raw.checksum === undefined) return fail("missing_checksum", "header.checksum required");
  if (typeof raw.checksum !== "string" || !CHECKSUM_RE.test(raw.checksum)) {
    return fail("invalid_checksum", "header.checksum must be crc32:<8 hex>");
  }

  return {
    ok: true,
    header: {
      version: ATTACH_STREAM_PROTOCOL_VERSION,
      kind,
      stream_id: raw.stream_id,
      seq: raw.seq,
      direction,
      object_generation: raw.object_generation,
      length: raw.length,
      checksum: raw.checksum,
    },
  };
}

function checkContext(
  header: AttachFrameHeader,
  context: AttachStreamContext,
): AttachValidationResult {
  if (context.expected_stream_id !== undefined && header.stream_id !== context.expected_stream_id) {
    return fail(
      "stream_id_mismatch",
      `frame stream_id '${header.stream_id}' does not match active stream '${context.expected_stream_id}'`,
    );
  }
  if (context.expected_direction !== undefined && header.direction !== context.expected_direction) {
    return fail(
      "direction_mismatch",
      `frame direction '${header.direction}' does not match expected '${context.expected_direction}'`,
    );
  }
  if (
    context.expected_object_generation !== undefined &&
    header.object_generation !== context.expected_object_generation
  ) {
    return fail(
      "generation_mismatch",
      `frame object_generation '${header.object_generation}' does not match bound '${context.expected_object_generation}'`,
    );
  }
  if (context.last_seq !== undefined && header.seq <= context.last_seq) {
    return fail(
      "seq_regression",
      `frame seq ${header.seq} must be strictly greater than last_seq ${context.last_seq}`,
    );
  }
  return { ok: true };
}

function parsePayload(
  header: AttachFrameHeader,
  raw: Record<string, unknown>,
): AttachDecodeResult {
  switch (header.kind) {
    case "DATA": {
      const k = checkAllowedKeys(raw, DATA_KEYS, "DATA payload");
      if (!k.ok) return k;
      if (typeof raw.data_b64 !== "string") {
        return fail("invalid_string", "DATA.data_b64 must be a string");
      }
      const decodedLen = validateStandardBase64(raw.data_b64);
      if (decodedLen === null) {
        return fail("invalid_base64", "DATA.data_b64 must be canonical standard base64");
      }
      if (decodedLen === 0) {
        return fail("invalid_payload", "DATA payload must contain at least 1 byte");
      }
      return {
        ok: true,
        frame: { header: header as AttachFrameHeader & { kind: "DATA" }, payload: { data_b64: raw.data_b64 } },
      };
    }
    case "RESIZE": {
      const allowed = header.direction === "client_to_link" ? RESIZE_C2L_KEYS : RESIZE_L2C_KEYS;
      const k = checkAllowedKeys(raw, allowed, "RESIZE payload");
      if (!k.ok) return k;
      if (!checkSafeIntRange(raw.cols, 1, U16_MAX)) {
        return fail("invalid_number", `payload.cols must be in 1..=${U16_MAX}`);
      }
      if (!checkSafeIntRange(raw.rows, 1, U16_MAX)) {
        return fail("invalid_number", `payload.rows must be in 1..=${U16_MAX}`);
      }
      if (raw.before_replacement_paint !== undefined && typeof raw.before_replacement_paint !== "boolean") {
        return fail("invalid_boolean", "RESIZE.before_replacement_paint must be boolean");
      }
      const payload: AttachResizePayload = {
        cols: raw.cols,
        rows: raw.rows,
        ...(raw.before_replacement_paint !== undefined
          ? { before_replacement_paint: raw.before_replacement_paint }
          : {}),
      };
      return {
        ok: true,
        frame: { header: header as AttachFrameHeader & { kind: "RESIZE" }, payload },
      };
    }
    case "FOCUS": {
      const k = checkAllowedKeys(raw, FOCUS_KEYS, "FOCUS payload");
      if (!k.ok) return k;
      if (typeof raw.focused !== "boolean") {
        return fail("invalid_boolean", "FOCUS.focused must be boolean");
      }
      return {
        ok: true,
        frame: { header: header as AttachFrameHeader & { kind: "FOCUS" }, payload: { focused: raw.focused } },
      };
    }
    case "CREDIT": {
      const k = checkAllowedKeys(raw, CREDIT_KEYS, "CREDIT payload");
      if (!k.ok) return k;
      if (!checkSafeIntRange(raw.bytes, 1, MAX_CREDIT_BYTES)) {
        return fail("invalid_number", `CREDIT.bytes must be in 1..=${MAX_CREDIT_BYTES}`);
      }
      return {
        ok: true,
        frame: { header: header as AttachFrameHeader & { kind: "CREDIT" }, payload: { bytes: raw.bytes } },
      };
    }
    case "CLOSE": {
      const k = checkAllowedKeys(raw, CLOSE_KEYS, "CLOSE payload");
      if (!k.ok) return k;
      if (typeof raw.reason !== "string" || !ATTACH_ERROR_BY_CODE.has(raw.reason)) {
        return fail("invalid_enum", "CLOSE.reason must be a known attach close reason");
      }
      if (
        raw.delivery_state !== "not_delivered" &&
        raw.delivery_state !== "delivery_unknown" &&
        raw.delivery_state !== "delivered"
      ) {
        return fail("invalid_enum", "CLOSE.delivery_state must be not_delivered|delivery_unknown|delivered");
      }
      if (raw.message !== undefined) {
        if (typeof raw.message !== "string" || raw.message.length > MAX_CLOSE_MESSAGE_LEN) {
          return fail("invalid_string", `CLOSE.message length must be 0..=${MAX_CLOSE_MESSAGE_LEN}`);
        }
      }
      const payload: AttachClosePayload = {
        reason: raw.reason as AttachErrorCode,
        delivery_state: raw.delivery_state,
        ...(raw.message !== undefined ? { message: raw.message } : {}),
      };
      return {
        ok: true,
        frame: { header: header as AttachFrameHeader & { kind: "CLOSE" }, payload },
      };
    }
    case "OUTPUT": {
      const k = checkAllowedKeys(raw, OUTPUT_KEYS, "OUTPUT payload");
      if (!k.ok) return k;
      if (
        raw.stage !== "initial_paint" &&
        raw.stage !== "replacement_paint" &&
        raw.stage !== "live"
      ) {
        return fail("invalid_enum", "OUTPUT.stage must be initial_paint|replacement_paint|live");
      }
      if (typeof raw.data_b64 !== "string") {
        return fail("invalid_string", "OUTPUT.data_b64 must be a string");
      }
      const decodedLen = validateStandardBase64(raw.data_b64);
      if (decodedLen === null) {
        return fail("invalid_base64", "OUTPUT.data_b64 must be canonical standard base64");
      }
      if (raw.stage === "live" && decodedLen === 0) {
        return fail("invalid_payload", "OUTPUT(live) must contain at least 1 byte");
      }
      return {
        ok: true,
        frame: {
          header: header as AttachFrameHeader & { kind: "OUTPUT" },
          payload: { stage: raw.stage, data_b64: raw.data_b64 },
        },
      };
    }
    case "FACTS": {
      const k = checkAllowedKeys(raw, FACTS_KEYS, "FACTS payload");
      if (!k.ok) return k;
      if (
        typeof raw.address !== "string" ||
        raw.address.length === 0 ||
        raw.address.length > MAX_TERMINAL_ADDRESS_LEN ||
        !TERMINAL_ADDR_RE.test(raw.address)
      ) {
        return fail("invalid_string", "FACTS.address invalid");
      }
      if (raw.state !== "live" && raw.state !== "finished") {
        return fail("invalid_enum", "FACTS.state must be live|finished");
      }
      if (raw.screen !== "exact" && raw.screen !== "inexact") {
        return fail("invalid_enum", "FACTS.screen must be exact|inexact");
      }
      if (!checkSafeIntRange(raw.cols, 0, U16_MAX)) {
        return fail("invalid_number", `payload.cols must be in 0..=${U16_MAX}`);
      }
      if (!checkSafeIntRange(raw.rows, 0, U16_MAX)) {
        return fail("invalid_number", `payload.rows must be in 0..=${U16_MAX}`);
      }
      if (
        typeof raw.object_generation !== "string" ||
        raw.object_generation.length === 0 ||
        raw.object_generation.length > MAX_OBJECT_GENERATION_LEN ||
        !OBJECT_GEN_RE.test(raw.object_generation)
      ) {
        return fail("invalid_object_generation", "FACTS.object_generation invalid");
      }
      if (raw.object_generation !== header.object_generation) {
        return fail(
          "generation_mismatch",
          "FACTS.object_generation does not match header.object_generation",
        );
      }
      if (raw.mode !== "writer" && raw.mode !== "observer") {
        return fail("invalid_enum", "FACTS.mode must be writer|observer");
      }
      let exitCode: number | null | undefined;
      if (raw.exit_code !== undefined) {
        if (raw.exit_code === null) {
          exitCode = null;
        } else if (checkSafeIntRange(raw.exit_code, I32_MIN, I32_MAX)) {
          exitCode = raw.exit_code;
        } else {
          return fail("invalid_number", "FACTS.exit_code must be i32 or null");
        }
      }
      let reason: string | null | undefined;
      if (raw.reason !== undefined) {
        if (raw.reason === null) {
          reason = null;
        } else if (
          typeof raw.reason === "string" &&
          raw.reason.length >= 1 &&
          raw.reason.length <= MAX_FACTS_REASON_LEN
        ) {
          reason = raw.reason;
        } else {
          return fail("invalid_string", `FACTS.reason length must be 1..=${MAX_FACTS_REASON_LEN}`);
        }
      }
      const payload: AttachFactsPayload = {
        address: raw.address,
        state: raw.state,
        screen: raw.screen,
        cols: raw.cols,
        rows: raw.rows,
        object_generation: raw.object_generation,
        mode: raw.mode,
        ...(exitCode !== undefined ? { exit_code: exitCode } : {}),
        ...(reason !== undefined ? { reason } : {}),
      };
      return {
        ok: true,
        frame: { header: header as AttachFrameHeader & { kind: "FACTS" }, payload },
      };
    }
    case "GAP": {
      const k = checkAllowedKeys(raw, GAP_KEYS, "GAP payload");
      if (!k.ok) return k;
      if (raw.reason !== "possible_output_gap" && raw.reason !== "screen_inexact") {
        return fail("invalid_enum", "GAP.reason must be possible_output_gap|screen_inexact");
      }
      if (typeof raw.resumed !== "boolean") {
        return fail("invalid_boolean", "GAP.resumed must be boolean");
      }
      if (raw.history_lines !== undefined && !checkSafeIntRange(raw.history_lines, 0, U16_MAX)) {
        return fail("invalid_number", `payload.history_lines must be in 0..=${U16_MAX}`);
      }
      if (raw.message !== undefined) {
        if (typeof raw.message !== "string" || raw.message.length > MAX_CLOSE_MESSAGE_LEN) {
          return fail("invalid_string", `GAP.message length must be 0..=${MAX_CLOSE_MESSAGE_LEN}`);
        }
      }
      const payload: AttachGapPayload = {
        reason: raw.reason,
        resumed: raw.resumed,
        ...(raw.history_lines !== undefined ? { history_lines: raw.history_lines } : {}),
        ...(raw.message !== undefined ? { message: raw.message } : {}),
      };
      return {
        ok: true,
        frame: { header: header as AttachFrameHeader & { kind: "GAP" }, payload },
      };
    }
  }
}

export function buildAttachFrame<K extends AttachFrameKind>(
  input: {
    kind: K;
    stream_id: string;
    seq: number;
    direction: AttachDirection;
    object_generation: string;
    payload: Extract<AttachFrame, { header: { kind: K } }>["payload"];
  },
  options?: AttachValidationOptions,
): AttachDecodeResult {
  const computed = computePayloadLengthAndChecksum(input.payload);
  if (!computed.ok) return computed;
  const candidate = {
    header: {
      version: ATTACH_STREAM_PROTOCOL_VERSION,
      kind: input.kind,
      stream_id: input.stream_id,
      seq: input.seq,
      direction: input.direction,
      object_generation: input.object_generation,
      length: computed.length,
      checksum: computed.checksum,
    },
    payload: input.payload,
  };
  return decodeAttachValue(candidate, options);
}

export function validateAttachValue(
  value: unknown,
  options?: AttachValidationOptions,
  context?: AttachStreamContext,
): AttachValidationResult {
  const res = decodeAttachValue(value, options, context);
  if (!res.ok) return res;
  return { ok: true };
}

export function decodeAttachValue(
  value: unknown,
  options?: AttachValidationOptions,
  context?: AttachStreamContext,
): AttachDecodeResult {
  const { maxPayloadBytes } = effectiveLimits(options);
  if (!isPlainObject(value)) {
    return fail("not_object", "frame must be a JSON object");
  }
  if (value.header === undefined) {
    return fail("missing_header", "frame.header required");
  }
  if (value.payload === undefined) {
    return fail("missing_payload", "frame.payload required");
  }
  const rootUnknown = checkAllowedKeys(value, ROOT_KEYS, "frame");
  if (!rootUnknown.ok) return rootUnknown;

  if (!isPlainObject(value.header)) {
    return fail("invalid_header", "frame.header must be an object");
  }
  const headerRes = parseHeader(value.header, maxPayloadBytes);
  if (!headerRes.ok) return headerRes;

  if (context !== undefined) {
    const ctxRes = checkContext(headerRes.header, context);
    if (!ctxRes.ok) return ctxRes;
  }

  if (!isPlainObject(value.payload)) {
    return fail("invalid_payload", "frame.payload must be an object");
  }

  const computed = computePayloadLengthAndChecksum(value.payload);
  if (!computed.ok) return computed;
  if (computed.length > maxPayloadBytes) {
    return fail(
      "payload_too_large",
      `canonical payload is ${computed.length} bytes; budget is ${maxPayloadBytes}`,
    );
  }
  if (computed.length !== headerRes.header.length) {
    return fail(
      "length_mismatch",
      `header.length ${headerRes.header.length} does not match canonical payload length ${computed.length}`,
    );
  }
  if (computed.checksum !== headerRes.header.checksum) {
    return fail(
      "checksum_mismatch",
      `header.checksum ${headerRes.header.checksum} does not match computed ${computed.checksum}`,
    );
  }

  return parsePayload(headerRes.header, value.payload);
}

export function decodeAttachFrame(
  raw: string,
  options?: AttachValidationOptions,
  context?: AttachStreamContext,
): AttachDecodeResult {
  const { maxFrameBytes } = effectiveLimits(options);
  const bytes = utf8ByteLength(raw);
  if (bytes > maxFrameBytes) {
    return fail("frame_too_large", `frame is ${bytes} bytes; budget is ${maxFrameBytes}`);
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return fail("not_json", "frame is not valid JSON");
  }
  return decodeAttachValue(parsed, options, context);
}

export function encodeAttachFrame(
  frame: AttachFrame,
  options?: AttachValidationOptions,
): AttachEncodeResult {
  const { maxFrameBytes } = effectiveLimits(options);
  const check = validateAttachValue(frame, options);
  if (!check.ok) return check;
  let raw: string;
  try {
    raw = JSON.stringify(frame);
  } catch {
    return fail("invalid_payload", "JSON encode failed");
  }
  const bytes = utf8ByteLength(raw);
  if (bytes > maxFrameBytes) {
    return fail("frame_too_large", `encoded frame is ${bytes} bytes; budget is ${maxFrameBytes}`);
  }
  return { ok: true, raw, bytes };
}
