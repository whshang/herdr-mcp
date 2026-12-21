//! #1094 P0 + 1.5 P1 — stdio shim (`herdr-mcp mcp-stdio`) with
//! `local > tailnet > Edge` routing.
//!
//! Resident process bridging a caller's newline-delimited stdio JSON-RPC to
//! the local loopback runtime `/mcp`, a remote peer's Tailscale tailnet
//! listener `/mcp`, or Edge `/mcp` / `/devices`. Loopback requests rely on the
//! runtime's `#1107` `loopback_open` admission (loopback peer, loopback `Host`,
//! and absent `Origin`, no redundant bearer auth); remote tailnet requests
//! obtain an in-memory Ed25519 direct token (`dt1.*`) and target endpoint from
//! Edge `POST /devices/direct-tokens/issue`, verify the peer via F1
//! `server/discover` and identity pin (`herdr_device_id`,
//! `herdr_contract_epoch`, `herdr_contract_hash`, `herdr_instance`,
//! `herdr_runtime_generation`), and send with `Authorization: Bearer <dt1>`
//! and pinning headers. The enrolled device credential and direct tokens live
//! only in process memory and are never printed, logged, persisted, or echoed.
//! No network listener is created.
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
//! Routing (`docs/design/1.3-direct-connect.md` §6 & `docs/design/1.5-tailnet-direct.md` §4):
//! - Always Edge (highest priority): `herdr_devices` → Edge `GET /devices`
//!   (never served from a local cache); `EDGE_FORWARD_PREFIXES` (`herdr_call`
//!   fleet-control / Edge-local methods) → Edge `/mcp`; cross-device browser /
//!   WebChat / Page-Assist authorization methods → Edge `/mcp`.
//! - Local (`127.0.0.1:<port>/mcp`): ordinary calls with no foreign device
//!   selector or foreign `herdr_ref_*`, over one keep-alive
//!   `reqwest::blocking::Client` (`.no_proxy()`, redirects disabled).
//! - Tailnet (`http://<100.64.0.0/10>:<port>/mcp`): calls targeting a canonical
//!   foreign `dev_*` device (via `arguments.device` or `herdr_ref_*`). Display
//!   names (non-canonical strings) and conflicting refs forward directly to Edge
//!   without local guessing. Pre-send failures (LocalAPI not running, no target
//!   endpoint, non-tailnet IP, TCP connect refused/timeout, handshake or
//!   identity/contract mismatch, strict pre-dispatch `401`/`403`/`409`/`503`
//!   with `delivery_state="not_delivered"`) mark a 30s cooldown and fall back to
//!   Edge `/mcp`. Non-string `arguments.device` values are rejected locally
//!   (`invalid_params`).
//! - The four write tools (`herdr_fs_write`/`herdr_fs_edit`/`herdr_fs_patch`/
//!   `herdr_prompt`) are negotiated per tool from the target runtime's discover
//!   `_meta.herdr_capabilities` (via `dedupe_kinds_from_discover`, both on
//!   loopback and on a handshaked tailnet peer): when
//!   `runtime_identity_fence.v1` is active and `<tool>.client_request.v1` is
//!   advertised, that tool takes the direct path and requires a caller dedupe
//!   key (`client_request_id` for the three fs tools; `idempotency_key` or
//!   `client_request_id`, mutually exclusive, for `herdr_prompt`). Missing or
//!   invalid keys are refused locally (`delivery_state="not_delivered"`, zero
//!   I/O) and never silently fall back to Edge. When a tool's dedupe kind is
//!   not advertised (or discover fails / omits capabilities), that tool keeps
//!   forwarding to Edge unchanged. Calls that request waiting
//!   (`pane.wait_for_output` and `herdr_prompt` with `wait`) apply
//!   `min(timeout_ms ?? 20_000, 20_000)` so an absent or over-budget
//!   `timeout_ms` becomes `20_000`; a prompt without `wait` never gets one
//!   invented, and non-integer `timeout_ms` values stay untouched for runtime
//!   validation.
//! - A mutating `herdr_call` without `client_request_id`, or any direct-path
//!   `herdr_call` carrying `idempotency_key`, is refused at the shim: the direct
//!   path has no Edge replay ledger to dedupe it.
//! - TUI backend only: a Core-backend config fails closed before any I/O.
//! - Delivery safety: only pre-send failures return
//!   `delivery_state="not_delivered"` (or, for tailnet, fall back to Edge).
//!   Any post-send failure — timeouts after connect, disconnects, 3xx redirects,
//!   5xx responses without strict pre-dispatch shape, non-JSON bodies, or
//!   invalid/mismatched JSON-RPC envelopes — returns `delivery_state="unknown"`,
//!   `retryable=false`, `fallback_allowed=false` (echoing `request_id` and
//!   `client_request_id` / `idempotency_key` when present) and NEVER falls back
//!   to Edge.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::net::Ipv4Addr;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::redirect::Policy;
use serde_json::{Value, json};

use crate::config::{Config, normalize_device_id};
use crate::device_refs::decode_device_ref;
use crate::durable_request_ledger::client_request_dispatch_tool_kind;
use crate::link::request_core::dedupe_kinds_from_discover;
use crate::mcp::RUNTIME_IDENTITY_FENCE_CAPABILITY;
use crate::mcp_http::{EXPECTED_INSTANCE_HEADER, EXPECTED_RUNTIME_GENERATION_HEADER};
use crate::paths::RuntimePaths;
use crate::runtime_adapter::RuntimeBackend;
use crate::tailnet_auth::MAX_DIRECT_TOKEN_TTL_MS;
use crate::tailnet_localapi::{
    LocalApiError, SystemTailscaleLocalApi, TailnetStatus, TailscaleLocalApi, parse_tailnet_ipv4,
};

/// Total request deadline for loopback calls (covers runtime's 60s prompt wait + margin).
const LOOPBACK_TIMEOUT: Duration = Duration::from_secs(70);
/// Total request deadline for Edge calls (covers Edge's 65s settlement window + margin).
const EDGE_TIMEOUT: Duration = Duration::from_secs(70);
/// Connect timeout for direct tailnet peers (§4.3 / §4.4).
const TAILNET_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Total request deadline for direct tailnet calls (§4.3).
pub(crate) const TAILNET_REQUEST_TIMEOUT: Duration = Duration::from_secs(70);
/// Handshake (`server/discover`) deadline against a remote tailnet peer.
const TAILNET_DISCOVER_TIMEOUT: Duration = Duration::from_secs(10);
/// Idle pool timeout below the peer's 60s max connection lifetime / 30s WhoIs re-verify.
const TAILNET_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(25);
/// Proactive client-side pool retirement age below the server's 60s soft
/// connection lifetime cap so sustained keep-alive traffic rotates to a fresh
/// TCP connection before racing server-side idle close over high-RTT links.
pub(crate) const TAILNET_CLIENT_MAX_CONN_AGE: Duration = Duration::from_secs(45);
/// Short circuit-breaker cooldown after a pre-send tailnet failure (§4.1 / §4.4).
pub(crate) const TAILNET_CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(30);
/// Local Tailscale LocalAPI status cache TTL (aligned with runtime's 15s supervisor poll).
pub(crate) const LOCAL_TAILNET_STATUS_CACHE_TTL: Duration = Duration::from_secs(15);
/// Deadline for Edge `POST /devices/direct-tokens/issue`.
const EDGE_DIRECT_TOKEN_ISSUE_TIMEOUT: Duration = Duration::from_secs(10);
/// Safety margin before token expiry when deciding whether a cached token is still usable.
const TOKEN_EXPIRY_SAFETY_MARGIN: Duration = Duration::from_secs(10);
/// One stdio frame or one forwarded response body.
const MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = MAX_FRAME_BYTES as usize;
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

pub(crate) struct ShimConfig {
    pub(crate) endpoint: String,
    pub(crate) device_id: String,
    pub(crate) instance: String,
    pub(crate) expected_runtime_generation: Option<String>,
    pub(crate) edge_origin: Option<String>,
    pub(crate) device_auth: Option<crate::device_auth::DeviceAuthMaterial>,
    pub(crate) contract_epoch: u64,
    pub(crate) contract_hash: String,
    /// Set from the discover handshake. False until
    /// `runtime_identity_fence.v1` is advertised; loopback calls then fail
    /// closed and Edge routes are unchanged.
    pub(crate) loopback_fast_path: bool,
    /// Durable dedupe kinds (`*.client_request.v1`) advertised by the loopback
    /// runtime on discover, parsed with
    /// `link::request_core::dedupe_kinds_from_discover`. Empty until
    /// `runtime_identity_fence.v1` and identity checks succeed.
    pub(crate) advertised_dedupe_kinds: Vec<String>,
    /// Optional loopback port of the resident `herdr-mcp` daemon pool.
    pub(crate) daemon_pool_port: Option<u16>,
    /// Optional local runtime bearer token authenticating `/internal/cross-device/*`.
    pub(crate) daemon_pool_token: Option<crate::cross_device_pool::RedactedDaemonToken>,
    /// Cached capability-probe verdict (`Some(true)` when `/internal/cross-device/capabilities`
    /// returned `pool_ready: true`, `Some(false)` when unsupported/unready).
    pub(crate) daemon_pool_ready: std::cell::Cell<Option<bool>>,
}

impl ShimConfig {
    fn daemon_pool_endpoint(&self) -> Option<(u16, &str)> {
        Some((
            self.daemon_pool_port?,
            self.daemon_pool_token.as_ref()?.expose(),
        ))
    }

    fn ensure_daemon_pool_ready(&self) -> Option<(u16, &str)> {
        let (port, token) = self.daemon_pool_endpoint()?;
        match self.daemon_pool_ready.get() {
            Some(true) => Some((port, token)),
            Some(false) => None,
            None => {
                let ready = matches!(
                    crate::cross_device_pool::DaemonCrossDeviceClient::probe_capabilities(
                        port,
                        token,
                        &self.instance,
                        &self.device_id,
                    ),
                    Ok(true)
                );
                self.daemon_pool_ready.set(Some(ready));
                ready.then_some((port, token))
            }
        }
    }
}

#[derive(Debug)]
struct LoopbackHandshake {
    pinned_generation: String,
    fast_path: bool,
    dedupe_kinds: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryState {
    NotDelivered,
    Unknown,
}

impl DeliveryState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NotDelivered => "not_delivered",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransportError {
    pub(crate) message: String,
    pub(crate) delivery_state: DeliveryState,
    pub(crate) retryable: bool,
    pub(crate) fallback_allowed: Option<bool>,
}

impl TransportError {
    pub(crate) fn not_delivered(retryable: bool, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            delivery_state: DeliveryState::NotDelivered,
            retryable,
            fallback_allowed: None,
        }
    }

    pub(crate) fn unknown(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            delivery_state: DeliveryState::Unknown,
            retryable: false,
            fallback_allowed: Some(false),
        }
    }
}

/// In-memory-only direct token (`dt1.*`). Never persisted, printed, or echoed
/// in `Debug` output (§3.4).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RedactedDirectToken(String);

impl RedactedDirectToken {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for RedactedDirectToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED_DIRECT_TOKEN]")
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IssuedDirectToken {
    pub(crate) token: RedactedDirectToken,
    pub(crate) exp_ms: u64,
    pub(crate) issued_at: Instant,
    pub(crate) ttl: Duration,
    pub(crate) endpoint_ip: Ipv4Addr,
    pub(crate) endpoint_port: u16,
}

impl IssuedDirectToken {
    pub(crate) fn is_expired(&self, now_mono: Instant, now_wall_ms: u64) -> bool {
        let mono_expired = now_mono.saturating_duration_since(self.issued_at)
            >= self.ttl.saturating_sub(TOKEN_EXPIRY_SAFETY_MARGIN);
        let wall_margin_ms =
            u64::try_from(TOKEN_EXPIRY_SAFETY_MARGIN.as_millis()).unwrap_or(10_000);
        let wall_expired = now_wall_ms.saturating_add(wall_margin_ms) >= self.exp_ms;
        mono_expired || wall_expired
    }

    /// §3.2: silently renew when remaining TTL drops below 50%.
    pub(crate) fn needs_proactive_renewal(&self, now_mono: Instant) -> bool {
        now_mono.saturating_duration_since(self.issued_at) >= self.ttl / 2
    }
}

struct PeerSession {
    endpoint_ip: Ipv4Addr,
    endpoint_port: u16,
    /// Canonical `Host` header value `<ip>:<port>`.
    canonical_host: String,
    /// Dial target URL (`http://<ip>:<port>/mcp` in production; may map to a
    /// local fake tailnet listener only in `#[cfg(test)]`).
    dial_url: String,
    client: reqwest::blocking::Client,
    /// Creation timestamp of `client`'s connection pool; rotated before the
    /// server's 60s connection lifetime cap.
    pool_created_at: Instant,
    token: IssuedDirectToken,
    pinned_instance: String,
    pinned_generation: String,
    advertised_dedupe_kinds: Vec<String>,
}

impl PeerSession {
    fn rotate_client_if_aged(&mut self, now: Instant) {
        if now.saturating_duration_since(self.pool_created_at) >= TAILNET_CLIENT_MAX_CONN_AGE
            && let Ok(fresh) = build_tailnet_client()
        {
            self.client = fresh;
            self.pool_created_at = now;
        }
    }
}

pub(crate) trait TailnetStatusProvider {
    fn local_status(&self) -> Result<TailnetStatus, LocalApiError>;
}

struct BlockingLocalApiStatusProvider {
    api: SystemTailscaleLocalApi,
    runtime: RefCell<Option<tokio::runtime::Runtime>>,
}

impl BlockingLocalApiStatusProvider {
    fn new() -> Self {
        Self {
            api: SystemTailscaleLocalApi::new(),
            runtime: RefCell::new(None),
        }
    }
}

impl TailnetStatusProvider for BlockingLocalApiStatusProvider {
    fn local_status(&self) -> Result<TailnetStatus, LocalApiError> {
        let mut slot = self.runtime.borrow_mut();
        if slot.is_none() {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    LocalApiError::Unavailable(format!("cannot start localapi runtime: {err}"))
                })?;
            *slot = Some(rt);
        }
        let rt = slot.as_ref().expect("localapi runtime initialized above");
        rt.block_on(self.api.status())
    }
}

struct TailnetRouter {
    status_provider: Box<dyn TailnetStatusProvider>,
    cached_local_status: Option<(Instant, TailnetStatus)>,
    peers: HashMap<String, PeerSession>,
    cooldowns: HashMap<String, Instant>,
    last_route_evidence: Option<RemoteRouteEvidence>,
    #[cfg(test)]
    test_endpoint_rewrites: HashMap<String, String>,
}

impl TailnetRouter {
    fn new_production() -> Self {
        Self {
            status_provider: Box::new(BlockingLocalApiStatusProvider::new()),
            cached_local_status: None,
            peers: HashMap::new(),
            cooldowns: HashMap::new(),
            last_route_evidence: None,
            #[cfg(test)]
            test_endpoint_rewrites: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn new_for_test(
        status_provider: Box<dyn TailnetStatusProvider>,
        test_endpoint_rewrites: HashMap<String, String>,
    ) -> Self {
        Self {
            status_provider,
            cached_local_status: None,
            peers: HashMap::new(),
            cooldowns: HashMap::new(),
            last_route_evidence: None,
            test_endpoint_rewrites,
        }
    }

    #[cfg(test)]
    fn new_unavailable_for_test() -> Self {
        struct UnavailableProvider;
        impl TailnetStatusProvider for UnavailableProvider {
            fn local_status(&self) -> Result<TailnetStatus, LocalApiError> {
                Err(LocalApiError::Unavailable(
                    "tailnet localapi disabled in unit test".to_owned(),
                ))
            }
        }
        Self::new_for_test(Box::new(UnavailableProvider), HashMap::new())
    }

    fn is_in_cooldown(&self, target_device_id: &str, now: Instant) -> bool {
        self.cooldowns
            .get(target_device_id)
            .is_some_and(|&until| now < until)
    }

    fn mark_cooldown(&mut self, target_device_id: &str, now: Instant) {
        self.peers.remove(target_device_id);
        self.cooldowns.insert(
            target_device_id.to_owned(),
            now + TAILNET_CIRCUIT_BREAKER_COOLDOWN,
        );
    }

    fn resolve_dial_host(&self, canonical_host: &str) -> String {
        #[cfg(test)]
        if let Some(rewritten) = self.test_endpoint_rewrites.get(canonical_host) {
            return rewritten.clone();
        }
        canonical_host.to_owned()
    }

    fn resolve_dial_url(&self, canonical_host: &str) -> String {
        format!("http://{}/mcp", self.resolve_dial_host(canonical_host))
    }

    fn local_tailnet_status(&mut self, now: Instant, force_refresh: bool) -> Option<TailnetStatus> {
        if !force_refresh
            && let Some((fetched_at, ref status)) = self.cached_local_status
            && now.saturating_duration_since(fetched_at) < LOCAL_TAILNET_STATUS_CACHE_TTL
        {
            return status.is_running().then(|| status.clone());
        }
        match self.status_provider.local_status() {
            Ok(status) if status.is_running() => {
                self.cached_local_status = Some((now, status.clone()));
                Some(status)
            }
            _ => {
                self.cached_local_status = None;
                None
            }
        }
    }
}

pub(crate) fn current_wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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
        return Err(format!(
            "mcp-stdio supports the TUI runtime backend only (current backend is '{}')",
            config.runtime_backend.as_str()
        ));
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
    let device_auth = edge_origin.as_deref().and_then(|origin| {
        crate::worker::stored_bootstrap_credential(&paths, origin, &device_id)
            .ok()
            .map(|credential| credential.auth)
    });
    let daemon_pool_token = crate::service_manager::doctor_runtime_token()
        .ok()
        .flatten()
        .map(crate::cross_device_pool::RedactedDaemonToken);
    let mut shim = ShimConfig {
        endpoint: format!("http://127.0.0.1:{}/mcp", config.runtime_port),
        device_id,
        instance: paths.instance.name().unwrap_or("default").to_owned(),
        expected_runtime_generation,
        edge_origin,
        device_auth,
        contract_epoch: u64::from(identity.epoch),
        contract_hash: identity.hash,
        loopback_fast_path: false,
        advertised_dedupe_kinds: Vec::new(),
        daemon_pool_port: (!crate::cross_device_pool::daemon_pool_disabled_by_env()
            && daemon_pool_token.is_some())
        .then_some(config.runtime_port),
        daemon_pool_token,
        daemon_pool_ready: std::cell::Cell::new(None),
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
    let mut tailnet_router = TailnetRouter::new_production();
    serve_stdio_loop(
        &mut reader,
        &mut out,
        &loopback_client,
        &edge_client,
        &shim,
        &pinned_generation,
        &mut tailnet_router,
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

pub(crate) fn build_edge_client() -> Result<reqwest::blocking::Client, String> {
    crate::link::proxy::apply_blocking_outbound_proxy(
        reqwest::blocking::Client::builder()
            .timeout(EDGE_TIMEOUT)
            .redirect(Policy::none()),
    )
    .build()
    .map_err(|error| format!("cannot create shim Edge HTTP client: {error}"))
}

pub(crate) fn build_tailnet_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .connect_timeout(TAILNET_CONNECT_TIMEOUT)
        .timeout(TAILNET_REQUEST_TIMEOUT)
        .pool_idle_timeout(TAILNET_POOL_IDLE_TIMEOUT)
        .redirect(Policy::none())
        .no_proxy()
        .build()
        .map_err(|error| format!("cannot create shim tailnet HTTP client: {error}"))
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

#[allow(clippy::too_many_arguments)]
fn serve_stdio_loop(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    loopback_client: &reqwest::blocking::Client,
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    pinned_generation: &str,
    tailnet: &mut TailnetRouter,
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
                if let Some(response) = dispatch_with_tailnet(
                    loopback_client,
                    edge_client,
                    shim,
                    pinned_generation,
                    tailnet,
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
            "edge_credential": if shim.device_auth.is_some() { "enrolled" } else { "unavailable" },
            "route_priority": ["local", "tailnet", "edge"],
            "tailnet_direct": {
                "platform_supported": crate::tailnet_localapi::is_whois_platform_supported(),
                "edge_direct_token_ready": shim.edge_origin.is_some() && shim.device_auth.is_some(),
            },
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
#[cfg(test)]
fn dispatch(
    loopback_client: &reqwest::blocking::Client,
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    pinned_generation: &str,
    request: &Value,
) -> Option<Value> {
    let mut tailnet = TailnetRouter::new_unavailable_for_test();
    dispatch_with_tailnet(
        loopback_client,
        edge_client,
        shim,
        pinned_generation,
        &mut tailnet,
        request,
    )
}

fn dispatch_with_tailnet(
    loopback_client: &reqwest::blocking::Client,
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    pinned_generation: &str,
    tailnet: &mut TailnetRouter,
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

    let mut effective_request = request.clone();
    let mut route = if method == "tools/call" {
        classify_tool_call(&effective_request, shim)
    } else {
        Route::Loopback
    };
    if method == "tools/call"
        && matches!(route, Route::EdgeMcp)
        && let Some((port, token)) = shim.daemon_pool_endpoint()
        && let Some(rewritten) =
            resolve_display_name_via_daemon_pool(&effective_request, shim, port, token)
    {
        effective_request = rewritten;
        route = classify_tool_call(&effective_request, shim);
    }
    let clamped = clamp_direct_wait(&effective_request);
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
        Route::Tailnet { target_device_id } => {
            if let Some((port, token)) = shim.ensure_daemon_pool_ready() {
                match crate::cross_device_pool::DaemonCrossDeviceClient::dispatch_rpc(
                    port,
                    token,
                    &shim.instance,
                    &shim.device_id,
                    &target_device_id,
                    &clamped,
                    &request_id,
                    is_notification,
                ) {
                    Ok(outcome) => Ok(ResponseBody::JsonRpc(outcome.response)),
                    Err(crate::cross_device_pool::DaemonProxyError::Unavailable(_)) => {
                        forward_tailnet_or_edge(
                            edge_client,
                            shim,
                            tailnet,
                            &target_device_id,
                            &clamped,
                            is_notification,
                            &request_id,
                        )
                    }
                    Err(crate::cross_device_pool::DaemonProxyError::RemoteFailure(err)) => {
                        if err.delivery_state == "unknown" {
                            Err(TransportError::unknown(err.message))
                        } else {
                            Err(TransportError::not_delivered(err.retryable, err.message))
                        }
                    }
                }
            } else {
                forward_tailnet_or_edge(
                    edge_client,
                    shim,
                    tailnet,
                    &target_device_id,
                    &clamped,
                    is_notification,
                    &request_id,
                )
            }
        }
        Route::EdgeMcp => {
            if has_edge_auth(shim) {
                forward_edge_mcp(edge_client, shim, &clamped, is_notification, &request_id)
            } else {
                Ok(tool_error_envelope(
                    "edge_credential_unsupported",
                    "the enrolled device credential is unavailable; fleet-control calls must use the Edge path",
                ))
            }
        }
        Route::EdgeDevices => {
            if has_edge_auth(shim) {
                forward_edge_devices(edge_client, shim)
            } else {
                Ok(tool_error_envelope(
                    "edge_credential_unsupported",
                    "the enrolled device credential is unavailable; herdr_devices must use the Edge path",
                ))
            }
        }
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
                if let Some(fallback_allowed) = error.fallback_allowed {
                    map.insert("fallback_allowed".to_owned(), Value::Bool(fallback_allowed));
                }
                if !request_id.is_null() {
                    map.insert("request_id".to_owned(), request_id.clone());
                }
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

fn resolve_display_name_via_daemon_pool(
    request: &Value,
    shim: &ShimConfig,
    daemon_port: u16,
    bearer_token: &str,
) -> Option<Value> {
    let raw_name = request
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let canonical = crate::mcp::canonical_tool_name(raw_name);
    if canonical == "herdr_devices" {
        return None;
    }
    let args = call_arguments(request)?;
    if canonical == "herdr_call" {
        let inner_method = args.get("method").and_then(Value::as_str).unwrap_or("");
        if EDGE_FORWARD_PREFIXES
            .iter()
            .any(|prefix| inner_method.starts_with(prefix))
        {
            return None;
        }
    }
    let raw_device = args.get("device").and_then(Value::as_str)?.trim();
    if raw_device.is_empty()
        || raw_device == shim.device_id
        || normalize_device_id(raw_device).is_ok()
    {
        return None;
    }

    let inv = crate::cross_device_pool::DaemonCrossDeviceClient::fetch_devices(
        daemon_port,
        bearer_token,
        &shim.instance,
        &shim.device_id,
        false,
    )
    .ok()?;
    shim.daemon_pool_ready.set(Some(true));
    let resolved_id = crate::cross_device_pool::resolve_unique_online_device_from_inventory(
        &inv.inventory,
        raw_device,
    )
    .or_else(|| {
        if !inv.cached {
            return None;
        }
        let refreshed = crate::cross_device_pool::DaemonCrossDeviceClient::fetch_devices(
            daemon_port,
            bearer_token,
            &shim.instance,
            &shim.device_id,
            true,
        )
        .ok()?;
        crate::cross_device_pool::resolve_unique_online_device_from_inventory(
            &refreshed.inventory,
            raw_device,
        )
    })?;

    let mut out = request.clone();
    let arguments = out.pointer_mut("/params/arguments")?;
    match arguments {
        Value::Object(map) => {
            map.insert("device".to_owned(), Value::String(resolved_id));
        }
        Value::String(text) => {
            let mut map = serde_json::from_str::<Value>(text)
                .ok()?
                .as_object()?
                .clone();
            map.insert("device".to_owned(), Value::String(resolved_id));
            *text = Value::Object(map).to_string();
        }
        _ => return None,
    }
    Some(out)
}

#[derive(Debug)]
enum Route {
    Loopback,
    Tailnet { target_device_id: String },
    EdgeMcp,
    EdgeDevices,
    Reject(Value),
}

#[derive(Debug, PartialEq, Eq)]
enum CallTarget {
    Local,
    Remote(String),
    EdgeResolve,
}

#[derive(Debug, PartialEq, Eq)]
enum ExplicitDeviceTarget {
    None,
    Local,
    Remote(String),
    DisplayName,
}

const REF_SCAN_FIELDS: [&str; 8] = [
    "workspace",
    "workspace_id",
    "pane_id",
    "pane",
    "target",
    "split_from",
    "parent_target",
    "repair_of",
];

fn is_browser_auth_method(method: &str) -> bool {
    method.starts_with("herdr_mcp.browser_")
        || method.starts_with("browser_")
        || method.starts_with("herdr_mcp.page_assist.")
        || method.starts_with("page_assist.")
}

fn scan_herdr_ref_devices(arguments: &serde_json::Map<String, Value>) -> (Vec<String>, bool) {
    let mut levels: Vec<serde_json::Map<String, Value>> = vec![arguments.clone()];
    let parsed_params: Option<serde_json::Map<String, Value>> = match arguments.get("params") {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|value| value.as_object().cloned()),
        Some(Value::Object(map)) => Some(map.clone()),
        _ => None,
    };
    if let Some(ref params) = parsed_params {
        levels.push(params.clone());
    }
    if let Some(Value::Object(spawn)) = arguments.get("spawn") {
        levels.push(spawn.clone());
    }
    if let Some(ref params) = parsed_params
        && let Some(Value::Object(spawn)) = params.get("spawn")
    {
        levels.push(spawn.clone());
    }

    let mut devices = Vec::new();
    let mut saw_malformed = false;
    for obj in &levels {
        for key in REF_SCAN_FIELDS {
            let Some(text) = obj.get(key).and_then(Value::as_str) else {
                continue;
            };
            if !text.starts_with("herdr_ref_") {
                continue;
            }
            match decode_device_ref(text) {
                Some(payload) => {
                    if !devices.contains(&payload.device_id) {
                        devices.push(payload.device_id);
                    }
                }
                None => saw_malformed = true,
            }
        }
    }
    (devices, saw_malformed)
}

fn resolve_call_target(
    arguments: Option<&serde_json::Map<String, Value>>,
    local_device_id: &str,
) -> Result<CallTarget, Value> {
    let local_canonical = normalize_device_id(local_device_id).ok();
    let explicit = match arguments.and_then(|args| args.get("device")) {
        None | Some(Value::Null) => ExplicitDeviceTarget::None,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed == local_device_id {
                ExplicitDeviceTarget::Local
            } else if let Ok(canonical) = normalize_device_id(trimmed) {
                if canonical == local_device_id
                    || local_canonical.as_deref() == Some(canonical.as_str())
                {
                    ExplicitDeviceTarget::Local
                } else {
                    ExplicitDeviceTarget::Remote(canonical)
                }
            } else {
                // Non-canonical display name / alias: never guess locally (§4.1).
                ExplicitDeviceTarget::DisplayName
            }
        }
        Some(_) => {
            return Err(json!({
                "ok": false,
                "code": "invalid_params",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": "arguments.device must be a string",
            }));
        }
    };

    if explicit == ExplicitDeviceTarget::DisplayName {
        return Ok(CallTarget::EdgeResolve);
    }

    let (ref_devices, saw_malformed) = arguments
        .map(scan_herdr_ref_devices)
        .unwrap_or_else(|| (Vec::new(), false));
    if ref_devices.len() > 1 {
        return Ok(CallTarget::EdgeResolve);
    }
    if let Some(ref_device) = ref_devices.first() {
        let ref_is_local = ref_device == local_device_id
            || local_canonical.as_deref() == Some(ref_device.as_str());
        return Ok(match explicit {
            ExplicitDeviceTarget::None => {
                if saw_malformed {
                    if ref_is_local {
                        CallTarget::Local
                    } else {
                        CallTarget::EdgeResolve
                    }
                } else if ref_is_local {
                    CallTarget::Local
                } else {
                    CallTarget::Remote(ref_device.clone())
                }
            }
            ExplicitDeviceTarget::Local => {
                if ref_is_local {
                    CallTarget::Local
                } else {
                    CallTarget::EdgeResolve
                }
            }
            ExplicitDeviceTarget::Remote(target) => {
                if !saw_malformed && target == *ref_device {
                    CallTarget::Remote(target)
                } else {
                    CallTarget::EdgeResolve
                }
            }
            ExplicitDeviceTarget::DisplayName => CallTarget::EdgeResolve,
        });
    }

    Ok(match explicit {
        ExplicitDeviceTarget::None | ExplicitDeviceTarget::Local => CallTarget::Local,
        ExplicitDeviceTarget::Remote(target) => {
            if saw_malformed {
                CallTarget::EdgeResolve
            } else {
                CallTarget::Remote(target)
            }
        }
        ExplicitDeviceTarget::DisplayName => CallTarget::EdgeResolve,
    })
}

/// Response kinds: a verbatim upstream JSON-RPC document, or a tool result
/// payload the shim wraps into a `tools/call` response.
pub(crate) enum ResponseBody {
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

    // 1. Always-Edge fleet inventory (highest priority, decision 6).
    if name == "herdr_devices" {
        return Route::EdgeDevices;
    }

    // 2. Always-Edge fleet-control and Edge-local `herdr_call` methods
    //    (highest priority; these keep their own Edge `idempotency_key`
    //    contract and may carry foreign `device` selectors).
    if name == "herdr_call" {
        let inner_method = arguments
            .as_ref()
            .and_then(|args| args.get("method"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if EDGE_FORWARD_PREFIXES
            .iter()
            .any(|prefix| inner_method.starts_with(prefix))
        {
            return Route::EdgeMcp;
        }
    }

    // 3. Target device resolution (`arguments.device` + `herdr_ref_*`).
    let target = match resolve_call_target(arguments.as_ref(), &shim.device_id) {
        Ok(target) => target,
        Err(reject) => return Route::Reject(reject),
    };
    if target == CallTarget::EdgeResolve {
        return Route::EdgeMcp;
    }

    // 4. Cross-device browser / WebChat / Page-Assist private calls require
    //    trusted Edge context headers and never use the tailnet listener.
    if matches!(target, CallTarget::Remote(_)) && name == "herdr_call" {
        let inner_method = arguments
            .as_ref()
            .and_then(|args| args.get("method"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if is_browser_auth_method(inner_method) {
            return Route::EdgeMcp;
        }
    }

    // 5. Direct-path `herdr_call` durable ledger guards (applies to both local
    //    loopback and remote tailnet routes).
    if name == "herdr_call" {
        let args = arguments.as_ref();
        let inner_method = args
            .and_then(|a| a.get("method"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if args.is_some_and(|a| a.contains_key("idempotency_key")) {
            return Route::Reject(json!({
                "ok": false,
                "code": "direct_no_edge_replay_ledger",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": "herdr_call idempotency_key has no Edge replay ledger on the direct path; submit client_request_id instead",
            }));
        }
        let mutating = !inner_method.is_empty()
            && !crate::mcp::is_read_only_client_request_method(inner_method);
        if mutating && args.and_then(|a| a.get("client_request_id")).is_none() {
            return Route::Reject(json!({
                "ok": false,
                "code": "client_request_id_required",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": "mutating herdr_call on the direct path requires client_request_id for durable dedupe",
            }));
        }
    }

    match target {
        CallTarget::Local => {
            if let Some(dedupe_kind) = client_request_dispatch_tool_kind(name) {
                let loopback_dedupe_advertised = shim.loopback_fast_path
                    && shim
                        .advertised_dedupe_kinds
                        .iter()
                        .any(|kind| kind == dedupe_kind);
                if !loopback_dedupe_advertised {
                    return Route::EdgeMcp;
                }
                return match validate_direct_write_dedupe_key(name, arguments.as_ref()) {
                    Ok(()) => Route::Loopback,
                    Err(reject) => Route::Reject(reject),
                };
            }
            Route::Loopback
        }
        CallTarget::Remote(target_device_id) => Route::Tailnet { target_device_id },
        CallTarget::EdgeResolve => Route::EdgeMcp,
    }
}

/// Direct-path write calls (loopback and tailnet) require the caller's durable
/// dedupe key: `client_request_id` for `herdr_fs_write`/`edit`/`patch`, and
/// `idempotency_key` (or `client_request_id`, mutually exclusive) for
/// `herdr_prompt`. Missing or invalid keys are refused locally without I/O and
/// never silently fall back to Edge.
fn validate_direct_write_dedupe_key(
    name: &str,
    arguments: Option<&serde_json::Map<String, Value>>,
) -> Result<(), Value> {
    if name == "herdr_prompt" {
        let idem = arguments
            .and_then(|args| args.get("idempotency_key"))
            .filter(|value| !value.is_null());
        let crid = arguments
            .and_then(|args| args.get("client_request_id"))
            .filter(|value| !value.is_null());
        if idem.is_some() && crid.is_some() {
            return Err(json!({
                "ok": false,
                "code": "invalid_params",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": "client_request_id and idempotency_key are mutually exclusive; submit exactly one idempotency key",
            }));
        }
        if let Some(value) = idem {
            return match value.as_str() {
                Some(key) if !key.trim().is_empty() => Ok(()),
                Some(_) => Err(json!({
                    "ok": false,
                    "code": "idempotency_key_required",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "herdr_prompt on the direct path requires a non-empty idempotency_key for durable dedupe",
                })),
                None => Err(json!({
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
                Some(key) if !key.trim().is_empty() => Ok(()),
                Some(_) => Err(json!({
                    "ok": false,
                    "code": "client_request_id_required",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "herdr_prompt on the direct path requires a non-empty client_request_id or idempotency_key for durable dedupe",
                })),
                None => Err(json!({
                    "ok": false,
                    "code": "invalid_params",
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "message": "herdr_prompt client_request_id must be a string",
                })),
            };
        }
        return Err(json!({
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
            Some(key) if !key.trim().is_empty() => Ok(()),
            Some(_) => Err(json!({
                "ok": false,
                "code": "client_request_id_required",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": format!(
                    "{name} on the direct path requires a non-empty client_request_id for durable dedupe"
                ),
            })),
            None => Err(json!({
                "ok": false,
                "code": "invalid_params",
                "retryable": false,
                "delivery_state": "not_delivered",
                "message": format!("{name} client_request_id must be a string"),
            })),
        },
        None => Err(json!({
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

pub(crate) fn has_edge_auth(shim: &ShimConfig) -> bool {
    shim.edge_origin.is_some()
        && shim
            .device_auth
            .as_ref()
            .is_some_and(|auth| !auth.is_empty_or_whitespace())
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

pub(crate) fn forward_edge_mcp(
    client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    request: &Value,
    is_notification: bool,
    request_id: &Value,
) -> Result<ResponseBody, TransportError> {
    let origin = shim.edge_origin.as_deref().unwrap_or_default();
    let auth = shim.device_auth.as_ref().ok_or_else(|| {
        TransportError::not_delivered(false, "enrolled device credential is unavailable")
    })?;
    let body_bytes = serde_json::to_vec(request)
        .map_err(|error| TransportError::not_delivered(false, error.to_string()))?;
    let response = crate::device_auth::send_blocking_device_request(
        client,
        client
            .post(format!("{origin}/mcp"))
            .timeout(EDGE_TIMEOUT)
            .body(body_bytes),
        auth,
        crate::device_auth::DeviceHttpAuthRequest {
            workstation_id: Some(&shim.device_id),
            json_content_type: true,
        },
        MAX_RESPONSE_BYTES,
    )
    .map_err(TransportError::unknown)?;
    let status = response.status;
    if status.is_redirection() {
        return Err(TransportError::unknown(format!(
            "upstream returned forbidden redirect (HTTP {status})"
        )));
    }
    let parsed: Value = response.json().map_err(|_| {
        TransportError::unknown(format!("upstream returned a non-JSON body (HTTP {status})"))
    })?;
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
    verify_upstream_response(&parsed, is_notification, request_id)?;
    Ok(ResponseBody::JsonRpc(parsed))
}

pub(crate) enum PeerWriteGate {
    Allow,
    FallbackEdge,
    Reject(Value),
}

pub(crate) fn check_peer_write_dedupe_gate(
    request: &Value,
    advertised_dedupe_kinds: &[String],
) -> PeerWriteGate {
    let raw_name = request
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = crate::mcp::canonical_tool_name(raw_name);
    let Some(dedupe_kind) = client_request_dispatch_tool_kind(name) else {
        return PeerWriteGate::Allow;
    };
    if !advertised_dedupe_kinds
        .iter()
        .any(|kind| kind == dedupe_kind)
    {
        return PeerWriteGate::FallbackEdge;
    }
    let arguments = call_arguments(request);
    match validate_direct_write_dedupe_key(name, arguments.as_ref()) {
        Ok(()) => PeerWriteGate::Allow,
        Err(reject) => PeerWriteGate::Reject(reject),
    }
}

#[derive(Debug)]
pub(crate) struct PeerHandshake {
    pub(crate) pinned_instance: String,
    pub(crate) pinned_generation: String,
    pub(crate) advertised_dedupe_kinds: Vec<String>,
}

pub(crate) enum TailnetPostError {
    /// Failed before any request bytes were written (TCP connect refused/timeout).
    ConnectFailed,
    /// Strict `401 tailnet_token_expired` with `delivery_state: "not_delivered"`.
    TokenExpired,
    /// Strict F1 `409 runtime_identity_mismatch` with `delivery_state: "not_delivered"`.
    IdentityFenceMismatch,
    /// Strict pre-dispatch admission rejection with `delivery_state: "not_delivered"`.
    PreDispatchRejected,
    /// Post-send error — delivery state is unknown and Edge fallback is forbidden.
    PostSendUnknown(String),
}

fn forward_tailnet_or_edge(
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    tailnet: &mut TailnetRouter,
    target_device_id: &str,
    request: &Value,
    is_notification: bool,
    request_id: &Value,
) -> Result<ResponseBody, TransportError> {
    if !has_edge_auth(shim) {
        return Ok(tool_error_envelope(
            "edge_credential_unsupported",
            "the enrolled device credential is unavailable; cross-device calls require Edge authorization",
        ));
    }

    tailnet.last_route_evidence = None;
    let now = Instant::now();
    if tailnet.is_in_cooldown(target_device_id, now) {
        tailnet.last_route_evidence = Some(RemoteRouteEvidence::edge(true));
        return forward_edge_mcp(edge_client, shim, request, is_notification, request_id);
    }

    if ensure_peer_session(edge_client, shim, tailnet, target_device_id, now).is_err() {
        tailnet.mark_cooldown(target_device_id, Instant::now());
        tailnet.last_route_evidence = Some(RemoteRouteEvidence::edge(true));
        return forward_edge_mcp(edge_client, shim, request, is_notification, request_id);
    }

    let mut refreshed_token = false;
    let mut rehandshaked = false;

    loop {
        let write_gate = {
            let Some(peer) = tailnet.peers.get(target_device_id) else {
                tailnet.mark_cooldown(target_device_id, Instant::now());
                tailnet.last_route_evidence = Some(RemoteRouteEvidence::edge(true));
                return forward_edge_mcp(edge_client, shim, request, is_notification, request_id);
            };
            check_peer_write_dedupe_gate(request, &peer.advertised_dedupe_kinds)
        };
        match write_gate {
            PeerWriteGate::Allow => {}
            PeerWriteGate::FallbackEdge => {
                // Peer is healthy but does not advertise this write tool's
                // durable dedupe kind; fall back to Edge without cooldown.
                tailnet.last_route_evidence = Some(RemoteRouteEvidence::edge(true));
                return forward_edge_mcp(edge_client, shim, request, is_notification, request_id);
            }
            PeerWriteGate::Reject(payload) => return Ok(tool_error_value(&payload)),
        }

        let send_outcome = {
            let peer = tailnet
                .peers
                .get_mut(target_device_id)
                .expect("peer session present above");
            peer.rotate_client_if_aged(Instant::now());
            let headers = [
                ("host".to_owned(), peer.canonical_host.clone()),
                (
                    "authorization".to_owned(),
                    format!("Bearer {}", peer.token.token.as_str()),
                ),
                (
                    EXPECTED_INSTANCE_HEADER.to_owned(),
                    peer.pinned_instance.clone(),
                ),
                (
                    EXPECTED_RUNTIME_GENERATION_HEADER.to_owned(),
                    peer.pinned_generation.clone(),
                ),
            ];
            post_tailnet_json(
                &peer.client,
                &peer.dial_url,
                &headers,
                request,
                TAILNET_REQUEST_TIMEOUT,
            )
        };

        match send_outcome {
            Ok(parsed) => {
                if let Err(err) = verify_upstream_response(&parsed, is_notification, request_id) {
                    return Err(TransportError::unknown(format!(
                        "{}; query herdr_mcp.request.status to check outcome",
                        err.message
                    )));
                }
                let (peer_instance, peer_generation) = tailnet
                    .peers
                    .get(target_device_id)
                    .map(|peer| {
                        (
                            Some(peer.pinned_instance.clone()),
                            Some(peer.pinned_generation.clone()),
                        )
                    })
                    .unwrap_or((None, None));
                tailnet.last_route_evidence = Some(RemoteRouteEvidence {
                    transport: RemoteTransportRoute::TailnetDirect,
                    fallback_from_tailnet: false,
                    peer_instance,
                    peer_runtime_generation: peer_generation,
                });
                return Ok(ResponseBody::JsonRpc(parsed));
            }
            Err(TailnetPostError::TokenExpired) if !refreshed_token => {
                refreshed_token = true;
                if refresh_peer_token_and_maybe_handshake(
                    edge_client,
                    shim,
                    tailnet,
                    target_device_id,
                )
                .is_err()
                {
                    tailnet.mark_cooldown(target_device_id, Instant::now());
                    tailnet.last_route_evidence = Some(RemoteRouteEvidence::edge(true));
                    return forward_edge_mcp(
                        edge_client,
                        shim,
                        request,
                        is_notification,
                        request_id,
                    );
                }
            }
            Err(TailnetPostError::IdentityFenceMismatch) if !rehandshaked => {
                rehandshaked = true;
                if rehandshake_existing_peer(shim, tailnet, target_device_id).is_err() {
                    tailnet.mark_cooldown(target_device_id, Instant::now());
                    tailnet.last_route_evidence = Some(RemoteRouteEvidence::edge(true));
                    return forward_edge_mcp(
                        edge_client,
                        shim,
                        request,
                        is_notification,
                        request_id,
                    );
                }
            }
            Err(
                TailnetPostError::ConnectFailed
                | TailnetPostError::TokenExpired
                | TailnetPostError::IdentityFenceMismatch
                | TailnetPostError::PreDispatchRejected,
            ) => {
                tailnet.mark_cooldown(target_device_id, Instant::now());
                tailnet.last_route_evidence = Some(RemoteRouteEvidence::edge(true));
                return forward_edge_mcp(edge_client, shim, request, is_notification, request_id);
            }
            Err(TailnetPostError::PostSendUnknown(message)) => {
                return Err(TransportError::unknown(format!(
                    "{message}; query herdr_mcp.request.status to check outcome"
                )));
            }
        }
    }
}

fn ensure_peer_session(
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    tailnet: &mut TailnetRouter,
    target_device_id: &str,
    now: Instant,
) -> Result<(), String> {
    let wall_ms = current_wall_ms();
    if let Some(existing) = tailnet.peers.get(target_device_id)
        && !existing.token.is_expired(now, wall_ms)
    {
        let needs_renewal = existing.token.needs_proactive_renewal(now);
        // Verify local Tailscale is still running (cached for 15s).
        if tailnet.local_tailnet_status(now, false).is_none() {
            tailnet.peers.remove(target_device_id);
            return Err("local Tailscale LocalAPI is not running".to_owned());
        }
        if needs_renewal {
            // Silent proactive renewal (<50% TTL left). If renewal fails
            // transiently while the current token is still valid, keep the
            // current session until expiry or explicit 401.
            let _ = refresh_peer_token_and_maybe_handshake(
                edge_client,
                shim,
                tailnet,
                target_device_id,
            );
        }
        return Ok(());
    }

    establish_peer_session(edge_client, shim, tailnet, target_device_id, now)
}

fn establish_peer_session(
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    tailnet: &mut TailnetRouter,
    target_device_id: &str,
    now: Instant,
) -> Result<(), String> {
    let local_status = tailnet
        .local_tailnet_status(now, true)
        .ok_or_else(|| "local Tailscale LocalAPI is unavailable or not running".to_owned())?;
    let issued = issue_direct_token(edge_client, shim, target_device_id, &local_status)?;
    let canonical_host = format!("{}:{}", issued.endpoint_ip, issued.endpoint_port);
    let dial_url = tailnet.resolve_dial_url(&canonical_host);
    let client = build_tailnet_client()?;
    let pool_created_at = Instant::now();
    let handshake = verify_peer_handshake(
        &client,
        &dial_url,
        &canonical_host,
        issued.token.as_str(),
        shim,
        target_device_id,
    )?;
    tailnet.peers.insert(
        target_device_id.to_owned(),
        PeerSession {
            endpoint_ip: issued.endpoint_ip,
            endpoint_port: issued.endpoint_port,
            canonical_host,
            dial_url,
            client,
            pool_created_at,
            token: issued,
            pinned_instance: handshake.pinned_instance,
            pinned_generation: handshake.pinned_generation,
            advertised_dedupe_kinds: handshake.advertised_dedupe_kinds,
        },
    );
    Ok(())
}

fn refresh_peer_token_and_maybe_handshake(
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    tailnet: &mut TailnetRouter,
    target_device_id: &str,
) -> Result<(), String> {
    let now = Instant::now();
    let local_status = tailnet
        .local_tailnet_status(now, true)
        .ok_or_else(|| "local Tailscale LocalAPI is unavailable or not running".to_owned())?;
    let issued = issue_direct_token(edge_client, shim, target_device_id, &local_status)?;
    let same_endpoint = tailnet.peers.get(target_device_id).is_some_and(|peer| {
        peer.endpoint_ip == issued.endpoint_ip && peer.endpoint_port == issued.endpoint_port
    });
    if same_endpoint && let Some(peer) = tailnet.peers.get_mut(target_device_id) {
        peer.token = issued;
        return Ok(());
    }
    let canonical_host = format!("{}:{}", issued.endpoint_ip, issued.endpoint_port);
    let dial_url = tailnet.resolve_dial_url(&canonical_host);
    let client = build_tailnet_client()?;
    let pool_created_at = Instant::now();
    let handshake = verify_peer_handshake(
        &client,
        &dial_url,
        &canonical_host,
        issued.token.as_str(),
        shim,
        target_device_id,
    )?;
    tailnet.peers.insert(
        target_device_id.to_owned(),
        PeerSession {
            endpoint_ip: issued.endpoint_ip,
            endpoint_port: issued.endpoint_port,
            canonical_host,
            dial_url,
            client,
            pool_created_at,
            token: issued,
            pinned_instance: handshake.pinned_instance,
            pinned_generation: handshake.pinned_generation,
            advertised_dedupe_kinds: handshake.advertised_dedupe_kinds,
        },
    );
    Ok(())
}

fn rehandshake_existing_peer(
    shim: &ShimConfig,
    tailnet: &mut TailnetRouter,
    target_device_id: &str,
) -> Result<(), String> {
    let peer = tailnet
        .peers
        .get_mut(target_device_id)
        .ok_or_else(|| "missing peer session for re-handshake".to_owned())?;
    peer.rotate_client_if_aged(Instant::now());
    let handshake = verify_peer_handshake(
        &peer.client,
        &peer.dial_url,
        &peer.canonical_host,
        peer.token.token.as_str(),
        shim,
        target_device_id,
    )?;
    peer.pinned_instance = handshake.pinned_instance;
    peer.pinned_generation = handshake.pinned_generation;
    peer.advertised_dedupe_kinds = handshake.advertised_dedupe_kinds;
    Ok(())
}

pub(crate) fn issue_direct_token(
    edge_client: &reqwest::blocking::Client,
    shim: &ShimConfig,
    target_device_id: &str,
    local_status: &TailnetStatus,
) -> Result<IssuedDirectToken, String> {
    let origin = shim
        .edge_origin
        .as_deref()
        .ok_or_else(|| "edge_origin is not configured".to_owned())?;
    let auth = shim
        .device_auth
        .as_ref()
        .ok_or_else(|| "enrolled device credential is unavailable".to_owned())?;
    let body_bytes = serde_json::to_vec(&json!({
        "target_device_id": target_device_id,
        "caller_tailnet_node_id": local_status.self_node_stable_id,
        "caller_tailnet_user_id": local_status.self_user_id,
    }))
    .map_err(|err| format!("cannot encode direct-tokens/issue request: {err}"))?;
    let response = crate::device_auth::send_blocking_device_request(
        edge_client,
        edge_client
            .post(format!("{origin}/devices/direct-tokens/issue"))
            .timeout(EDGE_DIRECT_TOKEN_ISSUE_TIMEOUT)
            .body(body_bytes),
        auth,
        crate::device_auth::DeviceHttpAuthRequest {
            workstation_id: Some(&shim.device_id),
            json_content_type: true,
        },
        MAX_RESPONSE_BYTES,
    )
    .map_err(|err| format!("edge direct-tokens/issue request failed: {err}"))?;
    let status = response.status;
    if status != StatusCode::OK {
        return Err(format!("edge direct-tokens/issue returned HTTP {status}"));
    }
    let payload: Value = response
        .json()
        .map_err(|_| "edge direct-tokens/issue returned non-JSON body".to_owned())?;
    if payload.get("ok") != Some(&Value::Bool(true)) {
        return Err("edge direct-tokens/issue returned ok!=true".to_owned());
    }
    let Some(raw_token) = payload.get("token").and_then(Value::as_str) else {
        return Err("edge direct-tokens/issue missing token".to_owned());
    };
    if !raw_token.starts_with("dt1.")
        || raw_token.len() < 16
        || raw_token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("edge direct-tokens/issue returned malformed direct token".to_owned());
    }
    let Some(resp_target) = payload.get("target_device_id").and_then(Value::as_str) else {
        return Err("edge direct-tokens/issue missing target_device_id".to_owned());
    };
    if resp_target != target_device_id {
        return Err("edge direct-tokens/issue target_device_id mismatch".to_owned());
    }
    let Some(iat_ms) = payload.get("iat_ms").and_then(Value::as_u64) else {
        return Err("edge direct-tokens/issue missing iat_ms".to_owned());
    };
    let Some(exp_ms) = payload.get("exp_ms").and_then(Value::as_u64) else {
        return Err("edge direct-tokens/issue missing exp_ms".to_owned());
    };
    if exp_ms <= iat_ms {
        return Err("edge direct-tokens/issue returned non-positive TTL".to_owned());
    }
    let Some(endpoint_obj) = payload
        .get("target_tailnet_endpoint")
        .and_then(Value::as_object)
    else {
        return Err("edge direct-tokens/issue missing target_tailnet_endpoint".to_owned());
    };
    let Some(raw_ip) = endpoint_obj.get("ip").and_then(Value::as_str) else {
        return Err("edge direct-tokens/issue missing target_tailnet_endpoint.ip".to_owned());
    };
    let Some(endpoint_ip) = parse_tailnet_ipv4(raw_ip) else {
        return Err(format!(
            "edge direct-tokens/issue returned non-tailnet endpoint IP '{raw_ip}'"
        ));
    };
    let Some(raw_port) = endpoint_obj.get("port").and_then(Value::as_u64) else {
        return Err("edge direct-tokens/issue missing target_tailnet_endpoint.port".to_owned());
    };
    let endpoint_port = u16::try_from(raw_port)
        .ok()
        .filter(|&port| port > 0)
        .ok_or_else(|| "edge direct-tokens/issue returned invalid port".to_owned())?;
    let bounded_ttl_ms = exp_ms.saturating_sub(iat_ms).min(MAX_DIRECT_TOKEN_TTL_MS);
    Ok(IssuedDirectToken {
        token: RedactedDirectToken(raw_token.to_owned()),
        exp_ms,
        issued_at: Instant::now(),
        ttl: Duration::from_millis(bounded_ttl_ms),
        endpoint_ip,
        endpoint_port,
    })
}

pub(crate) fn verify_peer_handshake(
    client: &reqwest::blocking::Client,
    dial_url: &str,
    canonical_host: &str,
    direct_token: &str,
    shim: &ShimConfig,
    target_device_id: &str,
) -> Result<PeerHandshake, String> {
    let discover_id = json!("mcp-stdio-tailnet-discover");
    let headers = [
        ("host".to_owned(), canonical_host.to_owned()),
        ("authorization".to_owned(), format!("Bearer {direct_token}")),
    ];
    let body = post_tailnet_json(
        client,
        dial_url,
        &headers,
        &json!({
            "jsonrpc": "2.0",
            "id": discover_id,
            "method": "server/discover",
            "params": {}
        }),
        TAILNET_DISCOVER_TIMEOUT,
    )
    .map_err(|_| "tailnet peer server/discover request failed".to_owned())?;
    verify_upstream_response(&body, false, &discover_id).map_err(|err| err.message)?;
    let Some(result) = body.get("result").filter(|v| v.is_object()) else {
        return Err("tailnet peer server/discover did not return a result object".to_owned());
    };
    let meta = result.get("_meta").unwrap_or(&Value::Null);
    let fence_supported = meta
        .get("herdr_capabilities")
        .and_then(Value::as_array)
        .is_some_and(|caps| {
            caps.iter()
                .any(|cap| cap.as_str() == Some(RUNTIME_IDENTITY_FENCE_CAPABILITY))
        });
    if !fence_supported {
        return Err(format!(
            "tailnet peer does not advertise {RUNTIME_IDENTITY_FENCE_CAPABILITY}"
        ));
    }
    let advertised_device = meta.get("herdr_device_id").and_then(Value::as_str);
    if advertised_device != Some(target_device_id) {
        return Err("tailnet peer herdr_device_id mismatch".to_owned());
    }
    let epoch_ok =
        meta.get("herdr_contract_epoch").and_then(Value::as_u64) == Some(shim.contract_epoch);
    let hash_ok = meta.get("herdr_contract_hash").and_then(Value::as_str)
        == Some(shim.contract_hash.as_str());
    if !epoch_ok || !hash_ok {
        return Err("tailnet peer contract epoch or hash mismatch".to_owned());
    }
    let Some(pinned_instance) = meta
        .get("herdr_instance")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err("tailnet peer did not advertise a non-empty herdr_instance".to_owned());
    };
    let Some(pinned_generation) = meta
        .get("herdr_runtime_generation")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Err(
            "tailnet peer did not advertise a non-empty herdr_runtime_generation".to_owned(),
        );
    };
    let advertised_dedupe_kinds = dedupe_kinds_from_discover(result);
    Ok(PeerHandshake {
        pinned_instance: pinned_instance.to_owned(),
        pinned_generation: pinned_generation.to_owned(),
        advertised_dedupe_kinds,
    })
}

/// Bounded JSON POST to a direct tailnet peer.
///
/// Only TCP connect failures (`is_connect`/`is_builder`) and strict, verified
/// pre-dispatch admission/fence rejections carrying `delivery_state:
/// "not_delivered"` classify as pre-send fallback-eligible errors. Every other
/// error (post-connect disconnects/timeouts, 3xx redirects, unexpected 4xx/5xx,
/// non-JSON or oversized bodies) returns [`TailnetPostError::PostSendUnknown`].
pub(crate) fn post_tailnet_json(
    client: &reqwest::blocking::Client,
    url: &str,
    headers: &[(String, String)],
    body: &Value,
    timeout: Duration,
) -> Result<Value, TailnetPostError> {
    let deadline = Instant::now() + timeout;
    let header_map = single_value_headers(headers).map_err(|_| TailnetPostError::ConnectFailed)?;
    let response = client
        .post(url)
        .timeout(timeout)
        .json(body)
        .headers(header_map)
        .send()
        .map_err(|error| {
            if error.is_connect() || error.is_builder() {
                TailnetPostError::ConnectFailed
            } else if error.is_timeout() {
                TailnetPostError::PostSendUnknown(format!(
                    "tailnet peer request timed out after send: {error}"
                ))
            } else {
                TailnetPostError::PostSendUnknown(format!(
                    "tailnet peer request failed after send: {error}"
                ))
            }
        })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(TailnetPostError::PostSendUnknown(format!(
            "tailnet peer returned forbidden redirect (HTTP {status})"
        )));
    }
    let body_bytes = read_capped(response, deadline)
        .map_err(|err| TailnetPostError::PostSendUnknown(err.message))?;
    let parsed: Value = serde_json::from_slice(&body_bytes).map_err(|_| {
        TailnetPostError::PostSendUnknown(format!(
            "tailnet peer returned a non-JSON body (HTTP {status})"
        ))
    })?;
    if status.is_success() {
        return Ok(parsed);
    }
    if let Some(pre_dispatch) = classify_tailnet_pre_dispatch_rejection(status, &parsed) {
        return Err(pre_dispatch);
    }
    if status.is_server_error() {
        return Err(TailnetPostError::PostSendUnknown(format!(
            "tailnet peer returned server error (HTTP {status}); delivery state is unknown"
        )));
    }
    Err(TailnetPostError::PostSendUnknown(format!(
        "tailnet peer returned HTTP {status}; delivery state is unknown"
    )))
}

/// Strictly match pre-dispatch rejections emitted by `mcp_http/tailnet.rs`
/// (`write_tailnet_preflight_error` and `tailnet_error_response`). Anything
/// looser or carrying a different status/code shape is treated as
/// `delivery_state="unknown"` so post-send failures can never replay to Edge.
fn classify_tailnet_pre_dispatch_rejection(
    status: StatusCode,
    body: &Value,
) -> Option<TailnetPostError> {
    if is_tailnet_preflight_rejection(status, body) {
        return Some(TailnetPostError::PreDispatchRejected);
    }
    let obj = body.as_object()?;
    let error = obj.get("error").and_then(Value::as_object)?;
    let data = error.get("data").and_then(Value::as_object)?;
    if obj.len() != 3
        || error.len() != 3
        || data.len() != 3
        || obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || obj.get("id") != Some(&Value::Null)
        || !error.get("message").is_some_and(Value::is_string)
        || data.get("delivery_state").and_then(Value::as_str) != Some("not_delivered")
        || data.get("retryable") != Some(&Value::Bool(false))
    {
        return None;
    }
    let rpc_code = error.get("code").and_then(Value::as_i64)?;
    let code = data.get("code").and_then(Value::as_str)?;

    match (status, rpc_code, code) {
        (StatusCode::UNAUTHORIZED, -32001, "tailnet_token_expired") => {
            Some(TailnetPostError::TokenExpired)
        }
        (StatusCode::CONFLICT, -32002, "runtime_identity_mismatch") => {
            Some(TailnetPostError::IdentityFenceMismatch)
        }
        (StatusCode::UNAUTHORIZED, -32001, "tailnet_auth_failed")
        | (
            StatusCode::FORBIDDEN,
            -32001,
            "tailnet_identity_mismatch"
            | "tailnet_token_revoked"
            | "device_revoked"
            | "tailnet_host_mismatch"
            | "tailnet_origin_forbidden",
        )
        | (StatusCode::CONFLICT, -32002, "tailnet_core_backend_unsupported")
        | (
            StatusCode::SERVICE_UNAVAILABLE,
            -32001,
            "tailnet_revocation_sync_unavailable" | "tailnet_whois_unavailable",
        )
        | (StatusCode::SERVICE_UNAVAILABLE, -32003, "tailnet_overloaded") => {
            Some(TailnetPostError::PreDispatchRejected)
        }
        _ => None,
    }
}

/// Exact shape emitted by `mcp_http/tailnet.rs::write_tailnet_preflight_error`
/// before reading HTTP body bytes when WhoIs lookup fails or rejects the peer.
fn is_tailnet_preflight_rejection(status: StatusCode, body: &Value) -> bool {
    let Some(obj) = body.as_object() else {
        return false;
    };
    if obj.len() != 5
        || obj.get("ok") != Some(&Value::Bool(false))
        || !obj.get("message").is_some_and(Value::is_string)
        || obj.get("delivery_state").and_then(Value::as_str) != Some("not_delivered")
        || obj.get("retryable") != Some(&Value::Bool(false))
    {
        return false;
    }
    matches!(
        (status, obj.get("code").and_then(Value::as_str)),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("tailnet_whois_unavailable")
        ) | (StatusCode::FORBIDDEN, Some("tailnet_identity_mismatch"))
    )
}

pub(crate) fn verify_upstream_response(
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
pub(crate) fn forward_edge_devices(
    client: &reqwest::blocking::Client,
    shim: &ShimConfig,
) -> Result<ResponseBody, TransportError> {
    let origin = shim.edge_origin.as_deref().unwrap_or_default();
    let auth = shim.device_auth.as_ref().ok_or_else(|| {
        TransportError::not_delivered(false, "enrolled device credential is unavailable")
    })?;
    let response = crate::device_auth::send_blocking_device_request(
        client,
        client
            .get(format!("{origin}/devices"))
            .timeout(EDGE_TIMEOUT),
        auth,
        crate::device_auth::DeviceHttpAuthRequest {
            workstation_id: Some(&shim.device_id),
            json_content_type: false,
        },
        MAX_RESPONSE_BYTES,
    )
    .map_err(TransportError::unknown)?;
    let status = response.status;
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
    let payload: Value = response
        .json()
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

// ---------------------------------------------------------------------------
// H1-5: Cross-device read-only client facade for `hm`
//
// Reuses the enrolled source identity (`worker::stored_bootstrap_credential`,
// `contract::identity`), Edge device inventory (`forward_edge_devices`), and
// direct-tailnet / authorized-Edge routing (`TailnetRouter`,
// `forward_tailnet_or_edge`, `forward_edge_mcp`) without duplicating transport,
// handshake, token issuance, or delivery-safety logic.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteTransportRoute {
    TailnetDirect,
    Edge,
}

impl RemoteTransportRoute {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::TailnetDirect => "tailnet_direct",
            Self::Edge => "edge",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteRouteEvidence {
    pub(crate) transport: RemoteTransportRoute,
    pub(crate) fallback_from_tailnet: bool,
    pub(crate) peer_instance: Option<String>,
    pub(crate) peer_runtime_generation: Option<String>,
}

impl RemoteRouteEvidence {
    fn edge(fallback_from_tailnet: bool) -> Self {
        Self {
            transport: RemoteTransportRoute::Edge,
            fallback_from_tailnet,
            peer_instance: None,
            peer_runtime_generation: None,
        }
    }
}

/// Enrolled source-device identity and Edge transport settings used by `hm`
/// cross-device read-only operations. Secrets live in memory only and are
/// redacted in `Debug` output.
#[derive(Clone)]
pub(crate) struct CrossDeviceClientConfig {
    pub(crate) source_device_id: String,
    pub(crate) source_instance: String,
    pub(crate) edge_origin: String,
    device_auth: crate::device_auth::DeviceAuthMaterial,
    pub(crate) contract_epoch: u64,
    pub(crate) contract_hash: String,
}

impl std::fmt::Debug for CrossDeviceClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrossDeviceClientConfig")
            .field("source_device_id", &self.source_device_id)
            .field("source_instance", &self.source_instance)
            .field("edge_origin", &self.edge_origin)
            .field("device_auth", &self.device_auth)
            .field("contract_epoch", &self.contract_epoch)
            .field("contract_hash", &self.contract_hash)
            .finish()
    }
}

impl CrossDeviceClientConfig {
    /// Load enrolled source identity from existing `RuntimePaths` + `Config` +
    /// `worker::stored_bootstrap_credential` + `contract::identity`.
    pub(crate) fn from_paths_and_config(paths: &RuntimePaths, config: &Config) -> Option<Self> {
        let raw_device_id = config.edge_device_id.as_deref()?;
        let source_device_id = normalize_device_id(raw_device_id).ok()?;
        let edge_origin = config
            .edge_public_origin
            .as_deref()
            .map(|origin| origin.trim().trim_end_matches('/').to_owned())
            .filter(|origin| !origin.is_empty())?;
        let credential =
            crate::worker::stored_bootstrap_credential(paths, &edge_origin, &source_device_id)
                .ok()?;
        if credential.auth.is_empty_or_whitespace() {
            return None;
        }
        let identity = crate::contract::identity().ok()?;
        Some(Self {
            source_device_id,
            source_instance: paths.instance.name().unwrap_or("default").to_owned(),
            edge_origin,
            device_auth: credential.auth,
            contract_epoch: u64::from(identity.epoch),
            contract_hash: identity.hash,
        })
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn for_test(
        source_device_id: String,
        source_instance: String,
        edge_origin: String,
        device_secret: String,
        contract_epoch: u64,
        contract_hash: String,
    ) -> Self {
        Self {
            source_device_id,
            source_instance,
            edge_origin: edge_origin.trim_end_matches('/').to_owned(),
            device_auth: crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(
                device_secret,
            ),
            contract_epoch,
            contract_hash,
        }
    }

    pub(crate) fn update_auth(&mut self, auth: crate::device_auth::DeviceAuthMaterial) {
        self.device_auth = auth;
    }

    pub(crate) fn from_parts(
        source_device_id: String,
        source_instance: String,
        edge_origin: String,
        device_auth: crate::device_auth::DeviceAuthMaterial,
        contract_epoch: u64,
        contract_hash: String,
    ) -> Self {
        Self {
            source_device_id,
            source_instance,
            edge_origin: edge_origin.trim_end_matches('/').to_owned(),
            device_auth,
            contract_epoch,
            contract_hash,
        }
    }

    pub(crate) fn to_shim_config(&self) -> ShimConfig {
        ShimConfig {
            endpoint: String::new(),
            device_id: self.source_device_id.clone(),
            instance: self.source_instance.clone(),
            expected_runtime_generation: None,
            edge_origin: Some(self.edge_origin.clone()),
            device_auth: Some(self.device_auth.clone()),
            contract_epoch: self.contract_epoch,
            contract_hash: self.contract_hash.clone(),
            loopback_fast_path: false,
            advertised_dedupe_kinds: Vec::new(),
            daemon_pool_port: None,
            daemon_pool_token: None,
            daemon_pool_ready: std::cell::Cell::new(None),
        }
    }
}

pub(crate) struct CrossDeviceTailnetRouter(TailnetRouter);

impl std::fmt::Debug for CrossDeviceTailnetRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrossDeviceTailnetRouter")
            .field("peers", &self.0.peers.len())
            .field("cooldowns", &self.0.cooldowns.len())
            .finish()
    }
}

impl CrossDeviceTailnetRouter {
    pub(crate) fn new_production() -> Self {
        Self(TailnetRouter::new_production())
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn new_for_test(
        status_provider: Box<dyn TailnetStatusProvider>,
        test_endpoint_rewrites: HashMap<String, String>,
    ) -> Self {
        Self(TailnetRouter::new_for_test(
            status_provider,
            test_endpoint_rewrites,
        ))
    }

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn new_unavailable_for_test() -> Self {
        Self(TailnetRouter::new_unavailable_for_test())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteCallOutcome {
    pub(crate) response: Value,
    pub(crate) route: RemoteRouteEvidence,
}

#[derive(Debug, Clone)]
pub(crate) struct RemoteTransportFailure {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) delivery_state: &'static str,
    pub(crate) retryable: bool,
}

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Clone)]
pub(crate) struct DirectAttachEndpoint {
    pub(crate) dial_addr: String,
    pub(crate) canonical_host: String,
    direct_token: String,
}

impl std::fmt::Debug for DirectAttachEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectAttachEndpoint")
            .field("dial_addr", &self.dial_addr)
            .field("canonical_host", &self.canonical_host)
            .field("direct_token", &"[REDACTED]")
            .finish()
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
impl DirectAttachEndpoint {
    pub(crate) fn from_parts(
        dial_addr: String,
        canonical_host: String,
        direct_token: String,
    ) -> Self {
        Self {
            dial_addr,
            canonical_host,
            direct_token,
        }
    }

    pub(crate) fn direct_token(&self) -> &str {
        &self.direct_token
    }
}

/// Acquire a verified tailnet direct token (`dt1.*`) and dial endpoint for a
/// cross-device `hm attach` observer stream. Never falls back to Edge Relay:
/// when local Tailscale or target direct-token issuance is unavailable, fails
/// closed with `runtime_capability_unsupported` (Edge attach is deferred to H1-A6).
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn acquire_direct_attach_endpoint(
    cfg: &CrossDeviceClientConfig,
    tailnet: &mut CrossDeviceTailnetRouter,
    target_device_id: &str,
) -> Result<DirectAttachEndpoint, RemoteTransportFailure> {
    let fail = |code: &'static str, message: String| RemoteTransportFailure {
        code,
        message,
        delivery_state: "not_delivered",
        retryable: false,
    };
    let shim = cfg.to_shim_config();
    if !has_edge_auth(&shim) {
        return Err(fail(
            "edge_credential_unsupported",
            "enrolled device credential is unavailable; cross-device attach requires Edge authorization".into(),
        ));
    }
    let Some(local_status) = tailnet.0.local_tailnet_status(Instant::now(), true) else {
        return Err(fail(
            "runtime_capability_unsupported",
            "local Tailscale direct route is unavailable and Edge attach is not yet supported (H1-A6); no fallback was attempted".into(),
        ));
    };
    let edge_client = build_edge_client().map_err(|m| fail("transport_error", m))?;
    let issued = issue_direct_token(&edge_client, &shim, target_device_id, &local_status)
            .map_err(|reason| {
                fail(
                    "runtime_capability_unsupported",
                    format!(
                        "tailnet direct attach route to '{target_device_id}' is unavailable ({reason}); Edge attach is not yet supported (H1-A6) and no fallback was attempted"
                    ),
                )
            })?;
    let canonical_host = format!("{}:{}", issued.endpoint_ip, issued.endpoint_port);
    let dial_addr = tailnet.0.resolve_dial_host(&canonical_host);
    Ok(DirectAttachEndpoint {
        dial_addr,
        canonical_host,
        direct_token: issued.token.as_str().to_owned(),
    })
}

/// Fetch enrolled herdr-mcp device inventory from Edge `GET /devices` by
/// reusing `build_edge_client`, `edge_headers`, and `forward_edge_devices`.
pub(crate) fn fetch_cross_device_inventory(
    cfg: &CrossDeviceClientConfig,
) -> Result<Value, RemoteTransportFailure> {
    let shim = cfg.to_shim_config();
    if !has_edge_auth(&shim) {
        return Err(RemoteTransportFailure {
            code: "edge_credential_unsupported",
            message: "enrolled device credential is unavailable; cross-device reads require Edge authorization".to_owned(),
            delivery_state: "not_delivered",
            retryable: false,
        });
    }
    let client = build_edge_client().map_err(|message| RemoteTransportFailure {
        code: "transport_error",
        message,
        delivery_state: "not_delivered",
        retryable: false,
    })?;
    match forward_edge_devices(&client, &shim) {
        Ok(ResponseBody::ToolResult(result)) => {
            let Some(text) = result.pointer("/content/0/text").and_then(Value::as_str) else {
                return Err(RemoteTransportFailure {
                    code: "invalid_runtime_response",
                    message: "Edge /devices inventory wrapper missing text payload".to_owned(),
                    delivery_state: "unknown",
                    retryable: false,
                });
            };
            serde_json::from_str::<Value>(text).map_err(|_| RemoteTransportFailure {
                code: "invalid_runtime_response",
                message: "Edge /devices inventory payload is not valid JSON".to_owned(),
                delivery_state: "unknown",
                retryable: false,
            })
        }
        Ok(ResponseBody::JsonRpc(value)) => Ok(value),
        Err(err) => Err(RemoteTransportFailure {
            code: if err.delivery_state == DeliveryState::Unknown {
                "device_inventory_unavailable"
            } else {
                "transport_error"
            },
            message: err.message,
            delivery_state: err.delivery_state.as_str(),
            retryable: err.retryable,
        }),
    }
}

/// Send one read-only JSON-RPC MCP request to `target_device_id` via verified
/// tailnet direct first, falling back to authorized Edge `/mcp` only on
/// pre-send failures — reusing `build_edge_client` and `forward_tailnet_or_edge`.
pub(crate) fn call_cross_device_readonly_rpc(
    cfg: &CrossDeviceClientConfig,
    tailnet: &mut CrossDeviceTailnetRouter,
    target_device_id: &str,
    request: &Value,
    request_id: &Value,
) -> Result<RemoteCallOutcome, RemoteTransportFailure> {
    call_cross_device_rpc(cfg, tailnet, target_device_id, request, request_id)
}

/// Send one JSON-RPC MCP request (read or `client_request_id`-keyed write) to
/// `target_device_id` via verified tailnet direct first, falling back to
/// authorized Edge `/mcp` only on pre-send failures — reusing
/// `build_edge_client` and `forward_tailnet_or_edge`.
pub(crate) fn call_cross_device_rpc(
    cfg: &CrossDeviceClientConfig,
    tailnet: &mut CrossDeviceTailnetRouter,
    target_device_id: &str,
    request: &Value,
    request_id: &Value,
) -> Result<RemoteCallOutcome, RemoteTransportFailure> {
    let shim = cfg.to_shim_config();
    let client = build_edge_client().map_err(|message| RemoteTransportFailure {
        code: "transport_error",
        message,
        delivery_state: "not_delivered",
        retryable: false,
    })?;
    match forward_tailnet_or_edge(
        &client,
        &shim,
        &mut tailnet.0,
        target_device_id,
        request,
        false,
        request_id,
    ) {
        Ok(ResponseBody::JsonRpc(response)) => {
            let route = tailnet
                .0
                .last_route_evidence
                .clone()
                .unwrap_or_else(|| RemoteRouteEvidence::edge(false));
            Ok(RemoteCallOutcome { response, route })
        }
        Ok(ResponseBody::ToolResult(result)) => {
            let parsed = result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            let code = match parsed
                .as_ref()
                .and_then(|v| v.get("code"))
                .and_then(Value::as_str)
            {
                Some("edge_credential_unsupported") => "edge_credential_unsupported",
                _ => "transport_error",
            };
            let message = parsed
                .as_ref()
                .and_then(|v| v.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("cross-device transport refused the request")
                .to_owned();
            Err(RemoteTransportFailure {
                code,
                message,
                delivery_state: "not_delivered",
                retryable: false,
            })
        }
        Err(err) => Err(RemoteTransportFailure {
            code: if err.delivery_state == DeliveryState::Unknown {
                "delivery_unknown"
            } else {
                "transport_error"
            },
            message: err.message,
            delivery_state: err.delivery_state.as_str(),
            retryable: err.retryable,
        }),
    }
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
            device_auth: None,
            contract_epoch: 6,
            contract_hash: "hash-abc".to_owned(),
            loopback_fast_path: true,
            advertised_dedupe_kinds: Vec::new(),
            daemon_pool_port: None,
            daemon_pool_token: None,
            daemon_pool_ready: std::cell::Cell::new(None),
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
    fn foreign_and_non_string_device_selectors_and_tailnet_classification() {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        const REMOTE_ULID: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVRZ";
        const LOCAL_ULID: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";

        let mut ulid_shim = test_shim("http://127.0.0.1:1/mcp".to_owned());
        ulid_shim.device_id = LOCAL_ULID.to_owned();

        // Canonical foreign ULID -> Route::Tailnet.
        let foreign = call(
            "herdr_fs_read",
            json!({"path": "/tmp/x", "device": REMOTE_ULID}),
        );
        assert!(matches!(
            classify_tool_call(&foreign, &ulid_shim),
            Route::Tailnet { target_device_id } if target_device_id == REMOTE_ULID
        ));

        // Display name (non-canonical string) -> Edge without local guessing.
        let display_name = call(
            "herdr_fs_read",
            json!({"path": "/tmp/x", "device": "other-mac"}),
        );
        assert!(matches!(
            classify_tool_call(&display_name, &ulid_shim),
            Route::EdgeMcp
        ));

        // Foreign herdr_ref_* without arguments.device -> Route::Tailnet.
        let remote_ref = format!(
            "herdr_ref_{}",
            URL_SAFE_NO_PAD.encode(
                json!({"v": 1, "d": REMOTE_ULID, "p": "w1:p1"})
                    .to_string()
                    .as_bytes()
            )
        );
        let by_ref = call(
            "herdr_call",
            json!({"method": "herdr_mcp.agent.task.status", "params": {"pane_id": remote_ref}}),
        );
        assert!(matches!(
            classify_tool_call(&by_ref, &ulid_shim),
            Route::Tailnet { target_device_id } if target_device_id == REMOTE_ULID
        ));

        // Conflicting arguments.device (local) + foreign herdr_ref_* -> EdgeMcp.
        let conflict = call(
            "herdr_call",
            json!({"method": "herdr_mcp.agent.task.status", "device": LOCAL_ULID, "params": {"pane_id": remote_ref}}),
        );
        assert!(matches!(
            classify_tool_call(&conflict, &ulid_shim),
            Route::EdgeMcp
        ));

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

        // Same-machine selector -> Route::Loopback.
        let own = call("herdr_fs_read", json!({"path": "/tmp/x", "device": LOCAL}));
        assert!(matches!(route(&own), Route::Loopback));

        // Foreign herdr_call with idempotency_key is still refused locally.
        let Route::Reject(idem_reject) = classify_tool_call(
            &call(
                "herdr_call",
                json!({"method": "server.status", "device": REMOTE_ULID, "idempotency_key": "k"}),
            ),
            &ulid_shim,
        ) else {
            panic!("foreign herdr_call with idempotency_key must be refused");
        };
        assert_eq!(idem_reject["code"], "direct_no_edge_replay_ledger");

        // Foreign mutating herdr_call without client_request_id is refused locally.
        let Route::Reject(mut_reject) = classify_tool_call(
            &call(
                "herdr_call",
                json!({"method": "herdr_mcp.agent.task.dispatch", "device": REMOTE_ULID}),
            ),
            &ulid_shim,
        ) else {
            panic!("foreign mutating herdr_call without client_request_id must be refused");
        };
        assert_eq!(mut_reject["code"], "client_request_id_required");

        // Foreign fleet-control and browser-auth methods always route to Edge.
        assert!(matches!(
            classify_tool_call(
                &call(
                    "herdr_call",
                    json!({"method": "herdr_mcp.work_chain.create", "device": REMOTE_ULID, "idempotency_key": "k"}),
                ),
                &ulid_shim,
            ),
            Route::EdgeMcp
        ));
        assert!(matches!(
            classify_tool_call(
                &call(
                    "herdr_call",
                    json!({"method": "herdr_mcp.browser_session.open", "device": REMOTE_ULID, "client_request_id": "cr_1"}),
                ),
                &ulid_shim,
            ),
            Route::EdgeMcp
        ));

        // Stringified display-name foreign selector routes to Edge.
        let stringified = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "mcp__herdr-mcp__herdr_exec",
                "arguments": "{\"cmd\":\"ls\",\"device\":\"other-mac\"}",
            },
        });
        assert!(matches!(route(&stringified), Route::EdgeMcp));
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
        shim_off.device_auth =
            Some(crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("secret"));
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
        shim.device_auth =
            Some(crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("secret"));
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
        shim.device_auth =
            Some(crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("secret"));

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
        let closed_port: u16 = 1;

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

        let mut tailnet = TailnetRouter::new_unavailable_for_test();
        serve_stdio_loop(
            &mut reader,
            &mut output,
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            &mut tailnet,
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
        let mut tailnet_bp = TailnetRouter::new_unavailable_for_test();
        serve_stdio_loop(
            &mut reader,
            &mut writer,
            &loopback_client,
            &edge_client,
            &shim,
            PINNED_GEN,
            &mut tailnet_bp,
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
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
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
            shim.device_auth =
                Some(crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("secret"));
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
        shim.device_auth =
            Some(crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("secret"));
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

    struct FakeLocalTailnetStatus {
        status: std::sync::Arc<std::sync::Mutex<Result<TailnetStatus, LocalApiError>>>,
    }

    impl TailnetStatusProvider for FakeLocalTailnetStatus {
        fn local_status(&self) -> Result<TailnetStatus, LocalApiError> {
            self.status.lock().unwrap().clone()
        }
    }

    fn running_local_tailnet_status() -> TailnetStatus {
        TailnetStatus {
            backend_state: "Running".to_owned(),
            self_node_stable_id: "nCALLER0001CNTRL".to_owned(),
            self_user_id: "100042".to_owned(),
            tailscale_ipv4s: vec![Ipv4Addr::new(100, 64, 1, 10)],
        }
    }

    fn remote_discover_doc(
        device: &str,
        instance: &str,
        generation: &str,
        contract_hash: &str,
        caps: Value,
    ) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": "mcp-stdio-tailnet-discover",
            "result": {
                "_meta": {
                    "herdr_device_id": device,
                    "herdr_contract_epoch": 6,
                    "herdr_contract_hash": contract_hash,
                    "herdr_instance": instance,
                    "herdr_runtime_generation": generation,
                    "herdr_capabilities": caps,
                }
            }
        })
    }

    #[test]
    fn tailnet_routing_main_path_local_peer_write_gate_and_always_edge() {
        use base64::Engine as _;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use std::sync::{Arc, Mutex};

        const LOCAL_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const PEER_DEV: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVRZ";
        const PEER_TAILNET_HOST: &str = "100.64.2.2:8773";
        const PEER_TOKEN: &str = "dt1.eyJ2IjoxLCJqdGkiOiJkdG9rXzAxIn0.c2lnbmF0dXJl";

        type RecordedPeerCalls = Arc<Mutex<Vec<(Vec<String>, Value)>>>;

        let local_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let peer_calls: RecordedPeerCalls = Arc::new(Mutex::new(Vec::new()));
        let peer_discovers: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let edge_mcp_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let edge_device_calls: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));
        let edge_issue_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

        // Isolated runtime instance A: local loopback runtime.
        let local_calls_srv = Arc::clone(&local_calls);
        let local_runtime = FakeServer::spawn(move |_headers, body, stream| {
            if body.get("method").and_then(Value::as_str) == Some("server/discover") {
                let mut doc = discover_ok_json(LOCAL_DEV, "default", Some("rust-local-1"));
                doc["result"]["_meta"]["herdr_capabilities"] = json!([
                    RUNTIME_IDENTITY_FENCE_CAPABILITY,
                    "herdr_fs_write.client_request.v1",
                ]);
                let _ = stream.write_all(http_response("200 OK", "", &doc.to_string()).as_bytes());
                return;
            }
            local_calls_srv.lock().unwrap().push(body.clone());
            let resp = json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"via": "local", "device": LOCAL_DEV},
            });
            let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
        });

        // Isolated runtime instance B: remote peer with fake tailnet listener.
        let peer_calls_srv = Arc::clone(&peer_calls);
        let peer_discovers_srv = Arc::clone(&peer_discovers);
        let peer_runtime = FakeServer::spawn(move |headers, body, stream| {
            // Tailnet listener admission invariants: exact single Host, no Origin, Bearer dt1.
            let host_headers: Vec<&String> =
                headers.iter().filter(|h| h.starts_with("host:")).collect();
            assert_eq!(
                host_headers.len(),
                1,
                "tailnet peer must receive exactly one Host header: {headers:?}"
            );
            assert_eq!(
                host_headers[0],
                &format!("host: {PEER_TAILNET_HOST}"),
                "tailnet Host header must match published tailnet endpoint"
            );
            assert!(
                !headers.iter().any(|h| h.starts_with("origin:")),
                "tailnet requests must never send Origin header"
            );
            assert!(
                headers
                    .iter()
                    .any(|h| h
                        == &format!("authorization: bearer {}", PEER_TOKEN.to_ascii_lowercase())),
                "tailnet peer must receive direct token bearer: {headers:?}"
            );

            if body.get("method").and_then(Value::as_str) == Some("server/discover") {
                peer_discovers_srv.lock().unwrap().push(headers);
                // Advertise herdr_fs_write + herdr_prompt only (NOT herdr_fs_edit).
                let doc = remote_discover_doc(
                    PEER_DEV,
                    "peer-inst",
                    "rust-peer-7",
                    "hash-abc",
                    json!([
                        RUNTIME_IDENTITY_FENCE_CAPABILITY,
                        "herdr_fs_write.client_request.v1",
                        "herdr_prompt.client_request.v1",
                    ]),
                );
                let _ = stream.write_all(http_response("200 OK", "", &doc.to_string()).as_bytes());
                return;
            }
            peer_calls_srv.lock().unwrap().push((headers, body.clone()));
            let resp = json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"via": "tailnet", "device": PEER_DEV},
            });
            let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
        });

        // Fake Edge: serves /devices/direct-tokens/issue, /mcp, and /devices.
        let edge_mcp_srv = Arc::clone(&edge_mcp_calls);
        let edge_dev_srv = Arc::clone(&edge_device_calls);
        let edge_issue_srv = Arc::clone(&edge_issue_calls);
        let edge = FakeServer::spawn(move |headers, body, stream| {
            let req_line = headers.first().map(String::as_str).unwrap_or("");
            if req_line.starts_with("post /devices/direct-tokens/issue ") {
                edge_issue_srv.lock().unwrap().push(body.clone());
                let now_ms = current_wall_ms();
                let resp = json!({
                    "ok": true,
                    "token": PEER_TOKEN,
                    "token_id": "dtok_0123456789abcdef0123456789abcdef",
                    "kid": "dtk-test-1",
                    "iat_ms": now_ms,
                    "exp_ms": now_ms + 900_000,
                    "min_revocation_seq": 1,
                    "target_device_id": PEER_DEV,
                    "target_tailnet_endpoint": {"ip": "100.64.2.2", "port": 8773},
                    "target_runtime_generation": "rust-peer-7",
                    "target_instance": "peer-inst",
                });
                let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
                return;
            }
            if req_line.starts_with("get /devices ") {
                *edge_dev_srv.lock().unwrap() += 1;
                let resp = json!({
                    "ok": true,
                    "devices": [{"device_id": LOCAL_DEV}, {"device_id": PEER_DEV}],
                });
                let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
                return;
            }
            edge_mcp_srv.lock().unwrap().push(body.clone());
            let resp = json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"via": "edge"},
            });
            let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
        });

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let mut shim = ShimConfig {
            endpoint: format!("http://{}/mcp", local_runtime.addr),
            device_id: LOCAL_DEV.to_owned(),
            instance: "default".to_owned(),
            expected_runtime_generation: Some("rust-local-1".to_owned()),
            edge_origin: Some(format!("http://{}", edge.addr)),
            device_auth: Some(
                crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("edge-secret"),
            ),
            contract_epoch: 6,
            contract_hash: "hash-abc".to_owned(),
            loopback_fast_path: false,
            advertised_dedupe_kinds: Vec::new(),
            daemon_pool_port: None,
            daemon_pool_token: None,
            daemon_pool_ready: std::cell::Cell::new(None),
        };
        let hs = verify_loopback_identity(&loopback_client, &shim).unwrap();
        shim.loopback_fast_path = hs.fast_path;
        shim.advertised_dedupe_kinds = hs.dedupe_kinds;

        let mut rewrites = HashMap::new();
        rewrites.insert(PEER_TAILNET_HOST.to_owned(), peer_runtime.addr.to_string());
        let mut tailnet = TailnetRouter::new_for_test(
            Box::new(FakeLocalTailnetStatus {
                status: Arc::new(Mutex::new(Ok(running_local_tailnet_status()))),
            }),
            rewrites,
        );

        // 1) Same machine -> local (0 Edge requests, 0 peer requests).
        let local_resp = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call("herdr_fs_read", json!({"path": "/tmp/a"})),
        )
        .unwrap();
        assert_eq!(local_resp["result"]["via"], json!("local"));
        assert_eq!(local_calls.lock().unwrap().len(), 1);
        assert!(peer_calls.lock().unwrap().is_empty());
        assert!(edge_mcp_calls.lock().unwrap().is_empty());

        // 2) Other machine (canonical device id) -> tailnet with F1 discover + pin headers.
        let peer_read = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/b", "device": PEER_DEV}),
            ),
        )
        .unwrap();
        assert_eq!(peer_read["result"]["via"], json!("tailnet"));
        assert_eq!(edge_issue_calls.lock().unwrap().len(), 1);
        assert_eq!(
            edge_issue_calls.lock().unwrap()[0],
            json!({
                "target_device_id": PEER_DEV,
                "caller_tailnet_node_id": "nCALLER0001CNTRL",
                "caller_tailnet_user_id": "100042",
            })
        );
        assert_eq!(peer_discovers.lock().unwrap().len(), 1);
        assert!(edge_mcp_calls.lock().unwrap().is_empty());

        // 3) Other machine via herdr_ref_* reuses the cached PeerSession (no second issue/discover).
        let remote_ref = format!(
            "herdr_ref_{}",
            URL_SAFE_NO_PAD.encode(
                json!({"v": 1, "d": PEER_DEV, "p": "w1:p1"})
                    .to_string()
                    .as_bytes()
            )
        );
        let peer_by_ref = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_prompt",
                json!({
                    "target": remote_ref,
                    "text": "hello peer",
                    "idempotency_key": "idem_peer_1",
                    "wait": {"timeout_ms": 60_000},
                }),
            ),
        )
        .unwrap();
        assert_eq!(peer_by_ref["result"]["via"], json!("tailnet"));
        assert_eq!(edge_issue_calls.lock().unwrap().len(), 1);
        assert_eq!(peer_discovers.lock().unwrap().len(), 1);

        // 4) Per-tool write dedupe gate over tailnet:
        //    - advertised herdr_fs_write WITH client_request_id -> tailnet
        //    - advertised herdr_fs_write WITHOUT client_request_id -> refused locally (0 Edge, 0 peer)
        //    - unadvertised herdr_fs_edit -> Edge /mcp (without poisoning cooldown)
        let peer_write = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_write",
                json!({"path": "/tmp/c", "content": "ok", "device": PEER_DEV, "client_request_id": "cr_tw1"}),
            ),
        )
        .unwrap();
        assert_eq!(peer_write["result"]["via"], json!("tailnet"));

        let missing_key = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_write",
                json!({"path": "/tmp/c", "content": "no-key", "device": PEER_DEV}),
            ),
        )
        .unwrap();
        assert_eq!(
            parse_tool_error_payload(&missing_key)["code"],
            json!("client_request_id_required")
        );
        assert!(edge_mcp_calls.lock().unwrap().is_empty());

        let unadvertised_edit = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_edit",
                json!({"path": "/tmp/c", "device": PEER_DEV}),
            ),
        )
        .unwrap();
        assert_eq!(unadvertised_edit["result"]["via"], json!("edge"));
        assert_eq!(edge_mcp_calls.lock().unwrap().len(), 1);

        // Subsequent read to PEER_DEV still uses tailnet (unadvertised write did not trip cooldown).
        let peer_read_after = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/d", "device": PEER_DEV}),
            ),
        )
        .unwrap();
        assert_eq!(peer_read_after["result"]["via"], json!("tailnet"));

        // Verify pinning headers and 20s wait clamp on peer tailnet requests.
        {
            let recorded = peer_calls.lock().unwrap();
            assert_eq!(recorded.len(), 4);
            for (hdrs, _) in recorded.iter() {
                assert!(
                    hdrs.iter()
                        .any(|h| h == "x-herdr-expected-instance: peer-inst")
                        && hdrs
                            .iter()
                            .any(|h| h == "x-herdr-expected-runtime-generation: rust-peer-7"),
                    "peer tailnet call must carry pinned F1 headers: {hdrs:?}"
                );
            }
            assert_eq!(
                recorded[1].1.pointer("/params/arguments/wait/timeout_ms"),
                Some(&json!(20_000))
            );
        }

        // 5) herdr_devices and fleet control ALWAYS go to Edge; herdr_call + idempotency_key refused.
        let devices_resp = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call("herdr_devices", json!({})),
        )
        .unwrap();
        assert_eq!(devices_resp["result"]["isError"], json!(false));
        assert_eq!(*edge_device_calls.lock().unwrap(), 1);

        let fleet_resp = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_call",
                json!({"method": "herdr_mcp.work_chain.create", "device": PEER_DEV, "idempotency_key": "wc_1"}),
            ),
        )
        .unwrap();
        assert_eq!(fleet_resp["result"]["via"], json!("edge"));
        assert_eq!(edge_mcp_calls.lock().unwrap().len(), 2);

        let refused_idem = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_call",
                json!({"method": "server.status", "device": PEER_DEV, "idempotency_key": "k"}),
            ),
        )
        .unwrap();
        assert_eq!(
            parse_tool_error_payload(&refused_idem)["code"],
            json!("direct_no_edge_replay_ledger")
        );
        assert_eq!(edge_mcp_calls.lock().unwrap().len(), 2);
        assert_eq!(peer_calls.lock().unwrap().len(), 4);

        local_runtime.stop();
        peer_runtime.stop();
        edge.stop();
    }

    #[test]
    fn tailnet_routing_failures_presend_fallback_and_postsend_unknown_no_replay() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        const LOCAL_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        const DEV_NO_EP: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR0";
        const DEV_BAD_IP: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR1";
        const DEV_REFUSED: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR2";
        const DEV_ID_MISMATCH: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR3";
        const DEV_HASH_MISMATCH: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR4";
        const DEV_PRE_REJECT: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR5";
        const DEV_RETRY_OK: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR6";
        const DEV_POST_DROP: &str = "dev_01BX5ZZKBKACTAV9WEVGEMMVR7";

        #[derive(Clone, Copy)]
        enum PeerMode {
            WrongDeviceId,
            WrongContractHash,
            RevocationUnavailable503,
            ExpireThenFenceThenOk,
            PostSendDropWrite,
            PostSend500,
            PostSend302,
            Loose503,
        }

        let peer_mode = Arc::new(Mutex::new(PeerMode::WrongDeviceId));
        let peer_tool_attempts = Arc::new(AtomicUsize::new(0));
        let peer_gen_counter = Arc::new(AtomicUsize::new(1));
        let edge_mcp_calls: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let edge_issue_calls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        // Local runtime (instance A).
        let local_runtime = FakeServer::spawn(move |_headers, body, stream| {
            let doc = discover_ok_json(LOCAL_DEV, "default", Some("rust-local-1"));
            let _ = stream.write_all(http_response("200 OK", "", &doc.to_string()).as_bytes());
            let _ = body;
        });

        // Closed port for TCP connect refused test.
        let closed_port: u16 = 1;

        // Remote peer fake tailnet listener (instance B).
        let mode_srv = Arc::clone(&peer_mode);
        let attempts_srv = Arc::clone(&peer_tool_attempts);
        let gen_srv = Arc::clone(&peer_gen_counter);
        let peer_runtime = FakeServer::spawn(move |_headers, body, stream| {
            let mode = *mode_srv.lock().unwrap();
            if body.get("method").and_then(Value::as_str) == Some("server/discover") {
                let (dev, hash, generation) = match mode {
                    PeerMode::WrongDeviceId => (
                        "dev_01ZZZZZZZZZZZZZZZZZZZZZZZZ",
                        "hash-abc",
                        "rust-peer-1".to_owned(),
                    ),
                    PeerMode::WrongContractHash => {
                        (DEV_HASH_MISMATCH, "hash-WRONG", "rust-peer-1".to_owned())
                    }
                    PeerMode::RevocationUnavailable503 => {
                        (DEV_PRE_REJECT, "hash-abc", "rust-peer-1".to_owned())
                    }
                    PeerMode::ExpireThenFenceThenOk => {
                        let g = gen_srv.load(Ordering::Acquire);
                        (DEV_RETRY_OK, "hash-abc", format!("rust-peer-{g}"))
                    }
                    PeerMode::PostSendDropWrite
                    | PeerMode::PostSend500
                    | PeerMode::PostSend302
                    | PeerMode::Loose503 => (DEV_POST_DROP, "hash-abc", "rust-peer-1".to_owned()),
                };
                let doc = remote_discover_doc(
                    dev,
                    "peer-inst",
                    &generation,
                    hash,
                    json!([
                        RUNTIME_IDENTITY_FENCE_CAPABILITY,
                        "herdr_fs_write.client_request.v1",
                    ]),
                );
                let _ = stream.write_all(http_response("200 OK", "", &doc.to_string()).as_bytes());
                return;
            }

            let attempt = attempts_srv.fetch_add(1, Ordering::AcqRel);
            match mode {
                PeerMode::RevocationUnavailable503 => {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "error": {
                            "code": -32001,
                            "message": "revocation snapshot stale",
                            "data": {
                                "code": "tailnet_revocation_sync_unavailable",
                                "delivery_state": "not_delivered",
                                "retryable": false,
                            }
                        },
                        "id": null
                    })
                    .to_string();
                    let _ = stream
                        .write_all(http_response("503 Service Unavailable", "", &err).as_bytes());
                }
                PeerMode::ExpireThenFenceThenOk => {
                    if attempt == 0 {
                        let err = json!({
                            "jsonrpc": "2.0",
                            "error": {
                                "code": -32001,
                                "message": "tailnet direct token has expired",
                                "data": {
                                    "code": "tailnet_token_expired",
                                    "delivery_state": "not_delivered",
                                    "retryable": false,
                                }
                            },
                            "id": null
                        })
                        .to_string();
                        let _ = stream
                            .write_all(http_response("401 Unauthorized", "", &err).as_bytes());
                    } else if attempt == 1 {
                        gen_srv.store(2, Ordering::Release);
                        let err = json!({
                            "jsonrpc": "2.0",
                            "error": {
                                "code": -32002,
                                "message": "runtime generation rotated",
                                "data": {
                                    "code": "runtime_identity_mismatch",
                                    "delivery_state": "not_delivered",
                                    "retryable": false,
                                }
                            },
                            "id": null
                        })
                        .to_string();
                        let _ =
                            stream.write_all(http_response("409 Conflict", "", &err).as_bytes());
                    } else {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {"via": "tailnet-after-retry"},
                        })
                        .to_string();
                        let _ = stream.write_all(http_response("200 OK", "", &resp).as_bytes());
                    }
                }
                PeerMode::PostSendDropWrite => {
                    // Request body has already been read by FakeServer; dropping without
                    // writing a response simulates a post-send TCP disconnect/EOF.
                }
                PeerMode::PostSend500 => {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": body["id"],
                        "error": {"code": -32603, "message": "boom"},
                    })
                    .to_string();
                    let _ = stream
                        .write_all(http_response("500 Internal Server Error", "", &err).as_bytes());
                }
                PeerMode::PostSend302 => {
                    let _ = stream.write_all(
                        http_response("302 Found", "Location: http://127.0.0.1/\r\n", "{}")
                            .as_bytes(),
                    );
                }
                PeerMode::Loose503 => {
                    // 503 missing strict delivery_state="not_delivered" shape -> MUST be unknown!
                    let err = json!({"ok": false, "code": "tailnet_revocation_sync_unavailable"})
                        .to_string();
                    let _ = stream
                        .write_all(http_response("503 Service Unavailable", "", &err).as_bytes());
                }
                PeerMode::WrongDeviceId | PeerMode::WrongContractHash => {
                    panic!("handshake mismatch must never dispatch a tool call to peer");
                }
            }
        });

        let edge_mcp_srv = Arc::clone(&edge_mcp_calls);
        let edge_issue_srv = Arc::clone(&edge_issue_calls);
        let token_seq = Arc::new(AtomicUsize::new(1));
        let edge = FakeServer::spawn(move |headers, body, stream| {
            let req_line = headers.first().map(String::as_str).unwrap_or("");
            if req_line.starts_with("post /devices/direct-tokens/issue ") {
                let target = body["target_device_id"].as_str().unwrap_or("").to_owned();
                edge_issue_srv.lock().unwrap().push(target.clone());
                if target == DEV_NO_EP {
                    let err =
                        json!({"ok": false, "code": "target_tailnet_unavailable"}).to_string();
                    let _ = stream.write_all(http_response("409 Conflict", "", &err).as_bytes());
                    return;
                }
                let (ip, port) = match target.as_str() {
                    DEV_BAD_IP => ("192.168.1.99", 8773u16),
                    DEV_REFUSED => ("100.64.2.99", 8773u16),
                    _ => ("100.64.2.2", 8773u16),
                };
                let seq = token_seq.fetch_add(1, Ordering::AcqRel);
                let now_ms = current_wall_ms();
                let resp = json!({
                    "ok": true,
                    "token": format!("dt1.eyJ2IjoxLCJzZXEiOnt9fQ.sig{seq:08}"),
                    "token_id": format!("dtok_{seq:032x}"),
                    "kid": "dtk-test-1",
                    "iat_ms": now_ms,
                    "exp_ms": now_ms + 900_000,
                    "min_revocation_seq": 1,
                    "target_device_id": target,
                    "target_tailnet_endpoint": {"ip": ip, "port": port},
                    "target_runtime_generation": "rust-peer-1",
                    "target_instance": "peer-inst",
                });
                let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
                return;
            }
            edge_mcp_srv.lock().unwrap().push(body.clone());
            let resp = json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"via": "edge-fallback"},
            });
            let _ = stream.write_all(http_response("200 OK", "", &resp.to_string()).as_bytes());
        });

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let mut shim = ShimConfig {
            endpoint: format!("http://{}/mcp", local_runtime.addr),
            device_id: LOCAL_DEV.to_owned(),
            instance: "default".to_owned(),
            expected_runtime_generation: Some("rust-local-1".to_owned()),
            edge_origin: Some(format!("http://{}", edge.addr)),
            device_auth: Some(
                crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("edge-secret"),
            ),
            contract_epoch: 6,
            contract_hash: "hash-abc".to_owned(),
            loopback_fast_path: true,
            advertised_dedupe_kinds: Vec::new(),
            daemon_pool_port: None,
            daemon_pool_token: None,
            daemon_pool_ready: std::cell::Cell::new(None),
        };
        let hs = verify_loopback_identity(&loopback_client, &shim).unwrap();
        shim.loopback_fast_path = hs.fast_path;

        let mut rewrites = HashMap::new();
        rewrites.insert("100.64.2.2:8773".to_owned(), peer_runtime.addr.to_string());
        rewrites.insert(
            "100.64.2.99:8773".to_owned(),
            format!("127.0.0.1:{closed_port}"),
        );
        let mut tailnet = TailnetRouter::new_for_test(
            Box::new(FakeLocalTailnetStatus {
                status: Arc::new(Mutex::new(Ok(running_local_tailnet_status()))),
            }),
            rewrites,
        );

        // 1) No published endpoint -> Edge fallback + 30s cooldown skips second issue call.
        let r1 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/1", "device": DEV_NO_EP}),
            ),
        )
        .unwrap();
        assert_eq!(r1["result"]["via"], json!("edge-fallback"));
        let r1b = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/1b", "device": DEV_NO_EP}),
            ),
        )
        .unwrap();
        assert_eq!(r1b["result"]["via"], json!("edge-fallback"));
        assert_eq!(
            edge_issue_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|d| d.as_str() == DEV_NO_EP)
                .count(),
            1,
            "30s cooldown must skip repeated direct-token issue calls"
        );

        // 2) Non-tailnet IP from Edge -> rejected pre-send -> Edge fallback.
        let r2 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/2", "device": DEV_BAD_IP}),
            ),
        )
        .unwrap();
        assert_eq!(r2["result"]["via"], json!("edge-fallback"));

        // 3) TCP connect refused -> Edge fallback.
        let r3 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/3", "device": DEV_REFUSED}),
            ),
        )
        .unwrap();
        assert_eq!(r3["result"]["via"], json!("edge-fallback"), "r3={r3}");

        // 4) Peer identity mismatch (herdr_device_id) -> Edge fallback.
        *peer_mode.lock().unwrap() = PeerMode::WrongDeviceId;
        let r4 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/4", "device": DEV_ID_MISMATCH}),
            ),
        )
        .unwrap();
        assert_eq!(r4["result"]["via"], json!("edge-fallback"));

        // 5) Peer contract hash mismatch -> Edge fallback.
        *peer_mode.lock().unwrap() = PeerMode::WrongContractHash;
        let r5 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/5", "device": DEV_HASH_MISMATCH}),
            ),
        )
        .unwrap();
        assert_eq!(r5["result"]["via"], json!("edge-fallback"));

        // 6) Strict pre-dispatch 503 tailnet_revocation_sync_unavailable -> Edge fallback.
        *peer_mode.lock().unwrap() = PeerMode::RevocationUnavailable503;
        let r6 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/6", "device": DEV_PRE_REJECT}),
            ),
        )
        .unwrap();
        assert_eq!(r6["result"]["via"], json!("edge-fallback"));

        // 7) Bounded 1x retry for strict 401 tailnet_token_expired + 409 runtime_identity_mismatch -> succeeds on tailnet without Edge fallback.
        edge_mcp_calls.lock().unwrap().clear();
        peer_tool_attempts.store(0, Ordering::Release);
        *peer_mode.lock().unwrap() = PeerMode::ExpireThenFenceThenOk;
        let r7 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            &hs.pinned_generation,
            &mut tailnet,
            &call(
                "herdr_fs_read",
                json!({"path": "/tmp/7", "device": DEV_RETRY_OK}),
            ),
        )
        .unwrap();
        assert_eq!(r7["result"]["via"], json!("tailnet-after-retry"));
        assert!(edge_mcp_calls.lock().unwrap().is_empty());

        // 8) Post-send failures on a write (disconnect/EOF, 500, 302, loose 503) ->
        //    delivery_state="unknown", retryable=false, fallback_allowed=false,
        //    echoes request_id & client_request_id, and Edge receives ZERO requests!
        edge_mcp_calls.lock().unwrap().clear();
        for (idx, mode) in [
            PeerMode::PostSendDropWrite,
            PeerMode::PostSend500,
            PeerMode::PostSend302,
            PeerMode::Loose503,
        ]
        .into_iter()
        .enumerate()
        {
            *peer_mode.lock().unwrap() = mode;
            let crid = format!("cr_postsend_{idx}");
            let mut write_req = call(
                "herdr_fs_write",
                json!({
                    "path": "/tmp/write",
                    "content": "once-only",
                    "device": DEV_POST_DROP,
                    "client_request_id": crid,
                }),
            );
            write_req["id"] = json!(100 + idx);
            let resp = dispatch_with_tailnet(
                &loopback_client,
                &edge_client,
                &shim,
                &hs.pinned_generation,
                &mut tailnet,
                &write_req,
            )
            .unwrap();
            assert_eq!(
                resp["error"]["data"]["delivery_state"],
                json!("unknown"),
                "case {idx}: {resp}"
            );
            assert_eq!(resp["error"]["data"]["retryable"], json!(false));
            assert_eq!(resp["error"]["data"]["fallback_allowed"], json!(false));
            assert_eq!(resp["error"]["data"]["request_id"], json!(100 + idx));
            assert_eq!(resp["error"]["data"]["client_request_id"], json!(crid));
            assert!(
                resp["error"]["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("herdr_mcp.request.status"),
                "unknown error must guide caller to herdr_mcp.request.status: {resp}"
            );
            assert!(
                edge_mcp_calls.lock().unwrap().is_empty(),
                "post-send failure MUST NEVER replay to Edge (case {idx})"
            );
        }

        local_runtime.stop();
        peer_runtime.stop();
        edge.stop();
    }

    #[test]
    fn ed25519_per_request_challenge_signing_on_mcp_devices_and_direct_tokens() {
        use std::io::{BufRead, BufReader, Read, Write};
        let kp = crate::device_auth::Ed25519Keypair::generate().unwrap();
        let pub_b64u = kp.public_key_b64u();
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let target_dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let mut seen_paths = Vec::new();
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                let parts: Vec<&str> = req_line.split_whitespace().collect();
                let method = parts[0].to_owned();
                let path = parts[1].to_owned();
                let mut headers = Vec::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let t = line.trim_end_matches(['\r', '\n']);
                    if t.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = t.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        let val = v.trim().to_owned();
                        if kl == "content-length" {
                            len = val.parse().unwrap_or(0);
                        }
                        headers.push((kl, val));
                    }
                }
                let mut body = vec![0u8; len];
                if len > 0 {
                    reader.read_exact(&mut body).unwrap();
                }

                let resp_body = if path == "/auth/challenge" {
                    format!(
                        r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"shim-nonce","workstation_id":"{dev}","host":"127.0.0.1","purpose":"authenticate"}}"#
                    )
                } else {
                    seen_paths.push(path.clone());
                    assert!(
                        headers.iter().all(|(k, _)| k != "authorization"),
                        "Ed25519 shim request must not send Authorization header: {headers:?}"
                    );
                    let chl = headers
                        .iter()
                        .find(|(k, _)| k == crate::device_auth::ED25519_AUTH_CHALLENGE_HEADER)
                        .unwrap()
                        .1
                        .clone();
                    let sig = headers
                        .iter()
                        .find(|(k, _)| k == crate::device_auth::ED25519_AUTH_SIGNATURE_HEADER)
                        .unwrap()
                        .1
                        .clone();
                    let body_sha = crate::device_auth::sha256_hex_bytes(&body);
                    let signing_input = crate::device_auth::build_device_auth_signing_input(
                        crate::device_auth::ChallengePurpose::Authenticate,
                        "127.0.0.1",
                        &method,
                        &path,
                        dev,
                        &chl,
                        "shim-nonce",
                        &body_sha,
                    );
                    crate::device_auth::verify_ed25519_strict(&pub_b64u, &sig, &signing_input)
                        .expect("shim Ed25519 signature must verify strictly");
                    match path.as_str() {
                        "/mcp" => r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#.to_owned(),
                        "/devices" => r#"{"ok":true,"devices":[]}"#.to_owned(),
                        "/devices/direct-tokens/issue" => {
                            format!(
                                r#"{{"ok":true,"token":"dt1.aaaaaaaaaaaaaaaa","target_device_id":"{target_dev}","iat_ms":1700000000000,"exp_ms":1700000060000,"target_tailnet_endpoint":{{"ip":"100.64.1.20","port":8772}}}}"#
                            )
                        }
                        other => panic!("unexpected path: {other}"),
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
            seen_paths
        });

        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let shim = ShimConfig {
            endpoint: "http://127.0.0.1:8772/mcp".to_owned(),
            device_id: dev.to_owned(),
            instance: "default".to_owned(),
            expected_runtime_generation: None,
            edge_origin: Some(format!("http://127.0.0.1:{port}")),
            device_auth: Some(crate::device_auth::DeviceAuthMaterial::Ed25519(kp)),
            contract_epoch: 6,
            contract_hash: crate::link::daemon::PUBLIC_CONTRACT_HASH.to_owned(),
            loopback_fast_path: false,
            advertised_dedupe_kinds: Vec::new(),
            daemon_pool_port: None,
            daemon_pool_token: None,
            daemon_pool_ready: std::cell::Cell::new(None),
        };

        let mcp_req = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
        let mcp_resp = forward_edge_mcp(&client, &shim, &mcp_req, false, &json!(1)).unwrap();
        assert!(matches!(mcp_resp, ResponseBody::JsonRpc(_)));

        let dev_resp = forward_edge_devices(&client, &shim).unwrap();
        assert!(matches!(dev_resp, ResponseBody::ToolResult(_)));

        let local_status = running_local_tailnet_status();
        let issued = issue_direct_token(&client, &shim, target_dev, &local_status).unwrap();
        assert_eq!(issued.token.as_str(), "dt1.aaaaaaaaaaaaaaaa");

        let seen = srv.join().unwrap();
        assert_eq!(
            seen,
            vec!["/mcp", "/devices", "/devices/direct-tokens/issue"]
        );
    }

    #[test]
    fn shim_resolves_unique_display_name_via_daemon_pool_and_fails_closed_on_unknown() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        const PEER_DEV: &str = "dev_01J9Z000000000000000000002";

        let rpc_calls = Arc::new(AtomicUsize::new(0));
        let edge_calls = Arc::new(AtomicUsize::new(0));
        let return_unknown = Arc::new(AtomicBool::new(false));
        let return_404 = Arc::new(AtomicBool::new(false));
        let rpc_srv = Arc::clone(&rpc_calls);
        let unk_srv = Arc::clone(&return_unknown);
        let r404_srv = Arc::clone(&return_404);

        let daemon_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let daemon_port = daemon_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in daemon_listener.incoming().flatten() {
                let rpc_srv = Arc::clone(&rpc_srv);
                let unk_srv = Arc::clone(&unk_srv);
                let r404_srv = Arc::clone(&r404_srv);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut content_len = 0usize;
                    let mut auth_ok = false;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("authorization")
                                && v.trim() == "Bearer shim-daemon-token"
                            {
                                auth_ok = true;
                            }
                        }
                    }
                    let mut body_buf = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body_buf);
                    }
                    let (status, resp_body) = if !auth_ok {
                        (
                            401,
                            json!({"ok": false, "code": "unauthorized", "delivery_state": "not_delivered"})
                                .to_string(),
                        )
                    } else {
                        match (method.as_str(), path.as_str()) {
                            ("GET", "/internal/cross-device/capabilities") => (
                                200,
                                json!({"ok": true, "version": 1, "pool_ready": true}).to_string(),
                            ),
                            ("GET", p) if p.starts_with("/internal/cross-device/devices") => (
                                200,
                                json!({
                                    "ok": true,
                                    "cached": false,
                                    "inventory": {
                                        "ok": true,
                                        "devices": [
                                            {
                                                "device_id": PEER_DEV,
                                                "name": "unique-peer",
                                                "authorization": "active",
                                                "scheduling": "enabled",
                                                "connection": "online"
                                            },
                                            {
                                                "device_id": "dev_01J9Z000000000000000000003",
                                                "name": "ambig-peer",
                                                "authorization": "active",
                                                "scheduling": "enabled",
                                                "connection": "online"
                                            },
                                            {
                                                "device_id": "dev_01J9Z000000000000000000004",
                                                "name": "ambig-peer",
                                                "authorization": "active",
                                                "scheduling": "enabled",
                                                "connection": "online"
                                            }
                                        ]
                                    }
                                })
                                .to_string(),
                            ),
                            ("POST", "/internal/cross-device/rpc") => {
                                if r404_srv.load(Ordering::SeqCst) {
                                    (404, "Not Found".to_owned())
                                } else if unk_srv.load(Ordering::SeqCst) {
                                    (
                                        502,
                                        json!({
                                            "ok": false,
                                            "code": "delivery_unknown",
                                            "message": "post-send drop",
                                            "delivery_state": "unknown",
                                            "retryable": false,
                                            "fallback_allowed": false
                                        })
                                        .to_string(),
                                    )
                                } else {
                                    rpc_srv.fetch_add(1, Ordering::SeqCst);
                                    let req: Value = serde_json::from_slice(&body_buf).unwrap();
                                    assert_eq!(req["target_device_id"], PEER_DEV);
                                    (
                                        200,
                                        json!({
                                            "ok": true,
                                            "response": {
                                                "jsonrpc": "2.0",
                                                "id": req["request_id"],
                                                "result": { "ok": true }
                                            },
                                            "route": {
                                                "transport": "tailnet_direct",
                                                "fallback_from_tailnet": false
                                            }
                                        })
                                        .to_string(),
                                    )
                                }
                            }
                            _ => (404, "{}".to_owned()),
                        }
                    };
                    let mut stream = stream;
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });

        let edge_srv_calls = Arc::clone(&edge_calls);
        let edge_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let edge_port = edge_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in edge_listener.incoming().flatten() {
                let edge_srv_calls = Arc::clone(&edge_srv_calls);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().unwrap_or(0);
                        }
                    }
                    let mut body_buf = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body_buf);
                    }
                    edge_srv_calls.fetch_add(1, Ordering::SeqCst);
                    let req: Value = serde_json::from_slice(&body_buf).unwrap();
                    let body = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "edge": true }
                    })
                    .to_string();
                    let mut stream = stream;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });

        let mut shim = test_shim("http://127.0.0.1:1/mcp".to_owned());
        shim.edge_origin = Some(format!("http://127.0.0.1:{edge_port}"));
        shim.device_auth = Some(
            crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("sec_shim_pool_test"),
        );
        shim.daemon_pool_port = Some(daemon_port);
        shim.daemon_pool_token = Some(crate::cross_device_pool::RedactedDaemonToken(
            "shim-daemon-token".to_owned(),
        ));

        let loopback_client = build_loopback_client().unwrap();
        let edge_client = build_edge_client().unwrap();
        let mut tailnet = TailnetRouter::new_unavailable_for_test();

        // 1. Unique display name resolves via daemon cache -> delegated to daemon pool RPC.
        let req_unique = call("herdr_inspect", json!({ "device": "unique-peer" }));
        let resp_unique = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            "rust-gen-1",
            &mut tailnet,
            &req_unique,
        )
        .unwrap();
        assert_eq!(resp_unique["result"]["ok"], true);
        assert_eq!(rpc_calls.load(Ordering::SeqCst), 1);
        assert_eq!(edge_calls.load(Ordering::SeqCst), 0);

        // 2. Ambiguous display name stays on Edge /mcp (never guesses locally).
        let req_ambig = call("herdr_inspect", json!({ "device": "ambig-peer" }));
        let resp_ambig = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            "rust-gen-1",
            &mut tailnet,
            &req_ambig,
        )
        .unwrap();
        assert_eq!(resp_ambig["result"]["edge"], true);
        assert_eq!(edge_calls.load(Ordering::SeqCst), 1);

        // 3. Post-send unknown delivery from daemon pool fails closed with zero Edge fallback.
        return_unknown.store(true, Ordering::SeqCst);
        let req_unk = call("herdr_inspect", json!({ "device": PEER_DEV }));
        let resp_unk = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            "rust-gen-1",
            &mut tailnet,
            &req_unk,
        )
        .unwrap();
        assert_eq!(resp_unk["error"]["data"]["delivery_state"], "unknown");
        assert_eq!(resp_unk["error"]["data"]["fallback_allowed"], false);
        assert_eq!(edge_calls.load(Ordering::SeqCst), 1);

        // 4. Unstructured 404 from daemon POST /rpc fails closed as unknown with zero Edge fallback (H13).
        return_404.store(true, Ordering::SeqCst);
        let resp_404 = dispatch_with_tailnet(
            &loopback_client,
            &edge_client,
            &shim,
            "rust-gen-1",
            &mut tailnet,
            &req_unk,
        )
        .unwrap();
        assert_eq!(resp_404["error"]["data"]["delivery_state"], "unknown");
        assert_eq!(resp_404["error"]["data"]["fallback_allowed"], false);
        assert_eq!(edge_calls.load(Ordering::SeqCst), 1);
    }
}
