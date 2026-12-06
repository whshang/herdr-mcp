//! `hm attach` local observer (H1-A1) and single-writer (H1-A2) implementation.
//!
//! Reuses local Herdr Core's framed `terminal.attach` contract
//! (protocol generation 1, verified against live `hc` 0.1.23):
//! - Line-delimited `hello` with `framed: true`, verified over OS peer UID/PID and
//!   socket `(dev, ino)` fingerprint (same local Core identity boundary as `core_terminal`).
//! - Framed binary wire envelope after `hello`: 9-byte little-endian header
//!   `channel: u32 | kind: u8 | len: u32`, followed by `len` payload bytes.
//!   - `kind 0` (`DATA`): JSON-RPC UTF-8 on channel `0`; raw terminal bytes on stream channel.
//!   - `kind 1` (`CREDIT`): `u32 LE` byte credit returned by viewer after consuming output.
//!   - `kind 2` (`CLOSE`): stream close (sent by client on `ctrl+\` / EOF / signal, or by Core).
//!   - `kind 3` (`RESIZE`): `cols: u16 LE | rows: u16 LE` (bidirectional in writer mode; Core -> viewer in observe mode).
//!   - `kind 4` (`FOCUS`), `kind 5` (`FACTS`), `kind 6` (`AUTOMATIC_INPUT`).
//! - Observe-only scope (default / `--observe`; 2026-12-06 decision): allowed on ALL live
//!   terminals on the local Core (no creation receipt required). Never sends `DATA`, `RESIZE`,
//!   `FOCUS`, or `AUTOMATIC_INPUT`, never calls `terminal.kill` or `terminal.interrupt`, and
//!   never falls back across devices or backends.
//! - Writer scope (`--write`, H1-A2): receipt-only (matching `CoreCreationReceipt` for
//!   `(core_id, address, created_ms)` — labels never authorize writes), single writer lease
//!   per live terminal (`attach_writer_busy` on second writer, no takeover/queue), strict
//!   `endpoint_generation` / `--expected-generation` / `HERDR_MCP_READONLY` gates, explicit
//!   `--allow-submit` / `--allow-interrupt` gates, bounded input frame/rate/total caps,
//!   `ctrl+\` releases the lease and detaches without killing, and zero keystroke replay
//!   after disconnect (`delivery_state = "unknown"` when disconnected after sending input).
//! - Raw TTY state and writer lease are restored/released via RAII `Drop` on every exit path
//!   (normal detach, EOF, signal, protocol/transport error, and panic unwind).

use crate::config::validate_terminal_endpoint_alias;
use crate::core_terminal::{
    self, CORE_BUILTIN_ALIAS, CORE_REF_PREFIX, CoreEndpointConfig, ParsedCoreTerminalRef,
};
use crate::hm::{
    HmLocalCoreContext, HmResponse, OutputFormat, ParsedTarget, project_tool_response,
};
use crate::mutation;
use crate::runtime_adapter::{HC_TERMINAL_READ_MAX_LINES, HERDR_CORE_PROTOCOL_GENERATION};
use crate::state_store::{OperationLedgerInput, OperationReservation, StateStore};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::io::{BufReader, Read};
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard};

/// 9-byte framed wire header: `channel (u32 LE) + kind (u8) + length (u32 LE)`.
pub(crate) const ATTACH_FRAME_HEADER_LEN: usize = 9;
pub(crate) const CONTROL_CHANNEL: u32 = 0;
pub(crate) const FRAME_KIND_DATA: u8 = 0;
pub(crate) const FRAME_KIND_CREDIT: u8 = 1;
pub(crate) const FRAME_KIND_CLOSE: u8 = 2;
pub(crate) const FRAME_KIND_RESIZE: u8 = 3;
#[allow(dead_code)]
pub(crate) const FRAME_KIND_FOCUS: u8 = 4;
pub(crate) const FRAME_KIND_FACTS: u8 = 5;
#[allow(dead_code)]
pub(crate) const FRAME_KIND_AUTOMATIC_INPUT: u8 = 6;

/// `ctrl+\` (ASCII FS) detaches the attach stream without killing the remote terminal.
pub(crate) const DETACH_KEY: u8 = 0x1c;
pub(crate) const HM_ATTACH_DEFAULT_HISTORY: u64 = 0;
pub(crate) const HM_ATTACH_MAX_HISTORY: u64 = HC_TERMINAL_READ_MAX_LINES;

const ATTACH_WRITER_LEASE_KIND: &str = "terminal_core_attach_writer_lease";
const ATTACH_WRITER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const ATTACH_WRITER_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(30);
const MAX_WRITER_INPUT_FRAME_BYTES: usize = 4096;
const MAX_WRITER_INPUT_BYTES_PER_SEC: u64 = 65_536;
const MAX_WRITER_INPUT_BURST_BYTES: u64 = 16_384;
const MAX_WRITER_TOTAL_INPUT_BYTES: u64 = 16 * 1024 * 1024;
const ATTACH_USAGE: &str = "Usage: hm attach <target> [--observe | --write] [--history <0..=2000>] [--allow-submit] [--allow-interrupt] [--expected-generation <gen>] [--endpoint core]";

const MAX_HELLO_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_STREAM_FRAME_BYTES: usize = 4 * 1024 * 1024;
const ATTACH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ATTACH_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_TERM_COLS: u16 = 80;
const DEFAULT_TERM_ROWS: u16 = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AttachFrame {
    pub(crate) channel: u32,
    pub(crate) kind: u8,
    pub(crate) payload: Vec<u8>,
}

pub(crate) fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Result<Vec<u8>, String> {
    let len = u32::try_from(payload.len())
        .map_err(|_| "attach frame payload exceeds u32 length".to_owned())?;
    let mut out = Vec::with_capacity(ATTACH_FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

pub(crate) fn encode_credit_payload(bytes: u32) -> [u8; 4] {
    bytes.to_le_bytes()
}

pub(crate) fn encode_resize_payload(cols: u16, rows: u16) -> [u8; 4] {
    let mut out = [0u8; 4];
    out[0..2].copy_from_slice(&cols.to_le_bytes());
    out[2..4].copy_from_slice(&rows.to_le_bytes());
    out
}

pub(crate) fn parse_resize_payload(payload: &[u8]) -> Option<(u16, u16)> {
    if payload.len() != 4 {
        return None;
    }
    let cols = u16::from_le_bytes([payload[0], payload[1]]);
    let rows = u16::from_le_bytes([payload[2], payload[3]]);
    Some((cols, rows))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlKeyGateViolation {
    Submit,
    Interrupt,
}

/// Checks raw keyboard bytes (and common CSI-u / modifyOtherKeys sequences) for
/// unconfirmed interrupt (`Ctrl-C`/`Ctrl-D`/`Ctrl-Z`) or submit (`Enter`/CR/LF)
/// keys before any byte of the frame is written to Core.
pub(crate) fn detect_unconfirmed_control_bytes(
    bytes: &[u8],
    allow_submit: bool,
    allow_interrupt: bool,
) -> Option<ControlKeyGateViolation> {
    if !allow_interrupt {
        if bytes.iter().any(|&b| matches!(b, 0x03 | 0x04 | 0x1a)) {
            return Some(ControlKeyGateViolation::Interrupt);
        }
        const CSI_INTERRUPT_SEQS: &[&[u8]] = &[
            b"\x1b[99;5u",
            b"\x1b[100;5u",
            b"\x1b[122;5u",
            b"\x1b[27;5;99~",
            b"\x1b[27;5;100~",
            b"\x1b[27;5;122~",
        ];
        if CSI_INTERRUPT_SEQS
            .iter()
            .any(|seq| bytes.windows(seq.len()).any(|w| w == *seq))
        {
            return Some(ControlKeyGateViolation::Interrupt);
        }
    }
    if !allow_submit {
        if bytes.iter().any(|&b| matches!(b, 0x0d | 0x0a)) {
            return Some(ControlKeyGateViolation::Submit);
        }
        if bytes.windows(5).any(|w| w == b"\x1b[13u")
            || bytes.windows(5).any(|w| w == b"\x1b[13;")
            || (bytes.windows(5).any(|w| w == b"\x1b[27;")
                && bytes.windows(4).any(|w| w == b";13~"))
        {
            return Some(ControlKeyGateViolation::Submit);
        }
    }
    None
}

#[cfg(any(unix, test))]
#[derive(Debug)]
struct WriterInputRateLimiter {
    tokens: u64,
    last_refill: Instant,
    total_bytes: u64,
}

#[cfg(any(unix, test))]
impl WriterInputRateLimiter {
    fn new(now: Instant) -> Self {
        Self {
            tokens: MAX_WRITER_INPUT_BURST_BYTES,
            last_refill: now,
            total_bytes: 0,
        }
    }

    fn try_consume(&mut self, bytes: usize, now: Instant) -> Result<(), &'static str> {
        if bytes > MAX_WRITER_INPUT_FRAME_BYTES {
            return Err("input frame exceeds maximum single-frame byte limit");
        }
        let elapsed_ms = now.saturating_duration_since(self.last_refill).as_millis() as u64;
        if elapsed_ms > 0 {
            let refill = elapsed_ms
                .saturating_mul(MAX_WRITER_INPUT_BYTES_PER_SEC)
                .saturating_div(1000);
            if refill > 0 {
                self.tokens = self
                    .tokens
                    .saturating_add(refill)
                    .min(MAX_WRITER_INPUT_BURST_BYTES);
                self.last_refill = now;
            }
        }
        let needed = bytes as u64;
        if self.total_bytes.saturating_add(needed) > MAX_WRITER_TOTAL_INPUT_BYTES {
            return Err("attach writer total connection input byte limit exceeded");
        }
        if needed > self.tokens {
            return Err("attach writer input rate/burst limit exceeded");
        }
        self.tokens -= needed;
        self.total_bytes = self.total_bytes.saturating_add(needed);
        Ok(())
    }
}

#[cfg(any(unix, test))]
#[derive(Debug, Default)]
struct FrameDecoder {
    buf: Vec<u8>,
}

#[cfg(any(unix, test))]
impl FrameDecoder {
    fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn next_frame(&mut self) -> Result<Option<AttachFrame>, AttachError> {
        if self.buf.len() < ATTACH_FRAME_HEADER_LEN {
            return Ok(None);
        }
        let channel = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        let kind = self.buf[4];
        let payload_len =
            u32::from_le_bytes([self.buf[5], self.buf[6], self.buf[7], self.buf[8]]) as usize;
        let max_len = if channel == CONTROL_CHANNEL {
            MAX_CONTROL_FRAME_BYTES
        } else {
            MAX_STREAM_FRAME_BYTES
        };
        if payload_len > max_len {
            return Err(AttachError::new(
                "invalid_runtime_response",
                format!(
                    "herdr-core attach frame on channel {channel} exceeded size limit ({payload_len} > {max_len} bytes)"
                ),
            ));
        }
        let total = ATTACH_FRAME_HEADER_LEN.saturating_add(payload_len);
        if self.buf.len() < total {
            return Ok(None);
        }
        let payload = self.buf[ATTACH_FRAME_HEADER_LEN..total].to_vec();
        self.buf.drain(..total);
        Ok(Some(AttachFrame {
            channel,
            kind,
            payload,
        }))
    }
}

#[derive(Debug, Clone)]
enum CoreAttachTarget {
    Address {
        raw: String,
        address: String,
    },
    Ref {
        raw: String,
        parsed: ParsedCoreTerminalRef,
    },
}

impl CoreAttachTarget {
    fn raw(&self) -> &str {
        match self {
            Self::Address { raw, .. } | Self::Ref { raw, .. } => raw,
        }
    }

    fn core_address(&self) -> &str {
        match self {
            Self::Address { address, .. } => address,
            Self::Ref { parsed, .. } => &parsed.address,
        }
    }

    fn parsed_ref(&self) -> Option<&ParsedCoreTerminalRef> {
        match self {
            Self::Address { .. } => None,
            Self::Ref { parsed, .. } => Some(parsed),
        }
    }
}

#[derive(Debug, Clone)]
struct AttachArgs {
    target: CoreAttachTarget,
    write: bool,
    allow_submit: bool,
    allow_interrupt: bool,
    expected_generation: Option<String>,
    history: u64,
}

#[derive(Debug, Clone)]
struct AttachError(Box<AttachErrorInner>);

#[derive(Debug, Clone)]
struct AttachErrorInner {
    code: String,
    message: String,
    delivery_state: &'static str,
    next_step: Option<String>,
    endpoint_identity: Option<String>,
    endpoint_generation: Option<String>,
    object_generation: Option<String>,
}

impl AttachError {
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self(Box::new(AttachErrorInner {
            code: code.into(),
            message: message.into(),
            delivery_state: "not_delivered",
            next_step: None,
            endpoint_identity: None,
            endpoint_generation: None,
            object_generation: None,
        }))
    }

    fn with_delivery_state(mut self, delivery_state: &'static str) -> Self {
        self.0.delivery_state = delivery_state;
        self
    }

    fn with_next_step(mut self, step: impl Into<String>) -> Self {
        self.0.next_step = Some(step.into());
        self
    }

    fn with_identity(
        mut self,
        endpoint_identity: Option<String>,
        endpoint_generation: Option<String>,
        object_generation: Option<String>,
    ) -> Self {
        self.0.endpoint_identity = endpoint_identity;
        self.0.endpoint_generation = endpoint_generation;
        self.0.object_generation = object_generation;
        self
    }

    fn into_response(self, target: Option<&str>, format: OutputFormat) -> HmResponse {
        let inner = *self.0;
        let mut raw = json!({
            "ok": false,
            "code": inner.code,
            "runtime": "core",
            "delivery_state": inner.delivery_state,
            "retryable": false,
            "fallback_allowed": false,
            "message": inner.message,
        });
        if let Some(obj) = raw.as_object_mut() {
            if let Some(next) = inner.next_step {
                obj.insert("next_step".to_owned(), Value::String(next));
            }
            if let Some(identity) = inner.endpoint_identity {
                obj.insert("endpoint_identity".to_owned(), Value::String(identity));
            }
            if let Some(endpoint_gen) = inner.endpoint_generation {
                obj.insert(
                    "endpoint_generation".to_owned(),
                    Value::String(endpoint_gen),
                );
            }
            if let Some(obj_gen) = inner.object_generation {
                obj.insert("object_generation".to_owned(), Value::String(obj_gen));
            }
        }
        project_tool_response("attach", target, raw, format)
    }
}

#[derive(Debug, Clone)]
struct TerminalFacts {
    address: String,
    state: String,
    created_ms: u64,
    cols: u16,
    rows: u16,
    screen: String,
    reason: Option<String>,
}

#[derive(Debug, Clone)]
struct AttachSessionOutcome {
    address: String,
    write_mode: bool,
    allow_submit: bool,
    allow_interrupt: bool,
    stream_id: Option<String>,
    creation_receipt_op_id: Option<String>,
    lease_released: bool,
    endpoint_identity: String,
    endpoint_generation: String,
    endpoint_generation_changed: bool,
    previous_endpoint_generation: Option<String>,
    object_generation: String,
    terminal_ref: String,
    channel: u32,
    history_requested: u64,
    remote_cols: u16,
    remote_rows: u16,
    local_cols: u16,
    local_rows: u16,
    resize_notifications: bool,
    resize_events: u64,
    local_resize_events: u64,
    writer_resize_frames: u64,
    facts_events: u64,
    output_frames: u64,
    output_bytes: u64,
    input_frames: u64,
    input_bytes: u64,
    screen: String,
    detach_reason: String,
}

/// Entrypoint dispatched from `hm.rs` for `hm attach` / `hm terminal attach`.
pub(crate) fn handle_attach(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
) -> HmResponse {
    #[cfg(unix)]
    {
        let mut stdout = std::io::stdout();
        let mut sink = std::io::sink();
        let writer: &mut dyn Write = match format {
            OutputFormat::Text => &mut stdout,
            OutputFormat::Json => &mut sink,
        };
        let io = AttachIo {
            stdin_fd: Some(libc::STDIN_FILENO),
            tty_fd: Some(libc::STDIN_FILENO),
            output: writer,
            install_signals: true,
        };
        handle_attach_with_io(rest, on_device, format, ctx, io)
    }
    #[cfg(not(unix))]
    {
        let _ = (rest, on_device, ctx);
        AttachError::new(
            "unsupported_platform",
            "hm attach local observer requires a Unix platform with herdr-core Unix sockets",
        )
        .into_response(None, format)
    }
}

#[cfg(unix)]
pub(crate) struct AttachIo<'a> {
    pub(crate) stdin_fd: Option<RawFd>,
    pub(crate) tty_fd: Option<RawFd>,
    pub(crate) output: &'a mut dyn Write,
    pub(crate) install_signals: bool,
}

#[cfg(unix)]
pub(crate) fn handle_attach_with_io(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
    io: AttachIo<'_>,
) -> HmResponse {
    let parsed_args = match parse_attach_args(rest, on_device) {
        Ok(args) => args,
        Err(err) => return err.into_response(None, format),
    };
    let target_label = parsed_args.target.raw().to_owned();

    let socket_path = match resolve_local_core_socket(ctx) {
        Ok(path) => path,
        Err(err) => return err.into_response(Some(&target_label), format),
    };

    match run_local_attach(socket_path, ctx, &parsed_args, io) {
        Ok(outcome) => build_success_response(&outcome, format),
        Err(err) => err.into_response(Some(&target_label), format),
    }
}

fn sanitize_for_message(raw: &str) -> String {
    raw.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(128)
        .collect()
}

fn sanitize_socket_from_message(message: &str, socket_path: &Path) -> String {
    let raw = socket_path.to_string_lossy();
    if raw.is_empty() {
        return message.to_owned();
    }
    message.replace(raw.as_ref(), "<herdr-core-socket>")
}

fn is_valid_token(raw: &str, max_len: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max_len
        && !raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '|')
}

fn resolve_local_core_socket(ctx: &HmLocalCoreContext) -> Result<&Path, AttachError> {
    if let Some(error) = ctx.config_error.as_deref() {
        return Err(AttachError::new(
            "config_invalid",
            format!("cannot load local runtime configuration: {error}"),
        )
        .with_next_step(
            "Run 'herdr-mcp doctor' to inspect local configuration and active runtime ownership.",
        ));
    }
    match &ctx.core_config {
        CoreEndpointConfig::Configured(path) => Ok(path.as_path()),
        CoreEndpointConfig::Unconfigured(reason) => {
            Err(AttachError::new("herdr_core_socket_unconfigured", reason).with_next_step(
                "Configure runtime.herdr_core_socket, set HC_SOCKET, or start a local herdr-core session.",
            ))
        }
        CoreEndpointConfig::Disabled => Err(AttachError::new(
            "endpoint_not_registered",
            "local Core endpoint is disabled in this context; no TUI fallback was attempted",
        )),
    }
}

fn parse_attach_args(rest: &[String], on_device: Option<&str>) -> Result<AttachArgs, AttachError> {
    let mut raw_target: Option<String> = None;
    let mut seen_observe = false;
    let mut seen_write = false;
    let mut allow_submit = false;
    let mut allow_interrupt = false;
    let mut expected_generation: Option<String> = None;
    let mut history: Option<u64> = None;
    let mut endpoint_flag: Option<String> = None;
    let mut after_double_dash = false;
    let mut index = 0usize;

    while index < rest.len() {
        let arg = rest[index].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash {
            match arg {
                "--observe" => {
                    if seen_observe {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--observe' flag",
                        )
                        .with_next_step("Pass '--observe' at most once."));
                    }
                    seen_observe = true;
                    index += 1;
                    continue;
                }
                "--write" => {
                    if seen_write {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--write' flag",
                        )
                        .with_next_step("Pass '--write' at most once."));
                    }
                    seen_write = true;
                    index += 1;
                    continue;
                }
                "--allow-submit" => {
                    if allow_submit {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--allow-submit' flag",
                        )
                        .with_next_step("Pass '--allow-submit' at most once."));
                    }
                    allow_submit = true;
                    index += 1;
                    continue;
                }
                "--allow-interrupt" => {
                    if allow_interrupt {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--allow-interrupt' flag",
                        )
                        .with_next_step("Pass '--allow-interrupt' at most once."));
                    }
                    allow_interrupt = true;
                    index += 1;
                    continue;
                }
                "--expected-generation" => {
                    if expected_generation.is_some() {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--expected-generation' flag",
                        )
                        .with_next_step("Pass '--expected-generation <gen>' at most once."));
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "'--expected-generation' requires a non-empty generation token",
                        )
                        .with_next_step(ATTACH_USAGE));
                    };
                    expected_generation = Some(parse_expected_generation_value(val)?);
                    index += 2;
                    continue;
                }
                value if value.starts_with("--expected-generation=") => {
                    if expected_generation.is_some() {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--expected-generation' flag",
                        )
                        .with_next_step("Pass '--expected-generation <gen>' at most once."));
                    }
                    let raw_val = &value["--expected-generation=".len()..];
                    expected_generation = Some(parse_expected_generation_value(raw_val)?);
                    index += 1;
                    continue;
                }
                "--history" => {
                    if history.is_some() {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--history' flag",
                        )
                        .with_next_step("Pass '--history <lines>' at most once."));
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "'--history' requires a non-negative integer line count",
                        )
                        .with_next_step(format!(
                            "Pass '--history 0..={HM_ATTACH_MAX_HISTORY}', e.g. 'hm attach t7 --history 100'."
                        )));
                    };
                    history = Some(parse_history_value(val)?);
                    index += 2;
                    continue;
                }
                value if value.starts_with("--history=") => {
                    if history.is_some() {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--history' flag",
                        )
                        .with_next_step("Pass '--history <lines>' at most once."));
                    }
                    let raw_val = &value["--history=".len()..];
                    history = Some(parse_history_value(raw_val)?);
                    index += 1;
                    continue;
                }
                "--endpoint" => {
                    if endpoint_flag.is_some() {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--endpoint' flag",
                        )
                        .with_next_step("Pass '--endpoint core' at most once."));
                    }
                    let Some(val) = rest.get(index + 1) else {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "'--endpoint' requires an endpoint alias",
                        )
                        .with_next_step("Pass '--endpoint core' for local Herdr Core attach."));
                    };
                    validate_terminal_endpoint_alias(val, "endpoint").map_err(|reason| {
                        AttachError::new(
                            "invalid_target",
                            format!("invalid '--endpoint': {reason}"),
                        )
                    })?;
                    endpoint_flag = Some(val.clone());
                    index += 2;
                    continue;
                }
                value if value.starts_with("--endpoint=") => {
                    if endpoint_flag.is_some() {
                        return Err(AttachError::new(
                            "invalid_argument",
                            "duplicate '--endpoint' flag",
                        )
                        .with_next_step("Pass '--endpoint core' at most once."));
                    }
                    let raw_val = &value["--endpoint=".len()..];
                    validate_terminal_endpoint_alias(raw_val, "endpoint").map_err(|reason| {
                        AttachError::new(
                            "invalid_target",
                            format!("invalid '--endpoint': {reason}"),
                        )
                    })?;
                    endpoint_flag = Some(raw_val.to_owned());
                    index += 1;
                    continue;
                }
                flag if flag.starts_with('-') => {
                    return Err(AttachError::new(
                        "invalid_argument",
                        format!(
                            "unknown option '{}' for 'hm attach'",
                            sanitize_for_message(flag)
                        ),
                    )
                    .with_next_step(ATTACH_USAGE));
                }
                _ => {}
            }
        }
        if raw_target.is_some() {
            return Err(AttachError::new(
                "invalid_argument",
                format!(
                    "unexpected extra argument '{}' for 'hm attach'",
                    sanitize_for_message(arg)
                ),
            )
            .with_next_step(
                "Pass exactly one terminal target, e.g. 'hm attach t7 --history 100'.",
            ));
        }
        raw_target = Some(arg.to_owned());
        index += 1;
    }

    if seen_observe && seen_write {
        return Err(AttachError::new(
            "invalid_argument",
            "cannot combine '--observe' and '--write' on 'hm attach'",
        )
        .with_next_step("Pass either '--observe' (read-only) or '--write' (single writer)."));
    }
    if !seen_write && (allow_submit || allow_interrupt) {
        return Err(AttachError::new(
            "invalid_argument",
            "'--allow-submit' and '--allow-interrupt' require '--write' on 'hm attach'",
        )
        .with_next_step("Pass '--write' to attach as a writer, or omit write authorization flags in observe mode."));
    }

    let Some(raw_target) = raw_target else {
        return Err(AttachError::new(
            "invalid_argument",
            "'hm attach' requires a local Core terminal target",
        )
        .with_next_step("Pass a terminal target such as 'hm attach t7' or 'hm attach core:t7'."));
    };

    let parsed = ParsedTarget::parse(&raw_target, on_device).map_err(|err| {
        AttachError::new("invalid_target", err.message).with_next_step(err.next_step)
    })?;

    if let Some(device) = parsed.resolved_device() {
        return Err(AttachError::new(
            "unsupported",
            format!(
                "cross-device attach to '{}' is not yet implemented in local attach slice; local fallback is forbidden",
                sanitize_for_message(&device.normalized_device)
            ),
        )
        .with_next_step(
            "Attach to a local Herdr Core terminal without '--on' or '<device>/'.",
        ));
    }

    if let Some(ep) = endpoint_flag.as_deref()
        && ep != CORE_BUILTIN_ALIAS
    {
        return Err(AttachError::new(
            "unsupported",
            format!(
                "'hm attach' supports local Herdr Core ('core') only; endpoint '{}' is not supported and no fallback was attempted",
                sanitize_for_message(ep)
            ),
        )
        .with_next_step("Target a local Herdr Core terminal (e.g. 'hm attach core:t7')."));
    }

    let local = parsed.local.as_str();
    let target = if local.starts_with(CORE_REF_PREFIX) {
        let parsed_ref = core_terminal::parse_core_terminal_ref(local).map_err(|err| {
            AttachError::new("invalid_target", err.message)
                .with_next_step("Pass a valid core_ref_v1 from 'hm ls' or 'hm get'.")
        })?;
        if parsed_ref.address.contains('/') {
            return Err(AttachError::new(
                "unsupported",
                "remote Core machine terminal references ('machine/<addr>') are not supported by local 'hm attach'",
            )
            .with_next_step("Attach to a local Core terminal on this device."));
        }
        CoreAttachTarget::Ref {
            raw: local.to_owned(),
            parsed: parsed_ref,
        }
    } else if local.starts_with("core:") {
        let address = core_terminal::parse_core_target(local)
            .map_err(|err| AttachError::new("invalid_target", err.message))?;
        if address.contains('/') {
            return Err(AttachError::new(
                "unsupported",
                "remote Core machine targets ('core:<machine>/<addr>') are not supported by local 'hm attach'",
            )
            .with_next_step("Attach to a local Core terminal such as 'core:t7'."));
        }
        CoreAttachTarget::Address {
            raw: local.to_owned(),
            address,
        }
    } else if local.starts_with("tui:")
        || local.starts_with("tmux:")
        || local.starts_with("rex:")
        || local.starts_with("tui_ref_v1|")
        || local.starts_with("tmux_ref_v1|")
        || local.starts_with("rex_ref_v1|")
        || local.starts_with("herdr_ref_")
    {
        return Err(AttachError::new(
            "unsupported",
            format!(
                "'hm attach' supports local Herdr Core terminals only; target '{}' cannot be attached and no fallback was attempted",
                sanitize_for_message(local)
            ),
        )
        .with_next_step("Use 'hm read <target>' for non-Core terminals, or target a local Core terminal like 'core:t7'."));
    } else {
        CoreAttachTarget::Address {
            raw: local.to_owned(),
            address: local.to_owned(),
        }
    };

    Ok(AttachArgs {
        target,
        write: seen_write,
        allow_submit,
        allow_interrupt,
        expected_generation,
        history: history.unwrap_or(HM_ATTACH_DEFAULT_HISTORY),
    })
}

fn parse_expected_generation_value(raw: &str) -> Result<String, AttachError> {
    let trimmed = raw.trim();
    if !is_valid_token(trimmed, 256) {
        return Err(AttachError::new(
            "invalid_argument",
            format!(
                "invalid '--expected-generation' value '{}': expected non-empty token up to 256 bytes without whitespace or control characters",
                sanitize_for_message(raw)
            ),
        )
        .with_next_step("Pass an endpoint_generation or object_generation returned by 'hm get'."));
    }
    Ok(trimmed.to_owned())
}

fn parse_history_value(raw: &str) -> Result<u64, AttachError> {
    let parsed = raw.parse::<u64>().map_err(|_| {
        AttachError::new(
            "invalid_argument",
            format!(
                "invalid '--history' value '{}': expected integer 0..={HM_ATTACH_MAX_HISTORY}",
                sanitize_for_message(raw)
            ),
        )
        .with_next_step(format!(
            "Pass a bounded scrollback line count in 0..={HM_ATTACH_MAX_HISTORY}."
        ))
    })?;
    if parsed > HM_ATTACH_MAX_HISTORY {
        return Err(AttachError::new(
            "invalid_argument",
            format!(
                "'--history' value {parsed} exceeds maximum allowed {HM_ATTACH_MAX_HISTORY} lines"
            ),
        )
        .with_next_step(format!(
            "Pass '--history' with at most {HM_ATTACH_MAX_HISTORY} lines."
        )));
    }
    Ok(parsed)
}

fn parse_terminal_facts(raw: &Value) -> Result<TerminalFacts, AttachError> {
    let address = raw
        .get("address")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AttachError::new(
                "invalid_runtime_response",
                "herdr-core terminal object missing non-empty 'address'",
            )
        })?
        .to_owned();
    let state = raw
        .get("state")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AttachError::new(
                "invalid_runtime_response",
                "herdr-core terminal object missing 'state'",
            )
        })?
        .to_owned();
    let created_ms = raw
        .get("created_ms")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            AttachError::new(
                "invalid_runtime_response",
                "herdr-core terminal object missing integer 'created_ms'",
            )
        })?;
    let cols_u64 = raw.get("cols").and_then(Value::as_u64).ok_or_else(|| {
        AttachError::new(
            "invalid_runtime_response",
            "herdr-core terminal object missing integer 'cols'",
        )
    })?;
    let rows_u64 = raw.get("rows").and_then(Value::as_u64).ok_or_else(|| {
        AttachError::new(
            "invalid_runtime_response",
            "herdr-core terminal object missing integer 'rows'",
        )
    })?;
    let cols = u16::try_from(cols_u64).map_err(|_| {
        AttachError::new(
            "invalid_runtime_response",
            format!("herdr-core terminal cols {cols_u64} out of uint16 range"),
        )
    })?;
    let rows = u16::try_from(rows_u64).map_err(|_| {
        AttachError::new(
            "invalid_runtime_response",
            format!("herdr-core terminal rows {rows_u64} out of uint16 range"),
        )
    })?;
    let screen = raw
        .get("screen")
        .and_then(Value::as_str)
        .unwrap_or("exact")
        .to_owned();
    let reason = raw.get("reason").and_then(Value::as_str).map(str::to_owned);
    Ok(TerminalFacts {
        address,
        state,
        created_ms,
        cols,
        rows,
        screen,
        reason,
    })
}

fn validate_live_and_ref(
    facts: &TerminalFacts,
    target: &CoreAttachTarget,
    endpoint_identity: &str,
    endpoint_generation: &str,
    write_mode: bool,
    expected_generation: Option<&str>,
) -> Result<(), AttachError> {
    let observed_obj_gen = format!("{endpoint_identity}:{}:{}", facts.address, facts.created_ms);
    if let Some(expected) = target.parsed_ref() {
        if expected.endpoint_identity != endpoint_identity {
            return Err(AttachError::new(
                "stale_generation",
                format!(
                    "core_ref_v1 endpoint identity '{}' does not match local Core '{}'",
                    sanitize_for_message(&expected.endpoint_identity),
                    sanitize_for_message(endpoint_identity)
                ),
            )
            .with_identity(
                Some(endpoint_identity.to_owned()),
                Some(endpoint_generation.to_owned()),
                Some(observed_obj_gen),
            )
            .with_next_step(
                "Re-fetch the current terminal reference via 'hm ls' or 'hm get' before attaching.",
            ));
        }
        if write_mode && expected.endpoint_generation != endpoint_generation {
            return Err(AttachError::new(
                "stale_generation",
                "core_ref_v1 endpoint_generation is stale after Core restart; refusing write attach",
            )
            .with_identity(
                Some(endpoint_identity.to_owned()),
                Some(endpoint_generation.to_owned()),
                Some(observed_obj_gen),
            )
            .with_next_step(
                "Re-fetch the current terminal reference via 'hm ls' or 'hm get' before attaching with '--write'.",
            ));
        }
        if expected.address != facts.address || expected.created_ms != facts.created_ms {
            return Err(AttachError::new(
                "stale_generation",
                format!(
                    "terminal '{}' was replaced or does not match expected created_ms ({} != {})",
                    sanitize_for_message(&expected.address),
                    facts.created_ms,
                    expected.created_ms
                ),
            )
            .with_identity(
                Some(endpoint_identity.to_owned()),
                Some(endpoint_generation.to_owned()),
                Some(observed_obj_gen),
            )
            .with_next_step(
                "Re-fetch the current terminal identity via 'hm ls' or 'hm get' before attaching.",
            ));
        }
    }
    if let Some(expected) = expected_generation
        && expected != endpoint_generation
        && expected != observed_obj_gen
    {
        return Err(AttachError::new(
            "stale_generation",
            "expected_generation does not match current core endpoint or object generation",
        )
        .with_identity(
            Some(endpoint_identity.to_owned()),
            Some(endpoint_generation.to_owned()),
            Some(observed_obj_gen),
        )
        .with_next_step("Re-fetch the current generation via 'hm get' before attaching."));
    }
    if facts.state != "live" {
        let detail = facts
            .reason
            .as_deref()
            .map(|r| format!(" (reason: {})", sanitize_for_message(r)))
            .unwrap_or_default();
        return Err(AttachError::new(
            "finished",
            format!(
                "cannot attach to terminal '{}': terminal is '{}'{} and no longer live",
                sanitize_for_message(&facts.address),
                sanitize_for_message(&facts.state),
                detail
            ),
        )
        .with_identity(
            Some(endpoint_identity.to_owned()),
            Some(endpoint_generation.to_owned()),
            Some(observed_obj_gen),
        )
        .with_next_step(format!(
            "Use 'hm read core:{}' to inspect output of a finished terminal, or 'hm ls' to list live terminals.",
            sanitize_for_message(&facts.address)
        )));
    }
    Ok(())
}

fn build_success_response(outcome: &AttachSessionOutcome, format: OutputFormat) -> HmResponse {
    let canonical = format!("core:{}", outcome.address);
    let notice = if outcome.write_mode {
        format!(
            "[hm attach: detached from {canonical} (writer, transport=local_core, object_generation={}, screen={}, output_continuity=not_guaranteed, lease_released={}, input_replayed=false, reason={}, terminal_killed=false)]",
            outcome.object_generation,
            outcome.screen,
            outcome.lease_released,
            outcome.detach_reason
        )
    } else {
        format!(
            "[hm attach: detached from {canonical} (observe-only, transport=local_core, object_generation={}, screen={}, output_continuity=not_guaranteed, reason={}, terminal_killed=false)]",
            outcome.object_generation, outcome.screen, outcome.detach_reason
        )
    };
    let mode_str = if outcome.write_mode {
        "write"
    } else {
        "observe"
    };
    let mut data = serde_json::Map::new();
    data.insert("target".to_owned(), json!(canonical));
    data.insert("address".to_owned(), json!(outcome.address));
    data.insert("terminal_ref".to_owned(), json!(outcome.terminal_ref));
    data.insert("mode".to_owned(), json!(mode_str));
    data.insert("observe".to_owned(), json!(!outcome.write_mode));
    data.insert("write".to_owned(), json!(outcome.write_mode));
    data.insert("allow_submit".to_owned(), json!(outcome.allow_submit));
    data.insert("allow_interrupt".to_owned(), json!(outcome.allow_interrupt));
    data.insert("stream_id".to_owned(), json!(outcome.stream_id));
    data.insert(
        "creation_receipt_op_id".to_owned(),
        json!(outcome.creation_receipt_op_id),
    );
    data.insert("lease_released".to_owned(), json!(outcome.lease_released));
    data.insert("transport".to_owned(), json!("local_core"));
    data.insert("channel".to_owned(), json!(outcome.channel));
    data.insert(
        "endpoint_identity".to_owned(),
        json!(outcome.endpoint_identity),
    );
    data.insert(
        "endpoint_generation".to_owned(),
        json!(outcome.endpoint_generation),
    );
    data.insert(
        "endpoint_generation_changed".to_owned(),
        json!(outcome.endpoint_generation_changed),
    );
    data.insert(
        "previous_endpoint_generation".to_owned(),
        json!(outcome.previous_endpoint_generation),
    );
    data.insert(
        "object_generation".to_owned(),
        json!(outcome.object_generation),
    );
    data.insert(
        "history_requested".to_owned(),
        json!(outcome.history_requested),
    );
    data.insert("remote_cols".to_owned(), json!(outcome.remote_cols));
    data.insert("remote_rows".to_owned(), json!(outcome.remote_rows));
    data.insert("local_cols".to_owned(), json!(outcome.local_cols));
    data.insert("local_rows".to_owned(), json!(outcome.local_rows));
    data.insert(
        "resize_notifications".to_owned(),
        json!(outcome.resize_notifications),
    );
    data.insert("resize_events".to_owned(), json!(outcome.resize_events));
    data.insert(
        "local_resize_events".to_owned(),
        json!(outcome.local_resize_events),
    );
    data.insert(
        "writer_resize_frames".to_owned(),
        json!(outcome.writer_resize_frames),
    );
    data.insert("facts_events".to_owned(), json!(outcome.facts_events));
    data.insert("output_frames".to_owned(), json!(outcome.output_frames));
    data.insert("output_bytes".to_owned(), json!(outcome.output_bytes));
    data.insert("input_frames".to_owned(), json!(outcome.input_frames));
    data.insert("input_bytes".to_owned(), json!(outcome.input_bytes));
    data.insert("input_replayed".to_owned(), json!(false));
    data.insert("screen".to_owned(), json!(outcome.screen));
    data.insert("output_continuity".to_owned(), json!("not_guaranteed"));
    data.insert("detach_reason".to_owned(), json!(outcome.detach_reason));
    data.insert("terminal_killed".to_owned(), json!(false));

    let raw = json!({
        "ok": true,
        "runtime": "core",
        "endpoint_identity": outcome.endpoint_identity,
        "endpoint_generation": outcome.endpoint_generation,
        "object_generation": outcome.object_generation,
        "message": notice,
        "data": Value::Object(data),
    });
    let mut response = project_tool_response("attach", Some(&canonical), raw, format);
    if format == OutputFormat::Text {
        // Raw PTY bytes were already streamed directly to stdout; place the
        // detach notice on stderr so piped or interactive stdout stays clean.
        response.stdout.clear();
        response.stderr = format!("\n{notice}\n");
    }
    response
}

#[cfg(unix)]
struct FramedCoreSession {
    stream: UnixStream,
    socket_path: std::path::PathBuf,
    endpoint_identity: String,
    endpoint_generation: String,
    methods: HashSet<String>,
    next_id: u64,
    decoder: FrameDecoder,
}

#[cfg(unix)]
impl FramedCoreSession {
    fn connect(socket_path: &Path, timeout: Duration) -> Result<Self, AttachError> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let metadata = std::fs::symlink_metadata(socket_path).map_err(|error| {
            AttachError::new(
                "herdr_core_unreachable",
                sanitize_socket_from_message(
                    &format!("cannot stat herdr-core socket: {error}"),
                    socket_path,
                ),
            )
        })?;
        if !metadata.file_type().is_socket() {
            return Err(AttachError::new(
                "herdr_core_unreachable",
                "configured herdr-core path is not a Unix domain socket",
            ));
        }
        let dev = metadata.dev();
        let ino = metadata.ino();

        let stream = UnixStream::connect(socket_path).map_err(|error| {
            AttachError::new(
                "herdr_core_unreachable",
                sanitize_socket_from_message(
                    &format!("cannot connect to herdr-core socket: {error}"),
                    socket_path,
                ),
            )
        })?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        verify_unix_peer_uid(&stream)?;
        let peer_pid = read_unix_peer_pid(&stream)?;

        let hello_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "generation": HERDR_CORE_PROTOCOL_GENERATION,
                "calls_you": null,
                "framed": true,
                "core": {
                    "id": "herdr-mcp",
                    "name": "herdr-mcp"
                }
            }
        });
        let mut line = serde_json::to_vec(&hello_req).map_err(|error| {
            AttachError::new(
                "internal_error",
                format!("failed to serialize herdr-core hello: {error}"),
            )
        })?;
        line.push(b'\n');

        let mut writer = &stream;
        writer.write_all(&line).map_err(|error| {
            AttachError::new(
                "herdr_core_transport_error",
                sanitize_socket_from_message(
                    &format!("failed to send framed hello to herdr-core: {error}"),
                    socket_path,
                ),
            )
        })?;
        writer.flush().map_err(|error| {
            AttachError::new(
                "herdr_core_transport_error",
                sanitize_socket_from_message(
                    &format!("failed to flush framed hello to herdr-core: {error}"),
                    socket_path,
                ),
            )
        })?;

        let mut reader = BufReader::new(&stream);
        let mut raw_line = Vec::new();
        let bytes = read_bounded_line(&mut reader, &mut raw_line, MAX_HELLO_LINE_BYTES).map_err(
            |error| {
                let code = if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.kind() == std::io::ErrorKind::TimedOut
                {
                    "core_timeout"
                } else {
                    "herdr_core_transport_error"
                };
                AttachError::new(
                    code,
                    sanitize_socket_from_message(
                        &format!("failed to read herdr-core hello reply: {error}"),
                        socket_path,
                    ),
                )
            },
        )?;
        if bytes == 0 {
            return Err(AttachError::new(
                "herdr_core_eof",
                "herdr-core closed connection during framed hello handshake",
            ));
        }

        // Preserve any framed bytes the peer may have pipelined right after the hello newline.
        let leftover = reader.buffer().to_vec();
        let mut decoder = FrameDecoder::default();
        if !leftover.is_empty() {
            decoder.push(&leftover);
        }

        let hello_text = std::str::from_utf8(&raw_line).map_err(|_| {
            AttachError::new(
                "invalid_runtime_response",
                "herdr-core returned non-UTF-8 hello response",
            )
        })?;
        let envelope: Value = serde_json::from_str(hello_text.trim()).map_err(|error| {
            AttachError::new(
                "invalid_runtime_response",
                format!("herdr-core returned malformed hello JSON: {error}"),
            )
        })?;
        if let Some(error) = envelope.get("error") {
            return Err(map_core_rpc_error(error, socket_path, None, None));
        }
        let result = envelope.get("result").ok_or_else(|| {
            AttachError::new(
                "invalid_runtime_response",
                "herdr-core hello response missing 'result'",
            )
        })?;

        let gen_u64 = result
            .get("generation")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                AttachError::new(
                    "invalid_runtime_response",
                    "herdr-core hello missing integer generation",
                )
            })?;
        let generation = u32::try_from(gen_u64).map_err(|_| {
            AttachError::new(
                "unsupported_generation",
                format!("herdr-core protocol generation {gen_u64} out of range"),
            )
        })?;
        if generation != HERDR_CORE_PROTOCOL_GENERATION {
            return Err(AttachError::new(
                "unsupported_generation",
                format!(
                    "herdr-core reported protocol generation {generation}, expected {HERDR_CORE_PROTOCOL_GENERATION}"
                ),
            ));
        }

        let framed = result
            .get("framed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !framed {
            return Err(AttachError::new(
                "herdr_core_framed_unsupported",
                "herdr-core did not switch the connection to framed mode; refusing to send binary attach frames",
            ));
        }

        let core_id = result
            .pointer("/core/id")
            .and_then(Value::as_str)
            .filter(|id| is_valid_token(id, 128))
            .ok_or_else(|| {
                AttachError::new(
                    "invalid_runtime_response",
                    "herdr-core hello missing valid core.id",
                )
            })?
            .to_owned();

        let methods_arr = result
            .get("methods")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                AttachError::new(
                    "invalid_runtime_response",
                    "herdr-core hello missing methods array",
                )
            })?;
        let mut methods = HashSet::with_capacity(methods_arr.len());
        for item in methods_arr {
            if let Some(name) = item.as_str() {
                methods.insert(name.to_owned());
            }
        }
        if !methods.contains("terminal.attach") {
            return Err(AttachError::new(
                "runtime_capability_unsupported",
                "herdr-core hello.methods did not advertise 'terminal.attach'",
            ));
        }

        let endpoint_generation = format!("unix:{peer_pid}:{dev}:{ino}:{core_id}");
        Ok(Self {
            stream,
            socket_path: socket_path.to_path_buf(),
            endpoint_identity: core_id,
            endpoint_generation,
            methods,
            next_id: 2,
            decoder,
        })
    }

    fn framed_rpc_call(&mut self, method: &str, params: Value) -> Result<Value, AttachError> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let body = serde_json::to_vec(&request).map_err(|error| {
            AttachError::new(
                "internal_error",
                format!("failed to serialize framed RPC '{method}': {error}"),
            )
        })?;
        let frame = encode_frame(CONTROL_CHANNEL, FRAME_KIND_DATA, &body)
            .map_err(|msg| AttachError::new("internal_error", msg))?;
        self.stream.write_all(&frame).map_err(|error| {
            AttachError::new(
                "herdr_core_transport_error",
                sanitize_socket_from_message(
                    &format!("failed to send framed '{method}' to herdr-core: {error}"),
                    &self.socket_path,
                ),
            )
        })?;
        self.stream.flush().map_err(|error| {
            AttachError::new(
                "herdr_core_transport_error",
                sanitize_socket_from_message(
                    &format!("failed to flush framed '{method}' to herdr-core: {error}"),
                    &self.socket_path,
                ),
            )
        })?;

        let mut buf = [0u8; 8192];
        loop {
            while let Some(frame) = self.decoder.next_frame()? {
                if frame.channel != CONTROL_CHANNEL || frame.kind != FRAME_KIND_DATA {
                    continue;
                }
                let text = std::str::from_utf8(&frame.payload).map_err(|_| {
                    AttachError::new(
                        "invalid_runtime_response",
                        format!("herdr-core returned non-UTF-8 framed JSON-RPC for '{method}'"),
                    )
                })?;
                let envelope: Value = serde_json::from_str(text.trim()).map_err(|error| {
                    AttachError::new(
                        "invalid_runtime_response",
                        format!("herdr-core returned malformed JSON for '{method}': {error}"),
                    )
                })?;
                if envelope.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                if let Some(error) = envelope.get("error") {
                    return Err(map_core_rpc_error(
                        error,
                        &self.socket_path,
                        Some(self.endpoint_identity.clone()),
                        Some(self.endpoint_generation.clone()),
                    ));
                }
                return envelope.get("result").cloned().ok_or_else(|| {
                    AttachError::new(
                        "invalid_runtime_response",
                        format!("herdr-core framed response for '{method}' missing 'result'"),
                    )
                });
            }

            let read = match self.stream.read(&mut buf) {
                Ok(n) => n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let code = if error.kind() == std::io::ErrorKind::WouldBlock
                        || error.kind() == std::io::ErrorKind::TimedOut
                    {
                        "core_timeout"
                    } else {
                        "herdr_core_transport_error"
                    };
                    return Err(AttachError::new(
                        code,
                        sanitize_socket_from_message(
                            &format!("failed to read framed '{method}' reply: {error}"),
                            &self.socket_path,
                        ),
                    ));
                }
            };
            if read == 0 {
                return Err(AttachError::new(
                    "herdr_core_eof",
                    format!("herdr-core closed connection while awaiting '{method}' response"),
                ));
            }
            self.decoder.push(&buf[..read]);
        }
    }

    fn send_frame_nonblocking(
        &mut self,
        channel: u32,
        kind: u8,
        payload: &[u8],
    ) -> Result<(), AttachError> {
        let encoded = encode_frame(channel, kind, payload)
            .map_err(|msg| AttachError::new("internal_error", msg))?;
        write_all_nonblocking(&mut self.stream, &encoded, ATTACH_WRITE_TIMEOUT).map_err(|error| {
            AttachError::new(
                "stream_interrupted",
                sanitize_socket_from_message(
                    &format!("failed to write attach control frame: {error}"),
                    &self.socket_path,
                ),
            )
        })
    }

    fn send_close_best_effort(&mut self, channel: u32) {
        let _ = self.send_frame_nonblocking(channel, FRAME_KIND_CLOSE, &[]);
    }
}

#[cfg(unix)]
fn map_core_rpc_error(
    error: &Value,
    socket_path: &Path,
    endpoint_identity: Option<String>,
    endpoint_generation: Option<String>,
) -> AttachError {
    let kind = error.pointer("/data/kind").and_then(Value::as_str);
    let message = sanitize_socket_from_message(
        error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("herdr-core RPC returned error"),
        socket_path,
    );
    // Preserve documented Core attach error kinds verbatim (docs/design/hm-attach.md §7).
    let code = match kind {
        Some(
            k @ ("not_found"
            | "machine_unknown"
            | "finished"
            | "unavailable"
            | "needs_framed"
            | "unsupported_generation"
            | "invalid_params"),
        ) => k.to_owned(),
        Some(other) => format!("herdr_core_{other}"),
        None => "herdr_core_rpc_error".to_owned(),
    };
    let next_step = match code.as_str() {
        "finished" => Some(
            "Use 'hm read <target>' to inspect output of a finished terminal, or 'hm ls' to list live terminals."
                .to_owned(),
        ),
        "not_found" => Some("Run 'hm ls --all' to list available local terminals.".to_owned()),
        "needs_framed" => {
            Some("Verify herdr-core supports framed protocol generation 1.".to_owned())
        }
        _ => None,
    };
    let mut err =
        AttachError::new(code, message).with_identity(endpoint_identity, endpoint_generation, None);
    if let Some(step) = next_step {
        err = err.with_next_step(step);
    }
    err
}

#[cfg(unix)]
fn write_all_nonblocking(
    stream: &mut UnixStream,
    data: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    let mut offset = 0usize;
    while offset < data.len() {
        match stream.write(&data[offset..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "socket write returned 0 bytes",
                ));
            }
            Ok(n) => offset += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out writing attach frame",
                    ));
                }
                let remaining_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, i32::MAX as u128) as i32;
                let mut pfd = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: `pfd` points to a valid single `pollfd` struct for the duration of the syscall.
                let rc = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
                if rc < 0 {
                    let os_err = std::io::Error::last_os_error();
                    if os_err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(os_err);
                }
                if rc == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out polling attach socket for write readiness",
                    ));
                }
                if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "attach socket closed while writing frame",
                    ));
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline_pos = available.iter().position(|b| *b == b'\n');
        let take = newline_pos.map_or(available.len(), |idx| idx + 1);
        if total + take > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "herdr-core hello line exceeded size limit",
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if newline_pos.is_some() {
            return Ok(total);
        }
    }
}

#[cfg(unix)]
fn verify_unix_peer_uid(stream: &UnixStream) -> Result<(), AttachError> {
    let fd = stream.as_raw_fd();
    // SAFETY: `geteuid` has no preconditions and always succeeds.
    let current_uid = unsafe { libc::geteuid() };

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let peer_uid = {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        // SAFETY: `fd` is an open connected Unix socket; `uid` and `gid` are valid out-pointers.
        let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if rc != 0 {
            return Err(AttachError::new(
                "herdr_core_peer_uid_unverified",
                "cannot verify herdr-core peer UID",
            ));
        }
        uid
    };

    #[cfg(target_os = "linux")]
    let peer_uid = {
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `fd` is an open Unix socket and `cred`/`len` point to writable storage.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc != 0 || (len as usize) < std::mem::size_of::<libc::ucred>() {
            return Err(AttachError::new(
                "herdr_core_peer_uid_unverified",
                "cannot verify herdr-core peer UID",
            ));
        }
        // SAFETY: `getsockopt(SO_PEERCRED)` succeeded and initialized `cred`.
        unsafe { cred.assume_init() }.uid
    };

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    return Err(AttachError::new(
        "herdr_core_peer_uid_unverified",
        "peer UID verification unsupported on this platform",
    ));

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
    {
        if peer_uid != current_uid {
            return Err(AttachError::new(
                "herdr_core_peer_uid_mismatch",
                format!(
                    "herdr-core peer effective uid {peer_uid} does not match current uid {current_uid}"
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn read_unix_peer_pid(stream: &UnixStream) -> Result<i32, AttachError> {
    let fd = stream.as_raw_fd();

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: `fd` is an open connected Unix socket; `pid` and `len` are valid out-pointers.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc != 0 || pid <= 0 {
            return Err(AttachError::new(
                "herdr_core_peer_pid_unverified",
                "cannot verify herdr-core peer PID",
            ));
        }
        Ok(pid)
    }

    #[cfg(target_os = "linux")]
    {
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `fd` is an open Unix socket and `cred`/`len` point to writable storage.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc != 0 || (len as usize) < std::mem::size_of::<libc::ucred>() {
            return Err(AttachError::new(
                "herdr_core_peer_pid_unverified",
                "cannot verify herdr-core peer PID",
            ));
        }
        // SAFETY: `getsockopt(SO_PEERCRED)` succeeded and initialized `cred`.
        let pid = unsafe { cred.assume_init() }.pid;
        if pid <= 0 {
            return Err(AttachError::new(
                "herdr_core_peer_pid_unverified",
                "herdr-core peer PID was non-positive",
            ));
        }
        Ok(pid)
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    Err(AttachError::new(
        "herdr_core_peer_pid_unverified",
        "peer PID verification unsupported on this platform",
    ))
}

#[cfg(unix)]
fn query_tty_size(fd: Option<RawFd>) -> (u16, u16) {
    let Some(fd) = fd else {
        return (DEFAULT_TERM_COLS, DEFAULT_TERM_ROWS);
    };
    // SAFETY: `isatty` is safe on any fd.
    if unsafe { libc::isatty(fd) } == 0 {
        return (DEFAULT_TERM_COLS, DEFAULT_TERM_ROWS);
    }
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `TIOCGWINSZ` writes into `ws` when `fd` is a valid TTY.
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_col, ws.ws_row)
    } else {
        (DEFAULT_TERM_COLS, DEFAULT_TERM_ROWS)
    }
}

/// RAII raw TTY guard that unconditionally restores the original `termios` on
/// normal detach, EOF, signal-driven exit, error return, and panic unwinding.
#[cfg(unix)]
pub(crate) struct RawTtyGuard {
    fd: RawFd,
    saved: libc::termios,
    restored: bool,
}

#[cfg(unix)]
impl RawTtyGuard {
    pub(crate) fn enter(fd: RawFd) -> Result<Option<Self>, String> {
        // SAFETY: `isatty` is safe for any file descriptor.
        if unsafe { libc::isatty(fd) } == 0 {
            return Ok(None);
        }
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is confirmed to be a TTY; `saved` is valid writable storage.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(format!(
                "tcgetattr failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut raw = saved;
        // SAFETY: `raw` is an initialized `termios` struct.
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: `fd` is a TTY and `raw` is a valid `termios` struct.
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(format!(
                "tcsetattr(raw) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Some(Self {
            fd,
            saved,
            restored: false,
        }))
    }

    pub(crate) fn restore(&mut self) {
        if self.restored {
            return;
        }
        // SAFETY: `self.saved` was captured from `tcgetattr(self.fd)` when entering raw mode.
        let _ = unsafe { libc::tcsetattr(self.fd, libc::TCSAFLUSH, &self.saved) };
        self.restored = true;
    }
}

#[cfg(unix)]
impl Drop for RawTtyGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(unix)]
static SIGNAL_INSTALL_LOCK: Mutex<()> = Mutex::new(());
#[cfg(unix)]
static SIGNAL_WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);
#[cfg(unix)]
static SIGNAL_TERM_CODE: AtomicU8 = AtomicU8::new(0);
#[cfg(unix)]
static SIGNAL_WINCH_SEEN: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
const SIG_CODE_INT: u8 = 1;
#[cfg(unix)]
const SIG_CODE_TERM: u8 = 2;
#[cfg(unix)]
const SIG_CODE_HUP: u8 = 3;
#[cfg(unix)]
const SIG_CODE_QUIT: u8 = 4;

#[cfg(unix)]
extern "C" fn attach_signal_handler(sig: libc::c_int) {
    // Async-signal-safe only: atomic stores + non-blocking 1-byte write to self-pipe.
    let byte = match sig {
        libc::SIGINT => {
            SIGNAL_TERM_CODE.store(SIG_CODE_INT, Ordering::SeqCst);
            b'I'
        }
        libc::SIGTERM => {
            SIGNAL_TERM_CODE.store(SIG_CODE_TERM, Ordering::SeqCst);
            b'T'
        }
        libc::SIGHUP => {
            SIGNAL_TERM_CODE.store(SIG_CODE_HUP, Ordering::SeqCst);
            b'H'
        }
        libc::SIGQUIT => {
            SIGNAL_TERM_CODE.store(SIG_CODE_QUIT, Ordering::SeqCst);
            b'Q'
        }
        libc::SIGWINCH => {
            SIGNAL_WINCH_SEEN.store(true, Ordering::SeqCst);
            b'W'
        }
        _ => b'?',
    };
    let fd = SIGNAL_WAKE_WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let buf = [byte];
        // SAFETY: `write` is async-signal-safe; non-blocking pipe write of 1 byte cannot block.
        let _ = unsafe { libc::write(fd, buf.as_ptr().cast(), 1) };
    }
}

#[cfg(unix)]
struct SignalGuard {
    _lock: MutexGuard<'static, ()>,
    read_fd: RawFd,
    write_fd: RawFd,
    prev_actions: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
impl SignalGuard {
    fn install() -> Result<Self, String> {
        let lock = SIGNAL_INSTALL_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(format!(
                "pipe failed for signal handler: {}",
                std::io::Error::last_os_error()
            ));
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);
        for fd in [read_fd, write_fd] {
            // SAFETY: setting `FD_CLOEXEC` and `O_NONBLOCK` on our freshly created pipe fds.
            unsafe {
                let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
        }

        SIGNAL_TERM_CODE.store(0, Ordering::SeqCst);
        SIGNAL_WINCH_SEEN.store(false, Ordering::SeqCst);
        SIGNAL_WAKE_WRITE_FD.store(write_fd, Ordering::SeqCst);

        let signals = [
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGWINCH,
        ];
        let mut prev_actions = Vec::with_capacity(signals.len());
        let mut new_action: libc::sigaction = unsafe { std::mem::zeroed() };
        new_action.sa_sigaction = attach_signal_handler as *const () as usize;
        new_action.sa_flags = 0;
        // SAFETY: `sigemptyset` initializes `sa_mask`.
        unsafe { libc::sigemptyset(&mut new_action.sa_mask) };

        for sig in signals {
            let mut prev: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: installing our async-signal-safe handler and saving previous disposition.
            if unsafe { libc::sigaction(sig, &new_action, &mut prev) } != 0 {
                // Roll back already-installed handlers before returning error.
                for (installed_sig, old_act) in prev_actions {
                    let _ =
                        unsafe { libc::sigaction(installed_sig, &old_act, std::ptr::null_mut()) };
                }
                SIGNAL_WAKE_WRITE_FD.store(-1, Ordering::SeqCst);
                unsafe {
                    let _ = libc::close(read_fd);
                    let _ = libc::close(write_fd);
                }
                return Err(format!(
                    "sigaction({sig}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            prev_actions.push((sig, prev));
        }

        Ok(Self {
            _lock: lock,
            read_fd,
            write_fd,
            prev_actions,
        })
    }

    fn wake_fd(&self) -> RawFd {
        self.read_fd
    }

    fn drain_wake_pipe(&self) {
        let mut scratch = [0u8; 64];
        loop {
            // SAFETY: `self.read_fd` is our non-blocking pipe read end.
            let n = unsafe { libc::read(self.read_fd, scratch.as_mut_ptr().cast(), scratch.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    fn take_winch(&self) -> bool {
        SIGNAL_WINCH_SEEN.swap(false, Ordering::SeqCst)
    }

    fn take_term_reason(&self) -> Option<&'static str> {
        match SIGNAL_TERM_CODE.swap(0, Ordering::SeqCst) {
            SIG_CODE_INT => Some("signal_sigint"),
            SIG_CODE_TERM => Some("signal_sigterm"),
            SIG_CODE_HUP => Some("signal_sighup"),
            SIG_CODE_QUIT => Some("signal_sigquit"),
            _ => None,
        }
    }
}

#[cfg(unix)]
impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (sig, prev) in &self.prev_actions {
            // SAFETY: restoring previously saved `sigaction` dispositions.
            let _ = unsafe { libc::sigaction(*sig, prev, std::ptr::null_mut()) };
        }
        SIGNAL_WAKE_WRITE_FD.store(-1, Ordering::SeqCst);
        SIGNAL_TERM_CODE.store(0, Ordering::SeqCst);
        SIGNAL_WINCH_SEEN.store(false, Ordering::SeqCst);
        // SAFETY: closing the self-pipe fds owned by this guard.
        unsafe {
            let _ = libc::close(self.read_fd);
            let _ = libc::close(self.write_fd);
        }
    }
}

#[cfg(unix)]
fn now_epoch_ms_i64() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

#[cfg(unix)]
fn generate_attach_stream_id() -> Result<String, AttachError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| {
        AttachError::new(
            "internal_error",
            format!("cannot generate attach writer stream id: {error}"),
        )
    })?;
    let mut out = String::with_capacity(4 + 32);
    out.push_str("att_");
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

#[cfg(unix)]
fn check_writer_readonly() -> Result<(), AttachError> {
    mutation::check_global("herdr_mcp.terminal.attach").map_err(|refusal| {
        let message = refusal
            .get("hint")
            .and_then(Value::as_str)
            .unwrap_or("HERDR_MCP_READONLY=1 — all mutating operations are disabled");
        AttachError::new("readonly_mode", message).with_next_step(
            "Unset HERDR_MCP_READONLY (or set it to 0) to use '--write', or re-run with '--observe'.",
        )
    })
}

/// RAII single-writer lease backed by `StateStore::reserve_operation`.
///
/// Enforces at most one active writer per `(core_id, address, created_ms)` across
/// processes and threads with zero queueing and zero takeover (`attach_writer_busy`).
/// Automatically released on `ctrl+\`, EOF, signal, error, disconnect, and panic unwind.
#[cfg(unix)]
struct WriterLeaseGuard {
    store: StateStore,
    object_generation: String,
    endpoint_generation: String,
    stream_id: String,
    op_id: String,
    creation_receipt_op_id: String,
    started_at_ms: i64,
    last_db_refresh: Instant,
    idle_timeout: Duration,
    released: bool,
}

#[cfg(unix)]
impl WriterLeaseGuard {
    fn acquire(
        mut store: StateStore,
        endpoint_identity: &str,
        endpoint_generation: &str,
        object_generation: &str,
        address: &str,
        creation_receipt_op_id: &str,
        idle_timeout: Duration,
    ) -> Result<Self, AttachError> {
        let stream_id = generate_attach_stream_id()?;
        let op_id = format!("attach_writer_lease:{stream_id}");
        let now_ms = now_epoch_ms_i64();
        let ttl_ms = i64::try_from(idle_timeout.as_millis()).unwrap_or(300_000);
        let idle_deadline_ms = now_ms.saturating_add(ttl_ms);

        match store.reserve_operation(
            ATTACH_WRITER_LEASE_KIND,
            object_generation,
            &stream_id,
            &op_id,
            now_ms,
            Some(idle_deadline_ms),
        ) {
            Ok(OperationReservation::Reserved) => {
                let metadata = Self::metadata_json(
                    &stream_id,
                    object_generation,
                    endpoint_generation,
                    creation_receipt_op_id,
                    now_ms,
                    idle_deadline_ms,
                );
                if let Err(error) = store.put_operation_ledger(OperationLedgerInput {
                    op_id: &op_id,
                    kind: ATTACH_WRITER_LEASE_KIND,
                    idempotency_key: Some(object_generation),
                    request_hash: Some(&stream_id),
                    phase: "reserved",
                    state: "pending",
                    result_json: &metadata,
                    now_ms,
                    expires_at: Some(idle_deadline_ms),
                }) {
                    let _ = store.release_operation_reservation(
                        ATTACH_WRITER_LEASE_KIND,
                        object_generation,
                        &stream_id,
                        &op_id,
                    );
                    return Err(AttachError::new(
                        "state_store_unavailable",
                        format!("cannot persist attach writer lease metadata: {error}"),
                    )
                    .with_identity(
                        Some(endpoint_identity.to_owned()),
                        Some(endpoint_generation.to_owned()),
                        Some(object_generation.to_owned()),
                    ));
                }
                Ok(Self {
                    store,
                    object_generation: object_generation.to_owned(),
                    endpoint_generation: endpoint_generation.to_owned(),
                    stream_id,
                    op_id,
                    creation_receipt_op_id: creation_receipt_op_id.to_owned(),
                    started_at_ms: now_ms,
                    last_db_refresh: Instant::now(),
                    idle_timeout,
                    released: false,
                })
            }
            Ok(OperationReservation::Existing(_)) => Err(AttachError::new(
                "attach_writer_busy",
                format!(
                    "terminal '{}' already has an active attach writer; second writer refused without takeover",
                    sanitize_for_message(address)
                ),
            )
            .with_identity(
                Some(endpoint_identity.to_owned()),
                Some(endpoint_generation.to_owned()),
                Some(object_generation.to_owned()),
            )
            .with_next_step(
                "Wait for the active writer to detach, or re-run without '--write' (or with '--observe') for read-only attach.",
            )),
            Ok(OperationReservation::CapacityExhausted) => Err(AttachError::new(
                "state_store_unavailable",
                "attach writer lease capacity exhausted",
            )),
            Err(error) => Err(AttachError::new(
                "state_store_unavailable",
                format!("cannot acquire attach writer lease: {error}"),
            )),
        }
    }

    fn metadata_json(
        stream_id: &str,
        object_generation: &str,
        endpoint_generation: &str,
        creation_receipt_op_id: &str,
        started_at_ms: i64,
        idle_deadline_ms: i64,
    ) -> String {
        // Non-secret audit/lease metadata only; never store keyboard or screen payloads.
        json!({
            "caller": "local_hm_cli",
            "device_id": "local",
            "stream_id": stream_id,
            "object_generation": object_generation,
            "endpoint_generation": endpoint_generation,
            "creation_receipt_op_id": creation_receipt_op_id,
            "started_at_ms": started_at_ms,
            "idle_deadline_ms": idle_deadline_ms,
            "pid": std::process::id(),
        })
        .to_string()
    }

    fn renew_if_needed(&mut self, now: Instant) -> Result<(), AttachError> {
        if self.released {
            return Err(AttachError::new(
                "stream_interrupted",
                "attach writer lease was already released",
            ));
        }
        if now.saturating_duration_since(self.last_db_refresh) < ATTACH_WRITER_LEASE_RENEW_INTERVAL
        {
            return Ok(());
        }
        let existing = self.store.operation_ledger(&self.op_id).map_err(|error| {
            AttachError::new(
                "state_store_unavailable",
                format!("cannot verify attach writer lease: {error}"),
            )
        })?;
        let still_owned = existing.is_some_and(|row| {
            row.state.as_deref() == Some("pending")
                && row.request_hash.as_deref() == Some(self.stream_id.as_str())
        });
        if !still_owned {
            self.released = true;
            return Err(AttachError::new(
                "stream_interrupted",
                "attach writer lease is no longer active; stopping input without replay",
            ));
        }
        let now_ms = now_epoch_ms_i64();
        let ttl_ms = i64::try_from(self.idle_timeout.as_millis()).unwrap_or(300_000);
        let idle_deadline_ms = now_ms.saturating_add(ttl_ms);
        let metadata = Self::metadata_json(
            &self.stream_id,
            &self.object_generation,
            &self.endpoint_generation,
            &self.creation_receipt_op_id,
            self.started_at_ms,
            idle_deadline_ms,
        );
        self.store
            .put_operation_ledger(OperationLedgerInput {
                op_id: &self.op_id,
                kind: ATTACH_WRITER_LEASE_KIND,
                idempotency_key: Some(&self.object_generation),
                request_hash: Some(&self.stream_id),
                phase: "reserved",
                state: "pending",
                result_json: &metadata,
                now_ms,
                expires_at: Some(idle_deadline_ms),
            })
            .map_err(|error| {
                AttachError::new(
                    "state_store_unavailable",
                    format!("cannot renew attach writer lease: {error}"),
                )
            })?;
        self.last_db_refresh = now;
        Ok(())
    }

    fn release(&mut self) -> bool {
        if self.released {
            return true;
        }
        let _ = self.store.release_operation_reservation(
            ATTACH_WRITER_LEASE_KIND,
            &self.object_generation,
            &self.stream_id,
            &self.op_id,
        );
        self.released = true;
        true
    }
}

#[cfg(unix)]
impl Drop for WriterLeaseGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(unix)]
fn run_local_attach(
    socket_path: &Path,
    ctx: &HmLocalCoreContext,
    args: &AttachArgs,
    io: AttachIo<'_>,
) -> Result<AttachSessionOutcome, AttachError> {
    // 1. Global readonly gate before touching Core, StateStore, or TTY in writer mode.
    if args.write {
        check_writer_readonly()?;
    }

    // 2. Connect local Core framed session (OS peer UID/PID + socket (dev, ino) + hello gen=1).
    let mut session = FramedCoreSession::connect(socket_path, ATTACH_HANDSHAKE_TIMEOUT)?;

    // Fail closed on wrong core_id (and stale endpoint_generation in writer mode) before any RPC.
    if let Some(expected_ref) = args.target.parsed_ref() {
        if expected_ref.endpoint_identity != session.endpoint_identity {
            return Err(AttachError::new(
                "stale_generation",
                format!(
                    "core_ref_v1 endpoint identity '{}' does not match local Core '{}'",
                    sanitize_for_message(&expected_ref.endpoint_identity),
                    sanitize_for_message(&session.endpoint_identity)
                ),
            )
            .with_identity(
                Some(session.endpoint_identity.clone()),
                Some(session.endpoint_generation.clone()),
                None,
            )
            .with_next_step(
                "Re-fetch the current terminal reference via 'hm ls' or 'hm get' before attaching.",
            ));
        }
        if args.write && expected_ref.endpoint_generation != session.endpoint_generation {
            return Err(AttachError::new(
                "stale_generation",
                "core_ref_v1 endpoint_generation is stale after Core restart; refusing write attach",
            )
            .with_identity(
                Some(session.endpoint_identity.clone()),
                Some(session.endpoint_generation.clone()),
                None,
            )
            .with_next_step(
                "Re-fetch the current terminal reference via 'hm ls' or 'hm get' before attaching with '--write'.",
            ));
        }
    }

    // 3. Pre-flight `terminal.get`: mandatory in writer mode (required for receipt + lease
    //    acquisition before opening any writable stream); used when advertised in observe mode.
    let pre_facts = if session.methods.contains("terminal.get") {
        let get_raw = session.framed_rpc_call(
            "terminal.get",
            json!({
                "terminal": args.target.core_address(),
            }),
        )?;
        let facts = parse_terminal_facts(&get_raw)?;
        validate_live_and_ref(
            &facts,
            &args.target,
            &session.endpoint_identity,
            &session.endpoint_generation,
            args.write,
            args.expected_generation.as_deref(),
        )?;
        Some(facts)
    } else if args.write {
        return Err(AttachError::new(
            "runtime_capability_unsupported",
            "herdr-core hello.methods did not advertise 'terminal.get', required to verify creation receipt and identity before '--write' attach",
        )
        .with_identity(
            Some(session.endpoint_identity.clone()),
            Some(session.endpoint_generation.clone()),
            None,
        ));
    } else {
        None
    };

    // 4. Writer-only pre-flight gates: durable creation receipt -> readonly recheck -> single writer lease.
    let mut writer_lease = if args.write {
        let Some(ref facts) = pre_facts else {
            return Err(AttachError::new(
                "internal_error",
                "missing pre-flight terminal facts for writer attach",
            ));
        };
        let pre_object_generation = format!(
            "{}:{}:{}",
            session.endpoint_identity, facts.address, facts.created_ms
        );
        let store = ctx.open_state_store().map_err(|error| {
            AttachError::new(
                "state_store_unavailable",
                format!("cannot open local runtime state store: {error}"),
            )
            .with_identity(
                Some(session.endpoint_identity.clone()),
                Some(session.endpoint_generation.clone()),
                Some(pre_object_generation.clone()),
            )
            .with_next_step(
                "Run 'herdr-mcp doctor' to inspect state directory permissions and active runtime health.",
            )
        })?;

        let receipt = match core_terminal::find_matching_creation_receipt(
            &store,
            &session.endpoint_identity,
            &facts.address,
            facts.created_ms,
        ) {
            Ok(Some(receipt)) => receipt,
            Ok(None) => {
                return Err(AttachError::new(
                    "creation_receipt_missing",
                    format!(
                        "refusing '--write' attach to core terminal '{}': no matching runtime creation receipt for (core_id={}, address={}, created_ms={}); labels never authorize writes",
                        sanitize_for_message(&facts.address),
                        sanitize_for_message(&session.endpoint_identity),
                        sanitize_for_message(&facts.address),
                        facts.created_ms
                    ),
                )
                .with_identity(
                    Some(session.endpoint_identity.clone()),
                    Some(session.endpoint_generation.clone()),
                    Some(pre_object_generation),
                )
                .with_next_step(
                    "Re-run without '--write' (or with '--observe') to attach read-only; create a writable terminal with 'hm run --cwd <dir> -- <cmd...>'.",
                ));
            }
            Err(error) => {
                return Err(AttachError::new(
                    "state_store_unavailable",
                    format!("cannot verify runtime creation receipt: {error}"),
                )
                .with_identity(
                    Some(session.endpoint_identity.clone()),
                    Some(session.endpoint_generation.clone()),
                    Some(pre_object_generation),
                ));
            }
        };

        // Recheck global readonly right before reserving the single-writer lease.
        check_writer_readonly()?;

        Some(WriterLeaseGuard::acquire(
            store,
            &session.endpoint_identity,
            &session.endpoint_generation,
            &pre_object_generation,
            &facts.address,
            &receipt.op_id,
            ATTACH_WRITER_IDLE_TIMEOUT,
        )?)
    } else {
        None
    };

    let (mut local_cols, mut local_rows) = query_tty_size(io.tty_fd);

    // 5. Core `terminal.attach` admission.
    let attach_raw = session.framed_rpc_call(
        "terminal.attach",
        json!({
            "terminal": args.target.core_address(),
            "rows": local_rows,
            "cols": local_cols,
            "history": args.history,
            "observe": !args.write,
            "resize_notifications": true,
            "resumed": false,
            "display": {
                "bg": null,
                "cell": null,
                "cursor": null,
                "fg": null
            },
            "caller": null
        }),
    )?;

    let channel_u64 = attach_raw
        .get("channel")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            AttachError::new(
                "invalid_runtime_response",
                "herdr-core terminal.attach response missing integer 'channel'",
            )
        })?;
    let channel = u32::try_from(channel_u64)
        .ok()
        .filter(|ch| *ch != CONTROL_CHANNEL)
        .ok_or_else(|| {
            AttachError::new(
                "invalid_runtime_response",
                format!("herdr-core terminal.attach returned invalid stream channel {channel_u64}"),
            )
        })?;
    let resize_notifications = attach_raw
        .get("resize_notifications")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let terminal_val = attach_raw.get("terminal").ok_or_else(|| {
        AttachError::new(
            "invalid_runtime_response",
            "herdr-core terminal.attach response missing 'terminal' facts",
        )
    })?;
    let facts = parse_terminal_facts(terminal_val)?;

    // 6. Re-validate after attach to close any TOCTOU window between terminal.get and terminal.attach.
    if let Err(err) = validate_live_and_ref(
        &facts,
        &args.target,
        &session.endpoint_identity,
        &session.endpoint_generation,
        args.write,
        args.expected_generation.as_deref(),
    ) {
        let _ = session.stream.set_nonblocking(true);
        session.send_close_best_effort(channel);
        return Err(err);
    }
    if args.write
        && let Some(ref expected_pre) = pre_facts
        && (facts.address != expected_pre.address || facts.created_ms != expected_pre.created_ms)
    {
        let _ = session.stream.set_nonblocking(true);
        session.send_close_best_effort(channel);
        return Err(AttachError::new(
            "stale_generation",
            format!(
                "terminal '{}' changed identity between pre-flight and attach ({} != {}); refusing write stream",
                sanitize_for_message(&expected_pre.address),
                facts.created_ms,
                expected_pre.created_ms
            ),
        )
        .with_identity(
            Some(session.endpoint_identity.clone()),
            Some(session.endpoint_generation.clone()),
            Some(format!(
                "{}:{}:{}",
                session.endpoint_identity, facts.address, facts.created_ms
            )),
        ));
    }

    let endpoint_generation_changed = args
        .target
        .parsed_ref()
        .is_some_and(|r| r.endpoint_generation != session.endpoint_generation);
    let previous_endpoint_generation = if endpoint_generation_changed {
        args.target
            .parsed_ref()
            .map(|r| r.endpoint_generation.clone())
    } else {
        None
    };

    let object_generation = format!(
        "{}:{}:{}",
        session.endpoint_identity, facts.address, facts.created_ms
    );
    let terminal_ref = format!(
        "core_ref_v1|core|{}|{}|{}|{}",
        session.endpoint_identity, session.endpoint_generation, facts.address, facts.created_ms
    );
    let stream_id = writer_lease.as_ref().map(|lease| lease.stream_id.clone());
    let creation_receipt_op_id = writer_lease
        .as_ref()
        .map(|lease| lease.creation_receipt_op_id.clone());

    // Switch Core socket to non-blocking mode for the multiplexed poll loop.
    // Note: we deliberately do NOT set O_NONBLOCK on stdin_fd so we never mutate
    // shared process stdin flags.
    session.stream.set_nonblocking(true).map_err(|error| {
        session.send_close_best_effort(channel);
        AttachError::new(
            "stream_interrupted",
            format!("failed to switch attach socket to non-blocking mode: {error}"),
        )
    })?;

    // Enter raw TTY mode ONLY after attach admission (and writer lease, if any) succeeded.
    // RAII guards guarantee cleanup on normal return, error, signal, EOF, and panic unwind.
    let mut tty_guard = match io.tty_fd {
        Some(fd) => RawTtyGuard::enter(fd).map_err(|msg| {
            session.send_close_best_effort(channel);
            AttachError::new(
                "runtime_unavailable",
                format!("failed to enter raw TTY mode: {msg}"),
            )
        })?,
        None => None,
    };
    let signal_guard = if io.install_signals {
        Some(SignalGuard::install().map_err(|msg| {
            session.send_close_best_effort(channel);
            AttachError::new(
                "runtime_unavailable",
                format!("failed to install attach signal handlers: {msg}"),
            )
        })?)
    } else {
        None
    };

    let mut remote_cols = facts.cols;
    let mut remote_rows = facts.rows;
    let mut screen = facts.screen;
    let mut resize_events = 0u64;
    let mut local_resize_events = 0u64;
    let mut writer_resize_frames = 0u64;
    let mut facts_events = 0u64;
    let mut output_frames = 0u64;
    let mut output_bytes = 0u64;
    let mut input_frames = 0u64;
    let mut input_bytes = 0u64;
    let mut last_activity = Instant::now();
    let mut rate_limiter = WriterInputRateLimiter::new(last_activity);
    let output = io.output;

    let mut handle_decoded_frames = |session: &mut FramedCoreSession,
                                     output: &mut dyn Write,
                                     writer_sent_input: bool|
     -> Result<Option<String>, AttachError> {
        while let Some(frame) = session.decoder.next_frame()? {
            if frame.channel == CONTROL_CHANNEL || frame.channel != channel {
                continue;
            }
            match frame.kind {
                FRAME_KIND_DATA => {
                    if !frame.payload.is_empty() {
                        output.write_all(&frame.payload).map_err(|error| {
                            session.send_close_best_effort(channel);
                            let mut err = AttachError::new(
                                "stream_interrupted",
                                format!("failed to write terminal output: {error}"),
                            );
                            if writer_sent_input {
                                err = err.with_delivery_state("unknown");
                            }
                            err
                        })?;
                        output.flush().map_err(|error| {
                            session.send_close_best_effort(channel);
                            let mut err = AttachError::new(
                                "stream_interrupted",
                                format!("failed to flush terminal output: {error}"),
                            );
                            if writer_sent_input {
                                err = err.with_delivery_state("unknown");
                            }
                            err
                        })?;
                        output_frames = output_frames.saturating_add(1);
                        output_bytes = output_bytes.saturating_add(frame.payload.len() as u64);
                        let credit = u32::try_from(frame.payload.len()).unwrap_or(u32::MAX);
                        if let Err(mut err) = session.send_frame_nonblocking(
                            channel,
                            FRAME_KIND_CREDIT,
                            &encode_credit_payload(credit),
                        ) {
                            if writer_sent_input {
                                err = err.with_delivery_state("unknown");
                            }
                            return Err(err);
                        }
                    }
                }
                FRAME_KIND_RESIZE => {
                    let Some((cols, rows)) = parse_resize_payload(&frame.payload) else {
                        session.send_close_best_effort(channel);
                        return Err(AttachError::new(
                            "invalid_runtime_response",
                            format!(
                                "herdr-core sent malformed RESIZE frame ({} bytes, expected 4)",
                                frame.payload.len()
                            ),
                        ));
                    };
                    remote_cols = cols;
                    remote_rows = rows;
                    resize_events = resize_events.saturating_add(1);
                }
                FRAME_KIND_FACTS => {
                    facts_events = facts_events.saturating_add(1);
                    if let Ok(val) = serde_json::from_slice::<Value>(&frame.payload)
                        && let Some(s) = val.get("screen").and_then(Value::as_str)
                    {
                        screen = s.to_owned();
                    }
                }
                FRAME_KIND_CLOSE => {
                    return Ok(Some("remote_close".to_owned()));
                }
                other => {
                    session.send_close_best_effort(channel);
                    return Err(AttachError::new(
                        "invalid_runtime_response",
                        format!("herdr-core sent unsupported attach frame kind {other}"),
                    ));
                }
            }
        }
        Ok(None)
    };

    // Process any frames that were already buffered during the `terminal.attach` RPC read.
    let mut detach_reason = handle_decoded_frames(&mut session, output, false)?;

    let mut core_buf = [0u8; 16 * 1024];
    let mut stdin_buf = [0u8; MAX_WRITER_INPUT_FRAME_BYTES];

    let apply_winch = |session: &mut FramedCoreSession,
                       writer_lease: &mut Option<WriterLeaseGuard>,
                       local_cols: &mut u16,
                       local_rows: &mut u16,
                       local_resize_events: &mut u64,
                       writer_resize_frames: &mut u64,
                       last_activity: &mut Instant,
                       input_frames: u64|
     -> Result<(), AttachError> {
        let (new_cols, new_rows) = query_tty_size(io.tty_fd);
        *local_resize_events = local_resize_events.saturating_add(1);
        let changed = new_cols != *local_cols || new_rows != *local_rows;
        *local_cols = new_cols;
        *local_rows = new_rows;
        if args.write && changed {
            let payload = encode_resize_payload(*local_cols, *local_rows);
            if let Err(mut err) =
                session.send_frame_nonblocking(channel, FRAME_KIND_RESIZE, &payload)
            {
                if input_frames > 0 {
                    err = err.with_delivery_state("unknown");
                }
                return Err(err);
            }
            *writer_resize_frames = writer_resize_frames.saturating_add(1);
            let now = Instant::now();
            *last_activity = now;
            if let Some(lease) = writer_lease.as_mut()
                && let Err(mut err) = lease.renew_if_needed(now)
            {
                session.send_close_best_effort(channel);
                if input_frames > 0 {
                    err = err.with_delivery_state("unknown");
                }
                return Err(err);
            }
        }
        Ok(())
    };

    while detach_reason.is_none() {
        let poll_timeout_ms = if let Some(lease) = writer_lease.as_ref() {
            let elapsed = last_activity.elapsed();
            if elapsed >= lease.idle_timeout {
                session.send_close_best_effort(channel);
                detach_reason = Some("writer_idle_timeout".to_owned());
                break;
            }
            let remaining = lease.idle_timeout.saturating_sub(elapsed);
            remaining.as_millis().clamp(1, 1000) as libc::c_int
        } else {
            -1
        };

        let mut poll_fds: Vec<libc::pollfd> = Vec::with_capacity(3);
        let core_idx = 0usize;
        poll_fds.push(libc::pollfd {
            fd: session.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let stdin_idx = io.stdin_fd.map(|fd| {
            let idx = poll_fds.len();
            poll_fds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });
        let signal_idx = signal_guard.as_ref().map(|guard| {
            let idx = poll_fds.len();
            poll_fds.push(libc::pollfd {
                fd: guard.wake_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });

        // SAFETY: `poll_fds` is a valid contiguous slice of `libc::pollfd`.
        let rc = unsafe {
            libc::poll(
                poll_fds.as_mut_ptr(),
                poll_fds.len() as libc::nfds_t,
                poll_timeout_ms,
            )
        };
        if rc == 0 {
            continue;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                if let Some(guard) = signal_guard.as_ref() {
                    guard.drain_wake_pipe();
                    if guard.take_winch() {
                        apply_winch(
                            &mut session,
                            &mut writer_lease,
                            &mut local_cols,
                            &mut local_rows,
                            &mut local_resize_events,
                            &mut writer_resize_frames,
                            &mut last_activity,
                            input_frames,
                        )?;
                    }
                    if let Some(sig_reason) = guard.take_term_reason() {
                        session.send_close_best_effort(channel);
                        detach_reason = Some(sig_reason.to_owned());
                        break;
                    }
                }
                continue;
            }
            session.send_close_best_effort(channel);
            let mut attach_err = AttachError::new(
                "stream_interrupted",
                format!("poll failed on attach stream: {err}"),
            );
            if args.write && input_frames > 0 {
                attach_err = attach_err.with_delivery_state("unknown");
            }
            return Err(attach_err);
        }

        // 1. Check signal self-pipe first so termination/resize signals react promptly.
        if let Some(idx) = signal_idx
            && let Some(guard) = signal_guard.as_ref()
            && (poll_fds[idx].revents & libc::POLLIN) != 0
        {
            guard.drain_wake_pipe();
            if guard.take_winch() {
                apply_winch(
                    &mut session,
                    &mut writer_lease,
                    &mut local_cols,
                    &mut local_rows,
                    &mut local_resize_events,
                    &mut writer_resize_frames,
                    &mut last_activity,
                    input_frames,
                )?;
            }
            if let Some(sig_reason) = guard.take_term_reason() {
                session.send_close_best_effort(channel);
                detach_reason = Some(sig_reason.to_owned());
                break;
            }
        }

        // 2. Drain Core socket before stdin so simultaneously arrived frames are never dropped.
        let core_revents = poll_fds[core_idx].revents;
        if (core_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            let mut saw_eof = false;
            loop {
                match session.stream.read(&mut core_buf) {
                    Ok(0) => {
                        saw_eof = true;
                        break;
                    }
                    Ok(n) => {
                        session.decoder.push(&core_buf[..n]);
                        if let Some(reason) = handle_decoded_frames(
                            &mut session,
                            output,
                            args.write && input_frames > 0,
                        )? {
                            detach_reason = Some(reason);
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        session.send_close_best_effort(channel);
                        let msg = if args.write && input_frames > 0 {
                            sanitize_socket_from_message(
                                &format!(
                                    "attach writer stream read error ({err}); in-flight input delivery is unknown and no keystrokes were replayed"
                                ),
                                &session.socket_path,
                            )
                        } else {
                            sanitize_socket_from_message(
                                &format!("attach stream read error: {err}"),
                                &session.socket_path,
                            )
                        };
                        let mut attach_err = AttachError::new("stream_interrupted", msg)
                            .with_identity(
                                Some(session.endpoint_identity.clone()),
                                Some(session.endpoint_generation.clone()),
                                Some(object_generation.clone()),
                            );
                        if args.write && input_frames > 0 {
                            attach_err = attach_err
                                .with_delivery_state("unknown")
                                .with_next_step("Inspect terminal state via 'hm read' before re-attaching; no keystrokes were replayed.");
                        }
                        return Err(attach_err);
                    }
                }
            }
            if detach_reason.is_some() {
                break;
            }
            if saw_eof {
                let (msg, delivery_state, next_step) = if args.write && input_frames > 0 {
                    (
                        "herdr-core closed attach writer stream unexpectedly without a CLOSE frame; in-flight input delivery is unknown and no keystrokes were replayed",
                        "unknown",
                        Some(
                            "Inspect terminal state via 'hm read' before re-attaching; no keystrokes were replayed.",
                        ),
                    )
                } else {
                    (
                        "herdr-core closed attach stream unexpectedly without a CLOSE frame",
                        "not_delivered",
                        None,
                    )
                };
                let mut err = AttachError::new("stream_interrupted", msg)
                    .with_delivery_state(delivery_state)
                    .with_identity(
                        Some(session.endpoint_identity.clone()),
                        Some(session.endpoint_generation.clone()),
                        Some(object_generation.clone()),
                    );
                if let Some(step) = next_step {
                    err = err.with_next_step(step);
                }
                return Err(err);
            }
        }

        // 3. Read local stdin: observe mode discards all keys except `ctrl+\`;
        //    writer mode enforces submit/interrupt confirmation + rate/frame caps and forwards `DATA`.
        if let (Some(idx), Some(fd)) = (stdin_idx, io.stdin_fd) {
            let stdin_revents = poll_fds[idx].revents;
            if (stdin_revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                // SAFETY: `fd` is readable per `poll`; `stdin_buf` is valid writable storage.
                let n = unsafe { libc::read(fd, stdin_buf.as_mut_ptr().cast(), stdin_buf.len()) };
                if n == 0 {
                    session.send_close_best_effort(channel);
                    detach_reason = Some("stdin_eof".to_owned());
                    break;
                }
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted
                        || err.kind() == std::io::ErrorKind::WouldBlock
                    {
                        continue;
                    }
                    session.send_close_best_effort(channel);
                    detach_reason = Some("stdin_eof".to_owned());
                    break;
                }
                let bytes = &stdin_buf[..(n as usize)];
                if !args.write {
                    if bytes.contains(&DETACH_KEY) {
                        session.send_close_best_effort(channel);
                        detach_reason = Some("local_detach".to_owned());
                        break;
                    }
                    // Observe-only: all other keystrokes are intentionally ignored and never sent.
                    continue;
                }

                let detach_pos = bytes.iter().position(|&b| b == DETACH_KEY);
                let to_send = match detach_pos {
                    Some(pos) => &bytes[..pos],
                    None => bytes,
                };
                if !to_send.is_empty() {
                    if let Some(lease) = writer_lease.as_ref()
                        && last_activity.elapsed() >= lease.idle_timeout
                    {
                        session.send_close_best_effort(channel);
                        detach_reason = Some("writer_idle_timeout".to_owned());
                        break;
                    }
                    if let Some(violation) = detect_unconfirmed_control_bytes(
                        to_send,
                        args.allow_submit,
                        args.allow_interrupt,
                    ) {
                        session.send_close_best_effort(channel);
                        return Err(match violation {
                            ControlKeyGateViolation::Interrupt => AttachError::new(
                                "interrupt_key_authorization_required",
                                "interrupt control key (Ctrl-C/Ctrl-D/Ctrl-Z) requires explicit '--allow-interrupt' on 'hm attach --write'; input was not delivered",
                            )
                            .with_identity(
                                Some(session.endpoint_identity.clone()),
                                Some(session.endpoint_generation.clone()),
                                Some(object_generation.clone()),
                            )
                            .with_next_step(
                                "Re-run 'hm attach --write --allow-interrupt <target>' to authorize interrupt keys, or use 'ctrl+\\' to detach without interrupting.",
                            ),
                            ControlKeyGateViolation::Submit => AttachError::new(
                                "submit_key_authorization_required",
                                "submit key (Enter/CR/LF) requires explicit '--allow-submit' on 'hm attach --write'; input was not delivered",
                            )
                            .with_identity(
                                Some(session.endpoint_identity.clone()),
                                Some(session.endpoint_generation.clone()),
                                Some(object_generation.clone()),
                            )
                            .with_next_step(
                                "Re-run 'hm attach --write --allow-submit <target>' to authorize submit keys.",
                            ),
                        });
                    }
                    let now = Instant::now();
                    if let Err(limit_reason) = rate_limiter.try_consume(to_send.len(), now) {
                        session.send_close_best_effort(channel);
                        return Err(AttachError::new(
                            "write_refused",
                            format!(
                                "{limit_reason}; closing attach writer stream without truncating input"
                            ),
                        )
                        .with_identity(
                            Some(session.endpoint_identity.clone()),
                            Some(session.endpoint_generation.clone()),
                            Some(object_generation.clone()),
                        )
                        .with_next_step(
                            "Reduce input burst size or re-attach; refused frame was not delivered.",
                        ));
                    }
                    if let Err(err) =
                        session.send_frame_nonblocking(channel, FRAME_KIND_DATA, to_send)
                    {
                        // Never replay in-flight keystrokes after a transport/write failure.
                        return Err(AttachError::new(
                            "stream_interrupted",
                            format!(
                                "{}; in-flight input delivery is unknown and no keystrokes were replayed",
                                err.0.message
                            ),
                        )
                        .with_delivery_state("unknown")
                        .with_identity(
                            Some(session.endpoint_identity.clone()),
                            Some(session.endpoint_generation.clone()),
                            Some(object_generation.clone()),
                        )
                        .with_next_step(
                            "Inspect terminal state via 'hm read' before re-attaching; no keystrokes were replayed.",
                        ));
                    }
                    input_frames = input_frames.saturating_add(1);
                    input_bytes = input_bytes.saturating_add(to_send.len() as u64);
                    last_activity = now;
                    if let Some(lease) = writer_lease.as_mut()
                        && let Err(err) = lease.renew_if_needed(now)
                    {
                        session.send_close_best_effort(channel);
                        return Err(err.with_delivery_state("unknown").with_identity(
                            Some(session.endpoint_identity.clone()),
                            Some(session.endpoint_generation.clone()),
                            Some(object_generation.clone()),
                        ));
                    }
                }
                if detach_pos.is_some() {
                    session.send_close_best_effort(channel);
                    detach_reason = Some("local_detach".to_owned());
                    break;
                }
            }
        }
    }

    // Explicitly restore signal handlers, raw TTY, and release writer lease before returning.
    drop(signal_guard);
    if let Some(guard) = tty_guard.as_mut() {
        guard.restore();
    }
    drop(tty_guard);
    let lease_released = writer_lease.as_mut().is_some_and(WriterLeaseGuard::release);
    drop(writer_lease);

    Ok(AttachSessionOutcome {
        address: facts.address,
        write_mode: args.write,
        allow_submit: args.allow_submit,
        allow_interrupt: args.allow_interrupt,
        stream_id,
        creation_receipt_op_id,
        lease_released,
        endpoint_identity: session.endpoint_identity,
        endpoint_generation: session.endpoint_generation,
        endpoint_generation_changed,
        previous_endpoint_generation,
        object_generation,
        terminal_ref,
        channel,
        history_requested: args.history,
        remote_cols,
        remote_rows,
        local_cols,
        local_rows,
        resize_notifications,
        resize_events,
        local_resize_events,
        writer_resize_frames,
        facts_events,
        output_frames,
        output_bytes,
        input_frames,
        input_bytes,
        screen,
        detach_reason: detach_reason.unwrap_or_else(|| "local_detach".to_owned()),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::hm::exit_code;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    struct FakeAttachCoreState {
        core_id: String,
        framed_reply: bool,
        terminal_state: String,
        terminal_address: String,
        terminal_created_ms: u64,
        terminal_reason: Option<String>,
        attach_error_kind: Option<String>,
        first_screen: Vec<u8>,
        live_output: Vec<u8>,
        send_resize_before_paint: Option<(u16, u16)>,
        drop_after_first_data: bool,
        // Observed protocol state:
        attach_requests: Vec<Value>,
        received_credits: Vec<u32>,
        received_data_frames: Vec<Vec<u8>>,
        received_client_resizes: Vec<(u16, u16)>,
        received_close: bool,
        received_forbidden_client_frames: Vec<(u32, u8)>,
        received_send_or_keys_rpcs: u64,
        terminal_killed: bool,
        first_paint_sent_tx: Option<std::sync::mpsc::Sender<()>>,
        live_trigger_rx: Option<std::sync::mpsc::Receiver<()>>,
        live_sent_tx: Option<std::sync::mpsc::Sender<()>>,
        credit_received_tx: Option<std::sync::mpsc::Sender<u32>>,
        data_received_tx: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    }

    impl FakeAttachCoreState {
        fn live(address: &str) -> Self {
            Self {
                core_id: "fake-core-attach-1".to_owned(),
                framed_reply: true,
                terminal_state: "live".to_owned(),
                terminal_address: address.to_owned(),
                terminal_created_ms: 1_700_000_000_123,
                terminal_reason: None,
                attach_error_kind: None,
                first_screen: b"\x1b[2JFIRST_SCREEN_HISTORY_LINE\r\n".to_vec(),
                live_output: b"LIVE_STREAM_OUTPUT_OK\r\n".to_vec(),
                send_resize_before_paint: Some((120, 40)),
                drop_after_first_data: false,
                attach_requests: Vec::new(),
                received_credits: Vec::new(),
                received_data_frames: Vec::new(),
                received_client_resizes: Vec::new(),
                received_close: false,
                received_forbidden_client_frames: Vec::new(),
                received_send_or_keys_rpcs: 0,
                terminal_killed: false,
                first_paint_sent_tx: None,
                live_trigger_rx: None,
                live_sent_tx: None,
                credit_received_tx: None,
                data_received_tx: None,
            }
        }
    }

    struct FakeAttachCoreServer {
        socket_path: PathBuf,
        state: Arc<StdMutex<FakeAttachCoreState>>,
        shutdown: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
        _dir: PathBuf,
        // #1007: this fixture binds a `/tmp` socket, so it must own the cleanup
        // guard. Keeping it in the server (instead of in each test) means the
        // socket is removed while the fixture is alive and after it is dropped,
        // including when a test panics before `Drop` for the server runs.
        _socket_guard: crate::test_env::TempUnixSocketGuard,
    }

    /// #1007: bind the fake Core socket below `SUN_LEN` in one place.
    ///
    /// The bind lives in this helper (instead of inside
    /// `FakeAttachCoreServer::start`) because the fixture audit attributes a
    /// `UnixListener::bind` target through the calling line; keeping the bind
    /// next to the path-owning caller is what makes the guard provable there.
    fn bind_fake_core_socket(socket_path: &std::path::Path) -> UnixListener {
        let listener = UnixListener::bind(socket_path).expect("bind fake core socket");
        listener.set_nonblocking(true).expect("nonblocking accept");
        listener
    }

    impl FakeAttachCoreServer {
        fn start(label: &str, state: FakeAttachCoreState) -> Self {
            let unique = format!(
                "ha2-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let dir = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&dir).expect("create temp socket dir");
            let socket_path = dir.join("hc.sock");
            let socket_guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
            let listener = bind_fake_core_socket(&socket_path);

            let state = Arc::new(StdMutex::new(state));
            let shutdown = Arc::new(AtomicBool::new(false));
            let state_bg = Arc::clone(&state);
            let shutdown_bg = Arc::clone(&shutdown);

            let handle = thread::spawn(move || {
                let mut conn_handles = Vec::new();
                while !shutdown_bg.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if shutdown_bg.load(Ordering::SeqCst) {
                                break;
                            }
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                            let state_conn = Arc::clone(&state_bg);
                            conn_handles.push(thread::spawn(move || {
                                serve_fake_attach_conn(stream, &state_conn);
                            }));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                for h in conn_handles {
                    let _ = h.join();
                }
            });

            Self {
                socket_path,
                state,
                shutdown,
                handle: Some(handle),
                _dir: dir,
                _socket_guard: socket_guard,
            }
        }

        fn wait_and_stop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.socket_path);
            if let Some(handle) = self.handle.take() {
                handle.join().expect("fake attach core server thread");
            }
        }
    }

    impl Drop for FakeAttachCoreServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.socket_path);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            let _ = std::fs::remove_dir_all(&self._dir);
        }
    }

    fn write_fake_frame(stream: &mut UnixStream, ch: u32, kind: u8, payload: &[u8]) -> bool {
        let encoded = encode_frame(ch, kind, payload).unwrap();
        stream.write_all(&encoded).is_ok() && stream.flush().is_ok()
    }

    fn read_fake_frame(stream: &mut UnixStream) -> Option<AttachFrame> {
        let mut hdr = [0u8; ATTACH_FRAME_HEADER_LEN];
        stream.read_exact(&mut hdr).ok()?;
        let channel = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = hdr[4];
        let len = u32::from_le_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
        let mut payload = vec![0u8; len];
        if len > 0 {
            stream.read_exact(&mut payload).ok()?;
        }
        Some(AttachFrame {
            channel,
            kind,
            payload,
        })
    }

    fn serve_fake_attach_conn(mut stream: UnixStream, state: &Arc<StdMutex<FakeAttachCoreState>>) {
        let hello_id = {
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let req: Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(_) => return,
            };
            req.get("id").and_then(Value::as_u64).unwrap_or(1)
        };

        let (core_id, framed_reply) = {
            let guard = state.lock().unwrap();
            (guard.core_id.clone(), guard.framed_reply)
        };

        let hello_reply = json!({
            "jsonrpc": "2.0",
            "id": hello_id,
            "result": {
                "generation": 1,
                "version": "0.1.23",
                "core": { "id": core_id, "name": "fake-host" },
                "framed": framed_reply,
                "methods": ["hello", "terminal.get", "terminal.attach"],
                "features": ["framed", "attach", "resize_notifications", "automatic_input"],
            }
        });
        let mut reply_bytes = serde_json::to_vec(&hello_reply).unwrap();
        reply_bytes.push(b'\n');
        if stream.write_all(&reply_bytes).is_err() || stream.flush().is_err() {
            return;
        }
        if !framed_reply {
            return;
        }

        let attach_channel = 7u32;
        let mut expected_first_credit = 0usize;
        let mut expected_live_credit = 0usize;
        let mut credited_bytes = 0usize;
        let mut pending_first_tx: Option<std::sync::mpsc::Sender<()>> = None;
        let mut pending_live_rx: Option<std::sync::mpsc::Receiver<()>> = None;
        let mut pending_live_output: Vec<u8> = Vec::new();
        let mut pending_live_tx: Option<std::sync::mpsc::Sender<()>> = None;
        let mut conn_observe = true;
        while let Some(frame) = read_fake_frame(&mut stream) {
            if frame.channel == CONTROL_CHANNEL && frame.kind == FRAME_KIND_DATA {
                let req: Value = match serde_json::from_slice(&frame.payload) {
                    Ok(v) => v,
                    Err(_) => return,
                };
                let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "terminal.kill" | "terminal.interrupt" => {
                        state.lock().unwrap().terminal_killed = true;
                        return;
                    }
                    "terminal.send" | "terminal.keys" => {
                        state.lock().unwrap().received_send_or_keys_rpcs += 1;
                        return;
                    }
                    "terminal.get" => {
                        let guard = state.lock().unwrap();
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "address": guard.terminal_address,
                                "labels": { "herdr.owned": "true" },
                                "argv": ["/bin/sh"],
                                "cwd": "/tmp",
                                "state": guard.terminal_state,
                                "created_ms": guard.terminal_created_ms,
                                "screen": "exact",
                                "cols": 80,
                                "rows": 24,
                                "reason": guard.terminal_reason,
                            }
                        });
                        drop(guard);
                        if !write_fake_frame(
                            &mut stream,
                            CONTROL_CHANNEL,
                            FRAME_KIND_DATA,
                            &serde_json::to_vec(&resp).unwrap(),
                        ) {
                            return;
                        }
                    }
                    "terminal.attach" => {
                        conn_observe = req
                            .pointer("/params/observe")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let (
                            err_kind,
                            address,
                            term_state,
                            created_ms,
                            reason,
                            resize,
                            first_screen,
                            live_output,
                            first_tx,
                            live_rx,
                            live_tx,
                        ) = {
                            let mut guard = state.lock().unwrap();
                            guard.attach_requests.push(req.clone());
                            (
                                guard.attach_error_kind.clone(),
                                guard.terminal_address.clone(),
                                guard.terminal_state.clone(),
                                guard.terminal_created_ms,
                                guard.terminal_reason.clone(),
                                guard.send_resize_before_paint,
                                guard.first_screen.clone(),
                                guard.live_output.clone(),
                                guard.first_paint_sent_tx.take(),
                                guard.live_trigger_rx.take(),
                                guard.live_sent_tx.take(),
                            )
                        };
                        if let Some(kind) = err_kind {
                            let resp = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {
                                    "code": -32000,
                                    "message": format!("terminal {kind}"),
                                    "data": { "kind": kind }
                                }
                            });
                            let _ = write_fake_frame(
                                &mut stream,
                                CONTROL_CHANNEL,
                                FRAME_KIND_DATA,
                                &serde_json::to_vec(&resp).unwrap(),
                            );
                            return;
                        }
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "channel": attach_channel,
                                "resize_notifications": true,
                                "automatic_input": true,
                                "terminal": {
                                    "address": address,
                                    "labels": { "herdr.owned": "true" },
                                    "argv": ["/bin/sh"],
                                    "cwd": "/tmp",
                                    "state": term_state,
                                    "created_ms": created_ms,
                                    "screen": "exact",
                                    "cols": 80,
                                    "rows": 24,
                                    "reason": reason,
                                }
                            }
                        });
                        if !write_fake_frame(
                            &mut stream,
                            CONTROL_CHANNEL,
                            FRAME_KIND_DATA,
                            &serde_json::to_vec(&resp).unwrap(),
                        ) {
                            return;
                        }
                        if let Some((cols, rows)) = resize {
                            let mut payload = [0u8; 4];
                            payload[0..2].copy_from_slice(&cols.to_le_bytes());
                            payload[2..4].copy_from_slice(&rows.to_le_bytes());
                            if !write_fake_frame(
                                &mut stream,
                                attach_channel,
                                FRAME_KIND_RESIZE,
                                &payload,
                            ) {
                                return;
                            }
                        }
                        if !first_screen.is_empty()
                            && !write_fake_frame(
                                &mut stream,
                                attach_channel,
                                FRAME_KIND_DATA,
                                &first_screen,
                            )
                        {
                            return;
                        }
                        if live_rx.is_some() {
                            // Wait for the client to return CREDIT for `first_screen` before
                            // notifying the input driver; by then the client has entered raw
                            // TTY mode, installed signals, and flushed the initial screen.
                            expected_first_credit = first_screen.len();
                            pending_first_tx = first_tx;
                            pending_live_rx = live_rx;
                            pending_live_output = live_output;
                            pending_live_tx = live_tx;
                        } else {
                            if let Some(tx) = first_tx {
                                let _ = tx.send(());
                            }
                            if !live_output.is_empty()
                                && !write_fake_frame(
                                    &mut stream,
                                    attach_channel,
                                    FRAME_KIND_DATA,
                                    &live_output,
                                )
                            {
                                return;
                            }
                            let _ = write_fake_frame(
                                &mut stream,
                                attach_channel,
                                FRAME_KIND_FACTS,
                                br#"{"screen":"exact"}"#,
                            );
                            if let Some(tx) = live_tx {
                                let _ = tx.send(());
                            }
                        }
                    }
                    _ => return,
                }
            } else if frame.channel == attach_channel {
                let credit_received = {
                    let mut guard = state.lock().unwrap();
                    match frame.kind {
                        FRAME_KIND_CREDIT => {
                            if frame.payload.len() == 4 {
                                let n = u32::from_le_bytes([
                                    frame.payload[0],
                                    frame.payload[1],
                                    frame.payload[2],
                                    frame.payload[3],
                                ]);
                                guard.received_credits.push(n);
                                if let Some(tx) = guard.credit_received_tx.as_ref() {
                                    let _ = tx.send(n);
                                }
                                Some(n as usize)
                            } else {
                                None
                            }
                        }
                        FRAME_KIND_CLOSE => {
                            guard.received_close = true;
                            break;
                        }
                        FRAME_KIND_DATA if !conn_observe => {
                            guard.received_data_frames.push(frame.payload.clone());
                            if let Some(tx) = guard.data_received_tx.as_ref() {
                                let _ = tx.send(frame.payload);
                            }
                            if guard.drop_after_first_data {
                                drop(guard);
                                // Simulate abrupt Core disconnect without CLOSE frame.
                                return;
                            }
                            None
                        }
                        FRAME_KIND_RESIZE if !conn_observe => {
                            if let Some(sz) = parse_resize_payload(&frame.payload) {
                                guard.received_client_resizes.push(sz);
                            }
                            None
                        }
                        other => {
                            guard
                                .received_forbidden_client_frames
                                .push((frame.channel, other));
                            None
                        }
                    }
                };
                if let Some(n) = credit_received {
                    credited_bytes = credited_bytes.saturating_add(n);
                    if pending_first_tx.is_some() && credited_bytes >= expected_first_credit {
                        if let Some(tx) = pending_first_tx.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = pending_live_rx.take() {
                            let _ = rx.recv_timeout(Duration::from_secs(5));
                        }
                        let _ = write_fake_frame(
                            &mut stream,
                            attach_channel,
                            FRAME_KIND_FACTS,
                            br#"{"screen":"exact"}"#,
                        );
                        if !pending_live_output.is_empty()
                            && !write_fake_frame(
                                &mut stream,
                                attach_channel,
                                FRAME_KIND_DATA,
                                &pending_live_output,
                            )
                        {
                            return;
                        }
                        expected_live_credit =
                            expected_first_credit.saturating_add(pending_live_output.len());
                        if pending_live_output.is_empty()
                            && let Some(tx) = pending_live_tx.take()
                        {
                            let _ = tx.send(());
                        }
                    } else if pending_first_tx.is_none()
                        && pending_live_tx.is_some()
                        && credited_bytes >= expected_live_credit
                        && let Some(tx) = pending_live_tx.take()
                    {
                        let _ = tx.send(());
                    }
                }
            }
        }
    }

    struct PtyPair {
        master: RawFd,
        slave: RawFd,
    }

    impl PtyPair {
        fn open() -> Self {
            let mut master: RawFd = -1;
            let mut slave: RawFd = -1;
            // SAFETY: `openpty` writes valid file descriptors on success.
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0, "openpty failed");
            Self { master, slave }
        }

        fn termios(&self) -> libc::termios {
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::tcgetattr(self.slave, &mut t) }, 0);
            t
        }
    }

    impl Drop for PtyPair {
        fn drop(&mut self) {
            unsafe {
                let _ = libc::close(self.master);
                let _ = libc::close(self.slave);
            }
        }
    }

    fn termios_equal(a: &libc::termios, b: &libc::termios) -> bool {
        a.c_iflag == b.c_iflag
            && a.c_oflag == b.c_oflag
            && a.c_cflag == b.c_cflag
            && a.c_lflag == b.c_lflag
            && a.c_cc == b.c_cc
    }

    #[test]
    fn hm_attach_local_observer_main_path_streams_resizes_and_detaches_cleanly() {
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (live_trigger_tx, live_trigger_rx) = std::sync::mpsc::channel();
        let (live_sent_tx, live_sent_rx) = std::sync::mpsc::channel();

        let mut fake_state = FakeAttachCoreState::live("t7");
        fake_state.first_paint_sent_tx = Some(first_tx);
        fake_state.live_trigger_rx = Some(live_trigger_rx);
        fake_state.live_sent_tx = Some(live_sent_tx);

        let mut server = FakeAttachCoreServer::start("main", fake_state);
        let pty = PtyPair::open();
        let orig_termios = pty.termios();

        // Feed typed noise (must be ignored by observer) and then ctrl+\ (0x1c) to detach.
        let master_fd = pty.master;
        let driver = thread::spawn(move || {
            first_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("first paint credited");
            // Send regular keystrokes + Ctrl-C while attached: observer must never forward them.
            let noise = b"hello\x03";
            let _ = unsafe { libc::write(master_fd, noise.as_ptr().cast(), noise.len()) };
            live_trigger_tx.send(()).expect("trigger live output");
            live_sent_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("live output credited");
            // Detach with ctrl+\ (0x1c).
            let detach = [DETACH_KEY];
            let _ = unsafe { libc::write(master_fd, detach.as_ptr().cast(), 1) };
        });

        let ctx = HmLocalCoreContext::for_core_socket(server.socket_path.clone());
        let mut captured_output = Vec::new();
        let resp = handle_attach_with_io(
            &[
                "t7".to_owned(),
                "--observe".to_owned(),
                "--history".to_owned(),
                "25".to_owned(),
            ],
            None,
            OutputFormat::Text,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut captured_output,
                install_signals: true,
            },
        );
        driver.join().expect("driver thread");
        server.wait_and_stop();

        // 1. Exit status & structured response (text mode puts notice on stderr, no stdout pollution).
        assert_eq!(resp.exit_code, exit_code::OK, "payload={}", resp.payload);
        assert_eq!(resp.payload["ok"], json!(true));
        assert_eq!(resp.payload["data"]["mode"], json!("observe"));
        assert_eq!(resp.payload["data"]["observe"], json!(true));
        assert_eq!(resp.payload["data"]["history_requested"], json!(25));
        assert_eq!(resp.payload["data"]["remote_cols"], json!(120));
        assert_eq!(resp.payload["data"]["remote_rows"], json!(40));
        assert_eq!(resp.payload["data"]["resize_events"], json!(1));
        assert_eq!(resp.payload["data"]["detach_reason"], json!("local_detach"));
        assert_eq!(resp.payload["data"]["terminal_killed"], json!(false));
        assert_eq!(
            resp.payload["data"]["output_continuity"],
            json!("not_guaranteed")
        );
        assert!(resp.stdout.is_empty());
        assert!(resp.stderr.contains("detached from core:t7"));
        assert!(
            !resp
                .payload
                .to_string()
                .contains("FIRST_SCREEN_HISTORY_LINE")
        );
        assert!(!resp.payload.to_string().contains("LIVE_STREAM_OUTPUT_OK"));

        // 2. First screen + live output arrived in exact byte order.
        let mut expected_bytes = Vec::new();
        expected_bytes.extend_from_slice(b"\x1b[2JFIRST_SCREEN_HISTORY_LINE\r\n");
        expected_bytes.extend_from_slice(b"LIVE_STREAM_OUTPUT_OK\r\n");
        assert_eq!(captured_output, expected_bytes);

        // 3. Core observed observe=true, bounded history=25, credit return, CLOSE on detach,
        //    ZERO forbidden write/resize/focus frames, and terminal remained alive (never killed).
        {
            let guard = server.state.lock().unwrap();
            assert_eq!(guard.attach_requests.len(), 1);
            assert_eq!(guard.attach_requests[0]["params"]["observe"], json!(true));
            assert_eq!(guard.attach_requests[0]["params"]["history"], json!(25));
            assert_eq!(
                guard.attach_requests[0]["params"]["resize_notifications"],
                json!(true)
            );
            assert!(guard.received_close, "client must send CLOSE on ctrl+\\");
            assert!(
                !guard.received_credits.is_empty(),
                "client must return CREDIT frames after consuming output"
            );
            assert!(
                guard.received_forbidden_client_frames.is_empty(),
                "observer must never send DATA/RESIZE/FOCUS/AUTOMATIC_INPUT: {:?}",
                guard.received_forbidden_client_frames
            );
            assert!(!guard.terminal_killed, "detach must never kill terminal");
            assert_eq!(guard.terminal_state, "live");
        }

        // 4. Raw TTY was restored identically on normal detach AND also on panic unwind.
        assert!(
            termios_equal(&orig_termios, &pty.termios()),
            "termios must be restored after detach"
        );
        let slave_fd = pty.slave;
        let panic_res = std::panic::catch_unwind(move || {
            let _guard = RawTtyGuard::enter(slave_fd)
                .expect("enter raw mode")
                .expect("pty slave is a tty");
            panic!("simulated panic while attached");
        });
        assert!(panic_res.is_err());
        assert!(
            termios_equal(&orig_termios, &pty.termios()),
            "termios must be restored even after panic unwind"
        );
    }

    #[test]
    fn hm_attach_local_observer_failure_path_rejects_finished_and_stale_targets_without_touching_tty()
     {
        let pty = PtyPair::open();
        let orig_termios = pty.termios();

        // Case 1: Finished terminal (refused pre-flight by terminal.get; TTY never touched).
        let mut finished_state = FakeAttachCoreState::live("t9");
        finished_state.terminal_state = "finished".to_owned();
        finished_state.terminal_reason = Some("exited".to_owned());
        let finished_server = FakeAttachCoreServer::start("finished", finished_state);
        let ctx_finished = HmLocalCoreContext::for_core_socket(finished_server.socket_path.clone());
        let mut out = Vec::new();
        let finished_resp = handle_attach_with_io(
            &["core:t9".to_owned()],
            None,
            OutputFormat::Json,
            &ctx_finished,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(finished_resp.exit_code, exit_code::FAILED);
        assert_eq!(finished_resp.payload["ok"], json!(false));
        assert_eq!(finished_resp.payload["code"], json!("finished"));
        assert_eq!(
            finished_resp.payload["delivery_state"],
            json!("not_delivered")
        );
        assert!(out.is_empty());
        assert!(
            finished_server
                .state
                .lock()
                .unwrap()
                .attach_requests
                .is_empty(),
            "finished terminal should fail before opening attach stream"
        );
        assert!(
            termios_equal(&orig_termios, &pty.termios()),
            "TTY must stay untouched on finished target"
        );

        // Case 2: Stale `core_ref_v1` (mismatched created_ms -> stale_generation, zero attach stream).
        let live_server = FakeAttachCoreServer::start("stale", FakeAttachCoreState::live("t7"));
        let ctx_live = HmLocalCoreContext::for_core_socket(live_server.socket_path.clone());
        let stale_ref =
            "core_ref_v1|core|fake-core-attach-1|unix:123:1:2:fake-core-attach-1|t7|999";
        let stale_resp = handle_attach_with_io(
            &[stale_ref.to_owned()],
            None,
            OutputFormat::Json,
            &ctx_live,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(stale_resp.exit_code, exit_code::FAILED);
        assert_eq!(stale_resp.payload["code"], json!("stale_generation"));
        assert_eq!(stale_resp.payload["delivery_state"], json!("not_delivered"));
        assert!(
            live_server.state.lock().unwrap().attach_requests.is_empty(),
            "stale core_ref_v1 must fail before terminal.attach"
        );
        assert!(
            termios_equal(&orig_termios, &pty.termios()),
            "TTY must stay untouched on stale target"
        );

        // Case 3: Cross-device (`--on`), non-Core (`tui:w1:p1`), and unbounded `--history` fail closed
        // through the real `hm::execute_with_context` dispatch hook without touching Core or TTY.
        let cross = crate::hm::execute_with_context(
            &[
                "--on".to_owned(),
                "dev_remote01".to_owned(),
                "attach".to_owned(),
                "t7".to_owned(),
            ],
            false,
            &ctx_live,
        );
        assert_eq!(cross.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(cross.payload["code"], json!("unsupported"));

        let non_core = crate::hm::execute_with_context(
            &["attach".to_owned(), "tui:w1:p1".to_owned()],
            false,
            &ctx_live,
        );
        assert_eq!(non_core.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(non_core.payload["code"], json!("unsupported"));

        let bad_history = crate::hm::execute_with_context(
            &[
                "attach".to_owned(),
                "t7".to_owned(),
                "--history".to_owned(),
                "99999".to_owned(),
            ],
            false,
            &ctx_live,
        );
        assert_eq!(bad_history.exit_code, exit_code::USAGE);
        assert_eq!(bad_history.payload["code"], json!("invalid_argument"));

        // Case 4: Unframed Core peer (hello returns framed: false) fails closed.
        let mut unframed_state = FakeAttachCoreState::live("t7");
        unframed_state.framed_reply = false;
        let unframed_server = FakeAttachCoreServer::start("unframed", unframed_state);
        let ctx_unframed = HmLocalCoreContext::for_core_socket(unframed_server.socket_path.clone());
        let unframed_resp = handle_attach_with_io(
            &["t7".to_owned()],
            None,
            OutputFormat::Json,
            &ctx_unframed,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(unframed_resp.exit_code, exit_code::FAILED);
        assert_eq!(
            unframed_resp.payload["code"],
            json!("herdr_core_framed_unsupported")
        );
        assert!(
            termios_equal(&orig_termios, &pty.termios()),
            "TTY must stay untouched on unframed Core error"
        );
    }

    struct TestEnvVarGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl TestEnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: caller holds `crate::test_env::lock()`.
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, prev }
        }

        fn remove(key: &'static str) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: caller holds `crate::test_env::lock()`.
            unsafe {
                std::env::remove_var(key);
            }
            Self { key, prev }
        }
    }

    impl Drop for TestEnvVarGuard {
        fn drop(&mut self) {
            match self.prev.as_ref() {
                Some(v) => unsafe {
                    std::env::set_var(self.key, v);
                },
                None => unsafe {
                    std::env::remove_var(self.key);
                },
            }
        }
    }

    fn temp_state_dir(label: &str) -> PathBuf {
        let unique = format!(
            "ha2-state-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp state dir");
        dir
    }

    fn seed_creation_receipt(
        state_dir: &Path,
        core_id: &str,
        address: &str,
        created_ms: u64,
    ) -> String {
        let mut store = StateStore::open_in_dir(state_dir, "state").expect("open state store");
        let op_id = format!("core_run_ha2_{address}");
        let receipt = core_terminal::CoreCreationReceipt {
            schema_version: 1,
            op_id: op_id.clone(),
            source: "terminal.run".to_owned(),
            task_id: None,
            core_id: core_id.to_owned(),
            address: address.to_owned(),
            created_ms,
            cwd: "/tmp".to_owned(),
            recorded_at_ms: created_ms,
        };
        core_terminal::record_creation_receipt(&mut store, &receipt).expect("record receipt");
        op_id
    }

    #[test]
    fn hm_attach_local_writer_main_path_sends_data_holds_lease_and_detaches_cleanly() {
        let _env_lock = crate::test_env::lock();
        let _ro = TestEnvVarGuard::remove("HERDR_MCP_READONLY");

        let (credit_tx, credit_rx) = std::sync::mpsc::channel();
        let (data_tx, data_rx) = std::sync::mpsc::channel();

        let mut fake_state = FakeAttachCoreState::live("t7");
        let core_id = fake_state.core_id.clone();
        let created_ms = fake_state.terminal_created_ms;
        fake_state.credit_received_tx = Some(credit_tx);
        fake_state.data_received_tx = Some(data_tx);

        let server = FakeAttachCoreServer::start("writer-main", fake_state);
        let state_dir = temp_state_dir("writer-main");
        let receipt_op_id = seed_creation_receipt(&state_dir, &core_id, "t7", created_ms);
        let ctx = HmLocalCoreContext::for_core_socket_with_state_dir(
            server.socket_path.clone(),
            state_dir.clone(),
        );

        let pty = PtyPair::open();
        let orig_termios = pty.termios();
        let master_fd = pty.master;
        let socket_path_concurrent = server.socket_path.clone();
        let state_dir_concurrent = state_dir.clone();
        let server_state = Arc::clone(&server.state);

        let driver = thread::spawn(move || {
            let ctx_concurrent = HmLocalCoreContext::for_core_socket_with_state_dir(
                socket_path_concurrent,
                state_dir_concurrent,
            );
            // Waiting for the first CREDIT guarantees RawTtyGuard::enter (TCSAFLUSH + cfmakeraw)
            // has completed and writer #1 is actively inside the stream loop.
            credit_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("writer #1 returned first CREDIT");
            // Drain second CREDIT from `live_output` if already queued.
            let _ = credit_rx.recv_timeout(Duration::from_millis(50));

            // While writer #1 holds the lease, a second writer MUST be refused immediately
            // with `attach_writer_busy` (not_delivered, zero takeover, zero DATA).
            let mut second_out = Vec::new();
            let second_writer = handle_attach_with_io(
                &["t7".to_owned(), "--write".to_owned()],
                None,
                OutputFormat::Json,
                &ctx_concurrent,
                AttachIo {
                    stdin_fd: None,
                    tty_fd: None,
                    output: &mut second_out,
                    install_signals: false,
                },
            );
            assert_eq!(second_writer.exit_code, exit_code::FAILED);
            assert_eq!(second_writer.payload["ok"], json!(false));
            assert_eq!(second_writer.payload["code"], json!("attach_writer_busy"));
            assert_eq!(
                second_writer.payload["delivery_state"],
                json!("not_delivered")
            );
            assert_eq!(second_writer.payload["fallback_allowed"], json!(false));
            assert!(second_out.is_empty());

            // Meanwhile, a read-only observer CAN attach concurrently and detach cleanly.
            let (obs_credit_tx, obs_credit_rx) = std::sync::mpsc::channel();
            server_state.lock().unwrap().credit_received_tx = Some(obs_credit_tx);
            let obs_pty = PtyPair::open();
            let obs_master = obs_pty.master;
            let obs_closer = thread::spawn(move || {
                obs_credit_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("observer entered raw mode and returned CREDIT");
                let detach = [DETACH_KEY];
                let _ = unsafe { libc::write(obs_master, detach.as_ptr().cast(), 1) };
            });
            let mut obs_out = Vec::new();
            let observer_resp = handle_attach_with_io(
                &["t7".to_owned(), "--observe".to_owned()],
                None,
                OutputFormat::Json,
                &ctx_concurrent,
                AttachIo {
                    stdin_fd: Some(obs_pty.slave),
                    tty_fd: Some(obs_pty.slave),
                    output: &mut obs_out,
                    install_signals: false,
                },
            );
            obs_closer.join().expect("observer closer");
            assert_eq!(
                observer_resp.exit_code,
                exit_code::OK,
                "concurrent observer should succeed: {}",
                observer_resp.payload
            );
            assert_eq!(observer_resp.payload["data"]["mode"], json!("observe"));

            // Send writer keystrokes including authorized submit (`\r`) and interrupt (`\x03`).
            let input_a = b"echo ok\r";
            let _ = unsafe { libc::write(master_fd, input_a.as_ptr().cast(), input_a.len()) };
            let mut got = Vec::new();
            while got.len() < input_a.len() {
                let chunk = data_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("core receives writer DATA");
                got.extend_from_slice(&chunk);
            }
            assert_eq!(got, input_a);

            let input_b = b"\x03";
            let _ = unsafe { libc::write(master_fd, input_b.as_ptr().cast(), input_b.len()) };
            let chunk_b = data_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("core receives authorized Ctrl-C DATA");
            assert_eq!(chunk_b, input_b);

            // Detach with `ctrl+\` (0x1c): releases lease, sends CLOSE, never kills terminal.
            let detach = [DETACH_KEY];
            let _ = unsafe { libc::write(master_fd, detach.as_ptr().cast(), 1) };
        });

        let mut captured_output = Vec::new();
        let resp = handle_attach_with_io(
            &[
                "t7".to_owned(),
                "--write".to_owned(),
                "--allow-submit".to_owned(),
                "--allow-interrupt".to_owned(),
            ],
            None,
            OutputFormat::Text,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut captured_output,
                install_signals: true,
            },
        );
        driver.join().expect("writer driver");

        assert_eq!(resp.exit_code, exit_code::OK, "payload={}", resp.payload);
        assert_eq!(resp.payload["ok"], json!(true));
        assert_eq!(resp.payload["data"]["mode"], json!("write"));
        assert_eq!(resp.payload["data"]["observe"], json!(false));
        assert_eq!(resp.payload["data"]["write"], json!(true));
        assert_eq!(resp.payload["data"]["lease_released"], json!(true));
        assert_eq!(resp.payload["data"]["input_replayed"], json!(false));
        assert_eq!(resp.payload["data"]["input_bytes"], json!(9));
        assert_eq!(
            resp.payload["data"]["creation_receipt_op_id"],
            json!(receipt_op_id)
        );
        assert_eq!(resp.payload["data"]["detach_reason"], json!("local_detach"));
        assert_eq!(resp.payload["data"]["terminal_killed"], json!(false));
        assert!(resp.stdout.is_empty());
        assert!(resp.stderr.contains("detached from core:t7"));
        assert!(resp.stderr.contains("lease_released=true"));
        assert!(!resp.payload.to_string().contains("echo ok"));
        assert!(
            !resp
                .payload
                .to_string()
                .contains("FIRST_SCREEN_HISTORY_LINE")
        );

        {
            let guard = server.state.lock().unwrap();
            // Exactly 2 attaches: writer #1 (observe=false) + concurrent observer (observe=true).
            // The rejected second writer never reached `terminal.attach`.
            assert_eq!(guard.attach_requests.len(), 2);
            assert_eq!(guard.attach_requests[0]["params"]["observe"], json!(false));
            assert_eq!(guard.attach_requests[1]["params"]["observe"], json!(true));
            let all_data: Vec<u8> = guard
                .received_data_frames
                .iter()
                .flatten()
                .copied()
                .collect();
            assert_eq!(all_data, b"echo ok\r\x03");
            assert!(
                !all_data.contains(&DETACH_KEY),
                "detach key 0x1c must never be forwarded as DATA"
            );
            assert!(guard.received_close, "writer must send CLOSE on ctrl+\\");
            assert!(!guard.terminal_killed, "detach must never kill terminal");
            assert_eq!(guard.terminal_state, "live");
            assert_eq!(guard.received_send_or_keys_rpcs, 0);
        }

        assert!(
            termios_equal(&orig_termios, &pty.termios()),
            "termios must be restored after writer detach"
        );

        // Lease was released on detach: a subsequent writer attach succeeds and detaches cleanly.
        let (reattach_credit_tx, reattach_credit_rx) = std::sync::mpsc::channel();
        server.state.lock().unwrap().credit_received_tx = Some(reattach_credit_tx);
        let pty2 = PtyPair::open();
        let master2 = pty2.master;
        let closer2 = thread::spawn(move || {
            reattach_credit_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("second sequential writer entered raw mode and returned CREDIT");
            let detach = [DETACH_KEY];
            let _ = unsafe { libc::write(master2, detach.as_ptr().cast(), 1) };
        });
        let mut out2 = Vec::new();
        let resp2 = handle_attach_with_io(
            &["t7".to_owned(), "--write".to_owned()],
            None,
            OutputFormat::Json,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty2.slave),
                tty_fd: Some(pty2.slave),
                output: &mut out2,
                install_signals: false,
            },
        );
        closer2.join().expect("closer2");
        assert_eq!(
            resp2.exit_code,
            exit_code::OK,
            "lease should be free after first writer detached: {}",
            resp2.payload
        );
        assert_eq!(resp2.payload["data"]["lease_released"], json!(true));

        drop(server);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn hm_attach_local_writer_refusal_path_blocks_missing_receipt_readonly_stale_unconfirmed_and_no_replay()
     {
        let _env_lock = crate::test_env::lock();
        let _ro = TestEnvVarGuard::remove("HERDR_MCP_READONLY");

        let pty = PtyPair::open();
        let orig_termios = pty.termios();
        let state_dir = temp_state_dir("writer-refusal");

        let server = FakeAttachCoreServer::start("writer-refusal", FakeAttachCoreState::live("t7"));
        let core_id = server.state.lock().unwrap().core_id.clone();
        let created_ms = server.state.lock().unwrap().terminal_created_ms;
        let ctx = HmLocalCoreContext::for_core_socket_with_state_dir(
            server.socket_path.clone(),
            state_dir.clone(),
        );
        let mut out = Vec::new();

        // Case 1: Missing creation receipt (even though fake terminal has labels `herdr.owned=true`)
        // -> `creation_receipt_missing`, `not_delivered`, ZERO `terminal.attach` and ZERO `DATA` frames.
        let no_receipt = handle_attach_with_io(
            &["t7".to_owned(), "--write".to_owned()],
            None,
            OutputFormat::Json,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(no_receipt.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(no_receipt.payload["ok"], json!(false));
        assert_eq!(
            no_receipt.payload["code"],
            json!("creation_receipt_missing")
        );
        assert_eq!(no_receipt.payload["delivery_state"], json!("not_delivered"));
        assert_eq!(no_receipt.payload["fallback_allowed"], json!(false));
        assert!(out.is_empty());
        {
            let guard = server.state.lock().unwrap();
            assert!(
                guard.attach_requests.is_empty(),
                "missing receipt must refuse before terminal.attach"
            );
            assert!(
                guard.received_data_frames.is_empty(),
                "missing receipt must produce zero DATA frames"
            );
        }
        assert!(termios_equal(&orig_termios, &pty.termios()));

        // Seed a valid creation receipt for the remaining write-gate cases.
        seed_creation_receipt(&state_dir, &core_id, "t7", created_ms);

        // Case 2: Global readonly mode (`HERDR_MCP_READONLY=1`) refuses `--write` with zero RPCs.
        {
            let _ro_on = TestEnvVarGuard::set("HERDR_MCP_READONLY", "1");
            let ro_resp = handle_attach_with_io(
                &["t7".to_owned(), "--write".to_owned()],
                None,
                OutputFormat::Json,
                &ctx,
                AttachIo {
                    stdin_fd: Some(pty.slave),
                    tty_fd: Some(pty.slave),
                    output: &mut out,
                    install_signals: false,
                },
            );
            assert_eq!(ro_resp.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
            assert_eq!(ro_resp.payload["code"], json!("readonly_mode"));
            assert_eq!(ro_resp.payload["delivery_state"], json!("not_delivered"));
            assert!(server.state.lock().unwrap().attach_requests.is_empty());
            assert!(termios_equal(&orig_termios, &pty.termios()));
        }

        // Case 3: Stale endpoint_generation in `core_ref_v1` and mismatched `--expected-generation`
        // refuse `--write` pre-flight with `stale_generation`, `not_delivered`, zero attach/DATA.
        let stale_ep_ref =
            format!("core_ref_v1|core|{core_id}|unix:999999:1:2:{core_id}|t7|{created_ms}");
        let stale_ep = handle_attach_with_io(
            &[stale_ep_ref, "--write".to_owned()],
            None,
            OutputFormat::Json,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(stale_ep.exit_code, exit_code::FAILED);
        assert_eq!(stale_ep.payload["code"], json!("stale_generation"));
        assert_eq!(stale_ep.payload["delivery_state"], json!("not_delivered"));

        let bad_gen = handle_attach_with_io(
            &[
                "t7".to_owned(),
                "--write".to_owned(),
                "--expected-generation".to_owned(),
                "unix:1:2:3:wrong-core".to_owned(),
            ],
            None,
            OutputFormat::Json,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(bad_gen.exit_code, exit_code::FAILED);
        assert_eq!(bad_gen.payload["code"], json!("stale_generation"));
        assert_eq!(bad_gen.payload["delivery_state"], json!("not_delivered"));
        assert!(server.state.lock().unwrap().attach_requests.is_empty());

        // Case 4: Unconfirmed submit (`\r`) and unconfirmed interrupt (`\x03`) refuse with
        // `not_delivered`, ZERO DATA frames sent, and lease + TTY cleaned up.
        for (input_byte, expected_code) in [
            (b"\r".as_slice(), "submit_key_authorization_required"),
            (b"\x03".as_slice(), "interrupt_key_authorization_required"),
        ] {
            let (credit_tx, credit_rx) = std::sync::mpsc::channel();
            server.state.lock().unwrap().credit_received_tx = Some(credit_tx);
            let master_fd = pty.master;
            let bytes = input_byte.to_vec();
            let feeder = thread::spawn(move || {
                credit_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("writer entered raw mode and returned CREDIT");
                let _ = unsafe { libc::write(master_fd, bytes.as_ptr().cast(), bytes.len()) };
            });
            let denied = handle_attach_with_io(
                &["t7".to_owned(), "--write".to_owned()],
                None,
                OutputFormat::Json,
                &ctx,
                AttachIo {
                    stdin_fd: Some(pty.slave),
                    tty_fd: Some(pty.slave),
                    output: &mut out,
                    install_signals: false,
                },
            );
            feeder.join().expect("feeder");
            assert_eq!(
                denied.exit_code,
                exit_code::PERMISSION_OR_UNSUPPORTED,
                "payload={}",
                denied.payload
            );
            assert_eq!(denied.payload["code"], json!(expected_code));
            assert_eq!(denied.payload["delivery_state"], json!("not_delivered"));
            assert!(
                server.state.lock().unwrap().received_data_frames.is_empty(),
                "unconfirmed {expected_code} must emit zero DATA frames"
            );
            assert!(termios_equal(&orig_termios, &pty.termios()));
        }

        // Case 5: Unexpected disconnect after sending DATA -> `delivery_state = "unknown"` (exit 4),
        // zero keystroke replay (DATA received exactly once, zero terminal.send/keys), lease released.
        {
            let (credit_tx, credit_rx) = std::sync::mpsc::channel();
            {
                let mut guard = server.state.lock().unwrap();
                guard.drop_after_first_data = true;
                guard.credit_received_tx = Some(credit_tx);
            }
            let master_fd = pty.master;
            let feeder = thread::spawn(move || {
                credit_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("writer entered raw mode and returned CREDIT for disconnect test");
                let msg = b"abc";
                let _ = unsafe { libc::write(master_fd, msg.as_ptr().cast(), msg.len()) };
            });
            let dropped = handle_attach_with_io(
                &["t7".to_owned(), "--write".to_owned()],
                None,
                OutputFormat::Json,
                &ctx,
                AttachIo {
                    stdin_fd: Some(pty.slave),
                    tty_fd: Some(pty.slave),
                    output: &mut out,
                    install_signals: false,
                },
            );
            feeder.join().expect("disconnect feeder");
            assert_eq!(
                dropped.exit_code,
                exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,
                "payload={}",
                dropped.payload
            );
            assert_eq!(dropped.payload["code"], json!("stream_interrupted"));
            assert_eq!(dropped.payload["delivery_state"], json!("unknown"));
            assert_eq!(dropped.payload["retryable"], json!(false));
            assert!(
                dropped.payload["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("no keystrokes were replayed")
            );
            {
                let guard = server.state.lock().unwrap();
                assert_eq!(
                    guard.received_data_frames,
                    vec![b"abc".to_vec()],
                    "must never replay keystrokes after disconnect"
                );
                assert_eq!(guard.received_send_or_keys_rpcs, 0);
            }
            assert!(termios_equal(&orig_termios, &pty.termios()));
        }

        // Case 6: Conflicting CLI flags (`--write --observe`, `--allow-submit` without `--write`)
        // fail closed with `invalid_argument` (exit 2) without touching Core or TTY.
        let conflict = handle_attach_with_io(
            &[
                "t7".to_owned(),
                "--write".to_owned(),
                "--observe".to_owned(),
            ],
            None,
            OutputFormat::Json,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(conflict.exit_code, exit_code::USAGE);
        assert_eq!(conflict.payload["code"], json!("invalid_argument"));

        let misplaced_submit = handle_attach_with_io(
            &["t7".to_owned(), "--allow-submit".to_owned()],
            None,
            OutputFormat::Json,
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
        );
        assert_eq!(misplaced_submit.exit_code, exit_code::USAGE);
        assert_eq!(misplaced_submit.payload["code"], json!("invalid_argument"));
        assert!(termios_equal(&orig_termios, &pty.termios()));

        drop(server);
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
