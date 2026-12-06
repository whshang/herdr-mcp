//! Edge `attach_stream_v1` schema, capability negotiation, error/close table,
//! and strict frame encode/decode/validation.
//!
//! Pure schema and validation foundation shared with `edge/cloudflare/src/attach-stream.ts`
//! via `tests/fixtures/attach-stream-v1-shared.json`. Owns no WebSocket, Durable Object,
//! Link transport, or Core socket wiring (those land in slices A6-1+).
//!
//! Simplified personal-use ownership model (per H1-A6 decisions):
//! - Single owner principal (auth reuses owner OAuth session + device credential/route/revocation).
//! - Read/observe works on all live Core terminals; write is limited to herdr-mcp-created
//!   (creation-receipt) terminals with a single writer lease at a time.
//! - Enabled by default with one global kill switch (`edge_enabled`); no multi-user grant,
//!   role-table, or canary cohort schemas.
//! - Hard caps (frame size, input rate, concurrency, 30-min lifetime, 5-min idle) and
//!   no-payload metadata boundaries are enforced in the schema itself.

use crate::canonical_json::canonical_bytes;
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

pub const ATTACH_FRAME_KINDS: [&str; 8] = [
    "DATA", "RESIZE", "FOCUS", "CREDIT", "CLOSE", "OUTPUT", "FACTS", "GAP",
];

pub const ATTACH_DIRECTIONS: [&str; 2] = ["client_to_link", "link_to_client"];

pub const CLIENT_TO_LINK_KINDS: [&str; 5] = ["DATA", "RESIZE", "FOCUS", "CREDIT", "CLOSE"];

pub const LINK_TO_CLIENT_KINDS: [&str; 5] = ["OUTPUT", "RESIZE", "FACTS", "CLOSE", "GAP"];

pub const ATTACH_STREAM_MODES: [&str; 2] = ["writer", "observer"];

pub const ATTACH_OUTPUT_STAGES: [&str; 3] = ["initial_paint", "replacement_paint", "live"];

pub const ATTACH_GAP_REASONS: [&str; 2] = ["possible_output_gap", "screen_inexact"];

pub const ATTACH_VALIDATION_CODES: [&str; 37] = [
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

const HEADER_FIELDS: [&str; 8] = [
    "version",
    "kind",
    "stream_id",
    "seq",
    "direction",
    "object_generation",
    "length",
    "checksum",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachFrameKind {
    Data,
    Resize,
    Focus,
    Credit,
    Close,
    Output,
    Facts,
    Gap,
}

impl AttachFrameKind {
    pub const ALL: [Self; 8] = [
        Self::Data,
        Self::Resize,
        Self::Focus,
        Self::Credit,
        Self::Close,
        Self::Output,
        Self::Facts,
        Self::Gap,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Data => "DATA",
            Self::Resize => "RESIZE",
            Self::Focus => "FOCUS",
            Self::Credit => "CREDIT",
            Self::Close => "CLOSE",
            Self::Output => "OUTPUT",
            Self::Facts => "FACTS",
            Self::Gap => "GAP",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "DATA" => Some(Self::Data),
            "RESIZE" => Some(Self::Resize),
            "FOCUS" => Some(Self::Focus),
            "CREDIT" => Some(Self::Credit),
            "CLOSE" => Some(Self::Close),
            "OUTPUT" => Some(Self::Output),
            "FACTS" => Some(Self::Facts),
            "GAP" => Some(Self::Gap),
            _ => None,
        }
    }

    pub fn is_allowed_for_direction(self, direction: AttachDirection) -> bool {
        match direction {
            AttachDirection::ClientToLink => matches!(
                self,
                Self::Data | Self::Resize | Self::Focus | Self::Credit | Self::Close
            ),
            AttachDirection::LinkToClient => matches!(
                self,
                Self::Output | Self::Resize | Self::Facts | Self::Close | Self::Gap
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachDirection {
    ClientToLink,
    LinkToClient,
}

impl AttachDirection {
    pub const ALL: [Self; 2] = [Self::ClientToLink, Self::LinkToClient];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClientToLink => "client_to_link",
            Self::LinkToClient => "link_to_client",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "client_to_link" => Some(Self::ClientToLink),
            "link_to_client" => Some(Self::LinkToClient),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachStreamMode {
    Writer,
    Observer,
}

impl AttachStreamMode {
    pub const ALL: [Self; 2] = [Self::Writer, Self::Observer];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Writer => "writer",
            Self::Observer => "observer",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "writer" => Some(Self::Writer),
            "observer" => Some(Self::Observer),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachOutputStage {
    InitialPaint,
    ReplacementPaint,
    Live,
}

impl AttachOutputStage {
    pub const ALL: [Self; 3] = [Self::InitialPaint, Self::ReplacementPaint, Self::Live];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::InitialPaint => "initial_paint",
            Self::ReplacementPaint => "replacement_paint",
            Self::Live => "live",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "initial_paint" => Some(Self::InitialPaint),
            "replacement_paint" => Some(Self::ReplacementPaint),
            "live" => Some(Self::Live),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachGapReason {
    PossibleOutputGap,
    ScreenInexact,
}

impl AttachGapReason {
    pub const ALL: [Self; 2] = [Self::PossibleOutputGap, Self::ScreenInexact];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PossibleOutputGap => "possible_output_gap",
            Self::ScreenInexact => "screen_inexact",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "possible_output_gap" => Some(Self::PossibleOutputGap),
            "screen_inexact" => Some(Self::ScreenInexact),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachTerminalState {
    Live,
    Finished,
}

impl AttachTerminalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Finished => "finished",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "live" => Some(Self::Live),
            "finished" => Some(Self::Finished),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachScreenExactness {
    Exact,
    Inexact,
}

impl AttachScreenExactness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Inexact => "inexact",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "exact" => Some(Self::Exact),
            "inexact" => Some(Self::Inexact),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachErrorCategory {
    Lifecycle,
    Capability,
    Auth,
    Ownership,
    Protocol,
    Capacity,
    Transport,
    Core,
}

impl AttachErrorCategory {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lifecycle => "lifecycle",
            Self::Capability => "capability",
            Self::Auth => "auth",
            Self::Ownership => "ownership",
            Self::Protocol => "protocol",
            Self::Capacity => "capacity",
            Self::Transport => "transport",
            Self::Core => "core",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachErrorCode {
    ClientDetach,
    IdleTimeout,
    Expired,
    Disabled,
    TerminalFinished,
    RuntimeCapabilityUnsupported,
    UnknownCapability,
    CapabilityNegotiationFailed,
    AuthRejected,
    DeviceRevoked,
    DeviceRouteUnverified,
    WriteRefused,
    AttachWriterBusy,
    ProtocolViolation,
    UnknownKind,
    FrameTooLarge,
    GenerationMismatch,
    SeqRegression,
    StreamIdMismatch,
    EdgeLimit,
    CreditExhausted,
    WorkstationOffline,
    LinkDisconnected,
    TransportError,
    CoreNotFound,
    CoreUnavailable,
    CoreNeedsFramed,
    InternalError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachErrorSpec {
    pub code: AttachErrorCode,
    pub category: AttachErrorCategory,
    pub default_delivery_state: DeliveryState,
    pub retryable: bool,
    pub closes_stream: bool,
    pub ws_close_code: u16,
}

pub const ATTACH_ERROR_TABLE: [AttachErrorSpec; 28] = [
    AttachErrorSpec {
        code: AttachErrorCode::ClientDetach,
        category: AttachErrorCategory::Lifecycle,
        default_delivery_state: DeliveryState::Delivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1000,
    },
    AttachErrorSpec {
        code: AttachErrorCode::IdleTimeout,
        category: AttachErrorCategory::Lifecycle,
        default_delivery_state: DeliveryState::Delivered,
        retryable: true,
        closes_stream: true,
        ws_close_code: 1000,
    },
    AttachErrorSpec {
        code: AttachErrorCode::Expired,
        category: AttachErrorCategory::Lifecycle,
        default_delivery_state: DeliveryState::Delivered,
        retryable: true,
        closes_stream: true,
        ws_close_code: 1000,
    },
    AttachErrorSpec {
        code: AttachErrorCode::Disabled,
        category: AttachErrorCategory::Lifecycle,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::TerminalFinished,
        category: AttachErrorCategory::Lifecycle,
        default_delivery_state: DeliveryState::Delivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1000,
    },
    AttachErrorSpec {
        code: AttachErrorCode::RuntimeCapabilityUnsupported,
        category: AttachErrorCategory::Capability,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::UnknownCapability,
        category: AttachErrorCategory::Capability,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::CapabilityNegotiationFailed,
        category: AttachErrorCategory::Capability,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::AuthRejected,
        category: AttachErrorCategory::Auth,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::DeviceRevoked,
        category: AttachErrorCategory::Auth,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::DeviceRouteUnverified,
        category: AttachErrorCategory::Auth,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::WriteRefused,
        category: AttachErrorCategory::Ownership,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::AttachWriterBusy,
        category: AttachErrorCategory::Ownership,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::ProtocolViolation,
        category: AttachErrorCategory::Protocol,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::UnknownKind,
        category: AttachErrorCategory::Protocol,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::FrameTooLarge,
        category: AttachErrorCategory::Protocol,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1009,
    },
    AttachErrorSpec {
        code: AttachErrorCode::GenerationMismatch,
        category: AttachErrorCategory::Protocol,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::SeqRegression,
        category: AttachErrorCategory::Protocol,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::StreamIdMismatch,
        category: AttachErrorCategory::Protocol,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::EdgeLimit,
        category: AttachErrorCategory::Capacity,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: true,
        closes_stream: true,
        ws_close_code: 1013,
    },
    AttachErrorSpec {
        code: AttachErrorCode::CreditExhausted,
        category: AttachErrorCategory::Capacity,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: true,
        closes_stream: true,
        ws_close_code: 1013,
    },
    AttachErrorSpec {
        code: AttachErrorCode::WorkstationOffline,
        category: AttachErrorCategory::Transport,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: true,
        closes_stream: true,
        ws_close_code: 1013,
    },
    AttachErrorSpec {
        code: AttachErrorCode::LinkDisconnected,
        category: AttachErrorCategory::Transport,
        default_delivery_state: DeliveryState::DeliveryUnknown,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1011,
    },
    AttachErrorSpec {
        code: AttachErrorCode::TransportError,
        category: AttachErrorCategory::Transport,
        default_delivery_state: DeliveryState::DeliveryUnknown,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1011,
    },
    AttachErrorSpec {
        code: AttachErrorCode::CoreNotFound,
        category: AttachErrorCategory::Core,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::CoreUnavailable,
        category: AttachErrorCategory::Core,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: true,
        closes_stream: true,
        ws_close_code: 1013,
    },
    AttachErrorSpec {
        code: AttachErrorCode::CoreNeedsFramed,
        category: AttachErrorCategory::Core,
        default_delivery_state: DeliveryState::NotDelivered,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1008,
    },
    AttachErrorSpec {
        code: AttachErrorCode::InternalError,
        category: AttachErrorCategory::Transport,
        default_delivery_state: DeliveryState::DeliveryUnknown,
        retryable: false,
        closes_stream: true,
        ws_close_code: 1011,
    },
];

impl AttachErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClientDetach => "client_detach",
            Self::IdleTimeout => "idle_timeout",
            Self::Expired => "expired",
            Self::Disabled => "disabled",
            Self::TerminalFinished => "terminal_finished",
            Self::RuntimeCapabilityUnsupported => "runtime_capability_unsupported",
            Self::UnknownCapability => "unknown_capability",
            Self::CapabilityNegotiationFailed => "capability_negotiation_failed",
            Self::AuthRejected => "auth_rejected",
            Self::DeviceRevoked => "device_revoked",
            Self::DeviceRouteUnverified => "device_route_unverified",
            Self::WriteRefused => "write_refused",
            Self::AttachWriterBusy => "attach_writer_busy",
            Self::ProtocolViolation => "protocol_violation",
            Self::UnknownKind => "unknown_kind",
            Self::FrameTooLarge => "frame_too_large",
            Self::GenerationMismatch => "generation_mismatch",
            Self::SeqRegression => "seq_regression",
            Self::StreamIdMismatch => "stream_id_mismatch",
            Self::EdgeLimit => "edge_limit",
            Self::CreditExhausted => "credit_exhausted",
            Self::WorkstationOffline => "workstation_offline",
            Self::LinkDisconnected => "link_disconnected",
            Self::TransportError => "transport_error",
            Self::CoreNotFound => "core_not_found",
            Self::CoreUnavailable => "core_unavailable",
            Self::CoreNeedsFramed => "core_needs_framed",
            Self::InternalError => "internal_error",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        ATTACH_ERROR_TABLE
            .iter()
            .find(|entry| entry.code.as_str() == value)
            .map(|entry| entry.code)
    }

    pub fn spec(self) -> &'static AttachErrorSpec {
        ATTACH_ERROR_TABLE
            .iter()
            .find(|entry| entry.code == self)
            .expect("every AttachErrorCode variant is present in ATTACH_ERROR_TABLE")
    }
}

pub fn lookup_attach_error(code: &str) -> Option<&'static AttachErrorSpec> {
    ATTACH_ERROR_TABLE
        .iter()
        .find(|entry| entry.code.as_str() == code)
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
            "{ATTACH_STREAM_CAPABILITY_NAME};max_frame={};max_input_bps={};max_streams={};output_cursor={}",
            self.max_frame_bytes,
            self.max_input_bps,
            self.max_streams,
            if self.output_cursor { 1 } else { 0 }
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
    /// Single global kill switch (on by default per personal-use decision).
    pub edge_enabled: bool,
    pub max_frame_bytes: usize,
    pub max_input_bps: u64,
    pub max_streams: u32,
    /// Phase 1 does not expose a lossless output cursor.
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

/// Parse a single `attach_stream_v1;...` capability token. Any unknown capability
/// name, unsupported version, unknown parameter, duplicate/missing parameter, or
/// out-of-bounds limit fails closed.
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

    let mut max_frame_bytes: Option<usize> = None;
    let mut max_input_bps: Option<u64> = None;
    let mut max_streams: Option<u32> = None;
    let mut output_cursor: Option<bool> = None;

    for segment in parts {
        let Some((key, val)) = segment.split_once('=') else {
            return Err(AttachCapabilityError::new(
                AttachErrorCode::CapabilityNegotiationFailed,
                format!("malformed capability parameter '{segment}'"),
            ));
        };
        match key {
            "max_frame" => {
                if max_frame_bytes.is_some() {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        "duplicate max_frame parameter",
                    ));
                }
                let parsed = parse_strict_u64(val)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(|| {
                        AttachCapabilityError::new(
                            AttachErrorCode::CapabilityNegotiationFailed,
                            "invalid max_frame integer",
                        )
                    })?;
                if !(MIN_ATTACH_FRAME_BYTES..=ABSOLUTE_MAX_ATTACH_FRAME_BYTES).contains(&parsed) {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        format!(
                            "max_frame {parsed} outside {MIN_ATTACH_FRAME_BYTES}..={ABSOLUTE_MAX_ATTACH_FRAME_BYTES}"
                        ),
                    ));
                }
                max_frame_bytes = Some(parsed);
            }
            "max_input_bps" => {
                if max_input_bps.is_some() {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        "duplicate max_input_bps parameter",
                    ));
                }
                let parsed = parse_strict_u64(val).ok_or_else(|| {
                    AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        "invalid max_input_bps integer",
                    )
                })?;
                if !(MIN_INPUT_RATE_BPS..=ABSOLUTE_MAX_INPUT_RATE_BPS).contains(&parsed) {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        format!(
                            "max_input_bps {parsed} outside {MIN_INPUT_RATE_BPS}..={ABSOLUTE_MAX_INPUT_RATE_BPS}"
                        ),
                    ));
                }
                max_input_bps = Some(parsed);
            }
            "max_streams" => {
                if max_streams.is_some() {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        "duplicate max_streams parameter",
                    ));
                }
                let parsed = parse_strict_u64(val)
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| {
                        AttachCapabilityError::new(
                            AttachErrorCode::CapabilityNegotiationFailed,
                            "invalid max_streams integer",
                        )
                    })?;
                if !(1..=ABSOLUTE_MAX_CONCURRENT_STREAMS).contains(&parsed) {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        format!(
                            "max_streams {parsed} outside 1..={ABSOLUTE_MAX_CONCURRENT_STREAMS}"
                        ),
                    ));
                }
                max_streams = Some(parsed);
            }
            "output_cursor" => {
                if output_cursor.is_some() {
                    return Err(AttachCapabilityError::new(
                        AttachErrorCode::CapabilityNegotiationFailed,
                        "duplicate output_cursor parameter",
                    ));
                }
                match val {
                    "0" => output_cursor = Some(false),
                    "1" => output_cursor = Some(true),
                    _ => {
                        return Err(AttachCapabilityError::new(
                            AttachErrorCode::CapabilityNegotiationFailed,
                            "output_cursor must be 0 or 1",
                        ));
                    }
                }
            }
            _ => {
                return Err(AttachCapabilityError::new(
                    AttachErrorCode::UnknownCapability,
                    format!("unknown attach capability parameter '{key}'"),
                ));
            }
        }
    }

    let (Some(max_frame_bytes), Some(max_input_bps), Some(max_streams), Some(output_cursor)) =
        (max_frame_bytes, max_input_bps, max_streams, output_cursor)
    else {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::CapabilityNegotiationFailed,
            "missing required attach_stream_v1 capability parameter",
        ));
    };

    Ok(AttachCapabilityToken {
        version: ATTACH_STREAM_PROTOCOL_VERSION,
        max_frame_bytes,
        max_input_bps,
        max_streams,
        output_cursor,
    })
}

fn is_attach_stream_namespace(token: &str) -> bool {
    let head = token.split(';').next().unwrap_or_default();
    head == "attach_stream" || head.starts_with("attach_stream_")
}

/// Negotiate `attach_stream_v1` capabilities between the attach caller, the
/// target Link's Relay `hello.capabilities`, and the Edge policy/kill-switch.
///
/// Fail-closed rules:
/// - `policy.edge_enabled == false` -> `Disabled`
/// - Every token in `requested_capabilities` must be a known attach capability;
///   any unknown capability fails closed with `UnknownCapability`.
/// - In `link_capabilities` (which also carries Relay v1 capabilities like
///   `relay.request`), unrelated Relay tokens are ignored; any unknown or
///   malformed `attach_stream_*` token fails closed; absence of `attach_stream_v1`
///   returns `RuntimeCapabilityUnsupported`.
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

    if policy.max_frame_bytes < MIN_ATTACH_FRAME_BYTES
        || policy.max_frame_bytes > ABSOLUTE_MAX_ATTACH_FRAME_BYTES
        || policy.max_input_bps < MIN_INPUT_RATE_BPS
        || policy.max_input_bps > ABSOLUTE_MAX_INPUT_RATE_BPS
        || policy.max_streams == 0
        || policy.max_streams > ABSOLUTE_MAX_CONCURRENT_STREAMS
        || policy.max_lifetime_ms == 0
        || policy.idle_timeout_ms == 0
        || policy.idle_timeout_ms > policy.max_lifetime_ms
    {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::CapabilityNegotiationFailed,
            "invalid edge attach negotiation policy bounds",
        ));
    }

    if requested_capabilities.is_empty() {
        return Err(AttachCapabilityError::new(
            AttachErrorCode::RuntimeCapabilityUnsupported,
            "caller did not request attach_stream_v1 capability",
        ));
    }

    let mut client_cap: Option<AttachCapabilityToken> = None;
    for token in requested_capabilities {
        let parsed = parse_attach_capability_token(token)?;
        if client_cap.is_some() {
            return Err(AttachCapabilityError::new(
                AttachErrorCode::CapabilityNegotiationFailed,
                "duplicate attach_stream_v1 capability requested",
            ));
        }
        client_cap = Some(parsed);
    }
    let client_cap = client_cap.ok_or_else(|| {
        AttachCapabilityError::new(
            AttachErrorCode::RuntimeCapabilityUnsupported,
            "caller did not request attach_stream_v1 capability",
        )
    })?;

    let mut link_cap: Option<AttachCapabilityToken> = None;
    for token in link_capabilities {
        if !is_attach_stream_namespace(token) {
            continue;
        }
        let parsed = parse_attach_capability_token(token)?;
        if link_cap.is_some() {
            return Err(AttachCapabilityError::new(
                AttachErrorCode::CapabilityNegotiationFailed,
                "link advertised duplicate attach_stream_v1 capability",
            ));
        }
        link_cap = Some(parsed);
    }
    let link_cap = link_cap.ok_or_else(|| {
        AttachCapabilityError::new(
            AttachErrorCode::RuntimeCapabilityUnsupported,
            "target link did not advertise attach_stream_v1 capability",
        )
    })?;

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
// Frame types, CRC32 checksum, validation, and encode/decode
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
            Self::Data { data_b64 } => {
                map.insert("data_b64".to_owned(), Value::from(data_b64.as_str()));
            }
            Self::Resize {
                cols,
                rows,
                before_replacement_paint,
            } => {
                map.insert("cols".to_owned(), Value::from(*cols));
                map.insert("rows".to_owned(), Value::from(*rows));
                if let Some(before) = before_replacement_paint {
                    map.insert("before_replacement_paint".to_owned(), Value::Bool(*before));
                }
            }
            Self::Focus { focused } => {
                map.insert("focused".to_owned(), Value::Bool(*focused));
            }
            Self::Credit { bytes } => {
                map.insert("bytes".to_owned(), Value::from(*bytes));
            }
            Self::Close {
                reason,
                delivery_state,
                message,
            } => {
                map.insert("reason".to_owned(), Value::from(reason.as_str()));
                map.insert(
                    "delivery_state".to_owned(),
                    Value::from(delivery_state.code()),
                );
                if let Some(message) = message {
                    map.insert("message".to_owned(), Value::from(message.as_str()));
                }
            }
            Self::Output { stage, data_b64 } => {
                map.insert("stage".to_owned(), Value::from(stage.as_str()));
                map.insert("data_b64".to_owned(), Value::from(data_b64.as_str()));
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
                map.insert("address".to_owned(), Value::from(address.as_str()));
                map.insert("state".to_owned(), Value::from(state.as_str()));
                map.insert("screen".to_owned(), Value::from(screen.as_str()));
                map.insert("cols".to_owned(), Value::from(*cols));
                map.insert("rows".to_owned(), Value::from(*rows));
                map.insert(
                    "object_generation".to_owned(),
                    Value::from(object_generation.as_str()),
                );
                map.insert("mode".to_owned(), Value::from(mode.as_str()));
                match exit_code {
                    OptionalNullable::Absent => {}
                    OptionalNullable::Null => {
                        map.insert("exit_code".to_owned(), Value::Null);
                    }
                    OptionalNullable::Value(code) => {
                        map.insert("exit_code".to_owned(), Value::from(*code));
                    }
                }
                match reason {
                    OptionalNullable::Absent => {}
                    OptionalNullable::Null => {
                        map.insert("reason".to_owned(), Value::Null);
                    }
                    OptionalNullable::Value(text) => {
                        map.insert("reason".to_owned(), Value::from(text.as_str()));
                    }
                }
            }
            Self::Gap {
                reason,
                resumed,
                history_lines,
                message,
            } => {
                map.insert("reason".to_owned(), Value::from(reason.as_str()));
                map.insert("resumed".to_owned(), Value::Bool(*resumed));
                if let Some(lines) = history_lines {
                    map.insert("history_lines".to_owned(), Value::from(*lines));
                }
                if let Some(message) = message {
                    map.insert("message".to_owned(), Value::from(message.as_str()));
                }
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
        header.insert("version".to_owned(), Value::from(self.header.version));
        header.insert("kind".to_owned(), Value::from(self.header.kind.as_str()));
        header.insert(
            "stream_id".to_owned(),
            Value::from(self.header.stream_id.as_str()),
        );
        header.insert("seq".to_owned(), Value::from(self.header.seq));
        header.insert(
            "direction".to_owned(),
            Value::from(self.header.direction.as_str()),
        );
        header.insert(
            "object_generation".to_owned(),
            Value::from(self.header.object_generation.as_str()),
        );
        header.insert("length".to_owned(), Value::from(self.header.length));
        header.insert(
            "checksum".to_owned(),
            Value::from(self.header.checksum.as_str()),
        );

        let mut frame = Map::new();
        frame.insert("header".to_owned(), Value::Object(header));
        frame.insert("payload".to_owned(), self.payload.to_value());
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
    let checksum = format_crc32(&bytes);
    Ok((bytes.len(), checksum))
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

fn valid_stream_id(value: &str) -> bool {
    let len = value.encode_utf16().count();
    if len == 0 || len > MAX_STREAM_ID_LEN {
        return false;
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn valid_object_generation(value: &str) -> bool {
    let len = value.encode_utf16().count();
    if len == 0 || len > MAX_OBJECT_GENERATION_LEN {
        return false;
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

fn valid_terminal_address(value: &str) -> bool {
    let len = value.encode_utf16().count();
    if len == 0 || len > MAX_TERMINAL_ADDRESS_LEN {
        return false;
    }
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

fn valid_checksum_shape(value: &str) -> bool {
    value.len() == CHECKSUM_LEN
        && value.starts_with(CHECKSUM_PREFIX)
        && value[CHECKSUM_PREFIX.len()..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn value_as_exact_u64(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return (n <= MAX_SAFE_INTEGER_U64).then_some(n);
    }
    None
}

fn value_as_exact_i64(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_i64() {
        return (n.unsigned_abs() <= MAX_SAFE_INTEGER_U64).then_some(n);
    }
    None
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

/// Strictly validates standard RFC 4648 base64 (canonical padding, non-zero
/// unused trailing bits rejected) and returns the decoded raw byte count.
pub fn validate_standard_base64(input: &str) -> Option<usize> {
    if input.is_empty() {
        return Some(0);
    }
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let len = bytes.len();
    for &b in &bytes[..len - 2] {
        if !is_base64_char(b) {
            return None;
        }
    }
    let pad = if bytes[len - 1] == b'=' {
        if bytes[len - 2] == b'=' {
            // Last 4 bits of bytes[len - 3] must be zero.
            let c2 = base64_sextet(bytes[len - 3])?;
            if (c2 & 0x0F) != 0 {
                return None;
            }
            2
        } else {
            if !is_base64_char(bytes[len - 2]) {
                return None;
            }
            // Last 2 bits of bytes[len - 2] must be zero.
            let c3 = base64_sextet(bytes[len - 2])?;
            if (c3 & 0x03) != 0 {
                return None;
            }
            1
        }
    } else {
        if !is_base64_char(bytes[len - 2]) || !is_base64_char(bytes[len - 1]) {
            return None;
        }
        0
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

fn parse_header(
    map: &Map<String, Value>,
    max_payload_bytes: usize,
) -> Result<AttachFrameHeader, AttachValidationError> {
    check_allowed_keys(map, &HEADER_FIELDS, "header")?;

    let version_val = map
        .get("version")
        .ok_or_else(|| AttachValidationError::new("missing_version", "header.version required"))?;
    let version = value_as_exact_u64(version_val).ok_or_else(|| {
        AttachValidationError::new("unsupported_version", "header.version must be integer 1")
    })?;
    if version != ATTACH_STREAM_PROTOCOL_VERSION {
        return Err(AttachValidationError::new(
            "unsupported_version",
            format!("unsupported attach_stream version {version}"),
        ));
    }

    let kind_val = map
        .get("kind")
        .ok_or_else(|| AttachValidationError::new("missing_kind", "header.kind required"))?;
    let kind = kind_val
        .as_str()
        .and_then(AttachFrameKind::parse)
        .ok_or_else(|| AttachValidationError::new("unknown_kind", "unknown attach frame kind"))?;

    let stream_id_val = map.get("stream_id").ok_or_else(|| {
        AttachValidationError::new("missing_stream_id", "header.stream_id required")
    })?;
    let stream_id = stream_id_val
        .as_str()
        .filter(|s| valid_stream_id(s))
        .ok_or_else(|| AttachValidationError::new("invalid_stream_id", "header.stream_id invalid"))?
        .to_owned();

    let seq_val = map
        .get("seq")
        .ok_or_else(|| AttachValidationError::new("missing_seq", "header.seq required"))?;
    let seq = value_as_exact_u64(seq_val)
        .filter(|&v| v >= 1)
        .ok_or_else(|| {
            AttachValidationError::new("invalid_seq", "header.seq must be a positive safe integer")
        })?;

    let dir_val = map.get("direction").ok_or_else(|| {
        AttachValidationError::new("missing_direction", "header.direction required")
    })?;
    let direction = dir_val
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

    let gen_val = map.get("object_generation").ok_or_else(|| {
        AttachValidationError::new(
            "missing_object_generation",
            "header.object_generation required",
        )
    })?;
    let object_generation = gen_val
        .as_str()
        .filter(|s| valid_object_generation(s))
        .ok_or_else(|| {
            AttachValidationError::new(
                "invalid_object_generation",
                "header.object_generation invalid",
            )
        })?
        .to_owned();

    let length_val = map
        .get("length")
        .ok_or_else(|| AttachValidationError::new("missing_length", "header.length required"))?;
    let length_u64 = value_as_exact_u64(length_val).ok_or_else(|| {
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

    let checksum_val = map.get("checksum").ok_or_else(|| {
        AttachValidationError::new("missing_checksum", "header.checksum required")
    })?;
    let checksum = checksum_val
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
                "frame stream_id '{}' does not match active stream '{}'",
                header.stream_id, expected
            ),
        ));
    }
    if let Some(expected) = context.expected_direction
        && header.direction != expected
    {
        return Err(AttachValidationError::new(
            "direction_mismatch",
            format!(
                "frame direction '{}' does not match expected '{}'",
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
                "frame object_generation '{}' does not match bound '{}'",
                header.object_generation, expected
            ),
        ));
    }
    if let Some(last_seq) = context.last_seq
        && header.seq <= last_seq
    {
        return Err(AttachValidationError::new(
            "seq_regression",
            format!(
                "frame seq {} must be strictly greater than last_seq {}",
                header.seq, last_seq
            ),
        ));
    }
    Ok(())
}

fn parse_u16_field(
    map: &Map<String, Value>,
    key: &str,
    min: u16,
    max: u16,
) -> Result<u16, AttachValidationError> {
    let val = map.get(key).ok_or_else(|| {
        AttachValidationError::new("invalid_number", format!("payload.{key} required"))
    })?;
    let n = value_as_exact_u64(val).ok_or_else(|| {
        AttachValidationError::new(
            "invalid_number",
            format!("payload.{key} must be an integer"),
        )
    })?;
    let n = u16::try_from(n).ok().filter(|&v| v >= min && v <= max);
    n.ok_or_else(|| {
        AttachValidationError::new(
            "invalid_number",
            format!("payload.{key} must be in {min}..={max}"),
        )
    })
}

fn parse_bounded_string(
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
            let data_b64 = map.get("data_b64").and_then(Value::as_str).ok_or_else(|| {
                AttachValidationError::new("invalid_string", "DATA.data_b64 must be a string")
            })?;
            let decoded_len = validate_standard_base64(data_b64).ok_or_else(|| {
                AttachValidationError::new(
                    "invalid_base64",
                    "DATA.data_b64 must be canonical standard base64",
                )
            })?;
            if decoded_len == 0 {
                return Err(AttachValidationError::new(
                    "invalid_payload",
                    "DATA payload must contain at least 1 byte",
                ));
            }
            Ok(AttachFramePayload::Data {
                data_b64: data_b64.to_owned(),
            })
        }
        AttachFrameKind::Resize => {
            if header.direction == AttachDirection::ClientToLink {
                check_allowed_keys(map, &["cols", "rows"], "RESIZE payload")?;
            } else {
                check_allowed_keys(
                    map,
                    &["cols", "rows", "before_replacement_paint"],
                    "RESIZE payload",
                )?;
            }
            let cols = parse_u16_field(map, "cols", 1, u16::MAX)?;
            let rows = parse_u16_field(map, "rows", 1, u16::MAX)?;
            let before_replacement_paint = match map.get("before_replacement_paint") {
                None => None,
                Some(Value::Bool(v)) => Some(*v),
                Some(_) => {
                    return Err(AttachValidationError::new(
                        "invalid_boolean",
                        "RESIZE.before_replacement_paint must be boolean",
                    ));
                }
            };
            Ok(AttachFramePayload::Resize {
                cols,
                rows,
                before_replacement_paint,
            })
        }
        AttachFrameKind::Focus => {
            check_allowed_keys(map, &["focused"], "FOCUS payload")?;
            let focused = map.get("focused").and_then(Value::as_bool).ok_or_else(|| {
                AttachValidationError::new("invalid_boolean", "FOCUS.focused must be boolean")
            })?;
            Ok(AttachFramePayload::Focus { focused })
        }
        AttachFrameKind::Credit => {
            check_allowed_keys(map, &["bytes"], "CREDIT payload")?;
            let bytes_val = map.get("bytes").ok_or_else(|| {
                AttachValidationError::new("invalid_number", "CREDIT.bytes required")
            })?;
            let bytes = value_as_exact_u64(bytes_val)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| (1..=MAX_CREDIT_BYTES).contains(&v))
                .ok_or_else(|| {
                    AttachValidationError::new(
                        "invalid_number",
                        format!("CREDIT.bytes must be in 1..={MAX_CREDIT_BYTES}"),
                    )
                })?;
            Ok(AttachFramePayload::Credit { bytes })
        }
        AttachFrameKind::Close => {
            check_allowed_keys(
                map,
                &["reason", "delivery_state", "message"],
                "CLOSE payload",
            )?;
            let reason = map
                .get("reason")
                .and_then(Value::as_str)
                .and_then(AttachErrorCode::parse)
                .ok_or_else(|| {
                    AttachValidationError::new(
                        "invalid_enum",
                        "CLOSE.reason must be a known attach close reason",
                    )
                })?;
            let delivery_state = map
                .get("delivery_state")
                .and_then(Value::as_str)
                .and_then(DeliveryState::parse)
                .ok_or_else(|| {
                    AttachValidationError::new(
                        "invalid_enum",
                        "CLOSE.delivery_state must be not_delivered|delivery_unknown|delivered",
                    )
                })?;
            let message = match map.get("message") {
                None => None,
                Some(val) => Some(parse_bounded_string(
                    val,
                    "CLOSE.message",
                    0,
                    MAX_CLOSE_MESSAGE_LEN,
                )?),
            };
            Ok(AttachFramePayload::Close {
                reason,
                delivery_state,
                message,
            })
        }
        AttachFrameKind::Output => {
            check_allowed_keys(map, &["stage", "data_b64"], "OUTPUT payload")?;
            let stage = map
                .get("stage")
                .and_then(Value::as_str)
                .and_then(AttachOutputStage::parse)
                .ok_or_else(|| {
                    AttachValidationError::new(
                        "invalid_enum",
                        "OUTPUT.stage must be initial_paint|replacement_paint|live",
                    )
                })?;
            let data_b64 = map.get("data_b64").and_then(Value::as_str).ok_or_else(|| {
                AttachValidationError::new("invalid_string", "OUTPUT.data_b64 must be a string")
            })?;
            let decoded_len = validate_standard_base64(data_b64).ok_or_else(|| {
                AttachValidationError::new(
                    "invalid_base64",
                    "OUTPUT.data_b64 must be canonical standard base64",
                )
            })?;
            if stage == AttachOutputStage::Live && decoded_len == 0 {
                return Err(AttachValidationError::new(
                    "invalid_payload",
                    "OUTPUT(live) must contain at least 1 byte",
                ));
            }
            Ok(AttachFramePayload::Output {
                stage,
                data_b64: data_b64.to_owned(),
            })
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
            let address = map
                .get("address")
                .and_then(Value::as_str)
                .filter(|s| valid_terminal_address(s))
                .ok_or_else(|| {
                    AttachValidationError::new("invalid_string", "FACTS.address invalid")
                })?
                .to_owned();
            let state = map
                .get("state")
                .and_then(Value::as_str)
                .and_then(AttachTerminalState::parse)
                .ok_or_else(|| {
                    AttachValidationError::new("invalid_enum", "FACTS.state must be live|finished")
                })?;
            let screen = map
                .get("screen")
                .and_then(Value::as_str)
                .and_then(AttachScreenExactness::parse)
                .ok_or_else(|| {
                    AttachValidationError::new("invalid_enum", "FACTS.screen must be exact|inexact")
                })?;
            let cols = parse_u16_field(map, "cols", 0, u16::MAX)?;
            let rows = parse_u16_field(map, "rows", 0, u16::MAX)?;
            let object_generation = map
                .get("object_generation")
                .and_then(Value::as_str)
                .filter(|s| valid_object_generation(s))
                .ok_or_else(|| {
                    AttachValidationError::new(
                        "invalid_object_generation",
                        "FACTS.object_generation invalid",
                    )
                })?
                .to_owned();
            if object_generation != header.object_generation {
                return Err(AttachValidationError::new(
                    "generation_mismatch",
                    "FACTS.object_generation does not match header.object_generation",
                ));
            }
            let mode = map
                .get("mode")
                .and_then(Value::as_str)
                .and_then(AttachStreamMode::parse)
                .ok_or_else(|| {
                    AttachValidationError::new("invalid_enum", "FACTS.mode must be writer|observer")
                })?;
            let exit_code = match map.get("exit_code") {
                None => OptionalNullable::Absent,
                Some(Value::Null) => OptionalNullable::Null,
                Some(val) => {
                    let parsed = value_as_exact_i64(val)
                        .and_then(|v| i32::try_from(v).ok())
                        .ok_or_else(|| {
                            AttachValidationError::new(
                                "invalid_number",
                                "FACTS.exit_code must be i32 or null",
                            )
                        })?;
                    OptionalNullable::Value(parsed)
                }
            };
            let reason = match map.get("reason") {
                None => OptionalNullable::Absent,
                Some(Value::Null) => OptionalNullable::Null,
                Some(val) => OptionalNullable::Value(parse_bounded_string(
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
            let reason = map
                .get("reason")
                .and_then(Value::as_str)
                .and_then(AttachGapReason::parse)
                .ok_or_else(|| {
                    AttachValidationError::new(
                        "invalid_enum",
                        "GAP.reason must be possible_output_gap|screen_inexact",
                    )
                })?;
            let resumed = map.get("resumed").and_then(Value::as_bool).ok_or_else(|| {
                AttachValidationError::new("invalid_boolean", "GAP.resumed must be boolean")
            })?;
            let history_lines = match map.get("history_lines") {
                None => None,
                Some(_) => Some(parse_u16_field(map, "history_lines", 0, u16::MAX)?),
            };
            let message = match map.get("message") {
                None => None,
                Some(val) => Some(parse_bounded_string(
                    val,
                    "GAP.message",
                    0,
                    MAX_CLOSE_MESSAGE_LEN,
                )?),
            };
            Ok(AttachFramePayload::Gap {
                reason,
                resumed,
                history_lines,
                message,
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
    let payload_value = payload.to_value();
    let (length, checksum) = compute_payload_length_and_checksum(&payload_value)?;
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

/// Validate a parsed JSON value as an `attach_stream_v1` frame.
pub fn validate_attach_value(
    value: &Value,
    options: Option<&AttachValidationOptions>,
    context: Option<&AttachStreamContext>,
) -> Result<(), AttachValidationError> {
    decode_attach_value(value, options, context).map(|_| ())
}

/// Validate and decode a parsed JSON value into a typed `AttachFrame`.
pub fn decode_attach_value(
    value: &Value,
    options: Option<&AttachValidationOptions>,
    context: Option<&AttachStreamContext>,
) -> Result<AttachFrame, AttachValidationError> {
    let (_, max_payload_bytes) = effective_limits(options);

    let root = value
        .as_object()
        .ok_or_else(|| AttachValidationError::new("not_object", "frame must be a JSON object"))?;
    let header_val = root
        .get("header")
        .ok_or_else(|| AttachValidationError::new("missing_header", "frame.header required"))?;
    let payload_val = root
        .get("payload")
        .ok_or_else(|| AttachValidationError::new("missing_payload", "frame.payload required"))?;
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
            format!(
                "header.length {} does not match canonical payload length {actual_len}",
                header.length
            ),
        ));
    }
    if actual_checksum != header.checksum {
        return Err(AttachValidationError::new(
            "checksum_mismatch",
            format!(
                "header.checksum {} does not match computed {actual_checksum}",
                header.checksum
            ),
        ));
    }

    let payload = parse_payload(&header, payload_val)?;
    Ok(AttachFrame { header, payload })
}

/// Strict wire ingress: enforces UTF-8 byte gate before JSON parse, then runs
/// full schema, length, checksum, and optional stream-context validation.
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

/// Revalidate a typed `AttachFrame`, serialize to JSON, and enforce the final
/// UTF-8 byte budget before returning wire text.
pub fn encode_attach_frame(
    frame: &AttachFrame,
    options: Option<&AttachValidationOptions>,
) -> Result<String, AttachValidationError> {
    let (max_frame_bytes, _) = effective_limits(options);
    let value = frame.to_value();
    validate_attach_value(&value, options, None)?;
    let raw = serde_json::to_string(&value).map_err(|err| {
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
        fixture
            .get(key)
            .and_then(Value::as_array)
            .unwrap_or_else(|| panic!("fixture array {key}"))
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .unwrap_or_else(|| panic!("fixture string in {key}"))
            })
            .collect()
    }

    #[test]
    fn shared_fixture_constants_enums_and_error_table_match_rust() {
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
            fixture.get("capability_name").and_then(Value::as_str),
            Some(ATTACH_STREAM_CAPABILITY_NAME)
        );

        let caps = fixture.get("hard_caps").expect("hard_caps");
        assert_eq!(
            caps["absolute_max_frame_bytes"].as_u64(),
            Some(ABSOLUTE_MAX_ATTACH_FRAME_BYTES as u64)
        );
        assert_eq!(
            caps["default_max_frame_bytes"].as_u64(),
            Some(DEFAULT_MAX_ATTACH_FRAME_BYTES as u64)
        );
        assert_eq!(
            caps["min_frame_bytes"].as_u64(),
            Some(MIN_ATTACH_FRAME_BYTES as u64)
        );
        assert_eq!(
            caps["default_max_input_bps"].as_u64(),
            Some(DEFAULT_MAX_INPUT_RATE_BPS)
        );
        assert_eq!(caps["min_input_bps"].as_u64(), Some(MIN_INPUT_RATE_BPS));
        assert_eq!(
            caps["absolute_max_input_bps"].as_u64(),
            Some(ABSOLUTE_MAX_INPUT_RATE_BPS)
        );
        assert_eq!(
            caps["default_max_streams"].as_u64(),
            Some(u64::from(DEFAULT_MAX_CONCURRENT_STREAMS))
        );
        assert_eq!(
            caps["absolute_max_streams"].as_u64(),
            Some(u64::from(ABSOLUTE_MAX_CONCURRENT_STREAMS))
        );
        assert_eq!(
            caps["default_max_lifetime_ms"].as_u64(),
            Some(DEFAULT_MAX_LIFETIME_MS)
        );
        assert_eq!(
            caps["default_idle_timeout_ms"].as_u64(),
            Some(DEFAULT_IDLE_TIMEOUT_MS)
        );
        assert_eq!(
            caps["max_credit_bytes"].as_u64(),
            Some(u64::from(MAX_CREDIT_BYTES))
        );

        assert_eq!(fixture_strings(&fixture, "frame_kinds"), ATTACH_FRAME_KINDS);
        assert_eq!(fixture_strings(&fixture, "directions"), ATTACH_DIRECTIONS);
        assert_eq!(
            fixture_strings(&fixture, "client_to_link_kinds"),
            CLIENT_TO_LINK_KINDS
        );
        assert_eq!(
            fixture_strings(&fixture, "link_to_client_kinds"),
            LINK_TO_CLIENT_KINDS
        );
        assert_eq!(
            fixture_strings(&fixture, "stream_modes"),
            ATTACH_STREAM_MODES
        );
        assert_eq!(
            fixture_strings(&fixture, "output_stages"),
            ATTACH_OUTPUT_STAGES
        );
        assert_eq!(fixture_strings(&fixture, "gap_reasons"), ATTACH_GAP_REASONS);
        assert_eq!(
            fixture_strings(&fixture, "validation_codes"),
            ATTACH_VALIDATION_CODES
        );

        let table = fixture["error_table"]
            .as_array()
            .expect("error_table array");
        assert_eq!(table.len(), ATTACH_ERROR_TABLE.len());
        for (entry, spec) in table.iter().zip(ATTACH_ERROR_TABLE.iter()) {
            assert_eq!(entry["code"].as_str(), Some(spec.code.as_str()));
            assert_eq!(entry["category"].as_str(), Some(spec.category.as_str()));
            assert_eq!(
                entry["default_delivery_state"].as_str(),
                Some(spec.default_delivery_state.code())
            );
            assert_eq!(entry["retryable"].as_bool(), Some(spec.retryable));
            assert_eq!(entry["closes_stream"].as_bool(), Some(spec.closes_stream));
            assert_eq!(
                entry["ws_close_code"].as_u64(),
                Some(u64::from(spec.ws_close_code))
            );
            assert_eq!(lookup_attach_error(spec.code.as_str()), Some(spec));
            assert_eq!(spec.code.spec(), spec);
        }
    }

    #[test]
    fn shared_fixture_capability_tokens_and_negotiation_conform_and_fail_closed() {
        let fixture = shared_fixture();

        for case in fixture["capability_token_cases"]
            .as_array()
            .expect("capability_token_cases")
        {
            let name = case["name"].as_str().expect("name");
            let token = case["token"].as_str().expect("token");
            let ok = case["ok"].as_bool().expect("ok");
            match parse_attach_capability_token(token) {
                Ok(parsed) => {
                    assert!(ok, "{name}: expected rejection, got {parsed:?}");
                    let expected = &case["parsed"];
                    assert_eq!(Some(parsed.version), expected["version"].as_u64(), "{name}");
                    assert_eq!(
                        Some(parsed.max_frame_bytes as u64),
                        expected["max_frame_bytes"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(parsed.max_input_bps),
                        expected["max_input_bps"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(u64::from(parsed.max_streams)),
                        expected["max_streams"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(parsed.output_cursor),
                        expected["output_cursor"].as_bool(),
                        "{name}"
                    );
                    assert_eq!(parsed.format_token(), token, "{name}: canonical round-trip");
                }
                Err(err) => {
                    assert!(!ok, "{name}: expected ok, got {err:?}");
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
            .expect("capability_negotiation_cases")
        {
            let name = case["name"].as_str().expect("name");
            let policy = AttachNegotiationPolicy {
                edge_enabled: case["edge_enabled"].as_bool().expect("edge_enabled"),
                ..AttachNegotiationPolicy::default()
            };
            let requested: Vec<String> = case["requested_capabilities"]
                .as_array()
                .expect("requested_capabilities")
                .iter()
                .map(|v| v.as_str().expect("string").to_owned())
                .collect();
            let link_caps: Vec<String> = case["link_capabilities"]
                .as_array()
                .expect("link_capabilities")
                .iter()
                .map(|v| v.as_str().expect("string").to_owned())
                .collect();
            let ok = case["ok"].as_bool().expect("ok");
            match negotiate_attach_capabilities(&requested, &link_caps, &policy) {
                Ok(negotiated) => {
                    assert!(ok, "{name}: expected failure, got {negotiated:?}");
                    let expected = &case["expected"];
                    assert_eq!(
                        Some(negotiated.version),
                        expected["version"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(negotiated.capability_token.as_str()),
                        expected["capability_token"].as_str(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(negotiated.max_frame_bytes as u64),
                        expected["max_frame_bytes"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(negotiated.max_input_bps),
                        expected["max_input_bps"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(u64::from(negotiated.max_streams)),
                        expected["max_streams"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(negotiated.output_cursor),
                        expected["output_cursor"].as_bool(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(negotiated.max_lifetime_ms),
                        expected["max_lifetime_ms"].as_u64(),
                        "{name}"
                    );
                    assert_eq!(
                        Some(negotiated.idle_timeout_ms),
                        expected["idle_timeout_ms"].as_u64(),
                        "{name}"
                    );
                }
                Err(err) => {
                    assert!(!ok, "{name}: expected ok, got {err:?}");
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
    fn shared_fixture_representative_frames_round_trip_and_match_builder() {
        let fixture = shared_fixture();
        let frames = fixture["representative_frames"]
            .as_array()
            .expect("representative_frames");
        assert_eq!(frames.len(), 13);

        for entry in frames {
            let name = entry["name"].as_str().expect("name");
            let wire_val = &entry["value"];
            let decoded = decode_attach_value(wire_val, None, None)
                .unwrap_or_else(|err| panic!("{name}: decode failed: {err:?}"));
            assert_eq!(decoded.to_value(), *wire_val, "{name}: value round-trip");

            let encoded = encode_attach_frame(&decoded, None)
                .unwrap_or_else(|err| panic!("{name}: encode failed: {err:?}"));
            let redecoded = decode_attach_frame(&encoded, None, None)
                .unwrap_or_else(|err| panic!("{name}: raw decode failed: {err:?}"));
            assert_eq!(redecoded, decoded, "{name}: raw round-trip");

            let rebuilt = build_attach_frame(
                decoded.header.stream_id.clone(),
                decoded.header.seq,
                decoded.header.direction,
                decoded.header.object_generation.clone(),
                decoded.payload.clone(),
                None,
            )
            .unwrap_or_else(|err| panic!("{name}: rebuild failed: {err:?}"));
            assert_eq!(rebuilt, decoded, "{name}: builder checksum/length parity");
        }
    }

    #[test]
    fn shared_fixture_rejection_set_matches_validation_and_error_codes() {
        let fixture = shared_fixture();
        let cases = fixture["rejection_cases"]
            .as_array()
            .expect("rejection_cases");
        assert_eq!(cases.len(), 23);

        for case in cases {
            let name = case["name"].as_str().expect("name");
            let expected_validation = case["expected_validation_code"]
                .as_str()
                .expect("expected_validation_code");
            let expected_error = case["expected_error_code"]
                .as_str()
                .expect("expected_error_code");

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

            let err = if let Some(raw) = case.get("raw").and_then(Value::as_str) {
                decode_attach_frame(raw, options.as_ref(), context.as_ref())
                    .expect_err(&format!("{name}: expected raw rejection"))
            } else {
                let value = case.get("value").expect("case.value");
                decode_attach_value(value, options.as_ref(), context.as_ref())
                    .expect_err(&format!("{name}: expected value rejection"))
            };

            assert_eq!(
                err.validation_code, expected_validation,
                "{name}: validation_code mismatch ({err:?})"
            );
            assert_eq!(
                err.error_code.as_str(),
                expected_error,
                "{name}: error_code mismatch ({err:?})"
            );
        }
    }

    #[test]
    fn relay_v1_hello_accepts_canonical_attach_stream_capability_token() {
        let token = AttachCapabilityToken::default().format_token();
        let hello = json!({
            "protocol_version": 1,
            "kind": "hello",
            "workstation_id": "w1",
            "boot_id": "boot-01",
            "link_version": "1.4.1",
            "capabilities": ["relay.request", "relay.cancel", token],
        });
        let check = validate_relay_message(&hello, None);
        assert!(
            check.ok,
            "Relay v1 hello should accept attach_stream_v1 token: {check:?}"
        );
    }

    #[test]
    fn outbound_encode_enforces_frame_budget_and_checksum_integrity() {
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
        let err = encode_attach_frame(&frame, Some(&tight)).expect_err("must reject oversize");
        assert_eq!(err.validation_code, "frame_too_large");
        assert_eq!(err.error_code, AttachErrorCode::FrameTooLarge);

        let mut tampered = frame.clone();
        tampered.header.checksum = "crc32:deadbeef".to_owned();
        let err = encode_attach_frame(&tampered, None).expect_err("must reject bad checksum");
        assert_eq!(err.validation_code, "checksum_mismatch");
        assert_eq!(err.error_code, AttachErrorCode::ProtocolViolation);
    }
}
