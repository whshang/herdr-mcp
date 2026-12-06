//! Edge `attach_stream_v1` schema, capability negotiation, error/close table,
//! and strict canonical frame encode/decode/validation.
//!
//! Wire-identical counterpart of `edge/cloudflare/src/attach-stream.ts`,
//! locked by `tests/fixtures/attach-stream-v1-shared.json`.

use crate::canonical_json::{canonical_bytes, canonical_json};
use crate::protocol::{DeliveryState, OptionalNullable};
use crate::validation::{DEFAULT_MAX_FRAME_BYTES, MAX_CAPABILITY_LEN};
use serde_json::{Map, Value};

pub const ATTACH_STREAM_PROTOCOL_VERSION: u64 = 1;
pub const ATTACH_STREAM_PROTOCOL_VERSION_STRING: &str = "1";
pub const ATTACH_STREAM_CAPABILITY_NAME: &str = "attach_stream_v1";

pub const ABSOLUTE_MAX_ATTACH_FRAME_BYTES: usize = DEFAULT_MAX_FRAME_BYTES; // 1 MiB
pub const DEFAULT_MAX_ATTACH_FRAME_BYTES: usize = 65_536; // 64 KiB
pub const MIN_ATTACH_FRAME_BYTES: usize = 4_096; // 4 KiB
pub const DEFAULT_MAX_INPUT_RATE_BPS: u64 = 65_536;
pub const MIN_INPUT_RATE_BPS: u64 = 1_024;
pub const ABSOLUTE_MAX_INPUT_RATE_BPS: u64 = 262_144;
pub const DEFAULT_MAX_CONCURRENT_STREAMS: u32 = 4;
pub const ABSOLUTE_MAX_CONCURRENT_STREAMS: u32 = 16;
pub const DEFAULT_MAX_LIFETIME_MS: u64 = 1_800_000; // 30 minutes
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000; // 5 minutes
pub const MAX_CREDIT_BYTES: u32 = 4_194_304; // 4 MiB

pub const MAX_STREAM_ID_LEN: usize = 128;
pub const MAX_OBJECT_GENERATION_LEN: usize = 256;
pub const MAX_TERMINAL_ADDRESS_LEN: usize = 128;
pub const MAX_CLOSE_MESSAGE_LEN: usize = 512;
pub const MAX_FACTS_REASON_LEN: usize = 128;

const MAX_SAFE_INTEGER_U64: u64 = 9_007_199_254_740_991;
const CANONICAL_MAX_DEPTH: usize = 16;
const CHECKSUM_PREFIX: &str = "crc32:";
const CHECKSUM_LEN: usize = 6 + 8;

pub const CLIENT_TO_LINK_KINDS: &[&str] = &["DATA", "RESIZE", "FOCUS", "CREDIT", "CLOSE"];
pub const LINK_TO_CLIENT_KINDS: &[&str] = &["OUTPUT", "RESIZE", "FACTS", "CLOSE", "GAP"];

pub const ATTACH_VALIDATION_CODES: &[&str] = &[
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
];

const HEADER_FIELDS: &[&str] = &[
    "version",
    "kind",
    "stream_id",
    "seq",
    "direction",
    "object_generation",
    "length",
    "checksum",
];

macro_rules! str_enum {
    ($vis:vis enum $name:ident, const $strings:ident { $($var:ident => $wire:literal),+ $(,)? }) => {
        str_enum!($vis enum $name { $($var => $wire,)+ });
        pub const $strings: &[&str] = &[$($wire,)+];
    };
    ($vis:vis enum $name:ident { $($var:ident => $wire:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        $vis enum $name { $($var,)+ }

        impl $name {
            pub const ALL: &'static [Self] = &[$(Self::$var,)+];
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$var => $wire,)+ }
            }
            pub fn parse(value: &str) -> Option<Self> {
                match value { $($wire => Some(Self::$var),)+ _ => None }
            }
        }
    };
}

str_enum!(pub enum AttachFrameKind, const ATTACH_FRAME_KINDS {
    Data => "DATA",
    Resize => "RESIZE",
    Focus => "FOCUS",
    Credit => "CREDIT",
    Close => "CLOSE",
    Output => "OUTPUT",
    Facts => "FACTS",
    Gap => "GAP",
});

impl AttachFrameKind {
    pub fn is_allowed_for_direction(self, direction: AttachDirection) -> bool {
        let allowed = match direction {
            AttachDirection::ClientToLink => CLIENT_TO_LINK_KINDS,
            AttachDirection::LinkToClient => LINK_TO_CLIENT_KINDS,
        };
        allowed.contains(&self.as_str())
    }
}

str_enum!(pub enum AttachDirection, const ATTACH_DIRECTIONS {
    ClientToLink => "client_to_link",
    LinkToClient => "link_to_client",
});

str_enum!(pub enum AttachStreamMode, const ATTACH_STREAM_MODES {
    Writer => "writer",
    Observer => "observer",
});

str_enum!(pub enum AttachOutputStage, const ATTACH_OUTPUT_STAGES {
    InitialPaint => "initial_paint",
    ReplacementPaint => "replacement_paint",
    Live => "live",
});

str_enum!(pub enum AttachGapReason, const ATTACH_GAP_REASONS {
    PossibleOutputGap => "possible_output_gap",
    ScreenInexact => "screen_inexact",
});

str_enum!(pub enum AttachTerminalState {
    Live => "live",
    Finished => "finished",
});

str_enum!(pub enum AttachScreenExactness {
    Exact => "exact",
    Inexact => "inexact",
});

str_enum!(pub enum AttachErrorCategory {
    Lifecycle => "lifecycle",
    Capability => "capability",
    Auth => "auth",
    Ownership => "ownership",
    Protocol => "protocol",
    Capacity => "capacity",
    Transport => "transport",
    Core => "core",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachErrorSpec {
    pub code: AttachErrorCode,
    pub category: AttachErrorCategory,
    pub default_delivery_state: DeliveryState,
    pub retryable: bool,
    pub closes_stream: bool,
    pub ws_close_code: u16,
}

macro_rules! define_attach_errors {
    {$($var:ident => ($wire:literal, $cat:ident, $deliv:ident, $retry:expr, $ws:expr);)+} => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum AttachErrorCode { $($var,)+ }

        impl AttachErrorCode {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$var => $wire,)+ }
            }
            pub fn parse(value: &str) -> Option<Self> {
                match value { $($wire => Some(Self::$var),)+ _ => None }
            }
            pub fn spec(self) -> &'static AttachErrorSpec {
                &ATTACH_ERROR_TABLE[self as usize]
            }
        }

        pub const ATTACH_ERROR_TABLE: &[AttachErrorSpec] = &[$(
            AttachErrorSpec {
                code: AttachErrorCode::$var,
                category: AttachErrorCategory::$cat,
                default_delivery_state: DeliveryState::$deliv,
                retryable: $retry,
                closes_stream: true,
                ws_close_code: $ws,
            },
        )+];
    };
}

define_attach_errors! {
    ClientDetach => ("client_detach", Lifecycle, Delivered, false, 1000);
    IdleTimeout => ("idle_timeout", Lifecycle, Delivered, true, 1000);
    Expired => ("expired", Lifecycle, Delivered, true, 1000);
    Disabled => ("disabled", Lifecycle, NotDelivered, false, 1008);
    TerminalFinished => ("terminal_finished", Lifecycle, Delivered, false, 1000);
    RuntimeCapabilityUnsupported => ("runtime_capability_unsupported", Capability, NotDelivered, false, 1008);
    UnknownCapability => ("unknown_capability", Capability, NotDelivered, false, 1008);
    CapabilityNegotiationFailed => ("capability_negotiation_failed", Capability, NotDelivered, false, 1008);
    AuthRejected => ("auth_rejected", Auth, NotDelivered, false, 1008);
    DeviceRevoked => ("device_revoked", Auth, NotDelivered, false, 1008);
    DeviceRouteUnverified => ("device_route_unverified", Auth, NotDelivered, false, 1008);
    WriteRefused => ("write_refused", Ownership, NotDelivered, false, 1008);
    AttachWriterBusy => ("attach_writer_busy", Ownership, NotDelivered, false, 1008);
    ProtocolViolation => ("protocol_violation", Protocol, NotDelivered, false, 1008);
    UnknownKind => ("unknown_kind", Protocol, NotDelivered, false, 1008);
    FrameTooLarge => ("frame_too_large", Protocol, NotDelivered, false, 1009);
    GenerationMismatch => ("generation_mismatch", Protocol, NotDelivered, false, 1008);
    SeqRegression => ("seq_regression", Protocol, NotDelivered, false, 1008);
    StreamIdMismatch => ("stream_id_mismatch", Protocol, NotDelivered, false, 1008);
    EdgeLimit => ("edge_limit", Capacity, NotDelivered, true, 1013);
    CreditExhausted => ("credit_exhausted", Capacity, NotDelivered, true, 1013);
    WorkstationOffline => ("workstation_offline", Transport, NotDelivered, true, 1013);
    LinkDisconnected => ("link_disconnected", Transport, DeliveryUnknown, false, 1011);
    TransportError => ("transport_error", Transport, DeliveryUnknown, false, 1011);
    CoreNotFound => ("core_not_found", Core, NotDelivered, false, 1008);
    CoreUnavailable => ("core_unavailable", Core, NotDelivered, true, 1013);
    CoreNeedsFramed => ("core_needs_framed", Core, NotDelivered, false, 1008);
    InternalError => ("internal_error", Transport, DeliveryUnknown, false, 1011);
}

pub fn lookup_attach_error(code: &str) -> Option<&'static AttachErrorSpec> {
    AttachErrorCode::parse(code).map(AttachErrorCode::spec)
}

pub fn map_validation_code_to_attach_error(validation_code: &str) -> AttachErrorCode {
    match validation_code {
        "unknown_kind" => AttachErrorCode::UnknownKind,
        "frame_too_large" | "payload_too_large" => AttachErrorCode::FrameTooLarge,
        "generation_mismatch" => AttachErrorCode::GenerationMismatch,
        "seq_regression" => AttachErrorCode::SeqRegression,
        "stream_id_mismatch" => AttachErrorCode::StreamIdMismatch,
        _ => AttachErrorCode::ProtocolViolation,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Capability token & negotiation (fail-closed)
// ─────────────────────────────────────────────────────────────────────────────

struct CapIntSpec {
    key: &'static str,
    min: u64,
    max: u64,
}

impl CapIntSpec {
    const fn in_bounds(&self, value: u64) -> bool {
        value >= self.min && value <= self.max
    }
}

const CAP_FRAME: CapIntSpec = CapIntSpec {
    key: "max_frame",
    min: MIN_ATTACH_FRAME_BYTES as u64,
    max: ABSOLUTE_MAX_ATTACH_FRAME_BYTES as u64,
};
const CAP_INPUT_BPS: CapIntSpec = CapIntSpec {
    key: "max_input_bps",
    min: MIN_INPUT_RATE_BPS,
    max: ABSOLUTE_MAX_INPUT_RATE_BPS,
};
const CAP_STREAMS: CapIntSpec = CapIntSpec {
    key: "max_streams",
    min: 1,
    max: ABSOLUTE_MAX_CONCURRENT_STREAMS as u64,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachCapabilityToken {
    pub version: u64,
    pub max_frame_bytes: usize,
    pub max_input_bps: u64,
    pub max_streams: u32,
    pub output_cursor: bool,
}

impl Default for AttachCapabilityToken {
    fn default() -> Self {
        Self {
            version: ATTACH_STREAM_PROTOCOL_VERSION,
            max_frame_bytes: DEFAULT_MAX_ATTACH_FRAME_BYTES,
            max_input_bps: DEFAULT_MAX_INPUT_RATE_BPS,
            max_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
            output_cursor: false,
        }
    }
}

impl AttachCapabilityToken {
    pub fn format_token(self) -> String {
        format!(
            "{ATTACH_STREAM_CAPABILITY_NAME};{}={};{}={};{}={};output_cursor={}",
            CAP_FRAME.key,
            self.max_frame_bytes,
            CAP_INPUT_BPS.key,
            self.max_input_bps,
            CAP_STREAMS.key,
            self.max_streams,
            u8::from(self.output_cursor),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachCapabilityError {
    pub code: AttachErrorCode,
    pub reason: String,
}

impl AttachCapabilityError {
    fn new(code: AttachErrorCode, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachNegotiationPolicy {
    pub edge_enabled: bool,
    pub max_frame_bytes: usize,
    pub max_input_bps: u64,
    pub max_streams: u32,
    pub output_cursor: bool,
    pub max_lifetime_ms: u64,
    pub idle_timeout_ms: u64,
}

impl Default for AttachNegotiationPolicy {
    fn default() -> Self {
        Self {
            edge_enabled: true,
            max_frame_bytes: DEFAULT_MAX_ATTACH_FRAME_BYTES,
            max_input_bps: DEFAULT_MAX_INPUT_RATE_BPS,
            max_streams: DEFAULT_MAX_CONCURRENT_STREAMS,
            output_cursor: false,
            max_lifetime_ms: DEFAULT_MAX_LIFETIME_MS,
            idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedAttachCapability {
    pub version: u64,
    pub capability_token: String,
    pub max_frame_bytes: usize,
    pub max_input_bps: u64,
    pub max_streams: u32,
    pub output_cursor: bool,
    pub max_lifetime_ms: u64,
    pub idle_timeout_ms: u64,
}

fn parse_strict_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn parse_cap_int(
    slot: &mut Option<u64>,
    spec: &CapIntSpec,
    raw: &str,
) -> Result<(), AttachCapabilityError> {
    if slot.is_some() {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::CapabilityNegotiationFailed,
            format!("duplicate {} parameter", spec.key),
        ));
    }
    let parsed = parse_strict_u64(raw)
        .filter(|&v| spec.in_bounds(v))
        .ok_or_else(|| {
            AttachCapabilityError::new(
                AttachErrorCode::CapabilityNegotiationFailed,
                format!("{} outside {}..={}", spec.key, spec.min, spec.max),
            )
        })?;
    *slot = Some(parsed);
    Ok(())
}

/// Parse a single `attach_stream_v1;...` capability token; unknown capabilities,
/// parameters, duplicates, missing parameters, or out-of-bounds limits fail closed.
pub fn parse_attach_capability_token(
    token: &str,
) -> Result<AttachCapabilityToken, AttachCapabilityError> {
    if token.is_empty() || token.encode_utf16().count() > MAX_CAPABILITY_LEN {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::CapabilityNegotiationFailed,
            format!("capability token length must be 1..={MAX_CAPABILITY_LEN}"),
        ));
    }

    let mut parts = token.split(';');
    let name = parts.next().unwrap_or_default();
    if name != ATTACH_STREAM_CAPABILITY_NAME {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::UnknownCapability,
            format!("unknown attach capability '{name}'"),
        ));
    }

    let (mut max_frame, mut max_input_bps, mut max_streams, mut output_cursor) =
        (None, None, None, None);

    for segment in parts {
        let Some((key, val)) = segment.split_once('=') else {
            return Err(AttachCapabilityError::new(
                AttachErrorCode::CapabilityNegotiationFailed,
                format!("malformed capability parameter '{segment}'"),
            ));
        };
        match key {
            k if k == CAP_FRAME.key => parse_cap_int(&mut max_frame, &CAP_FRAME, val)?,
            k if k == CAP_INPUT_BPS.key => parse_cap_int(&mut max_input_bps, &CAP_INPUT_BPS, val)?,
            k if k == CAP_STREAMS.key => parse_cap_int(&mut max_streams, &CAP_STREAMS, val)?,
            "output_cursor" => {
                if output_cursor.is_some() {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        "duplicate output_cursor parameter",
                    ));
                }
                output_cursor = Some(match val {
                    "0" => false,
                    "1" => true,
                    _ => {
                        return Err(AttachCapabilityError::new(
                            AttachErrorCode::CapabilityNegotiationFailed,
                            "output_cursor must be 0 or 1",
                        ));
                    }
                });
            }
            _ => {
                return Err(AttachCapabilityError::new(
                    AttachErrorCode::UnknownCapability,
                    format!("unknown attach capability parameter '{key}'"),
                ));
            }
        }
    }

    let (Some(max_frame), Some(max_input_bps), Some(max_streams), Some(output_cursor)) =
        (max_frame, max_input_bps, max_streams, output_cursor)
    else {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::CapabilityNegotiationFailed,
            "missing required attach_stream_v1 capability parameter",
        ));
    };

    Ok(AttachCapabilityToken {
        version: ATTACH_STREAM_PROTOCOL_VERSION,
        max_frame_bytes: max_frame as usize,
        max_input_bps,
        max_streams: max_streams as u32,
        output_cursor,
    })
}

fn is_attach_stream_namespace(token: &str) -> bool {
    let head = token.split(';').next().unwrap_or_default();
    head == "attach_stream" || head.starts_with("attach_stream_")
}

fn parse_single_capability(
    tokens: &[String],
    filter_namespace: bool,
    missing_reason: &'static str,
    dup_reason: &'static str,
) -> Result<AttachCapabilityToken, AttachCapabilityError> {
    let mut found: Option<AttachCapabilityToken> = None;
    for token in tokens {
        if filter_namespace && !is_attach_stream_namespace(token) {
            continue;
        }
        let parsed = parse_attach_capability_token(token)?;
        if found.is_some() {
            return Err(AttachCapabilityError::new(
                AttachErrorCode::CapabilityNegotiationFailed,
                dup_reason,
            ));
        }
        found = Some(parsed);
    }
    found.ok_or_else(|| {
        AttachCapabilityError::new(
            AttachErrorCode::RuntimeCapabilityUnsupported,
            missing_reason,
        )
    })
}

/// Fail-closed negotiation across caller, target Link capabilities, and Edge policy.
pub fn negotiate_attach_capabilities(
    requested_capabilities: &[String],
    link_capabilities: &[String],
    policy: &AttachNegotiationPolicy,
) -> Result<NegotiatedAttachCapability, AttachCapabilityError> {
    if !policy.edge_enabled {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::Disabled,
            "edge attach_stream_v1 is disabled by global kill switch",
        ));
    }

    if !CAP_FRAME.in_bounds(policy.max_frame_bytes as u64)
        || !CAP_INPUT_BPS.in_bounds(policy.max_input_bps)
        || !CAP_STREAMS.in_bounds(u64::from(policy.max_streams))
        || policy.max_lifetime_ms == 0
        || policy.idle_timeout_ms == 0
        || policy.idle_timeout_ms > policy.max_lifetime_ms
    {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::CapabilityNegotiationFailed,
            "invalid edge attach negotiation policy bounds",
        ));
    }

    let client_cap = parse_single_capability(
        requested_capabilities,
        false,
        "caller did not request attach_stream_v1 capability",
        "duplicate attach_stream_v1 capability requested",
    )?;
    let link_cap = parse_single_capability(
        link_capabilities,
        true,
        "target link did not advertise attach_stream_v1 capability",
        "link advertised duplicate attach_stream_v1 capability",
    )?;

    let negotiated_token = AttachCapabilityToken {
        version: ATTACH_STREAM_PROTOCOL_VERSION,
        max_frame_bytes: client_cap
            .max_frame_bytes
            .min(link_cap.max_frame_bytes)
            .min(policy.max_frame_bytes),
        max_input_bps: client_cap
            .max_input_bps
            .min(link_cap.max_input_bps)
            .min(policy.max_input_bps),
        max_streams: client_cap
            .max_streams
            .min(link_cap.max_streams)
            .min(policy.max_streams),
        output_cursor: client_cap.output_cursor && link_cap.output_cursor && policy.output_cursor,
    };

    Ok(NegotiatedAttachCapability {
        version: negotiated_token.version,
        capability_token: negotiated_token.format_token(),
        max_frame_bytes: negotiated_token.max_frame_bytes,
        max_input_bps: negotiated_token.max_input_bps,
        max_streams: negotiated_token.max_streams,
        output_cursor: negotiated_token.output_cursor,
        max_lifetime_ms: policy.max_lifetime_ms,
        idle_timeout_ms: policy.idle_timeout_ms,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Frame types, CRC32 checksum, validation, and canonical encode/decode
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachFrameHeader {
    pub version: u64,
    pub kind: AttachFrameKind,
    pub stream_id: String,
    pub seq: u64,
    pub direction: AttachDirection,
    pub object_generation: String,
    pub length: usize,
    pub checksum: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachFramePayload {
    Data {
        data_b64: String,
    },
    Resize {
        cols: u16,
        rows: u16,
        before_replacement_paint: Option<bool>,
    },
    Focus {
        focused: bool,
    },
    Credit {
        bytes: u32,
    },
    Close {
        reason: AttachErrorCode,
        delivery_state: DeliveryState,
        message: Option<String>,
    },
    Output {
        stage: AttachOutputStage,
        data_b64: String,
    },
    Facts {
        address: String,
        state: AttachTerminalState,
        screen: AttachScreenExactness,
        cols: u16,
        rows: u16,
        object_generation: String,
        mode: AttachStreamMode,
        exit_code: OptionalNullable<i32>,
        reason: OptionalNullable<String>,
    },
    Gap {
        reason: AttachGapReason,
        resumed: bool,
        history_lines: Option<u16>,
        message: Option<String>,
    },
}

fn insert_val(map: &mut Map<String, Value>, key: &str, val: impl Into<Value>) {
    map.insert(key.to_owned(), val.into());
}

fn insert_opt<T: Into<Value>>(map: &mut Map<String, Value>, key: &str, val: Option<T>) {
    if let Some(v) = val {
        insert_val(map, key, v);
    }
}

fn insert_opt_nullable<T: Into<Value> + Clone>(
    map: &mut Map<String, Value>,
    key: &str,
    val: &OptionalNullable<T>,
) {
    match val {
        OptionalNullable::Absent => {}
        OptionalNullable::Null => insert_val(map, key, Value::Null),
        OptionalNullable::Value(v) => insert_val(map, key, v.clone()),
    }
}

impl AttachFramePayload {
    pub fn kind(&self) -> AttachFrameKind {
        match self {
            Self::Data { .. } => AttachFrameKind::Data,
            Self::Resize { .. } => AttachFrameKind::Resize,
            Self::Focus { .. } => AttachFrameKind::Focus,
            Self::Credit { .. } => AttachFrameKind::Credit,
            Self::Close { .. } => AttachFrameKind::Close,
            Self::Output { .. } => AttachFrameKind::Output,
            Self::Facts { .. } => AttachFrameKind::Facts,
            Self::Gap { .. } => AttachFrameKind::Gap,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        match self {
            Self::Data { data_b64 } => insert_val(&mut map, "data_b64", data_b64.as_str()),
            Self::Resize {
                cols,
                rows,
                before_replacement_paint,
            } => {
                insert_val(&mut map, "cols", *cols);
                insert_val(&mut map, "rows", *rows);
                insert_opt(
                    &mut map,
                    "before_replacement_paint",
                    *before_replacement_paint,
                );
            }
            Self::Focus { focused } => insert_val(&mut map, "focused", *focused),
            Self::Credit { bytes } => insert_val(&mut map, "bytes", *bytes),
            Self::Close {
                reason,
                delivery_state,
                message,
            } => {
                insert_val(&mut map, "reason", reason.as_str());
                insert_val(&mut map, "delivery_state", delivery_state.code());
                insert_opt(&mut map, "message", message.as_deref());
            }
            Self::Output { stage, data_b64 } => {
                insert_val(&mut map, "stage", stage.as_str());
                insert_val(&mut map, "data_b64", data_b64.as_str());
            }
            Self::Facts {
                address,
                state,
                screen,
                cols,
                rows,
                object_generation,
                mode,
                exit_code,
                reason,
            } => {
                insert_val(&mut map, "address", address.as_str());
                insert_val(&mut map, "state", state.as_str());
                insert_val(&mut map, "screen", screen.as_str());
                insert_val(&mut map, "cols", *cols);
                insert_val(&mut map, "rows", *rows);
                insert_val(&mut map, "object_generation", object_generation.as_str());
                insert_val(&mut map, "mode", mode.as_str());
                insert_opt_nullable(&mut map, "exit_code", exit_code);
                insert_opt_nullable(&mut map, "reason", reason);
            }
            Self::Gap {
                reason,
                resumed,
                history_lines,
                message,
            } => {
                insert_val(&mut map, "reason", reason.as_str());
                insert_val(&mut map, "resumed", *resumed);
                insert_opt(&mut map, "history_lines", *history_lines);
                insert_opt(&mut map, "message", message.as_deref());
            }
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachFrame {
    pub header: AttachFrameHeader,
    pub payload: AttachFramePayload,
}

impl AttachFrame {
    pub fn to_value(&self) -> Value {
        let mut header = Map::new();
        insert_val(&mut header, "version", self.header.version);
        insert_val(&mut header, "kind", self.header.kind.as_str());
        insert_val(&mut header, "stream_id", self.header.stream_id.as_str());
        insert_val(&mut header, "seq", self.header.seq);
        insert_val(&mut header, "direction", self.header.direction.as_str());
        insert_val(
            &mut header,
            "object_generation",
            self.header.object_generation.as_str(),
        );
        insert_val(&mut header, "length", self.header.length);
        insert_val(&mut header, "checksum", self.header.checksum.as_str());

        let mut frame = Map::new();
        insert_val(&mut frame, "header", Value::Object(header));
        insert_val(&mut frame, "payload", self.payload.to_value());
        Value::Object(frame)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachValidationOptions {
    pub max_frame_bytes: Option<usize>,
    pub max_payload_bytes: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachStreamContext {
    pub expected_stream_id: Option<String>,
    pub expected_direction: Option<AttachDirection>,
    pub expected_object_generation: Option<String>,
    pub last_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachValidationError {
    pub validation_code: &'static str,
    pub error_code: AttachErrorCode,
    pub reason: String,
}

impl AttachValidationError {
    fn new(validation_code: &'static str, reason: impl Into<String>) -> Self {
        Self {
            validation_code,
            error_code: map_validation_code_to_attach_error(validation_code),
            reason: reason.into(),
        }
    }
}

/// Standard IEEE 802.3 CRC-32 checksum (polynomial 0xEDB88320).
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

pub fn format_crc32(bytes: &[u8]) -> String {
    format!("{CHECKSUM_PREFIX}{:08x}", crc32_ieee(bytes))
}

pub fn compute_payload_length_and_checksum(
    payload: &Value,
) -> Result<(usize, String), AttachValidationError> {
    let bytes = canonical_bytes(payload, CANONICAL_MAX_DEPTH).map_err(|err| {
        AttachValidationError::new("invalid_payload", format!("canonicalize payload: {err}"))
    })?;
    Ok((bytes.len(), format_crc32(&bytes)))
}

fn effective_limits(options: Option<&AttachValidationOptions>) -> (usize, usize) {
    let max_frame = options
        .and_then(|opt| opt.max_frame_bytes)
        .unwrap_or(DEFAULT_MAX_ATTACH_FRAME_BYTES)
        .min(ABSOLUTE_MAX_ATTACH_FRAME_BYTES);
    let max_payload = options
        .and_then(|opt| opt.max_payload_bytes)
        .unwrap_or(max_frame)
        .min(max_frame)
        .min(ABSOLUTE_MAX_ATTACH_FRAME_BYTES);
    (max_frame, max_payload)
}

fn valid_id(value: &str, max_len: usize, allow_slash: bool) -> bool {
    let len = value.encode_utf16().count();
    if len == 0 || len > max_len {
        return false;
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && bytes.all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b':' | b'-')
                || (allow_slash && b == b'/')
        })
}

fn valid_checksum_shape(value: &str) -> bool {
    value.len() == CHECKSUM_LEN
        && value.starts_with(CHECKSUM_PREFIX)
        && value[CHECKSUM_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn value_as_exact_u64(value: &Value) -> Option<u64> {
    value.as_u64().filter(|&n| n <= MAX_SAFE_INTEGER_U64)
}

fn value_as_exact_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .filter(|&n| n.unsigned_abs() <= MAX_SAFE_INTEGER_U64)
}

fn is_base64_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'+' || b == b'/'
}

fn base64_sextet(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strictly validates standard RFC 4648 base64 (canonical padding, zero unused
/// trailing bits) and returns the decoded byte count.
pub fn validate_standard_base64(input: &str) -> Option<usize> {
    if input.is_empty() {
        return Some(0);
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    if !len.is_multiple_of(4) || !bytes[..len - 2].iter().all(|&b| is_base64_char(b)) {
        return None;
    }
    let pad = if bytes[len - 1] == b'=' {
        if bytes[len - 2] == b'=' {
            if (base64_sextet(bytes[len - 3])? & 0x0F) != 0 {
                return None;
            }
            2
        } else {
            if !is_base64_char(bytes[len - 2]) || (base64_sextet(bytes[len - 2])? & 0x03) != 0 {
                return None;
            }
            1
        }
    } else if is_base64_char(bytes[len - 2]) && is_base64_char(bytes[len - 1]) {
        0
    } else {
        return None;
    };
    Some((len / 4) * 3 - pad)
}

fn check_allowed_keys(
    map: &Map<String, Value>,
    allowed: &[&str],
    context: &str,
) -> Result<(), AttachValidationError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(AttachValidationError::new(
                "unknown_field",
                format!("unknown field '{key}' in {context}"),
            ));
        }
    }
    Ok(())
}

fn req_field<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    code: &'static str,
    name: &str,
) -> Result<&'a Value, AttachValidationError> {
    map.get(key)
        .ok_or_else(|| AttachValidationError::new(code, format!("{name} required")))
}

fn req_enum<T>(
    map: &Map<String, Value>,
    key: &str,
    parse: fn(&str) -> Option<T>,
    msg: &str,
) -> Result<T, AttachValidationError> {
    map.get(key)
        .and_then(Value::as_str)
        .and_then(parse)
        .ok_or_else(|| AttachValidationError::new("invalid_enum", msg))
}

fn req_u64_range(
    map: &Map<String, Value>,
    key: &str,
    min: u64,
    max: u64,
    msg: &str,
) -> Result<u64, AttachValidationError> {
    map.get(key)
        .and_then(value_as_exact_u64)
        .filter(|&v| v >= min && v <= max)
        .ok_or_else(|| AttachValidationError::new("invalid_number", msg))
}

fn req_u16(map: &Map<String, Value>, key: &str, min: u16) -> Result<u16, AttachValidationError> {
    req_u64_range(
        map,
        key,
        u64::from(min),
        u64::from(u16::MAX),
        "u16 out of range",
    )
    .map(|v| v as u16)
}

fn req_id(
    map: &Map<String, Value>,
    key: &str,
    max_len: usize,
    allow_slash: bool,
    code: &'static str,
) -> Result<String, AttachValidationError> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| valid_id(s, max_len, allow_slash))
        .map(ToOwned::to_owned)
        .ok_or_else(|| AttachValidationError::new(code, format!("{key} invalid")))
}

fn req_bool(map: &Map<String, Value>, key: &str, msg: &str) -> Result<bool, AttachValidationError> {
    map.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| AttachValidationError::new("invalid_boolean", msg))
}

fn opt_bool(
    map: &Map<String, Value>,
    key: &str,
    msg: &str,
) -> Result<Option<bool>, AttachValidationError> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(AttachValidationError::new("invalid_boolean", msg)),
    }
}

fn parse_bounded_str(
    val: &Value,
    name: &str,
    min_len: usize,
    max_len: usize,
) -> Result<String, AttachValidationError> {
    let s = val.as_str().ok_or_else(|| {
        AttachValidationError::new("invalid_string", format!("{name} must be a string"))
    })?;
    let len = s.encode_utf16().count();
    if len < min_len || len > max_len {
        return Err(AttachValidationError::new(
            "invalid_string",
            format!("{name} length must be {min_len}..={max_len}"),
        ));
    }
    Ok(s.to_owned())
}

fn opt_bounded_str(
    map: &Map<String, Value>,
    key: &str,
    name: &str,
    min_len: usize,
    max_len: usize,
) -> Result<Option<String>, AttachValidationError> {
    map.get(key)
        .map(|val| parse_bounded_str(val, name, min_len, max_len))
        .transpose()
}

fn req_base64(
    map: &Map<String, Value>,
    kind_label: &str,
    require_non_empty: bool,
) -> Result<String, AttachValidationError> {
    let data_b64 = map.get("data_b64").and_then(Value::as_str).ok_or_else(|| {
        AttachValidationError::new(
            "invalid_string",
            format!("{kind_label}.data_b64 must be a string"),
        )
    })?;
    let decoded_len = validate_standard_base64(data_b64).ok_or_else(|| {
        AttachValidationError::new(
            "invalid_base64",
            format!("{kind_label}.data_b64 must be canonical standard base64"),
        )
    })?;
    if require_non_empty && decoded_len == 0 {
        return Err(AttachValidationError::new(
            "invalid_payload",
            format!("{kind_label} payload must contain at least 1 byte"),
        ));
    }
    Ok(data_b64.to_owned())
}

fn parse_header(
    map: &Map<String, Value>,
    max_payload_bytes: usize,
) -> Result<AttachFrameHeader, AttachValidationError> {
    check_allowed_keys(map, HEADER_FIELDS, "header")?;

    let version = value_as_exact_u64(req_field(
        map,
        "version",
        "missing_version",
        "header.version",
    )?)
    .filter(|&v| v == ATTACH_STREAM_PROTOCOL_VERSION)
    .ok_or_else(|| {
        AttachValidationError::new("unsupported_version", "unsupported attach_stream version")
    })?;

    let kind = req_field(map, "kind", "missing_kind", "header.kind")?
        .as_str()
        .and_then(AttachFrameKind::parse)
        .ok_or_else(|| AttachValidationError::new("unknown_kind", "unknown attach frame kind"))?;

    let stream_id = req_field(map, "stream_id", "missing_stream_id", "header.stream_id")?
        .as_str()
        .filter(|s| valid_id(s, MAX_STREAM_ID_LEN, false))
        .ok_or_else(|| AttachValidationError::new("invalid_stream_id", "header.stream_id invalid"))?
        .to_owned();

    let seq = value_as_exact_u64(req_field(map, "seq", "missing_seq", "header.seq")?)
        .filter(|&v| v >= 1)
        .ok_or_else(|| {
            AttachValidationError::new("invalid_seq", "header.seq must be a positive safe integer")
        })?;

    let direction = req_field(map, "direction", "missing_direction", "header.direction")?
        .as_str()
        .and_then(AttachDirection::parse)
        .ok_or_else(|| {
            AttachValidationError::new("invalid_direction", "header.direction invalid")
        })?;

    if !kind.is_allowed_for_direction(direction) {
        return Err(AttachValidationError::new(
            "invalid_direction_for_kind",
            format!(
                "frame kind {} is not allowed in direction {}",
                kind.as_str(),
                direction.as_str()
            ),
        ));
    }

    let object_generation = req_field(
        map,
        "object_generation",
        "missing_object_generation",
        "header.object_generation",
    )?
    .as_str()
    .filter(|s| valid_id(s, MAX_OBJECT_GENERATION_LEN, true))
    .ok_or_else(|| {
        AttachValidationError::new(
            "invalid_object_generation",
            "header.object_generation invalid",
        )
    })?
    .to_owned();

    let length_u64 =
        value_as_exact_u64(req_field(map, "length", "missing_length", "header.length")?)
            .ok_or_else(|| {
                AttachValidationError::new(
                    "invalid_length",
                    "header.length must be a non-negative integer",
                )
            })?;
    let length = usize::try_from(length_u64).map_err(|_| {
        AttachValidationError::new("payload_too_large", "header.length exceeds platform bounds")
    })?;
    if length > max_payload_bytes {
        return Err(AttachValidationError::new(
            "payload_too_large",
            format!("header.length {length} exceeds budget {max_payload_bytes}"),
        ));
    }

    let checksum = req_field(map, "checksum", "missing_checksum", "header.checksum")?
        .as_str()
        .filter(|s| valid_checksum_shape(s))
        .ok_or_else(|| {
            AttachValidationError::new("invalid_checksum", "header.checksum must be crc32:<8 hex>")
        })?
        .to_owned();

    Ok(AttachFrameHeader {
        version,
        kind,
        stream_id,
        seq,
        direction,
        object_generation,
        length,
        checksum,
    })
}

fn check_context(
    header: &AttachFrameHeader,
    context: &AttachStreamContext,
) -> Result<(), AttachValidationError> {
    if let Some(expected) = &context.expected_stream_id
        && header.stream_id != *expected
    {
        return Err(AttachValidationError::new(
            "stream_id_mismatch",
            format!(
                "frame stream_id '{}' != expected '{expected}'",
                header.stream_id
            ),
        ));
    }
    if let Some(expected) = context.expected_direction
        && header.direction != expected
    {
        return Err(AttachValidationError::new(
            "direction_mismatch",
            format!(
                "frame direction '{}' != expected '{}'",
                header.direction.as_str(),
                expected.as_str()
            ),
        ));
    }
    if let Some(expected) = &context.expected_object_generation
        && header.object_generation != *expected
    {
        return Err(AttachValidationError::new(
            "generation_mismatch",
            format!(
                "frame object_generation '{}' != bound '{expected}'",
                header.object_generation
            ),
        ));
    }
    if let Some(last_seq) = context.last_seq
        && header.seq <= last_seq
    {
        return Err(AttachValidationError::new(
            "seq_regression",
            format!("frame seq {} <= last_seq {last_seq}", header.seq),
        ));
    }
    Ok(())
}

fn parse_payload(
    header: &AttachFrameHeader,
    payload_val: &Value,
) -> Result<AttachFramePayload, AttachValidationError> {
    let map = payload_val.as_object().ok_or_else(|| {
        AttachValidationError::new("invalid_payload", "payload must be a JSON object")
    })?;

    match header.kind {
        AttachFrameKind::Data => {
            check_allowed_keys(map, &["data_b64"], "DATA payload")?;
            Ok(AttachFramePayload::Data {
                data_b64: req_base64(map, "DATA", true)?,
            })
        }
        AttachFrameKind::Resize => {
            let allowed: &[&str] = if header.direction == AttachDirection::ClientToLink {
                &["cols", "rows"]
            } else {
                &["cols", "rows", "before_replacement_paint"]
            };
            check_allowed_keys(map, allowed, "RESIZE payload")?;
            Ok(AttachFramePayload::Resize {
                cols: req_u16(map, "cols", 1)?,
                rows: req_u16(map, "rows", 1)?,
                before_replacement_paint: opt_bool(
                    map,
                    "before_replacement_paint",
                    "RESIZE.before_replacement_paint must be boolean",
                )?,
            })
        }
        AttachFrameKind::Focus => {
            check_allowed_keys(map, &["focused"], "FOCUS payload")?;
            Ok(AttachFramePayload::Focus {
                focused: req_bool(map, "focused", "FOCUS.focused must be boolean")?,
            })
        }
        AttachFrameKind::Credit => {
            check_allowed_keys(map, &["bytes"], "CREDIT payload")?;
            let bytes = req_u64_range(
                map,
                "bytes",
                1,
                u64::from(MAX_CREDIT_BYTES),
                "CREDIT.bytes out of range",
            )? as u32;
            Ok(AttachFramePayload::Credit { bytes })
        }
        AttachFrameKind::Close => {
            check_allowed_keys(
                map,
                &["reason", "delivery_state", "message"],
                "CLOSE payload",
            )?;
            Ok(AttachFramePayload::Close {
                reason: req_enum(
                    map,
                    "reason",
                    AttachErrorCode::parse,
                    "CLOSE.reason invalid",
                )?,
                delivery_state: req_enum(
                    map,
                    "delivery_state",
                    DeliveryState::parse,
                    "CLOSE.delivery_state invalid",
                )?,
                message: opt_bounded_str(
                    map,
                    "message",
                    "CLOSE.message",
                    0,
                    MAX_CLOSE_MESSAGE_LEN,
                )?,
            })
        }
        AttachFrameKind::Output => {
            check_allowed_keys(map, &["stage", "data_b64"], "OUTPUT payload")?;
            let stage = req_enum(
                map,
                "stage",
                AttachOutputStage::parse,
                "OUTPUT.stage invalid",
            )?;
            let data_b64 = req_base64(map, "OUTPUT", stage == AttachOutputStage::Live)?;
            Ok(AttachFramePayload::Output { stage, data_b64 })
        }
        AttachFrameKind::Facts => {
            check_allowed_keys(
                map,
                &[
                    "address",
                    "state",
                    "screen",
                    "cols",
                    "rows",
                    "object_generation",
                    "mode",
                    "exit_code",
                    "reason",
                ],
                "FACTS payload",
            )?;
            let address = req_id(
                map,
                "address",
                MAX_TERMINAL_ADDRESS_LEN,
                true,
                "invalid_string",
            )?;
            let state = req_enum(map, "state", AttachTerminalState::parse, "FACTS.state")?;
            let screen = req_enum(map, "screen", AttachScreenExactness::parse, "FACTS.screen")?;
            let cols = req_u16(map, "cols", 0)?;
            let rows = req_u16(map, "rows", 0)?;
            let object_generation = req_id(
                map,
                "object_generation",
                MAX_OBJECT_GENERATION_LEN,
                true,
                "invalid_object_generation",
            )?;
            if object_generation != header.object_generation {
                return Err(AttachValidationError::new(
                    "generation_mismatch",
                    "FACTS.object_generation does not match header.object_generation",
                ));
            }
            let mode = req_enum(map, "mode", AttachStreamMode::parse, "FACTS.mode invalid")?;
            let exit_code = match map.get("exit_code") {
                None => OptionalNullable::Absent,
                Some(Value::Null) => OptionalNullable::Null,
                Some(val) => OptionalNullable::Value(
                    value_as_exact_i64(val)
                        .and_then(|v| i32::try_from(v).ok())
                        .ok_or_else(|| {
                            AttachValidationError::new(
                                "invalid_number",
                                "FACTS.exit_code must be i32 or null",
                            )
                        })?,
                ),
            };
            let reason = match map.get("reason") {
                None => OptionalNullable::Absent,
                Some(Value::Null) => OptionalNullable::Null,
                Some(val) => OptionalNullable::Value(parse_bounded_str(
                    val,
                    "FACTS.reason",
                    1,
                    MAX_FACTS_REASON_LEN,
                )?),
            };
            Ok(AttachFramePayload::Facts {
                address,
                state,
                screen,
                cols,
                rows,
                object_generation,
                mode,
                exit_code,
                reason,
            })
        }
        AttachFrameKind::Gap => {
            check_allowed_keys(
                map,
                &["reason", "resumed", "history_lines", "message"],
                "GAP payload",
            )?;
            let history_lines = map
                .contains_key("history_lines")
                .then(|| req_u16(map, "history_lines", 0))
                .transpose()?;
            Ok(AttachFramePayload::Gap {
                reason: req_enum(map, "reason", AttachGapReason::parse, "GAP.reason invalid")?,
                resumed: req_bool(map, "resumed", "GAP.resumed must be boolean")?,
                history_lines,
                message: opt_bounded_str(map, "message", "GAP.message", 0, MAX_CLOSE_MESSAGE_LEN)?,
            })
        }
    }
}

/// Build a canonical, checksummed `AttachFrame` from typed parts and validate it.
pub fn build_attach_frame(
    stream_id: impl Into<String>,
    seq: u64,
    direction: AttachDirection,
    object_generation: impl Into<String>,
    payload: AttachFramePayload,
    options: Option<&AttachValidationOptions>,
) -> Result<AttachFrame, AttachValidationError> {
    let (length, checksum) = compute_payload_length_and_checksum(&payload.to_value())?;
    let frame = AttachFrame {
        header: AttachFrameHeader {
            version: ATTACH_STREAM_PROTOCOL_VERSION,
            kind: payload.kind(),
            stream_id: stream_id.into(),
            seq,
            direction,
            object_generation: object_generation.into(),
            length,
            checksum,
        },
        payload,
    };
    decode_attach_value(&frame.to_value(), options, None)
}

pub fn validate_attach_value(
    value: &Value,
    options: Option<&AttachValidationOptions>,
    context: Option<&AttachStreamContext>,
) -> Result<(), AttachValidationError> {
    decode_attach_value(value, options, context).map(|_| ())
}

pub fn decode_attach_value(
    value: &Value,
    options: Option<&AttachValidationOptions>,
    context: Option<&AttachStreamContext>,
) -> Result<AttachFrame, AttachValidationError> {
    let (_, max_payload_bytes) = effective_limits(options);

    let root = value
        .as_object()
        .ok_or_else(|| AttachValidationError::new("not_object", "frame must be a JSON object"))?;
    let header_val = req_field(root, "header", "missing_header", "frame.header")?;
    let payload_val = req_field(root, "payload", "missing_payload", "frame.payload")?;
    check_allowed_keys(root, &["header", "payload"], "frame")?;

    let header_map = header_val.as_object().ok_or_else(|| {
        AttachValidationError::new("invalid_header", "frame.header must be an object")
    })?;
    let header = parse_header(header_map, max_payload_bytes)?;
    if let Some(ctx) = context {
        check_context(&header, ctx)?;
    }

    if !payload_val.is_object() {
        return Err(AttachValidationError::new(
            "invalid_payload",
            "frame.payload must be an object",
        ));
    }

    let (actual_len, actual_checksum) = compute_payload_length_and_checksum(payload_val)?;
    if actual_len > max_payload_bytes {
        return Err(AttachValidationError::new(
            "payload_too_large",
            format!("canonical payload is {actual_len} bytes; budget is {max_payload_bytes}"),
        ));
    }
    if actual_len != header.length {
        return Err(AttachValidationError::new(
            "length_mismatch",
            format!("header.length {} != canonical {actual_len}", header.length),
        ));
    }
    if actual_checksum != header.checksum {
        return Err(AttachValidationError::new(
            "checksum_mismatch",
            format!(
                "header.checksum {} != computed {actual_checksum}",
                header.checksum
            ),
        ));
    }

    let payload = parse_payload(&header, payload_val)?;
    Ok(AttachFrame { header, payload })
}

/// Strict wire ingress: UTF-8 byte gate before JSON parse, then full schema,
/// length, checksum, and optional stream-context validation.
pub fn decode_attach_frame(
    raw: &str,
    options: Option<&AttachValidationOptions>,
    context: Option<&AttachStreamContext>,
) -> Result<AttachFrame, AttachValidationError> {
    let (max_frame_bytes, _) = effective_limits(options);
    if raw.len() > max_frame_bytes {
        return Err(AttachValidationError::new(
            "frame_too_large",
            format!("frame is {} bytes; budget is {max_frame_bytes}", raw.len()),
        ));
    }
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|_| AttachValidationError::new("not_json", "frame is not valid JSON"))?;
    decode_attach_value(&parsed, options, context)
}

/// Revalidate a typed `AttachFrame`, serialize to canonical UTF-8 JSON, and
/// enforce the final byte budget before returning wire text.
pub fn encode_attach_frame(
    frame: &AttachFrame,
    options: Option<&AttachValidationOptions>,
) -> Result<String, AttachValidationError> {
    let (max_frame_bytes, _) = effective_limits(options);
    let value = frame.to_value();
    validate_attach_value(&value, options, None)?;
    let raw = canonical_json(&value, CANONICAL_MAX_DEPTH).map_err(|err| {
        AttachValidationError::new("invalid_payload", format!("JSON encode failed: {err}"))
    })?;
    if raw.len() > max_frame_bytes {
        return Err(AttachValidationError::new(
            "frame_too_large",
            format!(
                "encoded frame is {} bytes; budget is {max_frame_bytes}",
                raw.len()
            ),
        ));
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validation::validate_relay_message;
    use serde_json::json;

    fn shared_fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../../tests/fixtures/attach-stream-v1-shared.json"
        ))
        .expect("shared attach_stream_v1 fixture")
    }

    fn fixture_strings<'a>(fixture: &'a Value, key: &str) -> Vec<&'a str> {
        fixture[key]
            .as_array()
            .unwrap_or_else(|| panic!("fixture array {key}"))
            .iter()
            .map(|v| {
                v.as_str()
                    .unwrap_or_else(|| panic!("fixture string in {key}"))
            })
            .collect()
    }

    fn decode_hex(hex: &str) -> Vec<u8> {
        assert!(hex.len().is_multiple_of(2), "hex length must be even");
        let bytes = hex.as_bytes();
        let nibble = |b: u8| match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            _ => panic!("invalid lowercase hex byte {b}"),
        };
        bytes
            .chunks_exact(2)
            .map(|pair| (nibble(pair[0]) << 4) | nibble(pair[1]))
            .collect()
    }

    #[test]
    fn shared_fixture_schema_and_error_table_match_rust() {
        let fixture = shared_fixture();
        assert_eq!(
            fixture
                .pointer("/protocol_version/numeric")
                .and_then(Value::as_u64),
            Some(ATTACH_STREAM_PROTOCOL_VERSION)
        );
        assert_eq!(
            fixture
                .pointer("/protocol_version/string")
                .and_then(Value::as_str),
            Some(ATTACH_STREAM_PROTOCOL_VERSION_STRING)
        );
        assert_eq!(
            fixture["capability_name"].as_str(),
            Some(ATTACH_STREAM_CAPABILITY_NAME)
        );

        let caps = &fixture["hard_caps"];
        let expected_caps = [
            (
                "absolute_max_frame_bytes",
                ABSOLUTE_MAX_ATTACH_FRAME_BYTES as u64,
            ),
            (
                "default_max_frame_bytes",
                DEFAULT_MAX_ATTACH_FRAME_BYTES as u64,
            ),
            ("min_frame_bytes", MIN_ATTACH_FRAME_BYTES as u64),
            ("default_max_input_bps", DEFAULT_MAX_INPUT_RATE_BPS),
            ("min_input_bps", MIN_INPUT_RATE_BPS),
            ("absolute_max_input_bps", ABSOLUTE_MAX_INPUT_RATE_BPS),
            (
                "default_max_streams",
                u64::from(DEFAULT_MAX_CONCURRENT_STREAMS),
            ),
            (
                "absolute_max_streams",
                u64::from(ABSOLUTE_MAX_CONCURRENT_STREAMS),
            ),
            ("default_max_lifetime_ms", DEFAULT_MAX_LIFETIME_MS),
            ("default_idle_timeout_ms", DEFAULT_IDLE_TIMEOUT_MS),
            ("max_credit_bytes", u64::from(MAX_CREDIT_BYTES)),
        ];
        for (key, actual) in expected_caps {
            assert_eq!(caps[key].as_u64(), Some(actual), "hard_caps.{key}");
        }

        for (key, actual) in [
            ("frame_kinds", ATTACH_FRAME_KINDS),
            ("directions", ATTACH_DIRECTIONS),
            ("client_to_link_kinds", CLIENT_TO_LINK_KINDS),
            ("link_to_client_kinds", LINK_TO_CLIENT_KINDS),
            ("stream_modes", ATTACH_STREAM_MODES),
            ("output_stages", ATTACH_OUTPUT_STAGES),
            ("gap_reasons", ATTACH_GAP_REASONS),
            ("validation_codes", ATTACH_VALIDATION_CODES),
        ] {
            assert_eq!(fixture_strings(&fixture, key), actual, "enum {key}");
        }

        let projected_table: Vec<Value> = ATTACH_ERROR_TABLE
            .iter()
            .map(|spec| {
                assert_eq!(lookup_attach_error(spec.code.as_str()), Some(spec));
                json!({
                    "code": spec.code.as_str(),
                    "category": spec.category.as_str(),
                    "default_delivery_state": spec.default_delivery_state.code(),
                    "retryable": spec.retryable,
                    "closes_stream": spec.closes_stream,
                    "ws_close_code": spec.ws_close_code,
                })
            })
            .collect();
        assert_eq!(Value::Array(projected_table), fixture["error_table"]);
    }

    #[test]
    fn shared_fixture_capability_tokens_and_negotiation_fail_closed() {
        let fixture = shared_fixture();

        for case in fixture["capability_token_cases"]
            .as_array()
            .expect("token cases")
        {
            let name = case["name"].as_str().expect("name");
            let token = case["token"].as_str().expect("token");
            match parse_attach_capability_token(token) {
                Ok(parsed) => {
                    assert!(case["ok"].as_bool().unwrap(), "{name}: expected rejection");
                    assert_eq!(
                        json!({
                            "version": parsed.version,
                            "max_frame_bytes": parsed.max_frame_bytes,
                            "max_input_bps": parsed.max_input_bps,
                            "max_streams": parsed.max_streams,
                            "output_cursor": parsed.output_cursor,
                        }),
                        case["parsed"],
                        "{name}"
                    );
                    assert_eq!(parsed.format_token(), token, "{name}: canonical format");
                }
                Err(err) => {
                    assert!(
                        !case["ok"].as_bool().unwrap(),
                        "{name}: expected ok, got {err:?}"
                    );
                    assert_eq!(
                        Some(err.code.as_str()),
                        case["expected_error_code"].as_str(),
                        "{name}"
                    );
                }
            }
        }

        for case in fixture["capability_negotiation_cases"]
            .as_array()
            .expect("neg cases")
        {
            let name = case["name"].as_str().expect("name");
            let policy = AttachNegotiationPolicy {
                edge_enabled: case["edge_enabled"].as_bool().expect("edge_enabled"),
                ..AttachNegotiationPolicy::default()
            };
            let to_vec = |k: &str| -> Vec<String> {
                case[k]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect()
            };
            match negotiate_attach_capabilities(
                &to_vec("requested_capabilities"),
                &to_vec("link_capabilities"),
                &policy,
            ) {
                Ok(neg) => {
                    assert!(case["ok"].as_bool().unwrap(), "{name}: expected failure");
                    assert_eq!(
                        json!({
                            "version": neg.version,
                            "capability_token": neg.capability_token,
                            "max_frame_bytes": neg.max_frame_bytes,
                            "max_input_bps": neg.max_input_bps,
                            "max_streams": neg.max_streams,
                            "output_cursor": neg.output_cursor,
                            "max_lifetime_ms": neg.max_lifetime_ms,
                            "idle_timeout_ms": neg.idle_timeout_ms,
                        }),
                        case["expected"],
                        "{name}"
                    );
                }
                Err(err) => {
                    assert!(
                        !case["ok"].as_bool().unwrap(),
                        "{name}: expected ok, got {err:?}"
                    );
                    assert_eq!(
                        Some(err.code.as_str()),
                        case["expected_error_code"].as_str(),
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn shared_fixture_representative_frames_match_exact_wire_bytes() {
        let fixture = shared_fixture();
        let frames = fixture["representative_frames"].as_array().expect("frames");
        assert_eq!(frames.len(), 13);

        for entry in frames {
            let name = entry["name"].as_str().expect("name");
            let wire_val = &entry["value"];
            let expected_bytes = decode_hex(
                entry["expected_wire_hex"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{name}: missing expected_wire_hex")),
            );
            let expected_raw = std::str::from_utf8(&expected_bytes)
                .unwrap_or_else(|err| panic!("{name}: expected_wire_hex invalid utf8: {err}"));

            let from_wire = decode_attach_frame(expected_raw, None, None)
                .unwrap_or_else(|err| panic!("{name}: decode wire failed: {err:?}"));
            assert_eq!(from_wire.to_value(), *wire_val, "{name}: decoded value");

            let built = build_attach_frame(
                from_wire.header.stream_id.clone(),
                from_wire.header.seq,
                from_wire.header.direction,
                from_wire.header.object_generation.clone(),
                from_wire.payload.clone(),
                None,
            )
            .unwrap_or_else(|err| panic!("{name}: build failed: {err:?}"));
            assert_eq!(built, from_wire, "{name}: builder checksum/length parity");

            let encoded = encode_attach_frame(&built, None)
                .unwrap_or_else(|err| panic!("{name}: encode failed: {err:?}"));
            assert_eq!(
                encoded.as_bytes(),
                expected_bytes.as_slice(),
                "{name}: encoded wire bytes mismatch"
            );
        }
    }

    #[test]
    fn shared_fixture_rejection_set_matches_raw_bytes_and_error_codes() {
        let fixture = shared_fixture();
        let cases = fixture["rejection_cases"]
            .as_array()
            .expect("rejection_cases");
        assert_eq!(cases.len(), 23);

        for case in cases {
            let name = case["name"].as_str().expect("name");
            let raw_bytes = decode_hex(
                case["raw_bytes_hex"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{name}: missing raw_bytes_hex")),
            );
            let raw_str = std::str::from_utf8(&raw_bytes)
                .unwrap_or_else(|err| panic!("{name}: raw_bytes_hex invalid utf8: {err}"));

            let options = case.get("options").map(|opt| AttachValidationOptions {
                max_frame_bytes: opt
                    .get("max_frame_bytes")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
                max_payload_bytes: opt
                    .get("max_payload_bytes")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
            });
            let context = case.get("context").map(|ctx| AttachStreamContext {
                expected_stream_id: ctx
                    .get("expected_stream_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                expected_direction: ctx
                    .get("expected_direction")
                    .and_then(Value::as_str)
                    .map(|s| AttachDirection::parse(s).expect("valid context direction")),
                expected_object_generation: ctx
                    .get("expected_object_generation")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                last_seq: ctx.get("last_seq").and_then(Value::as_u64),
            });

            let err = decode_attach_frame(raw_str, options.as_ref(), context.as_ref())
                .expect_err(&format!("{name}: expected wire rejection"));
            assert_eq!(
                Some(err.validation_code),
                case["expected_validation_code"].as_str(),
                "{name}: validation_code ({err:?})"
            );
            assert_eq!(
                Some(err.error_code.as_str()),
                case["expected_error_code"].as_str(),
                "{name}: error_code ({err:?})"
            );
        }
    }

    #[test]
    fn relay_v1_hello_and_outbound_encode_guards() {
        let token = AttachCapabilityToken::default().format_token();
        let hello = json!({
            "protocol_version": 1,
            "kind": "hello",
            "workstation_id": "w1",
            "boot_id": "boot-01",
            "link_version": "1.4.1",
            "capabilities": ["relay.request", "relay.cancel", token],
        });
        assert!(validate_relay_message(&hello, None).ok);

        let frame = build_attach_frame(
            "astr_01",
            1,
            AttachDirection::ClientToLink,
            "core-1:t7:1700000000000",
            AttachFramePayload::Data {
                data_b64: "bHMK".to_owned(),
            },
            None,
        )
        .expect("build frame");

        let raw = encode_attach_frame(&frame, None).expect("encode default budget");
        let tight = AttachValidationOptions {
            max_frame_bytes: Some(raw.len() - 1),
            max_payload_bytes: None,
        };
        let err = encode_attach_frame(&frame, Some(&tight)).expect_err("reject oversize");
        assert_eq!(err.validation_code, "frame_too_large");
        assert_eq!(err.error_code, AttachErrorCode::FrameTooLarge);

        let mut tampered = frame;
        tampered.header.checksum = "crc32:deadbeef".to_owned();
        let err = encode_attach_frame(&tampered, None).expect_err("reject bad checksum");
        assert_eq!(err.validation_code, "checksum_mismatch");
        assert_eq!(err.error_code, AttachErrorCode::ProtocolViolation);
    }
}
