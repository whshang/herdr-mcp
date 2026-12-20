//! Tailnet HTTP listener, narrow router, WhoIs+Ed25519 admission handler,
//! 20s wait-budget clamp, and address-rebind supervisor (1.5 P1 / A5a).
//!
//! Isolation invariants:
//! - Mounted as a separate third listener alongside loopback TCP and Unix
//!   extension IPC, on its own port (default `8773`) and strictly bound to a
//!   Tailscale `100.64.0.0/10` IPv4 address.
//! - Uses its own narrow `tailnet_router` (`POST`/`DELETE /mcp` and `/mcp/`
//!   only); never exposes `/`, `/health`, `/push/*`, `/extension/*`, or
//!   `GET /mcp`.
//! - `trusted_extension_ipc` is always `false`; ignores all `x-herdr-edge-*`
//!   and `x-herdr-transport` headers; rejects `HERDR_MCP_TOKEN` and never enters
//!   unauthenticated loopback bypass.
//! - Never loads Link device credentials (`credential_store::load` is absent
//!   from the entire runtime serve path; DG-1 option B).

use super::{
    AppState, MAX_REQUEST_BYTES, McpActivityRecord, REQUEST_ID_HEADER, RequestCancellationOnDrop,
    admitted_backend_gate, attach_runtime_generation_header, caller_mutation_lease_headers,
    constant_time_eq, epoch_ms, expected_runtime_identity_fence, is_stateless_client,
    json_response, json_response_with_session, mcp_blocking_overloaded_response,
    run_business_blocking, session_id, sse_response, wants_sse,
};
use crate::config::{TailnetConfig, normalize_device_id};
use crate::mcp::{self, RuntimeContext};
use crate::observability::{TRANSPORT_TAILNET, TransportKind, transport_label};
use crate::tailnet_auth::{TailnetAdmissionState, TailnetClock, VerifiedTailnetPeer};
use crate::tailnet_localapi::{
    TailscaleLocalApi, is_tailnet_ipv4, parse_tailnet_ipv4, tailnet_peer_ipv4,
};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, State};
use axum::http::header::{AUTHORIZATION, HOST, ORIGIN};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use hyper::service::Service as _;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use serde::Serialize;
use serde_json::{Value, json};
use std::future::Future;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::{Pin, pin};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;

pub const MAX_TAILNET_CONCURRENT_CONNS: usize = 32;
pub const MAX_TAILNET_INFLIGHT_REQUESTS: usize = 16;
pub const TAILNET_HEADER_TIMEOUT: Duration = Duration::from_secs(2);
/// Soft connection lifetime cap: after 60s, the server stops accepting new
/// HTTP/1.1 requests on this connection and transitions it to graceful
/// shutdown (`Connection: close`) so any request already in flight completes.
pub const TAILNET_MAX_CONN_LIFETIME: Duration = Duration::from_secs(60);
/// Bounded grace window after [`TAILNET_MAX_CONN_LIFETIME`] for an in-flight
/// request to finish and flush its response (covers the 20s wait clamp +
/// execution/flush margin). Connections still open past `cap + grace` are
/// forcibly closed.
pub const TAILNET_CONN_SHUTDOWN_GRACE: Duration = Duration::from_secs(25);
pub const TAILNET_WHOIS_REVERIFY_AGE_MS: u64 = 30_000;
pub const TAILNET_WAIT_CLAMP_MS: u64 = 20_000;
pub const TAILNET_SUPERVISOR_POLL_INTERVAL: Duration = Duration::from_secs(15);
pub(super) const MAX_TAILNET_HEADER_BYTES: usize = 32 * 1024;
pub(super) const WHOIS_OUTER_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Injectable async sleep used for per-connection soft lifetime and grace
/// shutdown deadlines so tests can drive exact 60s / 85s boundaries with a
/// deterministic virtual clock and zero real sleeps.
pub(super) trait TailnetConnTimer: Send + Sync {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

struct TokioConnTimer;

impl TailnetConnTimer for TokioConnTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Loopback-only status snapshot exposed under `GET /health` -> `tailnet`
/// so Link (A5c) and operators can observe the runtime's verified tailnet state
/// without ever giving the runtime device credentials (DG-1 B).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailnetRuntimeStatus {
    pub enabled: bool,
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_stable_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    pub revocation_initialized: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revocation_seq: Option<u64>,
}

impl TailnetRuntimeStatus {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            state: "disabled",
            reason_code: None,
            endpoint_ip: None,
            endpoint_port: None,
            node_stable_id: None,
            user_id: None,
            revocation_initialized: false,
            revocation_seq: None,
        }
    }

    pub fn stopped(state: &'static str, reason_code: &'static str) -> Self {
        Self {
            enabled: true,
            state,
            reason_code: Some(reason_code),
            endpoint_ip: None,
            endpoint_port: None,
            node_stable_id: None,
            user_id: None,
            revocation_initialized: false,
            revocation_seq: None,
        }
    }

    pub fn listening(
        endpoint_ip: Ipv4Addr,
        endpoint_port: u16,
        node_stable_id: String,
        user_id: String,
        revocation_initialized: bool,
        revocation_seq: Option<u64>,
    ) -> Self {
        Self {
            enabled: true,
            state: "listening",
            reason_code: None,
            endpoint_ip: Some(endpoint_ip.to_string()),
            endpoint_port: Some(endpoint_port),
            node_stable_id: Some(node_stable_id),
            user_id: Some(user_id),
            revocation_initialized,
            revocation_seq,
        }
    }
}

/// TCP stream wrapper carrying the pre-read initial HTTP header bytes and
/// connection concurrency permit. Connection lifetime retirement (`60s` soft
/// cap + `25s` bounded in-flight grace) is enforced at the HTTP/1.1 connection
/// layer in [`serve_tailnet_connection`] so an in-flight request is never cut
/// mid-stream by a raw read timeout.
pub struct TailnetStream {
    prefix: Cursor<Vec<u8>>,
    inner: tokio::net::TcpStream,
    _conn_permit: OwnedSemaphorePermit,
}

impl TailnetStream {
    pub(super) fn prefix_slice(&self) -> &[u8] {
        let pos = usize::try_from(self.prefix.position()).unwrap_or(usize::MAX);
        let slice = self.prefix.get_ref().as_slice();
        if pos >= slice.len() {
            &[]
        } else {
            &slice[pos..]
        }
    }
}

impl AsyncRead for TailnetStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let pos = usize::try_from(self.prefix.position()).unwrap_or(usize::MAX);
        let slice = self.prefix.get_ref().as_slice();
        if pos < slice.len() {
            let remaining = &slice[pos..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.prefix.set_position((pos + to_copy) as u64);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TailnetStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Tailnet TCP listener enforcing peer IP `100.64.0.0/10`, LocalAPI WhoIs
/// before reading HTTP bytes, bounded concurrent connections (32), and initial
/// HTTP header timeout (2s). Served via [`serve_tailnet`] which adds the
/// graceful 60s soft lifetime + 25s bounded in-flight shutdown cap.
pub struct BoundedTailnetListener {
    ready_rx: mpsc::Receiver<(TailnetStream, VerifiedTailnetPeer)>,
    acceptor_task: JoinHandle<()>,
}

impl BoundedTailnetListener {
    /// Production constructor: strictly verifies that the bound listener is on
    /// the expected Tailscale IPv4 (`100.64.0.0/10`) and non-zero port, and
    /// accepts only peers from `100.64.0.0/10`.
    pub fn new(
        listener: tokio::net::TcpListener,
        expected_bind_ip: Ipv4Addr,
        expected_port: u16,
        local_api: Arc<dyn TailscaleLocalApi>,
        self_user_id: String,
        clock: Arc<dyn TailnetClock>,
    ) -> Result<Self, String> {
        if !is_tailnet_ipv4(expected_bind_ip) {
            return Err(format!(
                "invalid_tailnet_config: refusing non-tailnet bind IP {expected_bind_ip}"
            ));
        }
        if expected_port == 0 {
            return Err("invalid_tailnet_config: tailnet port must be non-zero".to_owned());
        }
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("cannot inspect tailnet listener address: {err}"))?;
        let expected_addr = SocketAddr::new(IpAddr::V4(expected_bind_ip), expected_port);
        if local_addr != expected_addr {
            return Err(format!(
                "invalid_tailnet_config: bound address {local_addr} does not match expected tailnet address {expected_addr}"
            ));
        }
        Ok(Self::spawn_acceptor(
            listener,
            local_api,
            self_user_id,
            clock,
            None,
        ))
    }

    /// Test-only constructor allowing a real local TCP listener on `127.0.0.1`
    /// while mapping accepted loopback peers to a synthetic `100.64.0.0/10` IP
    /// for WhoIs queries against a fake LocalAPI (never touching real `tailscaled`).
    #[cfg(test)]
    pub fn new_for_local_test(
        listener: tokio::net::TcpListener,
        synthetic_peer_ip: Ipv4Addr,
        local_api: Arc<dyn TailscaleLocalApi>,
        self_user_id: String,
        clock: Arc<dyn TailnetClock>,
    ) -> Result<Self, String> {
        assert!(
            is_tailnet_ipv4(synthetic_peer_ip),
            "synthetic test peer IP must be in 100.64.0.0/10"
        );
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("cannot inspect test tailnet listener address: {err}"))?;
        assert!(
            local_addr.ip().is_loopback(),
            "local test listener must bind loopback only"
        );
        Ok(Self::spawn_acceptor(
            listener,
            local_api,
            self_user_id,
            clock,
            Some(synthetic_peer_ip),
        ))
    }

    fn spawn_acceptor(
        listener: tokio::net::TcpListener,
        local_api: Arc<dyn TailscaleLocalApi>,
        self_user_id: String,
        clock: Arc<dyn TailnetClock>,
        test_synthetic_peer_ip: Option<Ipv4Addr>,
    ) -> Self {
        let (ready_tx, ready_rx) = mpsc::channel(MAX_TAILNET_CONCURRENT_CONNS);
        let conn_semaphore = Arc::new(Semaphore::new(MAX_TAILNET_CONCURRENT_CONNS));
        let acceptor_task = tokio::spawn(async move {
            loop {
                let (mut stream, peer_addr) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                };
                let Ok(permit) = conn_semaphore.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };

                // [1] Kernel peer IP must be in 100.64.0.0/10 before reading any bytes.
                let peer_ip = match test_synthetic_peer_ip {
                    Some(synthetic) if peer_addr.ip().to_canonical().is_loopback() => synthetic,
                    Some(_) => {
                        drop(stream);
                        continue;
                    }
                    None => match tailnet_peer_ipv4(peer_addr.ip()) {
                        Some(v4) => v4,
                        None => {
                            drop(stream);
                            continue;
                        }
                    },
                };

                let tx = ready_tx.clone();
                let api = local_api.clone();
                let expected_user = self_user_id.clone();
                let clk = clock.clone();
                tokio::spawn(async move {
                    let whois_addr = SocketAddr::new(IpAddr::V4(peer_ip), peer_addr.port());
                    // [2] LocalAPI WhoIs before reading HTTP bytes.
                    let whois = match tokio::time::timeout(
                        WHOIS_OUTER_TIMEOUT,
                        api.whois(whois_addr),
                    )
                    .await
                    {
                        Ok(Ok(whois)) => whois,
                        Ok(Err(_)) | Err(_) => {
                            write_tailnet_preflight_error(
                                &mut stream,
                                "503 Service Unavailable",
                                "tailnet_whois_unavailable",
                                "Tailscale LocalAPI WhoIs lookup failed or timed out",
                            )
                            .await;
                            return;
                        }
                    };
                    if whois
                        .validate_peer_admission(peer_ip, &expected_user)
                        .is_err()
                    {
                        write_tailnet_preflight_error(
                            &mut stream,
                            "403 Forbidden",
                            "tailnet_identity_mismatch",
                            "Tailscale WhoIs peer is not an authorized personal node in this tailnet",
                        )
                        .await;
                        return;
                    }

                    // Enforce 2s initial HTTP header read timeout before passing to Hyper.
                    let prefix_bytes = match read_initial_http_headers(
                        &mut stream,
                        TAILNET_HEADER_TIMEOUT,
                    )
                    .await
                    {
                        Ok(bytes) => bytes,
                        Err(HeaderReadError::Timeout) => {
                            write_tailnet_preflight_error(
                                &mut stream,
                                "408 Request Timeout",
                                "tailnet_header_timeout",
                                "timed out waiting for HTTP request headers",
                            )
                            .await;
                            return;
                        }
                        Err(HeaderReadError::TooLarge) => {
                            write_tailnet_preflight_error(
                                &mut stream,
                                "431 Request Header Fields Too Large",
                                "tailnet_header_too_large",
                                "HTTP request headers exceeded limit",
                            )
                            .await;
                            return;
                        }
                        Err(HeaderReadError::ClosedOrIo) => return,
                    };

                    let verified_peer = VerifiedTailnetPeer {
                        peer_ip,
                        peer_port: peer_addr.port(),
                        node_stable_id: whois.node_stable_id,
                        user_id: whois.user_id,
                        verified_at_mono_ms: clk.monotonic_ms(),
                    };
                    let tailnet_stream = TailnetStream {
                        prefix: Cursor::new(prefix_bytes),
                        inner: stream,
                        _conn_permit: permit,
                    };
                    let _ = tx.send((tailnet_stream, verified_peer)).await;
                });
            }
        });
        Self {
            ready_rx,
            acceptor_task,
        }
    }

    async fn accept_ready(&mut self) -> Option<(TailnetStream, VerifiedTailnetPeer)> {
        self.ready_rx.recv().await
    }
}

impl Drop for BoundedTailnetListener {
    fn drop(&mut self) {
        self.acceptor_task.abort();
    }
}

/// Serve accepted tailnet HTTP/1.1 connections with per-connection graceful
/// lifetime retirement (`TAILNET_MAX_CONN_LIFETIME`) and a bounded hard grace
/// cutoff (`TAILNET_CONN_SHUTDOWN_GRACE`).
#[cfg(test)]
pub(super) async fn serve_tailnet(
    listener: BoundedTailnetListener,
    router: Router,
    shutdown_rx: watch::Receiver<bool>,
) {
    serve_tailnet_with_attach(
        listener,
        router,
        None,
        Arc::new(TokioConnTimer),
        shutdown_rx,
    )
    .await;
}

#[cfg(test)]
pub(super) async fn serve_tailnet_with_timer(
    listener: BoundedTailnetListener,
    router: Router,
    timer: Arc<dyn TailnetConnTimer>,
    shutdown_rx: watch::Receiver<bool>,
) {
    serve_tailnet_with_attach(listener, router, None, timer, shutdown_rx).await;
}

pub(super) async fn serve_tailnet_with_attach(
    mut listener: BoundedTailnetListener,
    router: Router,
    attach_state: Option<TailnetAppState>,
    timer: Arc<dyn TailnetConnTimer>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        let accepted = tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept_ready() => accepted,
        };
        let Some((stream, peer)) = accepted else {
            break;
        };
        let conn_router = router.clone();
        let conn_attach = attach_state.clone();
        let conn_timer = timer.clone();
        let conn_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            if let Some(state) = conn_attach
                && super::tailnet_attach::is_tailnet_attach_request_prefix(stream.prefix_slice())
            {
                super::tailnet_attach::serve_tailnet_attach_connection(
                    stream,
                    peer,
                    state,
                    conn_timer,
                    conn_shutdown,
                )
                .await;
                return;
            }
            serve_tailnet_connection(stream, peer, conn_router, conn_timer, conn_shutdown).await;
        });
    }
}

async fn serve_tailnet_connection(
    stream: TailnetStream,
    peer: VerifiedTailnetPeer,
    router: Router,
    timer: Arc<dyn TailnetConnTimer>,
    mut listener_shutdown_rx: watch::Receiver<bool>,
) {
    let io = TokioIo::new(stream);
    let hyper_router = TowerToHyperService::new(router);
    let service =
        hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
            req.extensions_mut().insert(ConnectInfo(peer.clone()));
            let req = req.map(axum::body::Body::new);
            hyper_router.call(req)
        });
    let mut conn = pin!(hyper::server::conn::http1::Builder::new().serve_connection(io, service));
    let mut soft_sleep = timer.sleep(TAILNET_MAX_CONN_LIFETIME);
    let mut hard_sleep = timer.sleep(TAILNET_MAX_CONN_LIFETIME + TAILNET_CONN_SHUTDOWN_GRACE);
    let mut graceful_started = false;

    if *listener_shutdown_rx.borrow() {
        graceful_started = true;
        conn.as_mut().graceful_shutdown();
        hard_sleep = timer.sleep(TAILNET_CONN_SHUTDOWN_GRACE);
    }

    loop {
        tokio::select! {
            biased;
            res = conn.as_mut() => {
                let _ = res;
                break;
            }
            _ = &mut hard_sleep => {
                // Hard cap (`TAILNET_MAX_CONN_LIFETIME + TAILNET_CONN_SHUTDOWN_GRACE`)
                // elapsed: drop connection immediately so a stalled request or slow
                // peer cannot hold the socket or permit indefinitely.
                break;
            }
            _ = &mut soft_sleep, if !graceful_started => {
                // Soft lifetime cap elapsed: stop accepting new HTTP/1.1 requests on
                // this connection (emit `Connection: close` on any in-flight response
                // and close cleanly once flushed; close immediately if idle).
                graceful_started = true;
                conn.as_mut().graceful_shutdown();
            }
            changed = listener_shutdown_rx.changed(), if !graceful_started => {
                if changed.is_err() || *listener_shutdown_rx.borrow() {
                    graceful_started = true;
                    conn.as_mut().graceful_shutdown();
                    hard_sleep = timer.sleep(TAILNET_CONN_SHUTDOWN_GRACE);
                }
            }
        }
    }
}

enum HeaderReadError {
    Timeout,
    TooLarge,
    ClosedOrIo,
}

async fn read_initial_http_headers(
    stream: &mut tokio::net::TcpStream,
    timeout: Duration,
) -> Result<Vec<u8>, HeaderReadError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    loop {
        if has_header_terminator(&buf) {
            return Ok(buf);
        }
        if buf.len() >= MAX_TAILNET_HEADER_BYTES {
            return Err(HeaderReadError::TooLarge);
        }
        let read_res = tokio::time::timeout_at(deadline, stream.read_buf(&mut buf))
            .await
            .map_err(|_| HeaderReadError::Timeout)?;
        match read_res {
            Ok(0) => return Err(HeaderReadError::ClosedOrIo),
            Ok(_) => {}
            Err(_) => return Err(HeaderReadError::ClosedOrIo),
        }
    }
}

fn has_header_terminator(buf: &[u8]) -> bool {
    buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n")
}

async fn write_tailnet_preflight_error(
    stream: &mut tokio::net::TcpStream,
    status_line: &str,
    code: &str,
    message: &str,
) {
    let body = json!({
        "ok": false,
        "code": code,
        "message": message,
        "delivery_state": "not_delivered",
        "retryable": false,
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    })
    .await;
}

/// Strictly isolated state for `tailnet_router`. `app.trusted_extension_ipc`
/// is guaranteed `false`.
#[derive(Clone)]
pub(super) struct TailnetAppState {
    pub(super) app: AppState,
    pub(super) admission: Arc<TailnetAdmissionState>,
    pub(super) local_api: Arc<dyn TailscaleLocalApi>,
    pub(super) self_user_id: String,
    pub(super) expected_host: String,
    inflight_semaphore: Arc<Semaphore>,
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) attach_audit: super::tailnet_attach::TailnetAttachAuditLog,
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) core_socket_override: Option<std::path::PathBuf>,
}

impl TailnetAppState {
    pub(super) fn new(
        mut app: AppState,
        admission: Arc<TailnetAdmissionState>,
        local_api: Arc<dyn TailscaleLocalApi>,
        self_user_id: String,
        expected_host: String,
    ) -> Self {
        // Hard invariant (§1.1): tailnet listener is NEVER trusted extension IPC.
        app.trusted_extension_ipc = false;
        Self {
            app,
            admission,
            local_api,
            self_user_id,
            expected_host,
            inflight_semaphore: Arc::new(Semaphore::new(MAX_TAILNET_INFLIGHT_REQUESTS)),
            attach_audit: super::tailnet_attach::TailnetAttachAuditLog::new(),
            #[cfg(test)]
            core_socket_override: None,
        }
    }
}

/// Narrow tailnet router (§1.1): mounts ONLY `POST /mcp`, `POST /mcp/`,
/// `DELETE /mcp`, and `DELETE /mcp/`. Never mounts `/`, `/health`, `/push/*`,
/// `/extension/*`, or `GET /mcp`.
pub(super) fn tailnet_router(state: TailnetAppState) -> Router {
    let gate_state = state.app.clone();
    Router::new()
        .route("/mcp", post(post_tailnet_mcp).delete(delete_tailnet_mcp))
        .route("/mcp/", post(post_tailnet_mcp).delete(delete_tailnet_mcp))
        .layer(middleware::from_fn_with_state(
            gate_state,
            admitted_backend_gate,
        ))
        .with_state(state)
}

fn tailnet_error_response(
    status: StatusCode,
    rpc_code: i64,
    code: &str,
    message: &str,
    id: Value,
) -> Response {
    let mut resp = json_response(
        status,
        &json!({
            "jsonrpc": "2.0",
            "error": {
                "code": rpc_code,
                "message": message,
                "data": {
                    "code": code,
                    "delivery_state": "not_delivered",
                    "retryable": false,
                }
            },
            "id": id
        }),
    );
    attach_runtime_generation_header(&mut resp);
    resp
}

/// Step [3] HTTP header hygiene (§2.1):
/// - `Host` must strictly match `<bound_ip>:<port>` (anti-DNS-rebinding).
/// - `Origin` must be completely absent (anti-CSRF/browser cross-origin).
/// - `Authorization` must appear exactly once as `Bearer <token>`, must not be
///   empty or malformed, and must NEVER match `HERDR_MCP_TOKEN`.
pub(super) fn extract_and_validate_tailnet_bearer<'a>(
    headers: &'a HeaderMap,
    expected_host: &str,
    workstation_bearer: &[u8],
) -> Result<&'a str, (StatusCode, &'static str, &'static str)> {
    // Host header: exactly one, exact match with expected `<bound_ip>:<port>`.
    let mut host_values = headers.get_all(HOST).iter();
    let Some(first_host) = host_values.next() else {
        return Err((
            StatusCode::FORBIDDEN,
            "tailnet_host_mismatch",
            "missing Host header on tailnet listener",
        ));
    };
    if host_values.next().is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "tailnet_host_mismatch",
            "duplicate Host header on tailnet listener",
        ));
    }
    let Ok(host_str) = first_host.to_str() else {
        return Err((
            StatusCode::FORBIDDEN,
            "tailnet_host_mismatch",
            "invalid Host header encoding",
        ));
    };
    if host_str != expected_host {
        return Err((
            StatusCode::FORBIDDEN,
            "tailnet_host_mismatch",
            "Host header does not match bound tailnet endpoint",
        ));
    }

    // Origin header must be completely absent.
    if headers.contains_key(ORIGIN) {
        return Err((
            StatusCode::FORBIDDEN,
            "tailnet_origin_forbidden",
            "Origin header is forbidden on the tailnet listener",
        ));
    }

    // Authorization header: exactly one, `Bearer <token>`, never HERDR_MCP_TOKEN.
    let mut auth_values = headers.get_all(AUTHORIZATION).iter();
    let Some(first_auth) = auth_values.next() else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "tailnet_auth_failed",
            "missing Authorization bearer token",
        ));
    };
    if auth_values.next().is_some() {
        return Err((
            StatusCode::UNAUTHORIZED,
            "tailnet_auth_failed",
            "duplicate Authorization header is not permitted",
        ));
    }
    let Ok(auth_str) = first_auth.to_str() else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "tailnet_auth_failed",
            "malformed Authorization header",
        ));
    };
    let Some(token) = auth_str.strip_prefix("Bearer ") else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "tailnet_auth_failed",
            "Authorization header must use Bearer scheme",
        ));
    };
    if token.is_empty()
        || token
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err((
            StatusCode::UNAUTHORIZED,
            "tailnet_auth_failed",
            "empty or malformed bearer token",
        ));
    }
    if !workstation_bearer.is_empty() && constant_time_eq(token.as_bytes(), workstation_bearer) {
        return Err((
            StatusCode::UNAUTHORIZED,
            "tailnet_auth_failed",
            "local HERDR_MCP_TOKEN is rejected on the tailnet listener",
        ));
    }
    Ok(token)
}

/// Re-verify WhoIs when a keep-alive connection is older than 30s (§2.3).
pub(super) async fn maybe_reverify_peer(
    state: &TailnetAppState,
    peer: &VerifiedTailnetPeer,
) -> Result<VerifiedTailnetPeer, (StatusCode, &'static str, &'static str)> {
    let now_mono = state.admission.clock().monotonic_ms();
    if now_mono.saturating_sub(peer.verified_at_mono_ms) <= TAILNET_WHOIS_REVERIFY_AGE_MS {
        return Ok(peer.clone());
    }
    let whois_addr = SocketAddr::new(IpAddr::V4(peer.peer_ip), peer.peer_port);
    let whois =
        match tokio::time::timeout(WHOIS_OUTER_TIMEOUT, state.local_api.whois(whois_addr)).await {
            Ok(Ok(w)) => w,
            Ok(Err(_)) | Err(_) => {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "tailnet_whois_unavailable",
                    "Tailscale LocalAPI WhoIs re-verification failed or timed out",
                ));
            }
        };
    if whois
        .validate_peer_admission(peer.peer_ip, &state.self_user_id)
        .is_err()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "tailnet_identity_mismatch",
            "Tailscale WhoIs peer is no longer authorized",
        ));
    }
    Ok(VerifiedTailnetPeer {
        peer_ip: peer.peer_ip,
        peer_port: peer.peer_port,
        node_stable_id: whois.node_stable_id,
        user_id: whois.user_id,
        verified_at_mono_ms: now_mono,
    })
}

/// Enforce `arguments.device` target consistency (§4.3 item 3): when present
/// and non-null, it must equal this runtime's canonical `local_device_id`.
fn validate_tailnet_target_device_argument(
    request: &Value,
    local_device_id: &str,
) -> Result<(), &'static str> {
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return Ok(());
    }
    let Some(device_val) = request.pointer("/params/arguments/device") else {
        return Ok(());
    };
    if device_val.is_null() {
        return Ok(());
    }
    let Some(raw) = device_val.as_str() else {
        return Err("arguments.device must be a canonical device id string");
    };
    let Ok(canonical) = normalize_device_id(raw) else {
        return Err("arguments.device is not a valid canonical device id");
    };
    if canonical != local_device_id {
        return Err("arguments.device does not match this target runtime");
    }
    Ok(())
}

/// Locked 20-second wait clamp (§1.1, §4.3, §7):
/// Applies ONLY to calls that already request waiting:
/// - `herdr_call` with `method == "pane.wait_for_output"`: `params.timeout_ms = min(timeout_ms ?? 20_000, 20_000)`
/// - `herdr_prompt` (and `herdr_call` `agent.task.dispatch`): ONLY when `wait` is an object,
///   `wait.timeout_ms = min(timeout_ms ?? 20_000, 20_000)`. Never invents `wait` when absent/null.
pub(crate) fn clamp_tailnet_wait_budget(request: &mut Value) {
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return;
    }
    let Some(params) = request.get_mut("params").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(tool_name) = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let Some(arguments) = params.get_mut("arguments").and_then(Value::as_object_mut) else {
        return;
    };

    match tool_name.as_str() {
        "herdr_call" => {
            let call_method = arguments
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("");
            if call_method == "pane.wait_for_output" {
                if let Some(call_params) =
                    arguments.get_mut("params").and_then(Value::as_object_mut)
                {
                    clamp_timeout_field(call_params, true);
                }
            } else if call_method == "agent.task.dispatch"
                && let Some(wait_obj) = arguments
                    .get_mut("params")
                    .and_then(Value::as_object_mut)
                    .and_then(|p| p.get_mut("wait"))
                    .and_then(Value::as_object_mut)
            {
                clamp_timeout_field(wait_obj, false);
            }
        }
        "herdr_prompt" => {
            if let Some(wait_obj) = arguments.get_mut("wait").and_then(Value::as_object_mut) {
                clamp_timeout_field(wait_obj, false);
            }
        }
        _ => {}
    }
}

fn clamp_timeout_field(obj: &mut serde_json::Map<String, Value>, replace_null: bool) {
    match obj.get("timeout_ms") {
        None => {
            obj.insert("timeout_ms".to_owned(), json!(TAILNET_WAIT_CLAMP_MS));
        }
        Some(Value::Null) if replace_null => {
            obj.insert("timeout_ms".to_owned(), json!(TAILNET_WAIT_CLAMP_MS));
        }
        Some(value) => {
            if let Some(ms) = value.as_u64()
                && ms > TAILNET_WAIT_CLAMP_MS
            {
                obj.insert("timeout_ms".to_owned(), json!(TAILNET_WAIT_CLAMP_MS));
            }
        }
    }
}

async fn delete_tailnet_mcp(
    State(state): State<TailnetAppState>,
    ConnectInfo(peer): ConnectInfo<VerifiedTailnetPeer>,
    headers: HeaderMap,
) -> Response {
    let Ok(_inflight) = state.inflight_semaphore.clone().try_acquire_owned() else {
        return tailnet_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            -32003,
            "tailnet_overloaded",
            "tailnet listener is at maximum inflight request capacity",
            Value::Null,
        );
    };
    let token = match extract_and_validate_tailnet_bearer(
        &headers,
        &state.expected_host,
        &state.app.bearer_token,
    ) {
        Ok(token) => token,
        Err((status, code, msg)) => {
            return tailnet_error_response(status, -32001, code, msg, Value::Null);
        }
    };
    let effective_peer = match maybe_reverify_peer(&state, &peer).await {
        Ok(peer) => peer,
        Err((status, code, msg)) => {
            return tailnet_error_response(status, -32001, code, msg, Value::Null);
        }
    };
    if let Err(err) = state.admission.admit_request(token, &effective_peer) {
        let (status, code, msg) = err.status_and_code();
        return tailnet_error_response(status, -32001, code, msg, Value::Null);
    }
    if is_stateless_client(&headers, None) {
        return StatusCode::ACCEPTED.into_response();
    }
    let Some(session) = session_id(&headers) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32000, "message": "Bad Request: session required"},
                "id": null
            }),
        );
    };
    if state.app.sessions.remove(session) {
        StatusCode::ACCEPTED.into_response()
    } else {
        json_response(
            StatusCode::NOT_FOUND,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32001, "message": "Session not found"},
                "id": null
            }),
        )
    }
}

/// The `herdr_call` method a tailnet caller must never execute, if any.
///
/// Both terminal namespaces are checked because `mcp::handle` dispatches the
/// explicit `herdr_mcp.core.*` observation/send namespace *before* the
/// `herdr_mcp.terminal.*` namespace gate, so the readonly-only `terminal.*`
/// remote admission never sees `herdr_mcp.core.terminals.send`
/// (`runtime_adapter.rs` `herdr_core_explicit_readonly_call`).
///
/// The classification reuses the existing fail-closed `herdr_call` readonly
/// predicate instead of a new write list: inside these two namespaces anything
/// that is not provably replay-safe and side-effect free is a write, including
/// unknown verbs and future methods.
///
/// Tool name and `arguments` decoding are *not* re-implemented here: the gate
/// reuses `mcp::tool_call`'s own normalization (`mcp::canonical_tool_name` and
/// `mcp::normalize_tool_call_arguments`), so every tool-name alias
/// (`mcp__herdr-mcp__herdr_call`, `herdr_mcp.herdr_call`, …) and the JSON-string
/// `arguments` form are classified exactly as the dispatch path decodes them.
/// A second parser here would be a second contract to keep in sync, and any
/// drift is a bypass.
fn tailnet_refused_terminal_write_method(request: &Value) -> Option<String> {
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let raw_name = request.pointer("/params/name").and_then(Value::as_str)?;
    if mcp::canonical_tool_name(raw_name) != "herdr_call" {
        return None;
    }
    let arguments = match mcp::normalize_tool_call_arguments(request.pointer("/params/arguments")) {
        Ok(arguments) => arguments,
        // Fail closed: `arguments` in a shape the dispatch path refuses to decode
        // is a shape this gate cannot classify, so it is never admitted on the
        // assumption that it carries no terminal write. The wrapped method is
        // unknown here, and caller bytes are never echoed back, so the refusal
        // body names the envelope instead.
        Err(_) => return Some(TAILNET_UNDECODED_HERDR_CALL_LABEL.to_owned()),
    };
    // An absent or non-string `method` cannot reach a backend: `mcp::handle`
    // rejects it with `herdr_call requires arguments.method` before dispatch, so
    // the gate leaves that shape to the existing refusal instead of inventing a
    // second one.
    let method = arguments.get("method").and_then(Value::as_str)?;
    if !crate::progressive_skills::is_terminal_namespace_method(method)
        && !method.starts_with("herdr_mcp.core.")
    {
        return None;
    }
    (!mcp::is_read_only_client_request_method(method)).then(|| method.to_owned())
}

/// Refusal-body `method` label for a `herdr_call` whose `arguments` the gate
/// could not decode. Static, so caller-supplied bytes never reach the response.
const TAILNET_UNDECODED_HERDR_CALL_LABEL: &str = "herdr_call";

/// The `herdr_mcp.terminal.*` remote gate's own refusal body
/// (`terminal_remote_caller_refusal`) in the same `herdr_call` tool-result
/// envelope: the body stays inside `result.content` and the envelope is never
/// `isError`, exactly as an in-runtime refusal is returned.
fn tailnet_terminal_write_refusal_response(
    request: &Value,
    method: &str,
    transport: &'static str,
    request_id: Option<&str>,
    timing_ms: &Value,
) -> Value {
    let refusal = crate::terminal_router::terminal_remote_caller_refusal(method);
    let text = serde_json::to_string(&refusal).unwrap_or_else(|_| "{}".to_owned());
    let mut response = json!({
        "jsonrpc": "2.0",
        "id": request.get("id").cloned().unwrap_or(Value::Null),
        "result": {"content": [{"type": "text", "text": text}]},
    });
    crate::observability::attach_tool_observability(
        &mut response,
        transport,
        request_id,
        timing_ms,
    );
    response
}

async fn post_tailnet_mcp(
    State(state): State<TailnetAppState>,
    ConnectInfo(peer): ConnectInfo<VerifiedTailnetPeer>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let started_at_ms = epoch_ms();

    let Ok(_inflight) = state.inflight_semaphore.clone().try_acquire_owned() else {
        return tailnet_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            -32003,
            "tailnet_overloaded",
            "tailnet listener is at maximum inflight request capacity",
            Value::Null,
        );
    };

    // [3] Header hygiene: Host, Origin absent, single Bearer (never HERDR_MCP_TOKEN).
    // Note: x-herdr-edge-* and x-herdr-transport are NEVER read or trusted here.
    let token = match extract_and_validate_tailnet_bearer(
        &headers,
        &state.expected_host,
        &state.app.bearer_token,
    ) {
        Ok(token) => token,
        Err((status, code, msg)) => {
            return tailnet_error_response(status, -32001, code, msg, Value::Null);
        }
    };

    if body.len() > MAX_REQUEST_BYTES {
        return tailnet_error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            -32600,
            "request_body_too_large",
            "Request body too large",
            Value::Null,
        );
    }

    // [2b] Re-verify WhoIs on long-lived keep-alive connections (>30s).
    let effective_peer = match maybe_reverify_peer(&state, &peer).await {
        Ok(peer) => peer,
        Err((status, code, msg)) => {
            return tailnet_error_response(status, -32001, code, msg, Value::Null);
        }
    };

    // [4]–[6] Revocation snapshot barrier, Ed25519 direct token verify, WhoIs cross-check.
    let admitted = match state.admission.admit_request(token, &effective_peer) {
        Ok(admitted) => admitted,
        Err(err) => {
            let (status, code, msg) = err.status_and_code();
            return tailnet_error_response(status, -32001, code, msg, Value::Null);
        }
    };

    // [7] F1 runtime identity pin fence (x-herdr-expected-instance / generation).
    if let Err(reason) = expected_runtime_identity_fence(&state.app, &headers) {
        return tailnet_error_response(
            StatusCode::CONFLICT,
            -32002,
            "runtime_identity_mismatch",
            reason,
            Value::Null,
        );
    }

    let (caller_lease_holder_id, caller_lease_epoch, caller_lease_token) =
        match caller_mutation_lease_headers(&headers) {
            Ok(triple) => triple,
            Err(()) => {
                return tailnet_error_response(
                    StatusCode::BAD_REQUEST,
                    -32600,
                    "invalid_lease_headers",
                    "Invalid mutation lease header context",
                    Value::Null,
                );
            }
        };

    let mut request: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if !value.is_array() => value,
        Ok(_) => {
            return tailnet_error_response(
                StatusCode::BAD_REQUEST,
                -32600,
                "batch_not_supported",
                "Batch requests are not supported by the Rust candidate",
                Value::Null,
            );
        }
        Err(error) => {
            return tailnet_error_response(
                StatusCode::BAD_REQUEST,
                -32700,
                "parse_error",
                &format!("Parse error: {error}"),
                Value::Null,
            );
        }
    };

    if let Err(reason) =
        validate_tailnet_target_device_argument(&request, state.admission.local_device_id())
    {
        return tailnet_error_response(
            StatusCode::BAD_REQUEST,
            -32602,
            "device_mismatch",
            reason,
            request.get("id").cloned().unwrap_or(Value::Null),
        );
    }

    // Locked 20-second wait clamp before dispatch.
    clamp_tailnet_wait_budget(&mut request);

    let stateless = is_stateless_client(&headers, Some(&request));
    let request_session = session_id(&headers).map(str::to_owned);
    if !stateless
        && let Some(session) = request_session.as_deref()
        && !state.app.sessions.contains_touch(session)
    {
        return json_response(
            StatusCode::NOT_FOUND,
            &json!({
                "jsonrpc": "2.0",
                "error": {"code": -32001, "message": "Session not found"},
                "id": request.get("id").cloned().unwrap_or(Value::Null)
            }),
        );
    }

    let wire_request_id = headers
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(crate::observability::sanitize_request_id)
        .or_else(|| crate::observability::request_id_from_jsonrpc_id(request.get("id")));
    let context_request_id = wire_request_id.clone();

    // Tailnet callers never reach a terminal write through `herdr_call`.
    // `herdr_mcp.core.*` is dispatched in `mcp::handle` *ahead* of the
    // `herdr_mcp.terminal.*` remote gate, so `herdr_mcp.core.terminals.send`
    // is a terminal write the readonly-only `terminal.*` gate does not cover.
    // Refuse it here — before any runtime dispatch, ledger entry, or backend
    // socket interaction — with the exact `terminal.*` gate code and shape.
    if let Some(refused_method) = tailnet_refused_terminal_write_method(&request) {
        let finished_ms = epoch_ms();
        let timing_ms =
            crate::observability::timing_ms(0, 0, finished_ms.saturating_sub(started_at_ms));
        let transport = transport_label(TransportKind::Tailnet);
        let response = tailnet_terminal_write_refusal_response(
            &request,
            &refused_method,
            transport,
            wire_request_id.as_deref(),
            &timing_ms,
        );
        let mut http_response = if wants_sse(&headers, &request) {
            sse_response(&response, None)
        } else {
            json_response(StatusCode::OK, &response)
        };
        attach_runtime_generation_header(&mut http_response);
        return http_response;
    }

    let blocking_state = state.app.clone();
    let blocking_request = request.clone();
    let caller_device_id = admitted.caller_device_id;
    let request_cancellation = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _request_cancellation_on_drop =
        RequestCancellationOnDrop(std::sync::Arc::clone(&request_cancellation));
    let blocking_cancellation = std::sync::Arc::clone(&request_cancellation);

    #[cfg(test)]
    let lock_token = crate::test_env::lock_token_if_owned();
    let handled = match run_business_blocking(move || {
        #[cfg(test)]
        let _adopted_test_lock = crate::test_env::adopt_lock_token(lock_token);
        crate::observability::reset_connect_ms();
        let dispatch_started_ms = epoch_ms();
        let context = RuntimeContext {
            client: &blocking_state.client,
            cache: &blocking_state.cache,
            exec: &blocking_state.exec,
            prompt: &blocking_state.prompt,
            skill: &blocking_state.skill,
            state_store: &blocking_state.state_store,
            // Tailnet listener is NEVER trusted extension IPC; browser authority is always empty.
            caller_webchat_control_grants: &[],
            caller_webchat_authorization: None,
            caller_browser_session: None,
            caller_page_assist_grants: &[],
            caller_browser_on_other_device: false,
            caller_relayed_source_turn: None,
            caller_lease_holder_id: caller_lease_holder_id.as_deref(),
            caller_lease_epoch,
            caller_lease_token: caller_lease_token.as_deref(),
            local_device_id: blocking_state.local_device_id.as_deref(),
            caller_tailnet_device_id: Some(caller_device_id.as_str()),
            browser_actuator: Some(&blocking_state.browser_actuation),
            browser_mutation_gate: Some(&blocking_state.browser_mutation_gate),
            browser_mutation_admission: Some(&blocking_state.browser_mutation_admission),
            wire_request_id: context_request_id.as_deref(),
            request_cancellation: Some(blocking_cancellation.as_ref()),
            runtime_backend: &blocking_state.runtime_backend,
            admitted_config: Some(&blocking_state.admitted_config),
            trusted_local_ipc: false,
            caller_transport_is_relay: false,
        };
        let response =
            super::handle_mcp_and_record_progress(&blocking_state, &blocking_request, &context);
        (response, dispatch_started_ms)
    })
    .await
    {
        Ok(handled) => handled,
        Err(_) => {
            return mcp_blocking_overloaded_response(
                request.get("id").cloned().unwrap_or(Value::Null),
            );
        }
    };

    let (response, dispatch_started_ms) = match handled {
        Ok(handled) => handled,
        Err(_) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32603, "message": "Internal error"},
                    "id": request.get("id").cloned().unwrap_or(Value::Null)
                }),
            );
        }
    };
    let Some(mut response) = response else {
        return StatusCode::ACCEPTED.into_response();
    };

    let finished_ms = epoch_ms();
    let queue_ms = dispatch_started_ms.saturating_sub(started_at_ms);
    let connect_ms = crate::observability::connect_ms();
    let execute_ms = finished_ms
        .saturating_sub(dispatch_started_ms)
        .saturating_sub(connect_ms);
    // Hardcoded by listener (§5.2): never read x-herdr-transport or x-herdr-edge-*.
    let transport = transport_label(TransportKind::Tailnet);
    debug_assert_eq!(transport, TRANSPORT_TAILNET);
    let request_id = wire_request_id;
    let timing_ms = crate::observability::timing_ms(queue_ms, connect_ms, execute_ms);

    if request.get("method").and_then(Value::as_str) == Some("tools/call") {
        crate::observability::attach_tool_observability(
            &mut response,
            transport,
            request_id.as_deref(),
            &timing_ms,
        );
    }

    let issued_session = if !stateless
        && request_session.is_none()
        && request.get("method").and_then(Value::as_str) == Some("initialize")
        && response.get("result").is_some()
    {
        match state.app.sessions.issue(state.app.cache.boot_id()) {
            Some(session) => Some(session),
            None => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({
                        "jsonrpc": "2.0",
                        "error": {"code": -32603, "message": "transport session registry unavailable"},
                        "id": request.get("id").cloned().unwrap_or(Value::Null)
                    }),
                );
            }
        }
    } else {
        None
    };

    let mut http_response = if wants_sse(&headers, &request) {
        sse_response(&response, issued_session.as_deref())
    } else {
        json_response_with_session(StatusCode::OK, &response, issued_session.as_deref())
    };
    attach_runtime_generation_header(&mut http_response);

    if request.get("method").and_then(Value::as_str) == Some("tools/call")
        && let Some(tool) = request.pointer("/params/name").and_then(Value::as_str)
    {
        let call = (tool == "herdr_call")
            .then(|| {
                request
                    .pointer("/params/arguments/method")
                    .and_then(Value::as_str)
            })
            .flatten()
            .map(str::to_owned);
        let user_agent = headers
            .get("user-agent")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-")
            .to_owned();
        state.app.activity.record(McpActivityRecord {
            at_ms: started_at_ms,
            tool: tool.to_owned(),
            call,
            user_agent,
            status: http_response.status().as_u16(),
            transport,
            timing_ms,
            request_id,
        });
    }
    http_response
}

struct RunningTailnetListener {
    bound_ip: Ipv4Addr,
    bound_port: u16,
    node_stable_id: String,
    user_id: String,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl RunningTailnetListener {
    async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Manages the lifecycle of the tailnet TCP listener: LocalAPI polling every
/// 15s, bind on `100.64.0.0/10`, zero-gap IP rebind (bind new before dropping
/// old), immediate teardown on disconnect or device revocation, and fail-closed
/// bind failure (never falls back to `0.0.0.0`).
pub(super) struct TailnetListenerSupervisor {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl TailnetListenerSupervisor {
    pub(super) fn spawn(
        app: AppState,
        tailnet_config: TailnetConfig,
        admission: Arc<TailnetAdmissionState>,
        local_api: Arc<dyn TailscaleLocalApi>,
        status: Arc<RwLock<TailnetRuntimeStatus>>,
    ) -> Self {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let preferred_ip = tailnet_config
            .bind_address
            .as_deref()
            .and_then(parse_tailnet_ipv4);
        let tailnet_port = tailnet_config.port;

        let task = tokio::spawn(async move {
            let mut active: Option<RunningTailnetListener> = None;
            let mut interval = tokio::time::interval(TAILNET_SUPERVISOR_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                reconcile_tailnet_listener_once(
                    &app,
                    tailnet_port,
                    preferred_ip,
                    &admission,
                    &local_api,
                    &status,
                    &mut active,
                )
                .await;

                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {}
                }
            }

            if let Some(running) = active.take() {
                running.stop().await;
            }
            if let Ok(mut guard) = status.write() {
                *guard = TailnetRuntimeStatus::stopped("stopped_shutdown", "tailnet_shutdown");
            }
        });

        Self { shutdown_tx, task }
    }

    pub(super) async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
    }
}

async fn reconcile_tailnet_listener_once(
    app: &AppState,
    tailnet_port: u16,
    preferred_ip: Option<Ipv4Addr>,
    admission: &Arc<TailnetAdmissionState>,
    local_api: &Arc<dyn TailscaleLocalApi>,
    status: &Arc<RwLock<TailnetRuntimeStatus>>,
    active: &mut Option<RunningTailnetListener>,
) {
    let rev_summary = admission.summary();

    // If a verified snapshot declared this target device revoked, tear down immediately.
    if admission.is_target_device_revoked() {
        if let Some(running) = active.take() {
            running.stop().await;
        }
        if let Ok(mut guard) = status.write() {
            let mut s = TailnetRuntimeStatus::stopped("stopped_revoked", "device_revoked");
            s.revocation_initialized = rev_summary.initialized;
            s.revocation_seq = rev_summary.revocation_seq;
            *guard = s;
        }
        return;
    }

    let local_status = match local_api.status().await {
        Ok(s) => s,
        Err(_) => {
            if let Some(running) = active.take() {
                running.stop().await;
            }
            if let Ok(mut guard) = status.write() {
                let mut s = TailnetRuntimeStatus::stopped(
                    "stopped_unavailable",
                    "tailnet_localapi_unavailable",
                );
                s.revocation_initialized = rev_summary.initialized;
                s.revocation_seq = rev_summary.revocation_seq;
                *guard = s;
            }
            return;
        }
    };

    let Some(target_ip) = local_status.select_bind_ipv4(preferred_ip) else {
        if let Some(running) = active.take() {
            running.stop().await;
        }
        if let Ok(mut guard) = status.write() {
            let mut s = TailnetRuntimeStatus::stopped(
                "stopped_unavailable",
                "tailnet_localapi_unavailable",
            );
            s.revocation_initialized = rev_summary.initialized;
            s.revocation_seq = rev_summary.revocation_seq;
            *guard = s;
        }
        return;
    };

    // Already listening on the same IP, port, node, and user -> just refresh status fields.
    if let Some(running) = active.as_ref()
        && running.bound_ip == target_ip
        && running.bound_port == tailnet_port
        && running.node_stable_id == local_status.self_node_stable_id
        && running.user_id == local_status.self_user_id
        && !running.task.is_finished()
    {
        if let Ok(mut guard) = status.write() {
            *guard = TailnetRuntimeStatus::listening(
                target_ip,
                tailnet_port,
                running.node_stable_id.clone(),
                running.user_id.clone(),
                rev_summary.initialized,
                rev_summary.revocation_seq,
            );
        }
        return;
    }

    // If rebinding to the SAME IP:port (e.g. user/node changed or task died), drop old first
    // so the port is free. If IP changed, bind the new IP first for minimal cutover gap (§1.3).
    if active
        .as_ref()
        .is_some_and(|r| r.bound_ip == target_ip && r.bound_port == tailnet_port)
        && let Some(old) = active.take()
    {
        old.stop().await;
    }

    // Hard invariant: never bind anything outside 100.64.0.0/10 or port == 0 / runtime_port.
    if !is_tailnet_ipv4(target_ip) || tailnet_port == 0 || tailnet_port == app.listen_port {
        if let Some(old) = active.take() {
            old.stop().await;
        }
        if let Ok(mut guard) = status.write() {
            *guard = TailnetRuntimeStatus::stopped("stopped_bind_failed", "invalid_tailnet_config");
        }
        return;
    }

    let bind_addr = SocketAddr::new(IpAddr::V4(target_ip), tailnet_port);
    let tcp_listener = match tokio::net::TcpListener::bind(bind_addr).await {
        Ok(listener) => listener,
        Err(_) => {
            // New bind failed -> stop stale old listener too, never fall back to 0.0.0.0.
            if let Some(old) = active.take() {
                old.stop().await;
            }
            if let Ok(mut guard) = status.write() {
                let mut s =
                    TailnetRuntimeStatus::stopped("stopped_bind_failed", "tailnet_bind_failed");
                s.revocation_initialized = rev_summary.initialized;
                s.revocation_seq = rev_summary.revocation_seq;
                *guard = s;
            }
            return;
        }
    };

    let bounded = match BoundedTailnetListener::new(
        tcp_listener,
        target_ip,
        tailnet_port,
        local_api.clone(),
        local_status.self_user_id.clone(),
        admission.clock().clone(),
    ) {
        Ok(bounded) => bounded,
        Err(_) => {
            if let Some(old) = active.take() {
                old.stop().await;
            }
            if let Ok(mut guard) = status.write() {
                *guard =
                    TailnetRuntimeStatus::stopped("stopped_bind_failed", "invalid_tailnet_config");
            }
            return;
        }
    };

    let expected_host = format!("{target_ip}:{tailnet_port}");
    let tailnet_state = TailnetAppState::new(
        app.clone(),
        admission.clone(),
        local_api.clone(),
        local_status.self_user_id.clone(),
        expected_host,
    );
    let attach_state = tailnet_state.clone();
    let router = tailnet_router(tailnet_state);
    let (listener_shutdown_tx, listener_shutdown_rx) = watch::channel(false);
    let listener_task = tokio::spawn(async move {
        serve_tailnet_with_attach(
            bounded,
            router,
            Some(attach_state),
            Arc::new(TokioConnTimer),
            listener_shutdown_rx,
        )
        .await;
    });

    // Cut over: stop old listener (if IP changed) only after the new listener is bound & running.
    if let Some(old) = active.replace(RunningTailnetListener {
        bound_ip: target_ip,
        bound_port: tailnet_port,
        node_stable_id: local_status.self_node_stable_id.clone(),
        user_id: local_status.self_user_id.clone(),
        shutdown_tx: listener_shutdown_tx,
        task: listener_task,
    }) {
        old.stop().await;
    }

    if let Ok(mut guard) = status.write() {
        *guard = TailnetRuntimeStatus::listening(
            target_ip,
            tailnet_port,
            local_status.self_node_stable_id,
            local_status.self_user_id,
            rev_summary.initialized,
            rev_summary.revocation_seq,
        );
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::exec_sessions::ExecRegistry;
    use crate::herdr::HerdrClient;
    use crate::mcp::BrowserMutationAdmission;
    use crate::mcp_http::{
        BrowserActuationBroker, McpActivityRegistry, SessionRegistry, candidate_router,
        runtime_started_at_ms,
    };
    use crate::prompt::PromptRegistry;
    use crate::skill::SkillService;
    use crate::state_cache::EventCache;
    use crate::state_store::StateStore;
    use crate::tailnet_auth::test_support::{FakeTailnetClock, TestEd25519Keypair};
    use crate::tailnet_auth::{
        DIRECT_REVOCATION_SNAPSHOT_TTL_MS, DirectRevocationSnapshot, DirectTokenClaims,
        REVOCATION_FLOOR_FILE_NAME, SnapshotIngestError, sha256_hex,
    };
    use crate::tailnet_localapi::{LocalApiError, LocalApiFuture, TailnetStatus, TailnetWhoIs};
    use axum::body::Body;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tower::ServiceExt as _;

    pub(in crate::mcp_http) const TARGET_DEV: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
    pub(in crate::mcp_http) const CALLER_DEV_A: &str = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAW";
    pub(in crate::mcp_http) const BASE_NOW_MS: u64 = 1_796_352_000_000;
    pub(in crate::mcp_http) const SELF_USER_ID: &str = "123456789";
    pub(in crate::mcp_http) const CALLER_NODE_ID: &str = "nCALLER01CNTRL";
    pub(in crate::mcp_http) const TEST_KID: &str = "dtk-2026-12";

    fn unique_test_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "herdr-a5a-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(in crate::mcp_http) struct FakeLocalApi {
        status_res: RwLock<Result<TailnetStatus, LocalApiError>>,
        whois_res: RwLock<Result<TailnetWhoIs, LocalApiError>>,
        whois_peer_ports: Mutex<Vec<u16>>,
        whois_tx: watch::Sender<usize>,
    }

    impl FakeLocalApi {
        pub(in crate::mcp_http) fn new(
            peer_ip: Ipv4Addr,
            peer_node_id: &str,
            user_id: &str,
        ) -> Self {
            let (whois_tx, _) = watch::channel(0usize);
            Self {
                status_res: RwLock::new(Ok(TailnetStatus {
                    backend_state: "Running".to_owned(),
                    self_node_stable_id: "nTARGET01CNTRL".to_owned(),
                    self_user_id: user_id.to_owned(),
                    tailscale_ipv4s: vec![Ipv4Addr::new(100, 64, 1, 10)],
                })),
                whois_res: RwLock::new(Ok(TailnetWhoIs {
                    node_stable_id: peer_node_id.to_owned(),
                    node_key: "nodekey:test".to_owned(),
                    addresses: vec![IpAddr::V4(peer_ip)],
                    user_id: user_id.to_owned(),
                    tags: vec![],
                    expired: false,
                    has_sharer: false,
                })),
                whois_peer_ports: Mutex::new(Vec::new()),
                whois_tx,
            }
        }

        pub(in crate::mcp_http) fn set_whois(&self, next: Result<TailnetWhoIs, LocalApiError>) {
            *self.whois_res.write().unwrap() = next;
        }

        #[cfg_attr(not(unix), allow(dead_code))]
        pub(in crate::mcp_http) fn whois_peer_ports(&self) -> Vec<u16> {
            self.whois_peer_ports.lock().unwrap().clone()
        }

        #[cfg_attr(not(unix), allow(dead_code))]
        pub(in crate::mcp_http) async fn wait_whois_calls(&self, min: usize) {
            let mut rx = self.whois_tx.subscribe();
            tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|&c| c >= min))
                .await
                .expect("whois wait timeout")
                .unwrap();
        }
    }

    impl TailscaleLocalApi for FakeLocalApi {
        fn status(&self) -> LocalApiFuture<'_, TailnetStatus> {
            let res = self.status_res.read().unwrap().clone();
            Box::pin(async move { res })
        }

        fn whois(&self, peer_addr: SocketAddr) -> LocalApiFuture<'_, TailnetWhoIs> {
            let count = {
                let mut ports = self.whois_peer_ports.lock().unwrap();
                ports.push(peer_addr.port());
                ports.len()
            };
            self.whois_tx.send_replace(count);
            let res = self.whois_res.read().unwrap().clone();
            Box::pin(async move { res })
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    struct VirtualConnTimer {
        clock: Arc<FakeTailnetClock>,
        mono_tx: watch::Sender<u64>,
        waiting_tx: watch::Sender<usize>,
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    struct ConnTimerWaiterGuard {
        waiting_tx: watch::Sender<usize>,
    }

    impl Drop for ConnTimerWaiterGuard {
        fn drop(&mut self) {
            self.waiting_tx.send_modify(|count| {
                *count = count.saturating_sub(1);
            });
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    impl VirtualConnTimer {
        fn new(clock: Arc<FakeTailnetClock>) -> Arc<Self> {
            let (mono_tx, _) = watch::channel(clock.monotonic_ms());
            let (waiting_tx, _) = watch::channel(0_usize);
            Arc::new(Self {
                clock,
                mono_tx,
                waiting_tx,
            })
        }

        fn advance_ms(&self, delta_ms: u64) {
            self.clock.advance_ms(delta_ms);
            let _ = self.mono_tx.send(self.clock.monotonic_ms());
        }

        async fn wait_for_waiters_at_least(&self, min_count: usize) {
            let mut rx = self.waiting_tx.subscribe();
            let _ = rx.wait_for(|&count| count >= min_count).await;
        }

        async fn wait_for_waiters_at_most(&self, max_count: usize) {
            let mut rx = self.waiting_tx.subscribe();
            let _ = rx.wait_for(|&count| count <= max_count).await;
        }
    }

    impl TailnetConnTimer for VirtualConnTimer {
        fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            let delta_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
            let target = self.clock.monotonic_ms().saturating_add(delta_ms);
            let mut rx = self.mono_tx.subscribe();
            let waiting_tx = self.waiting_tx.clone();
            Box::pin(async move {
                waiting_tx.send_modify(|count| *count += 1);
                let _guard = ConnTimerWaiterGuard { waiting_tx };
                let _ = rx.wait_for(|&now| now >= target).await;
            })
        }
    }

    pub(in crate::mcp_http) fn build_app_state(
        root: &Path,
        socket: Option<&Path>,
        snapshot: Value,
    ) -> AppState {
        runtime_started_at_ms();
        let client = HerdrClient::new(
            socket
                .map(Path::to_path_buf)
                .unwrap_or_else(|| root.join("missing-herdr.sock")),
        );
        let cache = Arc::new(EventCache::from_snapshot_for_test(snapshot));
        let state_store = Arc::new(Mutex::new(
            StateStore::open_in_dir(root, "state-a5a").unwrap(),
        ));
        let prompt =
            PromptRegistry::with_runtime(state_store.clone(), cache.clone(), client.clone());
        AppState {
            client,
            cache,
            exec: ExecRegistry::new(root.join("exec")).unwrap(),
            prompt,
            skill: SkillService::new(),
            state_store,
            sessions: SessionRegistry::default(),
            activity: McpActivityRegistry::default(),
            bearer_token: Arc::<[u8]>::from(b"workstation-local-secret-token".to_vec()),
            trusted_extension_ipc: false,
            listen_port: 8772,
            runtime_generation: Some("gen-a5a-test".to_owned()),
            local_device_id: Some(TARGET_DEV.to_owned()),
            browser_actuation: BrowserActuationBroker::default(),
            browser_mutation_gate: Arc::new(RwLock::new(())),
            browser_mutation_admission: Arc::new(BrowserMutationAdmission::default()),
            runtime_backend: crate::test_env::tui_backend_selection(),
            admitted_config: crate::test_env::pinned_tui_admission(root),
            tailnet_status: Arc::new(RwLock::new(TailnetRuntimeStatus::disabled())),
            host_status: None,
            mcp_success_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dispatch_hang_gate: None,
        }
    }

    pub(in crate::mcp_http) fn make_claims(
        iat_ms: u64,
        min_seq: u64,
        caller_dev: &str,
        jti: &str,
    ) -> DirectTokenClaims {
        DirectTokenClaims {
            v: 1,
            kid: TEST_KID.to_owned(),
            jti: jti.to_owned(),
            iss: "https://edge.example.com".to_owned(),
            caller_device_id: caller_dev.to_owned(),
            caller_tailnet_node_id: CALLER_NODE_ID.to_owned(),
            caller_tailnet_user_id: SELF_USER_ID.to_owned(),
            target_device_id: TARGET_DEV.to_owned(),
            iat_ms,
            exp_ms: iat_ms + 900_000,
            min_revocation_seq: min_seq,
        }
    }

    pub(in crate::mcp_http) fn make_snapshot(
        issued_at_ms: u64,
        seq: u64,
    ) -> DirectRevocationSnapshot {
        DirectRevocationSnapshot {
            v: 1,
            kid: TEST_KID.to_owned(),
            iss: "https://edge.example.com".to_owned(),
            target_device_id: TARGET_DEV.to_owned(),
            target_device_active: true,
            revocation_seq: seq,
            issued_at_ms,
            valid_until_ms: issued_at_ms + DIRECT_REVOCATION_SNAPSHOT_TTL_MS,
            deny_all: false,
            revoked_token_digests: vec![],
            revoked_caller_device_ids: vec![],
        }
    }

    struct LiveTailnetHarness {
        url: String,
        expected_host: String,
        base_url: String,
        http: reqwest::Client,
        app_state: AppState,
        admission: Arc<TailnetAdmissionState>,
        fake_localapi: Arc<FakeLocalApi>,
        clock: Arc<FakeTailnetClock>,
        keys: TestEd25519Keypair,
        shutdown_tx: watch::Sender<bool>,
        server_task: JoinHandle<()>,
    }

    impl LiveTailnetHarness {
        async fn start(root: &Path, socket: Option<&Path>, snapshot: Value) -> Self {
            let clock = Arc::new(FakeTailnetClock::new(BASE_NOW_MS, 10_000));
            let app_state = build_app_state(root, socket, snapshot);
            Self::start_with_state_and_timer(root, app_state, clock, Arc::new(TokioConnTimer)).await
        }

        #[cfg_attr(not(unix), allow(dead_code))]
        async fn start_with_app_state(root: &Path, app_state: AppState) -> Self {
            let clock = Arc::new(FakeTailnetClock::new(BASE_NOW_MS, 10_000));
            Self::start_with_state_and_timer(root, app_state, clock, Arc::new(TokioConnTimer)).await
        }

        #[cfg_attr(not(unix), allow(dead_code))]
        async fn start_with_virtual_timer(
            root: &Path,
            socket: Option<&Path>,
            snapshot: Value,
        ) -> (Self, Arc<VirtualConnTimer>) {
            let clock = Arc::new(FakeTailnetClock::new(BASE_NOW_MS, 10_000));
            let timer = VirtualConnTimer::new(clock.clone());
            let app_state = build_app_state(root, socket, snapshot);
            let harness =
                Self::start_with_state_and_timer(root, app_state, clock, timer.clone()).await;
            (harness, timer)
        }

        async fn start_with_state_and_timer(
            root: &Path,
            app_state: AppState,
            clock: Arc<FakeTailnetClock>,
            conn_timer: Arc<dyn TailnetConnTimer>,
        ) -> Self {
            let keys = TestEd25519Keypair::from_seed(TEST_KID, [42u8; 32]);
            let peer_ip = Ipv4Addr::new(100, 64, 5, 21);
            let fake_localapi = Arc::new(FakeLocalApi::new(peer_ip, CALLER_NODE_ID, SELF_USER_ID));
            let local_api_dyn: Arc<dyn TailscaleLocalApi> = fake_localapi.clone();

            let floor_path = root.join(REVOCATION_FLOOR_FILE_NAME);
            let admission = Arc::new(
                TailnetAdmissionState::new(TARGET_DEV.to_owned(), Some(floor_path), clock.clone())
                    .unwrap(),
            );
            admission.set_public_keys(&keys.public_keys_map()).unwrap();

            let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let bound = tcp.local_addr().unwrap();
            let expected_host = format!("127.0.0.1:{}", bound.port());
            let bounded = BoundedTailnetListener::new_for_local_test(
                tcp,
                peer_ip,
                local_api_dyn.clone(),
                SELF_USER_ID.to_owned(),
                clock.clone(),
            )
            .unwrap();

            let tailnet_state = TailnetAppState::new(
                app_state.clone(),
                admission.clone(),
                local_api_dyn,
                SELF_USER_ID.to_owned(),
                expected_host.clone(),
            );
            let router = tailnet_router(tailnet_state);
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let server_task = tokio::spawn(async move {
                serve_tailnet_with_timer(bounded, router, conn_timer, shutdown_rx).await;
            });

            let http = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap();

            Self {
                url: format!("http://{expected_host}/mcp"),
                base_url: format!("http://{expected_host}"),
                expected_host,
                http,
                app_state,
                admission,
                fake_localapi,
                clock,
                keys,
                shutdown_tx,
                server_task,
            }
        }

        fn ingest_initial_snapshot(&self, seq: u64) {
            let env = self
                .keys
                .sign_revocation_snapshot(&make_snapshot(self.clock.wall_ms(), seq));
            self.admission.ingest_snapshot_envelope(&env, None).unwrap();
        }

        fn mint_token(&self, min_seq: u64) -> String {
            self.keys.sign_direct_token(&make_claims(
                self.clock.wall_ms(),
                min_seq,
                CALLER_DEV_A,
                "dtok_0123456789abcdef0123456789abcdef",
            ))
        }

        async fn post_mcp(&self, token: &str, body: Value) -> (StatusCode, Value) {
            let resp = self
                .http
                .post(&self.url)
                .header(HOST, &self.expected_host)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .unwrap();
            let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
            let text = resp.text().await.unwrap();
            let parsed: Value = serde_json::from_str(&text)
                .unwrap_or_else(|e| panic!("non-json response ({status}): {text} ({e})"));
            (status, parsed)
        }
    }

    impl Drop for LiveTailnetHarness {
        fn drop(&mut self) {
            let _ = self.shutdown_tx.send(true);
            self.server_task.abort();
        }
    }

    fn parse_tool_text(rpc_resp: &Value) -> Value {
        let text = rpc_resp["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result text");
        serde_json::from_str(text).expect("tool result JSON")
    }

    fn run_with_env_lock<F: Future<Output = ()>>(future: F) {
        let _env_guard = crate::test_env::lock();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future);
    }

    /// Main acceptance path (real local TCP + fake LocalAPI + test Ed25519 keypair):
    /// `server/discover`, read `tools/call`, write `tools/call` (`herdr_fs_write`)
    /// with `transport: "tailnet"` and `tailnet:<dev>` idempotent replay +
    /// narrow router isolation + F1 identity fence + Host/Origin/device checks.
    #[test]
    fn tailnet_main_path_discover_read_write_replay_and_surface_isolation() {
        run_with_env_lock(async {
            let root = unique_test_dir("main");
            let work_dir = root.join("workspace");
            std::fs::create_dir_all(&work_dir).unwrap();
            let target_file = work_dir.join("hello.txt");
            let work_str = work_dir.display().to_string();
            let harness = LiveTailnetHarness::start(
            &root,
            None,
            json!({
                "workspaces": [{"id": "w1", "workspace_id": "w1", "label": "proj", "worktree": {"checkout_path": work_str}}],
                "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": work_str}],
                "agents": []
            }),
        )
        .await;
            harness.ingest_initial_snapshot(1);
            let token = harness.mint_token(1);

            // 1) server/discover succeeds and exposes F1 identity & capability fields.
            let (status, discover) = harness
                .post_mcp(
                    &token,
                    json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}}),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(discover["result"]["_meta"]["herdr_device_id"], TARGET_DEV);
            let caps = discover["result"]["_meta"]["herdr_capabilities"]
                .as_array()
                .unwrap();
            assert!(caps.iter().any(|v| v == "runtime_identity_fence.v1"));

            // 2) Write tools/call (herdr_fs_write) succeeds with transport="tailnet"
            //    and replays idempotently under scope `tailnet:<caller_dev>`.
            let write_req = json!({
                "jsonrpc": "2.0",
                "id": "req-write-1",
                "method": "tools/call",
                "params": {
                    "name": "herdr_fs_write",
                    "arguments": {
                        "path": target_file.display().to_string(),
                        "content": "hello over tailnet\n",
                        "client_request_id": "cid-tailnet-write-1"
                    }
                }
            });
            let (status, write_resp) = harness.post_mcp(&token, write_req.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(write_resp["result"]["transport"], "tailnet");
            assert!(write_resp["result"]["timing_ms"]["execute"].is_u64());
            assert_eq!(write_resp["result"]["request_id"], "req-write-1");
            let write_body = parse_tool_text(&write_resp);
            assert_eq!(write_body["ok"], true, "write body: {write_body}");
            assert_eq!(
                std::fs::read_to_string(&target_file).unwrap(),
                "hello over tailnet\n"
            );

            // Same caller replays with same client_request_id -> idempotent replay.
            let (status, replay_resp) = harness.post_mcp(&token, write_req).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(replay_resp["result"]["transport"], "tailnet");
            let replay_body = parse_tool_text(&replay_resp);
            assert_eq!(replay_body["ok"], true, "replay body: {replay_body}");
            assert_eq!(replay_body["deduplicated"], true);
            assert_eq!(replay_body["idempotency_persisted"], true);
            assert_eq!(replay_body["request_id"], "req-write-1");

            // 3) Read tools/call (herdr_fs_read) succeeds with transport="tailnet".
            let (status, read_resp) = harness
                .post_mcp(
                    &token,
                    json!({
                        "jsonrpc": "2.0",
                        "id": "req-read-1",
                        "method": "tools/call",
                        "params": {
                            "name": "herdr_fs_read",
                            "arguments": { "path": target_file.display().to_string() }
                        }
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(read_resp["result"]["transport"], "tailnet");
            let read_body = parse_tool_text(&read_resp);
            assert_eq!(read_body["ok"], true);
            assert_eq!(read_body["content"], "hello over tailnet\n");

            // Activity log recorded transport="tailnet" and never leaks token.
            let (_, records) = harness.app_state.activity.query(0, u64::MAX, "");
            assert!(!records.is_empty());
            assert!(records.iter().all(|r| r.transport == "tailnet"));

            // 4) Narrow router isolation: /health, /push/*, /extension/*, GET /mcp, POST / are NOT mounted.
            for (method, path) in [
                (reqwest::Method::GET, "/health"),
                (reqwest::Method::GET, "/mcp"),
                (reqwest::Method::GET, "/push/state"),
                (reqwest::Method::POST, "/extension/control/action"),
                (reqwest::Method::POST, "/"),
            ] {
                let resp = harness
                    .http
                    .request(method, format!("{}{path}", harness.base_url))
                    .header(HOST, &harness.expected_host)
                    .header(AUTHORIZATION, format!("Bearer {token}"))
                    .send()
                    .await
                    .unwrap();
                assert!(
                    matches!(resp.status().as_u16(), 404 | 405),
                    "tailnet router must not expose {path}, got {}",
                    resp.status()
                );
            }

            // 5) F1 runtime identity pin mismatch -> 409 runtime_identity_mismatch (not_delivered).
            let mismatch_resp = harness
                .http
                .post(&harness.url)
                .header(HOST, &harness.expected_host)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header("x-herdr-expected-runtime-generation", "wrong-gen")
                .header("content-type", "application/json")
                .body(
                    json!({"jsonrpc":"2.0","id":9,"method":"server/discover","params":{}})
                        .to_string(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(mismatch_resp.status().as_u16(), 409);
            let mismatch_body: Value = mismatch_resp.json().await.unwrap();
            assert_eq!(
                mismatch_body["error"]["data"]["code"],
                "runtime_identity_mismatch"
            );
            assert_eq!(
                mismatch_body["error"]["data"]["delivery_state"],
                "not_delivered"
            );

            // 6) Origin header forbidden & wrong Host rejected (anti-CSRF / DNS rebinding).
            let origin_resp = harness
                .http
                .post(&harness.url)
                .header(HOST, &harness.expected_host)
                .header(ORIGIN, "https://evil.example")
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(origin_resp.status().as_u16(), 403);
            let origin_body: Value = origin_resp.json().await.unwrap();
            assert_eq!(
                origin_body["error"]["data"]["code"],
                "tailnet_origin_forbidden"
            );

            // 7) arguments.device mismatch rejected fail-closed.
            let (status, dev_err) = harness
                .post_mcp(
                    &token,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 10,
                        "method": "tools/call",
                        "params": {
                            "name": "herdr_fs_read",
                            "arguments": {
                                "device": CALLER_DEV_A,
                                "path": target_file.display().to_string()
                            }
                        }
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(dev_err["error"]["data"]["code"], "device_mismatch");
            assert_eq!(dev_err["error"]["data"]["delivery_state"], "not_delivered");

            // 8) terminal.* namespace stays fail-closed for tailnet callers (empty remote allowlist).
            let (status, term_resp) = harness
                .post_mcp(
                    &token,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 11,
                        "method": "tools/call",
                        "params": {
                            "name": "herdr_call",
                            "arguments": {
                                "method": "herdr_mcp.terminal.list",
                                "params": {}
                            }
                        }
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let term_body = parse_tool_text(&term_resp);
            assert_eq!(term_body["ok"], false);
            assert_eq!(term_body["code"], "local_loopback_required");

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    /// Rejection ① (listener bind guard) + 20s wait-clamp unit checks.
    #[tokio::test]
    async fn rejection_1_bind_guard_and_20s_wait_clamp_invariants() {
        let clock: Arc<dyn TailnetClock> = Arc::new(FakeTailnetClock::new(BASE_NOW_MS, 1_000));
        let api: Arc<dyn TailscaleLocalApi> = Arc::new(FakeLocalApi::new(
            Ipv4Addr::new(100, 64, 1, 2),
            CALLER_NODE_ID,
            SELF_USER_ID,
        ));
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        // Production BoundedTailnetListener::new refuses loopback / wildcard bind IPs.
        let err = BoundedTailnetListener::new(
            tcp,
            Ipv4Addr::LOCALHOST,
            port,
            api.clone(),
            SELF_USER_ID.to_owned(),
            clock.clone(),
        )
        .err()
        .expect("loopback bind IP must be refused");
        assert!(err.contains("invalid_tailnet_config"));

        let tcp2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err2 = BoundedTailnetListener::new(
            tcp2,
            Ipv4Addr::UNSPECIFIED,
            8773,
            api,
            SELF_USER_ID.to_owned(),
            clock,
        )
        .err()
        .expect("0.0.0.0 bind IP must be refused");
        assert!(err2.contains("invalid_tailnet_config"));

        // 20s wait clamp invariants (§1.1, §4.3, §7):
        // - pane.wait_for_output: absent -> 20_000, >20_000 -> 20_000, <=20_000 preserved.
        let mut wait_absent = json!({
            "method": "tools/call",
            "params": {"name": "herdr_call", "arguments": {"method": "pane.wait_for_output", "params": {"pane": "w1:p1"}}}
        });
        clamp_tailnet_wait_budget(&mut wait_absent);
        assert_eq!(
            wait_absent["params"]["arguments"]["params"]["timeout_ms"],
            20_000
        );

        let mut wait_over = json!({
            "method": "tools/call",
            "params": {"name": "herdr_call", "arguments": {"method": "pane.wait_for_output", "params": {"pane": "w1:p1", "timeout_ms": 45_000}}}
        });
        clamp_tailnet_wait_budget(&mut wait_over);
        assert_eq!(
            wait_over["params"]["arguments"]["params"]["timeout_ms"],
            20_000
        );

        let mut wait_under = json!({
            "method": "tools/call",
            "params": {"name": "herdr_call", "arguments": {"method": "pane.wait_for_output", "params": {"pane": "w1:p1", "timeout_ms": 5_000}}}
        });
        clamp_tailnet_wait_budget(&mut wait_under);
        assert_eq!(
            wait_under["params"]["arguments"]["params"]["timeout_ms"],
            5_000
        );

        // - herdr_prompt WITHOUT wait: NEVER invents wait.
        let mut prompt_no_wait = json!({
            "method": "tools/call",
            "params": {"name": "herdr_prompt", "arguments": {"target": "w1:p1", "text": "hi"}}
        });
        clamp_tailnet_wait_budget(&mut prompt_no_wait);
        assert!(prompt_no_wait["params"]["arguments"].get("wait").is_none());

        // - herdr_prompt WITH wait:{} -> timeout_ms set to 20_000 (not 25_000!).
        let mut prompt_wait_default = json!({
            "method": "tools/call",
            "params": {"name": "herdr_prompt", "arguments": {"target": "w1:p1", "text": "hi", "wait": {"until": ["idle"]}}}
        });
        clamp_tailnet_wait_budget(&mut prompt_wait_default);
        assert_eq!(
            prompt_wait_default["params"]["arguments"]["wait"]["timeout_ms"],
            20_000
        );

        // - herdr_prompt WITH wait:{timeout_ms:60000} -> clamped to 20_000.
        let mut prompt_wait_over = json!({
            "method": "tools/call",
            "params": {"name": "herdr_prompt", "arguments": {"target": "w1:p1", "text": "hi", "wait": {"timeout_ms": 60_000}}}
        });
        clamp_tailnet_wait_budget(&mut prompt_wait_over);
        assert_eq!(
            prompt_wait_over["params"]["arguments"]["wait"]["timeout_ms"],
            20_000
        );
    }

    /// Rejections ②, ③, ④, ⑧ over real local TCP.
    #[test]
    fn rejections_2_3_4_8_whois_mismatch_barrier_300s_forged_headers_and_envelope_replay() {
        run_with_env_lock(async {
            let root = unique_test_dir("rej2348");
            let harness = LiveTailnetHarness::start(
                &root,
                None,
                json!({"workspaces": [], "panes": [], "agents": []}),
            )
            .await;
            let discover_req =
                json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {}});
            let token = harness.mint_token(1);

            // Rejection ③a: before first snapshot arrives -> 503 tailnet_revocation_sync_unavailable (not_delivered).
            let (status, body) = harness.post_mcp(&token, discover_req.clone()).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                body["error"]["data"]["code"],
                "tailnet_revocation_sync_unavailable"
            );
            assert_eq!(body["error"]["data"]["delivery_state"], "not_delivered");

            // Ingest snapshot seq=5 -> succeeds.
            let snap5 = harness
                .keys
                .sign_revocation_snapshot(&make_snapshot(harness.clock.wall_ms(), 5));
            harness
                .admission
                .ingest_snapshot_envelope(&snap5, None)
                .unwrap();
            let (status, _) = harness.post_mcp(&token, discover_req.clone()).await;
            assert_eq!(status, StatusCode::OK);

            // Rejection ④a: HERDR_MCP_TOKEN is rejected with 401 tailnet_auth_failed (not_delivered).
            let (status, body) = harness
                .post_mcp("workstation-local-secret-token", discover_req.clone())
                .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["error"]["data"]["code"], "tailnet_auth_failed");
            assert_eq!(body["error"]["data"]["delivery_state"], "not_delivered");

            // Unauthenticated request is rejected (never enters loopback bypass).
            let unauth = harness
                .http
                .post(&harness.url)
                .header(HOST, &harness.expected_host)
                .header("content-type", "application/json")
                .body(discover_req.to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(unauth.status().as_u16(), 401);

            // Rejection ④b: forged x-herdr-transport: relay & x-herdr-edge-* headers are ignored:
            // - tools/call still reports transport="tailnet"
            // - browser grant headers are NOT elevated (webchat_control denied)
            let forged_resp = harness
                .http
                .post(&harness.url)
                .header(HOST, &harness.expected_host)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header("x-herdr-transport", "relay")
                .header(
                    "x-herdr-edge-webchat-control-grants",
                    r#"[{"endpoint_ref":"ep_1","provider":"chatgpt"}]"#,
                )
                .header(
                    "x-herdr-edge-webchat-authorization",
                    r#"{"principal_ref":"p_1"}"#,
                )
                .header(
                    "x-herdr-edge-browser-caller-session",
                    r#"{"provider":"chatgpt","opaque_session_id":"s_1"}"#,
                )
                .header("content-type", "application/json")
                .body(
                    json!({
                        "jsonrpc": "2.0",
                        "id": "forged-1",
                        "method": "tools/call",
                        "params": {
                            "name": "herdr_call",
                            "arguments": {
                                "method": "herdr_mcp.request.status",
                                "params": { "request_id": "nonexistent" }
                            }
                        }
                    })
                    .to_string(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(forged_resp.status().as_u16(), 200);
            let forged_body: Value = forged_resp.json().await.unwrap();
            assert_eq!(forged_body["result"]["transport"], "tailnet");

            // Forged x-herdr-edge-webchat-control-grants must NOT authorize browser control.
            let browser_resp = harness
                .http
                .post(&harness.url)
                .header(HOST, &harness.expected_host)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(
                    "x-herdr-edge-webchat-control-grants",
                    r#"[{"endpoint_ref":"ep_1","provider":"chatgpt"}]"#,
                )
                .header(
                    "x-herdr-edge-webchat-authorization",
                    r#"{"principal_ref":"p_1"}"#,
                )
                .header("content-type", "application/json")
                .body(
                    json!({
                        "jsonrpc": "2.0",
                        "id": "forged-browser",
                        "method": "tools/call",
                        "params": {
                            "name": "herdr_call",
                            "arguments": {
                                "method": "herdr_mcp.browser_session.list",
                                "params": {}
                            }
                        }
                    })
                    .to_string(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(browser_resp.status().as_u16(), 200);
            let browser_rpc: Value = browser_resp.json().await.unwrap();
            assert_eq!(browser_rpc["result"]["transport"], "tailnet");
            let browser_payload = parse_tool_text(&browser_rpc);
            assert_eq!(browser_payload["ok"], false);

            // Rejection ②: WhoIs StableID does not match token's caller_tailnet_node_id -> 403 not_delivered.
            harness.fake_localapi.set_whois(Ok(TailnetWhoIs {
                node_stable_id: "nSTOLEN99CNTRL".to_owned(),
                node_key: "nodekey:other".to_owned(),
                addresses: vec![IpAddr::V4(Ipv4Addr::new(100, 64, 5, 21))],
                user_id: SELF_USER_ID.to_owned(),
                tags: vec![],
                expired: false,
                has_sharer: false,
            }));
            // Use a fresh client so a new TCP connection runs WhoIs with the mismatched node id.
            let fresh_http = reqwest::Client::builder().no_proxy().build().unwrap();
            let mismatch = fresh_http
                .post(&harness.url)
                .header(HOST, &harness.expected_host)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(discover_req.to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(mismatch.status().as_u16(), 403);
            let mismatch_json: Value = mismatch.json().await.unwrap();
            assert_eq!(
                mismatch_json["error"]["data"]["code"],
                "tailnet_identity_mismatch"
            );
            assert_eq!(
                mismatch_json["error"]["data"]["delivery_state"],
                "not_delivered"
            );

            // Restore valid WhoIs node.
            harness.fake_localapi.set_whois(Ok(TailnetWhoIs {
                node_stable_id: CALLER_NODE_ID.to_owned(),
                node_key: "nodekey:test".to_owned(),
                addresses: vec![IpAddr::V4(Ipv4Addr::new(100, 64, 5, 21))],
                user_id: SELF_USER_ID.to_owned(),
                tags: vec![],
                expired: false,
                has_sharer: false,
            }));

            // Rejection ⑧ + ③b: advance 30s (within 60s skew window), replay the old seq=5 envelope
            // -> rejected as ReplayedOrStale & MUST NOT renew received_at; advance to 200s -> ClockSkewExceeded.
            harness.clock.advance_ms(30_000);
            assert!(matches!(
                harness.admission.ingest_snapshot_envelope(&snap5, None),
                Err(SnapshotIngestError::ReplayedOrStale { .. })
            ));
            harness.clock.advance_ms(170_000);
            assert_eq!(
                harness.admission.ingest_snapshot_envelope(&snap5, None),
                Err(SnapshotIngestError::ClockSkewExceeded)
            );
            // Advance another 101s (total 301s > 300s) -> must fail closed with 503!
            harness.clock.advance_ms(101_000);
            let token_after_301 = harness.mint_token(5);
            let (status, expired_sync) = harness
                .post_mcp(&token_after_301, discover_req.clone())
                .await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                expired_sync["error"]["data"]["code"],
                "tailnet_revocation_sync_unavailable"
            );
            assert_eq!(
                expired_sync["error"]["data"]["delivery_state"],
                "not_delivered"
            );

            // Ingest seq=6 revoking token_after_301's jti -> 403 tailnet_token_revoked.
            let mut s6 = make_snapshot(harness.clock.wall_ms(), 6);
            s6.revoked_token_digests
                .push(sha256_hex(b"dtok_0123456789abcdef0123456789abcdef"));
            let snap6 = harness.keys.sign_revocation_snapshot(&s6);
            harness
                .admission
                .ingest_snapshot_envelope(&snap6, None)
                .unwrap();
            let (status, revoked_resp) = harness
                .post_mcp(&token_after_301, discover_req.clone())
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(
                revoked_resp["error"]["data"]["code"],
                "tailnet_token_revoked"
            );

            // Rejection ⑧b: attempting to overwrite seq=6 with a lower seq=5 snapshot (even freshly minted)
            // is rejected and seq=6 revocation remains enforced!
            let older_seq5 = harness
                .keys
                .sign_revocation_snapshot(&make_snapshot(harness.clock.wall_ms(), 5));
            assert!(matches!(
                harness
                    .admission
                    .ingest_snapshot_envelope(&older_seq5, None),
                Err(SnapshotIngestError::SeqRollback {
                    incoming_seq: 5,
                    floor_seq: 6
                })
            ));
            let (status, still_revoked) = harness.post_mcp(&token_after_301, discover_req).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(
                still_revoked["error"]["data"]["code"],
                "tailnet_token_revoked"
            );

            // Wall-clock expiry also triggers fail-closed even if monotonic did not exceed 300s.
            harness.clock.set_wall_ms(BASE_NOW_MS + 900_000);
            let summary = harness.admission.summary();
            assert!(!summary.fresh);

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    /// Rejection ⑤: `tailnet:dev_A` and `local:dev_B` sharing the same
    /// `client_request_id` get `idempotency_conflict`, and `herdr_mcp.request.status`
    /// is strictly scope-isolated.
    #[test]
    fn rejection_5_cross_scope_client_request_id_conflict_and_status_isolation() {
        run_with_env_lock(async {
            let root = unique_test_dir("rej5");
            let work_dir = root.join("workspace");
            std::fs::create_dir_all(&work_dir).unwrap();
            let file_path = work_dir.join("shared.txt");
            let work_str = work_dir.display().to_string();
            let harness = LiveTailnetHarness::start(
            &root,
            None,
            json!({
                "workspaces": [{"id": "w1", "workspace_id": "w1", "label": "proj", "worktree": {"checkout_path": work_str}}],
                "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": work_str}],
                "agents": []
            }),
        )
        .await;
            harness.ingest_initial_snapshot(1);
            let token = harness.mint_token(1);

            let write_req = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "herdr_fs_write",
                    "arguments": {
                        "path": file_path.display().to_string(),
                        "content": "from tailnet A\n",
                        "client_request_id": "shared-cid-99"
                    }
                }
            });

            // 1) tailnet:dev_A executes first -> succeeds.
            let (status, resp_a) = harness.post_mcp(&token, write_req.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(parse_tool_text(&resp_a)["ok"], true);

            // 2) local:TARGET_DEV calls candidate_router with the SAME client_request_id -> idempotency_conflict!
            let local_app = candidate_router(harness.app_state.clone());
            let local_write = local_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/mcp")
                        .header(AUTHORIZATION, "Bearer workstation-local-secret-token")
                        .header("content-type", "application/json")
                        .body(Body::from(write_req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(local_write.status(), StatusCode::OK);
            let local_bytes = local_write.into_body().collect().await.unwrap().to_bytes();
            let local_rpc: Value = serde_json::from_slice(&local_bytes).unwrap();
            let local_body = parse_tool_text(&local_rpc);
            assert_eq!(local_body["ok"], false);
            assert_eq!(local_body["code"], "idempotency_conflict");

            // 3) local:TARGET_DEV querying request.status for "shared-cid-99" sees state="unknown" (no leak).
            let status_req = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "herdr_call",
                    "arguments": {
                        "method": "herdr_mcp.request.status",
                        "params": { "client_request_id": "shared-cid-99" }
                    }
                }
            });
            let local_status = local_app
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/mcp")
                        .header(AUTHORIZATION, "Bearer workstation-local-secret-token")
                        .header("content-type", "application/json")
                        .body(Body::from(status_req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let local_status_bytes = local_status.into_body().collect().await.unwrap().to_bytes();
            let local_status_rpc: Value = serde_json::from_slice(&local_status_bytes).unwrap();
            assert_eq!(parse_tool_text(&local_status_rpc)["state"], "unknown");

            // 4) tailnet:dev_A querying request.status for "shared-cid-99" sees its own settled record.
            let (status, tailnet_status_rpc) = harness.post_mcp(&token, status_req).await;
            assert_eq!(status, StatusCode::OK);
            let tailnet_status_body = parse_tool_text(&tailnet_status_rpc);
            assert_ne!(tailnet_status_body["state"], "unknown");

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    /// Rejection ⑥: two callers (local and tailnet) using the SAME native
    /// `herdr_prompt` `idempotency_key` and identical target/text get
    /// `idempotency_key_conflict` (no cross-scope replay), same-scope retry
    /// replays the original `task_id` / `receipt_id`, and `task_status_by_idempotency`
    /// remains queryable by the unscoped key.
    #[cfg(unix)]
    #[test]
    fn rejection_6_native_herdr_prompt_idempotency_key_conflicts_across_local_and_tailnet_while_lookup_stays_queryable()
     {
        run_with_env_lock(async {
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixListener;

            let root = unique_test_dir("rej6");
            let sock_path =
                std::env::temp_dir().join(format!("herdr-a5a-prompt-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock_path);
            let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
            let listener = UnixListener::bind(&sock_path).unwrap();

            // Only 2 RPCs (agent.get + agent.prompt) should ever reach the Herdr socket
            // because the tailnet call must conflict and the local retry must replay!
            let dispatched_count = Arc::new(AtomicU64::new(0));
            let dispatched_clone = dispatched_count.clone();
            std::thread::spawn(move || {
                let scripted = [
                    json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
                    json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
                ];
                for resp in scripted {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    let req: Value = serde_json::from_str(&line).unwrap();
                    dispatched_clone.fetch_add(1, Ordering::SeqCst);
                    writeln!(stream, "{}", json!({"id": req["id"], "result": resp})).unwrap();
                }
            });

            let harness = LiveTailnetHarness::start(
                &root,
                Some(&sock_path),
                json!({
                    "workspaces": [{"id": "w1", "name": "proj"}],
                    "panes": [{"id": "w1:p1", "workspace_id": "w1"}],
                    "agents": [{"pane_id": "w1:p1", "status": "idle"}]
                }),
            )
            .await;
            harness.ingest_initial_snapshot(1);
            let token = harness.mint_token(1);

            let prompt_req = json!({
                "jsonrpc": "2.0",
                "id": "p-1",
                "method": "tools/call",
                "params": {
                    "name": "herdr_prompt",
                    "arguments": {
                        "target": "w1:p1",
                        "text": "run unit tests",
                        "idempotency_key": "native-prompt-key-1"
                    }
                }
            });

            // 1) Local caller dispatches first -> succeeds.
            let local_app = candidate_router(harness.app_state.clone());
            let first_resp = local_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/mcp")
                        .header(AUTHORIZATION, "Bearer workstation-local-secret-token")
                        .header("content-type", "application/json")
                        .body(Body::from(prompt_req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(first_resp.status(), StatusCode::OK);
            let first_rpc: Value =
                serde_json::from_slice(&first_resp.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            let first_body = parse_tool_text(&first_rpc);
            assert_eq!(first_body["ok"], true, "first prompt body: {first_body}");
            let original_task_id = first_body["task_id"].as_str().unwrap().to_owned();
            let original_receipt_id = first_body["receipt_id"].as_str().unwrap().to_owned();

            // 2) Tailnet caller sends the EXACT SAME native idempotency_key + target + text
            //    -> MUST conflict (`idempotency_key_conflict`), NEVER replay local's task!
            let (status, tailnet_resp) = harness.post_mcp(&token, prompt_req.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(tailnet_resp["result"]["transport"], "tailnet");
            let tailnet_body = parse_tool_text(&tailnet_resp);
            assert_eq!(tailnet_body["ok"], false, "tailnet body: {tailnet_body}");
            assert_eq!(tailnet_body["code"], "idempotency_key_conflict");

            // 3) Same local caller retrying replays the original task_id & receipt_id.
            let retry_resp = local_app
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/mcp")
                        .header(AUTHORIZATION, "Bearer workstation-local-secret-token")
                        .header("content-type", "application/json")
                        .body(Body::from(prompt_req.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let retry_rpc: Value =
                serde_json::from_slice(&retry_resp.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            let retry_body = parse_tool_text(&retry_rpc);
            assert_eq!(retry_body["ok"], true);
            assert_eq!(retry_body["idempotent_replay"], true);
            assert_eq!(retry_body["task_id"], original_task_id);
            assert_eq!(retry_body["receipt_id"], original_receipt_id);

            // 4) Unscoped lookup (`task_status_by_idempotency`) still finds the task!
            let lookup = harness.app_state.prompt.task_status_by_idempotency(
                "native-prompt-key-1",
                "w1:p1",
                None,
            );
            assert_eq!(lookup["ok"], true, "unscoped lookup failed: {lookup}");
            assert_eq!(lookup["task"]["task_id"], original_task_id);
            assert_eq!(dispatched_count.load(Ordering::SeqCst), 2);

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    /// A5e: a tailnet token never reaches a terminal write through `herdr_call`.
    ///
    /// `herdr_mcp.core.terminals.send` is dispatched in `mcp::handle` before the
    /// `herdr_mcp.terminal.*` remote gate, so it used to execute for tailnet
    /// callers. Refused at the tailnet admission layer with the same
    /// `local_loopback_required` / `not_delivered` body and zero runtime
    /// dispatch; readonly `herdr_mcp.core.*` methods keep working.
    #[cfg(unix)]
    #[test]
    fn tailnet_refuses_core_terminal_send_and_terminal_writes_before_dispatch() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        /// Restores `HC_SOCKET` on drop so a panicking assertion cannot leak the
        /// fake core socket into a later test.
        struct ScopedEnvVar {
            key: &'static str,
            previous: Option<std::ffi::OsString>,
        }

        impl ScopedEnvVar {
            fn set(key: &'static str, value: &Path) -> Self {
                let previous = std::env::var_os(key);
                unsafe { std::env::set_var(key, value) };
                Self { key, previous }
            }
        }

        impl Drop for ScopedEnvVar {
            fn drop(&mut self) {
                unsafe {
                    match self.previous.take() {
                        Some(previous) => std::env::set_var(self.key, previous),
                        None => std::env::remove_var(self.key),
                    }
                }
            }
        }

        run_with_env_lock(async {
            let root = unique_test_dir("core-send");
            let core_sock = std::env::temp_dir()
                .join(format!("herdr-a5e-core-send-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&core_sock);
            let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
            let listener = UnixListener::bind(&core_sock).unwrap();

            // Every accepted connection and every non-hello core RPC is recorded,
            // so "zero runtime dispatch" is an observed fact, not an inference.
            let accepted = Arc::new(AtomicU64::new(0));
            let core_methods = Arc::new(Mutex::new(Vec::<String>::new()));
            let accepted_srv = accepted.clone();
            let core_methods_srv = core_methods.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    accepted_srv.fetch_add(1, Ordering::SeqCst);
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        continue;
                    }
                    let Ok(hello_req) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    let hello_reply = json!({
                        "jsonrpc": "2.0",
                        "id": hello_req["id"],
                        "result": {
                            "generation": 1,
                            "version": "0.1.22-test",
                            "core": {"id": "core-a5e", "name": "a5e-core"},
                            "framed": false,
                            "methods": ["hello", "server.status", "terminal.send"],
                            "features": ["framed"]
                        }
                    });
                    writeln!(stream, "{hello_reply}").unwrap();
                    stream.flush().unwrap();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        let Ok(req) = serde_json::from_str::<Value>(line.trim()) else {
                            break;
                        };
                        let method = req["method"].as_str().unwrap_or_default().to_owned();
                        core_methods_srv.lock().unwrap().push(method.clone());
                        let result = match method.as_str() {
                            "server.status" => {
                                json!({"live": 1, "finished": 0, "pid": 1234, "uptime_ms": 50})
                            }
                            _ => json!({"turn": 7, "started": true, "status": "idle"}),
                        };
                        writeln!(
                            stream,
                            "{}",
                            json!({"jsonrpc": "2.0", "id": req["id"], "result": result})
                        )
                        .unwrap();
                        stream.flush().unwrap();
                    }
                }
            });

            // The `herdr_mcp.core.*` namespace resolves its socket from `HC_SOCKET`
            // when the admitted selection carries none (ADR #768), so a tailnet
            // token really can reach the explicit send path on an unpatched tree.
            let _hc_socket = ScopedEnvVar::set("HC_SOCKET", &core_sock);

            let harness = LiveTailnetHarness::start(
                &root,
                None,
                json!({"workspaces": [], "panes": [], "agents": []}),
            )
            .await;
            harness.ingest_initial_snapshot(1);
            let token = harness.mint_token(1);

            let herdr_call = |method: &'static str, params: Value| {
                json!({
                    "jsonrpc": "2.0",
                    "id": format!("a5e-{method}"),
                    "method": "tools/call",
                    "params": {
                        "name": "herdr_call",
                        "arguments": {"method": method, "params": params}
                    }
                })
            };

            // 1) The explicit core send is refused with the `terminal.*` gate body
            //    and never reaches the core socket.
            let (status, send_rpc) = harness
                .post_mcp(
                    &token,
                    herdr_call(
                        "herdr_mcp.core.terminals.send",
                        json!({"terminal": "t1", "text": "rm -rf /tmp/a5e"}),
                    ),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(send_rpc["result"]["transport"], "tailnet");
            assert!(
                send_rpc["result"].get("isError").is_none(),
                "a herdr_call refusal keeps the in-runtime envelope: {send_rpc}"
            );
            let send_body = parse_tool_text(&send_rpc);
            assert_eq!(send_body["ok"], false, "core send body: {send_body}");
            assert_eq!(send_body["code"], "local_loopback_required");
            assert_eq!(send_body["delivery_state"], "not_delivered");
            assert_eq!(send_body["fallback_allowed"], false);
            assert_eq!(send_body["retryable"], false);
            assert_eq!(send_body["method"], "herdr_mcp.core.terminals.send");
            assert_eq!(
                accepted.load(Ordering::SeqCst),
                0,
                "refused core send must never connect to herdr-core"
            );

            // 1b) The gate runs on `mcp::tool_call`'s own normalization, so a
            //     namespaced tool-name alias and a JSON-string `arguments` body
            //     are the same request. Both shapes used to slip past the
            //     literal `params.name == "herdr_call"` / object-arguments
            //     check and reached `terminal.send` (A5e-fix1).
            let alias_payload = json!({
                "jsonrpc": "2.0",
                "id": "alias",
                "method": "tools/call",
                "params": {
                    "name": "mcp__herdr-mcp__herdr_call",
                    "arguments": {
                        "method": "herdr_mcp.core.terminals.send",
                        "params": {"terminal": "t1", "text": "rm -rf /tmp/a5e"}
                    }
                }
            });
            let string_arguments_payload = json!({
                "jsonrpc": "2.0",
                "id": "str",
                "method": "tools/call",
                "params": {
                    "name": "herdr_call",
                    "arguments": "{\"method\":\"herdr_mcp.core.terminals.send\",\"params\":{\"terminal\":\"t1\",\"text\":\"rm -rf /tmp/a5e\"}}"
                }
            });
            let aliased_string_payload = json!({
                "jsonrpc": "2.0",
                "id": "alias-str",
                "method": "tools/call",
                "params": {
                    "name": "herdr_mcp.herdr_call",
                    "arguments": "{\"method\":\"herdr_mcp.core.terminals.send\",\"params\":{\"terminal\":\"t1\",\"text\":\"rm -rf /tmp/a5e\"}}"
                }
            });
            for payload in [
                alias_payload,
                string_arguments_payload,
                aliased_string_payload,
            ] {
                let (status, rpc) = harness.post_mcp(&token, payload.clone()).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(rpc["id"], payload["id"], "payload: {payload}");
                assert!(
                    rpc["result"].get("isError").is_none(),
                    "a herdr_call refusal keeps the in-runtime envelope: {payload} => {rpc}"
                );
                let body = parse_tool_text(&rpc);
                assert_eq!(body["ok"], false, "payload {payload}: {body}");
                assert_eq!(body["code"], "local_loopback_required", "payload {payload}");
                assert_eq!(body["delivery_state"], "not_delivered", "payload {payload}");
                assert_eq!(body["fallback_allowed"], false);
                assert_eq!(body["retryable"], false);
                assert_eq!(body["method"], "herdr_mcp.core.terminals.send");
                assert_eq!(
                    accepted.load(Ordering::SeqCst),
                    0,
                    "refused write must never connect to herdr-core: {payload}"
                );
            }
            assert!(core_methods.lock().unwrap().is_empty());

            // 2) Unknown write-shaped core verbs fail closed the same way.
            let (status, unknown_rpc) = harness
                .post_mcp(
                    &token,
                    herdr_call("herdr_mcp.core.terminals.kill", json!({"terminal": "t1"})),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let unknown_body = parse_tool_text(&unknown_rpc);
            assert_eq!(
                unknown_body["ok"], false,
                "unknown core verb: {unknown_body}"
            );
            assert_eq!(unknown_body["code"], "local_loopback_required");
            assert_eq!(unknown_body["method"], "herdr_mcp.core.terminals.kill");
            assert_eq!(accepted.load(Ordering::SeqCst), 0);

            // 3) The `herdr_mcp.terminal.*` write namespace is refused pre-dispatch too.
            let (status, terminal_rpc) = harness
                .post_mcp(
                    &token,
                    herdr_call(
                        "herdr_mcp.terminal.send",
                        json!({"terminal": "t1", "text": "rm -rf /tmp/a5e"}),
                    ),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let terminal_body = parse_tool_text(&terminal_rpc);
            assert_eq!(terminal_body["ok"], false, "terminal send: {terminal_body}");
            assert_eq!(terminal_body["code"], "local_loopback_required");
            assert_eq!(terminal_body["method"], "herdr_mcp.terminal.send");
            assert_eq!(accepted.load(Ordering::SeqCst), 0);
            assert!(core_methods.lock().unwrap().is_empty());

            // 4) Every readonly `herdr_mcp.core.*` method stays admitted.
            for method in [
                crate::progressive_skills::CORE_STATUS_METHOD,
                crate::progressive_skills::CORE_TERMINALS_LIST_METHOD,
                crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
                crate::progressive_skills::CORE_TERMINALS_READ_METHOD,
            ] {
                assert!(
                    tailnet_refused_terminal_write_method(&herdr_call(method, json!({}))).is_none(),
                    "readonly core method {method} must stay admitted for tailnet callers"
                );
            }

            // The readonly core path still executes end to end over the same socket.
            let (status, status_rpc) = harness
                .post_mcp(&token, herdr_call("herdr_mcp.core.status", json!({})))
                .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(status_rpc["result"]["transport"], "tailnet");
            let status_body = parse_tool_text(&status_rpc);
            assert_eq!(status_body["ok"], true, "core status body: {status_body}");
            assert_eq!(status_body["runtime"], "herdr-core");
            assert_eq!(status_body["live_terminals"], 1);
            assert_eq!(accepted.load(Ordering::SeqCst), 1);
            assert_eq!(
                core_methods.lock().unwrap().as_slice(),
                ["server.status".to_owned()],
                "only the readonly status RPC may reach herdr-core"
            );

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    /// A5e-fix1: the tailnet terminal-write gate classifies a `herdr_call`
    /// exactly as `mcp::tool_call` decodes it.
    ///
    /// Every tool-name alias `tool_call` accepts and the JSON-string `arguments`
    /// form must be refused, and every shape the gate cannot decode must be
    /// refused too (fail closed) instead of being admitted on the assumption
    /// that it carries no terminal write.
    #[test]
    fn tailnet_terminal_write_gate_matches_tool_call_normalization() {
        // The alias prefixes `mcp::canonical_tool_name` strips. Kept here as the
        // contract this gate inherits; the equality assertion below fails loudly
        // if that table moves without this list following it.
        const ALIAS_PREFIXES: [&str; 10] = [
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
        ];
        const SEND_METHOD: &str = "herdr_mcp.core.terminals.send";

        let call = |name: &str, arguments: Value| {
            json!({
                "jsonrpc": "2.0",
                "id": "gate",
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            })
        };
        let send_object = json!({
            "method": SEND_METHOD,
            "params": {"terminal": "t1", "text": "rm -rf /tmp/a5e"}
        });
        let send_string =
            Value::String(serde_json::to_string(&send_object).expect("stringified arguments"));

        let mut names = vec!["herdr_call".to_owned()];
        names.extend(
            ALIAS_PREFIXES
                .iter()
                .map(|prefix| format!("{prefix}herdr_call")),
        );
        for name in &names {
            assert_eq!(
                mcp::canonical_tool_name(name),
                "herdr_call",
                "the alias table moved; this gate follows mcp::tool_call, so update the case list"
            );
            assert_eq!(
                tailnet_refused_terminal_write_method(&call(name, send_object.clone())),
                Some(SEND_METHOD.to_owned()),
                "object arguments under `{name}` must be refused"
            );
            assert_eq!(
                tailnet_refused_terminal_write_method(&call(name, send_string.clone())),
                Some(SEND_METHOD.to_owned()),
                "JSON-string arguments under `{name}` must be refused"
            );
        }

        // Readonly namespaces stay admitted through every alias and both
        // argument shapes, exactly as `mcp::is_read_only_client_request_method`
        // and the `herdr_mcp.terminal.*` remote read allowlist classify them.
        for method in [
            crate::progressive_skills::CORE_STATUS_METHOD,
            crate::progressive_skills::CORE_TERMINALS_LIST_METHOD,
            crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
            crate::progressive_skills::CORE_TERMINALS_READ_METHOD,
        ] {
            let readonly = json!({"method": method, "params": {}});
            let readonly_string = Value::String(readonly.to_string());
            for name in &names {
                assert_eq!(
                    tailnet_refused_terminal_write_method(&call(name, readonly.clone())),
                    None,
                    "readonly `{method}` under `{name}` must stay admitted"
                );
                assert_eq!(
                    tailnet_refused_terminal_write_method(&call(name, readonly_string.clone())),
                    None,
                    "readonly `{method}` under `{name}` with string arguments must stay admitted"
                );
            }
        }

        // Non-terminal-namespace methods, other tools, and non-`tools/call`
        // requests are not this gate's business.
        assert_eq!(
            tailnet_refused_terminal_write_method(&call(
                "mcp__herdr-mcp__herdr_call",
                json!({"method": "work.memory_search", "params": {}})
            )),
            None
        );
        assert_eq!(
            tailnet_refused_terminal_write_method(&call(
                "mcp__herdr-mcp__herdr_methods",
                send_object.clone()
            )),
            None,
            "the arguments belong to `herdr_call`; another tool name is a different call"
        );
        assert_eq!(
            tailnet_refused_terminal_write_method(&json!({
                "jsonrpc": "2.0",
                "id": "gate",
                "method": "tools/list",
                "params": {"name": "herdr_call", "arguments": send_object}
            })),
            None
        );
        // `arguments` absent / `null` / blank string decode to an empty object;
        // an absent method never dispatches (`herdr_call requires
        // arguments.method`), so the gate does not invent a second refusal.
        for empty in [Value::Null, json!(""), json!("   ")] {
            assert_eq!(
                tailnet_refused_terminal_write_method(&call("herdr_call", empty.clone())),
                None,
                "`{empty}` carries no method to classify"
            );
        }

        // Fail closed: a shape `mcp::normalize_tool_call_arguments` refuses to
        // decode is a shape the gate cannot classify, so it is refused with a
        // static label instead of echoing the caller's bytes.
        for undecodable in [json!("not json"), json!([1, 2]), json!(7), json!(true)] {
            for name in &names {
                assert_eq!(
                    tailnet_refused_terminal_write_method(&call(name, undecodable.clone())),
                    Some(TAILNET_UNDECODED_HERDR_CALL_LABEL.to_owned()),
                    "undecodable arguments `{undecodable}` under `{name}` must fail closed"
                );
            }
        }
    }

    /// Rejection ⑦: `serve_candidate` and tailnet runtime modules must never call
    /// `credential_store::load` (DG-1 option B: runtime holds zero Link credentials).
    ///
    /// Shares [`crate::test_source_scan`] with the A5c1 structural guard, so both
    /// tests skip only the `#[cfg(test)]` items and read every production line
    /// (including code after a `#[cfg(test)]` helper inside an impl block).
    #[test]
    fn rejection_7_runtime_serve_and_tailnet_modules_never_load_device_credentials() {
        const RAW_MARKER: &str = "credential_store::load";
        const UNIFIED_MARKER: &str = "DeviceCredentialStore::load";
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for rel in [
            "mcp_http.rs",
            "mcp_http/tailnet.rs",
            "mcp_http/tailnet_attach.rs",
            "tailnet_auth.rs",
            "tailnet_localapi.rs",
        ] {
            let source = std::fs::read_to_string(src_dir.join(rel)).unwrap();
            for marker in [RAW_MARKER, UNIFIED_MARKER] {
                let hits = crate::test_source_scan::marker_lines(&source, marker);
                assert!(
                    hits.is_empty(),
                    "production runtime file {rel} must never call {marker} (DG-1 B); found on lines {hits:?}"
                );
            }
        }
    }

    /// Main path (R-lifetime): a request already in flight when
    /// `TAILNET_MAX_CONN_LIFETIME` (60s) elapses completes cleanly with
    /// `Connection: close`, and the next request uses a new TCP connection.
    #[cfg(unix)]
    #[test]
    fn tailnet_conn_lifetime_completes_inflight_request_and_retires_connection() {
        run_with_env_lock(async {
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixListener;

            let root = unique_test_dir("lifetime-main");
            let sock_path =
                std::env::temp_dir().join(format!("herdr-rl-m-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock_path);
            let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
            let listener = UnixListener::bind(&sock_path).unwrap();

            let (inflight_started_tx, inflight_started_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let sock_thread = std::thread::spawn(move || {
                let scripted = [
                    json!({"agent": {"pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 4}}),
                    json!({"prompt": {"status": "submitted", "agent": {"pane_id": "w1:p1", "agent_status": "generating", "state_change_seq": 5}}}),
                ];
                let mut inflight_tx = Some(inflight_started_tx);
                for (idx, resp) in scripted.into_iter().enumerate() {
                    let Ok((mut stream, _)) = listener.accept() else {
                        return;
                    };
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    let req: Value = serde_json::from_str(&line).unwrap();
                    if idx == 0 {
                        if let Some(tx) = inflight_tx.take() {
                            let _ = tx.send(());
                        }
                        let _ = release_rx.recv();
                    }
                    let _ = writeln!(stream, "{}", json!({"id": req["id"], "result": resp}));
                }
            });

            let (harness, conn_timer) = LiveTailnetHarness::start_with_virtual_timer(
                &root,
                Some(&sock_path),
                json!({
                    "workspaces": [{"id": "w1", "name": "proj"}],
                    "panes": [{"id": "w1:p1", "workspace_id": "w1"}],
                    "agents": [{"pane_id": "w1:p1", "status": "idle"}]
                }),
            )
            .await;
            harness.ingest_initial_snapshot(1);
            let token = harness.mint_token(1);

            let discover_req = json!({"jsonrpc": "2.0", "id": "disc-1", "method": "server/discover", "params": {}});

            // 1) Warm up keep-alive connection #1.
            let resp1 = harness
                .http
                .post(&harness.url)
                .header(HOST, &harness.expected_host)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(discover_req.to_string())
                .send()
                .await
                .unwrap();
            assert_eq!(resp1.status().as_u16(), 200);
            assert_ne!(
                resp1
                    .headers()
                    .get("connection")
                    .and_then(|v| v.to_str().ok()),
                Some("close")
            );
            let _ = resp1.text().await.unwrap();
            // Connection #1 now has both soft (60s) and hard (85s) timers armed.
            conn_timer.wait_for_waiters_at_least(2).await;
            let ports_after_1 = harness.fake_localapi.whois_peer_ports();
            assert_eq!(ports_after_1.len(), 1);
            let conn1_port = ports_after_1[0];

            // 2) Send Request #2 over pooled connection #1 and hold it in flight.
            let req2_body = json!({
                "jsonrpc": "2.0",
                "id": "inflight-2",
                "method": "tools/call",
                "params": {
                    "name": "herdr_prompt",
                    "arguments": {
                        "target": "w1:p1",
                        "text": "complete across 60s lifetime",
                        "idempotency_key": "rl-main-idem-1"
                    }
                }
            });
            let http_clone = harness.http.clone();
            let url_clone = harness.url.clone();
            let host_clone = harness.expected_host.clone();
            let token_clone = token.clone();
            let mut req2_task = tokio::spawn(async move {
                let resp = http_clone
                    .post(&url_clone)
                    .header(HOST, &host_clone)
                    .header(AUTHORIZATION, format!("Bearer {token_clone}"))
                    .header("content-type", "application/json")
                    .body(req2_body.to_string())
                    .send()
                    .await?;
                let status = resp.status();
                let conn_hdr = resp
                    .headers()
                    .get("connection")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_ascii_lowercase);
                let body: Value = resp.json().await?;
                Ok::<_, reqwest::Error>((status, conn_hdr, body))
            });

            // Request #2 is provably executing on pooled connection #1 (no second TCP accept).
            inflight_started_rx.await.unwrap();
            assert_eq!(harness.fake_localapi.whois_peer_ports(), vec![conn1_port]);

            // Advance virtual clock past TAILNET_MAX_CONN_LIFETIME (60s) while in flight.
            let past_soft_ms =
                u64::try_from((TAILNET_MAX_CONN_LIFETIME + Duration::from_secs(5)).as_millis())
                    .unwrap();
            conn_timer.advance_ms(past_soft_ms);
            // Soft lifetime timer fired and started graceful shutdown; hard grace timer stays armed.
            conn_timer.wait_for_waiters_at_most(1).await;
            tokio::task::yield_now().await;
            assert!(
                !req2_task.is_finished(),
                "in-flight request must not be aborted when soft lifetime cap elapses"
            );

            // Release the in-flight handler -> Request #2 completes with 200 OK + Connection: close.
            release_tx.send(()).unwrap();
            let (status2, conn_hdr2, body2) = (&mut req2_task).await.unwrap().unwrap();
            assert_eq!(status2.as_u16(), 200);
            assert_eq!(
                conn_hdr2.as_deref(),
                Some("close"),
                "aged connection must retire with Connection: close after completing in-flight request"
            );
            assert_eq!(body2["id"], "inflight-2");
            assert_eq!(body2["result"]["transport"], "tailnet");
            let tool_body2 = parse_tool_text(&body2);
            assert_eq!(tool_body2["ok"], true, "tool_body2: {tool_body2}");
            conn_timer.wait_for_waiters_at_most(0).await;

            // 3) Next request on the same client opens a brand-new TCP connection.
            let (status3, body3) = harness
                .post_mcp(
                    &token,
                    json!({"jsonrpc": "2.0", "id": "disc-3", "method": "server/discover", "params": {}}),
                )
                .await;
            assert_eq!(status3, StatusCode::OK);
            assert_eq!(body3["id"], "disc-3");
            let ports_after_3 = harness.fake_localapi.whois_peer_ports();
            assert_eq!(
                ports_after_3.len(),
                2,
                "next request must establish a fresh TCP connection: {ports_after_3:?}"
            );
            assert_ne!(ports_after_3[0], ports_after_3[1]);

            let _ = sock_thread.join();
            let _ = std::fs::remove_dir_all(&root);
        });
    }

    /// Failure path (R-lifetime): a connection with a stalled in-flight request
    /// survives past `TAILNET_MAX_CONN_LIFETIME` (60s) during grace, then is
    /// forcibly closed once `TAILNET_MAX_CONN_LIFETIME + TAILNET_CONN_SHUTDOWN_GRACE`
    /// (85s) elapses.
    #[cfg(unix)]
    #[test]
    fn tailnet_conn_exceeding_lifetime_plus_grace_is_forcibly_closed() {
        run_with_env_lock(async {
            use std::io::{BufRead, BufReader, Write};
            use std::os::unix::net::UnixListener;

            let root = unique_test_dir("lifetime-grace-cap");
            let sock_path =
                std::env::temp_dir().join(format!("herdr-rl-f-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock_path);
            let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
            let listener = UnixListener::bind(&sock_path).unwrap();

            let (inflight_started_tx, inflight_started_rx) = tokio::sync::oneshot::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let sock_thread = std::thread::spawn(move || {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let _ = inflight_started_tx.send(());
                let _ = release_rx.recv();
                let _ = writeln!(
                    stream,
                    "{}",
                    json!({"id": req["id"], "error": {"code": -32000, "message": "test cleanup"}})
                );
            });

            let (harness, conn_timer) = LiveTailnetHarness::start_with_virtual_timer(
                &root,
                Some(&sock_path),
                json!({
                    "workspaces": [{"id": "w1", "name": "proj"}],
                    "panes": [{"id": "w1:p1", "workspace_id": "w1"}],
                    "agents": [{"pane_id": "w1:p1", "status": "idle"}]
                }),
            )
            .await;
            harness.ingest_initial_snapshot(1);
            let token = harness.mint_token(1);

            // Establish connection #1.
            let (status1, _) = harness
                .post_mcp(
                    &token,
                    json!({"jsonrpc": "2.0", "id": "disc-1", "method": "server/discover", "params": {}}),
                )
                .await;
            assert_eq!(status1, StatusCode::OK);
            conn_timer.wait_for_waiters_at_least(2).await;

            // Start a stalled in-flight request on connection #1.
            let stalled_req = json!({
                "jsonrpc": "2.0",
                "id": "stalled-2",
                "method": "tools/call",
                "params": {
                    "name": "herdr_prompt",
                    "arguments": {
                        "target": "w1:p1",
                        "text": "stalled past cap plus grace",
                        "idempotency_key": "rl-fail-idem-1"
                    }
                }
            });
            let http_clone = harness.http.clone();
            let url_clone = harness.url.clone();
            let host_clone = harness.expected_host.clone();
            let token_clone = token.clone();
            let mut stalled_task = tokio::spawn(async move {
                http_clone
                    .post(&url_clone)
                    .header(HOST, &host_clone)
                    .header(AUTHORIZATION, format!("Bearer {token_clone}"))
                    .header("content-type", "application/json")
                    .body(stalled_req.to_string())
                    .send()
                    .await
            });

            inflight_started_rx.await.unwrap();

            // Advance past soft cap (61s), still inside grace window -> stays open.
            let past_soft_ms =
                u64::try_from((TAILNET_MAX_CONN_LIFETIME + Duration::from_secs(1)).as_millis())
                    .unwrap();
            conn_timer.advance_ms(past_soft_ms);
            conn_timer.wait_for_waiters_at_most(1).await;
            tokio::task::yield_now().await;
            assert!(
                !stalled_task.is_finished(),
                "connection must remain open during bounded shutdown grace window"
            );

            // Advance past cap + grace (86s > 60s + 25s) -> forcibly closed.
            let grace_ms = u64::try_from(TAILNET_CONN_SHUTDOWN_GRACE.as_millis()).unwrap();
            conn_timer.advance_ms(grace_ms);
            conn_timer.wait_for_waiters_at_most(0).await;

            let stalled_result = tokio::time::timeout(Duration::from_secs(2), &mut stalled_task)
                .await
                .expect("stalled connection exceeding cap+grace must close promptly")
                .unwrap();
            assert!(
                stalled_result.is_err(),
                "connection exceeding cap+grace must be forcibly closed, got: {stalled_result:?}"
            );

            // Unblock the fake backend socket so spawn_blocking exits cleanly.
            let _ = release_tx.send(());
            let _ = sock_thread.join();

            // Server stays healthy and accepts a fresh connection after hard close.
            let (status3, body3) = harness
                .post_mcp(
                    &token,
                    json!({"jsonrpc": "2.0", "id": "disc-3", "method": "server/discover", "params": {}}),
                )
                .await;
            assert_eq!(status3, StatusCode::OK);
            assert_eq!(body3["id"], "disc-3");

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    #[test]
    fn tailnet_mcp_success_advances_shared_mcp_progress_counter() {
        let root = unique_test_dir("tailnet-mcp-progress");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let harness = LiveTailnetHarness::start(&root, None, json!({})).await;
            harness.ingest_initial_snapshot(1);
            let token = harness.mint_token(1);

            assert_eq!(
                harness
                    .app_state
                    .mcp_success_count
                    .load(std::sync::atomic::Ordering::Acquire),
                0
            );

            let (status, body) = harness
                .post_mcp(
                    &token,
                    json!({"jsonrpc": "2.0", "id": "tailnet-ping-1", "method": "ping", "params": {}}),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            assert!(body.get("result").is_some());
            assert_eq!(
                harness
                    .app_state
                    .mcp_success_count
                    .load(std::sync::atomic::Ordering::Acquire),
                1
            );

            // JSON-RPC error must not increment the success progress counter.
            let (err_status, err_body) = harness
                .post_mcp(
                    &token,
                    json!({"jsonrpc": "2.0", "id": "tailnet-bad-1", "method": "nonexistent/method", "params": {}}),
                )
                .await;
            assert_eq!(err_status, StatusCode::OK);
            assert!(err_body.get("error").is_some());
            assert_eq!(
                harness
                    .app_state
                    .mcp_success_count
                    .load(std::sync::atomic::Ordering::Acquire),
                1
            );

            let _ = std::fs::remove_dir_all(&root);
        });
    }

    #[cfg(unix)]
    #[test]
    fn s6b_tailnet_core_and_none_pass_validation_and_fake_localapi_startup() {
        use crate::runtime_adapter::{
            AdmittedBackendConfig, EnvOverrides, RuntimeBackend, RuntimeBackendSelection,
        };
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let _env_guard = crate::test_env::lock();

        // 1. TailnetConfig::validate_for_runtime allows HerdrCore and None while preserving
        //    CGNAT/port/zero-port invariants.
        let valid_tailnet = TailnetConfig {
            enabled: true,
            port: 8773,
            bind_address: Some("100.64.1.10".to_owned()),
        };
        assert!(
            valid_tailnet
                .validate_for_runtime(8772, RuntimeBackend::HerdrCore)
                .is_ok(),
            "herdr-core must pass TailnetConfig::validate_for_runtime"
        );
        assert!(
            valid_tailnet
                .validate_for_runtime(8772, RuntimeBackend::None)
                .is_ok(),
            "none must pass TailnetConfig::validate_for_runtime"
        );
        let wildcard_tailnet = TailnetConfig {
            enabled: true,
            port: 8773,
            bind_address: Some("0.0.0.0".to_owned()),
        };
        for backend in [RuntimeBackend::HerdrCore, RuntimeBackend::None] {
            let err = wildcard_tailnet
                .validate_for_runtime(8772, backend)
                .unwrap_err();
            assert!(err.contains("invalid_tailnet_config"), "{err}");
            let conflict = valid_tailnet
                .validate_for_runtime(8773, backend)
                .unwrap_err();
            assert!(conflict.contains("invalid_tailnet_config"), "{conflict}");
        }

        // 2. tailnet_refused_terminal_write_method admits view.format / view.blob_read as read-only
        //    while refusing terminal.send / core.terminals.send.
        for method in [
            crate::progressive_skills::TERMINAL_VIEW_FORMAT_METHOD,
            crate::progressive_skills::TERMINAL_VIEW_BLOB_READ_METHOD,
        ] {
            assert!(
                tailnet_refused_terminal_write_method(&json!({
                    "jsonrpc": "2.0",
                    "id": "v1",
                    "method": "tools/call",
                    "params": {
                        "name": "herdr_call",
                        "arguments": { "method": method, "params": {} }
                    }
                }))
                .is_none(),
                "{method} must not be refused as a write by tailnet gate"
            );
        }

        let herdr_call = |method: &'static str, params: Value| {
            json!({
                "jsonrpc": "2.0",
                "id": format!("s6b-{method}"),
                "method": "tools/call",
                "params": {
                    "name": "herdr_call",
                    "arguments": {"method": method, "params": params}
                }
            })
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Case A: RuntimeBackend::HerdrCore over LiveTailnetHarness + FakeLocalApi.
            let core_root = unique_test_dir("s6b-tailnet-core");
            let work_dir = core_root.join("work");
            std::fs::create_dir_all(&work_dir).unwrap();
            let core_sock = PathBuf::from(format!(
                "/tmp/herdr-s6b-tc-{}-{}.sock",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _core_sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
            let listener = UnixListener::bind(&core_sock).unwrap();
            let accepted = Arc::new(AtomicU64::new(0));
            let accepted_srv = Arc::clone(&accepted);
            let core_methods = Arc::new(Mutex::new(Vec::<String>::new()));
            let core_methods_srv = Arc::clone(&core_methods);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    accepted_srv.fetch_add(1, Ordering::SeqCst);
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                        line.clear();
                        let method = req["method"].as_str().unwrap_or_default().to_owned();
                        if method != "hello" {
                            core_methods_srv.lock().unwrap().push(method.clone());
                        }
                        let result = match method.as_str() {
                            "hello" => json!({
                                "generation": 1,
                                "version": "0.1.23-test",
                                "core": {"id": "core-s6b", "name": "s6b-core"},
                                "framed": false,
                                "methods": ["hello", "server.status", "terminal.send"],
                                "features": ["framed"]
                            }),
                            "server.status" => {
                                json!({"live": 1, "finished": 0, "pid": 4242, "uptime_ms": 10})
                            }
                            _ => json!({}),
                        };
                        writeln!(
                            stream,
                            "{}",
                            json!({"jsonrpc": "2.0", "id": req["id"], "result": result})
                        )
                        .unwrap();
                        stream.flush().unwrap();
                    }
                }
            });

            let core_cfg_file = core_root.join("config.json");
            std::fs::write(
                &core_cfg_file,
                json!({
                    "runtime": {
                        "backend": "herdr-core",
                        "herdr_core_socket": core_sock.to_string_lossy()
                    },
                    "tailnet": { "enabled": true, "port": 8773 }
                })
                .to_string(),
            )
            .unwrap();
            let mut core_state = build_app_state(&core_root, None, json!({}));
            core_state.runtime_backend = RuntimeBackendSelection {
                backend: RuntimeBackend::HerdrCore,
                source: "s6b_test",
                herdr_core_socket: Some(core_sock.clone()),
            };
            core_state.admitted_config = AdmittedBackendConfig::from_parts(
                core_cfg_file,
                crate::instance::InstanceId::default_instance(),
                EnvOverrides {
                    runtime_backend: Some("herdr-core".to_owned()),
                    hc_socket: Some(core_sock.clone()),
                    ..EnvOverrides::default()
                },
            );

            let core_harness = LiveTailnetHarness::start_with_app_state(&core_root, core_state).await;
            core_harness.ingest_initial_snapshot(1);
            let core_token = core_harness.mint_token(1);

            let (status, status_rpc) = core_harness
                .post_mcp(&core_token, herdr_call("herdr_mcp.core.status", json!({})))
                .await;
            assert_eq!(status, StatusCode::OK, "core status over tailnet: {status_rpc}");
            let status_body = parse_tool_text(&status_rpc);
            assert_eq!(status_body["ok"], true, "{status_body}");
            assert_eq!(status_body["runtime"], "herdr-core", "{status_body}");

            let (_, send_rpc) = core_harness
                .post_mcp(
                    &core_token,
                    herdr_call(
                        "herdr_mcp.terminal.send",
                        json!({"target": "core:t1", "text": "blocked"}),
                    ),
                )
                .await;
            assert_eq!(parse_tool_text(&send_rpc)["code"], "local_loopback_required");

            let (_, pty_rpc) = core_harness
                .post_mcp(
                    &core_token,
                    herdr_call(
                        "herdr_mcp.terminal.run",
                        json!({"backend_instance": "pty", "argv": ["/bin/echo", "no"], "cwd": work_dir}),
                    ),
                )
                .await;
            assert_eq!(parse_tool_text(&pty_rpc)["code"], "local_loopback_required");
            assert_eq!(
                core_methods.lock().unwrap().as_slice(),
                ["server.status".to_owned()]
            );

            let del_resp = core_harness
                .http
                .delete(format!("{}/mcp", core_harness.base_url))
                .header("host", &core_harness.expected_host)
                .header("authorization", format!("Bearer {core_token}"))
                .header("user-agent", "openai-mcp/1.0")
                .send()
                .await
                .unwrap();
            assert_eq!(del_resp.status(), StatusCode::ACCEPTED);

            // Case B: RuntimeBackend::None over LiveTailnetHarness + FakeLocalApi.
            let none_root = unique_test_dir("s6b-tailnet-none");
            let none_work = none_root.join("work");
            std::fs::create_dir_all(&none_work).unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(&none_work)
                    .status()
                    .unwrap()
                    .success()
            );
            let none_work_canon = std::fs::canonicalize(&none_work).unwrap();
            let allowed_txt = none_work_canon.join("ok.txt");
            std::fs::write(&allowed_txt, "tailnet-none-ok\n").unwrap();

            let none_cfg_file = none_root.join("none-config.json");
            std::fs::write(
                &none_cfg_file,
                json!({
                    "runtime": { "backend": "none" },
                    "workspace_roots": [none_work_canon.to_string_lossy()],
                    "tailnet": { "enabled": true, "port": 8773 }
                })
                .to_string(),
            )
            .unwrap();
            let mut none_state = build_app_state(&none_root, None, json!({}));
            none_state.runtime_backend = RuntimeBackendSelection {
                backend: RuntimeBackend::None,
                source: "s6b_test",
                herdr_core_socket: None,
            };
            none_state.admitted_config = AdmittedBackendConfig::from_parts(
                none_cfg_file,
                crate::instance::InstanceId::default_instance(),
                EnvOverrides {
                    runtime_backend: Some("none".to_owned()),
                    ..EnvOverrides::default()
                },
            );

            let none_harness = LiveTailnetHarness::start_with_app_state(&none_root, none_state).await;
            none_harness.ingest_initial_snapshot(1);
            let none_token = none_harness.mint_token(1);

            let (fs_status, fs_rpc) = none_harness
                .post_mcp(
                    &none_token,
                    json!({
                        "jsonrpc": "2.0",
                        "id": "s6b-none-fs",
                        "method": "tools/call",
                        "params": {
                            "name": "herdr_fs_read",
                            "arguments": { "path": allowed_txt.to_string_lossy() }
                        }
                    }),
                )
                .await;
            assert_eq!(fs_status, StatusCode::OK, "none fs_read over tailnet: {fs_rpc}");
            let fs_body = parse_tool_text(&fs_rpc);
            assert_eq!(fs_body["ok"], true, "{fs_body}");
            assert!(fs_body.to_string().contains("tailnet-none-ok"), "{fs_body}");

            let (_, none_pty_rpc) = none_harness
                .post_mcp(
                    &none_token,
                    herdr_call(
                        "herdr_mcp.terminal.run",
                        json!({"backend_instance": "pty", "argv": ["/bin/echo", "no"], "cwd": none_work_canon}),
                    ),
                )
                .await;
            assert_eq!(
                parse_tool_text(&none_pty_rpc)["code"],
                "local_loopback_required"
            );

            let (_, none_send_rpc) = none_harness
                .post_mcp(
                    &none_token,
                    herdr_call(
                        "herdr_mcp.terminal.send",
                        json!({"target": "core:t1", "text": "blocked"}),
                    ),
                )
                .await;
            assert_eq!(
                parse_tool_text(&none_send_rpc)["code"],
                "local_loopback_required"
            );

            let del_none = none_harness
                .http
                .delete(format!("{}/mcp", none_harness.base_url))
                .header("host", &none_harness.expected_host)
                .header("authorization", format!("Bearer {none_token}"))
                .header("user-agent", "openai-mcp/1.0")
                .send()
                .await
                .unwrap();
            assert_eq!(del_none.status(), StatusCode::ACCEPTED);

            let _ = std::fs::remove_dir_all(&core_root);
            let _ = std::fs::remove_dir_all(&none_root);
        });
    }
}
