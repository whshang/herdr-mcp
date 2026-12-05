//! #1094 P0 — same-machine stdio shim (`herdr-mcp mcp-stdio`).
//!
//! Resident process bridging a caller's newline-delimited stdio JSON-RPC to
//! the loopback runtime `/mcp`. Loopback requests rely on the runtime's
//! `#1107` `loopback_open` admission (loopback peer + loopback `Host` +
//! absent `Origin`, no redundant bearer auth); the enrolled device credential
//! for Edge-forwarded calls is loaded from the managed credential store inside
//! this process and is never printed, logged, or echoed. No network listener
//! is created.
//!
//! Startup handshake and per-request identity pinning:
//! - On startup, the shim POSTs `server/discover` to `127.0.0.1:<port>/mcp`.
//!   The loopback fast path is enabled only when `_meta.herdr_capabilities`
//!   lists `runtime_identity_fence.v1`. Without that capability the shim
//!   stays up, refuses every loopback call (`not_delivered`), and leaves
//!   Edge-bound calls unchanged — an older runtime would ignore the pinning
//!   headers and execute them. When the capability is present the shim also
//!   verifies `herdr_device_id`, `herdr_contract_epoch`,
//!   `herdr_contract_hash`, `herdr_instance`, and a non-empty
//!   `herdr_runtime_generation` (matching the expected installed generation
//!   when configured), and extracts the runtime's advertised
//!   `*.client_request.v1` durable dedupe kinds via
//!   `link::request_core::dedupe_kinds_from_discover`. Missing
//!   `herdr_runtime_generation` is rejected.
//! - Any other startup handshake failure or connection refusal exits
//!   fail-closed before reading stdin. Automatic fallback to Edge on connect
//!   refusal is intentionally deferred to a follow-up `#1094` slice.
//! - Every subsequent loopback POST carries `x-herdr-expected-instance` and
//!   `x-herdr-expected-runtime-generation`; `mcp_http::post_mcp` verifies both
//!   before dispatch and rejects drift with `409 Conflict`
//!   (`runtime_identity_mismatch`, `delivery_state="not_delivered"`). Only a
//!   loopback 409 with exactly that JSON-RPC error shape is mapped to
//!   `not_delivered`; Edge responses never take this branch. Each header is
//!   sent with exactly one value.
//!
//! Routing (design `docs/design/1.3-direct-connect.md` §6):
//! - Everything ordinary forwards verbatim to `127.0.0.1:<port>/mcp` over one
//!   keep-alive `reqwest::blocking::Client` (`.no_proxy()`, redirects disabled).
//! - Foreign `arguments.device` string selectors are rejected locally
//!   (`cross_device_not_supported`); non-string `arguments.device` values are
//!   rejected locally (`invalid_params`).
//! - `herdr_devices` forwards to Edge `GET /devices` with the enrolled device
//!   credential — never served from a local cache.
//! - Fleet-control and Edge-local `herdr_call` methods forward verbatim to
//!   Edge `/mcp` (device credential; the P0-b fallback mints a bound
//!   `device:<id>` principal there).
//! - The four write tools (`herdr_fs_write`/`herdr_fs_edit`/`herdr_fs_patch`/
//!   `herdr_prompt`) are negotiated per tool from discover's
//!   `_meta.herdr_capabilities` (via `dedupe_kinds_from_discover`): when
//!   `runtime_identity_fence.v1` is active and `<tool>.client_request.v1` is
//!   advertised, that tool takes the loopback path and requires a caller
//!   dedupe key (`client_request_id` for the three fs tools; `idempotency_key`
//!   or `client_request_id`, mutually exclusive, for `herdr_prompt`). Missing
//!   or invalid keys are refused locally (`delivery_state="not_delivered"`,
//!   zero I/O) and never silently fall back to Edge. When a tool's dedupe kind
//!   is not advertised (or discover fails / omits capabilities), that tool
//!   keeps forwarding to Edge unchanged. Calls that request waiting
//!   (`pane.wait_for_output` and `herdr_prompt` with `wait`) apply
//!   `min(timeout_ms ?? 20_000, 20_000)` so an absent or over-budget
//!   `timeout_ms` becomes `20_000`; a prompt without `wait` never gets one
//!   invented, and non-integer `timeout_ms` values stay untouched for runtime
//!   validation. Note: rewriting `timeout_ms` changes the request
//!   fingerprint, so replaying the same `client_request_id` across versions or
//!   paths may return `idempotency_conflict` (it will never double-execute).
//! - A mutating `herdr_call` without `client_request_id`, or any `herdr_call`
//!   carrying `idempotency_key`, is refused at the shim: the direct path has
//!   no Edge replay ledger to dedupe it.
//! - TUI backend only: a Core-backend config fails closed before any I/O.
//! - Delivery safety: only pre-send failures (connect refusal, startup
//!   handshake failure, or the runtime's pre-dispatch `409
//!   runtime_identity_mismatch` fence) return `delivery_state="not_delivered"`.
//!   Any post-send failure — timeouts, disconnects, 3xx redirects, 5xx
//!   responses (even carrying a matching JSON-RPC error id), non-JSON bodies,
//!   or invalid/mismatched JSON-RPC envelopes — returns
//!   `delivery_state="unknown"`, `retryable=false` (echoing `client_request_id`
//!   or `idempotency_key` when present) and NEVER falls back to Edge.

use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::redirect::Policy;
use serde_json::{Value, json};

use crate::config::Config;
use crate::durable_request_ledger::client_request_dispatch_tool_kind;
use crate::link::request_core::dedupe_kinds_from_discover;
use crate::mcp::RUNTIME_IDENTITY_FENCE_CAPABILITY;
use crate::mcp_http::{EXPECTED_INSTANCE_HEADER, EXPECTED_RUNTIME_GENERATION_HEADER};
use crate::paths::RuntimePaths;
use crate::runtime_adapter::RuntimeBackend;

/// Total request deadline for loopback calls (covers runtime's 60s prompt wait + margin).
const LOOPBACK_TIMEOUT: Duration = Duration::from_secs(70);
/// Total request deadline for Edge calls (covers Edge's 65s settlement window + margin).
const EDGE_TIMEOUT: Duration = Duration::from_secs(70);
/// One stdio frame or one forwarded response body.
const MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;
/// Stdin lines above the frame cap are rejected without buffering the full line.
const MAX_STDIN_LINE_BYTES: usize = MAX_FRAME_BYTES as usize;

/// The four write tools gated per tool on discover-advertised durable dedupe
/// kinds (`<tool>.client_request.v1`); unadvertised tools keep forwarding to
/// Edge.
#[cfg(test)]
const LOCAL_DEDUPE_WRITE_TOOLS: [&str; 4] = [
    "herdr_fs_write",
    "herdr_fs_edit",
    "herdr_fs_patch",
    "herdr_prompt",
];

/// `herdr_call` inner methods that only exist on Edge (fleet control plus the
/// Edge-local fleet-administration surface). Mirrors the
/// `EDGE_RESERVED_PRIVATE_METHOD_PREFIXES` set in `edge/cloudflare/src/
/// mcp-handler.ts` — anything under these prefixes is never served locally.
const EDGE_FORWARD_PREFIXES: [&str; 7] = [
    "herdr_mcp.device.",
    "herdr_mcp.connector.",
    "herdr_mcp.automation.",
    "herdr_mcp.planner_control.",
    "herdr_mcp.work_chain.",
    "herdr_mcp.planner_lease.",
    "herdr_mcp.execution_lane.",
];

/// Direct-path wait cap (also the default when a waiting call omits `timeout_ms`).
const DIRECT_WAIT_TIMEOUT_MS: u64 = 20_000;

struct ShimConfig {
    endpoint: String,
    device_id: String,
    instance: String,
    expected_runtime_generation: Option<String>,
    edge_origin: Option<String>,
    device_secret: Option<String>,
    contract_epoch: u64,
    contract_hash: String,
    /// Set from the discover handshake. False until
    /// `runtime_identity_fence.v1` is advertised; loopback calls then fail
    /// closed and Edge routes are unchanged.
    loopback_fast_path: bool,
    /// Durable dedupe kinds (`*.client_request.v1`) advertised by the loopback
    /// runtime on discover, parsed with
    /// `link::request_core::dedupe_kinds_from_discover`. Empty until
    /// `runtime_identity_fence.v1` and identity checks succeed.
    advertised_dedupe_kinds: Vec<String>,
}

#[derive(Debug)]
struct LoopbackHandshake {
    pinned_generation: String,
    fast_path: bool,
    dedupe_kinds: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryState {
    NotDelivered,
    Unknown,
}

impl DeliveryState {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotDelivered => "not_delivered",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TransportError {
    message: String,
    delivery_state: DeliveryState,
    retryable: bool,
}

impl TransportError {
    fn not_delivered(retryable: bool, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            delivery_state: DeliveryState::NotDelivered,
            retryable,
        }
    }

    fn unknown(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            delivery_state: DeliveryState::Unknown,
            retryable: false,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
    InvalidUtf8,
}

pub fn run(print_config: bool) -> Result<ExitCode, String> {
    let paths = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&paths.config_file, &paths.instance)?;
    if config.runtime_backend != RuntimeBackend::Tui {
        return Err(
            "mcp-stdio supports the TUI runtime backend only; the Core backend stays on the Edge path"
                .to_owned(),
        );
    }
    let device_id = config
        .edge_device_id
        .clone()
        .ok_or_else(|| "mcp-stdio requires an enrolled device (edge.device_id)".to_owned())?;
    let identity = crate::contract::identity()?;
    let expected_runtime_generation = active_runtime_generation(&paths.config_dir);
    let edge_origin = config
        .edge_public_origin
        .as_deref()
        .map(|origin| origin.trim_end_matches('/').to_owned());
    // The device credential stays optional: without it the shim still serves
    // the loopback path, and Edge-bound calls report
    // `edge_credential_unsupported` instead of failing startup.
    let device_secret = edge_origin.as_deref().and_then(|origin| {
        crate::worker::stored_bootstrap_credential(&paths, origin, &device_id)
            .ok()
            .map(|credential| credential.device_secret)
    });
    let mut shim = ShimConfig {
        endpoint: format!("http://127.0.0.1:{}/mcp", config.runtime_port),
        device_id,
        instance: paths.instance.name().unwrap_or("default").to_owned(),
        expected_runtime_generation,
        edge_origin,
        device_secret,
        contract_epoch: u64::from(identity.epoch),
        contract_hash: identity.hash,
        loopback_fast_path: false,
        advertised_dedupe_kinds: Vec::new(),
    };
    if print_config {
        return print_client_config(&shim);
    }

    let loopback_client = build_loopback_client()?;
    let edge_client = build_edge_client()?;
    let handshake =
        verify_loopback_identity(&loopback_client, &shim).map_err(|error| error.message)?;
    shim.loopback_fast_path = handshake.fast_path;
    shim.advertised_dedupe_kinds = handshake.dedupe_kinds;
    if !handshake.fast_path {
        eprintln!(
            "herdr-mcp mcp-stdio: loopback fast path disabled ({RUNTIME_IDENTITY_FENCE_CAPABILITY} not advertised); loopback calls fail closed and Edge-bound calls are unchanged"
        );
    }
    let pinned_generation = handshake.pinned_generation;

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut out = stdout.lock();
    serve_stdio_loop(
        &mut reader,
        &mut out,
        &loopback_client,
        &edge_client,
        &shim,
        &pinned_generation,
        MAX_STDIN_LINE_BYTES,
    );
    Ok(ExitCode::SUCCESS)
}

fn build_loopback_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(LOOPBACK_TIMEOUT)
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .map_err(|error| format!("cannot create shim loopback HTTP client: {error}"))
}

fn build_edge_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(EDGE_TIMEOUT)
        .redirect(Policy::none())
        .build()
        .map_err(|error| format!("cannot create shim Edge HTTP client: {error}"))
}

fn active_runtime_generation(config_dir: &Path) -> Option<String> {
    if let Ok(value) = std::env::var("HERDR_MCP_RUNTIME_GENERATION") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    let current = config_dir.join("runtime/current");
    #[cfg(target_os = "windows")]
    {
        if current.is_dir() {
            return std::fs::read_to_string(current.join("generation"))
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty());
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(target) = std::fs::read_link(&current) {
            return target
                .file_name()
                .and_then(|value| value.to_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
        }
    }
    None
}

fn serve_stdio_loop(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    loopback_client: &reqwest::blocking::Client,
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    pinned_generation: &str,
    max_line_bytes: usize,
) {
    loop {
        match read_bounded_line(reader, max_line_bytes) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::TooLong) => {
                if !write_response(
                    out,
                    &jsonrpc_error(
                        Value::Null,
                        -32600,
                        "request frame exceeds the shim size cap",
                        None,
                    ),
                ) {
                    break;
                }
            }
            Ok(BoundedLine::InvalidUtf8) => {
                if !write_response(
                    out,
                    &jsonrpc_error(Value::Null, -32700, "Parse error: invalid UTF-8", None),
                ) {
                    break;
                }
            }
            Ok(BoundedLine::Line(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                let request: Value = match serde_json::from_str(&line) {
                    Ok(value) => value,
                    Err(_) => {
                        if !write_response(
                            out,
                            &jsonrpc_error(Value::Null, -32700, "Parse error", None),
                        ) {
                            break;
                        }
                        continue;
                    }
                };
                if let Some(response) = dispatch(
                    loopback_client,
                    edge_client,
                    shim,
                    pinned_generation,
                    &request,
                ) && !write_response(out, &response)
                {
                    break;
                }
            }
            Err(error) => {
                eprintln!("herdr-mcp mcp-stdio: stdin read failed: {error}");
                break;
            }
        }
    }
}

/// Read one newline-delimited UTF-8 frame without buffering more than
/// `max_bytes` in memory. Oversized lines are drained up to the next `\n` (or
/// EOF) and return `TooLong`; invalid UTF-8 lines return `InvalidUtf8` without
/// terminating the session.
fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if !saw_any {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        saw_any = true;
        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let line_len = buf.len() + newline_pos;
            if line_len > max_bytes {
                reader.consume(newline_pos + 1);
                return Ok(BoundedLine::TooLong);
            }
            buf.extend_from_slice(&available[..newline_pos]);
            reader.consume(newline_pos + 1);
            break;
        }
        if buf.len() + available.len() > max_bytes {
            let consume_len = available.len();
            reader.consume(consume_len);
            // Drain until next newline or EOF without allocating.
            loop {
                let rest = reader.fill_buf()?;
                if rest.is_empty() {
                    break;
                }
                if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
                    reader.consume(nl + 1);
                    break;
                }
                let n = rest.len();
                reader.consume(n);
            }
            return Ok(BoundedLine::TooLong);
        }
        buf.extend_from_slice(available);
        let consume_len = available.len();
        reader.consume(consume_len);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(line) => Ok(BoundedLine::Line(line)),
        Err(_) => Ok(BoundedLine::InvalidUtf8),
    }
}

fn print_client_config(shim: &ShimConfig) -> Result<ExitCode, String> {
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "endpoint": shim.endpoint,
            "local_auth": "loopback_open",
            "instance": shim.instance,
            "runtime_generation": shim.expected_runtime_generation,
            "device_id": shim.device_id,
            "contract_epoch": shim.contract_epoch,
            "contract_hash": shim.contract_hash,
            "edge_origin": shim.edge_origin,
            "edge_credential": if shim.device_secret.is_some() { "enrolled" } else { "unavailable" },
        }))
        .map_err(|error| format!("cannot encode client config: {error}"))?
    );
    Ok(ExitCode::SUCCESS)
}

/// Boot-time discover handshake.
///
/// A discover response that does not advertise `runtime_identity_fence.v1`
/// disables the loopback fast path and is not a startup failure. When the
/// capability is present, the endpoint must also prove it is this
/// workstation's enrolled runtime, instance, non-empty runtime generation,
/// and contract. The returned generation is attached to every subsequent
/// loopback POST.
fn verify_loopback_identity(
    client: &reqwest::blocking::Client,
    shim: &ShimConfig,
) -> Result<LoopbackHandshake, TransportError> {
    let discover_id = json!("mcp-stdio-discover");
    let body = post_json(
        client,
        &shim.endpoint,
        &[],
        &json!({
            "jsonrpc": "2.0",
            "id": discover_id,
            "method": "server/discover",
            "params": {}
        }),
        LOOPBACK_TIMEOUT,
        IdentityFence::Ignore,
    )
    .map_err(|err| TransportError::not_delivered(err.retryable, err.message))?;
    verify_upstream_response(&body, false, &discover_id)
        .map_err(|err| TransportError::not_delivered(false, err.message))?;
    let result = body.get("result").unwrap_or(&Value::Null);
    let meta = result.get("_meta").cloned().unwrap_or(Value::Null);
    let fence_supported = meta
        .get("herdr_capabilities")
        .and_then(Value::as_array)
        .is_some_and(|caps| {
            caps.iter()
                .any(|cap| cap.as_str() == Some(RUNTIME_IDENTITY_FENCE_CAPABILITY))
        });
    if !fence_supported {
        return Ok(LoopbackHandshake {
            pinned_generation: String::new(),
            fast_path: false,
            dedupe_kinds: Vec::new(),
        });
    }
    let advertised_device = meta.get("herdr_device_id").and_then(Value::as_str);
    if advertised_device != Some(shim.device_id.as_str()) {
        return Err(TransportError::not_delivered(
            false,
            "loopback runtime does not advertise the enrolled herdr_device_id; use the Edge path instead",
        ));
    }
    let epoch_ok =
        meta.get("herdr_contract_epoch").and_then(Value::as_u64) == Some(shim.contract_epoch);
    let hash_ok = meta.get("herdr_contract_hash").and_then(Value::as_str)
        == Some(shim.contract_hash.as_str());
    if !epoch_ok || !hash_ok {
        return Err(TransportError::not_delivered(
            false,
            "loopback runtime contract does not match this shim build; use the Edge path instead",
        ));
    }
    let advertised_instance = meta.get("herdr_instance").and_then(Value::as_str);
    if advertised_instance != Some(shim.instance.as_str()) {
        return Err(TransportError::not_delivered(
            false,
            format!(
                "loopback runtime instance mismatch (expected '{}', got {:?}); refusing startup",
                shim.instance, advertised_instance
            ),
        ));
    }
    let Some(advertised_generation) = meta
        .get("herdr_runtime_generation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(TransportError::not_delivered(
            false,
            "loopback runtime did not advertise a non-empty herdr_runtime_generation; refusing startup",
        ));
    };
    if let Some(expected_gen) = shim.expected_runtime_generation.as_deref()
        && advertised_generation != expected_gen
    {
        return Err(TransportError::not_delivered(
            false,
            format!(
                "loopback runtime_generation mismatch (expected '{expected_gen}', got '{advertised_generation}'); refusing startup"
            ),
        ));
    }
    let dedupe_kinds = dedupe_kinds_from_discover(result);
    Ok(LoopbackHandshake {
        pinned_generation: advertised_generation.to_owned(),
        fast_path: true,
        dedupe_kinds,
    })
}

/// Returns the JSON-RPC response to write back, or `None` for valid
/// notifications. Invalid frames (non-object JSON, missing/wrong `jsonrpc`
/// version, or missing string `method`, even without `id`) return `-32600`
/// without forwarding.
fn dispatch(
    loopback_client: &reqwest::blocking::Client,
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    pinned_generation: &str,
    request: &Value,
) -> Option<Value> {
    let Some(obj) = request.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: frame must be a JSON-RPC 2.0 object",
            None,
        ));
    };
    let request_id = match obj.get("id") {
        None => Value::Null,
        Some(id @ (Value::Null | Value::String(_) | Value::Number(_))) => id.clone(),
        Some(_) => {
            return Some(jsonrpc_error(
                Value::Null,
                -32600,
                "Invalid Request: id must be a string, number, or null",
                None,
            ));
        }
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(jsonrpc_error(
            request_id,
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"",
            None,
        ));
    }
    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    else {
        return Some(jsonrpc_error(
            request_id,
            -32600,
            "Invalid Request: missing string method",
            None,
        ));
    };
    if obj
        .get("params")
        .is_some_and(|params| !params.is_object() && !params.is_array())
    {
        return Some(jsonrpc_error(
            request_id,
            -32600,
            "Invalid Request: params must be an object or array",
            None,
        ));
    }
    let is_notification = !obj.contains_key("id");
    let client_request_id = extract_argument_string(request, "client_request_id");
    let idempotency_key = extract_argument_string(request, "idempotency_key");

    let route = if method == "tools/call" {
        classify_tool_call(request, shim)
    } else {
        Route::Loopback
    };
    let clamped = clamp_direct_wait(request);
    let response = match route {
        Route::Loopback => {
            if shim.loopback_fast_path {
                forward_loopback(
                    loopback_client,
                    shim,
                    pinned_generation,
                    &clamped,
                    is_notification,
                    &request_id,
                )
            } else {
                Err(TransportError::not_delivered(
                    false,
                    format!(
                        "loopback runtime does not advertise {RUNTIME_IDENTITY_FENCE_CAPABILITY}; the direct path is disabled, use the Edge MCP endpoint instead"
                    ),
                ))
            }
        }
        Route::EdgeMcp => match edge_headers(shim) {
            Some(headers) => forward_edge_mcp(
                edge_client,
                shim,
                &headers,
                &clamped,
                is_notification,
                &request_id,
            ),
            None => Ok(tool_error_envelope(
                "edge_credential_unsupported",
                "the enrolled device credential is unavailable; fleet-control calls must use the Edge path",
            )),
        },
        Route::EdgeDevices => match edge_headers(shim) {
            Some(headers) => forward_edge_devices(edge_client, shim, &headers),
            None => Ok(tool_error_envelope(
                "edge_credential_unsupported",
                "the enrolled device credential is unavailable; herdr_devices must use the Edge path",
            )),
        },
        Route::Reject(payload) => Ok(tool_error_value(&payload)),
    };

    if is_notification {
        return None;
    }
    Some(match response {
        Ok(ResponseBody::JsonRpc(value)) => value,
        Ok(ResponseBody::ToolResult(value)) => {
            json!({"jsonrpc": "2.0", "id": request_id, "result": value})
        }
        Err(error) => {
            let mut data = json!({
                "delivery_state": error.delivery_state.as_str(),
                "retryable": error.retryable,
            });
            if let Some(map) = data.as_object_mut() {
                if let Some(crid) = client_request_id {
                    map.insert("client_request_id".to_owned(), Value::String(crid));
                }
                if let Some(idem) = idempotency_key {
                    map.insert("idempotency_key".to_owned(), Value::String(idem));
                }
            }
            jsonrpc_error(request_id, -32603, &error.message, Some(data))
        }
    })
}

fn extract_argument_string(request: &Value, field: &str) -> Option<String> {
    call_arguments(request)
        .and_then(|args| args.get(field).and_then(Value::as_str).map(str::to_owned))
        .filter(|value| !value.is_empty())
}

enum Route {
    Loopback,
    EdgeMcp,
    EdgeDevices,
    Reject(Value),
}

/// Response kinds: a verbatim upstream JSON-RPC document, or a tool result
/// payload the shim wraps into a `tools/call` response.
enum ResponseBody {
    JsonRpc(Value),
    ToolResult(Value),
}

/// Tool-call `params.arguments`, normalized for policy inspection: accepts
/// both the object form and the JSON-stringified form some clients emit.
fn call_arguments(request: &Value) -> Option<serde_json::Map<String, Value>> {
    let raw = request.pointer("/params/arguments")?;
    let value = match raw {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        other => other.clone(),
    };
    value.as_object().cloned()
}

fn classify_tool_call(request: &Value, shim: &ShimConfig) -> Route {
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let raw_name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let name = crate::mcp::canonical_tool_name(raw_name);
    let arguments = call_arguments(request);
    // The shim only serves the local enrolled device: reject non-string device
    // selectors as invalid_params, and reject foreign device strings locally
    // instead of forwarding them to Edge.
    if let Some(device_value) = arguments.as_ref().and_then(|args| args.get("device")) {
        match device_value {
            Value::Null => {}
            Value::String(device) => {
                if !device.trim().is_empty() && *device != shim.device_id {
                    return Route::Reject(json!({
                        "ok": false,
                        "code": "cross_device_not_supported",
                        "retryable": false,
                        "delivery_state": "not_delivered",
                        "message": format!(
                            "mcp-stdio only serves local enrolled device '{}'; target '{device}' via the Edge MCP endpoint",
                            shim.device_id
                        ),
                    }));
                }
            }
            _ => {
                return Route::Reject(json!({
                    "ok": false,
                    "code": "invalid_params",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "arguments.device must be a string",
                }));
            }
        }
    }
    if name == "herdr_devices" {
        return Route::EdgeDevices;
    }
    if let Some(dedupe_kind) = client_request_dispatch_tool_kind(name) {
        let loopback_dedupe_advertised = shim.loopback_fast_path
            && shim
                .advertised_dedupe_kinds
                .iter()
                .any(|kind| kind == dedupe_kind);
        if !loopback_dedupe_advertised {
            return Route::EdgeMcp;
        }
        return validate_local_write_dedupe_key(name, arguments.as_ref());
    }
    if name != "herdr_call" {
        return Route::Loopback;
    }
    let arguments = arguments.unwrap_or_default();
    let inner_method = arguments
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("");
    // Edge-bound methods keep their own inner idempotency contract
    // (fleet-control methods REQUIRE `idempotency_key`), so the Edge route is
    // decided before the direct-path ledger guard below.
    let edge_bound = EDGE_FORWARD_PREFIXES
        .iter()
        .any(|prefix| inner_method.starts_with(prefix));
    if edge_bound {
        return Route::EdgeMcp;
    }
    if arguments.contains_key("idempotency_key") {
        return Route::Reject(json!({
            "ok": false,
            "code": "direct_no_edge_replay_ledger",
            "retryable": false,
            "delivery_state": "not_delivered",
            "message": "herdr_call idempotency_key has no Edge replay ledger on the direct path; submit client_request_id instead",
        }));
    }
    let mutating =
        !inner_method.is_empty() && !crate::mcp::is_read_only_client_request_method(inner_method);
    if mutating && arguments.get("client_request_id").is_none() {
        return Route::Reject(json!({
            "ok": false,
            "code": "client_request_id_required",
            "retryable": false,
            "delivery_state": "not_delivered",
            "message": "mutating herdr_call on the direct path requires client_request_id for durable dedupe",
        }));
    }
    Route::Loopback
}

/// Loopback write calls require the caller's durable dedupe key:
/// `client_request_id` for `herdr_fs_write`/`edit`/`patch`, and
/// `idempotency_key` (or `client_request_id`, mutually exclusive) for
/// `herdr_prompt`. Missing or invalid keys are refused locally without I/O and
/// never silently fall back to Edge.
fn validate_local_write_dedupe_key(
    name: &str,
    arguments: Option<&serde_json::Map<String, Value>>,
) -> Route {
    if name == "herdr_prompt" {
        let idem = arguments
            .and_then(|args| args.get("idempotency_key"))
            .filter(|value| !value.is_null());
        let crid = arguments
            .and_then(|args| args.get("client_request_id"))
            .filter(|value| !value.is_null());
        if idem.is_some() && crid.is_some() {
            return Route::Reject(json!({
                "ok": false,
                "code": "invalid_params",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": "client_request_id and idempotency_key are mutually exclusive; submit exactly one idempotency key",
            }));
        }
        if let Some(value) = idem {
            return match value.as_str() {
                Some(key) if !key.trim().is_empty() => Route::Loopback,
                Some(_) => Route::Reject(json!({
                    "ok": false,
                    "code": "idempotency_key_required",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "herdr_prompt on the direct path requires a non-empty idempotency_key for durable dedupe",
                })),
                None => Route::Reject(json!({
                    "ok": false,
                    "code": "invalid_params",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "herdr_prompt idempotency_key must be a string",
                })),
            };
        }
        if let Some(value) = crid {
            return match value.as_str() {
                Some(key) if !key.trim().is_empty() => Route::Loopback,
                Some(_) => Route::Reject(json!({
                    "ok": false,
                    "code": "client_request_id_required",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "herdr_prompt on the direct path requires a non-empty client_request_id or idempotency_key for durable dedupe",
                })),
                None => Route::Reject(json!({
                    "ok": false,
                    "code": "invalid_params",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "herdr_prompt client_request_id must be a string",
                })),
            };
        }
        return Route::Reject(json!({
            "ok": false,
            "code": "idempotency_key_required",
            "retryable": false,
            "delivery_state": "not_delivered",
            "message": "herdr_prompt on the direct path requires idempotency_key (or client_request_id) for durable dedupe",
        }));
    }

    let crid = arguments
        .and_then(|args| args.get("client_request_id"))
        .filter(|value| !value.is_null());
    match crid {
        Some(value) => match value.as_str() {
            Some(key) if !key.trim().is_empty() => Route::Loopback,
            Some(_) => Route::Reject(json!({
                "ok": false,
                "code": "client_request_id_required",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": format!(
                    "{name} on the direct path requires a non-empty client_request_id for durable dedupe"
                ),
            })),
            None => Route::Reject(json!({
                "ok": false,
                "code": "invalid_params",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": format!("{name} client_request_id must be a string"),
            })),
        },
        None => Route::Reject(json!({
            "ok": false,
            "code": "client_request_id_required",
            "retryable": false,
            "delivery_state": "not_delivered",
            "message": format!(
                "{name} on the direct path requires client_request_id for durable dedupe"
            ),
        })),
    }
}

/// Enforce `min(timeout_ms ?? 20_000, 20_000)` on calls that request waiting:
/// - `herdr_call` `pane.wait_for_output` `params.timeout_ms`
/// - `herdr_prompt` `wait.timeout_ms` (only when `wait` is present as an object)
///
/// Missing `timeout_ms` on a waiting call becomes `20_000`. Prompts without
/// `wait` (or with `wait: null`) never get a wait added, and non-u64
/// `timeout_ms` values stay untouched so runtime validation still rejects them.
/// Handles both object and stringified `arguments`/`params`/`wait`.
fn clamp_direct_wait(request: &Value) -> Value {
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return request.clone();
    }
    let raw_name = request
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let canonical = crate::mcp::canonical_tool_name(raw_name);
    if canonical != "herdr_call" && canonical != "herdr_prompt" {
        return request.clone();
    }
    let mut out = request.clone();
    let Some(params) = out.pointer_mut("/params") else {
        return out;
    };
    let Some(arguments) = params.get_mut("arguments") else {
        return out;
    };
    match arguments {
        Value::Object(args) => {
            if canonical == "herdr_prompt" {
                clamp_prompt_wait_args(args);
            } else {
                clamp_herdr_call_wait_args(args);
            }
        }
        Value::String(text) => {
            let Ok(Value::Object(mut args)) = serde_json::from_str::<Value>(text) else {
                return out;
            };
            let rewritten = if canonical == "herdr_prompt" {
                clamp_prompt_wait_args(&mut args)
            } else {
                clamp_herdr_call_wait_args(&mut args)
            };
            if rewritten {
                *text = Value::Object(args).to_string();
            }
        }
        _ => {}
    }
    out
}

fn clamp_herdr_call_wait_args(args: &mut serde_json::Map<String, Value>) -> bool {
    if args.get("method").and_then(Value::as_str) != Some("pane.wait_for_output") {
        return false;
    }
    match args.get_mut("params") {
        None | Some(Value::Null) => {
            args.insert(
                "params".to_owned(),
                json!({"timeout_ms": DIRECT_WAIT_TIMEOUT_MS}),
            );
            true
        }
        Some(Value::Object(inner)) => clamp_timeout_field(inner),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                *text = json!({"timeout_ms": DIRECT_WAIT_TIMEOUT_MS}).to_string();
                return true;
            }
            let Ok(Value::Object(mut inner)) = serde_json::from_str::<Value>(trimmed) else {
                return false;
            };
            if clamp_timeout_field(&mut inner) {
                *text = Value::Object(inner).to_string();
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn clamp_prompt_wait_args(args: &mut serde_json::Map<String, Value>) -> bool {
    let Some(wait) = args.get_mut("wait") else {
        return false;
    };
    match wait {
        Value::Object(wait_obj) => clamp_timeout_field(wait_obj),
        Value::String(text) => {
            let Ok(Value::Object(mut wait_obj)) = serde_json::from_str::<Value>(text) else {
                return false;
            };
            if clamp_timeout_field(&mut wait_obj) {
                *text = Value::Object(wait_obj).to_string();
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn clamp_timeout_field(params: &mut serde_json::Map<String, Value>) -> bool {
    match params.get("timeout_ms") {
        None => {
            params.insert("timeout_ms".to_owned(), Value::from(DIRECT_WAIT_TIMEOUT_MS));
            true
        }
        Some(value) => {
            let Some(timeout) = value.as_u64() else {
                return false;
            };
            if timeout <= DIRECT_WAIT_TIMEOUT_MS {
                return false;
            }
            params.insert("timeout_ms".to_owned(), Value::from(DIRECT_WAIT_TIMEOUT_MS));
            true
        }
    }
}

fn edge_headers(shim: &ShimConfig) -> Option<Vec<(String, String)>> {
    shim.edge_origin.as_ref()?;
    let secret = shim.device_secret.as_ref()?;
    Some(vec![
        ("authorization".to_owned(), format!("Bearer {secret}")),
        ("x-herdr-workstation".to_owned(), shim.device_id.clone()),
    ])
}

fn forward_loopback(
    client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    pinned_generation: &str,
    request: &Value,
    is_notification: bool,
    request_id: &Value,
) -> Result<ResponseBody, TransportError> {
    let headers = [
        (EXPECTED_INSTANCE_HEADER.to_owned(), shim.instance.clone()),
        (
            EXPECTED_RUNTIME_GENERATION_HEADER.to_owned(),
            pinned_generation.to_owned(),
        ),
    ];
    let parsed = post_json(
        client,
        &shim.endpoint,
        &headers,
        request,
        LOOPBACK_TIMEOUT,
        IdentityFence::Loopback,
    )?;
    verify_upstream_response(&parsed, is_notification, request_id)?;
    Ok(ResponseBody::JsonRpc(parsed))
}

fn forward_edge_mcp(
    client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    headers: &[(String, String)],
    request: &Value,
    is_notification: bool,
    request_id: &Value,
) -> Result<ResponseBody, TransportError> {
    let origin = shim.edge_origin.as_deref().unwrap_or_default();
    let parsed = post_json(
        client,
        &format!("{origin}/mcp"),
        headers,
        request,
        EDGE_TIMEOUT,
        IdentityFence::Ignore,
    )?;
    verify_upstream_response(&parsed, is_notification, request_id)?;
    Ok(ResponseBody::JsonRpc(parsed))
}

fn verify_upstream_response(
    parsed: &Value,
    is_notification: bool,
    request_id: &Value,
) -> Result<(), TransportError> {
    if is_notification {
        return Ok(());
    }
    let Some(obj) = parsed.as_object() else {
        return Err(TransportError::unknown(
            "upstream JSON-RPC response is not an object",
        ));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(TransportError::unknown(
            "upstream JSON-RPC response missing jsonrpc=\"2.0\"",
        ));
    }
    if obj.get("id") != Some(request_id) {
        return Err(TransportError::unknown(
            "upstream JSON-RPC response id does not match request id",
        ));
    }
    let has_result = obj.contains_key("result");
    let has_error = obj.contains_key("error");
    if has_result == has_error {
        return Err(TransportError::unknown(
            "upstream JSON-RPC response must contain exactly one of result or error",
        ));
    }
    if has_error && !is_jsonrpc_error_object(&obj["error"]) {
        return Err(TransportError::unknown(
            "upstream JSON-RPC error must be an object with integer code and string message",
        ));
    }
    Ok(())
}

fn is_jsonrpc_error_object(error: &Value) -> bool {
    error
        .get("code")
        .is_some_and(|code| code.is_i64() || code.is_u64())
        && error.get("message").is_some_and(Value::is_string)
}

/// `herdr_devices` on the direct path reads Edge `GET /devices` (fleet
/// inventory; no local cache) and wraps the body as a tool text result.
fn forward_edge_devices(
    client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    headers: &[(String, String)],
) -> Result<ResponseBody, TransportError> {
    let origin = shim.edge_origin.as_deref().unwrap_or_default();
    let deadline = Instant::now() + EDGE_TIMEOUT;
    let response = client
        .get(format!("{origin}/devices"))
        .timeout(EDGE_TIMEOUT)
        .headers(single_value_headers(headers)?)
        .send()
        .map_err(|error| classify_reqwest_error("edge /devices", &error))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(TransportError::unknown(format!(
            "edge /devices returned forbidden redirect (HTTP {status})"
        )));
    }
    if !status.is_success() {
        return Err(TransportError::unknown(format!(
            "edge /devices returned HTTP {status}"
        )));
    }
    let body = read_capped(response, deadline)?;
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|_| TransportError::unknown("edge /devices returned a non-JSON body"))?;
    let is_error = payload.get("ok") != Some(&Value::Bool(true));
    Ok(ResponseBody::ToolResult(tool_result(payload, is_error)))
}

/// Whether a `409 runtime_identity_mismatch` body may be trusted as the
/// runtime's pre-dispatch fence. Only the pinned loopback POST qualifies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IdentityFence {
    Loopback,
    Ignore,
}

/// One bounded JSON POST with a total deadline.
///
/// Any HTTP response other than a valid 2xx JSON-RPC envelope (including 3xx
/// redirects and 5xx errors — even 5xx carrying a matching JSON-RPC error id)
/// is classified as `delivery_state=unknown`, EXCEPT — on the loopback path
/// only — the runtime's explicit pre-dispatch `409 Conflict` fence body (see
/// [`is_identity_fence_rejection`]), which fires before any tool execution.
fn post_json(
    client: &reqwest::blocking::Client,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    timeout: Duration,
    fence: IdentityFence,
) -> Result<Value, TransportError> {
    let deadline = Instant::now() + timeout;
    let call = client
        .post(url)
        .timeout(timeout)
        .json(body)
        .headers(single_value_headers(headers)?);
    let response = call
        .send()
        .map_err(|error| classify_reqwest_error("upstream", &error))?;
    let status = response.status();
    if status.is_redirection() {
        return Err(TransportError::unknown(format!(
            "upstream returned forbidden redirect (HTTP {status})"
        )));
    }
    let body = read_capped(response, deadline)?;
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
        TransportError::unknown(format!("upstream returned a non-JSON body (HTTP {status})"))
    })?;
    if fence == IdentityFence::Loopback
        && status == StatusCode::CONFLICT
        && is_identity_fence_rejection(&parsed)
    {
        let reason = parsed
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("runtime identity mismatch");
        return Err(TransportError::not_delivered(false, reason));
    }
    if status.is_server_error() {
        return Err(TransportError::unknown(format!(
            "upstream returned server error (HTTP {status}); delivery state is unknown"
        )));
    }
    if !status.is_success() {
        return Err(TransportError::unknown(format!(
            "upstream returned HTTP {status}"
        )));
    }
    Ok(parsed)
}

/// Build request headers with exactly one value per name (`insert`, never
/// `append`); `RequestBuilder::headers` replaces any same-named defaults.
fn single_value_headers(
    headers: &[(String, String)],
) -> Result<reqwest::header::HeaderMap, TransportError> {
    use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
    let mut map = HeaderMap::new();
    map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    map.insert(ACCEPT, HeaderValue::from_static("application/json"));
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            TransportError::not_delivered(false, format!("invalid request header name {name}"))
        })?;
        let value = HeaderValue::from_str(value).map_err(|_| {
            TransportError::not_delivered(false, format!("invalid value for request header {name}"))
        })?;
        map.insert(name, value);
    }
    Ok(map)
}

/// The exact body `mcp_http::post_mcp` emits when the expected-identity fence
/// rejects a request before dispatch:
/// `{"jsonrpc":"2.0","id":null,"error":{"code":-32002,"message":<string>,
/// "data":{"code":"runtime_identity_mismatch","delivery_state":"not_delivered",
/// "retryable":false}}}`. Anything looser is treated as delivery-unknown.
fn is_identity_fence_rejection(body: &Value) -> bool {
    let Some(obj) = body.as_object() else {
        return false;
    };
    let Some(error) = obj.get("error").and_then(Value::as_object) else {
        return false;
    };
    let Some(data) = error.get("data").and_then(Value::as_object) else {
        return false;
    };
    obj.len() == 3
        && error.len() == 3
        && data.len() == 3
        && obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && obj.get("id") == Some(&Value::Null)
        && error.get("code").and_then(Value::as_i64) == Some(-32002)
        && error.get("message").is_some_and(Value::is_string)
        && data.get("code").and_then(Value::as_str) == Some("runtime_identity_mismatch")
        && data.get("delivery_state").and_then(Value::as_str) == Some("not_delivered")
        && data.get("retryable") == Some(&Value::Bool(false))
}

fn classify_reqwest_error(label: &str, error: &reqwest::Error) -> TransportError {
    if error.is_connect() || error.is_builder() {
        TransportError::not_delivered(true, format!("{label} connection failed: {error}"))
    } else if error.is_timeout() {
        TransportError::unknown(format!("{label} request timed out: {error}"))
    } else {
        TransportError::unknown(format!("{label} request failed: {error}"))
    }
}

fn read_capped(
    mut response: reqwest::blocking::Response,
    deadline: Instant,
) -> Result<Vec<u8>, TransportError> {
    let mut body = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            return Err(TransportError::unknown(
                "upstream response exceeded total shim deadline",
            ));
        }
        let n = response.read(&mut chunk).map_err(|error| {
            TransportError::unknown(format!("cannot read upstream body: {error}"))
        })?;
        if n == 0 {
            break;
        }
        if (body.len() + n) as u64 > MAX_FRAME_BYTES {
            return Err(TransportError::unknown(
                "upstream response exceeds the shim frame cap",
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Ok(body)
}

fn tool_result(payload: Value, is_error: bool) -> Value {
    json!({
        "content": [{"type": "text", "text": payload.to_string()}],
        "isError": is_error,
    })
}

fn tool_error_envelope(code: &str, message: &str) -> ResponseBody {
    ResponseBody::ToolResult(tool_result(
        json!({
            "ok": false,
            "code": code,
            "retryable": false,
            "delivery_state": "not_delivered",
            "message": message,
        }),
        true,
    ))
}

fn tool_error_value(payload: &Value) -> ResponseBody {
    ResponseBody::ToolResult(tool_result(payload.clone(), true))
}

fn jsonrpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut err = json!({"code": code, "message": message});
    if let Some(data) = data
        && let Some(map) = err.as_object_mut()
    {
        map.insert("data".to_owned(), data);
    }
    json!({"jsonrpc": "2.0", "id": id, "error": err})
}

/// Write one newline-delimited JSON-RPC frame to stdout. Returns `false` on
/// broken pipe / write error so the caller exits cleanly.
fn write_response(out: &mut impl Write, response: &Value) -> bool {
    let Ok(text) = serde_json::to_string(response) else {
        return true;
    };
    out.write_all(text.as_bytes()).is_ok() && out.write_all(b"\n").is_ok() && out.flush().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};
    use std::net::TcpListener;
    use std::sync::mpsc;

    const LOCAL: &str = "dev_01LOCALDEVICE00000000000000";
    const PINNED_GEN: &str = "rust-gen-1";

    fn route(request: &Value) -> Route {
        classify_tool_call(request, &test_shim("http://127.0.0.1:1/mcp".to_owned()))
    }

    fn call(name: &str, arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        })
    }

    fn test_shim(endpoint: String) -> ShimConfig {
        ShimConfig {
            endpoint,
            device_id: LOCAL.to_owned(),
            instance: "default".to_owned(),
            expected_runtime_generation: Some(PINNED_GEN.to_owned()),
            edge_origin: None,
            device_secret: None,
            contract_epoch: 6,
            contract_hash: "hash-abc".to_owned(),
            loopback_fast_path: true,
            advertised_dedupe_kinds: Vec::new(),
        }
    }

    fn discover_ok_json(device: &str, instance: &str, generation: Option<&str>) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": "mcp-stdio-discover",
            "result": {
                "_meta": {
                    "herdr_device_id": device,
                    "herdr_contract_epoch": 6,
                    "herdr_contract_hash": "hash-abc",
                    "herdr_instance": instance,
                    "herdr_runtime_generation": generation,
                    "herdr_capabilities": [RUNTIME_IDENTITY_FENCE_CAPABILITY],
                }
            }
        })
    }

    fn http_response(status: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Vec<String> {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse().unwrap_or(0);
            }
            headers.push(trimmed.to_ascii_lowercase());
        }
        let mut body_buf = vec![0u8; content_length];
        let _ = reader.read_exact(&mut body_buf);
        headers
    }

    #[test]
    fn write_tools_route_to_edge() {
        for tool in LOCAL_DEDUPE_WRITE_TOOLS {
            assert!(matches!(route(&call(tool, json!({}))), Route::EdgeMcp));
        }
    }

    #[test]
    fn herdr_devices_routes_to_edge_rest() {
        assert!(matches!(
            route(&call("herdr_devices", json!({}))),
            Route::EdgeDevices
        ));
        assert!(matches!(
            route(&call("mcp__herdr-mcp__herdr_devices", json!({}))),
            Route::EdgeDevices
        ));
    }

    #[test]
    fn fleet_control_and_edge_local_methods_route_to_edge() {
        for method in [
            "herdr_mcp.work_chain.create",
            "herdr_mcp.planner_lease.takeover",
            "herdr_mcp.execution_lane.update",
            "herdr_mcp.device.pair",
            "herdr_mcp.connector.revoke",
        ] {
            assert!(
                matches!(
                    route(&call("herdr_call", json!({"method": method}))),
                    Route::EdgeMcp
                ),
                "{method} must forward to Edge"
            );
        }
    }

    #[test]
    fn herdr_call_with_idempotency_key_is_refused() {
        let Route::Reject(payload) = route(&call(
            "herdr_call",
            json!({"method": "server.status", "idempotency_key": "k"}),
        )) else {
            panic!("idempotency_key must be refused");
        };
        assert_eq!(payload["code"], "direct_no_edge_replay_ledger");
    }

    #[test]
    fn mutating_herdr_call_requires_client_request_id() {
        let Route::Reject(payload) = route(&call(
            "herdr_call",
            json!({"method": "herdr_mcp.agent.task.dispatch"}),
        )) else {
            panic!("mutating herdr_call without client_request_id must be refused");
        };
        assert_eq!(payload["code"], "client_request_id_required");

        let with_key = call(
            "herdr_call",
            json!({"method": "herdr_mcp.agent.task.dispatch", "client_request_id": "cr_1"}),
        );
        assert!(matches!(route(&with_key), Route::Loopback));
    }

    #[test]
    fn read_only_and_ordinary_calls_stay_loopback() {
        for method in [
            "server.status",
            "herdr_mcp.request.status",
            "herdr_mcp.skill.list",
        ] {
            assert!(matches!(
                route(&call("herdr_call", json!({"method": method}))),
                Route::Loopback
            ));
        }
        assert!(matches!(
            route(&call("herdr_fs_read", json!({"path": "/tmp/x"}))),
            Route::Loopback
        ));
        assert!(matches!(
            route(&call("herdr_exec", json!({"cmd": "ls"}))),
            Route::Loopback
        ));
    }

    #[test]
    fn stringified_arguments_are_parsed_for_policy() {
        let edge_call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": "{\"method\":\"herdr_mcp.work_chain.create\",\"idempotency_key\":\"k\"}",
            },
        });
        assert!(matches!(route(&edge_call), Route::EdgeMcp));

        let local_call = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "herdr_call",
                "arguments": "{\"method\":\"herdr_mcp.agent.task.dispatch\",\"idempotency_key\":\"k\"}",
            },
        });
        assert!(matches!(route(&local_call), Route::Reject(_)));
    }

    #[test]
    fn foreign_and_non_string_device_selectors_are_rejected_locally() {
        let foreign = call(
            "herdr_fs_read",
            json!({"path": "/tmp/x", "device": "dev_01OTHER"}),
        );
        let Route::Reject(payload) = route(&foreign) else {
            panic!("foreign device selector must be rejected locally");
        };
        assert_eq!(payload["code"], "cross_device_not_supported");
        assert_eq!(payload["delivery_state"], "not_delivered");
        assert_eq!(payload["retryable"], false);

        // Non-string device selectors (number, object, array, bool) -> invalid_params locally.
        for bad_device in [
            json!(123),
            json!({"id": LOCAL}),
            json!([LOCAL]),
            json!(true),
        ] {
            let Route::Reject(payload) = route(&call(
                "herdr_fs_read",
                json!({"path": "/tmp/x", "device": bad_device}),
            )) else {
                panic!("non-string device selector must be rejected locally");
            };
            assert_eq!(payload["code"], "invalid_params");
            assert_eq!(payload["delivery_state"], "not_delivered");
            assert_eq!(payload["retryable"], false);
        }

        let own = call("herdr_fs_read", json!({"path": "/tmp/x", "device": LOCAL}));
        assert!(matches!(route(&own), Route::Loopback));

        let stringified = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "mcp__herdr-mcp__herdr_exec",
                "arguments": "{\"cmd\":\"ls\",\"device\":\"other-mac\"}",
            },
        });
        let Route::Reject(payload) = route(&stringified) else {
            panic!("stringified foreign device selector must be rejected locally");
        };
        assert_eq!(payload["code"], "cross_device_not_supported");
    }

    #[test]
    fn reserved_private_prefixes_route_to_edge() {
        for method in [
            "herdr_mcp.automation.create",
            "herdr_mcp.connector.webchat_control.set",
            "herdr_mcp.connector.page_assist.set",
            "herdr_mcp.device.pair",
            "herdr_mcp.planner_control.set",
        ] {
            assert!(
                matches!(
                    route(&call("herdr_call", json!({"method": method}))),
                    Route::EdgeMcp
                ),
                "{method} must forward to Edge"
            );
        }
    }

    #[test]
    fn direct_wait_clamps_over_budget_and_defaults_missing_timeout() {
        // herdr_call pane.wait_for_output: explicit >20s (object + stringified params).
        let request = call(
            "herdr_call",
            json!({"method": "pane.wait_for_output", "params": {"timeout_ms": 60_000}}),
        );
        let clamped = clamp_direct_wait(&request);
        assert_eq!(
            clamped.pointer("/params/arguments/params/timeout_ms"),
            Some(&Value::from(20_000u64))
        );

        let request = call(
            "herdr_call",
            json!({"method": "pane.wait_for_output", "params": "{\"timeout_ms\":45000}"}),
        );
        let clamped = clamp_direct_wait(&request);
        let inner: Value = serde_json::from_str(
            clamped
                .pointer("/params/arguments/params")
                .and_then(Value::as_str)
                .expect("params stays stringified"),
        )
        .unwrap();
        assert_eq!(inner["timeout_ms"], Value::from(20_000u64));

        // herdr_call pane.wait_for_output: missing timeout_ms becomes 20_000 (object + stringified).
        let pane_missing = call(
            "herdr_call",
            json!({"method": "pane.wait_for_output", "params": {"pane_id": "w1:p1"}}),
        );
        let clamped = clamp_direct_wait(&pane_missing);
        assert_eq!(
            clamped.pointer("/params/arguments/params/timeout_ms"),
            Some(&Value::from(20_000u64))
        );
        assert_eq!(
            clamped.pointer("/params/arguments/params/pane_id"),
            Some(&json!("w1:p1"))
        );

        let pane_missing_str = call(
            "herdr_call",
            json!({"method": "pane.wait_for_output", "params": "{\"pane_id\":\"w1:p1\"}"}),
        );
        let clamped = clamp_direct_wait(&pane_missing_str);
        let inner: Value = serde_json::from_str(
            clamped
                .pointer("/params/arguments/params")
                .and_then(Value::as_str)
                .expect("params stays stringified"),
        )
        .unwrap();
        assert_eq!(inner["timeout_ms"], Value::from(20_000u64));
        assert_eq!(inner["pane_id"], json!("w1:p1"));

        // herdr_prompt wait: explicit >20s clamped to 20s; absent timeout_ms defaults to 20s.
        let prompt_over = call(
            "herdr_prompt",
            json!({"target": "tui:w1:p1", "text": "hi", "wait": {"timeout_ms": 60_000}}),
        );
        let clamped = clamp_direct_wait(&prompt_over);
        assert_eq!(
            clamped.pointer("/params/arguments/wait/timeout_ms"),
            Some(&Value::from(20_000u64))
        );

        let prompt_missing = call(
            "mcp__herdr-mcp__herdr_prompt",
            json!({"target": "tui:w1:p1", "text": "hi", "wait": {}}),
        );
        let clamped = clamp_direct_wait(&prompt_missing);
        assert_eq!(
            clamped.pointer("/params/arguments/wait/timeout_ms"),
            Some(&Value::from(20_000u64))
        );

        // herdr_prompt without wait (or with wait: null) stays untouched — never invent a wait.
        let prompt_no_wait = call("herdr_prompt", json!({"target": "tui:w1:p1", "text": "hi"}));
        assert_eq!(clamp_direct_wait(&prompt_no_wait), prompt_no_wait);

        let prompt_null_wait = call(
            "herdr_prompt",
            json!({"target": "tui:w1:p1", "text": "hi", "wait": null}),
        );
        assert_eq!(clamp_direct_wait(&prompt_null_wait), prompt_null_wait);

        // herdr_prompt within budget or with invalid timeout_ms type stays untouched.
        let prompt_ok = call(
            "herdr_prompt",
            json!({"target": "tui:w1:p1", "text": "hi", "wait": {"timeout_ms": 5_000}}),
        );
        assert_eq!(clamp_direct_wait(&prompt_ok), prompt_ok);

        let prompt_bad_timeout = call(
            "herdr_prompt",
            json!({"target": "tui:w1:p1", "text": "hi", "wait": {"timeout_ms": "soon"}}),
        );
        assert_eq!(clamp_direct_wait(&prompt_bad_timeout), prompt_bad_timeout);

        assert!(EDGE_TIMEOUT >= Duration::from_secs(65));
    }

    #[test]
    fn handshake_requires_generation_and_every_post_pins_instance_and_generation_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel::<Vec<String>>();

        let server = std::thread::spawn(move || {
            let mut no_fence = discover_ok_json(LOCAL, "default", Some(PINNED_GEN));
            no_fence["result"]["_meta"]["herdr_capabilities"] =
                json!(["herdr_call.client_request.v1"]);
            let responses = [
                // capability absent -> loopback refused, Edge call still forwarded
                ("200 OK", no_fence.to_string()),
                (
                    "200 OK",
                    json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}}).to_string(),
                ),
                // 0: discover missing runtime_generation -> must fail closed even if expected is None
                (
                    "200 OK",
                    discover_ok_json(LOCAL, "default", None).to_string(),
                ),
                // 1: discover OK with generation
                (
                    "200 OK",
                    discover_ok_json(LOCAL, "default", Some(PINNED_GEN)).to_string(),
                ),
                // 2: ping forward OK
                (
                    "200 OK",
                    json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}}).to_string(),
                ),
                // 3: runtime pre-dispatch 409 identity mismatch -> not_delivered
                (
                    "409 Conflict",
                    json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {
                            "code": -32002,
                            "message": "Runtime generation mismatch",
                            "data": {
                                "code": "runtime_identity_mismatch",
                                "delivery_state": "not_delivered",
                                "retryable": false,
                            }
                        }
                    })
                    .to_string(),
                ),
            ];
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let headers = read_http_request(&mut stream);
                tx.send(headers).unwrap();
                stream
                    .write_all(http_response(status, "", &body).as_bytes())
                    .unwrap();
                stream.flush().unwrap();
            }
        });

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let mut shim_no_expected = test_shim(format!("http://{addr}/mcp"));
        shim_no_expected.expected_runtime_generation = None;

        // Without runtime_identity_fence.v1 the process stays up: loopback
        // calls fail closed and Edge-bound calls are still forwarded.
        let shim = test_shim(format!("http://{addr}/mcp"));
        let no_fence_handshake = verify_loopback_identity(&loopback_client, &shim)
            .expect("missing fence capability is not a startup failure");
        assert!(!no_fence_handshake.fast_path);
        let _ = rx.recv().unwrap();
        let mut shim_off = test_shim(format!("http://{addr}/mcp"));
        shim_off.loopback_fast_path = false;
        shim_off.edge_origin = Some(format!("http://{addr}"));
        shim_off.device_secret = Some("secret".to_owned());
        let refused = dispatch(
            &loopback_client,
            &edge_client,
            &shim_off,
            PINNED_GEN,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}),
        )
        .unwrap();
        assert_eq!(
            refused["error"]["data"]["delivery_state"],
            json!("not_delivered")
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains(RUNTIME_IDENTITY_FENCE_CAPABILITY)
        );
        let edge_ok = dispatch(
            &loopback_client,
            &edge_client,
            &shim_off,
            PINNED_GEN,
            &call("herdr_call", json!({"method": "herdr_mcp.work_chain.list"})),
        )
        .unwrap();
        assert_eq!(edge_ok["result"]["ok"], json!(true));
        let _ = rx.recv().unwrap();

        // 0. Missing runtime_generation fails closed even when expected_runtime_generation is None.
        let err_missing_gen = verify_loopback_identity(&loopback_client, &shim_no_expected)
            .expect_err("discover without runtime_generation must fail closed");
        assert_eq!(err_missing_gen.delivery_state, DeliveryState::NotDelivered);
        let _ = rx.recv().unwrap();

        // 1. Handshake succeeds without Authorization header and returns pinned generation.
        let shim = test_shim(format!("http://{addr}/mcp"));
        let pinned = verify_loopback_identity(&loopback_client, &shim)
            .expect("loopback_open discover succeeds");
        assert!(pinned.fast_path);
        assert_eq!(pinned.pinned_generation, PINNED_GEN);
        let pinned = pinned.pinned_generation;
        let discover_headers = rx.recv().unwrap();
        assert!(
            !discover_headers
                .iter()
                .any(|h| h.starts_with("authorization:")),
            "loopback discover must not send Authorization header: {discover_headers:?}"
        );

        // 2. Every loopback POST carries pinned instance + generation headers (no Authorization).
        let resp = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            &pinned,
            &json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}),
        )
        .unwrap();
        assert_eq!(resp["result"]["ok"], json!(true));
        let forward_headers = rx.recv().unwrap();
        assert!(
            !forward_headers
                .iter()
                .any(|h| h.starts_with("authorization:")),
            "loopback forward must not send Authorization header"
        );
        for expected in [
            "x-herdr-expected-instance: default",
            "x-herdr-expected-runtime-generation: rust-gen-1",
            "content-type: application/json",
        ] {
            let name = expected.split(':').next().unwrap();
            let values: Vec<_> = forward_headers
                .iter()
                .filter(|h| h.split(':').next() == Some(name))
                .collect();
            assert_eq!(values, [expected], "{forward_headers:?}");
        }

        // 3. Pre-dispatch 409 runtime_identity_mismatch maps to not_delivered.
        let drift_resp = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            &pinned,
            &call(
                "herdr_call",
                json!({"method": "herdr_mcp.agent.task.dispatch", "client_request_id": "cr_drift"}),
            ),
        )
        .unwrap();
        assert_eq!(
            drift_resp["error"]["data"]["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(drift_resp["error"]["data"]["retryable"], json!(false));
        assert_eq!(
            drift_resp["error"]["data"]["client_request_id"],
            json!("cr_drift")
        );
        let _ = rx.recv().unwrap();

        server.join().unwrap();
    }

    #[test]
    fn identity_fence_409_is_not_delivered_only_on_loopback_with_strict_shape() {
        let strict = json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": {
                "code": -32002,
                "message": "runtime generation drift",
                "data": {
                    "code": "runtime_identity_mismatch",
                    "delivery_state": "not_delivered",
                    "retryable": false,
                }
            }
        });
        assert!(is_identity_fence_rejection(&strict));
        let mut loose_id = strict.clone();
        loose_id["id"] = json!(1);
        let mut extra_field = strict.clone();
        extra_field["result"] = json!({});
        let mut retryable = strict.clone();
        retryable["error"]["data"]["retryable"] = json!(true);
        let mut no_jsonrpc = strict.clone();
        no_jsonrpc.as_object_mut().unwrap().remove("jsonrpc");
        let mut message_not_string = strict.clone();
        message_not_string["error"]["message"] = json!(null);
        let mut extra_data = strict.clone();
        extra_data["error"]["data"]["extra"] = json!(true);
        let mut extra_error = strict.clone();
        extra_error["error"]["extra"] = json!(true);
        for body in [
            &loose_id,
            &extra_field,
            &retryable,
            &no_jsonrpc,
            &message_not_string,
            &extra_data,
            &extra_error,
        ] {
            assert!(!is_identity_fence_rejection(body), "{body}");
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = [strict.to_string(), loose_id.to_string(), strict.to_string()];
        let server = std::thread::spawn(move || {
            for body in bodies {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                stream
                    .write_all(http_response("409 Conflict", "", &body).as_bytes())
                    .unwrap();
            }
        });
        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let mut shim = test_shim(format!("http://{addr}/mcp"));
        shim.edge_origin = Some(format!("http://{addr}"));
        shim.device_secret = Some("secret".to_owned());
        let send = |request: Value| {
            dispatch(&loopback_client, &edge_client, &shim, PINNED_GEN, &request).unwrap()
        };
        let ping = json!({"jsonrpc": "2.0", "id": 3, "method": "ping"});
        // Loopback + strict shape -> not_delivered.
        let strict_resp = send(ping.clone());
        assert_eq!(
            strict_resp["error"]["data"]["delivery_state"],
            "not_delivered"
        );
        // Loopback + loose shape -> unknown.
        let loose_resp = send(ping);
        assert_eq!(loose_resp["error"]["data"]["delivery_state"], "unknown");
        // Edge + strict shape -> unknown: Edge never takes the fence branch.
        let edge_resp = send(call(
            "herdr_call",
            json!({"method": "herdr_mcp.work_chain.list", "client_request_id": "cr_edge409"}),
        ));
        assert_eq!(edge_resp["error"]["data"]["delivery_state"], "unknown");
        assert_eq!(edge_resp["error"]["data"]["retryable"], false);
        server.join().unwrap();
    }

    #[test]
    fn loopback_and_edge_3xx_and_5xx_with_matching_id_are_unknown() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            // 0: Loopback 302 redirect -> unknown
            let (mut s0, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut s0);
            s0.write_all(
                http_response("302 Found", "Location: http://127.0.0.1:9/evil\r\n", "{}")
                    .as_bytes(),
            )
            .unwrap();
            // 1: Edge 302 redirect -> unknown
            let (mut s1, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut s1);
            s1.write_all(
                http_response("302 Found", "Location: http://127.0.0.1:9/evil\r\n", "{}")
                    .as_bytes(),
            )
            .unwrap();
            // 2: Loopback 500 with matching JSON-RPC error id (mcp_http.rs:3397) -> unknown!
            let (mut s2, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut s2);
            let err_500 = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32603, "message": "Internal error"}
            })
            .to_string();
            s2.write_all(http_response("500 Internal Server Error", "", &err_500).as_bytes())
                .unwrap();
        });

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let mut shim = test_shim(format!("http://{addr}/mcp"));
        shim.edge_origin = Some(format!("http://{addr}"));
        shim.device_secret = Some("secret".to_owned());

        let lb_302 = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            &json!({"jsonrpc": "2.0", "id": 10, "method": "ping"}),
        )
        .unwrap();
        assert_eq!(lb_302["error"]["data"]["delivery_state"], json!("unknown"));
        assert_eq!(lb_302["error"]["data"]["retryable"], json!(false));

        let edge_302 = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            &call(
                "herdr_call",
                json!({"method": "herdr_mcp.work_chain.list", "client_request_id": "cr_redir"}),
            ),
        )
        .unwrap();
        assert_eq!(
            edge_302["error"]["data"]["delivery_state"],
            json!("unknown")
        );
        assert_eq!(
            edge_302["error"]["data"]["client_request_id"],
            json!("cr_redir")
        );

        let lb_500 = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            &call(
                "herdr_call",
                json!({"method": "herdr_mcp.agent.task.dispatch", "client_request_id": "cr_500"}),
            ),
        )
        .unwrap();
        assert_eq!(lb_500["error"]["data"]["delivery_state"], json!("unknown"));
        assert_eq!(lb_500["error"]["data"]["retryable"], json!(false));
        assert_eq!(
            lb_500["error"]["data"]["client_request_id"],
            json!("cr_500")
        );

        server.join().unwrap();
    }

    #[test]
    fn transport_outcomes_and_upstream_jsonrpc_envelope_validation() {
        // 1. Definite not_delivered: refused connection on closed port.
        let unused = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = unused.local_addr().unwrap().port();
        drop(unused);

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let shim_closed = test_shim(format!("http://127.0.0.1:{closed_port}/mcp"));
        let refused = dispatch(
            &loopback_client,
            &edge_client,
            &shim_closed,
            PINNED_GEN,
            &call(
                "herdr_call",
                json!({"method": "herdr_mcp.agent.task.dispatch", "client_request_id": "cr_refused"}),
            ),
        )
        .unwrap();
        assert_eq!(
            refused["error"]["data"]["delivery_state"],
            json!("not_delivered")
        );
        assert_eq!(refused["error"]["data"]["retryable"], json!(true));
        assert_eq!(
            refused["error"]["data"]["client_request_id"],
            json!("cr_refused")
        );

        // 2. Post-send invalid upstream envelopes -> unknown.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let bad_bodies = [
                // wrong id
                json!({"jsonrpc": "2.0", "id": 999, "result": {"ok": true}}).to_string(),
                // missing jsonrpc "2.0"
                json!({"jsonrpc": "1.0", "id": 1, "result": {"ok": true}}).to_string(),
                // both result and error present
                json!({"jsonrpc": "2.0", "id": 1, "result": {}, "error": {"code": -1, "message": "x"}}).to_string(),
                // neither result nor error
                json!({"jsonrpc": "2.0", "id": 1}).to_string(),
                // error: null
                json!({"jsonrpc": "2.0", "id": 1, "error": null}).to_string(),
                // error without code
                json!({"jsonrpc": "2.0", "id": 1, "error": {"message": "x"}}).to_string(),
                // error without message
                json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -1}}).to_string(),
            ];
            for body in bad_bodies {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                stream
                    .write_all(http_response("200 OK", "", &body).as_bytes())
                    .unwrap();
                stream.flush().unwrap();
            }
        });

        let shim_live = test_shim(format!("http://{addr}/mcp"));
        for crid in [
            "cr_bad_id",
            "cr_bad_ver",
            "cr_both",
            "cr_neither",
            "cr_error_null",
            "cr_error_no_code",
            "cr_error_no_message",
        ] {
            let resp = dispatch(
                &loopback_client,
                &edge_client,
                &shim_live,
                PINNED_GEN,
                &call(
                    "herdr_call",
                    json!({"method": "herdr_mcp.agent.task.dispatch", "client_request_id": crid}),
                ),
            )
            .unwrap();
            assert_eq!(resp["error"]["data"]["delivery_state"], json!("unknown"));
            assert_eq!(resp["error"]["data"]["retryable"], json!(false));
            assert_eq!(resp["error"]["data"]["client_request_id"], json!(crid));
        }

        server.join().unwrap();
    }

    #[test]
    fn bounded_stdin_non_utf8_resilience_jsonrpc_version_and_broken_pipe() {
        // 1. Oversized line + invalid UTF-8 line both rejected without ending the session.
        let mut input = Vec::new();
        input.extend_from_slice(b"0123456789ABCDEF\n"); // oversized (>8)
        input.extend_from_slice(&[0xff, 0xfe, b'\n']); // invalid UTF-8
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\"}\n"); // valid UTF-8, invalid JSON-RPC (no method)
        let mut reader = BufReader::new(Cursor::new(input));
        let mut output = Vec::new();
        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let shim = test_shim("http://127.0.0.1:1/mcp".to_owned());

        serve_stdio_loop(
            &mut reader,
            &mut output,
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            64,
        );
        // Oversized line was 16 bytes (<64), test explicit bounded helper too:
        let mut small_reader = BufReader::new(Cursor::new(
            b"0123456789ABCDEF\n\xff\n{\"ok\":1}\n".as_slice(),
        ));
        assert_eq!(
            read_bounded_line(&mut small_reader, 8).unwrap(),
            BoundedLine::TooLong
        );
        assert_eq!(
            read_bounded_line(&mut small_reader, 8).unwrap(),
            BoundedLine::InvalidUtf8
        );
        assert_eq!(
            read_bounded_line(&mut small_reader, 16).unwrap(),
            BoundedLine::Line("{\"ok\":1}".to_owned())
        );

        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "session must continue after non-UTF-8 line");
        assert_eq!(lines[0]["error"]["code"], json!(-32700)); // invalid JSON
        assert_eq!(lines[1]["error"]["code"], json!(-32700)); // invalid UTF-8
        assert_eq!(lines[1]["id"], Value::Null);
        assert_eq!(lines[2]["error"]["code"], json!(-32600)); // missing method
        assert_eq!(lines[2]["id"], Value::Null);

        // 2. Missing or wrong jsonrpc version -> -32600 (preserves id when present, null when absent).
        let no_ver_with_id = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            &json!({"id": 42, "method": "ping"}),
        )
        .unwrap();
        assert_eq!(no_ver_with_id["id"], json!(42));
        assert_eq!(no_ver_with_id["error"]["code"], json!(-32600));

        let bad_ver_no_id = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            &json!({"jsonrpc": "1.0", "method": "ping"}),
        )
        .unwrap();
        assert_eq!(bad_ver_no_id["id"], Value::Null);
        assert_eq!(bad_ver_no_id["error"]["code"], json!(-32600));

        // Invalid id types and scalar params are rejected without forwarding,
        // including id-less frames that would otherwise be silent notifications.
        for frame in [
            json!({"jsonrpc": "2.0", "id": true, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": [1], "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": {"a": 1}, "method": "ping"}),
            json!({"jsonrpc": "2.0", "method": "ping", "params": 5}),
            json!({"jsonrpc": "2.0", "id": 9, "method": "ping", "params": "x"}),
        ] {
            let resp = dispatch(&loopback_client, &edge_client, &shim, PINNED_GEN, &frame)
                .unwrap_or_else(|| panic!("frame must be rejected, not dropped: {frame}"));
            assert_eq!(resp["error"]["code"], json!(-32600), "{frame}");
            let expected_id = if frame["id"].is_number() {
                frame["id"].clone()
            } else {
                Value::Null
            };
            assert_eq!(resp["id"], expected_id, "{frame}");
        }

        // 3. Stdout broken pipe stops the stdio loop immediately.
        struct BrokenPipeWriter {
            writes: usize,
        }
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                self.writes += 1;
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "broken pipe",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let two_bad_lines = b"not-json-1\nnot-json-2\n";
        let mut reader = BufReader::new(Cursor::new(&two_bad_lines[..]));
        let mut writer = BrokenPipeWriter { writes: 0 };
        serve_stdio_loop(
            &mut reader,
            &mut writer,
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            1024,
        );
        assert_eq!(
            writer.writes, 1,
            "loop must stop on first stdout broken pipe"
        );
    }

    fn read_http_request_and_body(
        stream: &mut std::net::TcpStream,
    ) -> Option<(Vec<String>, Vec<u8>)> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).ok()?;
            if n == 0 {
                return None;
            }
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_length = v.trim().parse().unwrap_or(0);
            }
            headers.push(trimmed.to_ascii_lowercase());
        }
        let mut body_buf = vec![0u8; content_length];
        reader.read_exact(&mut body_buf).ok()?;
        Some((headers, body_buf))
    }

    struct FakeServer {
        addr: std::net::SocketAddr,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeServer {
        fn spawn<F>(mut handler: F) -> Self
        where
            F: FnMut(Vec<String>, Value, &mut std::net::TcpStream) + Send + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_flag = std::sync::Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                        break;
                    }
                    let Some((headers, body_bytes)) = read_http_request_and_body(&mut stream)
                    else {
                        continue;
                    };
                    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                    handler(headers, body, &mut stream);
                }
            });
            Self {
                addr,
                stop,
                handle: Some(handle),
            }
        }

        fn stop(mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Release);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(handle) = self.handle.take() {
                handle.join().unwrap();
            }
        }
    }

    fn discover_with_caps(caps: Value) -> Value {
        let mut doc = discover_ok_json(LOCAL, "default", Some(PINNED_GEN));
        doc["result"]["_meta"]["herdr_capabilities"] = caps;
        doc
    }

    fn parse_tool_error_payload(resp: &Value) -> Value {
        assert_eq!(resp["result"]["isError"], json!(true), "{resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn advertised_write_dedupe_routes_per_tool_to_loopback_and_falls_back_to_edge_when_absent() {
        use std::sync::{Arc, Mutex};

        type RecordedCalls = Arc<Mutex<Vec<(Vec<String>, Value)>>>;

        let loopback_caps: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(Some(json!([
            RUNTIME_IDENTITY_FENCE_CAPABILITY,
            "herdr_fs_write.client_request.v1",
            "herdr_fs_edit.client_request.v1",
            "herdr_fs_patch.client_request.v1",
            "herdr_prompt.client_request.v1",
            "non_dedupe.capability",
        ]))));
        let discover_status_500 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let loopback_tool_calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
        let edge_calls: RecordedCalls = Arc::new(Mutex::new(Vec::new()));

        let lb_caps_srv = Arc::clone(&loopback_caps);
        let lb_500_srv = Arc::clone(&discover_status_500);
        let lb_calls_srv = Arc::clone(&loopback_tool_calls);
        let loopback = FakeServer::spawn(move |headers, body, stream| {
            if body.get("method").and_then(Value::as_str) == Some("server/discover") {
                if lb_500_srv.load(std::sync::atomic::Ordering::Acquire) {
                    let err = json!({"jsonrpc": "2.0", "id": body["id"], "error": {"code": -32603, "message": "boom"}}).to_string();
                    let _ = stream
                        .write_all(http_response("500 Internal Server Error", "", &err).as_bytes());
                    return;
                }
                let caps = lb_caps_srv.lock().unwrap().clone();
                let mut doc = discover_ok_json(LOCAL, "default", Some(PINNED_GEN));
                match caps {
                    Some(value) => doc["result"]["_meta"]["herdr_capabilities"] = value,
                    None => {
                        doc["result"]["_meta"]
                            .as_object_mut()
                            .unwrap()
                            .remove("herdr_capabilities");
                    }
                }
                let _ = stream.write_all(http_response("200 OK", "", &doc.to_string()).as_bytes());
                return;
            }
            let tool_name = body
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            lb_calls_srv.lock().unwrap().push((headers, body.clone()));
            let resp = json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"via": "loopback", "tool": tool_name},
            });
            let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
        });

        let edge_calls_srv = Arc::clone(&edge_calls);
        let edge = FakeServer::spawn(move |headers, body, stream| {
            let tool_name = body
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            edge_calls_srv.lock().unwrap().push((headers, body.clone()));
            let resp = json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"via": "edge", "tool": tool_name},
            });
            let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
        });

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let make_shim = || {
            let mut shim = test_shim(format!("http://{}/mcp", loopback.addr));
            shim.edge_origin = Some(format!("http://{}", edge.addr));
            shim.device_secret = Some("secret".to_owned());
            shim
        };

        // (1) All 4 write dedupe kinds advertised -> all 4 go loopback, Edge receives nothing.
        let mut shim = make_shim();
        let handshake = verify_loopback_identity(&loopback_client, &shim).unwrap();
        assert!(handshake.fast_path);
        assert_eq!(
            handshake.dedupe_kinds,
            vec![
                "herdr_fs_write.client_request.v1",
                "herdr_fs_edit.client_request.v1",
                "herdr_fs_patch.client_request.v1",
                "herdr_prompt.client_request.v1",
            ]
        );
        shim.loopback_fast_path = handshake.fast_path;
        shim.advertised_dedupe_kinds = handshake.dedupe_kinds;

        for (tool, args) in [
            (
                "herdr_fs_write",
                json!({"path": "/tmp/a", "content": "hi", "client_request_id": "cr_w1"}),
            ),
            (
                "herdr_fs_edit",
                json!({"path": "/tmp/a", "old": "hi", "new": "yo", "client_request_id": "cr_e1"}),
            ),
            (
                "herdr_fs_patch",
                json!({"path": "/tmp/a", "patch": "@@", "client_request_id": "cr_p1"}),
            ),
            (
                "herdr_prompt",
                json!({"target": "tui:w1:p1", "text": "go", "idempotency_key": "idem_1", "wait": {"timeout_ms": 60_000}}),
            ),
            (
                "herdr_prompt",
                json!({"target": "tui:w1:p1", "text": "go2", "client_request_id": "cr_pr2"}),
            ),
        ] {
            let resp = dispatch(
                &loopback_client,
                &edge_client,
                &shim,
                &handshake.pinned_generation,
                &call(tool, args),
            )
            .unwrap();
            assert_eq!(resp["result"]["via"], json!("loopback"), "{tool}: {resp}");
        }
        assert!(
            edge_calls.lock().unwrap().is_empty(),
            "Edge must receive zero requests when write kinds are advertised"
        );
        {
            let recorded = loopback_tool_calls.lock().unwrap();
            assert_eq!(recorded.len(), 5);
            for (headers, _) in recorded.iter() {
                assert!(
                    headers
                        .iter()
                        .any(|h| h == "x-herdr-expected-instance: default")
                        && headers
                            .iter()
                            .any(|h| h == "x-herdr-expected-runtime-generation: rust-gen-1"),
                    "loopback write must carry identity fence headers: {headers:?}"
                );
            }
            // Prompt with wait >20s is clamped to 20s; prompt without wait stays untouched.
            assert_eq!(
                recorded[3].1.pointer("/params/arguments/wait/timeout_ms"),
                Some(&json!(20_000))
            );
            assert!(recorded[4].1.pointer("/params/arguments/wait").is_none());
        }
        loopback_tool_calls.lock().unwrap().clear();

        // (5) Per-tool granularity: advertise herdr_fs_write only -> fs_write goes loopback, other 3 go Edge.
        *loopback_caps.lock().unwrap() = Some(json!([
            RUNTIME_IDENTITY_FENCE_CAPABILITY,
            "herdr_fs_write.client_request.v1",
        ]));
        let mut shim_partial = make_shim();
        let hs_partial = verify_loopback_identity(&loopback_client, &shim_partial).unwrap();
        assert_eq!(
            hs_partial.dedupe_kinds,
            vec!["herdr_fs_write.client_request.v1"]
        );
        shim_partial.loopback_fast_path = hs_partial.fast_path;
        shim_partial.advertised_dedupe_kinds = hs_partial.dedupe_kinds;

        let write_resp = dispatch(
            &loopback_client,
            &edge_client,
            &shim_partial,
            &hs_partial.pinned_generation,
            &call(
                "herdr_fs_write",
                json!({"path": "/tmp/a", "content": "x", "client_request_id": "cr_only_write"}),
            ),
        )
        .unwrap();
        assert_eq!(write_resp["result"]["via"], json!("loopback"));
        assert!(edge_calls.lock().unwrap().is_empty());

        for (tool, args) in [
            ("herdr_fs_edit", json!({"path": "/tmp/a"})),
            (
                "herdr_fs_patch",
                json!({"path": "/tmp/a", "client_request_id": "cr_patch_edge"}),
            ),
            (
                "herdr_prompt",
                json!({"target": "tui:w1:p1", "text": "hi", "idempotency_key": "idem_edge"}),
            ),
        ] {
            let resp = dispatch(
                &loopback_client,
                &edge_client,
                &shim_partial,
                &hs_partial.pinned_generation,
                &call(tool, args),
            )
            .unwrap();
            assert_eq!(resp["result"]["via"], json!("edge"), "{tool}: {resp}");
        }
        assert_eq!(loopback_tool_calls.lock().unwrap().len(), 1);
        assert_eq!(edge_calls.lock().unwrap().len(), 3);
        loopback_tool_calls.lock().unwrap().clear();
        edge_calls.lock().unwrap().clear();

        // (2a) No write kinds advertised (fence only) -> Edge path byte-identical to today.
        *loopback_caps.lock().unwrap() = Some(json!([RUNTIME_IDENTITY_FENCE_CAPABILITY]));
        let mut shim_none = make_shim();
        let hs_none = verify_loopback_identity(&loopback_client, &shim_none).unwrap();
        assert!(hs_none.fast_path);
        assert!(hs_none.dedupe_kinds.is_empty());
        shim_none.loopback_fast_path = hs_none.fast_path;
        shim_none.advertised_dedupe_kinds = hs_none.dedupe_kinds;

        let prompt_edge_req = call(
            "herdr_prompt",
            json!({"target": "tui:w1:p1", "text": "edge", "wait": {"timeout_ms": 45_000}}),
        );
        for req in [
            call("herdr_fs_write", json!({"path": "/tmp/a", "content": "e"})),
            call("herdr_fs_edit", json!({"path": "/tmp/a"})),
            call("herdr_fs_patch", json!({"path": "/tmp/a"})),
            prompt_edge_req.clone(),
        ] {
            let resp = dispatch(
                &loopback_client,
                &edge_client,
                &shim_none,
                &hs_none.pinned_generation,
                &req,
            )
            .unwrap();
            assert_eq!(resp["result"]["via"], json!("edge"));
        }
        assert!(loopback_tool_calls.lock().unwrap().is_empty());
        {
            let recorded = edge_calls.lock().unwrap();
            assert_eq!(recorded.len(), 4);
            // Edge payload for fs_write is identical to the input frame; prompt wait is clamped to 20s.
            assert_eq!(
                recorded[0].1,
                call("herdr_fs_write", json!({"path": "/tmp/a", "content": "e"}))
            );
            assert_eq!(recorded[3].1, clamp_direct_wait(&prompt_edge_req));
        }
        edge_calls.lock().unwrap().clear();

        // (2b) Missing herdr_capabilities OR write kind without identity fence -> Edge, no loopback writes.
        for caps in [None, Some(json!(["herdr_fs_write.client_request.v1"]))] {
            *loopback_caps.lock().unwrap() = caps;
            let mut shim_unfed = make_shim();
            let hs = verify_loopback_identity(&loopback_client, &shim_unfed).unwrap();
            assert!(!hs.fast_path);
            assert!(hs.dedupe_kinds.is_empty());
            shim_unfed.loopback_fast_path = hs.fast_path;
            shim_unfed.advertised_dedupe_kinds = hs.dedupe_kinds;
            let resp = dispatch(
                &loopback_client,
                &edge_client,
                &shim_unfed,
                &hs.pinned_generation,
                &call(
                    "herdr_fs_write",
                    json!({"path": "/tmp/a", "content": "e", "client_request_id": "cr_unfed"}),
                ),
            )
            .unwrap();
            assert_eq!(resp["result"]["via"], json!("edge"));
        }
        assert!(loopback_tool_calls.lock().unwrap().is_empty());
        assert_eq!(edge_calls.lock().unwrap().len(), 2);
        edge_calls.lock().unwrap().clear();

        // (2c) Discover failure -> Err(NotDelivered) and unnegotiated shim keeps writes on Edge.
        discover_status_500.store(true, std::sync::atomic::Ordering::Release);
        let shim_failed = make_shim();
        let err = verify_loopback_identity(&loopback_client, &shim_failed)
            .expect_err("HTTP 500 discover must fail");
        assert_eq!(err.delivery_state, DeliveryState::NotDelivered);
        assert!(shim_failed.advertised_dedupe_kinds.is_empty());
        let resp = dispatch(
            &loopback_client,
            &edge_client,
            &shim_failed,
            PINNED_GEN,
            &call("herdr_fs_write", json!({"path": "/tmp/a", "content": "e"})),
        )
        .unwrap();
        assert_eq!(resp["result"]["via"], json!("edge"));
        assert!(loopback_tool_calls.lock().unwrap().is_empty());
        assert_eq!(edge_calls.lock().unwrap().len(), 1);

        loopback.stop();
        edge.stop();
    }

    #[test]
    fn loopback_write_requires_dedupe_key_and_post_send_failure_is_unknown_with_replay() {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let loopback_tool_hits = Arc::new(AtomicUsize::new(0));
        let edge_hits = Arc::new(AtomicUsize::new(0));
        let exec_count = Arc::new(AtomicUsize::new(0));
        let ledger: Arc<Mutex<HashMap<(String, String), Value>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let lb_hits_srv = Arc::clone(&loopback_tool_hits);
        let exec_srv = Arc::clone(&exec_count);
        let ledger_srv = Arc::clone(&ledger);
        let loopback = FakeServer::spawn(move |_headers, body, stream| {
            if body.get("method").and_then(Value::as_str) == Some("server/discover") {
                let doc = discover_with_caps(json!([
                    RUNTIME_IDENTITY_FENCE_CAPABILITY,
                    "herdr_fs_write.client_request.v1",
                    "herdr_fs_edit.client_request.v1",
                    "herdr_fs_patch.client_request.v1",
                    "herdr_prompt.client_request.v1",
                ]));
                let _ = stream.write_all(http_response("200 OK", "", &doc.to_string()).as_bytes());
                return;
            }
            lb_hits_srv.fetch_add(1, Ordering::AcqRel);
            let tool = body
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let args = body
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(Value::Null);
            let key = args
                .get("client_request_id")
                .or_else(|| args.get("idempotency_key"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            let mut map = ledger_srv.lock().unwrap();
            if let Some(original) = map.get(&(tool.clone(), key.clone())).cloned() {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "result": original,
                });
                let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
                return;
            }
            // First arrival: execute once, persist original outcome, then simulate post-send failure.
            let seq = exec_srv.fetch_add(1, Ordering::AcqRel) + 1;
            let original = json!({
                "ok": true,
                "tool": tool,
                "seq": seq,
                "wait_timeout_ms": args.pointer("/wait/timeout_ms").cloned().unwrap_or(Value::Null),
            });
            map.insert((tool.clone(), key), original);
            drop(map);
            if tool == "herdr_fs_write" {
                // Drop connection without response (post-send disconnect).
                let _ = stream.shutdown(std::net::Shutdown::Both);
            } else {
                // HTTP 500 after executing (post-send server error).
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": body["id"],
                    "error": {"code": -32603, "message": "post-commit 500"},
                })
                .to_string();
                let _ = stream
                    .write_all(http_response("500 Internal Server Error", "", &err).as_bytes());
            }
        });

        let edge_hits_srv = Arc::clone(&edge_hits);
        let edge = FakeServer::spawn(move |_headers, body, stream| {
            edge_hits_srv.fetch_add(1, Ordering::AcqRel);
            let resp = json!({"jsonrpc": "2.0", "id": body["id"], "result": {"via": "edge"}});
            let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
        });

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let mut shim = test_shim(format!("http://{}/mcp", loopback.addr));
        shim.edge_origin = Some(format!("http://{}", edge.addr));
        shim.device_secret = Some("secret".to_owned());
        let hs = verify_loopback_identity(&loopback_client, &shim).unwrap();
        shim.loopback_fast_path = hs.fast_path;
        shim.advertised_dedupe_kinds = hs.dedupe_kinds;

        // (3) Loopback + missing/invalid/conflicting key -> refused at shim, zero I/O to both loopback and Edge.
        for (req, expected_code) in [
            (
                call("herdr_fs_write", json!({"path": "/tmp/a", "content": "x"})),
                "client_request_id_required",
            ),
            (
                call(
                    "herdr_fs_write",
                    json!({"path": "/tmp/a", "content": "x", "client_request_id": null}),
                ),
                "client_request_id_required",
            ),
            (
                call(
                    "herdr_fs_write",
                    json!({"path": "/tmp/a", "content": "x", "client_request_id": "   "}),
                ),
                "client_request_id_required",
            ),
            (
                call(
                    "herdr_fs_write",
                    json!({"path": "/tmp/a", "content": "x", "client_request_id": 42}),
                ),
                "invalid_params",
            ),
            (
                call(
                    "herdr_fs_write",
                    json!({"path": "/tmp/a", "content": "x", "idempotency_key": "wrong_key"}),
                ),
                "client_request_id_required",
            ),
            (
                call("herdr_fs_edit", json!({"path": "/tmp/a"})),
                "client_request_id_required",
            ),
            (
                call("herdr_fs_patch", json!({"path": "/tmp/a"})),
                "client_request_id_required",
            ),
            (
                call("herdr_prompt", json!({"target": "tui:w1:p1", "text": "hi"})),
                "idempotency_key_required",
            ),
            (
                call(
                    "herdr_prompt",
                    json!({"target": "tui:w1:p1", "text": "hi", "idempotency_key": null}),
                ),
                "idempotency_key_required",
            ),
            (
                call(
                    "herdr_prompt",
                    json!({"target": "tui:w1:p1", "text": "hi", "idempotency_key": ""}),
                ),
                "idempotency_key_required",
            ),
            (
                call(
                    "herdr_prompt",
                    json!({"target": "tui:w1:p1", "text": "hi", "idempotency_key": 7}),
                ),
                "invalid_params",
            ),
            (
                call(
                    "herdr_prompt",
                    json!({
                        "target": "tui:w1:p1",
                        "text": "hi",
                        "idempotency_key": "k1",
                        "client_request_id": "cr1",
                    }),
                ),
                "invalid_params",
            ),
        ] {
            let resp = dispatch(
                &loopback_client,
                &edge_client,
                &shim,
                &hs.pinned_generation,
                &req,
            )
            .unwrap();
            let payload = parse_tool_error_payload(&resp);
            assert_eq!(payload["ok"], json!(false), "{req}: {payload}");
            assert_eq!(payload["code"], json!(expected_code), "{req}: {payload}");
            assert_eq!(
                payload["delivery_state"],
                json!("not_delivered"),
                "{req}: {payload}"
            );
            assert_eq!(payload["retryable"], json!(false), "{req}: {payload}");
        }
        assert_eq!(
            loopback_tool_hits.load(Ordering::Acquire),
            0,
            "missing-key refusal must perform zero loopback I/O"
        );
        assert_eq!(
            edge_hits.load(Ordering::Acquire),
            0,
            "missing-key refusal must never silently fall back to Edge"
        );

        // (4a) Post-send disconnect on loopback herdr_fs_write -> unknown, no Edge fallback,
        // same-key replay returns the original result without re-executing.
        let write_req = call(
            "herdr_fs_write",
            json!({"path": "/tmp/a", "content": "once", "client_request_id": "cr_replay_1"}),
        );
        let first_write = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &write_req,
        )
        .unwrap();
        assert_eq!(
            first_write["error"]["data"]["delivery_state"],
            json!("unknown")
        );
        assert_eq!(first_write["error"]["data"]["retryable"], json!(false));
        assert_eq!(
            first_write["error"]["data"]["client_request_id"],
            json!("cr_replay_1")
        );
        assert_eq!(edge_hits.load(Ordering::Acquire), 0);
        assert_eq!(exec_count.load(Ordering::Acquire), 1);

        let replayed_write = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &write_req,
        )
        .unwrap();
        assert_eq!(replayed_write["result"]["ok"], json!(true));
        assert_eq!(replayed_write["result"]["seq"], json!(1));
        assert_eq!(exec_count.load(Ordering::Acquire), 1);
        assert_eq!(edge_hits.load(Ordering::Acquire), 0);

        // (4b) Post-send 500 on loopback herdr_prompt with wait -> unknown (clamped to 20s),
        // no Edge fallback, same-key replay returns the original result.
        let prompt_req = call(
            "herdr_prompt",
            json!({
                "target": "tui:w1:p1",
                "text": "once",
                "idempotency_key": "idem_replay_1",
                "wait": {"timeout_ms": 60_000},
            }),
        );
        let first_prompt = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &prompt_req,
        )
        .unwrap();
        assert_eq!(
            first_prompt["error"]["data"]["delivery_state"],
            json!("unknown")
        );
        assert_eq!(first_prompt["error"]["data"]["retryable"], json!(false));
        assert_eq!(
            first_prompt["error"]["data"]["idempotency_key"],
            json!("idem_replay_1")
        );
        assert_eq!(edge_hits.load(Ordering::Acquire), 0);
        assert_eq!(exec_count.load(Ordering::Acquire), 2);

        let replayed_prompt = dispatch(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &prompt_req,
        )
        .unwrap();
        assert_eq!(replayed_prompt["result"]["ok"], json!(true));
        assert_eq!(replayed_prompt["result"]["seq"], json!(2));
        assert_eq!(replayed_prompt["result"]["wait_timeout_ms"], json!(20_000));
        assert_eq!(exec_count.load(Ordering::Acquire), 2);
        assert_eq!(edge_hits.load(Ordering::Acquire), 0);

        loopback.stop();
        edge.stop();
    }
}
