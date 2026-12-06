//! `hm attach` local observer (H1-A1), single-writer (H1-A2), and stream resume (H1-A5)
//! implementation.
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
//! - Resume scope (H1-A5): on unexpected stream drop while not detached, immediately releases
//!   any writer lease, retries with bounded exponential backoff and total deadline, re-checks
//!   `terminal.get` (`core_id`, `address`, `created_ms`, `state == "live"`), re-attaches with
//!   `resumed: true` + bounded `history` (replacement paint), sends current local size, and prints
//!   one honest gap notice line (`output continuity: not guaranteed`; gap input dropped, zero
//!   keystrokes replayed). Writers re-acquire the lease under A2 receipt rules or fall back to
//!   observe-only. Generation change or finished target stops immediately without re-attaching.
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
pub(crate) const HM_ATTACH_RESUME_DEFAULT_HISTORY: u64 = 100;
pub(crate) const HM_ATTACH_MAX_HISTORY: u64 = HC_TERMINAL_READ_MAX_LINES;

const ATTACH_WRITER_LEASE_KIND: &str = "terminal_core_attach_writer_lease";
const ATTACH_WRITER_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const ATTACH_WRITER_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const MAX_WRITER_INPUT_FRAME_BYTES: usize = 4096;
pub(crate) const MAX_WRITER_INPUT_BYTES_PER_SEC: u64 = 65_536;
pub(crate) const MAX_WRITER_INPUT_BURST_BYTES: u64 = 16_384;
pub(crate) const MAX_WRITER_TOTAL_INPUT_BYTES: u64 = 16 * 1024 * 1024;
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
pub(crate) struct WriterInputRateLimiter {
    tokens: u64,
    origin: Instant,
    last_refill_ms: u64,
    total_bytes: u64,
}

#[cfg(any(unix, test))]
impl WriterInputRateLimiter {
    fn new(now: Instant) -> Self {
        Self {
            tokens: MAX_WRITER_INPUT_BURST_BYTES,
            origin: now,
            last_refill_ms: 0,
            total_bytes: 0,
        }
    }

    pub(crate) fn new_at_ms(now_ms: u64) -> Self {
        Self {
            tokens: MAX_WRITER_INPUT_BURST_BYTES,
            origin: Instant::now(),
            last_refill_ms: now_ms,
            total_bytes: 0,
        }
    }

    fn try_consume(&mut self, bytes: usize, now: Instant) -> Result<(), &'static str> {
        let now_ms = now.saturating_duration_since(self.origin).as_millis() as u64;
        self.try_consume_at_ms(bytes, now_ms)
    }

    pub(crate) fn try_consume_at_ms(
        &mut self,
        bytes: usize,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        if bytes > MAX_WRITER_INPUT_FRAME_BYTES {
            return Err("input frame exceeds maximum single-frame byte limit");
        }
        let elapsed_ms = now_ms.saturating_sub(self.last_refill_ms);
        if elapsed_ms > 0 {
            let refill = elapsed_ms
                .saturating_mul(MAX_WRITER_INPUT_BYTES_PER_SEC)
                .saturating_div(1000);
            if refill > 0 {
                self.tokens = self
                    .tokens
                    .saturating_add(refill)
                    .min(MAX_WRITER_INPUT_BURST_BYTES);
                self.last_refill_ms = now_ms;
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
pub(crate) struct FrameDecoder {
    buf: Vec<u8>,
}

#[cfg(any(unix, test))]
impl FrameDecoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub(crate) fn next_frame(&mut self) -> Result<Option<AttachFrame>, AttachError> {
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
pub(crate) enum CoreAttachTarget {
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
    pub(crate) fn raw(&self) -> &str {
        match self {
            Self::Address { raw, .. } | Self::Ref { raw, .. } => raw,
        }
    }

    pub(crate) fn core_address(&self) -> &str {
        match self {
            Self::Address { address, .. } => address,
            Self::Ref { parsed, .. } => &parsed.address,
        }
    }

    pub(crate) fn parsed_ref(&self) -> Option<&ParsedCoreTerminalRef> {
        match self {
            Self::Address { .. } => None,
            Self::Ref { parsed, .. } => Some(parsed),
        }
    }
}

#[derive(Debug, Clone)]
struct AttachArgs {
    target: CoreAttachTarget,
    remote_device: Option<crate::hm::ResolvedDeviceSelector>,
    write: bool,
    allow_submit: bool,
    allow_interrupt: bool,
    expected_generation: Option<String>,
    history: u64,
    history_explicit: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct AttachError(pub(crate) Box<AttachErrorInner>);

#[derive(Debug, Clone)]
pub(crate) struct AttachErrorInner {
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) delivery_state: &'static str,
    pub(crate) next_step: Option<String>,
    pub(crate) endpoint_identity: Option<String>,
    pub(crate) endpoint_generation: Option<String>,
    pub(crate) object_generation: Option<String>,
}

impl AttachError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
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

    pub(crate) fn with_delivery_state(mut self, delivery_state: &'static str) -> Self {
        self.0.delivery_state = delivery_state;
        self
    }

    pub(crate) fn with_next_step(mut self, step: impl Into<String>) -> Self {
        self.0.next_step = Some(step.into());
        self
    }

    pub(crate) fn with_identity(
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

    /// Crate-visible (not `pub`) so the cross-device tailnet attach front end can
    /// reuse the same error shape on every target, including non-Unix ones that
    /// only ever produce `unsupported_platform`.
    pub(crate) fn into_response(self, target: Option<&str>, format: OutputFormat) -> HmResponse {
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
pub(crate) struct TerminalFacts {
    pub(crate) address: String,
    state: String,
    pub(crate) created_ms: u64,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) screen: String,
    reason: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct AttachSessionOutcome {
    pub(crate) address: String,
    pub(crate) write_mode: bool,
    pub(crate) allow_submit: bool,
    pub(crate) allow_interrupt: bool,
    pub(crate) stream_id: Option<String>,
    pub(crate) creation_receipt_op_id: Option<String>,
    pub(crate) lease_released: bool,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    endpoint_generation_changed: bool,
    previous_endpoint_generation: Option<String>,
    pub(crate) object_generation: String,
    pub(crate) terminal_ref: String,
    pub(crate) channel: u32,
    pub(crate) history_requested: u64,
    pub(crate) remote_cols: u16,
    pub(crate) remote_rows: u16,
    pub(crate) local_cols: u16,
    pub(crate) local_rows: u16,
    pub(crate) resize_notifications: bool,
    resize_events: u64,
    local_resize_events: u64,
    pub(crate) writer_resize_frames: u64,
    facts_events: u64,
    pub(crate) output_frames: u64,
    pub(crate) output_bytes: u64,
    pub(crate) input_frames: u64,
    pub(crate) input_bytes: u64,
    pub(crate) screen: String,
    detach_reason: String,
    resume: ResumeMetrics,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct ResumeMetrics {
    resume_count: u64,
    resume_attempts: u64,
    resume_history_requested: Option<u64>,
    dropped_gap_input_bytes: u64,
    fell_back_to_observe: bool,
    observe_fallback_reason: Option<String>,
    prior_in_flight_input_unknown: bool,
    gap_notices: Vec<String>,
}

#[cfg(unix)]
#[derive(Debug, Clone)]
pub(crate) struct ResumePolicy {
    pub(crate) max_attempts: u32,
    pub(crate) initial_backoff: Duration,
    pub(crate) max_backoff: Duration,
    pub(crate) total_deadline: Duration,
    pub(crate) default_resume_history: u64,
}

#[cfg(unix)]
impl Default for ResumePolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(2),
            total_deadline: Duration::from_secs(15),
            default_resume_history: HM_ATTACH_RESUME_DEFAULT_HISTORY,
        }
    }
}

#[cfg(unix)]
pub(crate) trait ResumeClock {
    fn now(&self) -> Duration;
    fn sleep_backoff(
        &mut self,
        delay: Duration,
        stdin_fd: Option<RawFd>,
        wake_fd: Option<RawFd>,
        drain: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String>;
}

#[cfg(unix)]
struct SystemResumeClock(Instant);

#[cfg(unix)]
impl ResumeClock for SystemResumeClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep_backoff(
        &mut self,
        delay: Duration,
        stdin_fd: Option<RawFd>,
        wake_fd: Option<RawFd>,
        drain: &mut dyn FnMut() -> Result<(), String>,
    ) -> Result<(), String> {
        let deadline = Instant::now() + delay;
        loop {
            drain()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            let mut fds: Vec<libc::pollfd> = [stdin_fd, wake_fd]
                .into_iter()
                .flatten()
                .map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            if fds.is_empty() {
                std::thread::sleep(remaining);
                return Ok(());
            }
            let ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
            // SAFETY: `fds` is a valid contiguous slice of `libc::pollfd`.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) } < 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                return Ok(());
            }
        }
    }
}

#[cfg(unix)]
#[derive(Default)]
pub(crate) struct ResumeOptions<'a> {
    pub(crate) notice_output: Option<&'a mut dyn Write>,
    pub(crate) policy: ResumePolicy,
    pub(crate) clock: Option<&'a mut dyn ResumeClock>,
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
        let mut stderr = std::io::stderr();
        let mut sink = std::io::sink();
        let (writer, notice_output): (&mut dyn Write, Option<&mut dyn Write>) = match format {
            OutputFormat::Text => (&mut stdout, Some(&mut stderr)),
            OutputFormat::Json => (&mut sink, None),
        };
        let io = AttachIo {
            stdin_fd: Some(libc::STDIN_FILENO),
            tty_fd: Some(libc::STDIN_FILENO),
            output: writer,
            install_signals: true,
        };
        handle_attach_with_io_and_resume(
            rest,
            on_device,
            format,
            ctx,
            io,
            ResumeOptions {
                notice_output,
                ..ResumeOptions::default()
            },
        )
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

/// Attach I/O handles passed in by the caller (stdin/tty fds or test fakes).
///
/// The descriptor slots only exist on Unix: `hm attach` itself is Unix-only, and
/// non-Unix targets only reach the `unsupported_platform` path, which still takes
/// this value so the cross-device call chain keeps one signature on every target.
pub(crate) struct AttachIo<'a> {
    #[cfg(unix)]
    pub(crate) stdin_fd: Option<RawFd>,
    #[cfg(unix)]
    pub(crate) tty_fd: Option<RawFd>,
    pub(crate) output: &'a mut dyn Write,
    pub(crate) install_signals: bool,
}

#[cfg(all(test, unix))]
pub(crate) fn handle_attach_with_io(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
    io: AttachIo<'_>,
) -> HmResponse {
    handle_attach_with_io_and_resume(rest, on_device, format, ctx, io, ResumeOptions::default())
}

#[cfg(unix)]
pub(crate) fn handle_attach_with_io_and_resume(
    rest: &[String],
    on_device: Option<&str>,
    format: OutputFormat,
    ctx: &HmLocalCoreContext,
    io: AttachIo<'_>,
    resume: ResumeOptions<'_>,
) -> HmResponse {
    let parsed_args = match parse_attach_args(rest, on_device) {
        Ok(args) => args,
        Err(err) => return err.into_response(None, format),
    };
    if let Some(device) = parsed_args.remote_device.as_ref() {
        return crate::hm_attach_tailnet::handle_remote_attach(
            device,
            &parsed_args.target,
            parsed_args.write,
            parsed_args.allow_submit,
            parsed_args.allow_interrupt,
            parsed_args.history,
            parsed_args.expected_generation.as_deref(),
            format,
            ctx,
            io,
        );
    }
    let target_label = parsed_args.target.raw().to_owned();

    let socket_path = match resolve_local_core_socket(ctx) {
        Ok(path) => path,
        Err(err) => return err.into_response(Some(&target_label), format),
    };

    match run_local_attach(socket_path, ctx, &parsed_args, io, resume) {
        Ok(outcome) => build_success_response(&outcome, format),
        Err(err) => err.into_response(Some(&target_label), format),
    }
}

pub(crate) fn sanitize_for_message(raw: &str) -> String {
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

    let remote_device = parsed.resolved_device();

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
        remote_device,
        write: seen_write,
        allow_submit,
        allow_interrupt,
        expected_generation,
        history: history.unwrap_or(HM_ATTACH_DEFAULT_HISTORY),
        history_explicit: history.is_some(),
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
                    "terminal '{}' changed generation or was replaced (created_ms {} != {})",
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
    build_attach_success_response(outcome, &canonical, "local_core", None, format)
}

pub(crate) fn build_attach_success_response(
    outcome: &AttachSessionOutcome,
    canonical: &str,
    transport: &str,
    extra_data: Option<&dyn Fn(&mut Value)>,
    format: OutputFormat,
) -> HmResponse {
    let resume_suffix = if outcome.resume.resume_count > 0 {
        format!(
            ", resumed_count={}, dropped_gap_input_bytes={}, fell_back_to_observe={}",
            outcome.resume.resume_count,
            outcome.resume.dropped_gap_input_bytes,
            outcome.resume.fell_back_to_observe
        )
    } else {
        String::new()
    };
    let notice = if outcome.write_mode {
        format!(
            "[hm attach: detached from {canonical} (writer, transport={transport}, object_generation={}, screen={}, output_continuity=not_guaranteed, lease_released={}, input_replayed=false, reason={}, terminal_killed=false{resume_suffix})]",
            outcome.object_generation,
            outcome.screen,
            outcome.lease_released,
            outcome.detach_reason
        )
    } else {
        format!(
            "[hm attach: detached from {canonical} (observe-only, transport={transport}, object_generation={}, screen={}, output_continuity=not_guaranteed, reason={}, terminal_killed=false{resume_suffix})]",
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
    data.insert("transport".to_owned(), json!(transport));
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
    if let Value::Object(map) = serde_json::to_value(&outcome.resume).unwrap_or_default() {
        data.extend(map);
    }
    data.insert("screen".to_owned(), json!(outcome.screen));
    data.insert("output_continuity".to_owned(), json!("not_guaranteed"));
    data.insert("detach_reason".to_owned(), json!(outcome.detach_reason));
    data.insert("terminal_killed".to_owned(), json!(false));

    let mut data_val = Value::Object(data);
    if let Some(f) = extra_data {
        f(&mut data_val);
    }
    let raw = json!({
        "ok": true,
        "runtime": "core",
        "endpoint_identity": outcome.endpoint_identity,
        "endpoint_generation": outcome.endpoint_generation,
        "object_generation": outcome.object_generation,
        "message": notice,
        "data": data_val,
    });
    let mut response = project_tool_response("attach", Some(canonical), raw, format);
    if format == OutputFormat::Text {
        // Raw PTY bytes were already streamed directly to stdout; place the
        // detach notice on stderr so piped or interactive stdout stays clean.
        response.stdout.clear();
        response.stderr = format!("\n{notice}\n");
    }
    response
}

#[cfg(unix)]
pub(crate) struct FramedCoreSession {
    pub(crate) stream: UnixStream,
    socket_path: std::path::PathBuf,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    methods: HashSet<String>,
    next_id: u64,
    pub(crate) decoder: FrameDecoder,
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
enum AttachTransport {
    Local(FramedCoreSession),
    Tcp {
        stream: std::net::TcpStream,
        decoder: FrameDecoder,
    },
}

#[cfg(unix)]
impl AttachTransport {
    fn raw_fd(&self) -> RawFd {
        match self {
            Self::Local(s) => s.stream.as_raw_fd(),
            Self::Tcp { stream, .. } => stream.as_raw_fd(),
        }
    }
    fn read_bytes(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Local(s) => s.stream.read(buf),
            Self::Tcp { stream, .. } => stream.read(buf),
        }
    }
    fn decoder(&mut self) -> &mut FrameDecoder {
        match self {
            Self::Local(s) => &mut s.decoder,
            Self::Tcp { decoder, .. } => decoder,
        }
    }
    fn send_frame_nonblocking(
        &mut self,
        ch: u32,
        kind: u8,
        payload: &[u8],
    ) -> Result<(), AttachError> {
        match self {
            Self::Local(s) => s.send_frame_nonblocking(ch, kind, payload),
            Self::Tcp { stream, .. } => {
                let enc = encode_frame(ch, kind, payload)
                    .map_err(|m| AttachError::new("internal_error", m))?;
                write_all_nonblocking(stream, &enc, ATTACH_WRITE_TIMEOUT).map_err(|e| {
                    AttachError::new("stream_interrupted", format!("frame write failed: {e}"))
                })
            }
        }
    }
    fn send_close_best_effort(&mut self, ch: u32) {
        let _ = self.send_frame_nonblocking(ch, FRAME_KIND_CLOSE, &[]);
    }
    fn shutdown_write_and_wait_eof(&mut self, timeout: Duration) {
        if let Self::Tcp { stream, .. } = self {
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let dl = Instant::now() + timeout;
            let mut drain = [0u8; 512];
            loop {
                match stream.read(&mut drain) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        let rem = dl.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let mut pfd = libc::pollfd {
                            fd: stream.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let ms = rem.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
                        if unsafe { libc::poll(&mut pfd, 1, ms) } <= 0 {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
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
pub(crate) fn write_all_nonblocking<S: Write + AsRawFd>(
    stream: &mut S,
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
pub(crate) fn query_tty_size(fd: Option<RawFd>) -> (u16, u16) {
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
pub(crate) fn check_writer_readonly() -> Result<(), AttachError> {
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
pub(crate) struct WriterLeaseGuard {
    store: StateStore,
    caller: String,
    device_id: String,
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
    #[allow(clippy::too_many_arguments)]
    fn acquire(
        mut store: StateStore,
        endpoint_identity: &str,
        endpoint_generation: &str,
        object_generation: &str,
        address: &str,
        creation_receipt_op_id: &str,
        idle_timeout: Duration,
        stream_id_override: Option<String>,
        caller: &str,
        device_id: &str,
    ) -> Result<Self, AttachError> {
        let stream_id = match stream_id_override {
            Some(id) => id,
            None => generate_attach_stream_id()?,
        };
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
                    caller,
                    device_id,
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
                    caller: caller.to_owned(),
                    device_id: device_id.to_owned(),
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

    pub(crate) fn creation_receipt_op_id(&self) -> &str {
        &self.creation_receipt_op_id
    }

    #[allow(clippy::too_many_arguments)]
    fn metadata_json(
        caller: &str,
        device_id: &str,
        stream_id: &str,
        object_generation: &str,
        endpoint_generation: &str,
        creation_receipt_op_id: &str,
        started_at_ms: i64,
        idle_deadline_ms: i64,
    ) -> String {
        // Non-secret audit/lease metadata only; never store keyboard or screen payloads.
        json!({
            "caller": caller,
            "device_id": device_id,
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

    pub(crate) fn renew_if_needed(&mut self, now: Instant) -> Result<(), AttachError> {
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
            &self.caller,
            &self.device_id,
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

    pub(crate) fn release(&mut self) -> bool {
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
fn drain_gap_input_and_signals(
    io: &AttachIo<'_>,
    signal_guard: Option<&SignalGuard>,
    outcome: &mut AttachSessionOutcome,
) -> Result<(), String> {
    if let Some(guard) = signal_guard {
        guard.drain_wake_pipe();
        if guard.take_winch() {
            let (cols, rows) = query_tty_size(io.tty_fd);
            outcome.local_resize_events = outcome.local_resize_events.saturating_add(1);
            (outcome.local_cols, outcome.local_rows) = (cols, rows);
        }
        if let Some(sig_reason) = guard.take_term_reason() {
            return Err(sig_reason.to_owned());
        }
    }
    let Some(fd) = io.stdin_fd else {
        return Ok(());
    };
    let mut buf = [0u8; MAX_WRITER_INPUT_FRAME_BYTES];
    // Bound per-call drain iterations so continuous stdin flood cannot starve reconnect.
    for _ in 0..64 {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` is a valid single `libc::pollfd` with non-blocking timeout 0.
        if unsafe { libc::poll(&mut pfd, 1, 0) } <= 0
            || (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) == 0
        {
            break;
        }
        // SAFETY: `fd` is reported ready by `poll`; `buf` is valid writable storage.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            if n < 0
                && matches!(
                    std::io::Error::last_os_error().kind(),
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
                )
            {
                break;
            }
            return Err("stdin_eof".to_owned());
        }
        let bytes = &buf[..(n as usize)];
        let is_detach = bytes.contains(&DETACH_KEY);
        // Input typed during the gap is dropped and NEVER buffered or replayed.
        outcome.resume.dropped_gap_input_bytes = outcome
            .resume
            .dropped_gap_input_bytes
            .saturating_add((bytes.len() - usize::from(is_detach)) as u64);
        if is_detach {
            return Err("local_detach".to_owned());
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) struct AttachedStream {
    pub(crate) session: FramedCoreSession,
    pub(crate) channel: u32,
    pub(crate) facts: TerminalFacts,
    pub(crate) resize_notifications: bool,
    pub(crate) write_mode: bool,
    pub(crate) writer_lease: Option<WriterLeaseGuard>,
    observe_fallback_reason: Option<String>,
    history_used: u64,
}

#[cfg(unix)]
pub(crate) struct TailnetCoreOpenOpts {
    pub(crate) target: CoreAttachTarget,
    pub(crate) expected_generation: Option<String>,
    pub(crate) write: bool,
    pub(crate) allow_submit: bool,
    pub(crate) allow_interrupt: bool,
    pub(crate) history: u64,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) state_db_path: Option<std::path::PathBuf>,
    pub(crate) stream_id: Option<String>,
    pub(crate) caller_id: String,
    pub(crate) target_device_id: String,
}

#[cfg(unix)]
struct LeaseOpenOverrides<'a> {
    state_db_path: Option<&'a Path>,
    stream_id: Option<String>,
    caller: &'a str,
    device_id: &'a str,
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn open_attached_stream(
    socket_path: &Path,
    ctx: &HmLocalCoreContext,
    args: &AttachArgs,
    pinned: Option<&ParsedCoreTerminalRef>,
    want_write: bool,
    history: u64,
    (cols, rows): (u16, u16),
    timeout: Duration,
    lease_overrides: Option<LeaseOpenOverrides<'_>>,
) -> Result<AttachedStream, AttachError> {
    let is_resume = pinned.is_some();
    if !is_resume && want_write {
        check_writer_readonly()?;
    }
    let mut session = FramedCoreSession::connect(socket_path, timeout)?;
    let (ep_id, ep_gen) = (
        session.endpoint_identity.clone(),
        session.endpoint_generation.clone(),
    );
    let with_ep = |err: AttachError, obj_gen: Option<String>| {
        err.with_identity(Some(ep_id.clone()), Some(ep_gen.clone()), obj_gen)
    };

    let resume_target = pinned.map(|pin| {
        let mut parsed = pin.clone();
        parsed.endpoint_generation = session.endpoint_generation.clone();
        CoreAttachTarget::Ref {
            raw: pin.address.clone(),
            parsed,
        }
    });
    let active_target = resume_target.as_ref().unwrap_or(&args.target);

    if let Some(expected_ref) = active_target.parsed_ref() {
        let stale = if expected_ref.endpoint_identity != session.endpoint_identity {
            Some((
                format!(
                    "core_ref_v1 endpoint identity '{}' does not match local Core '{}'",
                    sanitize_for_message(&expected_ref.endpoint_identity),
                    sanitize_for_message(&session.endpoint_identity)
                ),
                "Re-fetch the current terminal reference via 'hm ls' or 'hm get' before attaching.",
            ))
        } else if !is_resume
            && want_write
            && expected_ref.endpoint_generation != session.endpoint_generation
        {
            Some((
                "core_ref_v1 endpoint_generation is stale after Core restart; refusing write attach"
                    .to_owned(),
                "Re-fetch the current terminal reference via 'hm ls' or 'hm get' before attaching with '--write'.",
            ))
        } else {
            None
        };
        if let Some((msg, step)) = stale {
            return Err(
                with_ep(AttachError::new("stale_generation", msg), None).with_next_step(step)
            );
        }
    }

    let pre_facts = if session.methods.contains("terminal.get") {
        let get_raw = session.framed_rpc_call(
            "terminal.get",
            json!({ "terminal": active_target.core_address() }),
        )?;
        let facts = parse_terminal_facts(&get_raw)?;
        validate_live_and_ref(
            &facts,
            active_target,
            &session.endpoint_identity,
            &session.endpoint_generation,
            !is_resume && want_write,
            args.expected_generation.as_deref(),
        )?;
        Some(facts)
    } else if want_write || is_resume {
        return Err(with_ep(
            AttachError::new(
                "runtime_capability_unsupported",
                "herdr-core hello.methods did not advertise 'terminal.get', required to verify terminal identity before attach",
            ),
            pinned.map(|p| format!("{}:{}:{}", p.endpoint_identity, p.address, p.created_ms)),
        ));
    } else {
        None
    };

    let (effective_write, writer_lease, observe_fallback_reason) = if want_write {
        let Some(ref facts) = pre_facts else {
            return Err(AttachError::new(
                "internal_error",
                "missing pre-flight terminal facts for writer attach",
            ));
        };
        let obj_gen = format!(
            "{}:{}:{}",
            session.endpoint_identity, facts.address, facts.created_ms
        );
        let acquire = || -> Result<WriterLeaseGuard, AttachError> {
            check_writer_readonly()?;
            if let Some(expected_ref) = args.target.parsed_ref()
                && expected_ref.endpoint_generation != session.endpoint_generation
            {
                return Err(with_ep(
                    AttachError::new(
                        "stale_generation",
                        "core_ref_v1 endpoint_generation is stale after Core restart; refusing write attach",
                    ),
                    Some(obj_gen.clone()),
                )
                .with_next_step(
                    "Re-fetch the current terminal reference via 'hm ls' or 'hm get' before attaching with '--write'.",
                ));
            }
            let store_res = match lease_overrides.as_ref().and_then(|o| o.state_db_path) {
                Some(path) => StateStore::open(path),
                None => ctx.open_state_store(),
            };
            let store = store_res.map_err(|error| {
                with_ep(
                    AttachError::new(
                        "state_store_unavailable",
                        format!("cannot open local runtime state store: {error}"),
                    ),
                    Some(obj_gen.clone()),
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
                    return Err(with_ep(
                        AttachError::new(
                            "creation_receipt_missing",
                            format!(
                                "refusing '--write' attach to core terminal '{}': no matching runtime creation receipt for (core_id={}, address={}, created_ms={}); labels never authorize writes",
                                sanitize_for_message(&facts.address),
                                sanitize_for_message(&session.endpoint_identity),
                                sanitize_for_message(&facts.address),
                                facts.created_ms
                            ),
                        ),
                        Some(obj_gen.clone()),
                    )
                    .with_next_step(
                        "Re-run without '--write' (or with '--observe') to attach read-only; create a writable terminal with 'hm run --cwd <dir> -- <cmd...>'.",
                    ));
                }
                Err(error) => {
                    return Err(with_ep(
                        AttachError::new(
                            "state_store_unavailable",
                            format!("cannot verify runtime creation receipt: {error}"),
                        ),
                        Some(obj_gen.clone()),
                    ));
                }
            };
            check_writer_readonly()?;
            let (sid_ovr, caller, dev_id) = match lease_overrides.as_ref() {
                Some(o) => (o.stream_id.clone(), o.caller, o.device_id),
                None => (None, "local_hm_cli", "local"),
            };
            WriterLeaseGuard::acquire(
                store,
                &session.endpoint_identity,
                &session.endpoint_generation,
                &obj_gen,
                &facts.address,
                &receipt.op_id,
                ATTACH_WRITER_IDLE_TIMEOUT,
                sid_ovr,
                caller,
                dev_id,
            )
        };
        match acquire() {
            Ok(lease) => (true, Some(lease), None),
            Err(err) if is_resume => (false, None, Some(err.0.code)),
            Err(err) => return Err(err),
        }
    } else {
        (false, None, None)
    };

    let attach_raw = session.framed_rpc_call(
        "terminal.attach",
        json!({
            "terminal": active_target.core_address(),
            "rows": rows,
            "cols": cols,
            "history": history,
            "observe": !effective_write,
            "resize_notifications": true,
            "resumed": is_resume,
            "display": { "bg": null, "cell": null, "cursor": null, "fg": null },
            "caller": null
        }),
    )?;

    let bad_resp = |msg: String| AttachError::new("invalid_runtime_response", msg);
    let channel_u64 = attach_raw
        .get("channel")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            bad_resp("herdr-core terminal.attach response missing integer 'channel'".into())
        })?;
    let channel = u32::try_from(channel_u64)
        .ok()
        .filter(|ch| *ch != CONTROL_CHANNEL)
        .ok_or_else(|| {
            bad_resp(format!(
                "herdr-core terminal.attach returned invalid stream channel {channel_u64}"
            ))
        })?;
    let resize_notifications = attach_raw
        .get("resize_notifications")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let facts = (|| -> Result<TerminalFacts, AttachError> {
        let terminal_val = attach_raw
            .get("terminal")
            .ok_or_else(|| bad_resp("herdr-core terminal.attach response missing 'terminal' facts".into()))?;
        let facts = parse_terminal_facts(terminal_val)?;
        validate_live_and_ref(
            &facts,
            active_target,
            &session.endpoint_identity,
            &session.endpoint_generation,
            !is_resume && effective_write,
            args.expected_generation.as_deref(),
        )?;
        if (effective_write || is_resume)
            && let Some(ref expected_pre) = pre_facts
            && (facts.address != expected_pre.address || facts.created_ms != expected_pre.created_ms)
        {
            return Err(with_ep(
                AttachError::new(
                    "stale_generation",
                    format!(
                        "terminal '{}' changed generation between pre-flight and attach ({} != {}); refusing stream",
                        sanitize_for_message(&expected_pre.address),
                        facts.created_ms,
                        expected_pre.created_ms
                    ),
                ),
                Some(format!("{}:{}:{}", session.endpoint_identity, facts.address, facts.created_ms)),
            ));
        }
        Ok(facts)
    })()
    .inspect_err(|_| {
        let _ = session.stream.set_nonblocking(true);
        session.send_close_best_effort(channel);
    })?;

    session.stream.set_nonblocking(true).map_err(|error| {
        session.send_close_best_effort(channel);
        AttachError::new(
            "stream_interrupted",
            format!("failed to switch attach socket to non-blocking mode: {error}"),
        )
    })?;

    Ok(AttachedStream {
        session,
        channel,
        facts,
        resize_notifications,
        write_mode: effective_write,
        writer_lease,
        observe_fallback_reason,
        history_used: history,
    })
}

#[cfg(unix)]
pub(crate) fn open_local_core_for_tailnet(
    socket_path: &Path,
    opts: TailnetCoreOpenOpts,
) -> Result<AttachedStream, AttachError> {
    let args = AttachArgs {
        target: opts.target,
        remote_device: None,
        write: opts.write,
        allow_submit: opts.allow_submit,
        allow_interrupt: opts.allow_interrupt,
        expected_generation: opts.expected_generation,
        history: opts.history,
        history_explicit: opts.history > 0,
    };
    let ctx = HmLocalCoreContext::from_process();
    let overrides = opts.write.then_some(LeaseOpenOverrides {
        state_db_path: opts.state_db_path.as_deref(),
        stream_id: opts.stream_id,
        caller: &opts.caller_id,
        device_id: &opts.target_device_id,
    });
    open_attached_stream(
        socket_path,
        &ctx,
        &args,
        None,
        opts.write,
        opts.history,
        (opts.cols, opts.rows),
        ATTACH_HANDSHAKE_TIMEOUT,
        overrides,
    )
}

#[cfg(unix)]
fn format_gap_notice(
    address: &str,
    screen: &str,
    write_mode: bool,
    observe_fallback_reason: Option<&str>,
    prior_in_flight_input_unknown: bool,
    dropped_gap_input_bytes: u64,
    attempts: u32,
) -> String {
    let screen_note = if screen == "inexact" {
        "screen=inexact (older history may be missing after core crash)".to_owned()
    } else {
        format!("screen={}", sanitize_for_message(screen))
    };
    let mode_note = match observe_fallback_reason {
        Some(r) => format!(
            "writer lease re-acquisition failed ({}): fell back to observe-only",
            sanitize_for_message(r)
        ),
        None if write_mode => "mode=write".to_owned(),
        None => "mode=observe".to_owned(),
    };
    let input_note = if dropped_gap_input_bytes > 0 {
        format!(
            "input during the gap dropped ({dropped_gap_input_bytes} bytes discarded, no keystrokes replayed)"
        )
    } else {
        "input during the gap dropped, no keystrokes replayed".to_owned()
    };
    let inflight = if prior_in_flight_input_unknown {
        "; prior in-flight input delivery: unknown (not replayed)"
    } else {
        ""
    };
    format!(
        "[hm attach: resumed core:{} after stream drop (replacement paint; output continuity: not guaranteed — output during the gap may be missing; {input_note}{inflight}; {screen_note}; {mode_note}; attempts={attempts})]",
        sanitize_for_message(address)
    )
}

#[cfg(unix)]
enum ResumeResult {
    Resumed(Box<AttachedStream>, u32, u64),
    Detached(String),
    Failed(AttachError),
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn attempt_resume(
    socket_path: &Path,
    ctx: &HmLocalCoreContext,
    args: &AttachArgs,
    policy: &ResumePolicy,
    clock: &mut dyn ResumeClock,
    pinned: &ParsedCoreTerminalRef,
    io: &AttachIo<'_>,
    signal_guard: Option<&SignalGuard>,
    outcome: &mut AttachSessionOutcome,
) -> ResumeResult {
    let gap_start = clock.now();
    let gap_dropped_before = outcome.resume.dropped_gap_input_bytes;
    let max_attempts = policy.max_attempts.max(1);
    let resume_history = if args.history_explicit {
        args.history
    } else {
        policy.default_resume_history
    }
    .min(HM_ATTACH_MAX_HISTORY);
    let mut next_backoff = policy.initial_backoff;
    let mut attempt = 0u32;
    let mut last_err: Option<AttachError> = None;
    let mut deadline_reached = false;
    let wake_fd = signal_guard.map(SignalGuard::wake_fd);
    let rem = |c: &dyn ResumeClock| {
        policy
            .total_deadline
            .saturating_sub(c.now().saturating_sub(gap_start))
    };

    loop {
        if let Err(reason) = drain_gap_input_and_signals(io, signal_guard, outcome) {
            return ResumeResult::Detached(reason);
        }
        if attempt >= max_attempts {
            break;
        }
        if attempt > 0 {
            let left = rem(clock);
            if left.is_zero() || left <= next_backoff {
                deadline_reached = true;
                break;
            }
            let delay = next_backoff;
            next_backoff = next_backoff.saturating_mul(2).min(policy.max_backoff);
            let mut drain = || drain_gap_input_and_signals(io, signal_guard, outcome);
            if let Err(reason) = clock.sleep_backoff(delay, io.stdin_fd, wake_fd, &mut drain) {
                return ResumeResult::Detached(reason);
            }
            if rem(clock).is_zero() {
                deadline_reached = true;
                break;
            }
        }
        let left = rem(clock);
        let timeout = if left.is_zero() {
            ATTACH_HANDSHAKE_TIMEOUT
        } else {
            ATTACH_HANDSHAKE_TIMEOUT.min(left)
        };

        attempt += 1;
        outcome.resume.resume_attempts = outcome.resume.resume_attempts.saturating_add(1);
        let (cols, rows) = query_tty_size(io.tty_fd);
        (outcome.local_cols, outcome.local_rows) = (cols, rows);

        match open_attached_stream(
            socket_path,
            ctx,
            args,
            Some(pinned),
            outcome.write_mode,
            resume_history,
            (cols, rows),
            timeout,
            None,
        ) {
            Ok(mut stream) => {
                // Per §10.4 + §10.1: writer sends current local size after re-attach (`resumed: true`
                // defers size application); observers never send RESIZE frames.
                if stream.write_mode {
                    let payload = encode_resize_payload(cols, rows);
                    if let Err(err) = stream.session.send_frame_nonblocking(
                        stream.channel,
                        FRAME_KIND_RESIZE,
                        &payload,
                    ) {
                        stream.session.send_close_best_effort(stream.channel);
                        last_err = Some(err);
                        continue;
                    }
                    outcome.writer_resize_frames = outcome.writer_resize_frames.saturating_add(1);
                }
                if let Err(reason) = drain_gap_input_and_signals(io, signal_guard, outcome) {
                    stream.session.send_close_best_effort(stream.channel);
                    return ResumeResult::Detached(reason);
                }
                let dropped_in_gap = outcome
                    .resume
                    .dropped_gap_input_bytes
                    .saturating_sub(gap_dropped_before);
                return ResumeResult::Resumed(Box::new(stream), attempt, dropped_in_gap);
            }
            Err(mut err) => {
                let retryable = matches!(
                    err.0.code.as_str(),
                    "herdr_core_unreachable"
                        | "herdr_core_transport_error"
                        | "herdr_core_eof"
                        | "core_timeout"
                        | "unavailable"
                        | "stream_interrupted"
                );
                if !retryable {
                    if outcome.resume.prior_in_flight_input_unknown {
                        err = err.with_delivery_state("unknown");
                    }
                    if !err.0.message.contains("no keystrokes were replayed") {
                        err.0.message.push_str("; no keystrokes were replayed");
                    }
                    if err.0.endpoint_identity.is_none() {
                        err = err.with_identity(
                            Some(outcome.endpoint_identity.clone()),
                            Some(outcome.endpoint_generation.clone()),
                            Some(outcome.object_generation.clone()),
                        );
                    }
                    return ResumeResult::Failed(err);
                }
                last_err = Some(err);
            }
        }
    }

    let detail = last_err
        .as_ref()
        .map(|e| format!("{}: {}", e.0.code, e.0.message))
        .unwrap_or_else(|| "herdr-core unreachable".to_owned());
    let budget = if deadline_reached {
        format!(
            "resume deadline ({}ms) reached after {attempt} attempt(s)",
            policy.total_deadline.as_millis()
        )
    } else {
        format!("exhausted {attempt}/{max_attempts} resume attempt(s)")
    };
    let (delivery, in_flight, next_step) = if outcome.resume.prior_in_flight_input_unknown {
        (
            "unknown",
            "in-flight input delivery is unknown and ",
            "Inspect terminal state via 'hm read' before re-attaching; no keystrokes were replayed.",
        )
    } else {
        (
            "not_delivered",
            "",
            "Verify herdr-core is running and re-run 'hm attach' after checking 'hm ls'; no keystrokes were replayed.",
        )
    };
    ResumeResult::Failed(
        AttachError::new(
            "stream_interrupted",
            format!(
                "herdr-core attach stream dropped and resume failed ({budget}; last error: {detail}); {in_flight}no keystrokes were replayed"
            ),
        )
        .with_delivery_state(delivery)
        .with_identity(
            Some(outcome.endpoint_identity.clone()),
            Some(outcome.endpoint_generation.clone()),
            Some(outcome.object_generation.clone()),
        )
        .with_next_step(next_step),
    )
}

#[cfg(unix)]
fn emit_gap_notice(pending: &mut Option<String>, out: &mut Option<&mut dyn Write>, raw_tty: bool) {
    if let (Some(notice), Some(w)) = (pending.take(), out.as_deref_mut()) {
        let _ = write!(w, "{notice}{}", if raw_tty { "\r\n" } else { "\n" });
        let _ = w.flush();
    }
}

#[cfg(unix)]
impl AttachSessionOutcome {
    /// Decodes buffered attach frames; returns `Ok(true)` if the stream dropped (credit write
    /// failed) or sets `detach_reason` on `FRAME_KIND_CLOSE`.
    #[allow(clippy::too_many_arguments)]
    fn decode_frames(
        &mut self,
        session: &mut AttachTransport,
        output: &mut dyn Write,
        notice_output: &mut Option<&mut dyn Write>,
        pending_gap_notice: &mut Option<String>,
        raw_tty: bool,
        writer_sent_input: bool,
        detach_reason: &mut Option<String>,
    ) -> Result<bool, AttachError> {
        while let Some(frame) = session.decoder().next_frame()? {
            if frame.channel == CONTROL_CHANNEL || frame.channel != self.channel {
                continue;
            }
            match frame.kind {
                FRAME_KIND_DATA if !frame.payload.is_empty() => {
                    let mut io_err = |op: &str, error: std::io::Error| {
                        session.send_close_best_effort(self.channel);
                        let mut err = AttachError::new(
                            "stream_interrupted",
                            format!("failed to {op}: {error}"),
                        );
                        if writer_sent_input {
                            err = err.with_delivery_state("unknown");
                        }
                        err
                    };
                    output
                        .write_all(&frame.payload)
                        .map_err(|e| io_err("write terminal output", e))?;
                    output
                        .flush()
                        .map_err(|e| io_err("flush terminal output", e))?;
                    self.output_frames = self.output_frames.saturating_add(1);
                    self.output_bytes =
                        self.output_bytes.saturating_add(frame.payload.len() as u64);
                    // Emit gap notice right after replacement paint so clear-screen ANSI doesn't erase it.
                    emit_gap_notice(pending_gap_notice, notice_output, raw_tty);
                    let credit = u32::try_from(frame.payload.len()).unwrap_or(u32::MAX);
                    if session
                        .send_frame_nonblocking(
                            self.channel,
                            FRAME_KIND_CREDIT,
                            &encode_credit_payload(credit),
                        )
                        .is_err()
                    {
                        return Ok(true);
                    }
                }
                FRAME_KIND_DATA => {}
                FRAME_KIND_RESIZE => {
                    let Some((cols, rows)) = parse_resize_payload(&frame.payload) else {
                        session.send_close_best_effort(self.channel);
                        return Err(AttachError::new(
                            "invalid_runtime_response",
                            format!(
                                "herdr-core sent malformed RESIZE frame ({} bytes, expected 4)",
                                frame.payload.len()
                            ),
                        ));
                    };
                    self.remote_cols = cols;
                    self.remote_rows = rows;
                    self.resize_events = self.resize_events.saturating_add(1);
                }
                FRAME_KIND_FACTS => {
                    self.facts_events = self.facts_events.saturating_add(1);
                    if let Ok(val) = serde_json::from_slice::<Value>(&frame.payload)
                        && let Some(s) = val.get("screen").and_then(Value::as_str)
                    {
                        self.screen = s.to_owned();
                    }
                    emit_gap_notice(pending_gap_notice, notice_output, raw_tty);
                }
                FRAME_KIND_CLOSE => {
                    emit_gap_notice(pending_gap_notice, notice_output, raw_tty);
                    if !frame.payload.is_empty()
                        && let Ok(val) = serde_json::from_slice::<Value>(&frame.payload)
                    {
                        if let Some(code) = val.get("code").and_then(Value::as_str) {
                            let mut msg = val
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    format!("attach stream closed: {}", sanitize_for_message(code))
                                });
                            let srv_unknown = val.get("delivery_state").and_then(Value::as_str)
                                == Some("unknown");
                            let deterministic_refusal = matches!(
                                code,
                                "write_refused"
                                    | "submit_key_authorization_required"
                                    | "interrupt_key_authorization_required"
                                    | "protocol_violation"
                            );
                            let delivery = if srv_unknown
                                || (writer_sent_input && !deterministic_refusal)
                            {
                                if !msg.contains("no keystrokes were replayed") {
                                    msg.push_str(
                                        "; in-flight input delivery is unknown; no keystrokes were replayed",
                                    );
                                }
                                "unknown"
                            } else {
                                "not_delivered"
                            };
                            if self.write_mode {
                                self.lease_released = true;
                            }
                            return Err(AttachError::new(code, msg).with_delivery_state(delivery));
                        }
                        if let Some(reason) = val.get("reason").and_then(Value::as_str) {
                            *detach_reason = Some(sanitize_for_message(reason));
                            return Ok(false);
                        }
                    }
                    *detach_reason = Some("remote_close".to_owned());
                    return Ok(false);
                }
                other => {
                    session.send_close_best_effort(self.channel);
                    return Err(AttachError::new(
                        "invalid_runtime_response",
                        format!("herdr-core sent unsupported attach frame kind {other}"),
                    ));
                }
            }
        }
        Ok(false)
    }

    fn apply_winch(
        &mut self,
        session: &mut AttachTransport,
        tty_fd: Option<RawFd>,
        writer_lease: &mut Option<WriterLeaseGuard>,
        last_activity: &mut Instant,
        writer_sent_input: bool,
    ) -> Result<bool, AttachError> {
        let (cols, rows) = query_tty_size(tty_fd);
        self.local_resize_events = self.local_resize_events.saturating_add(1);
        let changed = cols != self.local_cols || rows != self.local_rows;
        self.local_cols = cols;
        self.local_rows = rows;
        if self.write_mode && changed {
            let payload = encode_resize_payload(cols, rows);
            if session
                .send_frame_nonblocking(self.channel, FRAME_KIND_RESIZE, &payload)
                .is_err()
            {
                return Ok(true);
            }
            self.writer_resize_frames = self.writer_resize_frames.saturating_add(1);
            let now = Instant::now();
            *last_activity = now;
            if let Some(lease) = writer_lease.as_mut()
                && let Err(mut err) = lease.renew_if_needed(now)
            {
                session.send_close_best_effort(self.channel);
                if writer_sent_input {
                    err = err.with_delivery_state("unknown");
                }
                return Err(err);
            }
        }
        Ok(false)
    }
}

#[cfg(unix)]
fn run_local_attach(
    socket_path: &Path,
    ctx: &HmLocalCoreContext,
    args: &AttachArgs,
    io: AttachIo<'_>,
    mut resume: ResumeOptions<'_>,
) -> Result<AttachSessionOutcome, AttachError> {
    let (init_cols, init_rows) = query_tty_size(io.tty_fd);
    let initial = open_attached_stream(
        socket_path,
        ctx,
        args,
        None,
        args.write,
        args.history,
        (init_cols, init_rows),
        ATTACH_HANDSHAKE_TIMEOUT,
        None,
    )?;

    let pinned_ref = ParsedCoreTerminalRef {
        backend_instance: CORE_BUILTIN_ALIAS.to_owned(),
        endpoint_identity: initial.session.endpoint_identity.clone(),
        endpoint_generation: initial.session.endpoint_generation.clone(),
        address: initial.facts.address.clone(),
        created_ms: initial.facts.created_ms,
    };
    let endpoint_generation_changed = args
        .target
        .parsed_ref()
        .is_some_and(|r| r.endpoint_generation != pinned_ref.endpoint_generation);
    let previous_endpoint_generation = endpoint_generation_changed
        .then(|| {
            args.target
                .parsed_ref()
                .map(|r| r.endpoint_generation.clone())
        })
        .flatten();
    let make_ref = |ep_gen: &str| {
        format!(
            "core_ref_v1|core|{}|{ep_gen}|{}|{}",
            pinned_ref.endpoint_identity, pinned_ref.address, pinned_ref.created_ms
        )
    };
    let writer_lease = initial.writer_lease;
    let mut outcome = AttachSessionOutcome {
        address: pinned_ref.address.clone(),
        write_mode: initial.write_mode,
        allow_submit: initial.write_mode && args.allow_submit,
        allow_interrupt: initial.write_mode && args.allow_interrupt,
        stream_id: writer_lease.as_ref().map(|l| l.stream_id.clone()),
        creation_receipt_op_id: writer_lease
            .as_ref()
            .map(|l| l.creation_receipt_op_id.clone()),
        endpoint_identity: pinned_ref.endpoint_identity.clone(),
        endpoint_generation: pinned_ref.endpoint_generation.clone(),
        endpoint_generation_changed,
        previous_endpoint_generation,
        object_generation: format!(
            "{}:{}:{}",
            pinned_ref.endpoint_identity, pinned_ref.address, pinned_ref.created_ms
        ),
        terminal_ref: make_ref(&pinned_ref.endpoint_generation),
        channel: initial.channel,
        history_requested: args.history,
        remote_cols: initial.facts.cols,
        remote_rows: initial.facts.rows,
        local_cols: init_cols,
        local_rows: init_rows,
        resize_notifications: initial.resize_notifications,
        screen: initial.facts.screen,
        ..AttachSessionOutcome::default()
    };
    let mut default_clock = SystemResumeClock(Instant::now());
    let clock: &mut dyn ResumeClock = resume.clock.as_deref_mut().unwrap_or(&mut default_clock);
    let mut local = LocalResumeCtx {
        socket_path,
        ctx,
        args,
        pinned_ref: &pinned_ref,
        policy: &resume.policy,
        clock,
        notice_output: resume.notice_output,
    };
    run_attach_stream_loop(
        AttachTransport::Local(initial.session),
        &mut outcome,
        writer_lease,
        io,
        Some(&mut local),
    )?;
    Ok(outcome)
}

#[cfg(unix)]
struct LocalResumeCtx<'a, 'b> {
    socket_path: &'a Path,
    ctx: &'a HmLocalCoreContext,
    args: &'a AttachArgs,
    pinned_ref: &'a ParsedCoreTerminalRef,
    policy: &'a ResumePolicy,
    clock: &'a mut dyn ResumeClock,
    notice_output: Option<&'b mut dyn Write>,
}

#[cfg(unix)]
pub(crate) fn run_attached_tcp_stream(
    stream: std::net::TcpStream,
    decoder: FrameDecoder,
    outcome: &mut AttachSessionOutcome,
    io: AttachIo<'_>,
) -> Result<(), AttachError> {
    run_attach_stream_loop(
        AttachTransport::Tcp { stream, decoder },
        outcome,
        None,
        io,
        None,
    )
}

#[cfg(unix)]
fn run_attach_stream_loop(
    initial_session: AttachTransport,
    outcome: &mut AttachSessionOutcome,
    mut writer_lease: Option<WriterLeaseGuard>,
    io: AttachIo<'_>,
    mut local: Option<&mut LocalResumeCtx<'_, '_>>,
) -> Result<(), AttachError> {
    let is_remote = local.is_none();
    let had_writer_lease = writer_lease.is_some();
    let mut active_session = Some(initial_session);

    // Enter raw TTY mode ONLY after attach admission (and writer lease, if any) succeeded.
    let mut setup_err = |what: &str, msg: String| {
        if let Some(sess) = active_session.as_mut() {
            sess.send_close_best_effort(outcome.channel);
        }
        AttachError::new("runtime_unavailable", format!("failed to {what}: {msg}"))
    };
    let mut tty_guard = match io.tty_fd {
        Some(fd) => RawTtyGuard::enter(fd).map_err(|m| setup_err("enter raw TTY mode", m))?,
        None => None,
    };
    let raw_tty_active = tty_guard.is_some();
    let signal_guard = if io.install_signals {
        Some(SignalGuard::install().map_err(|m| setup_err("install attach signal handlers", m))?)
    } else {
        None
    };

    let mut last_activity = Instant::now();
    let mut rate_limiter = WriterInputRateLimiter::new(last_activity);
    let mut writer_sent_input = false;
    let mut pending_gap_notice: Option<String> = None;
    let mut detach_reason: Option<String> = None;
    let mut stream_dropped = false;
    let mut core_buf = [0u8; 16 * 1024];
    let mut stdin_buf = [0u8; MAX_WRITER_INPUT_FRAME_BYTES];

    while detach_reason.is_none() {
        if stream_dropped {
            stream_dropped = false;
            if let Some(l) = local.as_deref_mut() {
                emit_gap_notice(
                    &mut pending_gap_notice,
                    &mut l.notice_output,
                    raw_tty_active,
                );
            }
            // Release writer lease and dead socket immediately before reconnecting.
            if let Some(lease) = writer_lease.as_mut() {
                lease.release();
            }
            writer_lease = None;
            if writer_sent_input {
                outcome.resume.prior_in_flight_input_unknown = true;
            }
            let Some(l) = local.as_deref_mut() else {
                // If the peer already sent a CLOSE frame before closing TCP, decode it first
                // so the caller sees the server's exact refusal/revocation code.
                if let Some(sess) = active_session.as_mut() {
                    let mut no_notice: Option<&mut dyn Write> = None;
                    loop {
                        match sess.read_bytes(&mut core_buf) {
                            Ok(n) if n > 0 => {
                                sess.decoder().push(&core_buf[..n]);
                                let _ = outcome.decode_frames(
                                    sess,
                                    io.output,
                                    &mut no_notice,
                                    &mut pending_gap_notice,
                                    raw_tty_active,
                                    writer_sent_input,
                                    &mut detach_reason,
                                )?;
                                if detach_reason.is_some() {
                                    break;
                                }
                            }
                            _ => break,
                        }
                    }
                    if detach_reason.is_some() {
                        break;
                    }
                }
                drop(active_session);
                outcome.lease_released = outcome.write_mode;
                let (delivery, msg) = if writer_sent_input {
                    (
                        "unknown",
                        "remote tailnet attach stream closed unexpectedly without a CLOSE frame; in-flight input delivery is unknown; no keystrokes were replayed",
                    )
                } else {
                    (
                        "not_delivered",
                        "remote tailnet attach stream closed unexpectedly without a CLOSE frame; no keystrokes were replayed",
                    )
                };
                return Err(AttachError::new("stream_interrupted", msg)
                    .with_delivery_state(delivery)
                    .with_identity(
                        Some(outcome.endpoint_identity.clone()),
                        Some(outcome.endpoint_generation.clone()),
                        Some(outcome.object_generation.clone()),
                    ));
            };
            active_session = None;
            let (socket_path, ctx, args, pinned_ref, policy, clock) = (
                l.socket_path,
                l.ctx,
                l.args,
                l.pinned_ref,
                l.policy,
                &mut *l.clock,
            );
            let make_ref = |ep_gen: &str| {
                format!(
                    "core_ref_v1|core|{}|{ep_gen}|{}|{}",
                    pinned_ref.endpoint_identity, pinned_ref.address, pinned_ref.created_ms
                )
            };

            match attempt_resume(
                socket_path,
                ctx,
                args,
                policy,
                clock,
                pinned_ref,
                &io,
                signal_guard.as_ref(),
                outcome,
            ) {
                ResumeResult::Resumed(stream, attempts, dropped_in_gap) => {
                    if stream.session.endpoint_generation != outcome.endpoint_generation {
                        outcome.endpoint_generation_changed = true;
                        outcome.previous_endpoint_generation =
                            Some(outcome.endpoint_generation.clone());
                        outcome.endpoint_generation = stream.session.endpoint_generation.clone();
                        outcome.terminal_ref = make_ref(&outcome.endpoint_generation);
                    }
                    outcome.channel = stream.channel;
                    outcome.resize_notifications = stream.resize_notifications;
                    outcome.remote_cols = stream.facts.cols;
                    outcome.remote_rows = stream.facts.rows;
                    outcome.screen = stream.facts.screen;
                    outcome.write_mode = stream.write_mode;
                    outcome.allow_submit = stream.write_mode && args.allow_submit;
                    outcome.allow_interrupt = stream.write_mode && args.allow_interrupt;
                    writer_lease = stream.writer_lease;
                    outcome.stream_id = writer_lease.as_ref().map(|l| l.stream_id.clone());
                    outcome.creation_receipt_op_id = writer_lease
                        .as_ref()
                        .map(|l| l.creation_receipt_op_id.clone());
                    if let Some(reason) = stream.observe_fallback_reason.as_deref() {
                        outcome.resume.fell_back_to_observe = true;
                        outcome.resume.observe_fallback_reason = Some(reason.to_owned());
                    }
                    outcome.resume.resume_count = outcome.resume.resume_count.saturating_add(1);
                    outcome.resume.resume_history_requested = Some(stream.history_used);
                    last_activity = Instant::now();
                    rate_limiter = WriterInputRateLimiter::new(last_activity);

                    let notice = format_gap_notice(
                        &outcome.address,
                        &outcome.screen,
                        outcome.write_mode,
                        stream.observe_fallback_reason.as_deref(),
                        outcome.resume.prior_in_flight_input_unknown,
                        dropped_in_gap,
                        attempts,
                    );
                    outcome.resume.gap_notices.push(notice.clone());
                    pending_gap_notice = Some(notice);
                    active_session = Some(AttachTransport::Local(stream.session));
                    continue;
                }
                ResumeResult::Detached(reason) => {
                    detach_reason = Some(reason);
                    break;
                }
                ResumeResult::Failed(err) => return Err(err),
            }
        }

        let Some(sess) = active_session.as_mut() else {
            break;
        };
        // Drain any frames already buffered during initial or resumed `terminal.attach` RPC reads.
        let mut no_notice: Option<&mut dyn Write> = None;
        let notice_slot = local
            .as_deref_mut()
            .map_or(&mut no_notice, |l| &mut l.notice_output);
        if outcome.decode_frames(
            sess,
            io.output,
            notice_slot,
            &mut pending_gap_notice,
            raw_tty_active,
            writer_sent_input,
            &mut detach_reason,
        )? {
            stream_dropped = true;
            continue;
        }
        if detach_reason.is_some() {
            break;
        }
        let poll_timeout_ms = if let Some(lease) = writer_lease.as_ref() {
            let elapsed = last_activity.elapsed();
            if elapsed >= lease.idle_timeout {
                sess.send_close_best_effort(outcome.channel);
                detach_reason = Some("writer_idle_timeout".to_owned());
                break;
            }
            lease
                .idle_timeout
                .saturating_sub(elapsed)
                .as_millis()
                .clamp(1, 1000) as libc::c_int
        } else {
            -1
        };

        let mut poll_fds = [libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        }; 3];
        poll_fds[0].fd = sess.raw_fd();
        let mut nfds = 1usize;
        let stdin_idx = io.stdin_fd.map(|fd| {
            let i = nfds;
            poll_fds[i].fd = fd;
            nfds += 1;
            i
        });
        let signal_idx = signal_guard.as_ref().map(|guard| {
            let i = nfds;
            poll_fds[i].fd = guard.wake_fd();
            nfds += 1;
            i
        });

        // SAFETY: `poll_fds[..nfds]` is a valid contiguous slice of `libc::pollfd`.
        let rc =
            unsafe { libc::poll(poll_fds.as_mut_ptr(), nfds as libc::nfds_t, poll_timeout_ms) };
        if rc == 0 {
            continue;
        }
        let interrupted = if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                sess.send_close_best_effort(outcome.channel);
                let mut attach_err = AttachError::new(
                    "stream_interrupted",
                    format!("poll failed on attach stream: {err}"),
                );
                if writer_sent_input {
                    attach_err = attach_err.with_delivery_state("unknown");
                }
                return Err(attach_err);
            }
            true
        } else {
            false
        };

        // 1. Check signal self-pipe first so termination/resize signals react promptly.
        let signal_ready = interrupted
            || signal_idx.is_some_and(|idx| (poll_fds[idx].revents & libc::POLLIN) != 0);
        if signal_ready && let Some(guard) = signal_guard.as_ref() {
            guard.drain_wake_pipe();
            if guard.take_winch()
                && outcome.apply_winch(
                    sess,
                    io.tty_fd,
                    &mut writer_lease,
                    &mut last_activity,
                    writer_sent_input,
                )?
            {
                stream_dropped = true;
                continue;
            }
            if let Some(sig_reason) = guard.take_term_reason() {
                sess.send_close_best_effort(outcome.channel);
                detach_reason = Some(sig_reason.to_owned());
                break;
            }
        }
        if interrupted {
            continue;
        }

        // 2. Drain Core socket before stdin so simultaneously arrived frames are never dropped.
        if (poll_fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            loop {
                match sess.read_bytes(&mut core_buf) {
                    Ok(0) => {
                        stream_dropped = true;
                        break;
                    }
                    Ok(n) => {
                        sess.decoder().push(&core_buf[..n]);
                        let mut no_notice: Option<&mut dyn Write> = None;
                        let notice_slot = local
                            .as_deref_mut()
                            .map_or(&mut no_notice, |l| &mut l.notice_output);
                        if outcome.decode_frames(
                            sess,
                            io.output,
                            notice_slot,
                            &mut pending_gap_notice,
                            raw_tty_active,
                            writer_sent_input,
                            &mut detach_reason,
                        )? {
                            stream_dropped = true;
                            break;
                        }
                        if detach_reason.is_some() {
                            break;
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        stream_dropped = true;
                        break;
                    }
                }
            }
            if detach_reason.is_some() {
                break;
            }
            if stream_dropped {
                continue;
            }
        }

        // 3. Read local stdin: observe discards all keys except `ctrl+\`; writer enforces gates.
        if let (Some(idx), Some(fd)) = (stdin_idx, io.stdin_fd)
            && (poll_fds[idx].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
        {
            // SAFETY: `fd` is readable per `poll`; `stdin_buf` is valid writable storage.
            let n = unsafe { libc::read(fd, stdin_buf.as_mut_ptr().cast(), stdin_buf.len()) };
            if n == 0 {
                sess.send_close_best_effort(outcome.channel);
                detach_reason = Some("stdin_eof".to_owned());
                break;
            }
            if n < 0 {
                let kind = std::io::Error::last_os_error().kind();
                if kind == std::io::ErrorKind::Interrupted || kind == std::io::ErrorKind::WouldBlock
                {
                    continue;
                }
                sess.send_close_best_effort(outcome.channel);
                detach_reason = Some("stdin_eof".to_owned());
                break;
            }
            let bytes = &stdin_buf[..(n as usize)];
            if !outcome.write_mode {
                if bytes.contains(&DETACH_KEY) {
                    sess.send_close_best_effort(outcome.channel);
                    detach_reason = Some("local_detach".to_owned());
                    break;
                }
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
                    sess.send_close_best_effort(outcome.channel);
                    detach_reason = Some("writer_idle_timeout".to_owned());
                    break;
                }
                let with_id = |err: AttachError| {
                    err.with_identity(
                        Some(outcome.endpoint_identity.clone()),
                        Some(outcome.endpoint_generation.clone()),
                        Some(outcome.object_generation.clone()),
                    )
                };
                if let Some(violation) = detect_unconfirmed_control_bytes(
                    to_send,
                    outcome.allow_submit,
                    outcome.allow_interrupt,
                ) {
                    sess.send_close_best_effort(outcome.channel);
                    if local.is_none() {
                        sess.shutdown_write_and_wait_eof(Duration::from_secs(1));
                        outcome.lease_released = true;
                    }
                    return Err(match violation {
                        ControlKeyGateViolation::Interrupt => with_id(AttachError::new(
                            "interrupt_key_authorization_required",
                            "interrupt control key (Ctrl-C/Ctrl-D/Ctrl-Z) requires explicit '--allow-interrupt' on 'hm attach --write'; input was not delivered",
                        ))
                        .with_next_step(
                            "Re-run 'hm attach --write --allow-interrupt <target>' to authorize interrupt keys, or use 'ctrl+\\' to detach without interrupting.",
                        ),
                        ControlKeyGateViolation::Submit => with_id(AttachError::new(
                            "submit_key_authorization_required",
                            "submit key (Enter/CR/LF) requires explicit '--allow-submit' on 'hm attach --write'; input was not delivered",
                        ))
                        .with_next_step(
                            "Re-run 'hm attach --write --allow-submit <target>' to authorize submit keys.",
                        ),
                    });
                }
                let now = Instant::now();
                if let Err(limit_reason) = rate_limiter.try_consume(to_send.len(), now) {
                    sess.send_close_best_effort(outcome.channel);
                    if local.is_none() {
                        sess.shutdown_write_and_wait_eof(Duration::from_secs(1));
                        outcome.lease_released = true;
                    }
                    return Err(with_id(AttachError::new(
                        "write_refused",
                        format!(
                            "{limit_reason}; closing attach writer stream without truncating input"
                        ),
                    ))
                    .with_next_step(
                        "Reduce input burst size or re-attach; refused frame was not delivered.",
                    ));
                }
                if sess
                    .send_frame_nonblocking(outcome.channel, FRAME_KIND_DATA, to_send)
                    .is_err()
                {
                    writer_sent_input = true;
                    outcome.resume.prior_in_flight_input_unknown = true;
                    if detach_pos.is_some() {
                        detach_reason = Some("local_detach".to_owned());
                        break;
                    }
                    stream_dropped = true;
                    continue;
                }
                writer_sent_input = true;
                outcome.input_frames = outcome.input_frames.saturating_add(1);
                outcome.input_bytes = outcome.input_bytes.saturating_add(to_send.len() as u64);
                last_activity = now;
                if let Some(lease) = writer_lease.as_mut()
                    && let Err(err) = lease.renew_if_needed(now)
                {
                    sess.send_close_best_effort(outcome.channel);
                    return Err(with_id(err.with_delivery_state("unknown")));
                }
            }
            if detach_pos.is_some() {
                sess.send_close_best_effort(outcome.channel);
                detach_reason = Some("local_detach".to_owned());
                break;
            }
        }
    }

    if let Some(l) = local {
        emit_gap_notice(
            &mut pending_gap_notice,
            &mut l.notice_output,
            raw_tty_active,
        );
    }

    // Explicitly restore signal handlers, raw TTY, and release writer lease before returning.
    drop(signal_guard);
    if let Some(guard) = tty_guard.as_mut() {
        guard.restore();
    }
    drop(tty_guard);
    let final_reason = detach_reason.unwrap_or_else(|| "local_detach".to_owned());
    let tcp_write_released = if is_remote && outcome.write_mode {
        if final_reason != "remote_close"
            && let Some(sess) = active_session.as_mut()
        {
            sess.shutdown_write_and_wait_eof(Duration::from_secs(1));
        }
        true
    } else {
        false
    };
    outcome.lease_released = writer_lease.as_mut().is_some_and(WriterLeaseGuard::release)
        || had_writer_lease
        || tcp_write_released;
    outcome.detach_reason = final_reason;
    drop(writer_lease);
    drop(active_session);

    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::hm::exit_code;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    type OnDropHook = Box<dyn FnOnce(&mut FakeAttachCoreState) + Send>;

    pub(crate) struct FakeAttachCoreState {
        pub(crate) core_id: String,
        framed_reply: bool,
        pub(crate) terminal_state: String,
        terminal_address: String,
        pub(crate) terminal_created_ms: u64,
        terminal_screen: String,
        terminal_reason: Option<String>,
        pub(crate) attach_error_kind: Option<String>,
        pub(crate) first_screen: Vec<u8>,
        pub(crate) live_output: Vec<u8>,
        pub(crate) send_resize_before_paint: Option<(u16, u16)>,
        pub(crate) drop_after_first_data: bool,
        drop_after_live_output: bool,
        transient_fail_connects_after_drop: u32,
        dropped_once: bool,
        on_drop: Option<OnDropHook>,
        // Observed protocol state:
        get_count: usize,
        pub(crate) attach_requests: Vec<Value>,
        received_credits: Vec<u32>,
        pub(crate) received_data_frames: Vec<Vec<u8>>,
        pub(crate) received_client_resizes: Vec<(u16, u16)>,
        pub(crate) received_close: bool,
        pub(crate) received_forbidden_client_frames: Vec<(u32, u8)>,
        pub(crate) received_send_or_keys_rpcs: u64,
        pub(crate) terminal_killed: bool,
        pub(crate) first_paint_sent_tx: Option<std::sync::mpsc::Sender<()>>,
        pub(crate) live_trigger_rx: Option<std::sync::mpsc::Receiver<()>>,
        live_sent_tx: Option<std::sync::mpsc::Sender<()>>,
        resumed_credited_tx: Option<std::sync::mpsc::Sender<()>>,
        pub(crate) credit_received_tx: Option<std::sync::mpsc::Sender<u32>>,
        pub(crate) data_received_tx: Option<std::sync::mpsc::Sender<Vec<u8>>>,
        pub(crate) client_resize_tx: Option<std::sync::mpsc::Sender<(u16, u16)>>,
    }

    impl FakeAttachCoreState {
        pub(crate) fn live(address: &str) -> Self {
            Self {
                core_id: "fake-core-attach-1".to_owned(),
                framed_reply: true,
                terminal_state: "live".to_owned(),
                terminal_address: address.to_owned(),
                terminal_created_ms: 1_700_000_000_123,
                terminal_screen: "exact".to_owned(),
                terminal_reason: None,
                attach_error_kind: None,
                first_screen: b"\x1b[2JFIRST_SCREEN_HISTORY_LINE\r\n".to_vec(),
                live_output: b"LIVE_STREAM_OUTPUT_OK\r\n".to_vec(),
                send_resize_before_paint: Some((120, 40)),
                drop_after_first_data: false,
                drop_after_live_output: false,
                transient_fail_connects_after_drop: 0,
                dropped_once: false,
                on_drop: None,
                get_count: 0,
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
                resumed_credited_tx: None,
                credit_received_tx: None,
                data_received_tx: None,
                client_resize_tx: None,
            }
        }

        fn apply_after_drop(&mut self) {
            self.dropped_once = true;
            self.drop_after_first_data = false;
            self.drop_after_live_output = false;
            if let Some(f) = self.on_drop.take() {
                f(self);
            }
        }
    }

    pub(crate) struct FakeAttachCoreServer {
        pub(crate) socket_path: PathBuf,
        pub(crate) state: Arc<StdMutex<FakeAttachCoreState>>,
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
        pub(crate) fn start(label: &str, state: FakeAttachCoreState) -> Self {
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

        pub(crate) fn wait_and_stop(&mut self) {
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

    #[derive(Default)]
    struct VirtualResumeClock {
        elapsed: Duration,
        recorded_sleeps: Vec<Duration>,
        on_sleep: Option<Box<dyn FnMut(usize, Duration)>>,
    }

    impl ResumeClock for VirtualResumeClock {
        fn now(&self) -> Duration {
            self.elapsed
        }

        fn sleep_backoff(
            &mut self,
            delay: Duration,
            _stdin_fd: Option<RawFd>,
            _wake_fd: Option<RawFd>,
            drain: &mut dyn FnMut() -> Result<(), String>,
        ) -> Result<(), String> {
            drain()?;
            self.recorded_sleeps.push(delay);
            self.elapsed = self.elapsed.saturating_add(delay);
            if let Some(hook) = self.on_sleep.as_mut() {
                hook(self.recorded_sleeps.len(), delay);
            }
            drain()
        }
    }

    fn serve_fake_attach_conn(mut stream: UnixStream, state: &Arc<StdMutex<FakeAttachCoreState>>) {
        {
            let mut guard = state.lock().unwrap();
            if guard.dropped_once && guard.transient_fail_connects_after_drop > 0 {
                guard.transient_fail_connects_after_drop =
                    guard.transient_fail_connects_after_drop.saturating_sub(1);
                return;
            }
        }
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
        let mut expected_resumed_credit = 0usize;
        let mut pending_resumed_credit_tx: Option<std::sync::mpsc::Sender<()>> = None;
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
                        let mut guard = state.lock().unwrap();
                        guard.get_count += 1;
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
                                "screen": guard.terminal_screen,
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
                        let is_resumed = req
                            .pointer("/params/resumed")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let (
                            err_kind,
                            address,
                            term_state,
                            created_ms,
                            term_screen,
                            reason,
                            resize,
                            first_screen,
                            live_output,
                            drop_after_live,
                            first_tx,
                            live_rx,
                            live_tx,
                            resumed_credit_tx,
                        ) = {
                            let mut guard = state.lock().unwrap();
                            guard.attach_requests.push(req.clone());
                            (
                                guard.attach_error_kind.clone(),
                                guard.terminal_address.clone(),
                                guard.terminal_state.clone(),
                                guard.terminal_created_ms,
                                guard.terminal_screen.clone(),
                                guard.terminal_reason.clone(),
                                guard.send_resize_before_paint,
                                guard.first_screen.clone(),
                                guard.live_output.clone(),
                                guard.drop_after_live_output,
                                guard.first_paint_sent_tx.take(),
                                guard.live_trigger_rx.take(),
                                guard.live_sent_tx.take(),
                                if is_resumed {
                                    guard.resumed_credited_tx.take()
                                } else {
                                    None
                                },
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
                                    "screen": term_screen,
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
                            let facts_payload = json!({ "screen": term_screen }).to_string();
                            let _ = write_fake_frame(
                                &mut stream,
                                attach_channel,
                                FRAME_KIND_FACTS,
                                facts_payload.as_bytes(),
                            );
                            if let Some(tx) = live_tx {
                                let _ = tx.send(());
                            }
                            if let Some(tx) = resumed_credit_tx {
                                expected_resumed_credit =
                                    first_screen.len().saturating_add(live_output.len());
                                if expected_resumed_credit == 0 {
                                    let _ = tx.send(());
                                } else {
                                    pending_resumed_credit_tx = Some(tx);
                                }
                            }
                            if drop_after_live {
                                state.lock().unwrap().apply_after_drop();
                                return;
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
                                guard.apply_after_drop();
                                drop(guard);
                                // Simulate abrupt Core disconnect without CLOSE frame.
                                return;
                            }
                            None
                        }
                        FRAME_KIND_RESIZE if !conn_observe => {
                            if let Some(sz) = parse_resize_payload(&frame.payload) {
                                guard.received_client_resizes.push(sz);
                                if let Some(tx) = guard.client_resize_tx.as_ref() {
                                    let _ = tx.send(sz);
                                }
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
                    if pending_resumed_credit_tx.is_some()
                        && credited_bytes >= expected_resumed_credit
                        && let Some(tx) = pending_resumed_credit_tx.take()
                    {
                        let _ = tx.send(());
                    }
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

    pub(crate) struct PtyPair {
        pub(crate) master: RawFd,
        pub(crate) slave: RawFd,
    }

    impl PtyPair {
        pub(crate) fn open() -> Self {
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

        pub(crate) fn termios(&self) -> libc::termios {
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

    pub(crate) fn termios_equal(a: &libc::termios, b: &libc::termios) -> bool {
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
        assert_eq!(cross.payload["code"], json!("edge_credential_unsupported"));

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

        // Case 5: Unexpected disconnect after sending DATA (Core stays down across bounded
        // virtual-time resume retries) -> `delivery_state = "unknown"` (exit 4), zero replay.
        {
            let (credit_tx, credit_rx) = std::sync::mpsc::channel();
            {
                let mut guard = server.state.lock().unwrap();
                guard.drop_after_first_data = true;
                guard.transient_fail_connects_after_drop = u32::MAX;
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
            let mut vclock = VirtualResumeClock::default();
            let dropped = handle_attach_with_io_and_resume(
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
                ResumeOptions {
                    clock: Some(&mut vclock),
                    ..ResumeOptions::default()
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

    fn write_fd(fd: RawFd, bytes: &[u8]) {
        let _ = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    }

    fn recv5<T>(rx: &std::sync::mpsc::Receiver<T>, label: &str) -> T {
        rx.recv_timeout(Duration::from_secs(5)).expect(label)
    }

    type ResumeRun = (
        HmResponse,
        String,
        String,
        Vec<Duration>,
        FakeAttachCoreServer,
    );

    fn run_resume_case(
        label: &str,
        st: FakeAttachCoreState,
        state_dir: Option<&Path>,
        args: &[&str],
        deadline_ms: Option<u64>,
        on_sleep: impl FnMut(usize, RawFd) + 'static,
        driver: impl FnOnce(RawFd) + Send + 'static,
    ) -> ResumeRun {
        let mut server = FakeAttachCoreServer::start(label, st);
        let ctx = match state_dir {
            Some(sd) => HmLocalCoreContext::for_core_socket_with_state_dir(
                server.socket_path.clone(),
                sd.to_path_buf(),
            ),
            None => HmLocalCoreContext::for_core_socket(server.socket_path.clone()),
        };
        let policy = deadline_ms
            .map(|ms| ResumePolicy {
                max_attempts: 10,
                total_deadline: Duration::from_millis(ms),
                ..ResumePolicy::default()
            })
            .unwrap_or_default();
        let pty = PtyPair::open();
        let (orig, master_fd) = (pty.termios(), pty.master);
        let handle = thread::spawn(move || driver(master_fd));
        let mut on_sleep = on_sleep;
        let mut clock = VirtualResumeClock {
            on_sleep: Some(Box::new(move |n, _| on_sleep(n, master_fd))),
            ..VirtualResumeClock::default()
        };
        let (mut out, mut notices) = (Vec::new(), Vec::new());
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let resp = handle_attach_with_io_and_resume(
            &owned,
            None,
            if deadline_ms.is_some() {
                OutputFormat::Json
            } else {
                OutputFormat::Text
            },
            &ctx,
            AttachIo {
                stdin_fd: Some(pty.slave),
                tty_fd: Some(pty.slave),
                output: &mut out,
                install_signals: false,
            },
            ResumeOptions {
                notice_output: Some(&mut notices),
                policy,
                clock: Some(&mut clock),
            },
        );
        handle.join().expect("resume test driver");
        server.wait_and_stop();
        assert!(termios_equal(&orig, &pty.termios()), "termios not restored");
        (
            resp,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8(notices).expect("utf-8 notices"),
            clock.recorded_sleeps,
            server,
        )
    }

    #[test]
    fn hm_attach_local_resume_main_path_repaints_with_gap_notice_and_handles_writer_lease() {
        use std::sync::mpsc::channel;
        let _env_lock = crate::test_env::lock();
        let _ro = TestEnvVarGuard::remove("HERDR_MCP_READONLY");
        let assert_resumed = |server: &FakeAttachCoreServer, expect_observe: bool| {
            let g = server.state.lock().unwrap();
            assert_eq!(g.attach_requests.len(), 2);
            let p0 = &g.attach_requests[0]["params"];
            let p1 = &g.attach_requests[1]["params"];
            assert!(p0["resumed"] == false && p1["resumed"] == true);
            assert_eq!(p1["observe"], json!(expect_observe));
            let hist = p1["history"].as_u64().unwrap();
            assert!(hist > 0 && hist <= HM_ATTACH_MAX_HISTORY);
            assert!(g.received_send_or_keys_rpcs == 0 && !g.terminal_killed);
        };

        // Part A: Observer drop + 2 transient failures -> virtual backoff, gap input dropped,
        // `terminal.get` re-checked, `resumed: true` + bounded history, `screen=inexact`, 1 notice.
        {
            let (resumed_tx, resumed_rx) = channel();
            let mut st = FakeAttachCoreState::live("t7");
            st.drop_after_live_output = true;
            st.transient_fail_connects_after_drop = 2;
            st.resumed_credited_tx = Some(resumed_tx);
            st.on_drop = Some(Box::new(|s| {
                s.terminal_screen = "inexact".to_owned();
                s.first_screen = b"\x1b[2JREPLACEMENT_PAINT_AFTER_GAP\r\n".to_vec();
                s.live_output = b"POST_RESUME_LIVE_OK\r\n".to_vec();
            }));
            let (resp, out, notice, sleeps, server) = run_resume_case(
                "res-obs",
                st,
                None,
                &["t7", "--observe"],
                None,
                |n, fd| {
                    if n == 1 {
                        write_fd(fd, b"typed-during-gap");
                    }
                },
                move |fd| {
                    recv5(&resumed_rx, "resumed credited");
                    write_fd(fd, &[DETACH_KEY]);
                },
            );
            assert_eq!(resp.exit_code, exit_code::OK, "payload={}", resp.payload);
            let d = &resp.payload["data"];
            assert_eq!(d["resume_count"], json!(1));
            assert_eq!(d["resume_attempts"], json!(3));
            assert_eq!(d["dropped_gap_input_bytes"], json!(16));
            assert_eq!(
                d["resume_history_requested"],
                json!(HM_ATTACH_RESUME_DEFAULT_HISTORY)
            );
            assert_eq!(d["input_replayed"], json!(false));
            assert_eq!(d["screen"], json!("inexact"));
            assert_eq!(d["output_continuity"], json!("not_guaranteed"));
            assert_eq!(d["terminal_killed"], json!(false));
            assert_eq!(
                sleeps,
                [Duration::from_millis(100), Duration::from_millis(200)]
            );
            assert!(
                out.contains("FIRST_SCREEN_HISTORY_LINE")
                    && out.contains("REPLACEMENT_PAINT_AFTER_GAP")
                    && out.contains("POST_RESUME_LIVE_OK")
            );
            assert_eq!(notice.lines().count(), 1, "notice={notice:?}");
            for needle in [
                "replacement paint",
                "output continuity: not guaranteed",
                "output during the gap may be missing",
                "input during the gap dropped",
                "no keystrokes replayed",
                "screen=inexact",
            ] {
                assert!(notice.contains(needle), "missing {needle} in {notice}");
            }
            assert!(
                !notice.contains("typed-during-gap")
                    && !resp.payload.to_string().contains("typed-during-gap")
            );
            assert_resumed(&server, true);
            let g = server.state.lock().unwrap();
            assert!(
                g.get_count >= 2
                    && g.received_forbidden_client_frames.is_empty()
                    && g.received_data_frames.is_empty()
            );
        }

        // Part B1: Writer drops after `hi`, drops `gap_key`, re-acquires lease under A2 rules,
        // sends local size `RESIZE`, never replays `hi`, and writes `ok`.
        let state_dir = temp_state_dir("res-w");
        {
            let ((credit_tx, credit_rx), (data_tx, data_rx)) = (channel(), channel());
            let ((resize_tx, resize_rx), (resumed_tx, resumed_rx)) = (channel(), channel());
            let mut st = FakeAttachCoreState::live("t7");
            seed_creation_receipt(&state_dir, &st.core_id, "t7", st.terminal_created_ms);
            st.drop_after_first_data = true;
            st.transient_fail_connects_after_drop = 1;
            st.credit_received_tx = Some(credit_tx);
            st.data_received_tx = Some(data_tx);
            st.client_resize_tx = Some(resize_tx);
            st.resumed_credited_tx = Some(resumed_tx);
            st.on_drop = Some(Box::new(|s| {
                s.first_screen = b"\x1b[2JWRITER_REPAINT_OK\r\n".to_vec();
                s.live_output.clear();
            }));
            let (resp, _, notice, _, server) = run_resume_case(
                "res-w1",
                st,
                Some(&state_dir),
                &["t7", "--write"],
                None,
                |n, fd| {
                    if n == 1 {
                        write_fd(fd, b"gap_key");
                    }
                },
                move |fd| {
                    recv5(&credit_rx, "initial CREDIT");
                    write_fd(fd, b"hi");
                    assert_eq!(recv5(&data_rx, "hi"), b"hi");
                    recv5(&resize_rx, "resumed RESIZE");
                    recv5(&resumed_rx, "resumed credited");
                    write_fd(fd, b"ok");
                    assert_eq!(recv5(&data_rx, "ok"), b"ok");
                    write_fd(fd, &[DETACH_KEY]);
                },
            );
            assert_eq!(resp.exit_code, exit_code::OK, "payload={}", resp.payload);
            let d = &resp.payload["data"];
            assert_eq!(d["mode"], json!("write"));
            assert_eq!(d["fell_back_to_observe"], json!(false));
            assert_eq!(d["resume_count"], json!(1));
            assert_eq!(d["dropped_gap_input_bytes"], json!(7));
            assert_eq!(d["prior_in_flight_input_unknown"], json!(true));
            assert_eq!(d["input_replayed"], json!(false));
            assert_eq!(d["lease_released"], json!(true));
            assert!(d["writer_resize_frames"].as_u64().unwrap_or(0) >= 1);
            assert_eq!(notice.lines().count(), 1, "notice={notice:?}");
            assert!(
                notice.contains("prior in-flight input delivery: unknown")
                    && notice.contains("input during the gap dropped")
                    && notice.contains("no keystrokes replayed")
                    && !notice.contains("gap_key")
            );
            assert_resumed(&server, false);
            let g = server.state.lock().unwrap();
            assert!(!g.received_client_resizes.is_empty());
            assert_eq!(g.received_data_frames, vec![b"hi".to_vec(), b"ok".to_vec()]);
        }

        // Part B2: Competing writer takes lease during gap -> falls back to observe-only.
        {
            let ((credit_tx, credit_rx), (resumed_tx, resumed_rx)) = (channel(), channel());
            let mut st = FakeAttachCoreState::live("t7");
            let core_id = st.core_id.clone();
            let obj_gen = format!("{core_id}:t7:{}", st.terminal_created_ms);
            st.drop_after_first_data = true;
            st.transient_fail_connects_after_drop = 1;
            st.credit_received_tx = Some(credit_tx);
            st.resumed_credited_tx = Some(resumed_tx);
            st.on_drop = Some(Box::new(|s| {
                s.first_screen = b"\x1b[2JFALLBACK_OBS_REPAINT\r\n".to_vec();
                s.live_output.clear();
            }));
            let competing: Arc<StdMutex<Option<WriterLeaseGuard>>> = Arc::new(StdMutex::new(None));
            let (lease_hook, sd_hook) = (Arc::clone(&competing), state_dir.clone());
            let (resp, _, notice, _, server) = run_resume_case(
                "res-w2",
                st,
                Some(&state_dir),
                &["t7", "--write"],
                None,
                move |n, _| {
                    if n == 1 {
                        let store = StateStore::open_in_dir(&sd_hook, "state").unwrap();
                        *lease_hook.lock().unwrap() = Some(
                            WriterLeaseGuard::acquire(
                                store,
                                &core_id,
                                "unix:1:2:3:fake-core-attach-1",
                                &obj_gen,
                                "t7",
                                "core_run_ha2_t7",
                                ATTACH_WRITER_IDLE_TIMEOUT,
                                None,
                                "local_hm_cli",
                                "local",
                            )
                            .expect("competing lease"),
                        );
                    }
                },
                move |fd| {
                    recv5(&credit_rx, "w1 CREDIT");
                    write_fd(fd, b"w1");
                    recv5(&resumed_rx, "fallback credited");
                    write_fd(fd, &[b'x', b'y', DETACH_KEY]);
                },
            );
            drop(competing.lock().unwrap().take());

            assert_eq!(resp.exit_code, exit_code::OK, "payload={}", resp.payload);
            let d = &resp.payload["data"];
            assert_eq!(d["mode"], json!("observe"));
            assert_eq!(d["fell_back_to_observe"], json!(true));
            assert_eq!(d["observe_fallback_reason"], json!("attach_writer_busy"));
            assert_eq!(notice.lines().count(), 1, "notice={notice:?}");
            assert!(
                notice.contains("fell back to observe-only")
                    && notice.contains("attach_writer_busy")
            );
            assert_resumed(&server, true);
            let g = server.state.lock().unwrap();
            assert_eq!(g.received_data_frames, vec![b"w1".to_vec()]);
            assert!(g.received_forbidden_client_frames.is_empty());
        }

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn hm_attach_local_resume_failure_path_stops_on_generation_change_finished_and_deadline_without_replay()
     {
        let _env_lock = crate::test_env::lock();
        let _ro = TestEnvVarGuard::remove("HERDR_MCP_READONLY");
        let state_dir = temp_state_dir("res-fail");

        // Case 1: Generation changed (`created_ms`) after writer drop -> immediate
        // `stale_generation` (`delivery_state = "unknown"`), zero re-attach, zero replay.
        {
            let (credit_tx, credit_rx) = std::sync::mpsc::channel();
            let mut st = FakeAttachCoreState::live("t7");
            let orig_ms = st.terminal_created_ms;
            seed_creation_receipt(&state_dir, &st.core_id, "t7", orig_ms);
            st.drop_after_first_data = true;
            st.credit_received_tx = Some(credit_tx);
            st.on_drop = Some(Box::new(move |s| s.terminal_created_ms = orig_ms + 9999));
            let (resp, _, notice, sleeps, server) = run_resume_case(
                "res-gen",
                st,
                Some(&state_dir),
                &["t7", "--write"],
                Some(15_000),
                |_, _| {},
                move |fd| {
                    recv5(&credit_rx, "writer CREDIT");
                    write_fd(fd, b"cmd1");
                },
            );
            assert_eq!(resp.exit_code, exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT);
            assert_eq!(resp.payload["code"], json!("stale_generation"));
            assert_eq!(resp.payload["delivery_state"], json!("unknown"));
            let msg = resp.payload["message"].as_str().unwrap_or("");
            assert!(
                msg.contains("changed generation") && msg.contains("no keystrokes were replayed"),
                "msg={msg}"
            );
            assert!(sleeps.is_empty() && notice.is_empty());
            let g = server.state.lock().unwrap();
            assert_eq!(g.attach_requests.len(), 1);
            assert_eq!(g.received_data_frames, vec![b"cmd1".to_vec()]);
            assert_eq!(g.received_send_or_keys_rpcs, 0);
        }

        // Case 2: Target finished after drop -> immediate `finished`, zero re-attach.
        // Case 3: Bounded total deadline (350ms) stops before 400ms backoff under virtual time.
        for (label, finished, exp_exit, exp_code, exp_sleeps) in [
            ("res-fin", true, exit_code::FAILED, "finished", vec![]),
            (
                "res-ddl",
                false,
                exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT,
                "stream_interrupted",
                vec![Duration::from_millis(100), Duration::from_millis(200)],
            ),
        ] {
            let mut st = FakeAttachCoreState::live("t7");
            st.drop_after_live_output = true;
            if finished {
                st.on_drop = Some(Box::new(|s| {
                    s.terminal_state = "finished".to_owned();
                    s.terminal_reason = Some("exited".to_owned());
                }));
            } else {
                st.transient_fail_connects_after_drop = u32::MAX;
            }
            let (resp, _, _, sleeps, server) = run_resume_case(
                label,
                st,
                None,
                &["t7", "--observe"],
                Some(350),
                |_, _| {},
                |_| {},
            );
            assert_eq!(resp.exit_code, exp_exit);
            assert_eq!(resp.payload["code"], json!(exp_code));
            assert_eq!(resp.payload["delivery_state"], json!("not_delivered"));
            assert_eq!(resp.payload["retryable"], json!(false));
            assert_eq!(sleeps, exp_sleeps);
            assert_eq!(server.state.lock().unwrap().attach_requests.len(), 1);
        }

        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
