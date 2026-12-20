//! Concrete async WebSocket driver for the staged Rust Link transport core.
//!
//! This layer owns only socket I/O. It composes the same URL/subprotocol
//! handshake as the Node client, keeps the reversible link secret out of URLs
//! and error text, bounds WebSocket memory, and turns socket activity into
//! attempt-id-fenced events that can be fed into [`LinkTransportCore`].
//!
//! It deliberately does not own runtime dispatch, daemon configuration,
//! launchd/service mutation, or production activation.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, WebSocketConfig};
use tokio_tungstenite::{WebSocketStream, client_async_tls_with_config};
use url::Url;

use super::proxy::{
    LinkProxyResolution, ResolvedProxy, connect_via_proxy, resolve_link_proxy_detailed, wss_target,
};
use super::transport::{
    LINK_DEFAULT_HANDSHAKE_TIMEOUT_MS, LINK_DEFAULT_MAX_FRAME_BYTES, LinkTransportCore,
    SocketAttemptId, TransportAction, TransportError,
};
use crate::relay::protocol::HelloMessage;

pub const LINK_SUBPROTOCOL: &str = "herdr-link.v1";
const DEVICE_NAME_HEADER: &str = "x-herdr-device-name-b64";
pub const LINK_AUTH_PROTOCOL_PREFIX: &str = crate::device_auth::WS_AUTH_PROTOCOL_PREFIX;
pub const DEFAULT_WS_HARD_LIMIT_BYTES: usize = 1024 * 1024;
pub const DEFAULT_WS_WRITE_BUFFER_BYTES: usize = 16 * 1024;
pub const DEFAULT_WS_MAX_WRITE_BUFFER_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_SOCKET_COMMAND_CAPACITY: usize = 64;
pub const DEFAULT_SOCKET_EVENT_CAPACITY: usize = 64;
/// Per-route TCP + proxy tunnel + TLS + WebSocket upgrade deadline.
/// Reuses the 10 s Link handshake budget (`LINK_DEFAULT_HANDSHAKE_TIMEOUT_MS`,
/// matching `proxy::CONNECT_TIMEOUT` and `TAILNET_EDGE_HTTP_TIMEOUT`) so a
/// silently dropped route fails over instead of stalling in OS SYN-SENT.
pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = LINK_DEFAULT_HANDSHAKE_TIMEOUT_MS as u64;
pub const DEFAULT_FORCE_CLOSE_MS: u64 = 2_000;
pub const DEFAULT_MAX_CLOSE_REASON_BYTES: usize = 120;
pub const ABNORMAL_CLOSE_CODE: u16 = 1006;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketDriverConfig {
    pub hard_max_message_bytes: usize,
    pub hard_max_frame_bytes: usize,
    pub write_buffer_bytes: usize,
    pub max_write_buffer_bytes: usize,
    pub command_capacity: usize,
    pub event_capacity: usize,
    pub connect_timeout_ms: u64,
    pub force_close_ms: u64,
}

impl Default for SocketDriverConfig {
    fn default() -> Self {
        Self {
            hard_max_message_bytes: DEFAULT_WS_HARD_LIMIT_BYTES,
            hard_max_frame_bytes: DEFAULT_WS_HARD_LIMIT_BYTES,
            write_buffer_bytes: DEFAULT_WS_WRITE_BUFFER_BYTES,
            max_write_buffer_bytes: DEFAULT_WS_MAX_WRITE_BUFFER_BYTES,
            command_capacity: DEFAULT_SOCKET_COMMAND_CAPACITY,
            event_capacity: DEFAULT_SOCKET_EVENT_CAPACITY,
            connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
            force_close_ms: DEFAULT_FORCE_CLOSE_MS,
        }
    }
}

impl SocketDriverConfig {
    fn websocket_config(self) -> WebSocketConfig {
        WebSocketConfig::default()
            .write_buffer_size(self.write_buffer_bytes)
            .max_write_buffer_size(self.max_write_buffer_bytes)
            .max_message_size(Some(self.hard_max_message_bytes))
            .max_frame_size(Some(self.hard_max_frame_bytes))
    }

    fn normalized(self) -> Self {
        let protocol_floor = LINK_DEFAULT_MAX_FRAME_BYTES.saturating_add(1);
        let hard_max_message_bytes = self.hard_max_message_bytes.max(protocol_floor);
        let hard_max_frame_bytes = self.hard_max_frame_bytes.max(protocol_floor);
        let write_buffer_bytes = self.write_buffer_bytes.max(1);
        let max_write_buffer_bytes = self
            .max_write_buffer_bytes
            .max(write_buffer_bytes.saturating_add(hard_max_message_bytes));
        Self {
            hard_max_message_bytes,
            hard_max_frame_bytes,
            write_buffer_bytes,
            max_write_buffer_bytes,
            command_capacity: self.command_capacity.max(1),
            event_capacity: self.event_capacity.max(1),
            connect_timeout_ms: self.connect_timeout_ms.max(1),
            force_close_ms: self.force_close_ms.max(1),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SocketDriverError {
    InvalidUrl,
    InsecureScheme,
    InvalidSubprotocol,
    ConnectFailed,
    NegotiatedProtocolMissing,
    NegotiatedProtocolMismatch,
    CommandChannelClosed,
    CommandChannelFull,
    MissingHello,
    /// A caller-supplied admission gate refused this dial (P1-4C split→single
    /// Link handover). The Link reports offline and retries; it must not treat
    /// this as a terminal auth/contract rejection.
    AdmissionRefused(String),
    Transport(TransportError),
}

impl From<TransportError> for SocketDriverError {
    fn from(value: TransportError) -> Self {
        Self::Transport(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketCommand {
    SendText {
        attempt_id: SocketAttemptId,
        frame: String,
    },
    SendPing {
        attempt_id: SocketAttemptId,
    },
    Close {
        attempt_id: SocketAttemptId,
        code: u16,
        reason: String,
    },
    Terminate {
        attempt_id: SocketAttemptId,
    },
}

impl WebSocketCommand {
    pub fn attempt_id(&self) -> SocketAttemptId {
        match self {
            Self::SendText { attempt_id, .. }
            | Self::SendPing { attempt_id, .. }
            | Self::Close { attempt_id, .. }
            | Self::Terminate { attempt_id } => *attempt_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebSocketEvent {
    Opened {
        attempt_id: SocketAttemptId,
        selected_protocol: String,
    },
    Text {
        attempt_id: SocketAttemptId,
        text: String,
    },
    SocketErrorObserved {
        attempt_id: SocketAttemptId,
    },
    TransportLiveness {
        attempt_id: SocketAttemptId,
    },
    Closed {
        attempt_id: SocketAttemptId,
        code: u16,
        reason: String,
    },
}

pub struct SocketAttemptHandle {
    attempt_id: SocketAttemptId,
    command_tx: mpsc::Sender<WebSocketCommand>,
    event_rx: mpsc::Receiver<WebSocketEvent>,
    task: JoinHandle<()>,
}

impl SocketAttemptHandle {
    pub fn attempt_id(&self) -> SocketAttemptId {
        self.attempt_id
    }

    pub async fn next_event(&mut self) -> Option<WebSocketEvent> {
        self.event_rx.recv().await
    }

    /// Execute only the socket-bound subset of a reactor action.
    ///
    /// Returns `false` for timer/reconnect/higher-layer actions so the caller
    /// can route those elsewhere without duplicating socket policy here.
    ///
    /// Command delivery is non-blocking: a full or closed bounded channel fails
    /// closed immediately so the outer I/O loop can recycle the socket instead of
    /// parking on `send().await`.
    pub async fn execute_action(
        &self,
        action: &TransportAction,
    ) -> Result<bool, SocketDriverError> {
        let Some(command) = command_for_action(action) else {
            return Ok(false);
        };
        if command.attempt_id() != self.attempt_id {
            return Ok(false);
        }
        match self.command_tx.try_send(command) {
            Ok(()) => Ok(true),
            Err(mpsc::error::TrySendError::Full(_)) => Err(SocketDriverError::CommandChannelFull),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(SocketDriverError::CommandChannelClosed)
            }
        }
    }

    #[cfg(test)]
    fn for_test(
        attempt_id: SocketAttemptId,
        command_tx: mpsc::Sender<WebSocketCommand>,
        event_rx: mpsc::Receiver<WebSocketEvent>,
    ) -> Self {
        Self {
            attempt_id,
            command_tx,
            event_rx,
            task: tokio::spawn(async {}),
        }
    }

    pub fn abort(&self) {
        self.task.abort();
    }
}

impl Drop for SocketAttemptHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn build_link_auth_protocol(link_token: &str) -> String {
    let auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(link_token);
    crate::device_auth::encode_ws_bearer_subprotocol(&auth)
}

pub fn build_link_protocols(protocol_id: &str, link_token: &str) -> Vec<String> {
    let auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(link_token);
    crate::device_auth::ws_auth_subprotocols(protocol_id, &auth)
}

fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(*byte as char),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(&mut out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Node-parity edge URL construction. Only the workstation id enters the URL;
/// link credentials remain exclusively in the WebSocket subprotocol header.
pub fn build_edge_url(base_url: &str, workstation_id: &str) -> Result<String, SocketDriverError> {
    let mut url = Url::parse(base_url).map_err(|_| SocketDriverError::InvalidUrl)?;
    let base_path = url.path().trim_end_matches('/');
    let encoded = encode_uri_component(workstation_id);
    if !base_path.ends_with(&format!("/{encoded}")) {
        // `Url::path()` reports the origin root as `/`; after trimming it is
        // empty, but keep the root case explicit so the default `/ws` mapping
        // remains obvious and regression-proof.
        let prefix = if base_path.is_empty() || base_path == "/" {
            "/ws"
        } else {
            base_path
        };
        url.set_path(&format!("{prefix}/{encoded}"));
    }

    let retained = url
        .query_pairs()
        .filter(|(key, _)| key != "workstation_id" && key != "link_token")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    url.set_query(None);
    if !retained.is_empty() {
        url.query_pairs_mut().extend_pairs(retained);
    }
    Ok(url.to_string())
}

pub fn redact_url(raw: &str) -> String {
    if let Ok(mut url) = Url::parse(raw) {
        let pairs = url
            .query_pairs()
            .map(|(key, value)| {
                if key == "link_token" {
                    (key.into_owned(), "***".to_owned())
                } else {
                    (key.into_owned(), value.into_owned())
                }
            })
            .collect::<Vec<_>>();
        url.set_query(None);
        if !pairs.is_empty() {
            url.query_pairs_mut().extend_pairs(pairs);
        }
        return url.to_string();
    }

    let mut result = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(index) = rest.find("link_token=") {
        let (head, after_head) = rest.split_at(index);
        result.push_str(head);
        result.push_str("link_token=***");
        let after_value = &after_head["link_token=".len()..];
        match after_value.find('&') {
            Some(end) => {
                rest = &after_value[end..];
            }
            None => {
                rest = "";
                break;
            }
        }
    }
    result.push_str(rest);
    result
}

pub fn validate_wss_url(raw: &str) -> Result<Url, SocketDriverError> {
    let url = Url::parse(raw).map_err(|_| SocketDriverError::InvalidUrl)?;
    match url.scheme() {
        "wss" => Ok(url),
        "ws" if matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
            || matches!(url.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback())
            || matches!(
                url.host(),
                Some(url::Host::Domain(domain)) if domain.eq_ignore_ascii_case("localhost")
            ) =>
        {
            Ok(url)
        }
        _ => Err(SocketDriverError::InsecureScheme),
    }
}

/// Rustls 0.23 requires a process-level crypto provider whenever provider
/// selection is not unambiguous. The wider Herdr graph currently selects
/// aws-lc-rs through reqwest, but the WebSocket driver must not rely on that
/// unrelated dependency forever. Install the same provider explicitly when
/// the process has not already selected one; preserve an existing choice.
fn ensure_rustls_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

fn client_request_with_protocol(
    edge_url: &str,
    protocol_header: HeaderValue,
    device_name: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, SocketDriverError> {
    validate_wss_url(edge_url)?;
    let mut request = edge_url
        .into_client_request()
        .map_err(|_| SocketDriverError::InvalidUrl)?;
    request
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, protocol_header);
    if let Some(name) = device_name.and_then(crate::device_name::normalize_device_display_name) {
        let encoded = URL_SAFE_NO_PAD.encode(name.as_bytes());
        if let Ok(header) = HeaderValue::from_str(&encoded) {
            request.headers_mut().insert(DEVICE_NAME_HEADER, header);
        }
    }
    Ok(request)
}

#[cfg(test)]
fn client_request(
    edge_url: &str,
    application_protocol: &str,
    device_auth: &crate::device_auth::DeviceAuthMaterial,
    device_name: Option<&str>,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, SocketDriverError> {
    let header = crate::device_auth::ws_auth_protocol_header(application_protocol, device_auth)
        .map_err(|_| SocketDriverError::InvalidSubprotocol)?;
    client_request_with_protocol(edge_url, header, device_name)
}

fn build_ws_challenge_client(
    proxy: Option<&ResolvedProxy>,
    timeout: Duration,
) -> Result<reqwest::Client, SocketDriverError> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(timeout)
        .timeout(timeout)
        .no_proxy();
    if let Some(resolved) = proxy {
        let reqwest_proxy =
            reqwest::Proxy::all(&resolved.url).map_err(|_| SocketDriverError::ConnectFailed)?;
        builder = builder.proxy(reqwest_proxy);
    }
    builder
        .build()
        .map_err(|_| SocketDriverError::ConnectFailed)
}

async fn resolve_ws_auth_protocol_header(
    edge_url: &str,
    application_protocol: &str,
    device_auth: &crate::device_auth::DeviceAuthMaterial,
    connect_timeout: Duration,
    proxy: Option<&ResolvedProxy>,
) -> Result<HeaderValue, SocketDriverError> {
    if let Some(kp) = device_auth.ed25519_keypair() {
        let target = crate::device_auth::derive_ws_challenge_target(edge_url)
            .map_err(|_| SocketDriverError::InvalidUrl)?;
        let client = build_ws_challenge_client(proxy, connect_timeout)?;
        match crate::device_auth::fetch_auth_challenge_async(
            &client,
            &target.challenge_url,
            &target.workstation_id,
            &target.signing_host,
            crate::device_auth::ChallengePurpose::WsLink,
        )
        .await
        {
            Ok(challenge) => {
                let signing_input = crate::device_auth::build_device_auth_signing_input(
                    crate::device_auth::ChallengePurpose::WsLink,
                    &target.signing_host,
                    "GET",
                    &target.signing_path,
                    &target.workstation_id,
                    &challenge.challenge_id,
                    &challenge.nonce,
                    crate::device_auth::EMPTY_BODY_SHA256,
                );
                let sig_b64u = kp.sign_b64u(&signing_input);
                return crate::device_auth::ws_signed_protocol_header(
                    application_protocol,
                    &challenge.challenge_id,
                    &sig_b64u,
                )
                .map_err(|_| SocketDriverError::InvalidSubprotocol);
            }
            Err(crate::device_auth::ChallengeFetchError::UnsupportedOrDisabled { .. })
                if device_auth.bearer_secret().is_some() => {}
            Err(_) => return Err(SocketDriverError::ConnectFailed),
        }
    }
    crate::device_auth::ws_auth_protocol_header(application_protocol, device_auth)
        .map_err(|_| SocketDriverError::InvalidSubprotocol)
}

fn verify_selected_protocol(
    selected: Option<&HeaderValue>,
    application_protocol: &str,
) -> Result<String, SocketDriverError> {
    let selected = selected.ok_or(SocketDriverError::NegotiatedProtocolMissing)?;
    let selected = selected
        .to_str()
        .map_err(|_| SocketDriverError::NegotiatedProtocolMismatch)?
        .trim();
    if selected != application_protocol {
        return Err(SocketDriverError::NegotiatedProtocolMismatch);
    }
    Ok(selected.to_owned())
}

pub fn command_for_action(action: &TransportAction) -> Option<WebSocketCommand> {
    match action {
        TransportAction::SendFrame { attempt_id, frame } => Some(WebSocketCommand::SendText {
            attempt_id: *attempt_id,
            frame: frame.clone(),
        }),
        TransportAction::TransportPingDue { attempt_id } => Some(WebSocketCommand::SendPing {
            attempt_id: *attempt_id,
        }),
        TransportAction::CloseSocket {
            attempt_id,
            code,
            reason,
        } => Some(WebSocketCommand::Close {
            attempt_id: *attempt_id,
            code: *code,
            reason: (*reason).to_owned(),
        }),
        TransportAction::TerminateSocket { attempt_id } => Some(WebSocketCommand::Terminate {
            attempt_id: *attempt_id,
        }),
        _ => None,
    }
}

/// Feed one concrete socket event back into the transport reactor.
///
/// The caller supplies `hello` only for `Opened`; this keeps runtime identity
/// construction outside the socket layer. All other events are translated
/// without any runtime or credential knowledge.
pub fn feed_socket_event(
    core: &mut LinkTransportCore,
    event: WebSocketEvent,
    hello: Option<HelloMessage>,
    now_ms: i64,
    rng_sample: f64,
) -> Result<Vec<TransportAction>, SocketDriverError> {
    match event {
        WebSocketEvent::Opened { attempt_id, .. } => {
            let hello = hello.ok_or(SocketDriverError::MissingHello)?;
            Ok(core.socket_opened(attempt_id, hello)?)
        }
        WebSocketEvent::Text { attempt_id, text } => {
            Ok(core.frame_received(attempt_id, &text, now_ms, rng_sample)?)
        }
        WebSocketEvent::TransportLiveness { attempt_id } => {
            if core.active_attempt() == Some(attempt_id) {
                core.transport_liveness_observed(now_ms);
            }
            Ok(Vec::new())
        }
        WebSocketEvent::SocketErrorObserved { attempt_id } => Ok(core.socket_error(attempt_id)),
        WebSocketEvent::Closed {
            attempt_id,
            code,
            reason,
        } => Ok(core.socket_closed(attempt_id, code, reason, now_ms, rng_sample)?),
    }
}

const MAX_CONCURRENT_DNS_RESOLVERS: usize = 4;

fn global_dns_resolver_semaphore() -> Arc<tokio::sync::Semaphore> {
    static GLOBAL: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    Arc::clone(
        GLOBAL.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DNS_RESOLVERS))),
    )
}

// Bounded to MAX_CONCURRENT_DNS_RESOLVERS concurrent OS threads; getaddrinfo
// returns on the system resolver timeout, so permits free up; a permanently
// hung resolver is a documented residual.
pub(super) async fn resolve_socket_addrs_off_pool(
    host: &str,
    port: u16,
) -> std::io::Result<Vec<std::net::SocketAddr>> {
    resolve_socket_addrs_with_semaphore_and_resolver(
        host,
        port,
        global_dns_resolver_semaphore(),
        |host, port| {
            use std::net::ToSocketAddrs as _;
            (host, port).to_socket_addrs().map(|iter| iter.collect())
        },
    )
    .await
}

async fn resolve_socket_addrs_with_semaphore_and_resolver<R>(
    host: &str,
    port: u16,
    semaphore: Arc<tokio::sync::Semaphore>,
    resolver: R,
) -> std::io::Result<Vec<std::net::SocketAddr>>
where
    R: FnOnce(&str, u16) -> std::io::Result<Vec<std::net::SocketAddr>> + Send + 'static,
{
    use std::net::{IpAddr, SocketAddr};
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let permit = semaphore.try_acquire_owned().map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "DNS resolver concurrency limit reached",
        )
    })?;
    let host_owned = trimmed.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("herdr-link-dns".to_owned())
        .spawn(move || {
            let _permit = permit;
            let _ = tx.send(resolver(&host_owned, port));
        })
        .map_err(|error| {
            std::io::Error::other(format!("failed to spawn DNS resolver thread: {error}"))
        })?;
    rx.await
        .map_err(|_| std::io::Error::other("DNS resolver thread exited unexpectedly"))?
}

fn direct_target_host_port(edge_url: &str) -> Result<(String, u16), SocketDriverError> {
    let parsed = Url::parse(edge_url).map_err(|_| SocketDriverError::InvalidUrl)?;
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or(SocketDriverError::InvalidUrl)?
        .to_owned();
    let port = parsed
        .port_or_known_default()
        .ok_or(SocketDriverError::InvalidUrl)?;
    Ok((host, port))
}

/// Connect one production socket attempt with an explicit resolved proxy
/// configuration (or direct connection when `proxy` is `None`).
#[allow(clippy::too_many_arguments)]
pub async fn connect_socket_attempt_with_proxy(
    edge_url: &str,
    application_protocol: &str,
    device_auth: &crate::device_auth::DeviceAuthMaterial,
    device_name: Option<&str>,
    attempt_id: SocketAttemptId,
    config: SocketDriverConfig,
    proxy: Option<&ResolvedProxy>,
    lifetime_guard: Option<Arc<dyn Send + Sync>>,
) -> Result<SocketAttemptHandle, SocketDriverError> {
    ensure_rustls_crypto_provider();
    let config = config.normalized();
    let connect_timeout = Duration::from_millis(config.connect_timeout_ms);
    let protocol_header = resolve_ws_auth_protocol_header(
        edge_url,
        application_protocol,
        device_auth,
        connect_timeout,
        proxy,
    )
    .await?;
    let request = client_request_with_protocol(edge_url, protocol_header, device_name)?;
    let proxy_target = if let Some(proxy) = proxy {
        let (target_host, target_port) =
            wss_target(edge_url).ok_or(SocketDriverError::InvalidUrl)?;
        Some((proxy, target_host, target_port))
    } else {
        None
    };
    let direct_target = if proxy_target.is_none() {
        Some(direct_target_host_port(edge_url)?)
    } else {
        None
    };
    let (socket, response) = tokio::time::timeout(connect_timeout, async {
        if let Some((proxy, target_host, target_port)) = proxy_target {
            let tcp = connect_via_proxy(&proxy.url, &target_host, target_port)
                .await
                .map_err(|_| SocketDriverError::ConnectFailed)?;
            client_async_tls_with_config(request, tcp, Some(config.websocket_config()), None)
                .await
                .map_err(|_| SocketDriverError::ConnectFailed)
        } else {
            let (host, port) = direct_target.ok_or(SocketDriverError::InvalidUrl)?;
            let addrs = resolve_socket_addrs_off_pool(&host, port)
                .await
                .map_err(|_| SocketDriverError::ConnectFailed)?;
            let tcp = tokio::net::TcpStream::connect(&addrs[..])
                .await
                .map_err(|_| SocketDriverError::ConnectFailed)?;
            tcp.set_nodelay(true)
                .map_err(|_| SocketDriverError::ConnectFailed)?;
            client_async_tls_with_config(request, tcp, Some(config.websocket_config()), None)
                .await
                .map_err(|_| SocketDriverError::ConnectFailed)
        }
    })
    .await
    .map_err(|_| SocketDriverError::ConnectFailed)??;

    let selected_protocol = verify_selected_protocol(
        response.headers().get(SEC_WEBSOCKET_PROTOCOL),
        application_protocol,
    )?;

    let (command_tx, command_rx) = mpsc::channel(config.command_capacity);
    let (event_tx, event_rx) = mpsc::channel(config.event_capacity);
    event_tx
        .send(WebSocketEvent::Opened {
            attempt_id,
            selected_protocol,
        })
        .await
        .map_err(|_| SocketDriverError::CommandChannelClosed)?;
    // Ownership is bundled *before* the spawn: fields drop in declaration order,
    // so the socket is always released before the Link owner lock share -- even
    // if the driver task is cancelled before its first poll.
    let owned = OwnedSocket {
        socket,
        _ownership_guard: lifetime_guard,
    };
    let task = tokio::spawn(run_connected_socket(
        owned, attempt_id, command_rx, event_tx, config,
    ));

    Ok(SocketAttemptHandle {
        attempt_id,
        command_tx,
        event_rx,
        task,
    })
}

/// Connect one production socket attempt. Connection failures are deliberately
/// collapsed to a non-secret error; tungstenite handshake diagnostics may
/// contain request metadata and must never expose the reversible auth protocol.
pub async fn connect_socket_attempt(
    edge_url: &str,
    application_protocol: &str,
    link_token: &str,
    device_name: Option<&str>,
    attempt_id: SocketAttemptId,
    config: SocketDriverConfig,
) -> Result<SocketAttemptHandle, SocketDriverError> {
    let proxy = match resolve_link_proxy_detailed() {
        LinkProxyResolution::Proxy(resolved) => Some(resolved),
        _ => None,
    };
    let auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked(link_token);
    connect_socket_attempt_with_proxy(
        edge_url,
        application_protocol,
        &auth,
        device_name,
        attempt_id,
        config,
        proxy.as_ref(),
        None,
    )
    .await
}

async fn send_event(event_tx: &mpsc::Sender<WebSocketEvent>, event: WebSocketEvent) -> bool {
    event_tx.send(event).await.is_ok()
}

fn bounded_close_reason(reason: &str) -> String {
    if reason.len() <= DEFAULT_MAX_CLOSE_REASON_BYTES {
        return reason.to_owned();
    }
    let mut end = DEFAULT_MAX_CLOSE_REASON_BYTES;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_owned()
}

async fn emit_error_then_closed(
    event_tx: &mpsc::Sender<WebSocketEvent>,
    attempt_id: SocketAttemptId,
    reason: &'static str,
) {
    if !send_event(event_tx, WebSocketEvent::SocketErrorObserved { attempt_id }).await {
        return;
    }
    let _ = send_event(
        event_tx,
        WebSocketEvent::Closed {
            attempt_id,
            code: ABNORMAL_CLOSE_CODE,
            reason: reason.to_owned(),
        },
    )
    .await;
}

/// A connected socket plus the ownership share it keeps alive. The socket is
/// declared first so it is dropped first, in every path (normal exit, panic,
/// cancellation before the first poll).
struct OwnedSocket<S> {
    socket: WebSocketStream<S>,
    _ownership_guard: Option<Arc<dyn Send + Sync>>,
}

async fn run_connected_socket<S>(
    mut owned: OwnedSocket<S>,
    attempt_id: SocketAttemptId,
    mut command_rx: mpsc::Receiver<WebSocketCommand>,
    event_tx: mpsc::Sender<WebSocketEvent>,
    config: SocketDriverConfig,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let socket = &mut owned.socket;
    let close_sleep = sleep(Duration::from_secs(365 * 24 * 60 * 60));
    tokio::pin!(close_sleep);
    let mut close_armed = false;

    loop {
        tokio::select! {
            _ = &mut close_sleep, if close_armed => {
                let _ = send_event(
                    &event_tx,
                    WebSocketEvent::Closed {
                        attempt_id,
                        code: ABNORMAL_CLOSE_CODE,
                        reason: "close handshake timeout".to_owned(),
                    },
                ).await;
                break;
            }
            command = command_rx.recv() => {
                let Some(command) = command else {
                    let _ = send_event(
                        &event_tx,
                        WebSocketEvent::Closed {
                            attempt_id,
                            code: ABNORMAL_CLOSE_CODE,
                            reason: "driver command channel closed".to_owned(),
                        },
                    ).await;
                    break;
                };
                if command.attempt_id() != attempt_id {
                    continue;
                }
                match command {
                    WebSocketCommand::SendText { frame, .. } => {
                        if socket.send(Message::Text(frame.into())).await.is_err() {
                            emit_error_then_closed(&event_tx, attempt_id, "socket send failed").await;
                            break;
                        }
                    }
                    WebSocketCommand::SendPing { .. } => {
                        if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                            emit_error_then_closed(&event_tx, attempt_id, "socket ping failed").await;
                            break;
                        }
                    }
                    WebSocketCommand::Close { code, reason, .. } => {
                        let frame = CloseFrame {
                            code: CloseCode::from(code),
                            reason: bounded_close_reason(&reason).into(),
                        };
                        if socket.close(Some(frame)).await.is_err() {
                            emit_error_then_closed(&event_tx, attempt_id, "socket close failed").await;
                            break;
                        }
                        close_armed = true;
                        close_sleep.as_mut().reset(
                            Instant::now() + Duration::from_millis(config.force_close_ms),
                        );
                    }
                    WebSocketCommand::Terminate { .. } => {
                        let _ = send_event(
                            &event_tx,
                            WebSocketEvent::Closed {
                                attempt_id,
                                code: ABNORMAL_CLOSE_CODE,
                                reason: "socket terminated".to_owned(),
                            },
                        ).await;
                        break;
                    }
                }
            }
            incoming = socket.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if !send_event(
                            &event_tx,
                            WebSocketEvent::Text {
                                attempt_id,
                                text: text.to_string(),
                            },
                        ).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        if !send_event(
                            &event_tx,
                            WebSocketEvent::Text { attempt_id, text },
                        ).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        let (code, reason) = frame
                            .map(|frame| (u16::from(frame.code), frame.reason.to_string()))
                            .unwrap_or((ABNORMAL_CLOSE_CODE, String::new()));
                        // Tungstenite queues the RFC close reply when the peer
                        // close is read. Flush that automatic acknowledgement
                        // before publishing Closed and dropping the stream.
                        let _ = socket.flush().await;
                        let _ = send_event(
                            &event_tx,
                            WebSocketEvent::Closed { attempt_id, code, reason },
                        ).await;
                        break;
                    }
                    Some(Ok(Message::Ping(_))) => {
                        // Tungstenite answers inbound ping with pong locally.
                    }
                    Some(Ok(Message::Pong(_))) => {
                        if !send_event(
                            &event_tx,
                            WebSocketEvent::TransportLiveness { attempt_id },
                        ).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Frame(_))) => {
                        // Raw frames are an internal tungstenite detail and never
                        // enter the application Relay contract.
                    }
                    Some(Err(_)) => {
                        emit_error_then_closed(&event_tx, attempt_id, "socket read failed").await;
                        break;
                    }
                    None => {
                        let _ = send_event(
                            &event_tx,
                            WebSocketEvent::Closed {
                                attempt_id,
                                code: ABNORMAL_CLOSE_CODE,
                                reason: "socket eof".to_owned(),
                            },
                        ).await;
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use serde_json::Number;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::duplex;
    use tokio::sync::mpsc;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::protocol::{Message, Role};

    use super::*;
    use crate::link::backoff::ExponentialBackoff;

    /// P1-4C D1: the socket must be released *before* the ownership share, in
    /// every path. The guard's destructor checks that the transport is already
    /// gone, so a wrong drop order fails here rather than being invisible.
    #[tokio::test]
    async fn cancelled_socket_driver_drops_the_transport_before_its_ownership_share() {
        let config = SocketDriverConfig::default().normalized();
        let (client_io, server_io) = duplex(16 * 1024);
        let probe = Arc::new(TransportProbe {
            transport_gone: AtomicBool::new(false),
            order_ok: AtomicBool::new(false),
            guard_dropped: AtomicBool::new(false),
        });
        let client = WebSocketStream::from_raw_socket(
            DropProbeIo {
                inner: client_io,
                probe: Arc::clone(&probe),
            },
            Role::Client,
            None,
        )
        .await;

        // Normal exit first.
        let (command_tx, command_rx) = mpsc::channel(config.command_capacity);
        let (event_tx, _event_rx) = mpsc::channel(config.event_capacity);
        let attempt_id = SocketAttemptId(21);
        let task = tokio::spawn(run_connected_socket(
            OwnedSocket {
                socket: client,
                _ownership_guard: Some(Arc::new(GuardProbe(Arc::clone(&probe)))),
            },
            attempt_id,
            command_rx,
            event_tx,
            config,
        ));
        // Cancellation before the driver ever observes a command.
        task.abort();
        let _ = task.await;
        assert!(
            probe.guard_dropped.load(Ordering::SeqCst),
            "cancelling the driver must release its ownership share"
        );
        assert!(
            probe.order_ok.load(Ordering::SeqCst),
            "the transport must be dropped before the ownership share is released"
        );
        drop(command_tx);
        drop(server_io);
    }

    /// Records the socket teardown and verifies drop order from the guard side.
    struct TransportProbe {
        transport_gone: AtomicBool,
        order_ok: AtomicBool,
        guard_dropped: AtomicBool,
    }

    /// Transport wrapper that records its own destruction, so the guard can prove
    /// the socket really went away first.
    struct DropProbeIo<T> {
        inner: T,
        probe: Arc<TransportProbe>,
    }

    impl<T> Drop for DropProbeIo<T> {
        fn drop(&mut self) {
            self.probe.transport_gone.store(true, Ordering::SeqCst);
        }
    }

    impl<T: AsyncRead + Unpin> AsyncRead for DropProbeIo<T> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl<T: AsyncWrite + Unpin> AsyncWrite for DropProbeIo<T> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    struct GuardProbe(Arc<TransportProbe>);

    impl Drop for GuardProbe {
        fn drop(&mut self) {
            self.0.order_ok.store(
                self.0.transport_gone.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            self.0.guard_dropped.store(true, Ordering::SeqCst);
        }
    }

    use crate::link::lifecycle::ConnectionPhase;
    use crate::link::transport::TransportConfig;
    use crate::relay::protocol::RuntimeContractInfo;
    use crate::relay::wire::build_hello_message;

    fn hello() -> HelloMessage {
        build_hello_message(
            "w5C",
            "boot1",
            "0.4.0-alpha.6",
            vec!["relay.request".to_owned()],
            RuntimeContractInfo {
                runtime_version: "0.4.0-alpha.6".to_owned(),
                runtime_commit: None,
                runtime_generation: Some("g1".to_owned()),
                contract_epoch: Number::from(2),
                contract_hash: Some("sha256:test".to_owned()),
                herdr_version: Some("0.8.2".to_owned()),
                herdr_protocol: Some("20".to_owned()),
            },
            Number::from(1_000),
        )
    }

    fn core() -> LinkTransportCore {
        LinkTransportCore::new(
            "w5C",
            Some(3),
            ExponentialBackoff::default(),
            TransportConfig::default(),
        )
    }

    #[test]
    fn helpers_match_node_socket_oracle_and_keep_token_out_of_url() {
        assert_eq!(
            build_link_auth_protocol("tok-123"),
            "herdr-auth.746f6b2d313233"
        );
        assert_eq!(
            build_link_protocols(LINK_SUBPROTOCOL, "tok-123"),
            vec![
                "herdr-link.v1".to_owned(),
                "herdr-auth.746f6b2d313233".to_owned()
            ]
        );
        assert_eq!(
            build_link_protocols(LINK_SUBPROTOCOL, ""),
            vec!["herdr-link.v1".to_owned()]
        );

        let built = build_edge_url(
            "wss://edge.test/ws?workstation_id=old&link_token=tok-123&keep=yes",
            "w5C",
        )
        .unwrap();
        assert_eq!(built, "wss://edge.test/ws/w5C?keep=yes");
        assert!(!built.contains("tok-123"));
        assert!(!built.contains("link_token"));
        assert!(!built.contains("workstation_id"));
        assert_eq!(
            build_edge_url("wss://edge.test/ws/w5C", "w5C").unwrap(),
            "wss://edge.test/ws/w5C"
        );
        assert_eq!(
            build_edge_url("wss://edge.test", "a b:c").unwrap(),
            "wss://edge.test/ws/a%20b%3Ac"
        );
        assert_eq!(
            build_edge_url("wss://edge.test/", "a b:c").unwrap(),
            "wss://edge.test/ws/a%20b%3Ac"
        );
    }

    #[test]
    fn redaction_and_wss_gate_never_require_secret_logging() {
        let redacted = redact_url("wss://edge.test/ws?link_token=tok-123&x=1");
        assert!(!redacted.contains("tok-123"));
        assert!(redacted.contains("link_token="));
        assert_eq!(
            redact_url("broken:// url?link_token=tok-123&x=1"),
            "broken:// url?link_token=***&x=1"
        );
        assert!(validate_wss_url("wss://edge.test/ws").is_ok());
        assert_eq!(
            validate_wss_url("ws://edge.test/ws"),
            Err(SocketDriverError::InsecureScheme)
        );
    }

    #[test]
    fn rustls_crypto_provider_is_explicitly_available_before_wss_connect() {
        ensure_rustls_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        let _ = rustls::ClientConfig::builder();
    }

    #[test]
    fn websocket_hard_cap_stays_above_relay_budget_and_queues_are_bounded() {
        let config = SocketDriverConfig {
            hard_max_message_bytes: 1,
            hard_max_frame_bytes: 1,
            write_buffer_bytes: 0,
            max_write_buffer_bytes: 0,
            command_capacity: 0,
            event_capacity: 0,
            connect_timeout_ms: 0,
            force_close_ms: 0,
        }
        .normalized();
        assert!(config.hard_max_message_bytes > LINK_DEFAULT_MAX_FRAME_BYTES);
        assert!(config.hard_max_frame_bytes > LINK_DEFAULT_MAX_FRAME_BYTES);
        assert_eq!(config.command_capacity, 1);
        assert_eq!(config.event_capacity, 1);
        assert_eq!(config.connect_timeout_ms, 1);
        assert_eq!(config.force_close_ms, 1);
        assert!(config.max_write_buffer_bytes > config.write_buffer_bytes);
    }

    #[test]
    fn request_header_contains_app_then_hex_auth_protocol() {
        let auth = crate::device_auth::DeviceAuthMaterial::from_raw_bearer_unchecked("tok-123");
        let request = client_request(
            "wss://edge.test/ws/w5C",
            LINK_SUBPROTOCOL,
            &auth,
            Some("青闲 MacBook Air"),
        )
        .unwrap();
        assert_eq!(
            request
                .headers()
                .get(SEC_WEBSOCKET_PROTOCOL)
                .unwrap()
                .to_str()
                .unwrap(),
            "herdr-link.v1, herdr-auth.746f6b2d313233"
        );
        assert_eq!(
            request
                .headers()
                .get(DEVICE_NAME_HEADER)
                .unwrap()
                .to_str()
                .unwrap(),
            URL_SAFE_NO_PAD.encode("青闲 MacBook Air".as_bytes())
        );
        assert!(!request.uri().to_string().contains("tok-123"));
    }

    #[test]
    fn selected_subprotocol_is_required_and_must_be_the_application_protocol() {
        let good = HeaderValue::from_static("herdr-link.v1");
        let wrong = HeaderValue::from_static("herdr-auth.00");
        assert_eq!(
            verify_selected_protocol(Some(&good), LINK_SUBPROTOCOL).unwrap(),
            LINK_SUBPROTOCOL
        );
        assert_eq!(
            verify_selected_protocol(None, LINK_SUBPROTOCOL),
            Err(SocketDriverError::NegotiatedProtocolMissing)
        );
        assert_eq!(
            verify_selected_protocol(Some(&wrong), LINK_SUBPROTOCOL),
            Err(SocketDriverError::NegotiatedProtocolMismatch)
        );
    }

    #[test]
    fn feed_socket_events_drives_existing_attempt_fence_and_handshake() {
        let mut core = core();
        let start = core.start().unwrap();
        let attempt_id = match start.as_slice() {
            [TransportAction::OpenSocket { attempt_id }] => *attempt_id,
            other => panic!("unexpected start actions: {other:?}"),
        };
        let opened = feed_socket_event(
            &mut core,
            WebSocketEvent::Opened {
                attempt_id,
                selected_protocol: LINK_SUBPROTOCOL.to_owned(),
            },
            Some(hello()),
            1_000,
            0.5,
        )
        .unwrap();
        assert_eq!(core.phase(), ConnectionPhase::Handshake);
        assert!(matches!(
            opened.as_slice(),
            [
                TransportAction::SendFrame { .. },
                TransportAction::ArmHandshakeTimeout { .. }
            ]
        ));

        let stale = feed_socket_event(
            &mut core,
            WebSocketEvent::Closed {
                attempt_id: SocketAttemptId(attempt_id.0 + 99),
                code: 1006,
                reason: "stale".to_owned(),
            },
            None,
            1_100,
            0.5,
        )
        .unwrap();
        assert!(stale.is_empty());
        assert_eq!(core.phase(), ConnectionPhase::Handshake);
    }

    #[tokio::test]
    async fn connected_task_maps_text_binary_and_close_without_unbounded_channels() {
        let config = SocketDriverConfig::default().normalized();
        let (client_io, server_io) = duplex(64 * 1024);
        let client = WebSocketStream::from_raw_socket(
            client_io,
            Role::Client,
            Some(config.websocket_config()),
        )
        .await;
        let mut server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let (command_tx, command_rx) = mpsc::channel(config.command_capacity);
        let (event_tx, mut event_rx) = mpsc::channel(config.event_capacity);
        let attempt_id = SocketAttemptId(7);
        let task = tokio::spawn(run_connected_socket(
            OwnedSocket {
                socket: client,
                _ownership_guard: None,
            },
            attempt_id,
            command_rx,
            event_tx,
            config,
        ));

        command_tx
            .send(WebSocketCommand::SendText {
                attempt_id,
                frame: "client-frame".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(
            server.next().await.unwrap().unwrap(),
            Message::Text("client-frame".into())
        );

        server
            .send(Message::Text("server-text".into()))
            .await
            .unwrap();
        server
            .send(Message::Binary(vec![b'{', 0xff, b'}'].into()))
            .await
            .unwrap();
        server
            .close(Some(CloseFrame {
                code: CloseCode::Away,
                reason: "bye".into(),
            }))
            .await
            .unwrap();

        assert_eq!(
            event_rx.recv().await.unwrap(),
            WebSocketEvent::Text {
                attempt_id,
                text: "server-text".to_owned(),
            }
        );
        match event_rx.recv().await.unwrap() {
            WebSocketEvent::Text {
                attempt_id: got,
                text,
            } => {
                assert_eq!(got, attempt_id);
                assert_eq!(text, "{�}");
            }
            other => panic!("unexpected binary event: {other:?}"),
        }
        assert_eq!(
            event_rx.recv().await.unwrap(),
            WebSocketEvent::Closed {
                attempt_id,
                code: 1001,
                reason: "bye".to_owned(),
            }
        );
        match server.next().await.unwrap().unwrap() {
            Message::Close(Some(frame)) => {
                assert_eq!(u16::from(frame.code), 1001);
                assert_eq!(frame.reason, "bye");
            }
            other => panic!("expected close acknowledgement, got {other:?}"),
        }
        task.await.unwrap();
    }

    #[tokio::test]
    async fn terminate_is_attempt_scoped_and_emits_one_abnormal_close() {
        let config = SocketDriverConfig::default().normalized();
        let (client_io, server_io) = duplex(16 * 1024);
        let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let _server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let (command_tx, command_rx) = mpsc::channel(config.command_capacity);
        let (event_tx, mut event_rx) = mpsc::channel(config.event_capacity);
        let attempt_id = SocketAttemptId(11);
        let task = tokio::spawn(run_connected_socket(
            OwnedSocket {
                socket: client,
                _ownership_guard: None,
            },
            attempt_id,
            command_rx,
            event_tx,
            config,
        ));

        command_tx
            .send(WebSocketCommand::Terminate {
                attempt_id: SocketAttemptId(12),
            })
            .await
            .unwrap();
        tokio::task::yield_now().await;
        assert!(event_rx.try_recv().is_err());

        command_tx
            .send(WebSocketCommand::Terminate { attempt_id })
            .await
            .unwrap();
        assert_eq!(
            event_rx.recv().await.unwrap(),
            WebSocketEvent::Closed {
                attempt_id,
                code: ABNORMAL_CLOSE_CODE,
                reason: "socket terminated".to_owned(),
            }
        );
        task.await.unwrap();
    }

    #[tokio::test]
    async fn graceful_close_has_a_bounded_force_termination_deadline() {
        let config = SocketDriverConfig {
            force_close_ms: 10,
            ..SocketDriverConfig::default()
        }
        .normalized();
        let (client_io, server_io) = duplex(16 * 1024);
        let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let _server = WebSocketStream::from_raw_socket(server_io, Role::Server, None).await;
        let (command_tx, command_rx) = mpsc::channel(config.command_capacity);
        let (event_tx, mut event_rx) = mpsc::channel(config.event_capacity);
        let attempt_id = SocketAttemptId(13);
        let task = tokio::spawn(run_connected_socket(
            OwnedSocket {
                socket: client,
                _ownership_guard: None,
            },
            attempt_id,
            command_rx,
            event_tx,
            config,
        ));

        command_tx
            .send(WebSocketCommand::Close {
                attempt_id,
                code: 1000,
                reason: "client shutdown".to_owned(),
            })
            .await
            .unwrap();
        assert_eq!(
            event_rx.recv().await.unwrap(),
            WebSocketEvent::Closed {
                attempt_id,
                code: ABNORMAL_CLOSE_CODE,
                reason: "close handshake timeout".to_owned(),
            }
        );
        task.await.unwrap();
    }

    #[tokio::test]
    async fn execute_action_fails_closed_on_full_or_closed_command_channel() {
        let attempt_id = SocketAttemptId(21);
        let (command_tx, command_rx) = mpsc::channel(1);
        let (_event_tx, event_rx) = mpsc::channel(1);
        let handle = SocketAttemptHandle::for_test(attempt_id, command_tx, event_rx);
        let send = TransportAction::SendFrame {
            attempt_id,
            frame: "one".to_owned(),
        };
        let started = std::time::Instant::now();
        assert_eq!(handle.execute_action(&send).await, Ok(true));
        assert_eq!(
            handle.execute_action(&send).await,
            Err(SocketDriverError::CommandChannelFull)
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "full command queue must not park the caller"
        );
        drop(command_rx);
        assert_eq!(
            handle.execute_action(&send).await,
            Err(SocketDriverError::CommandChannelClosed)
        );
    }

    #[test]
    fn dns_resolver_fails_fast_when_permits_saturated() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("dns-cap-test".to_owned())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        use std::sync::{Condvar, Mutex};

                        let semaphore = Arc::new(tokio::sync::Semaphore::new(
                            super::MAX_CONCURRENT_DNS_RESOLVERS,
                        ));
                        let gate = Arc::new((Mutex::new(true), Condvar::new()));
                        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();

                        let mut waiters = Vec::with_capacity(super::MAX_CONCURRENT_DNS_RESOLVERS);
                        for _ in 0..super::MAX_CONCURRENT_DNS_RESOLVERS {
                            let sem = Arc::clone(&semaphore);
                            let gate = Arc::clone(&gate);
                            let entered_tx = entered_tx.clone();
                            waiters.push(tokio::spawn(async move {
                                super::resolve_socket_addrs_with_semaphore_and_resolver(
                                    "hang.invalid",
                                    443,
                                    sem,
                                    move |_host, port| {
                                        let _ = entered_tx.send(());
                                        let (lock, cvar) = &*gate;
                                        let mut blocked =
                                            lock.lock().unwrap_or_else(|e| e.into_inner());
                                        while *blocked {
                                            blocked = cvar
                                                .wait(blocked)
                                                .unwrap_or_else(|e| e.into_inner());
                                        }
                                        Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))])
                                    },
                                )
                                .await
                            }));
                        }
                        tokio::time::timeout(Duration::from_secs(2), async {
                            for _ in 0..super::MAX_CONCURRENT_DNS_RESOLVERS {
                                entered_rx.recv().await.unwrap();
                            }
                        })
                        .await
                        .expect("all 4 blocking resolves must start");
                        let aborted = waiters.pop().unwrap();
                        aborted.abort();
                        let join_err = aborted
                            .await
                            .expect_err("aborted DNS resolver task must finish with JoinError");
                        assert!(join_err.is_cancelled());
                        assert_eq!(semaphore.available_permits(), 0);

                        // Hostname lookup fails immediately with WouldBlock without spawning or waiting.
                        let started = std::time::Instant::now();
                        let err = super::resolve_socket_addrs_with_semaphore_and_resolver(
                            "fast.invalid",
                            443,
                            Arc::clone(&semaphore),
                            |_host, port| {
                                Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))])
                            },
                        )
                        .await
                        .unwrap_err();
                        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
                        assert!(started.elapsed() < std::time::Duration::from_millis(50));

                        // IP literals bypass DNS and still succeed without consuming a permit.
                        let literal = super::resolve_socket_addrs_with_semaphore_and_resolver(
                            "127.0.0.1",
                            443,
                            Arc::clone(&semaphore),
                            |_host, _port| panic!("IP literal must bypass resolver"),
                        )
                        .await
                        .unwrap();
                        assert_eq!(literal.len(), 1);
                        assert_eq!(literal[0].port(), 443);

                        // Releasing the blocking resolves restores hostname resolution via injected resolver.
                        {
                            let (lock, cvar) = &*gate;
                            *lock.lock().unwrap() = false;
                            cvar.notify_all();
                        }
                        for waiter in waiters {
                            let _ = waiter.await;
                        }
                        tokio::time::timeout(Duration::from_secs(2), async {
                            while semaphore.available_permits()
                                != super::MAX_CONCURRENT_DNS_RESOLVERS
                            {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                        })
                        .await
                        .expect("all 4 DNS permits must be released after unblocking resolvers");
                        assert_eq!(
                            semaphore.available_permits(),
                            super::MAX_CONCURRENT_DNS_RESOLVERS
                        );
                        let resolved = super::resolve_socket_addrs_with_semaphore_and_resolver(
                            "fast.invalid",
                            443,
                            semaphore,
                            |_host, port| {
                                Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))])
                            },
                        )
                        .await
                        .unwrap();
                        assert_eq!(
                            resolved,
                            vec![std::net::SocketAddr::from(([127, 0, 0, 1], 443))]
                        );
                    });
                }));
                let _ = done_tx.send(outcome);
            })
            .expect("spawn DNS cap test thread");
        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                let _ = handle.join();
            }
            Ok(Err(payload)) => {
                let _ = handle.join();
                std::panic::resume_unwind(payload);
            }
            Err(err) => {
                drop(handle);
                panic!("dns_resolver_fails_fast_when_permits_saturated timed out: {err}");
            }
        }
    }

    #[tokio::test]
    async fn ws_mode_b_protocol_header_and_relay_downgrade_match_pr1367() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let kp = crate::device_auth::Ed25519Keypair::generate().unwrap();
        let pub_b64u = kp.public_key_b64u();
        let dev = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let bearer = "devsec_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        // 1) Relay WS URL (/v1/<edge-host>/ws/<id>): challenge hits /v1/auth/<edge-host>/challenge,
        //    Mode B protocol header has herdr-sig.v1.<chl>.<sig> (no devsec_ / herdr-auth.),
        //    and signature verifies against signing_host == edge-host.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut buf = BufReader::new(reader);
            let mut req_line = String::new();
            buf.read_line(&mut req_line).await.unwrap();
            assert!(
                req_line.starts_with("POST /v1/auth/herdr-edge.acct.workers.dev/challenge "),
                "unexpected challenge path: {req_line}"
            );
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                buf.read_line(&mut line).await.unwrap();
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                use tokio::io::AsyncReadExt;
                buf.read_exact(&mut body).await.unwrap();
            }
            let req_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(req_json["purpose"], "ws_link");
            assert_eq!(req_json["workstation_id"], dev);
            let resp_body = format!(
                r#"{{"ok":true,"challenge_id":"chl_00112233445566778899aabbccddeeff","nonce":"ws-nonce","workstation_id":"{dev}","host":"herdr-edge.acct.workers.dev","purpose":"ws_link"}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            writer.write_all(resp.as_bytes()).await.unwrap();
        });

        let ed_auth = crate::device_auth::DeviceAuthMaterial::Ed25519(kp.clone());
        let header = super::resolve_ws_auth_protocol_header(
            &format!("ws://127.0.0.1:{port}/v1/herdr-edge.acct.workers.dev/ws/{dev}"),
            "herdr-link.v1",
            &ed_auth,
            Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
        let header_str = header.to_str().unwrap();
        assert!(!header_str.contains("devsec_"));
        assert!(!header_str.contains("herdr-auth."));
        let token = header_str
            .strip_prefix("herdr-link.v1, herdr-sig.v1.chl_00112233445566778899aabbccddeeff.")
            .expect("expected Mode B herdr-sig.v1.<chl>.<sig> subprotocol");
        let signing_input = crate::device_auth::build_device_auth_signing_input(
            crate::device_auth::ChallengePurpose::WsLink,
            "herdr-edge.acct.workers.dev",
            "GET",
            &format!("/ws/{dev}"),
            dev,
            "chl_00112233445566778899aabbccddeeff",
            "ws-nonce",
            crate::device_auth::EMPTY_BODY_SHA256,
        );
        crate::device_auth::verify_ed25519_strict(&pub_b64u, token, &signing_input)
            .expect("Mode B WS signature must verify strictly");
        srv.await.unwrap();

        // 2) Dual-mode BearerAndEd25519 downgrades to herdr-auth.<hex> when challenge returns 404.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let srv2 = tokio::spawn(async move {
            let (stream, _) = listener2.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut buf = BufReader::new(reader);
            loop {
                let mut line = String::new();
                buf.read_line(&mut line).await.unwrap();
                if line.trim_end_matches(['\r', '\n']).is_empty() {
                    break;
                }
            }
            let resp_body = r#"{"ok":false,"error":"not_found"}"#;
            let resp = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            writer.write_all(resp.as_bytes()).await.unwrap();
        });
        let dual_auth = crate::device_auth::DeviceAuthMaterial::BearerAndEd25519 {
            bearer: bearer.to_owned(),
            ed25519: kp,
        };
        let downgraded = super::resolve_ws_auth_protocol_header(
            &format!("ws://127.0.0.1:{port2}/ws/{dev}"),
            "herdr-link.v1",
            &dual_auth,
            Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
        assert!(
            downgraded
                .to_str()
                .unwrap()
                .starts_with("herdr-link.v1, herdr-auth."),
            "expected legacy herdr-auth.<hex> fallback on 404, got: {:?}",
            downgraded
        );
        srv2.await.unwrap();
    }
}
