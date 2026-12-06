//! Tailnet direct `hm attach` server (`POST /attach/stream`, H1-A3 observer & H1-A4 writer).
//!
//! Relays existing Herdr Core attach frames (9-byte header + payload, same codec
//! as `hm_attach.rs`) over the upgraded TCP stream: no parallel wire format and
//! no extra checksum layer over TCP. Shares `BoundedTailnetListener` connection
//! budget while owning independent idle (5m) and max (30m) lifetimes, 30s WhoIs
//! re-verify, instant revocation wake + pre-send admission fence, generation
//! fence, credit backpressure with bounded buffers, observe-only filtering
//! (`CREDIT`/`CLOSE` only), and receipt-gated single-writer mode (`DATA`/`RESIZE`
//! under global write kill switch, explicit submit/interrupt gates, hard input
//! frame/rate/burst/queue/total caps, no truncation, no replay) with payload-free
//! audit logging.

#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use super::tailnet::{
    MAX_TAILNET_HEADER_BYTES, TAILNET_HEADER_TIMEOUT, TAILNET_WHOIS_REVERIFY_AGE_MS,
    TailnetAppState, TailnetConnTimer, TailnetStream, WHOIS_OUTER_TIMEOUT,
    extract_and_validate_tailnet_bearer, maybe_reverify_peer,
};
use crate::core_terminal::CoreEndpointConfig;
#[cfg(unix)]
use crate::hm_attach::{
    AttachError, ControlKeyGateViolation, CoreAttachTarget, FRAME_KIND_AUTOMATIC_INPUT,
    FRAME_KIND_CLOSE, FRAME_KIND_CREDIT, FRAME_KIND_DATA, FRAME_KIND_FACTS, FRAME_KIND_FOCUS,
    FRAME_KIND_RESIZE, FrameDecoder, HM_ATTACH_MAX_HISTORY, MAX_WRITER_INPUT_FRAME_BYTES,
    detect_unconfirmed_control_bytes, encode_credit_payload, encode_frame, parse_resize_payload,
    sanitize_for_message,
};
#[cfg(unix)]
use crate::hm_attach::{TailnetCoreOpenOpts, WriterInputRateLimiter, WriterLeaseGuard};
use crate::tailnet_auth::VerifiedTailnetPeer;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode as SC};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

pub(crate) const ATTACH_STREAM_PATH: &str = "/attach/stream";
pub(crate) const ATTACH_UPGRADE_PROTOCOL: &str = "herdr-core-attach-v1";
pub(crate) const ATTACH_HEADER_SESSION: &str = "x-herdr-attach-session";
pub(crate) const TAILNET_ATTACH_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub(crate) const TAILNET_ATTACH_MAX_LIFETIME: Duration = Duration::from_secs(30 * 60);
pub(crate) const ATTACH_DEFAULT_CREDIT_WINDOW: u32 = 128 * 1024;
#[cfg(unix)]
const TAILNET_ATTACH_WRITE_KILL_SWITCH_ENV: &str = "HERDR_MCP_TAILNET_ATTACH_WRITE";
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const MAX_BODY_BYTES: usize = 16 * 1024;
#[cfg(unix)]
const MAX_FRAME_PAYLOAD: usize = 64 * 1024;
#[cfg(unix)]
const MAX_PENDING_BUFFER: usize = 256 * 1024;
#[cfg(unix)]
const MAX_CREDIT_WINDOW: u32 = 256 * 1024;
#[cfg(unix)]
const MAX_WRITER_INPUT_QUEUE_DEPTH: usize = 32;
#[cfg(unix)]
const MAX_WRITER_INPUT_QUEUE_BYTES: usize = 32 * 1024;
const MAX_AUDIT_EVENTS: usize = 512;

#[derive(Clone)]
pub(crate) struct TailnetAttachAuditLog {
    events: Arc<Mutex<VecDeque<Value>>>,
    write_enabled: Arc<watch::Sender<bool>>,
}
impl Default for TailnetAttachAuditLog {
    fn default() -> Self {
        Self::new()
    }
}
impl TailnetAttachAuditLog {
    pub(crate) fn new() -> Self {
        let (tx, _) = watch::channel(true);
        Self {
            events: Arc::new(Mutex::new(VecDeque::new())),
            write_enabled: Arc::new(tx),
        }
    }
    pub(crate) fn record(&self, event: Value) {
        if let Ok(mut g) = self.events.lock() {
            if g.len() >= MAX_AUDIT_EVENTS {
                g.pop_front();
            }
            g.push_back(event);
        }
    }
    pub(crate) fn write_enabled(&self) -> bool {
        *self.write_enabled.borrow()
    }
    pub(crate) fn subscribe_write_enabled(&self) -> watch::Receiver<bool> {
        self.write_enabled.subscribe()
    }
    #[cfg(test)]
    pub(crate) fn set_write_enabled(&self, enabled: bool) {
        self.write_enabled.send_replace(enabled);
    }
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<Value> {
        self.events
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// Global write kill switch for tailnet direct attach writes:
/// - Refuses when `HERDR_MCP_READONLY=1` (`readonly_mode`).
/// - Refuses fail-closed when `HERDR_MCP_TAILNET_ATTACH_WRITE` is set to anything
///   other than `1`/`true`/`on`, or when the runtime kill switch is toggled off.
#[cfg(unix)]
fn check_global_write_kill_switch(
    st: &TailnetAppState,
) -> Result<(), (SC, &'static str, &'static str)> {
    if crate::mutation::check_global("herdr_mcp.terminal.attach").is_err() {
        return Err((
            SC::FORBIDDEN,
            "readonly_mode",
            "HERDR_MCP_READONLY=1 — all mutating operations are disabled",
        ));
    }
    if let Ok(raw) = std::env::var(TAILNET_ATTACH_WRITE_KILL_SWITCH_ENV) {
        let norm = raw.trim().to_ascii_lowercase();
        if !matches!(norm.as_str(), "1" | "true" | "on") {
            return Err((
                SC::FORBIDDEN,
                "write_refused",
                "tailnet attach write is disabled by global write kill switch",
            ));
        }
    }
    if !st.attach_audit.write_enabled() {
        return Err((
            SC::FORBIDDEN,
            "write_refused",
            "tailnet attach write is disabled by global write kill switch",
        ));
    }
    Ok(())
}

pub(crate) fn find_http_head_end(buf: &[u8]) -> Option<(usize, usize)> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| (p, 4))
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2)))
}

pub(crate) fn parse_http_head(raw: &[u8]) -> Result<(&str, HeaderMap), &'static str> {
    let text = std::str::from_utf8(raw).map_err(|_| "non-UTF-8 headers")?;
    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or("").trim_end_matches('\r');
    let mut h = HeaderMap::new();
    for line in lines
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
    {
        let (k, v) = line.split_once(':').ok_or("malformed header")?;
        let name = HeaderName::from_bytes(k.trim().as_bytes()).map_err(|_| "bad header name")?;
        let val = HeaderValue::from_str(v.trim()).map_err(|_| "bad header value")?;
        h.append(name, val);
    }
    Ok((first, h))
}

struct HttpErr(SC, Value);
type HRes<T> = Result<T, HttpErr>;

fn herr(st: SC, code: &str, msg: impl Into<String>) -> HttpErr {
    HttpErr(
        st,
        json!({
            "ok": false, "code": code, "delivery_state": "not_delivered",
            "retryable": false, "fallback_allowed": false, "message": msg.into(),
        }),
    )
}
fn rej<T>(st: SC, code: &str, msg: &str) -> HRes<T> {
    Err(herr(st, code, msg))
}

#[cfg(unix)]
fn from_attach_err(err: AttachError) -> HttpErr {
    let i = *err.0;
    let st = match i.code.as_str() {
        "not_found" => SC::NOT_FOUND,
        "finished" | "stale_generation" | "attach_writer_busy" => SC::CONFLICT,
        "unavailable" | "herdr_core_unreachable" | "core_timeout" | "state_store_unavailable" => {
            SC::SERVICE_UNAVAILABLE
        }
        "creation_receipt_missing"
        | "readonly_mode"
        | "write_refused"
        | "submit_key_authorization_required"
        | "interrupt_key_authorization_required"
        | "herdr_core_peer_uid_mismatch" => SC::FORBIDDEN,
        "runtime_capability_unsupported" | "needs_framed" | "unsupported_generation" => {
            SC::NOT_IMPLEMENTED
        }
        _ => SC::BAD_GATEWAY,
    };
    let mut he = herr(st, &i.code, i.message);
    if let Some(o) = he.1.as_object_mut() {
        o.insert(
            "delivery_state".into(),
            Value::String(i.delivery_state.into()),
        );
        for (k, v) in [
            ("next_step", i.next_step),
            ("endpoint_identity", i.endpoint_identity),
            ("endpoint_generation", i.endpoint_generation),
            ("object_generation", i.object_generation),
        ] {
            if let Some(val) = v {
                o.insert(k.into(), Value::String(val));
            }
        }
    }
    he
}

#[cfg(unix)]
fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(super) fn is_tailnet_attach_request_prefix(prefix: &[u8]) -> bool {
    let first = prefix.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let mut p = first
        .strip_suffix(b"\r")
        .unwrap_or(first)
        .split(|&b| b == b' ');
    (p.next(), p.next()) == (Some(b"POST"), Some(b"/attach/stream"))
}

#[cfg(unix)]
fn has_token(h: &HeaderMap, name: &str, want: &str) -> bool {
    h.get_all(name).iter().any(|v| {
        v.to_str()
            .ok()
            .is_some_and(|s| s.split(',').any(|t| t.trim().eq_ignore_ascii_case(want)))
    })
}

async fn write_http_err(s: &mut TailnetStream, err: &HttpErr, rt_gen: Option<&str>) {
    let body = serde_json::to_vec(&err.1).unwrap_or_default();
    let gh = rt_gen.map_or(String::new(), |g| {
        format!("x-herdr-runtime-generation: {g}\r\n")
    });
    let (sc, r, len) = (
        err.0.as_u16(),
        err.0.canonical_reason().unwrap_or("Error"),
        body.len(),
    );
    let head = format!(
        "HTTP/1.1 {sc} {r}\r\ncontent-type: application/json\r\nconnection: close\r\n{gh}content-length: {len}\r\n\r\n"
    );
    let _ = tokio::time::timeout(WRITE_TIMEOUT, async {
        let _ = s.write_all(head.as_bytes()).await;
        let _ = s.write_all(&body).await;
        let _ = s.flush().await;
        let _ = s.shutdown().await;
    })
    .await;
}

#[cfg(unix)]
fn resolve_core_socket(st: &TailnetAppState) -> HRes<PathBuf> {
    #[cfg(test)]
    if let Some(p) = st.core_socket_override.as_ref() {
        return Ok(p.clone());
    }
    if let Some(p) = st.app.runtime_backend.herdr_core_socket.as_ref() {
        return Ok(p.clone());
    }
    let u = |m: String| herr(SC::SERVICE_UNAVAILABLE, "herdr_core_socket_unconfigured", m);
    let cfg = st
        .app
        .admitted_config
        .read_only_config()
        .map_err(|e| u(e.to_string()))?;
    match crate::terminal_router::resolve_builtin_core_config(&cfg) {
        CoreEndpointConfig::Configured(p) => Ok(p),
        CoreEndpointConfig::Unconfigured(r) => Err(u(r)),
        CoreEndpointConfig::Disabled => {
            rej(SC::SERVICE_UNAVAILABLE, "endpoint_not_registered", "off")
        }
    }
}

#[cfg(unix)]
async fn read_upgrade_req(s: &mut TailnetStream) -> HRes<(HeaderMap, Vec<u8>, Vec<u8>)> {
    let (mut buf, mut tmp) = (Vec::with_capacity(2048), [0u8; 2048]);
    let (end, sep) = loop {
        if let Some(pos) = find_http_head_end(&buf) {
            break pos;
        }
        if buf.len() >= MAX_TAILNET_HEADER_BYTES {
            return rej(
                SC::REQUEST_HEADER_FIELDS_TOO_LARGE,
                "tailnet_header_too_large",
                "too big",
            );
        }
        match s.read(&mut tmp).await {
            Ok(0) => {
                return rej(
                    SC::BAD_REQUEST,
                    "malformed_request",
                    "closed during handshake",
                );
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return rej(SC::BAD_REQUEST, "transport_error", "read error"),
        }
    };
    let (first, h) =
        parse_http_head(&buf[..end]).map_err(|m| herr(SC::BAD_REQUEST, "malformed_request", m))?;
    let mut p = first.split_whitespace();
    let ok = (p.next(), p.next(), p.next(), p.next())
        == (
            Some("POST"),
            Some(ATTACH_STREAM_PATH),
            Some("HTTP/1.1"),
            None,
        );
    if !ok {
        return rej(
            SC::BAD_REQUEST,
            "malformed_request",
            "POST /attach/stream HTTP/1.1 required",
        );
    }
    let cl: usize = h
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|x| x.parse().ok())
        .ok_or_else(|| herr(SC::LENGTH_REQUIRED, "malformed_request", "missing CL"))?;
    if cl == 0 || cl > MAX_BODY_BYTES {
        return rej(
            SC::PAYLOAD_TOO_LARGE,
            "malformed_request",
            "body out of bounds",
        );
    }
    let start = end + sep;
    while buf.len() < start + cl {
        match s.read(&mut tmp).await {
            Ok(0) => return rej(SC::BAD_REQUEST, "malformed_request", "truncated body"),
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return rej(SC::BAD_REQUEST, "transport_error", "body read error"),
        }
    }
    Ok((
        h,
        buf[start..start + cl].to_vec(),
        buf[start + cl..].to_vec(),
    ))
}

#[cfg(unix)]
fn resolve_state_db_path(st: &TailnetAppState) -> HRes<PathBuf> {
    st.app
        .state_store
        .lock()
        .ok()
        .and_then(|g| g.path().map(std::path::Path::to_path_buf))
        .ok_or_else(|| {
            herr(
                SC::SERVICE_UNAVAILABLE,
                "state_store_unavailable",
                "target runtime durable state store path unavailable",
            )
        })
}

#[cfg(unix)]
fn generate_stream_id() -> HRes<String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw)
        .map_err(|e| herr(SC::INTERNAL_SERVER_ERROR, "internal_error", e.to_string()))?;
    Ok(format!(
        "astrm_{}",
        raw.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

#[cfg(unix)]
struct ActiveAttach {
    peer: VerifiedTailnetPeer,
    token: String,
    caller_id: String,
    target_id: String,
    write_mode: bool,
    allow_submit: bool,
    allow_interrupt: bool,
    receipt_op_id: Option<String>,
    writer_lease: Option<WriterLeaseGuard>,
    core: tokio::net::UnixStream,
    core_dec: FrameDecoder,
    ch: u32,
    init_credit: usize,
    leftover: Vec<u8>,
    ids: [String; 4], // [terminal_ref, object_generation, endpoint_generation, stream_id]
}

#[cfg(unix)]
async fn accept_attach_upgrade(
    s: &mut TailnetStream,
    peer: VerifiedTailnetPeer,
    st: &TailnetAppState,
) -> HRes<ActiveAttach> {
    let (h, body, leftover) = tokio::time::timeout(TAILNET_HEADER_TIMEOUT, read_upgrade_req(s))
        .await
        .map_err(|_| {
            herr(
                SC::REQUEST_TIMEOUT,
                "tailnet_header_timeout",
                "handshake timed out",
            )
        })??;
    if !has_token(&h, "connection", "upgrade") || !has_token(&h, "upgrade", ATTACH_UPGRADE_PROTOCOL)
    {
        return rej(SC::UPGRADE_REQUIRED, "upgrade_required", "Upgrade required");
    }
    let token = extract_and_validate_tailnet_bearer(&h, &st.expected_host, &st.app.bearer_token)
        .map_err(|(sc, c, m)| herr(sc, c, m))?
        .to_owned();
    let cur = maybe_reverify_peer(st, &peer)
        .await
        .map_err(|(sc, c, m)| herr(sc, c, m))?;
    let adm = st.admission.admit_request(&token, &cur).map_err(|e| {
        let (sc, c, m) = e.status_and_code();
        herr(sc, c, m)
    })?;
    let exp = h
        .get("x-herdr-expected-runtime-generation")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|x| !x.is_empty());
    if exp.is_some() && st.app.runtime_generation.as_deref() != exp {
        return rej(SC::CONFLICT, "runtime_generation_mismatch", "gen mismatch");
    }
    let hs: Value = serde_json::from_slice(&body)
        .map_err(|_| herr(SC::BAD_REQUEST, "malformed_request", "bad JSON"))?;
    let target_id = st.admission.local_device_id().to_owned();
    if hs["target_device_id"].as_str() != Some(target_id.as_str()) {
        return rej(SC::FORBIDDEN, "target_device_mismatch", "target mismatch");
    }
    let core_ref = hs["core_ref"].as_str().map(str::to_owned);
    let observe_req = hs["observe"].as_bool();
    let write_req = hs["write"].as_bool().unwrap_or(false);
    let allow_submit = hs["allow_submit"].as_bool().unwrap_or(false);
    let allow_interrupt = hs["allow_interrupt"].as_bool().unwrap_or(false);
    let write_mode = match (observe_req, write_req) {
        (Some(true), false) if !allow_submit && !allow_interrupt => false,
        (Some(false), true) => true,
        _ => {
            st.attach_audit.record(json!({
                "at_ms": epoch_ms(), "event": "write_refused", "caller_device_id": adm.caller_device_id,
                "target_device_id": target_id, "transport": "tailnet_direct", "mode": "observe",
                "terminal_ref": core_ref, "reason": "write_refused", "delivery_state": "not_delivered",
            }));
            return rej(
                SC::FORBIDDEN,
                "write_refused",
                "specify observe=true (read-only) or observe=false with write=true",
            );
        }
    };
    let mode_str = if write_mode { "write" } else { "observe" };
    if write_mode && let Err((sc, code, msg)) = check_global_write_kill_switch(st) {
        st.attach_audit.record(json!({
            "at_ms": epoch_ms(), "event": "write_refused", "caller_device_id": adm.caller_device_id,
            "target_device_id": target_id, "transport": "tailnet_direct", "mode": mode_str,
            "terminal_ref": core_ref, "reason": code, "delivery_state": "not_delivered",
        }));
        return rej(sc, code, msg);
    }
    let term = hs["terminal"].as_str().unwrap_or("");
    let hist = hs["history"].as_u64().unwrap_or(0);
    let cols = hs["cols"]
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(80);
    let rows = hs["rows"]
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .unwrap_or(24);
    let ic = hs["initial_credit_bytes"]
        .as_u64()
        .unwrap_or(u64::from(ATTACH_DEFAULT_CREDIT_WINDOW));
    let bad_p = term.is_empty()
        || term.contains('/')
        || hist > HM_ATTACH_MAX_HISTORY
        || ic == 0
        || ic > u64::from(MAX_CREDIT_WINDOW);
    if bad_p {
        return rej(SC::BAD_REQUEST, "invalid_argument", "params out of bounds");
    }
    let target = if let Some(raw) = core_ref.clone() {
        match crate::core_terminal::parse_core_terminal_ref(&raw) {
            Ok(parsed) if !parsed.address.contains('/') => CoreAttachTarget::Ref { raw, parsed },
            _ => return rej(SC::BAD_REQUEST, "invalid_target", "bad core_ref_v1"),
        }
    } else {
        CoreAttachTarget::Address {
            raw: term.to_owned(),
            address: term.to_owned(),
        }
    };
    let sock = resolve_core_socket(st)?;
    let state_db_path = if write_mode {
        Some(resolve_state_db_path(st)?)
    } else {
        None
    };
    let sid = generate_stream_id()?;
    let exp_gen = hs["expected_generation"].as_str().map(str::to_owned);
    let open_opts = TailnetCoreOpenOpts {
        target,
        expected_generation: exp_gen,
        write: write_mode,
        allow_submit,
        allow_interrupt,
        history: hist,
        cols,
        rows,
        state_db_path,
        stream_id: Some(sid.clone()),
        caller_id: adm.caller_device_id.clone(),
        target_device_id: target_id.clone(),
    };
    let mut opened = tokio::task::spawn_blocking(move || {
        crate::hm_attach::open_local_core_for_tailnet(&sock, open_opts)
    })
    .await
    .map_err(|_| {
        herr(
            SC::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Core open failed",
        )
    })?
    .map_err(|e| {
        if write_mode {
            st.attach_audit.record(json!({
                "at_ms": epoch_ms(), "event": "write_refused", "caller_device_id": adm.caller_device_id,
                "target_device_id": target_id, "transport": "tailnet_direct", "mode": mode_str,
                "terminal_ref": core_ref, "stream_id": sid, "reason": e.0.code,
                "delivery_state": e.0.delivery_state,
            }));
        }
        from_attach_err(e)
    })?;

    let mut core = match tokio::net::UnixStream::from_std(opened.session.stream) {
        Ok(c) => c,
        Err(e) => {
            if let Some(lease) = opened.writer_lease.as_mut() {
                lease.release();
            }
            return Err(herr(
                SC::BAD_GATEWAY,
                "herdr_core_transport_error",
                e.to_string(),
            ));
        }
    };
    let ch = opened.channel;
    if let Err(err) = st.admission.admit_request(&token, &cur) {
        if let Some(lease) = opened.writer_lease.as_mut() {
            lease.release();
        }
        close_core(&mut core, ch).await;
        let (sc, c, m) = err.status_and_code();
        return Err(herr(sc, c, m));
    }
    if write_mode && let Err((sc, code, msg)) = check_global_write_kill_switch(st) {
        if let Some(lease) = opened.writer_lease.as_mut() {
            lease.release();
        }
        close_core(&mut core, ch).await;
        return rej(sc, code, msg);
    }
    let receipt_op_id = opened
        .writer_lease
        .as_ref()
        .map(|l| l.creation_receipt_op_id().to_owned());
    let (ep_id, ep_gen) = (
        opened.session.endpoint_identity,
        opened.session.endpoint_generation,
    );
    let (addr_s, cms) = (opened.facts.address, opened.facts.created_ms);
    let obj_gen = format!("{ep_id}:{addr_s}:{cms}");
    let tref = format!("core_ref_v1|core|{ep_id}|{ep_gen}|{addr_s}|{cms}");
    let meta = json!({
        "stream_id": sid, "target_device_id": target_id, "caller_device_id": adm.caller_device_id,
        "mode": mode_str, "write": write_mode, "allow_submit": allow_submit,
        "allow_interrupt": allow_interrupt, "creation_receipt_op_id": receipt_op_id,
        "address": addr_s, "terminal_ref": tref, "endpoint_identity": ep_id,
        "endpoint_generation": ep_gen, "object_generation": obj_gen, "channel": ch,
        "remote_cols": opened.facts.cols, "remote_rows": opened.facts.rows,
        "resize_notifications": opened.resize_notifications, "screen": opened.facts.screen,
    });
    let gh = st
        .app
        .runtime_generation
        .as_deref()
        .map_or(String::new(), |g| {
            format!("x-herdr-runtime-generation: {g}\r\n")
        });
    let b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&meta).unwrap_or_default());
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nupgrade: {ATTACH_UPGRADE_PROTOCOL}\r\nconnection: Upgrade\r\n{gh}{ATTACH_HEADER_SESSION}: {b64}\r\n\r\n"
    );
    if write_bounded(s, resp.as_bytes()).await.is_err() {
        if let Some(lease) = opened.writer_lease.as_mut() {
            lease.release();
        }
        close_core(&mut core, ch).await;
        return rej(SC::BAD_GATEWAY, "stream_write_error", "101 write failed");
    }
    let (caller_id, core_dec, init_credit) =
        (adm.caller_device_id, opened.session.decoder, ic as usize);
    let ids = [tref, obj_gen, ep_gen, sid];
    Ok(ActiveAttach {
        peer: cur,
        token,
        caller_id,
        target_id,
        write_mode,
        allow_submit,
        allow_interrupt,
        receipt_op_id,
        writer_lease: opened.writer_lease,
        core,
        core_dec,
        ch,
        init_credit,
        leftover,
        ids,
    })
}

pub(super) async fn serve_tailnet_attach_connection(
    mut stream: TailnetStream,
    peer: VerifiedTailnetPeer,
    state: TailnetAppState,
    timer: Arc<dyn TailnetConnTimer>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let rt_gen = state.app.runtime_generation.as_deref();
    #[cfg(not(unix))]
    {
        let _ = (&peer, &timer, &mut shutdown_rx);
        let e = herr(SC::NOT_IMPLEMENTED, "unsupported_platform", "Unix required");
        write_http_err(&mut stream, &e, rt_gen).await;
    }
    #[cfg(unix)]
    match accept_attach_upgrade(&mut stream, peer, &state).await {
        Ok(a) => serve_unix_attach(&mut stream, a, &state, &timer, &mut shutdown_rx).await,
        Err(err) => write_http_err(&mut stream, &err, rt_gen).await,
    }
}

#[cfg(unix)]
enum Close {
    Remote,
    Client(String),
    WriteErr(&'static str),
    Fail(Option<&'static str>, String, String, &'static str),
}
#[cfg(unix)]
fn fail(c: &str, m: &str, d: &'static str) -> Close {
    Close::Fail(None, c.into(), m.into(), d)
}
#[cfg(unix)]
fn fail_aud_deliv(e: &'static str, c: &str, m: &str, d: &'static str) -> Close {
    Close::Fail(Some(e), c.into(), m.into(), d)
}
#[cfg(unix)]
fn fail_aud(e: &'static str, c: &str, m: &str) -> Close {
    fail_aud_deliv(e, c, m, "not_delivered")
}
#[cfg(unix)]
fn proto(m: &str) -> Close {
    fail_aud("protocol_violation", "protocol_violation", m)
}

#[cfg(unix)]
#[derive(Default)]
struct StreamCounters {
    output_frames: u64,
    output_bytes: u64,
    credit_frames: u64,
    resize_frames: u64,
    facts_frames: u64,
    input_frames: u64,
    input_bytes: u64,
    client_resize_frames: u64,
    refused_input_frames: u64,
}

#[cfg(unix)]
async fn write_core_bounded(core: &mut tokio::net::UnixStream, bytes: &[u8]) -> Result<(), ()> {
    tokio::time::timeout(WRITE_TIMEOUT, async {
        core.write_all(bytes).await?;
        core.flush().await
    })
    .await
    .map_err(|_| ())?
    .map_err(|_| ())
}

#[cfg(unix)]
fn check_write_gates(
    a: &ActiveAttach,
    state: &TailnetAppState,
    c: &mut StreamCounters,
) -> Result<(), Close> {
    let deliv = if c.input_frames > 0 {
        "unknown"
    } else {
        "not_delivered"
    };
    if let Err(e) = state.admission.admit_request(&a.token, &a.peer) {
        let (_, code, msg) = e.status_and_code();
        return Err(fail_aud_deliv("revoked", code, msg, deliv));
    }
    if let Err((_, code, msg)) = check_global_write_kill_switch(state) {
        c.refused_input_frames += 1;
        return Err(fail_aud_deliv("input_frame_refused", code, msg, deliv));
    }
    Ok(())
}

#[cfg(unix)]
async fn flush_pending_input(
    a: &mut ActiveAttach,
    state: &TailnetAppState,
    pend_in: &mut VecDeque<(u8, Vec<u8>)>,
    pend_in_bytes: &mut usize,
    c: &mut StreamCounters,
    emit: &(dyn Fn(&str, &str, &str, &StreamCounters) + Sync),
) -> Result<bool, Close> {
    let mut active = false;
    while let Some((kind, payload)) = pend_in.pop_front() {
        if kind == FRAME_KIND_DATA {
            *pend_in_bytes = pend_in_bytes.saturating_sub(payload.len());
        }
        check_write_gates(a, state, c)?;
        if let Some(lease) = a.writer_lease.as_mut()
            && let Err(e) = lease.renew_if_needed(Instant::now())
        {
            let deliv = if c.input_frames > 0 {
                "unknown"
            } else {
                "not_delivered"
            };
            return Err(fail_aud_deliv("lease_lost", &e.0.code, &e.0.message, deliv));
        }
        let enc = encode_frame(a.ch, kind, &payload).expect("bounded input frame");
        if write_core_bounded(&mut a.core, &enc).await.is_err() {
            return Err(fail(
                "herdr_core_transport_error",
                "Core input write failed; no keystrokes replayed",
                "unknown",
            ));
        }
        if kind == FRAME_KIND_DATA {
            c.input_frames += 1;
            c.input_bytes += payload.len() as u64;
            emit("input_frame_accepted", "ok", "delivered", c);
        } else if kind == FRAME_KIND_RESIZE {
            c.client_resize_frames += 1;
            emit("resize_accepted", "ok", "delivered", c);
        }
        active = true;
    }
    Ok(active)
}

#[cfg(unix)]
async fn write_bounded(s: &mut TailnetStream, bytes: &[u8]) -> Result<(), &'static str> {
    tokio::time::timeout(WRITE_TIMEOUT, async {
        s.write_all(bytes).await?;
        s.flush().await
    })
    .await
    .map_err(|_| "stream_write_timeout")?
    .map_err(|_| "stream_write_error")
}

#[cfg(unix)]
async fn close_core(core: &mut tokio::net::UnixStream, ch: u32) {
    if let Ok(enc) = encode_frame(ch, FRAME_KIND_CLOSE, &[]) {
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            let _ = core.write_all(&enc).await;
            let _ = core.flush().await;
        })
        .await;
    }
}

#[cfg(unix)]
async fn reverify_whois(
    st: &TailnetAppState,
    p: &VerifiedTailnetPeer,
    tok: &str,
) -> Result<VerifiedTailnetPeer, (&'static str, &'static str)> {
    let addr = std::net::SocketAddr::new(std::net::IpAddr::V4(p.peer_ip), p.peer_port);
    let Ok(Ok(w)) = tokio::time::timeout(WHOIS_OUTER_TIMEOUT, st.local_api.whois(addr)).await
    else {
        return Err(("tailnet_whois_unavailable", "WhoIs re-verify failed"));
    };
    if w.validate_peer_admission(p.peer_ip, &st.self_user_id)
        .is_err()
    {
        return Err(("tailnet_identity_mismatch", "WhoIs peer unauthorized"));
    }
    let up = VerifiedTailnetPeer {
        peer_ip: p.peer_ip,
        peer_port: p.peer_port,
        node_stable_id: w.node_stable_id,
        user_id: w.user_id,
        verified_at_mono_ms: st.admission.clock().monotonic_ms(),
    };
    st.admission.admit_request(tok, &up).map_err(|e| {
        let (_, c, m) = e.status_and_code();
        (c, m)
    })?;
    Ok(up)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn send_f(
    s: &mut TailnetStream,
    st: &TailnetAppState,
    token: &str,
    peer: &VerifiedTailnetPeer,
    ch: u32,
    kind: u8,
    payload: &[u8],
    deliv: &'static str,
) -> Result<(), Close> {
    st.admission.admit_request(token, peer).map_err(|e| {
        let (_, c, m) = e.status_and_code();
        fail_aud_deliv("revoked", c, m, deliv)
    })?;
    let enc = encode_frame(ch, kind, payload).expect("bounded frame");
    write_bounded(s, &enc).await.map_err(Close::WriteErr)
}

#[cfg(unix)]
async fn serve_unix_attach(
    stream: &mut TailnetStream,
    mut a: ActiveAttach,
    state: &TailnetAppState,
    timer: &Arc<dyn TailnetConnTimer>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let ch = a.ch;
    let mode_str = if a.write_mode { "write" } else { "observe" };
    let mut c = StreamCounters::default();
    let emit = {
        let (caller_id, target_id, ids, receipt_op_id) = (
            a.caller_id.clone(),
            a.target_id.clone(),
            a.ids.clone(),
            a.receipt_op_id.clone(),
        );
        let (allow_submit, allow_interrupt) = (a.allow_submit, a.allow_interrupt);
        move |ev: &str, reason: &str, deliv: &str, cnt: &StreamCounters| {
            state.attach_audit.record(json!({
                "at_ms": epoch_ms(), "event": ev, "caller_device_id": caller_id,
                "target_device_id": target_id, "transport": "tailnet_direct", "mode": mode_str,
                "allow_submit": allow_submit, "allow_interrupt": allow_interrupt,
                "creation_receipt_op_id": receipt_op_id,
                "terminal_ref": ids[0], "object_generation": ids[1], "endpoint_generation": ids[2],
                "stream_id": ids[3], "output_frames": cnt.output_frames,
                "output_bytes": cnt.output_bytes, "credit_frames": cnt.credit_frames,
                "resize_frames": cnt.resize_frames, "facts_frames": cnt.facts_frames,
                "input_frames": cnt.input_frames, "input_bytes": cnt.input_bytes,
                "client_resize_frames": cnt.client_resize_frames,
                "refused_input_frames": cnt.refused_input_frames,
                "reason": reason, "delivery_state": deliv,
            }));
        }
    };
    emit("attach_start", "opened", "delivered", &c);
    if a.write_mode {
        emit("lease_acquired", "acquired", "delivered", &c);
    }

    let mut c_dec = FrameDecoder::default();
    if !a.leftover.is_empty() {
        c_dec.push(&a.leftover);
    }
    let (mut pend_out, mut pend_ctl) = (VecDeque::<u8>::new(), VecDeque::<(u8, Vec<u8>)>::new());
    let (mut pend_in, mut pend_in_bytes) = (VecDeque::<(u8, Vec<u8>)>::new(), 0usize);
    let mut rate_limiter =
        WriterInputRateLimiter::new_at_ms(state.admission.clock().monotonic_ms());
    let (mut core_closed, mut credit) = (false, a.init_credit);
    let mut rev_rx = state.admission.subscribe_revocation_updates();
    let mut ks_rx = state.attach_audit.subscribe_write_enabled();
    let mut whois_sleep = timer.sleep(Duration::from_millis(TAILNET_WHOIS_REVERIFY_AGE_MS));
    let mut idle_sleep = timer.sleep(TAILNET_ATTACH_IDLE_TIMEOUT);
    let mut max_sleep = timer.sleep(TAILNET_ATTACH_MAX_LIFETIME);
    let (mut core_buf, mut client_buf) = ([0u8; 16 * 1024], [0u8; 8 * 1024]);

    let outcome: Close = 'stream: loop {
        loop {
            match a.core_dec.next_frame() {
                Ok(Some(f)) if f.channel != ch => continue,
                Ok(Some(f)) => match f.kind {
                    FRAME_KIND_DATA if !f.payload.is_empty() => pend_out.extend(f.payload),
                    FRAME_KIND_DATA => {}
                    FRAME_KIND_RESIZE if parse_resize_payload(&f.payload).is_some() => {
                        pend_ctl.push_back((FRAME_KIND_RESIZE, f.payload));
                    }
                    FRAME_KIND_FACTS if f.payload.len() <= MAX_FRAME_PAYLOAD => {
                        pend_ctl.push_back((FRAME_KIND_FACTS, f.payload));
                    }
                    FRAME_KIND_CLOSE => {
                        core_closed = true;
                        break;
                    }
                    _ => {
                        break 'stream fail(
                            "invalid_runtime_response",
                            "bad Core frame",
                            "unknown",
                        );
                    }
                },
                Ok(None) => break,
                Err(e) => break 'stream Close::Fail(None, e.0.code, e.0.message, "unknown"),
            }
        }

        let mut active = false;
        let out_deliv = if a.write_mode && c.input_frames > 0 {
            "unknown"
        } else {
            "not_delivered"
        };
        while let Some((kind, payload)) = pend_ctl.pop_front() {
            if let Err(cl) = send_f(
                stream, state, &a.token, &a.peer, ch, kind, &payload, out_deliv,
            )
            .await
            {
                break 'stream cl;
            }
            if kind == FRAME_KIND_RESIZE {
                c.resize_frames += 1;
            } else {
                c.facts_frames += 1;
            }
            active = true;
        }
        while !pend_out.is_empty() && credit > 0 {
            let n = pend_out.len().min(credit).min(MAX_FRAME_PAYLOAD);
            let chunk: Vec<u8> = pend_out.drain(..n).collect();
            if let Err(cl) = send_f(
                stream,
                state,
                &a.token,
                &a.peer,
                ch,
                FRAME_KIND_DATA,
                &chunk,
                out_deliv,
            )
            .await
            {
                break 'stream cl;
            }
            credit -= n;
            c.output_frames += 1;
            c.output_bytes += n as u64;
            active = true;
            if let Ok(cr) = u32::try_from(n) {
                let cf = encode_frame(ch, FRAME_KIND_CREDIT, &encode_credit_payload(cr)).unwrap();
                if write_core_bounded(&mut a.core, &cf).await.is_err() {
                    break 'stream fail("herdr_core_transport_error", "Core credit err", "unknown");
                }
            }
        }
        if core_closed && pend_out.is_empty() {
            break 'stream Close::Remote;
        }

        // Client -> server: observe accepts ONLY CREDIT/CLOSE; write accepts CREDIT/CLOSE/DATA/RESIZE
        // under admission, kill switch, explicit submit/interrupt gates, and hard caps.
        let mut client_close: Option<String> = None;
        loop {
            match c_dec.next_frame() {
                Ok(Some(f)) if f.channel == ch && f.kind == FRAME_KIND_CREDIT => {
                    let added = (f.payload.len() == 4)
                        .then(|| {
                            u32::from_le_bytes(f.payload.as_slice().try_into().unwrap()) as usize
                        })
                        .filter(|&n| {
                            n > 0 && credit.saturating_add(n) <= MAX_CREDIT_WINDOW as usize
                        });
                    let Some(added) = added else {
                        break 'stream proto("bad CREDIT");
                    };
                    credit += added;
                    c.credit_frames += 1;
                    active = true;
                }
                Ok(Some(f)) if f.channel == ch && f.kind == FRAME_KIND_CLOSE => {
                    let r = serde_json::from_slice::<Value>(&f.payload)
                        .ok()
                        .and_then(|val| val["reason"].as_str().map(sanitize_for_message))
                        .unwrap_or_else(|| "client_close".to_owned());
                    client_close = Some(r);
                    break;
                }
                Ok(Some(f)) if a.write_mode && f.channel == ch && f.kind == FRAME_KIND_DATA => {
                    if let Err(cl) = check_write_gates(&a, state, &mut c) {
                        break 'stream cl;
                    }
                    if f.payload.is_empty() {
                        continue;
                    }
                    if f.payload.len() > MAX_WRITER_INPUT_FRAME_BYTES {
                        c.refused_input_frames += 1;
                        break 'stream fail_aud(
                            "input_frame_refused",
                            "write_refused",
                            "input frame exceeds maximum single-frame byte limit; closing without truncating",
                        );
                    }
                    if let Some(v) = detect_unconfirmed_control_bytes(
                        &f.payload,
                        a.allow_submit,
                        a.allow_interrupt,
                    ) {
                        c.refused_input_frames += 1;
                        break 'stream match v {
                            ControlKeyGateViolation::Interrupt => fail_aud(
                                "input_frame_refused",
                                "interrupt_key_authorization_required",
                                "interrupt key requires explicit allow_interrupt; input was not delivered",
                            ),
                            ControlKeyGateViolation::Submit => fail_aud(
                                "input_frame_refused",
                                "submit_key_authorization_required",
                                "submit key requires explicit allow_submit; input was not delivered",
                            ),
                        };
                    }
                    let now_ms = state.admission.clock().monotonic_ms();
                    if let Err(reason) = rate_limiter.try_consume_at_ms(f.payload.len(), now_ms) {
                        c.refused_input_frames += 1;
                        break 'stream fail_aud(
                            "input_frame_refused",
                            "write_refused",
                            &format!("{reason}; closing without truncating"),
                        );
                    }
                    if pend_in.len() >= MAX_WRITER_INPUT_QUEUE_DEPTH
                        || pend_in_bytes.saturating_add(f.payload.len())
                            > MAX_WRITER_INPUT_QUEUE_BYTES
                    {
                        c.refused_input_frames += 1;
                        break 'stream fail_aud(
                            "input_frame_refused",
                            "write_refused",
                            "attach writer input queue depth exceeded; closing without truncating",
                        );
                    }
                    pend_in_bytes += f.payload.len();
                    pend_in.push_back((FRAME_KIND_DATA, f.payload));
                }
                Ok(Some(f)) if a.write_mode && f.channel == ch && f.kind == FRAME_KIND_RESIZE => {
                    if parse_resize_payload(&f.payload).is_none() {
                        break 'stream proto("bad RESIZE");
                    }
                    if let Err(cl) = check_write_gates(&a, state, &mut c) {
                        break 'stream cl;
                    }
                    if let Some((FRAME_KIND_RESIZE, last)) = pend_in.back_mut() {
                        *last = f.payload;
                    } else if pend_in.len() >= MAX_WRITER_INPUT_QUEUE_DEPTH {
                        c.refused_input_frames += 1;
                        break 'stream fail_aud(
                            "input_frame_refused",
                            "write_refused",
                            "attach writer input queue depth exceeded",
                        );
                    } else {
                        pend_in.push_back((FRAME_KIND_RESIZE, f.payload));
                    }
                }
                Ok(Some(f)) => {
                    let inp = matches!(
                        f.kind,
                        FRAME_KIND_DATA
                            | FRAME_KIND_RESIZE
                            | FRAME_KIND_FOCUS
                            | FRAME_KIND_AUTOMATIC_INPUT
                    );
                    if inp {
                        c.refused_input_frames += 1;
                        break 'stream fail_aud(
                            "input_frame_refused",
                            "write_refused",
                            if a.write_mode {
                                "unsupported client control frame"
                            } else {
                                "observe only"
                            },
                        );
                    }
                    break 'stream proto("bad frame");
                }
                Ok(None) => break,
                Err(e) => break 'stream proto(&e.0.message),
            }
        }
        if !pend_in.is_empty() {
            match flush_pending_input(
                &mut a,
                state,
                &mut pend_in,
                &mut pend_in_bytes,
                &mut c,
                &emit,
            )
            .await
            {
                Ok(flushed) => active |= flushed,
                Err(cl) => break 'stream cl,
            }
        }
        if let Some(r) = client_close {
            break 'stream Close::Client(r);
        }
        if active {
            idle_sleep = timer.sleep(TAILNET_ATTACH_IDLE_TIMEOUT);
            if !pend_out.is_empty() && credit > 0 {
                continue 'stream;
            }
        }

        let allow_core = !core_closed
            && pend_out.len() < MAX_PENDING_BUFFER
            && (credit > 0 || pend_out.is_empty());
        let w_deliv = if a.write_mode && c.input_frames > 0 {
            "unknown"
        } else {
            "not_delivered"
        };
        tokio::select! {
            biased;
            chg = shutdown_rx.changed() => if chg.is_err() || *shutdown_rx.borrow() {
                break 'stream fail("tailnet_listener_shutdown", "listener shut down", w_deliv);
            },
            ks = ks_rx.changed(), if a.write_mode => if ks.is_ok() && !*ks_rx.borrow() {
                break 'stream fail_aud_deliv(
                    "write_kill_switch_disabled",
                    "write_refused",
                    "tailnet attach write disabled by global kill switch",
                    w_deliv,
                );
            },
            rev = rev_rx.changed() => if rev.is_ok()
                && let Err(e) = state.admission.admit_request(&a.token, &a.peer)
            {
                let (_, code, msg) = e.status_and_code();
                break 'stream fail_aud_deliv("revoked", code, msg, w_deliv);
            },
            _ = &mut whois_sleep => match reverify_whois(state, &a.peer, &a.token).await {
                Ok(p) => {
                    a.peer = p;
                    if a.write_mode && let Err((_, code, msg)) = check_global_write_kill_switch(state) {
                        break 'stream fail_aud_deliv("write_kill_switch_disabled", code, msg, w_deliv);
                    }
                    emit("whois_reverified", "ok", "delivered", &c);
                    whois_sleep = timer.sleep(Duration::from_millis(TAILNET_WHOIS_REVERIFY_AGE_MS));
                }
                Err((code, msg)) => break 'stream fail_aud_deliv("revoked", code, msg, w_deliv),
            },
            _ = &mut max_sleep => break 'stream fail("stream_max_lifetime", "30m max", if a.write_mode && c.input_frames > 0 { "unknown" } else { "delivered" }),
            _ = &mut idle_sleep => break 'stream fail("stream_idle_timeout", "5m idle", if a.write_mode && c.input_frames > 0 { "unknown" } else { "delivered" }),
            r = stream.read(&mut client_buf) => match r {
                Ok(0) => break 'stream Close::Client("client_disconnect".into()),
                Ok(n) => c_dec.push(&client_buf[..n]),
                Err(_) => break 'stream Close::WriteErr("client_transport_error"),
            },
            r = a.core.read(&mut core_buf), if allow_core => match r {
                Ok(0) => break 'stream fail("herdr_core_eof", "Core EOF", if a.write_mode && c.input_frames > 0 { "unknown" } else { "not_delivered" }),
                Ok(n) => a.core_dec.push(&core_buf[..n]),
                Err(_) => break 'stream fail("herdr_core_transport_error", "Core read", if a.write_mode && c.input_frames > 0 { "unknown" } else { "not_delivered" }),
            },
        }
    };

    // Never replay queued unforwarded input frames on teardown.
    drop(pend_in);
    let (reason, deliv, close_p) = match outcome {
        Close::Remote => ("remote_close".to_owned(), "delivered", Some(Vec::new())),
        Close::Client(r) => (r, "delivered", None),
        Close::WriteErr(r) => (r.to_owned(), "unknown", None),
        Close::Fail(ev, code, msg, deliv) => {
            if let Some(e) = ev {
                emit(e, &code, deliv, &c);
            }
            let p = serde_json::to_vec(&json!({
                "reason": code, "code": code, "message": msg, "delivery_state": deliv
            }))
            .unwrap_or_default();
            (code, deliv, Some(p))
        }
    };
    // Release the single-writer lease BEFORE sending CLOSE/FIN to the client so
    // any sequential writer immediately after client exit observes a free lease.
    if let Some(mut lease) = a.writer_lease.take() {
        lease.release();
        emit("lease_released", &reason, deliv, &c);
    }
    close_core(&mut a.core, ch).await;
    if let Some(p) = close_p
        && let Ok(enc) = encode_frame(ch, FRAME_KIND_CLOSE, &p)
    {
        let _ = write_bounded(stream, &enc).await;
    }
    let _ = stream.shutdown().await;
    emit("attach_close", &reason, deliv, &c);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::core_terminal::{CoreCreationReceipt, record_creation_receipt};
    use crate::hm::{HmLocalCoreContext, OutputFormat, exit_code};
    use crate::hm_attach::tests::{
        FakeAttachCoreServer, FakeAttachCoreState, PtyPair, termios_equal,
    };
    use crate::hm_attach::{AttachIo, DETACH_KEY, handle_attach_with_io};
    use crate::mcp_http::tailnet::{self as tn, tests as tnt};
    use crate::mcp_stdio_shim::{
        CrossDeviceClientConfig, CrossDeviceTailnetRouter, TailnetStatusProvider,
    };
    use crate::state_store::StateStore;
    use crate::tailnet_auth::test_support::{FakeTailnetClock, TestEd25519Keypair};
    use crate::tailnet_auth::{TailnetAdmissionState, TailnetClock};
    use crate::tailnet_localapi::{LocalApiError, TailnetStatus, TailnetWhoIs};
    use std::collections::HashMap;
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, Ipv4Addr, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex as StdMutex, mpsc};

    const TARGET_IP: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 99);
    const CALLER_IP: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 11);
    const JTI: &str = "dtok_0123456789abcdef0123456789abcdef";
    const T5: Duration = Duration::from_secs(5);
    type Attached = (
        std::thread::JoinHandle<crate::hm::HmResponse>,
        OwnedFd,
        Arc<StdMutex<Vec<u8>>>,
        mpsc::Receiver<usize>,
    );

    fn unique_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("herdr-ha3f-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn join_5s<T: Send + 'static>(h: std::thread::JoinHandle<T>, label: &str) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(h.join());
        });
        rx.recv_timeout(T5)
            .unwrap_or_else(|_| panic!("timeout '{label}'"))
            .unwrap()
    }

    struct VTimer(
        Arc<FakeTailnetClock>,
        watch::Sender<u64>,
        watch::Sender<usize>,
    );
    impl VTimer {
        fn new(c: Arc<FakeTailnetClock>) -> Arc<Self> {
            Arc::new(Self(
                c.clone(),
                watch::channel(c.monotonic_ms()).0,
                watch::channel(0).0,
            ))
        }
        fn advance(&self, ms: u64) {
            self.0.advance_ms(ms);
            self.1.send_replace(self.0.monotonic_ms());
        }
        fn whois_arms(&self) -> usize {
            *self.2.borrow()
        }
        async fn wait_whois(&self, n: usize) {
            let mut rx = self.2.subscribe();
            tokio::time::timeout(T5, rx.wait_for(|&c| c >= n))
                .await
                .expect("arm")
                .unwrap();
        }
    }
    impl TailnetConnTimer for VTimer {
        fn sleep(&self, d: Duration) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            let target = self.0.monotonic_ms().saturating_add(d.as_millis() as u64);
            let is_w = d == Duration::from_millis(TAILNET_WHOIS_REVERIFY_AGE_MS);
            let (mut rx, wtx) = (self.1.subscribe(), self.2.clone());
            Box::pin(async move {
                if is_w {
                    wtx.send_modify(|c| *c += 1);
                }
                let _ = rx.wait_for(|&now| now >= target).await;
            })
        }
    }

    struct StaticStatus(TailnetStatus);
    impl TailnetStatusProvider for StaticStatus {
        fn local_status(&self) -> Result<TailnetStatus, LocalApiError> {
            Ok(self.0.clone())
        }
    }
    struct NotifyBuf(Arc<StdMutex<Vec<u8>>>, mpsc::Sender<usize>);
    impl std::io::Write for NotifyBuf {
        fn write(&mut self, d: &[u8]) -> std::io::Result<usize> {
            let mut g = self.0.lock().unwrap();
            g.extend_from_slice(d);
            let _ = self.1.send(g.len());
            Ok(d.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Rig {
        rt: tokio::runtime::Runtime,
        timer: Arc<VTimer>,
        key: TestEd25519Keypair,
        token: String,
        admission: Arc<TailnetAdmissionState>,
        api: Arc<tnt::FakeLocalApi>,
        audit: TailnetAttachAuditLog,
        store: Arc<Mutex<StateStore>>,
        port: u16,
        bg: (watch::Sender<bool>, Vec<tokio::task::JoinHandle<()>>),
        cfg: CrossDeviceClientConfig,
        core: FakeAttachCoreServer,
        ch: (mpsc::Receiver<()>, mpsc::Sender<()>, mpsc::Receiver<u32>),
        data_rx: mpsc::Receiver<Vec<u8>>,
        resize_rx: mpsc::Receiver<(u16, u16)>,
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = self.bg.0.send(true);
            if let Some(edge) = self.bg.1.pop() {
                edge.abort();
            }
            for t in self.bg.1.drain(..) {
                let _ = self
                    .rt
                    .block_on(async { tokio::time::timeout(T5, t).await });
            }
        }
    }
    impl Rig {
        fn start(
            root: &Path,
            label: &str,
            scr: &[u8],
            live: &[u8],
            rz: Option<(u16, u16)>,
            seed: [u8; 32],
        ) -> Self {
            let ((ftx, frx), (ltx, lrx), (ctx, crx)) =
                (mpsc::channel(), mpsc::channel(), mpsc::channel());
            let ((dtx, drx), (rtx, rrx)) = (mpsc::channel(), mpsc::channel());
            let mut st = FakeAttachCoreState::live("t7");
            (st.first_screen, st.live_output, st.send_resize_before_paint) =
                (scr.to_vec(), live.to_vec(), rz);
            st.first_paint_sent_tx = Some(ftx);
            st.live_trigger_rx = if live.is_empty() { None } else { Some(lrx) };
            st.credit_received_tx = Some(ctx);
            st.data_received_tx = Some(dtx);
            st.client_resize_tx = Some(rtx);
            let core = FakeAttachCoreServer::start(label, st);
            let sub = root.join(label);
            std::fs::create_dir_all(&sub).unwrap();
            let rt = tokio::runtime::Runtime::new().unwrap();
            let clk = Arc::new(FakeTailnetClock::new(tnt::BASE_NOW_MS, 10_000));
            let timer = VTimer::new(clk.clone());
            let key = TestEd25519Keypair::from_seed(tnt::TEST_KID, seed);
            let ks = key.public_keys_map();
            let cl = tnt::make_claims(tnt::BASE_NOW_MS, 1, tnt::CALLER_DEV_A, JTI);
            let token = key.sign_direct_token(&cl);
            let fl = Some(sub.join("floor.json"));
            let admission = Arc::new(
                TailnetAdmissionState::new(tnt::TARGET_DEV.into(), fl, clk.clone()).unwrap(),
            );
            admission.set_public_keys(&ks).unwrap();
            let env = key.sign_revocation_snapshot(&tnt::make_snapshot(tnt::BASE_NOW_MS, 1));
            admission.ingest_snapshot_envelope(&env, Some(&ks)).unwrap();
            let api = Arc::new(tnt::FakeLocalApi::new(
                CALLER_IP,
                tnt::CALLER_NODE_ID,
                tnt::SELF_USER_ID,
            ));
            let app = tnt::build_app_state(&sub, None, json!({"workspaces": []}));
            let store = app.state_store.clone();
            let (sock, tok_c) = (core.socket_path.clone(), token.clone());
            let (port, eorig, bg, audit) = rt.block_on(async {
                let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = tcp.local_addr().unwrap().port();
                let b = tn::BoundedTailnetListener::new_for_local_test(tcp, CALLER_IP, api.clone(), tnt::SELF_USER_ID.into(), clk).unwrap();
                let mut ts = TailnetAppState::new(app, admission.clone(), api.clone(), tnt::SELF_USER_ID.into(), format!("{TARGET_IP}:{port}"));
                ts.core_socket_override = Some(sock);
                let (audit, ast, (stx, srx), t) = (ts.attach_audit.clone(), ts.clone(), watch::channel(false), timer.clone());
                let t1 = tokio::spawn(async move { tn::serve_tailnet_with_attach(b, tn::tailnet_router(ts), Some(ast), t, srx).await });
                let devs = json!({"ok": true, "devices": [{"device_id": tnt::TARGET_DEV, "name": "peer-box", "authorization": "authorized", "scheduling": "enabled", "connection": "online", "health": "healthy", "runtime_version": "1.4.1", "runtime_generation": "gen-a5a-test", "last_seen_at_ms": tnt::BASE_NOW_MS}]});
                let iss = json!({"ok": true, "token": tok_c, "target_device_id": tnt::TARGET_DEV, "iat_ms": tnt::BASE_NOW_MS, "exp_ms": tnt::BASE_NOW_MS + 900_000, "target_tailnet_endpoint": {"ip": TARGET_IP.to_string(), "port": port}});
                let er = axum::Router::new()
                    .route("/devices", axum::routing::get(move || async move { axum::Json(devs.clone()) }))
                    .route("/devices/direct-tokens/issue", axum::routing::post(move || async move { axum::Json(iss.clone()) }));
                let el = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let eorig = format!("http://{}", el.local_addr().unwrap());
                let t2 = tokio::spawn(async move { let _ = axum::serve(el, er).await; });
                (port, eorig, (stx, vec![t1, t2]), audit)
            });
            let cfg = CrossDeviceClientConfig::for_test(
                tnt::CALLER_DEV_A.into(),
                "default".into(),
                eorig,
                "caller-cred".into(),
                5,
                "hash-ha3".into(),
            );
            Self {
                rt,
                timer,
                key,
                token,
                admission,
                api,
                audit,
                store,
                port,
                bg,
                cfg,
                core,
                ch: (frx, ltx, crx),
                data_rx: drx,
                resize_rx: rrx,
            }
        }
        fn seed_receipt(&self, addr: &str) -> String {
            let (core_id, created_ms) = {
                let g = self.core.state.lock().unwrap();
                (g.core_id.clone(), g.terminal_created_ms)
            };
            let op_id = format!("core_run_ha4_{addr}");
            let receipt = CoreCreationReceipt {
                schema_version: 1,
                op_id: op_id.clone(),
                source: "terminal.run".to_owned(),
                task_id: None,
                core_id,
                address: addr.to_owned(),
                created_ms,
                cwd: "/tmp".to_owned(),
                recorded_at_ms: created_ms,
            };
            let mut g = self.store.lock().unwrap();
            record_creation_receipt(&mut g, &receipt).unwrap();
            op_id
        }
        fn has_active_lease(&self) -> bool {
            let g = self.store.lock().unwrap();
            g.operation_ledgers_by_phase("terminal_core_attach_writer_lease", "reserved")
                .unwrap()
                .iter()
                .any(|r| r.state.as_deref() == Some("pending"))
        }
        fn client_ctx(&self, root: &Path) -> HmLocalCoreContext {
            mk_client_ctx(self.cfg.clone(), self.port, root.join("unused.sock"))
        }
        fn run_sync(&self, root: &Path, args: &[&str]) -> crate::hm::HmResponse {
            let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let ctx = self.client_ctx(root);
            let mut sink = std::io::sink();
            let io = AttachIo {
                stdin_fd: None,
                tty_fd: None,
                output: &mut sink,
                install_signals: false,
            };
            handle_attach_with_io(&argv, None, OutputFormat::Json, &ctx, io)
        }
        fn raw_writer_upgrade(
            &self,
            allow_submit: bool,
            allow_interrupt: bool,
        ) -> (TcpStream, Vec<u8>) {
            let mut conn = TcpStream::connect(format!("127.0.0.1:{}", self.port)).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            conn.set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let body = serde_json::to_vec(&json!({
                "target_device_id": tnt::TARGET_DEV, "terminal": "t7",
                "observe": false, "write": true,
                "allow_submit": allow_submit, "allow_interrupt": allow_interrupt,
                "cols": 80, "rows": 24,
            }))
            .unwrap();
            write!(
                conn,
                "POST {ATTACH_STREAM_PATH} HTTP/1.1\r\nHost: {TARGET_IP}:{}\r\nAuthorization: Bearer {}\r\nConnection: Upgrade\r\nUpgrade: {ATTACH_UPGRADE_PROTOCOL}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                self.port, self.token, body.len()
            )
            .unwrap();
            conn.write_all(&body).unwrap();
            conn.flush().unwrap();
            let mut buf = Vec::with_capacity(1024);
            let mut tmp = [0u8; 512];
            let (end, sep) = loop {
                if let Some(pos) = find_http_head_end(&buf) {
                    break pos;
                }
                let n = conn.read(&mut tmp).unwrap();
                assert!(n > 0, "EOF before 101");
                buf.extend_from_slice(&tmp[..n]);
            };
            assert!(buf.starts_with(b"HTTP/1.1 101 "));
            (conn, buf[end + sep..].to_vec())
        }
        fn spawn_client(
            &self,
            root: &Path,
            args: &[&str],
            stdin_fd: RawFd,
            tty_fd: Option<RawFd>,
            install_signals: bool,
            owned: Option<OwnedFd>,
        ) -> (
            std::thread::JoinHandle<crate::hm::HmResponse>,
            Arc<StdMutex<Vec<u8>>>,
            mpsc::Receiver<usize>,
        ) {
            let (buf, (tx, rx)) = (Arc::new(StdMutex::new(Vec::new())), mpsc::channel());
            let (bc, cfg, port, unused) = (
                buf.clone(),
                self.cfg.clone(),
                self.port,
                root.join("unused.sock"),
            );
            let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let h = std::thread::spawn(move || {
                let ctx = mk_client_ctx(cfg, port, unused);
                let mut w = NotifyBuf(bc, tx);
                let io = AttachIo {
                    stdin_fd: Some(stdin_fd),
                    tty_fd,
                    output: &mut w,
                    install_signals,
                };
                let r = handle_attach_with_io(&argv, None, OutputFormat::Text, &ctx, io);
                drop(owned);
                r
            });
            (h, buf, rx)
        }
        fn attach_pipe(&self, root: &Path, args: &[&str], wait_needle: &str) -> Attached {
            let mut f = [-1i32; 2];
            assert_eq!(unsafe { libc::pipe(f.as_mut_ptr()) }, 0);
            let (stdin_r, stdin_w) =
                unsafe { (OwnedFd::from_raw_fd(f[0]), OwnedFd::from_raw_fd(f[1])) };
            let rfd = stdin_r.as_raw_fd();
            let (h, buf, rx) = self.spawn_client(root, args, rfd, None, false, Some(stdin_r));
            wait_out(&buf, &rx, wait_needle);
            (h, stdin_w, buf, rx)
        }
        fn attach(&self, root: &Path, args: &[&str], wait_needle: &str) -> Attached {
            let res = self.attach_pipe(root, args, wait_needle);
            self.ch.0.recv_timeout(T5).expect("first paint ack");
            res
        }
    }

    fn mk_client_ctx(
        cfg: CrossDeviceClientConfig,
        port: u16,
        unused: PathBuf,
    ) -> HmLocalCoreContext {
        let rw = HashMap::from([(format!("{TARGET_IP}:{port}"), format!("127.0.0.1:{port}"))]);
        let st = TailnetStatus {
            backend_state: "Running".into(),
            self_node_stable_id: tnt::CALLER_NODE_ID.into(),
            self_user_id: tnt::SELF_USER_ID.into(),
            tailscale_ipv4s: vec![CALLER_IP],
        };
        let rtr = CrossDeviceTailnetRouter::new_for_test(Box::new(StaticStatus(st)), rw);
        HmLocalCoreContext::for_core_socket(unused).with_cross_device(cfg, rtr)
    }

    fn wait_out(buf: &Arc<StdMutex<Vec<u8>>>, rx: &mpsc::Receiver<usize>, needle: &str) {
        let dl = std::time::Instant::now() + T5;
        while !String::from_utf8_lossy(&buf.lock().unwrap()).contains(needle) {
            let rem = dl.saturating_duration_since(std::time::Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for '{needle}'");
            rx.recv_timeout(rem)
                .unwrap_or_else(|_| panic!("timed out waiting for '{needle}'"));
        }
    }
    fn assert_no_leak(audit: &[Value], forbidden: &[&str]) {
        let j = serde_json::to_string(audit).unwrap();
        for s in forbidden {
            assert!(!j.contains(s), "audit leaked forbidden string");
        }
    }

    #[test]
    fn tailnet_attach_main_path_first_screen_live_output_lifetime_and_clean_detach() {
        let root = unique_dir("main");
        let scr = b"\x1b[2JFIRST_SCREEN_REMOTE_PAYLOAD\r\n";
        let live = b"LIVE_REMOTE_OUTPUT_AFTER_70S\r\n";
        let mut rig = Rig::start(&root, "ha3m", scr, live, Some((120, 40)), [7u8; 32]);
        let (client, stdin_w, out_buf, out_rx) = rig.attach(
            &root,
            &["peer-box/t7", "--observe"],
            "FIRST_SCREEN_REMOTE_PAYLOAD",
        );
        assert!(rig.ch.2.recv_timeout(T5).expect("credit") > 0);
        let init_whois = rig.api.whois_peer_ports().len();
        assert!(init_whois >= 1);

        // Survive 30s WhoIs re-verify AND >60s virtual time (own stream lifetime, not 60s MCP cap).
        rig.rt.block_on(async {
            for step in 1..=2 {
                rig.timer.wait_whois(step).await;
                rig.timer.advance(35_000);
                rig.api.wait_whois_calls(init_whois + step).await;
            }
        });

        rig.ch.1.send(()).unwrap();
        wait_out(&out_buf, &out_rx, "LIVE_REMOTE_OUTPUT_AFTER_70S");
        let keys = [b'x', b'y', b'\n', DETACH_KEY];
        let wn = unsafe { libc::write(stdin_w.as_raw_fd(), keys.as_ptr().cast(), keys.len()) };
        assert_eq!(wn, keys.len() as isize);
        drop(stdin_w);

        let resp = join_5s(client, "main-client");
        assert_eq!(
            resp.exit_code,
            exit_code::OK,
            "p={} e={}",
            resp.payload,
            resp.stderr
        );
        let d = &resp.payload["data"];
        for (k, v) in [
            ("transport", json!("tailnet_direct")),
            ("mode", json!("observe")),
            ("detach_reason", json!("local_detach")),
            ("terminal_killed", json!(false)),
            ("output_continuity", json!("not_guaranteed")),
            ("resize_events", json!(1)),
            ("remote_cols", json!(120)),
            ("remote_rows", json!(40)),
        ] {
            assert_eq!(d[k], v, "field {k}");
        }
        assert_eq!(d["route"]["fallback_from_tailnet"], false);
        assert_eq!(d["target_device"]["device_id"], tnt::TARGET_DEV);
        let sid = d["stream_id"].as_str().unwrap();
        assert!(sid.starts_with("astrm_"));

        rig.core.wait_and_stop();
        {
            let cs = rig.core.state.lock().unwrap();
            assert_eq!(cs.attach_requests[0]["params"]["observe"], true);
            assert!(
                cs.received_close
                    && cs.received_forbidden_client_frames.is_empty()
                    && !cs.terminal_killed
            );
        }

        let audit = rig.audit.snapshot();
        assert!(audit.iter().any(|e| e["event"] == "attach_start"));
        assert!(audit.iter().any(|e| e["event"] == "whois_reverified"));
        let cl = audit
            .iter()
            .find(|e| e["event"] == "attach_close")
            .expect("attach_close");
        assert_eq!(cl["stream_id"], sid);
        assert!(
            ["terminal_ref", "object_generation", "endpoint_generation"]
                .iter()
                .all(|k| cl[k].is_string())
        );
        assert!(
            cl["output_frames"].as_u64().unwrap_or(0) >= 2
                && cl["output_bytes"].as_u64().unwrap_or(0) >= 50
        );
        assert_no_leak(
            &audit,
            &[
                "FIRST_SCREEN_REMOTE_PAYLOAD",
                "LIVE_REMOTE_OUTPUT_AFTER_70S",
                &rig.token,
            ],
        );

        // Edge-only path returns runtime_capability_unsupported without fallback.
        let edge_ctx = HmLocalCoreContext::for_core_socket(root.join("unused.sock"))
            .with_cross_device(
                rig.cfg.clone(),
                CrossDeviceTailnetRouter::new_unavailable_for_test(),
            );
        let mut sink = std::io::sink();
        let io = AttachIo {
            stdin_fd: None,
            tty_fd: None,
            output: &mut sink,
            install_signals: false,
        };
        let er = handle_attach_with_io(
            &["peer-box/t7".into()],
            None,
            OutputFormat::Json,
            &edge_ctx,
            io,
        );
        assert_eq!(er.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(er.payload["code"], "runtime_capability_unsupported");
        assert_eq!(er.payload["fallback_allowed"], false);

        drop(rig);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tailnet_attach_failure_path_midstream_revocation_and_whois_mismatch_closes_without_leak() {
        let root = unique_dir("fail");
        let cases = [
            (
                "fa",
                [9u8; 32],
                "SECRET_SCREEN_ALPHA_12345",
                "POST_REVOKE_NEVER_DELIVERED",
                "tailnet_token_revoked",
                true,
            ),
            (
                "fb",
                [11u8; 32],
                "SECRET_WHOIS_BETA_67890",
                "POST_WHOIS_NEVER_DELIVERED",
                "tailnet_identity_mismatch",
                false,
            ),
        ];
        for (label, seed, screen, post_msg, expected_code, is_revoke) in cases {
            let (s_b, l_b) = (format!("{screen}\r\n"), format!("{post_msg}\r\n"));
            let mut rig = Rig::start(&root, label, s_b.as_bytes(), l_b.as_bytes(), None, seed);
            let (client, _stdin_w, out_buf, _) = rig.attach(&root, &["peer-box/t7"], screen);

            if is_revoke {
                let mut snap = tnt::make_snapshot(tnt::BASE_NOW_MS + 1_000, 2);
                snap.revoked_caller_device_ids = vec![tnt::CALLER_DEV_A.into()];
                let ks = rig.key.public_keys_map();
                let env = rig.key.sign_revocation_snapshot(&snap);
                rig.admission
                    .ingest_snapshot_envelope(&env, Some(&ks))
                    .unwrap();
                let _ = rig.ch.1.send(());
            } else {
                rig.api.set_whois(Ok(TailnetWhoIs {
                    node_stable_id: "node-attacker".into(),
                    node_key: "nodekey:attacker".into(),
                    addresses: vec![IpAddr::V4(CALLER_IP)],
                    user_id: "user-attacker".into(),
                    tags: vec![],
                    expired: false,
                    has_sharer: false,
                }));
                rig.rt.block_on(async {
                    rig.timer.wait_whois(1).await;
                    rig.timer.advance(TAILNET_WHOIS_REVERIFY_AGE_MS);
                });
            }

            let resp = join_5s(client, label);
            let _ = rig.ch.1.send(());
            assert_eq!(resp.payload["ok"], false);
            assert_eq!(resp.payload["code"], expected_code);
            assert_eq!(resp.payload["data"]["terminal_killed"], false);
            let cap = String::from_utf8_lossy(&out_buf.lock().unwrap()).into_owned();
            assert!(cap.contains(screen) && !cap.contains(post_msg));
            rig.core.wait_and_stop();
            assert!(!rig.core.state.lock().unwrap().terminal_killed);

            let audit = rig.audit.snapshot();
            assert!(
                audit
                    .iter()
                    .any(|e| e["event"] == "revoked" && e["reason"] == expected_code)
            );
            assert!(audit.iter().any(|e| e["event"] == "attach_close"));
            assert_no_leak(&audit, &[screen, post_msg, &rig.token]);
        }

        // Subcase C: Forbidden client Core DATA frame on upgraded stream -> audited & closed, never reaches Core.
        {
            let mut rig = Rig::start(&root, "fc", b"SCREEN_C\r\n", b"", None, [13u8; 32]);
            let mut conn = TcpStream::connect(format!("127.0.0.1:{}", rig.port)).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let body = serde_json::to_vec(&json!({"target_device_id": tnt::TARGET_DEV, "terminal": "t7", "observe": true, "cols": 80, "rows": 24})).unwrap();
            write!(
                conn,
                "POST {ATTACH_STREAM_PATH} HTTP/1.1\r\nHost: {TARGET_IP}:{}\r\nAuthorization: Bearer {}\r\nConnection: Upgrade\r\nUpgrade: {ATTACH_UPGRADE_PROTOCOL}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                rig.port, rig.token, body.len()
            ).unwrap();
            conn.write_all(&body).unwrap();
            conn.write_all(&encode_frame(7, FRAME_KIND_DATA, b"FORBIDDEN_KEYSTROKES").unwrap())
                .unwrap();
            conn.flush().unwrap();

            let mut resp_bytes = Vec::new();
            let _ = conn.read_to_end(&mut resp_bytes);
            assert!(resp_bytes.starts_with(b"HTTP/1.1 101 "));
            let (end, sep) = find_http_head_end(&resp_bytes).unwrap();
            let mut dec = FrameDecoder::default();
            dec.push(&resp_bytes[end + sep..]);
            let mut saw_refused = false;
            while let Ok(Some(f)) = dec.next_frame() {
                if f.kind == FRAME_KIND_CLOSE
                    && serde_json::from_slice::<Value>(&f.payload)
                        .ok()
                        .is_some_and(|v| v["code"] == "write_refused")
                {
                    saw_refused = true;
                }
            }
            assert!(saw_refused, "expected CLOSE with write_refused");
            rig.core.wait_and_stop();
            assert!(
                rig.core
                    .state
                    .lock()
                    .unwrap()
                    .received_forbidden_client_frames
                    .is_empty()
            );
            let audit = rig.audit.snapshot();
            assert!(audit.iter().any(|e| e["event"] == "input_frame_refused"));
            assert_no_leak(&audit, &["FORBIDDEN_KEYSTROKES"]);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_fd(fd: RawFd, data: &[u8]) {
        assert_eq!(
            unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) },
            data.len() as isize
        );
    }

    fn read_close_code(conn: &mut TcpStream, initial: &[u8]) -> Option<String> {
        let mut raw = initial.to_vec();
        let _ = conn.read_to_end(&mut raw);
        let mut dec = FrameDecoder::default();
        dec.push(&raw);
        while let Ok(Some(f)) = dec.next_frame() {
            if f.kind == FRAME_KIND_CLOSE
                && let Ok(v) = serde_json::from_slice::<Value>(&f.payload)
                && let Some(c) = v["code"].as_str()
            {
                return Some(c.to_owned());
            }
        }
        None
    }

    #[test]
    fn tailnet_attach_writer_main_path_receipt_input_resize_and_detach_releases_lease() {
        let root = unique_dir("wmain");
        let scr = b"\x1b[2JFIRST_SCREEN_WRITER_HA4\r\n";
        let mut rig = Rig::start(&root, "ha4m", scr, b"", None, [21u8; 32]);
        let receipt_op_id = rig.seed_receipt("t7");

        let pty = PtyPair::open();
        let orig_termios = pty.termios();
        let (slave_fd, master_fd) = (pty.slave, pty.master);
        let args = [
            "peer-box/t7",
            "--write",
            "--allow-submit",
            "--allow-interrupt",
        ];
        let (client, out_buf, out_rx) =
            rig.spawn_client(&root, &args, slave_fd, Some(slave_fd), true, None);
        wait_out(&out_buf, &out_rx, "FIRST_SCREEN_WRITER_HA4");
        assert!(rig.ch.2.recv_timeout(T5).expect("writer CREDIT") > 0);
        assert!(rig.has_active_lease());

        // Second writer refused with `attach_writer_busy`; concurrent observe-only still works.
        let busy = rig.run_sync(&root, &["peer-box/t7", "--write"]);
        assert_eq!(busy.exit_code, exit_code::FAILED);
        assert_eq!(busy.payload["code"], "attach_writer_busy");
        assert_eq!(busy.payload["delivery_state"], "not_delivered");
        assert_eq!(busy.payload["fallback_allowed"], false);

        let (obs_h, obs_w, _, _) = rig.attach_pipe(
            &root,
            &["peer-box/t7", "--observe"],
            "FIRST_SCREEN_WRITER_HA4",
        );
        assert!(rig.ch.2.recv_timeout(T5).expect("observer CREDIT") > 0);
        write_fd(obs_w.as_raw_fd(), &[DETACH_KEY]);
        drop(obs_w);
        let obs_resp = join_5s(obs_h, "concurrent-observer");
        assert_eq!(obs_resp.exit_code, exit_code::OK);
        assert_eq!(obs_resp.payload["data"]["mode"], "observe");

        // Survive 30s WhoIs re-verify and >60s virtual lifetime.
        let (init_whois, base_arms) = (rig.api.whois_peer_ports().len(), rig.timer.whois_arms());
        rig.rt.block_on(async {
            for step in 1..=2 {
                rig.timer.wait_whois(base_arms + step - 1).await;
                rig.timer.advance(35_000);
                rig.api.wait_whois_calls(init_whois + step).await;
            }
        });

        // Deliver input (regular + authorized submit + authorized Ctrl-C) and PTY SIGWINCH RESIZE.
        let input_a = b"echo ha4_ok\r";
        write_fd(master_fd, input_a);
        let mut got = Vec::new();
        while got.len() < input_a.len() {
            got.extend_from_slice(&rig.data_rx.recv_timeout(T5).expect("DATA a"));
        }
        assert_eq!(got, input_a);
        write_fd(master_fd, b"\x03");
        assert_eq!(rig.data_rx.recv_timeout(T5).expect("DATA ctrl-c"), b"\x03");

        let ws = libc::winsize {
            ws_row: 36,
            ws_col: 132,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws) }, 0);
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGWINCH) }, 0);
        assert_eq!(rig.resize_rx.recv_timeout(T5).expect("RESIZE"), (132, 36));

        // Detach via ctrl+\: releases lease, restores TTY, terminal stays alive.
        write_fd(master_fd, &[DETACH_KEY]);
        let resp = join_5s(client, "writer-main");
        assert_eq!(
            resp.exit_code,
            exit_code::OK,
            "p={} e={}",
            resp.payload,
            resp.stderr
        );
        let d = &resp.payload["data"];
        for (k, v) in [
            ("transport", json!("tailnet_direct")),
            ("mode", json!("write")),
            ("write", json!(true)),
            ("observe", json!(false)),
            ("lease_released", json!(true)),
            ("input_replayed", json!(false)),
            ("input_bytes", json!(13)),
            ("writer_resize_frames", json!(1)),
            ("creation_receipt_op_id", json!(receipt_op_id)),
            ("detach_reason", json!("local_detach")),
            ("terminal_killed", json!(false)),
            ("output_continuity", json!("not_guaranteed")),
        ] {
            assert_eq!(d[k], v, "field {k}");
        }
        assert!(termios_equal(&orig_termios, &pty.termios()) && !rig.has_active_lease());

        // Sequential writer #2 succeeds immediately (proves lease released cleanly).
        let (w2_h, w2_w, _, _) = rig.attach_pipe(
            &root,
            &["peer-box/t7", "--write"],
            "FIRST_SCREEN_WRITER_HA4",
        );
        assert!(rig.ch.2.recv_timeout(T5).expect("writer2 CREDIT") > 0);
        write_fd(w2_w.as_raw_fd(), &[DETACH_KEY]);
        drop(w2_w);
        let w2_resp = join_5s(w2_h, "writer-sequential");
        assert_eq!(w2_resp.exit_code, exit_code::OK);
        assert_eq!(w2_resp.payload["data"]["lease_released"], true);
        assert!(!rig.has_active_lease());

        rig.core.wait_and_stop();
        {
            let cs = rig.core.state.lock().unwrap();
            let all: Vec<u8> = cs.received_data_frames.iter().flatten().copied().collect();
            assert_eq!(all, b"echo ha4_ok\r\x03");
            assert!(!all.contains(&DETACH_KEY) && cs.received_client_resizes == vec![(132, 36)]);
            assert!(cs.received_close && !cs.terminal_killed && cs.terminal_state == "live");
            assert_eq!(cs.received_send_or_keys_rpcs, 0);
        }
        let audit = rig.audit.snapshot();
        for ev in [
            "attach_start",
            "lease_acquired",
            "whois_reverified",
            "input_frame_accepted",
            "resize_accepted",
            "lease_released",
            "attach_close",
        ] {
            assert!(audit.iter().any(|e| e["event"] == ev), "missing audit {ev}");
        }
        assert_no_leak(
            &audit,
            &["echo ha4_ok", "FIRST_SCREEN_WRITER_HA4", &rig.token],
        );
        drop(rig);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tailnet_attach_writer_failure_path_refusals_caps_and_revocation_no_replay() {
        let root = unique_dir("wfail");
        let mut rig = Rig::start(&root, "ha4f", b"SCR_WFAIL\r\n", b"", None, [23u8; 32]);

        // 1. Missing receipt -> refused before terminal.attach or any DATA.
        let no_rcpt = rig.run_sync(&root, &["peer-box/t7", "--write"]);
        assert_eq!(no_rcpt.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(no_rcpt.payload["code"], "creation_receipt_missing");
        assert_eq!(no_rcpt.payload["delivery_state"], "not_delivered");
        {
            let cs = rig.core.state.lock().unwrap();
            assert!(cs.attach_requests.is_empty() && cs.received_data_frames.is_empty());
        }
        rig.seed_receipt("t7");

        // 2. Kill switch OFF, stale generation, and Core refusal (releases lease).
        rig.audit.set_write_enabled(false);
        let ks_off = rig.run_sync(&root, &["peer-box/t7", "--write"]);
        assert_eq!(ks_off.exit_code, exit_code::PERMISSION_OR_UNSUPPORTED);
        assert_eq!(ks_off.payload["code"], "write_refused");
        assert_eq!(ks_off.payload["delivery_state"], "not_delivered");
        assert!(rig.core.state.lock().unwrap().attach_requests.is_empty());
        rig.audit.set_write_enabled(true);

        let stale = rig.run_sync(
            &root,
            &["peer-box/t7", "--write", "--expected-generation", "bad"],
        );
        assert_eq!(stale.payload["code"], "stale_generation");
        assert_eq!(stale.payload["delivery_state"], "not_delivered");
        assert!(rig.core.state.lock().unwrap().attach_requests.is_empty());

        rig.core.state.lock().unwrap().attach_error_kind = Some("unavailable".into());
        let core_ref = rig.run_sync(&root, &["peer-box/t7", "--write"]);
        assert_eq!(core_ref.payload["code"], "unavailable");
        assert_eq!(core_ref.payload["delivery_state"], "not_delivered");
        assert!(!rig.has_active_lease());
        rig.core.state.lock().unwrap().attach_error_kind = None;

        // 3. Server-side gates & hard caps (never truncates, releases lease):
        let mut cap_cases: Vec<(&str, Vec<Vec<u8>>, &str, usize)> = vec![
            (
                "unconfirmed_ctrl_c",
                vec![encode_frame(7, FRAME_KIND_DATA, b"\x03").unwrap()],
                "interrupt_key_authorization_required",
                0,
            ),
            (
                "max_frame_bytes",
                vec![encode_frame(7, FRAME_KIND_DATA, &vec![b'A'; 4097]).unwrap()],
                "write_refused",
                0,
            ),
            (
                "burst_cap",
                (0..5)
                    .map(|_| encode_frame(7, FRAME_KIND_DATA, &vec![b'B'; 4096]).unwrap())
                    .collect(),
                "write_refused",
                16_384,
            ),
            (
                "queue_depth_cap",
                (0..33)
                    .map(|_| encode_frame(7, FRAME_KIND_DATA, b"q").unwrap())
                    .collect(),
                "write_refused",
                32,
            ),
        ];
        for (name, frames, want_code, max_rx) in cap_cases.drain(..) {
            rig.core.state.lock().unwrap().received_data_frames.clear();
            let (mut conn, initial) = rig.raw_writer_upgrade(false, false);
            let combined: Vec<u8> = frames.into_iter().flatten().collect();
            conn.write_all(&combined).unwrap();
            conn.flush().unwrap();
            assert_eq!(
                read_close_code(&mut conn, &initial).as_deref(),
                Some(want_code),
                "{name}"
            );
            assert!(!rig.has_active_lease(), "{name} must release lease");
            let rx: usize = rig
                .core
                .state
                .lock()
                .unwrap()
                .received_data_frames
                .iter()
                .map(Vec::len)
                .sum();
            assert!(rx <= max_rx, "{name}: {rx} > {max_rx}");
        }

        // 4. Mid-input revocation -> lease released, no replay, delivery_state=unknown.
        rig.core.state.lock().unwrap().received_data_frames.clear();
        while rig.data_rx.try_recv().is_ok() {}
        let (client, stdin_w, _, _) = rig.attach_pipe(
            &root,
            &["peer-box/t7", "--write", "--allow-submit"],
            "SCR_WFAIL",
        );
        assert!(rig.ch.2.recv_timeout(T5).expect("writer CREDIT") > 0);
        let pre = b"SECRET_BEFORE_REVOKE";
        write_fd(stdin_w.as_raw_fd(), pre);
        let mut got = Vec::new();
        while got.len() < pre.len() {
            got.extend_from_slice(&rig.data_rx.recv_timeout(T5).expect("pre-revoke DATA"));
        }
        assert_eq!(got, pre);

        let mut snap = tnt::make_snapshot(tnt::BASE_NOW_MS + 1_000, 2);
        snap.revoked_caller_device_ids = vec![tnt::CALLER_DEV_A.into()];
        let ks = rig.key.public_keys_map();
        let env = rig.key.sign_revocation_snapshot(&snap);
        rig.admission
            .ingest_snapshot_envelope(&env, Some(&ks))
            .unwrap();
        let post = b"SECRET_AFTER_REVOKE";
        let _ = unsafe { libc::write(stdin_w.as_raw_fd(), post.as_ptr().cast(), post.len()) };

        let resp = join_5s(client, "revoked-writer");
        drop(stdin_w);
        assert_eq!(resp.exit_code, exit_code::DELIVERY_UNKNOWN_OR_TRANSPORT);
        assert_eq!(resp.payload["ok"], false);
        assert_eq!(resp.payload["code"], "tailnet_token_revoked");
        assert_eq!(resp.payload["delivery_state"], "unknown");
        assert_eq!(resp.payload["data"]["input_replayed"], false);
        assert_eq!(resp.payload["data"]["lease_released"], true);
        assert_eq!(resp.payload["data"]["terminal_killed"], false);
        assert!(!rig.has_active_lease());

        rig.core.wait_and_stop();
        {
            let cs = rig.core.state.lock().unwrap();
            let all: Vec<u8> = cs.received_data_frames.iter().flatten().copied().collect();
            assert_eq!(all, pre, "post-revoke bytes must not reach Core or replay");
            assert_eq!(cs.received_send_or_keys_rpcs, 0);
            assert!(!cs.terminal_killed);
        }
        let audit = rig.audit.snapshot();
        for ev in ["input_frame_refused", "revoked", "lease_released"] {
            assert!(audit.iter().any(|e| e["event"] == ev), "missing audit {ev}");
        }
        assert_no_leak(
            &audit,
            &[
                "SECRET_BEFORE_REVOKE",
                "SECRET_AFTER_REVOKE",
                "SCR_WFAIL",
                &rig.token,
            ],
        );
        drop(rig);
        let _ = std::fs::remove_dir_all(&root);
    }
}
