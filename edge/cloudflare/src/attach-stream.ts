/**
 * attach-stream.ts — Edge `attach_stream_v1` schema, capability negotiation,
 * error/close reason table, and strict canonical frame encode/decode/validation.
 *
 * Wire-identical TypeScript counterpart of `crates/herdr-relay/src/attach_stream.rs`,
 * locked by `tests/fixtures/attach-stream-v1-shared.json`.
 */

import {
  DEFAULT_MAX_FRAME_BYTES,
  MAX_CAPABILITY_LEN,
  utf8ByteLength,
} from "./canonical-imports.js";
import type { DeliveryState } from "./canonical-imports.js";

// ─────────────────────────────────────────────────────────────────────────────
// Constants, Enums & Hard Caps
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
const ID_NO_SLASH_RE = /^[A-Za-z0-9][A-Za-z0-9._:-]*$/;
const ID_WITH_SLASH_RE = /^[A-Za-z0-9][A-Za-z0-9._:/-]*$/;
const STRICT_UINT_RE = /^(?:0|[1-9][0-9]*)$/;
const I32_MIN = -2_147_483_648;
const I32_MAX = 2_147_483_647;
const U16_MAX = 65_535;

export const ATTACH_FRAME_KINDS = [
  "DATA", "RESIZE", "FOCUS", "CREDIT", "CLOSE", "OUTPUT", "FACTS", "GAP",
] as const;
export type AttachFrameKind = (typeof ATTACH_FRAME_KINDS)[number];

export const ATTACH_DIRECTIONS = ["client_to_link", "link_to_client"] as const;
export type AttachDirection = (typeof ATTACH_DIRECTIONS)[number];

export const CLIENT_TO_LINK_KINDS = ["DATA", "RESIZE", "FOCUS", "CREDIT", "CLOSE"] as const;
export const LINK_TO_CLIENT_KINDS = ["OUTPUT", "RESIZE", "FACTS", "CLOSE", "GAP"] as const;

export const ATTACH_STREAM_MODES = ["writer", "observer"] as const;
export type AttachStreamMode = (typeof ATTACH_STREAM_MODES)[number];

export const ATTACH_OUTPUT_STAGES = ["initial_paint", "replacement_paint", "live"] as const;
export type AttachOutputStage = (typeof ATTACH_OUTPUT_STAGES)[number];

export const ATTACH_GAP_REASONS = ["possible_output_gap", "screen_inexact"] as const;
export type AttachGapReason = (typeof ATTACH_GAP_REASONS)[number];

const DELIVERY_STATES = ["not_delivered", "delivery_unknown", "delivered"] as const;
const TERMINAL_STATES = ["live", "finished"] as const;
const SCREEN_EXACTNESS_VALUES = ["exact", "inexact"] as const;
export type AttachTerminalState = (typeof TERMINAL_STATES)[number];
export type AttachScreenExactness = (typeof SCREEN_EXACTNESS_VALUES)[number];

export const ATTACH_VALIDATION_CODES = [
  "not_json", "not_object", "missing_header", "invalid_header", "missing_payload", "invalid_payload",
  "missing_version", "unsupported_version", "missing_kind", "unknown_kind", "missing_stream_id",
  "invalid_stream_id", "stream_id_mismatch", "missing_seq", "invalid_seq", "seq_regression",
  "missing_direction", "invalid_direction", "invalid_direction_for_kind", "direction_mismatch",
  "missing_object_generation", "invalid_object_generation", "generation_mismatch", "missing_length",
  "invalid_length", "length_mismatch", "missing_checksum", "invalid_checksum", "checksum_mismatch",
  "frame_too_large", "payload_too_large", "unknown_field", "invalid_base64", "invalid_enum",
  "invalid_number", "invalid_boolean", "invalid_string",
] as const;
export type AttachValidationCode = (typeof ATTACH_VALIDATION_CODES)[number];

const KIND_SET: ReadonlySet<string> = new Set(ATTACH_FRAME_KINDS);
const DIRECTION_SET: ReadonlySet<string> = new Set(ATTACH_DIRECTIONS);
const C2L_KIND_SET: ReadonlySet<string> = new Set(CLIENT_TO_LINK_KINDS);
const L2C_KIND_SET: ReadonlySet<string> = new Set(LINK_TO_CLIENT_KINDS);
const STREAM_MODE_SET: ReadonlySet<string> = new Set(ATTACH_STREAM_MODES);
const OUTPUT_STAGE_SET: ReadonlySet<string> = new Set(ATTACH_OUTPUT_STAGES);
const GAP_REASON_SET: ReadonlySet<string> = new Set(ATTACH_GAP_REASONS);
const DELIVERY_STATE_SET: ReadonlySet<string> = new Set(DELIVERY_STATES);
const TERMINAL_STATE_SET: ReadonlySet<string> = new Set(TERMINAL_STATES);
const SCREEN_EXACTNESS_SET: ReadonlySet<string> = new Set(SCREEN_EXACTNESS_VALUES);

// ─────────────────────────────────────────────────────────────────────────────
// Error / Close Reason Table (single static projection)
// ─────────────────────────────────────────────────────────────────────────────

const ERROR_ROWS = [
  ["client_detach", "lifecycle", "delivered", false, 1000],
  ["idle_timeout", "lifecycle", "delivered", true, 1000],
  ["expired", "lifecycle", "delivered", true, 1000],
  ["disabled", "lifecycle", "not_delivered", false, 1008],
  ["terminal_finished", "lifecycle", "delivered", false, 1000],
  ["runtime_capability_unsupported", "capability", "not_delivered", false, 1008],
  ["unknown_capability", "capability", "not_delivered", false, 1008],
  ["capability_negotiation_failed", "capability", "not_delivered", false, 1008],
  ["auth_rejected", "auth", "not_delivered", false, 1008],
  ["device_revoked", "auth", "not_delivered", false, 1008],
  ["device_route_unverified", "auth", "not_delivered", false, 1008],
  ["write_refused", "ownership", "not_delivered", false, 1008],
  ["attach_writer_busy", "ownership", "not_delivered", false, 1008],
  ["protocol_violation", "protocol", "not_delivered", false, 1008],
  ["unknown_kind", "protocol", "not_delivered", false, 1008],
  ["frame_too_large", "protocol", "not_delivered", false, 1009],
  ["generation_mismatch", "protocol", "not_delivered", false, 1008],
  ["seq_regression", "protocol", "not_delivered", false, 1008],
  ["stream_id_mismatch", "protocol", "not_delivered", false, 1008],
  ["edge_limit", "capacity", "not_delivered", true, 1013],
  ["credit_exhausted", "capacity", "not_delivered", true, 1013],
  ["workstation_offline", "transport", "not_delivered", true, 1013],
  ["link_disconnected", "transport", "delivery_unknown", false, 1011],
  ["transport_error", "transport", "delivery_unknown", false, 1011],
  ["core_not_found", "core", "not_delivered", false, 1008],
  ["core_unavailable", "core", "not_delivered", true, 1013],
  ["core_needs_framed", "core", "not_delivered", false, 1008],
  ["internal_error", "transport", "delivery_unknown", false, 1011],
] as const;

export type AttachErrorCode = (typeof ERROR_ROWS)[number][0];
export type AttachErrorCategory = (typeof ERROR_ROWS)[number][1];

export interface AttachErrorSpec {
  readonly code: AttachErrorCode;
  readonly category: AttachErrorCategory;
  readonly default_delivery_state: DeliveryState;
  readonly retryable: boolean;
  readonly closes_stream: boolean;
  readonly ws_close_code: number;
}

export const ATTACH_ERROR_TABLE: readonly AttachErrorSpec[] = ERROR_ROWS.map(
  ([code, category, default_delivery_state, retryable, ws_close_code]) => ({
    code,
    category,
    default_delivery_state,
    retryable,
    closes_stream: true,
    ws_close_code,
  }),
);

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
  return direction === "client_to_link" ? C2L_KIND_SET.has(kind) : L2C_KIND_SET.has(kind);
}

// ─────────────────────────────────────────────────────────────────────────────
// Capability Token & Negotiation (fail-closed)
// ─────────────────────────────────────────────────────────────────────────────

const CAP_INT_PARAMS = [
  {
    key: "max_frame",
    field: "max_frame_bytes",
    min: MIN_ATTACH_FRAME_BYTES,
    max: ABSOLUTE_MAX_ATTACH_FRAME_BYTES,
    def: DEFAULT_MAX_ATTACH_FRAME_BYTES,
  },
  {
    key: "max_input_bps",
    field: "max_input_bps",
    min: MIN_INPUT_RATE_BPS,
    max: ABSOLUTE_MAX_INPUT_RATE_BPS,
    def: DEFAULT_MAX_INPUT_RATE_BPS,
  },
  {
    key: "max_streams",
    field: "max_streams",
    min: 1,
    max: ABSOLUTE_MAX_CONCURRENT_STREAMS,
    def: DEFAULT_MAX_CONCURRENT_STREAMS,
  },
] as const;

type CapIntField = (typeof CAP_INT_PARAMS)[number]["field"];
const CAP_INT_BY_KEY = new Map<string, (typeof CAP_INT_PARAMS)[number]>(
  CAP_INT_PARAMS.map((spec) => [spec.key, spec]),
);

export interface AttachCapabilityToken {
  version: typeof ATTACH_STREAM_PROTOCOL_VERSION;
  max_frame_bytes: number;
  max_input_bps: number;
  max_streams: number;
  output_cursor: boolean;
}

export interface AttachNegotiationPolicy {
  edge_enabled: boolean;
  max_frame_bytes: number;
  max_input_bps: number;
  max_streams: number;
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
  const intParts = CAP_INT_PARAMS.map((spec) => `${spec.key}=${cap[spec.field]}`).join(";");
  return `${ATTACH_STREAM_CAPABILITY_NAME};${intParts};output_cursor=${cap.output_cursor ? 1 : 0}`;
}

function parseStrictUint(raw: string): number | null {
  if (!STRICT_UINT_RE.test(raw)) return null;
  const num = Number(raw);
  return Number.isSafeInteger(num) ? num : null;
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
    return { ok: false, code: "unknown_capability", reason: `unknown attach capability '${name}'` };
  }

  const parsedInts: Partial<Record<CapIntField, number>> = {};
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
    const intSpec = CAP_INT_BY_KEY.get(key);
    if (intSpec) {
      if (parsedInts[intSpec.field] !== undefined) {
        return {
          ok: false,
          code: "capability_negotiation_failed",
          reason: `duplicate ${key} parameter`,
        };
      }
      const parsed = parseStrictUint(val);
      if (parsed === null || parsed < intSpec.min || parsed > intSpec.max) {
        return {
          ok: false,
          code: "capability_negotiation_failed",
          reason: `${key} outside ${intSpec.min}..=${intSpec.max}`,
        };
      }
      parsedInts[intSpec.field] = parsed;
    } else if (key === "output_cursor") {
      if (outputCursor !== undefined) {
        return {
          ok: false,
          code: "capability_negotiation_failed",
          reason: "duplicate output_cursor parameter",
        };
      }
      if (val !== "0" && val !== "1") {
        return {
          ok: false,
          code: "capability_negotiation_failed",
          reason: "output_cursor must be 0 or 1",
        };
      }
      outputCursor = val === "1";
    } else {
      return {
        ok: false,
        code: "unknown_capability",
        reason: `unknown attach capability parameter '${key}'`,
      };
    }
  }

  if (
    parsedInts.max_frame_bytes === undefined ||
    parsedInts.max_input_bps === undefined ||
    parsedInts.max_streams === undefined ||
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
      max_frame_bytes: parsedInts.max_frame_bytes,
      max_input_bps: parsedInts.max_input_bps,
      max_streams: parsedInts.max_streams,
      output_cursor: outputCursor,
    },
  };
}

function isAttachStreamNamespace(token: string): boolean {
  const head = token.split(";", 1)[0] ?? "";
  return head === "attach_stream" || head.startsWith("attach_stream_");
}

function parseSingleCapability(
  tokens: readonly string[],
  filterNamespace: boolean,
  missingReason: string,
  dupReason: string,
): CapabilityParseResult {
  let found: AttachCapabilityToken | undefined;
  for (const token of tokens) {
    if (filterNamespace && !isAttachStreamNamespace(token)) continue;
    const parsed = parseAttachCapabilityToken(token);
    if (!parsed.ok) return parsed;
    if (found !== undefined) {
      return { ok: false, code: "capability_negotiation_failed", reason: dupReason };
    }
    found = parsed.capability;
  }
  if (found === undefined) {
    return { ok: false, code: "runtime_capability_unsupported", reason: missingReason };
  }
  return { ok: true, capability: found };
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

  const invalidPolicy =
    CAP_INT_PARAMS.some((spec) => !checkSafeIntRange(policy[spec.field], spec.min, spec.max)) ||
    !Number.isSafeInteger(policy.max_lifetime_ms) ||
    policy.max_lifetime_ms <= 0 ||
    !Number.isSafeInteger(policy.idle_timeout_ms) ||
    policy.idle_timeout_ms <= 0 ||
    policy.idle_timeout_ms > policy.max_lifetime_ms;
  if (invalidPolicy) {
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

  const clientRes = parseSingleCapability(
    requestedCapabilities,
    false,
    "caller did not request attach_stream_v1 capability",
    "duplicate attach_stream_v1 capability requested",
  );
  if (!clientRes.ok) return clientRes;

  const linkRes = parseSingleCapability(
    linkCapabilities,
    true,
    "target link did not advertise attach_stream_v1 capability",
    "link advertised duplicate attach_stream_v1 capability",
  );
  if (!linkRes.ok) return linkRes;

  const negotiatedToken: AttachCapabilityToken = {
    version: ATTACH_STREAM_PROTOCOL_VERSION,
    max_frame_bytes: Math.min(
      clientRes.capability.max_frame_bytes,
      linkRes.capability.max_frame_bytes,
      policy.max_frame_bytes,
    ),
    max_input_bps: Math.min(
      clientRes.capability.max_input_bps,
      linkRes.capability.max_input_bps,
      policy.max_input_bps,
    ),
    max_streams: Math.min(
      clientRes.capability.max_streams,
      linkRes.capability.max_streams,
      policy.max_streams,
    ),
    output_cursor:
      clientRes.capability.output_cursor && linkRes.capability.output_cursor && policy.output_cursor,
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

export interface AttachDataPayload { data_b64: string; }
export interface AttachResizePayload { cols: number; rows: number; before_replacement_paint?: boolean; }
export interface AttachFocusPayload { focused: boolean; }
export interface AttachCreditPayload { bytes: number; }
export interface AttachClosePayload { reason: AttachErrorCode; delivery_state: DeliveryState; message?: string; }
export interface AttachOutputPayload { stage: AttachOutputStage; data_b64: string; }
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

type AttachFailure = {
  ok: false;
  validation_code: AttachValidationCode;
  error_code: AttachErrorCode;
  reason: string;
};
export type AttachValidationResult = { ok: true } | AttachFailure;
export type AttachDecodeResult = { ok: true; frame: AttachFrame } | AttachFailure;
export type AttachEncodeResult = { ok: true; raw: string; bytes: number } | AttachFailure;

const TEXT_ENCODER = new TextEncoder();

function fail(validationCode: AttachValidationCode, reason: string): AttachFailure {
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
      crc = (crc >>> 1) ^ (0xedb88320 & -(crc & 1));
    }
  }
  return (~crc) >>> 0;
}

export function formatCrc32(bytes: Uint8Array): string {
  return CHECKSUM_PREFIX + crc32Ieee(bytes).toString(16).padStart(8, "0");
}

function canonicalJson(value: unknown, depth: number): string {
  if (depth > CANONICAL_MAX_DEPTH) throw new Error(`nesting exceeds max depth ${CANONICAL_MAX_DEPTH}`);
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
    return "{" + keys.map((k) => `${JSON.stringify(k)}:${canonicalJson(obj[k], depth + 1)}`).join(",") + "}";
  }
  throw new Error("unsupported JSON value");
}

export function computePayloadLengthAndChecksum(
  payload: unknown,
): { ok: true; length: number; checksum: string } | AttachFailure {
  try {
    const bytes = TEXT_ENCODER.encode(canonicalJson(payload, 0));
    return { ok: true, length: bytes.byteLength, checksum: formatCrc32(bytes) };
  } catch (err) {
    return fail("invalid_payload", `canonicalize payload: ${err instanceof Error ? err.message : String(err)}`);
  }
}

function base64Sextet(code: number): number {
  if (code >= 65 && code <= 90) return code - 65;
  if (code >= 97 && code <= 122) return code - 97 + 26;
  if (code >= 48 && code <= 57) return code - 48 + 52;
  if (code === 43) return 62;
  if (code === 47) return 63;
  return -1;
}

/** Strictly validates canonical RFC 4648 standard base64 and returns decoded byte count, or null. */
export function validateStandardBase64(input: string): number | null {
  if (input.length === 0) return 0;
  const len = input.length;
  if (len % 4 !== 0) return null;
  for (let i = 0; i < len - 2; i += 1) {
    if (base64Sextet(input.charCodeAt(i)) < 0) return null;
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
      const s3 = base64Sextet(cPrev);
      if (s3 < 0 || (s3 & 0x03) !== 0) return null;
      pad = 1;
    }
  } else if (base64Sextet(cPrev) < 0 || base64Sextet(cLast) < 0) {
    return null;
  }
  return (len / 4) * 3 - pad;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function effectiveLimits(options?: AttachValidationOptions): { maxFrameBytes: number; maxPayloadBytes: number } {
  const maxFrameBytes = Math.min(options?.max_frame_bytes ?? DEFAULT_MAX_ATTACH_FRAME_BYTES, ABSOLUTE_MAX_ATTACH_FRAME_BYTES);
  const maxPayloadBytes = Math.min(options?.max_payload_bytes ?? maxFrameBytes, maxFrameBytes, ABSOLUTE_MAX_ATTACH_FRAME_BYTES);
  return { maxFrameBytes, maxPayloadBytes };
}

function checkAllowedKeys(obj: Record<string, unknown>, allowed: ReadonlySet<string>, context: string): AttachValidationResult {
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

function isValidId(value: unknown, maxLen: number, allowSlash: boolean): value is string {
  return (
    typeof value === "string" &&
    value.length > 0 &&
    value.length <= maxLen &&
    (allowSlash ? ID_WITH_SLASH_RE : ID_NO_SLASH_RE).test(value)
  );
}

function checkBase64Field(
  value: unknown,
  kindLabel: string,
  requireNonEmpty: boolean,
): { ok: true; value: string } | AttachFailure {
  if (typeof value !== "string") return fail("invalid_string", `${kindLabel}.data_b64 must be a string`);
  const decodedLen = validateStandardBase64(value);
  if (decodedLen === null) return fail("invalid_base64", `${kindLabel}.data_b64 must be canonical standard base64`);
  if (requireNonEmpty && decodedLen === 0) return fail("invalid_payload", `${kindLabel} payload must contain at least 1 byte`);
  return { ok: true, value };
}

function checkOptString(
  value: unknown,
  name: string,
  minLen: number,
  maxLen: number,
): { ok: true; value: string | undefined } | AttachFailure {
  if (value === undefined) return { ok: true, value: undefined };
  if (typeof value !== "string" || value.length < minLen || value.length > maxLen) {
    return fail("invalid_string", `${name} length must be ${minLen}..=${maxLen}`);
  }
  return { ok: true, value };
}

const ROOT_KEYS = new Set(["header", "payload"]);
const HEADER_KEYS = new Set([
  "version", "kind", "stream_id", "seq", "direction", "object_generation", "length", "checksum",
]);
const PAYLOAD_KEYS = {
  DATA: new Set(["data_b64"]),
  RESIZE_C2L: new Set(["cols", "rows"]),
  RESIZE_L2C: new Set(["cols", "rows", "before_replacement_paint"]),
  FOCUS: new Set(["focused"]),
  CREDIT: new Set(["bytes"]),
  CLOSE: new Set(["reason", "delivery_state", "message"]),
  OUTPUT: new Set(["stage", "data_b64"]),
  FACTS: new Set(["address", "state", "screen", "cols", "rows", "object_generation", "mode", "exit_code", "reason"]),
  GAP: new Set(["reason", "resumed", "history_lines", "message"]),
} as const;

function parseHeader(
  raw: Record<string, unknown>,
  maxPayloadBytes: number,
): { ok: true; header: AttachFrameHeader } | AttachFailure {
  const unknownCheck = checkAllowedKeys(raw, HEADER_KEYS, "header");
  if (!unknownCheck.ok) return unknownCheck;

  if (raw.version === undefined) return fail("missing_version", "header.version required");
  if (!checkSafeIntRange(raw.version, ATTACH_STREAM_PROTOCOL_VERSION, ATTACH_STREAM_PROTOCOL_VERSION)) {
    return fail("unsupported_version", `unsupported attach_stream version ${String(raw.version)}`);
  }

  if (raw.kind === undefined) return fail("missing_kind", "header.kind required");
  if (typeof raw.kind !== "string" || !KIND_SET.has(raw.kind)) {
    return fail("unknown_kind", "unknown attach frame kind");
  }
  const kind = raw.kind as AttachFrameKind;

  if (raw.stream_id === undefined) return fail("missing_stream_id", "header.stream_id required");
  if (!isValidId(raw.stream_id, MAX_STREAM_ID_LEN, false)) {
    return fail("invalid_stream_id", "header.stream_id invalid");
  }

  if (raw.seq === undefined) return fail("missing_seq", "header.seq required");
  if (!checkSafeIntRange(raw.seq, 1, Number.MAX_SAFE_INTEGER)) {
    return fail("invalid_seq", "header.seq must be a positive safe integer");
  }

  if (raw.direction === undefined) return fail("missing_direction", "header.direction required");
  if (typeof raw.direction !== "string" || !DIRECTION_SET.has(raw.direction)) {
    return fail("invalid_direction", "header.direction invalid");
  }
  const direction = raw.direction as AttachDirection;
  if (!isKindAllowedForDirection(kind, direction)) {
    return fail("invalid_direction_for_kind", `frame kind ${kind} is not allowed in direction ${direction}`);
  }

  if (raw.object_generation === undefined) return fail("missing_object_generation", "header.object_generation required");
  if (!isValidId(raw.object_generation, MAX_OBJECT_GENERATION_LEN, true)) {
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

function checkContext(header: AttachFrameHeader, context: AttachStreamContext): AttachValidationResult {
  if (context.expected_stream_id !== undefined && header.stream_id !== context.expected_stream_id) {
    return fail("stream_id_mismatch", `frame stream_id '${header.stream_id}' != expected '${context.expected_stream_id}'`);
  }
  if (context.expected_direction !== undefined && header.direction !== context.expected_direction) {
    return fail("direction_mismatch", `frame direction '${header.direction}' != expected '${context.expected_direction}'`);
  }
  if (context.expected_object_generation !== undefined && header.object_generation !== context.expected_object_generation) {
    return fail("generation_mismatch", `frame object_generation '${header.object_generation}' != bound '${context.expected_object_generation}'`);
  }
  if (context.last_seq !== undefined && header.seq <= context.last_seq) {
    return fail("seq_regression", `frame seq ${header.seq} <= last_seq ${context.last_seq}`);
  }
  return { ok: true };
}

function parsePayload(header: AttachFrameHeader, raw: Record<string, unknown>): AttachDecodeResult {
  switch (header.kind) {
    case "DATA": {
      const k = checkAllowedKeys(raw, PAYLOAD_KEYS.DATA, "DATA payload");
      if (!k.ok) return k;
      const b64 = checkBase64Field(raw.data_b64, "DATA", true);
      if (!b64.ok) return b64;
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "DATA" }, payload: { data_b64: b64.value } } };
    }
    case "RESIZE": {
      const allowed = header.direction === "client_to_link" ? PAYLOAD_KEYS.RESIZE_C2L : PAYLOAD_KEYS.RESIZE_L2C;
      const k = checkAllowedKeys(raw, allowed, "RESIZE payload");
      if (!k.ok) return k;
      if (!checkSafeIntRange(raw.cols, 1, U16_MAX)) return fail("invalid_number", `RESIZE.cols must be in 1..=${U16_MAX}`);
      if (!checkSafeIntRange(raw.rows, 1, U16_MAX)) return fail("invalid_number", `RESIZE.rows must be in 1..=${U16_MAX}`);
      if (raw.before_replacement_paint !== undefined && typeof raw.before_replacement_paint !== "boolean") {
        return fail("invalid_boolean", "RESIZE.before_replacement_paint must be boolean");
      }
      const payload: AttachResizePayload = {
        cols: raw.cols,
        rows: raw.rows,
        ...(raw.before_replacement_paint !== undefined ? { before_replacement_paint: raw.before_replacement_paint } : {}),
      };
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "RESIZE" }, payload } };
    }
    case "FOCUS": {
      const k = checkAllowedKeys(raw, PAYLOAD_KEYS.FOCUS, "FOCUS payload");
      if (!k.ok) return k;
      if (typeof raw.focused !== "boolean") return fail("invalid_boolean", "FOCUS.focused must be boolean");
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "FOCUS" }, payload: { focused: raw.focused } } };
    }
    case "CREDIT": {
      const k = checkAllowedKeys(raw, PAYLOAD_KEYS.CREDIT, "CREDIT payload");
      if (!k.ok) return k;
      if (!checkSafeIntRange(raw.bytes, 1, MAX_CREDIT_BYTES)) {
        return fail("invalid_number", `CREDIT.bytes must be in 1..=${MAX_CREDIT_BYTES}`);
      }
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "CREDIT" }, payload: { bytes: raw.bytes } } };
    }
    case "CLOSE": {
      const k = checkAllowedKeys(raw, PAYLOAD_KEYS.CLOSE, "CLOSE payload");
      if (!k.ok) return k;
      if (typeof raw.reason !== "string" || !ATTACH_ERROR_BY_CODE.has(raw.reason)) {
        return fail("invalid_enum", "CLOSE.reason invalid");
      }
      if (typeof raw.delivery_state !== "string" || !DELIVERY_STATE_SET.has(raw.delivery_state)) {
        return fail("invalid_enum", "CLOSE.delivery_state invalid");
      }
      const msg = checkOptString(raw.message, "CLOSE.message", 0, MAX_CLOSE_MESSAGE_LEN);
      if (!msg.ok) return msg;
      const payload: AttachClosePayload = {
        reason: raw.reason as AttachErrorCode,
        delivery_state: raw.delivery_state as DeliveryState,
        ...(msg.value !== undefined ? { message: msg.value } : {}),
      };
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "CLOSE" }, payload } };
    }
    case "OUTPUT": {
      const k = checkAllowedKeys(raw, PAYLOAD_KEYS.OUTPUT, "OUTPUT payload");
      if (!k.ok) return k;
      if (typeof raw.stage !== "string" || !OUTPUT_STAGE_SET.has(raw.stage)) {
        return fail("invalid_enum", "OUTPUT.stage invalid");
      }
      const stage = raw.stage as AttachOutputStage;
      const b64 = checkBase64Field(raw.data_b64, "OUTPUT", stage === "live");
      if (!b64.ok) return b64;
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "OUTPUT" }, payload: { stage, data_b64: b64.value } } };
    }
    case "FACTS": {
      const k = checkAllowedKeys(raw, PAYLOAD_KEYS.FACTS, "FACTS payload");
      if (!k.ok) return k;
      if (!isValidId(raw.address, MAX_TERMINAL_ADDRESS_LEN, true)) return fail("invalid_string", "FACTS.address invalid");
      if (typeof raw.state !== "string" || !TERMINAL_STATE_SET.has(raw.state)) return fail("invalid_enum", "FACTS.state invalid");
      if (typeof raw.screen !== "string" || !SCREEN_EXACTNESS_SET.has(raw.screen)) return fail("invalid_enum", "FACTS.screen invalid");
      if (!checkSafeIntRange(raw.cols, 0, U16_MAX)) return fail("invalid_number", `FACTS.cols must be in 0..=${U16_MAX}`);
      if (!checkSafeIntRange(raw.rows, 0, U16_MAX)) return fail("invalid_number", `FACTS.rows must be in 0..=${U16_MAX}`);
      if (!isValidId(raw.object_generation, MAX_OBJECT_GENERATION_LEN, true)) {
        return fail("invalid_object_generation", "FACTS.object_generation invalid");
      }
      if (raw.object_generation !== header.object_generation) {
        return fail("generation_mismatch", "FACTS.object_generation does not match header.object_generation");
      }
      if (typeof raw.mode !== "string" || !STREAM_MODE_SET.has(raw.mode)) return fail("invalid_enum", "FACTS.mode invalid");

      let exitCode: number | null | undefined;
      if (raw.exit_code !== undefined) {
        if (raw.exit_code === null) exitCode = null;
        else if (checkSafeIntRange(raw.exit_code, I32_MIN, I32_MAX)) exitCode = raw.exit_code;
        else return fail("invalid_number", "FACTS.exit_code must be i32 or null");
      }
      let reason: string | null | undefined;
      if (raw.reason !== undefined) {
        if (raw.reason === null) reason = null;
        else {
          const r = checkOptString(raw.reason, "FACTS.reason", 1, MAX_FACTS_REASON_LEN);
          if (!r.ok) return r;
          reason = r.value;
        }
      }
      const payload: AttachFactsPayload = {
        address: raw.address,
        state: raw.state as AttachTerminalState,
        screen: raw.screen as AttachScreenExactness,
        cols: raw.cols,
        rows: raw.rows,
        object_generation: raw.object_generation,
        mode: raw.mode as AttachStreamMode,
        ...(exitCode !== undefined ? { exit_code: exitCode } : {}),
        ...(reason !== undefined ? { reason } : {}),
      };
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "FACTS" }, payload } };
    }
    case "GAP": {
      const k = checkAllowedKeys(raw, PAYLOAD_KEYS.GAP, "GAP payload");
      if (!k.ok) return k;
      if (typeof raw.reason !== "string" || !GAP_REASON_SET.has(raw.reason)) return fail("invalid_enum", "GAP.reason invalid");
      if (typeof raw.resumed !== "boolean") return fail("invalid_boolean", "GAP.resumed must be boolean");
      if (raw.history_lines !== undefined && !checkSafeIntRange(raw.history_lines, 0, U16_MAX)) {
        return fail("invalid_number", `GAP.history_lines must be in 0..=${U16_MAX}`);
      }
      const msg = checkOptString(raw.message, "GAP.message", 0, MAX_CLOSE_MESSAGE_LEN);
      if (!msg.ok) return msg;
      const payload: AttachGapPayload = {
        reason: raw.reason as AttachGapReason,
        resumed: raw.resumed,
        ...(raw.history_lines !== undefined ? { history_lines: raw.history_lines } : {}),
        ...(msg.value !== undefined ? { message: msg.value } : {}),
      };
      return { ok: true, frame: { header: header as AttachFrameHeader & { kind: "GAP" }, payload } };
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
  return decodeAttachValue(
    {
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
    },
    options,
  );
}

export function validateAttachValue(
  value: unknown,
  options?: AttachValidationOptions,
  context?: AttachStreamContext,
): AttachValidationResult {
  const res = decodeAttachValue(value, options, context);
  return res.ok ? { ok: true } : res;
}

export function decodeAttachValue(
  value: unknown,
  options?: AttachValidationOptions,
  context?: AttachStreamContext,
): AttachDecodeResult {
  const { maxPayloadBytes } = effectiveLimits(options);
  if (!isPlainObject(value)) return fail("not_object", "frame must be a JSON object");
  if (value.header === undefined) return fail("missing_header", "frame.header required");
  if (value.payload === undefined) return fail("missing_payload", "frame.payload required");
  const rootUnknown = checkAllowedKeys(value, ROOT_KEYS, "frame");
  if (!rootUnknown.ok) return rootUnknown;

  if (!isPlainObject(value.header)) return fail("invalid_header", "frame.header must be an object");
  const headerRes = parseHeader(value.header, maxPayloadBytes);
  if (!headerRes.ok) return headerRes;

  if (context !== undefined) {
    const ctxRes = checkContext(headerRes.header, context);
    if (!ctxRes.ok) return ctxRes;
  }

  if (!isPlainObject(value.payload)) return fail("invalid_payload", "frame.payload must be an object");

  const computed = computePayloadLengthAndChecksum(value.payload);
  if (!computed.ok) return computed;
  if (computed.length > maxPayloadBytes) {
    return fail("payload_too_large", `canonical payload is ${computed.length} bytes; budget is ${maxPayloadBytes}`);
  }
  if (computed.length !== headerRes.header.length) {
    return fail("length_mismatch", `header.length ${headerRes.header.length} != canonical ${computed.length}`);
  }
  if (computed.checksum !== headerRes.header.checksum) {
    return fail("checksum_mismatch", `header.checksum ${headerRes.header.checksum} != computed ${computed.checksum}`);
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
  const check = decodeAttachValue(frame, options);
  if (!check.ok) return check;
  let raw: string;
  try {
    raw = canonicalJson(check.frame, 0);
  } catch {
    return fail("invalid_payload", "JSON encode failed");
  }
  const bytes = utf8ByteLength(raw);
  if (bytes > maxFrameBytes) {
    return fail("frame_too_large", `encoded frame is ${bytes} bytes; budget is ${maxFrameBytes}`);
  }
  return { ok: true, raw, bytes };
}
