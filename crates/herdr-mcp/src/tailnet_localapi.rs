//! Tailscale LocalAPI client, address invariants, and WhoIs admission (1.5 P1).
//!
//! Security and platform invariants:
//! - Never spawns the `tailscale` CLI on startup, polling, or request paths.
//! - Talks directly to `tailscaled` LocalAPI over Unix domain sockets (Linux,
//!   macOS Homebrew) or loopback HTTP with `ipnport` + `sameuserproof-<port>`
//!   (macOS Standalone / Mac App Store). Windows fails closed (decision 4).
//! - Never logs, prints, or embeds `sameuserproof` content in error strings or
//!   `Debug` output.
//! - P1 binds only Tailscale CGNAT IPv4 (`100.64.0.0/10`, DG-4) and admits only
//!   same-user personal tailnet nodes without `Sharer` or `tag:*` (DG-2 option A).

// `sameuserproof` proof material is only read by the macOS loopback transport.
#[cfg(any(target_os = "macos", all(unix, test)))]
use base64::Engine as _;
#[cfg(any(target_os = "macos", all(unix, test)))]
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
#[cfg(unix)]
use http_body_util::{BodyExt, Empty};
#[cfg(unix)]
use hyper::Request;
#[cfg(unix)]
use hyper::body::Bytes;
#[cfg(unix)]
use hyper::client::conn::http1;
#[cfg(unix)]
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(any(target_os = "macos", all(unix, test)))]
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

pub const LOCALAPI_STATUS_TIMEOUT: Duration = Duration::from_secs(2);
pub const LOCALAPI_WHOIS_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(unix)]
const MAX_LOCALAPI_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound for a macOS `sameuserproof-<port>` file (only that path reads one).
#[cfg(any(target_os = "macos", all(unix, test)))]
const MAX_PROOF_FILE_BYTES: usize = 1024;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const ENV_LOCALAPI_SOCKET: &str = "HERDR_TAILSCALE_LOCALAPI_SOCKET";
/// macOS-only override (`http://127.0.0.1:<port>`); Unix-socket platforms never read it.
#[cfg(target_os = "macos")]
pub const ENV_LOCALAPI_URL: &str = "HERDR_TAILSCALE_LOCALAPI_URL";

/// Tailscale CGNAT IPv4 range `100.64.0.0/10` (`octets[0] == 100 && (octets[1] & 0xc0) == 64`).
pub const fn is_tailnet_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (b & 0xc0) == 64
}

/// Strict decimal IPv4 parser for Tailscale `100.64.0.0/10` addresses.
/// Rejects leading zeros, IPv6, wildcards (`0.0.0.0`, `::`), loopback,
/// RFC1918 LAN addresses, and public IPs. Matches Edge `isTailnetIpv4`.
pub fn parse_tailnet_ipv4(raw: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut octets = [0u8; 4];
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if part.len() > 1 && part.starts_with('0') {
            return None;
        }
        octets[idx] = part.parse::<u8>().ok()?;
    }
    let ip = Ipv4Addr::from(octets);
    is_tailnet_ipv4(ip).then_some(ip)
}

/// Returns the peer's IPv4 address when it belongs to `100.64.0.0/10`.
/// Rejects IPv6, loopback, wildcard, LAN, and public peers.
pub fn tailnet_peer_ipv4(ip: IpAddr) -> Option<Ipv4Addr> {
    match ip.to_canonical() {
        IpAddr::V4(v4) if is_tailnet_ipv4(v4) => Some(v4),
        _ => None,
    }
}

/// Returns whether this OS platform supports tailscaled LocalAPI WhoIs in P1.
pub const fn is_whois_platform_supported() -> bool {
    cfg!(any(target_os = "linux", target_os = "macos"))
}

pub fn is_valid_tailnet_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailnetStatus {
    pub backend_state: String,
    pub self_node_stable_id: String,
    pub self_user_id: String,
    pub tailscale_ipv4s: Vec<Ipv4Addr>,
}

impl TailnetStatus {
    pub fn is_running(&self) -> bool {
        self.backend_state == "Running"
            && is_valid_tailnet_identifier(&self.self_node_stable_id)
            && is_valid_tailnet_identifier(&self.self_user_id)
    }

    /// Select the single IPv4 address to bind (DG-4: IPv4 `100.64.0.0/10` only).
    /// When `preferred` is set from config, it must be present on the running node.
    pub fn select_bind_ipv4(&self, preferred: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
        if !self.is_running() {
            return None;
        }
        match preferred {
            Some(wanted) => self
                .tailscale_ipv4s
                .iter()
                .copied()
                .find(|&ip| ip == wanted && is_tailnet_ipv4(ip)),
            None => self
                .tailscale_ipv4s
                .iter()
                .copied()
                .find(|&ip| is_tailnet_ipv4(ip)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailnetWhoIs {
    pub node_stable_id: String,
    pub node_key: String,
    pub addresses: Vec<IpAddr>,
    pub user_id: String,
    pub tags: Vec<String>,
    pub expired: bool,
    pub has_sharer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhoIsAdmissionError {
    Expired,
    PeerAddressNotOwned,
    SharedNodeForbidden,
    TaggedNodeForbidden,
    UserMismatch,
    InvalidIdentity,
}

impl TailnetWhoIs {
    /// Enforce DG-2 option A + §2.1 step [2]: peer IP belongs to this node,
    /// node is not expired, no external Sharer, no `tag:*` ACL tags, and
    /// `UserProfile.ID == self_user_id`.
    pub fn validate_peer_admission(
        &self,
        peer_ip: Ipv4Addr,
        self_user_id: &str,
    ) -> Result<(), WhoIsAdmissionError> {
        if !is_valid_tailnet_identifier(&self.node_stable_id)
            || !is_valid_tailnet_identifier(&self.user_id)
            || !is_valid_tailnet_identifier(self_user_id)
        {
            return Err(WhoIsAdmissionError::InvalidIdentity);
        }
        if self.expired {
            return Err(WhoIsAdmissionError::Expired);
        }
        if self.has_sharer {
            return Err(WhoIsAdmissionError::SharedNodeForbidden);
        }
        if !self.tags.is_empty() {
            return Err(WhoIsAdmissionError::TaggedNodeForbidden);
        }
        if !self
            .addresses
            .iter()
            .any(|addr| addr.to_canonical() == IpAddr::V4(peer_ip))
        {
            return Err(WhoIsAdmissionError::PeerAddressNotOwned);
        }
        if self.user_id != self_user_id {
            return Err(WhoIsAdmissionError::UserMismatch);
        }
        Ok(())
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalApiError {
    UnsupportedPlatform(&'static str),
    Unavailable(String),
    Timeout,
    HttpStatus(u16),
    Malformed(String),
}

impl std::fmt::Display for LocalApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedPlatform(code) => write!(f, "unsupported platform ({code})"),
            Self::Unavailable(msg) => write!(f, "tailscale localapi unavailable: {msg}"),
            Self::Timeout => write!(f, "tailscale localapi request timed out"),
            Self::HttpStatus(code) => write!(f, "tailscale localapi returned HTTP {code}"),
            Self::Malformed(msg) => write!(f, "tailscale localapi malformed response: {msg}"),
        }
    }
}

pub type LocalApiFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, LocalApiError>> + Send + 'a>>;

pub trait TailscaleLocalApi: Send + Sync {
    fn status(&self) -> LocalApiFuture<'_, TailnetStatus>;
    fn whois(&self, peer_addr: SocketAddr) -> LocalApiFuture<'_, TailnetWhoIs>;
}

/// Redacted local proof wrapper so proof material can never leak into `Debug`.
#[cfg(any(target_os = "macos", all(unix, test)))]
#[derive(Clone, Eq, PartialEq)]
struct RedactedProof(String);

#[cfg(any(target_os = "macos", all(unix, test)))]
impl std::fmt::Debug for RedactedProof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED_LOCALAPI_PROOF]")
    }
}

/// Transport handle for the Tailscale LocalAPI. Non-Unix targets have no
/// LocalAPI transport in P1 (decision 4: Windows fails closed), so the type is
/// present but carries no variant there.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum LocalApiTransport {
    UnixSocket(PathBuf),
    /// macOS Standalone / Mac App Store `ipnport` + `sameuserproof` transport.
    #[cfg(any(target_os = "macos", test))]
    LoopbackHttp {
        port: u16,
        proof: Option<RedactedProof>,
    },
}

#[cfg(not(unix))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalApiTransport;

/// Production Tailscale LocalAPI client (Linux UDS + macOS UDS / `ipnport` +
/// `sameuserproof`). Re-discovers transport on connection failure so macOS
/// `Tailscale.app` restarts that rotate `ipnport` recover cleanly (§1.3).
pub struct SystemTailscaleLocalApi {
    cached: Mutex<Option<LocalApiTransport>>,
    override_transport: Option<LocalApiTransport>,
}

impl Default for SystemTailscaleLocalApi {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemTailscaleLocalApi {
    pub fn new() -> Self {
        Self {
            cached: Mutex::new(None),
            override_transport: None,
        }
    }

    #[cfg(test)]
    #[cfg(unix)]
    pub fn from_unix_socket(path: PathBuf) -> Self {
        Self {
            cached: Mutex::new(None),
            override_transport: Some(LocalApiTransport::UnixSocket(path)),
        }
    }

    #[cfg(all(test, unix))]
    pub fn from_loopback_port(port: u16, proof: Option<String>) -> Self {
        Self {
            cached: Mutex::new(None),
            override_transport: Some(LocalApiTransport::LoopbackHttp {
                port,
                proof: proof.map(RedactedProof),
            }),
        }
    }

    fn resolve_transport(
        &self,
        force_rediscover: bool,
    ) -> Result<LocalApiTransport, LocalApiError> {
        if let Some(ref fixed) = self.override_transport {
            return Ok(fixed.clone());
        }
        if !is_whois_platform_supported() {
            return Err(LocalApiError::UnsupportedPlatform(
                "tailnet_whois_platform_unsupported",
            ));
        }
        if !force_rediscover
            && let Ok(guard) = self.cached.lock()
            && let Some(ref transport) = *guard
        {
            return Ok(transport.clone());
        }
        let discovered = discover_localapi_transport()?;
        if let Ok(mut guard) = self.cached.lock() {
            *guard = Some(discovered.clone());
        }
        Ok(discovered)
    }

    fn clear_cached_transport(&self) {
        if let Ok(mut guard) = self.cached.lock() {
            *guard = None;
        }
    }

    async fn get_json(
        &self,
        path_and_query: &str,
        timeout: Duration,
    ) -> Result<Value, LocalApiError> {
        let transport = self.resolve_transport(false)?;
        let first = send_localapi_get(&transport, path_and_query, timeout).await;
        match first {
            Ok(value) => Ok(value),
            Err(LocalApiError::Unavailable(_)) if self.override_transport.is_none() => {
                // Re-discover once in case macOS Tailscale.app rotated ipnport/proof.
                self.clear_cached_transport();
                let refreshed = self.resolve_transport(true)?;
                send_localapi_get(&refreshed, path_and_query, timeout).await
            }
            Err(error) => Err(error),
        }
    }
}

impl TailscaleLocalApi for SystemTailscaleLocalApi {
    fn status(&self) -> LocalApiFuture<'_, TailnetStatus> {
        Box::pin(async move {
            let body = self
                .get_json("/localapi/v0/status", LOCALAPI_STATUS_TIMEOUT)
                .await?;
            parse_status_json(&body)
        })
    }

    fn whois(&self, peer_addr: SocketAddr) -> LocalApiFuture<'_, TailnetWhoIs> {
        Box::pin(async move {
            let path = format!("/localapi/v0/whois?addr={peer_addr}");
            let body = self.get_json(&path, LOCALAPI_WHOIS_TIMEOUT).await?;
            parse_whois_json(&body)
        })
    }
}

fn discover_localapi_transport() -> Result<LocalApiTransport, LocalApiError> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(raw) = std::env::var(ENV_LOCALAPI_SOCKET) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Ok(LocalApiTransport::UnixSocket(PathBuf::from(trimmed)));
            }
        }
        for candidate in [
            "/var/run/tailscale/tailscaled.sock",
            "/run/tailscale/tailscaled.sock",
        ] {
            let path = PathBuf::from(candidate);
            if path.exists() {
                return Ok(LocalApiTransport::UnixSocket(path));
            }
        }
        Err(LocalApiError::Unavailable(
            "tailscaled unix socket not found".to_owned(),
        ))
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(raw) = std::env::var(ENV_LOCALAPI_SOCKET) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Ok(LocalApiTransport::UnixSocket(PathBuf::from(trimmed)));
            }
        }
        if let Ok(raw) = std::env::var(ENV_LOCALAPI_URL) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let port = parse_loopback_override_url(trimmed)?;
                return Ok(LocalApiTransport::LoopbackHttp { port, proof: None });
            }
        }
        let homebrew_sock = PathBuf::from("/var/run/tailscale/tailscaled.sock");
        if homebrew_sock.exists() {
            return Ok(LocalApiTransport::UnixSocket(homebrew_sock));
        }
        if let Ok(transport) = discover_macos_ipnport_dir(Path::new("/Library/Tailscale")) {
            return Ok(transport);
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            let group_dir = home.join("Library/Group Containers/io.tailscale.ipn.macos");
            if let Ok(transport) = discover_macos_ipnport_dir(&group_dir) {
                return Ok(transport);
            }
        }
        Err(LocalApiError::Unavailable(
            "no reachable macOS Tailscale LocalAPI socket or ipnport/sameuserproof found"
                .to_owned(),
        ))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(LocalApiError::UnsupportedPlatform(
            "tailnet_whois_platform_unsupported",
        ))
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_loopback_override_url(raw: &str) -> Result<u16, LocalApiError> {
    let parsed = url::Url::parse(raw)
        .map_err(|_| LocalApiError::Unavailable("invalid localapi override URL".to_owned()))?;
    if parsed.scheme() != "http" {
        return Err(LocalApiError::Unavailable(
            "localapi override URL must use http://127.0.0.1:<port>".to_owned(),
        ));
    }
    if parsed.host_str() != Some("127.0.0.1") {
        return Err(LocalApiError::Unavailable(
            "localapi override URL host must be 127.0.0.1".to_owned(),
        ));
    }
    let Some(port) = parsed.port().filter(|&p| p > 0) else {
        return Err(LocalApiError::Unavailable(
            "localapi override URL must include a non-zero port".to_owned(),
        ));
    };
    Ok(port)
}

/// Discover macOS Tailscale LocalAPI loopback port & `sameuserproof-<port>` from
/// a directory such as `/Library/Tailscale` (Standalone) or the Mac App Store
/// group container directory.
///
/// Security invariants (§1.2):
/// - `ipnport` symlink target (or regular file fallback) must parse as a non-zero u16 port.
/// - `sameuserproof-<port>` must be a regular file (never a symlink) and must NOT
///   be world-writable (`mode & 0o002 == 0`).
/// - Proof bytes are never logged or returned in error text.
#[cfg(any(target_os = "macos", all(unix, test)))]
fn discover_macos_ipnport_dir(dir: &Path) -> Result<LocalApiTransport, LocalApiError> {
    let ipnport_path = dir.join("ipnport");
    let raw_port = match std::fs::read_link(&ipnport_path) {
        Ok(target) => target.to_string_lossy().trim().to_owned(),
        Err(_) => std::fs::read_to_string(&ipnport_path)
            .map_err(|_| {
                LocalApiError::Unavailable(format!("cannot read ipnport in {}", dir.display()))
            })?
            .trim()
            .to_owned(),
    };
    let port: u16 =
        raw_port.parse().ok().filter(|&p| p > 0).ok_or_else(|| {
            LocalApiError::Unavailable("invalid tailscale ipnport value".to_owned())
        })?;

    let proof_path = dir.join(format!("sameuserproof-{port}"));
    let metadata = std::fs::symlink_metadata(&proof_path).map_err(|_| {
        LocalApiError::Unavailable(format!(
            "cannot stat tailscale sameuserproof-{port} in {}",
            dir.display()
        ))
    })?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
        return Err(LocalApiError::Unavailable(
            "tailscale sameuserproof must be a regular non-symlink file".to_owned(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = metadata.permissions().mode();
        if mode & 0o002 != 0 {
            return Err(LocalApiError::Unavailable(
                "refusing world-writable tailscale sameuserproof file".to_owned(),
            ));
        }
    }
    if metadata.len() as usize > MAX_PROOF_FILE_BYTES {
        return Err(LocalApiError::Unavailable(
            "tailscale sameuserproof file exceeds maximum expected size".to_owned(),
        ));
    }
    let proof_raw = std::fs::read_to_string(&proof_path).map_err(|_| {
        LocalApiError::Unavailable(
            "cannot read tailscale sameuserproof file (insufficient permissions or missing)"
                .to_owned(),
        )
    })?;
    let proof = proof_raw.trim().to_owned();
    if proof.is_empty() || proof.chars().any(char::is_control) {
        return Err(LocalApiError::Unavailable(
            "tailscale sameuserproof file is empty or contains invalid characters".to_owned(),
        ));
    }
    Ok(LocalApiTransport::LoopbackHttp {
        port,
        proof: Some(RedactedProof(proof)),
    })
}

/// Attaches the `Basic :<sameuserproof>` header for the macOS loopback
/// transport. Proof bytes are only encoded into the request header and are
/// never logged or embedded in error text.
#[cfg(any(target_os = "macos", all(unix, test)))]
fn with_loopback_authorization(
    builder: hyper::http::request::Builder,
    transport: &LocalApiTransport,
) -> hyper::http::request::Builder {
    if let LocalApiTransport::LoopbackHttp {
        proof: Some(proof), ..
    } = transport
    {
        let encoded = BASE64_STANDARD.encode(format!(":{}", proof.0));
        return builder.header("authorization", format!("Basic {encoded}"));
    }
    builder
}

#[cfg(unix)]
async fn send_localapi_get(
    transport: &LocalApiTransport,
    path_and_query: &str,
    timeout: Duration,
) -> Result<Value, LocalApiError> {
    tokio::time::timeout(timeout, async move {
        let req_builder = Request::builder()
            .method("GET")
            .uri(path_and_query)
            .header("host", "local-tailscaled.sock")
            .header("sec-tailscale", "localapi")
            .header("connection", "close");
        #[cfg(any(target_os = "macos", test))]
        let req_builder = with_loopback_authorization(req_builder, transport);
        let req = req_builder
            .body(Empty::<Bytes>::new())
            .map_err(|_| LocalApiError::Malformed("failed to build localapi request".to_owned()))?;

        let response = match transport {
            #[cfg(unix)]
            LocalApiTransport::UnixSocket(path) => {
                let stream = tokio::net::UnixStream::connect(path).await.map_err(|err| {
                    LocalApiError::Unavailable(format!("uds connect failed: {err}"))
                })?;
                let (mut sender, conn) =
                    http1::handshake(TokioIo::new(stream))
                        .await
                        .map_err(|err| {
                            LocalApiError::Unavailable(format!("uds http1 handshake failed: {err}"))
                        })?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                sender.send_request(req).await.map_err(|err| {
                    LocalApiError::Unavailable(format!("uds http1 request failed: {err}"))
                })?
            }
            #[cfg(any(target_os = "macos", test))]
            LocalApiTransport::LoopbackHttp { port, .. } => {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), *port);
                let stream = tokio::net::TcpStream::connect(addr).await.map_err(|err| {
                    LocalApiError::Unavailable(format!("loopback connect failed: {err}"))
                })?;
                let (mut sender, conn) =
                    http1::handshake(TokioIo::new(stream))
                        .await
                        .map_err(|err| {
                            LocalApiError::Unavailable(format!(
                                "loopback http1 handshake failed: {err}"
                            ))
                        })?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                sender.send_request(req).await.map_err(|err| {
                    LocalApiError::Unavailable(format!("loopback http1 request failed: {err}"))
                })?
            }
        };

        let status = response.status().as_u16();
        if status != 200 {
            return Err(LocalApiError::HttpStatus(status));
        }

        let mut body = response.into_body();
        let mut buf = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame
                .map_err(|err| LocalApiError::Malformed(format!("body read failed: {err}")))?;
            if let Some(chunk) = frame.data_ref() {
                if buf.len().saturating_add(chunk.len()) > MAX_LOCALAPI_RESPONSE_BYTES {
                    return Err(LocalApiError::Malformed(
                        "localapi response exceeded maximum size".to_owned(),
                    ));
                }
                buf.extend_from_slice(chunk);
            }
        }
        serde_json::from_slice::<Value>(&buf)
            .map_err(|err| LocalApiError::Malformed(format!("invalid JSON: {err}")))
    })
    .await
    .map_err(|_| LocalApiError::Timeout)?
}

/// Non-Unix targets have no Tailscale LocalAPI transport in P1 (decision 4:
/// Windows fails closed). Kept as a separate fallback so the Unix transport
/// code above exists only where it can actually be used.
#[cfg(not(unix))]
async fn send_localapi_get(
    _transport: &LocalApiTransport,
    _path_and_query: &str,
    _timeout: Duration,
) -> Result<Value, LocalApiError> {
    Err(LocalApiError::UnsupportedPlatform(
        "tailnet_whois_platform_unsupported",
    ))
}

fn parse_json_id_field(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Number(num)) => {
            if let Some(u) = num.as_u64()
                && u > 0
            {
                return Some(u.to_string());
            }
            None
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (trimmed != "0" && is_valid_tailnet_identifier(trimmed)).then(|| trimmed.to_owned())
        }
        _ => None,
    }
}

/// Parse Tailscale `/localapi/v0/status` JSON payload.
pub fn parse_status_json(value: &Value) -> Result<TailnetStatus, LocalApiError> {
    let backend_state = value
        .get("BackendState")
        .and_then(Value::as_str)
        .ok_or_else(|| LocalApiError::Malformed("missing BackendState".to_owned()))?
        .to_owned();
    let self_obj = value.get("Self").and_then(Value::as_object);
    let self_node_stable_id = self_obj
        .and_then(|s| s.get("ID"))
        .and_then(Value::as_str)
        .filter(|s| is_valid_tailnet_identifier(s))
        .unwrap_or_default()
        .to_owned();
    let self_user_id =
        parse_json_id_field(self_obj.and_then(|s| s.get("UserID"))).unwrap_or_default();

    let mut tailscale_ipv4s = Vec::new();
    if let Some(ips) = self_obj
        .and_then(|s| s.get("TailscaleIPs"))
        .and_then(Value::as_array)
    {
        for raw in ips {
            if let Some(s) = raw.as_str()
                && let Some(v4) = parse_tailnet_ipv4(s)
            {
                tailscale_ipv4s.push(v4);
            }
        }
    }

    Ok(TailnetStatus {
        backend_state,
        self_node_stable_id,
        self_user_id,
        tailscale_ipv4s,
    })
}

fn parse_node_address_entry(raw: &str) -> Option<IpAddr> {
    if let Some((ip_part, prefix_part)) = raw.split_once('/') {
        let ip = ip_part.parse::<IpAddr>().ok()?;
        let prefix: u8 = prefix_part.parse().ok()?;
        match ip {
            IpAddr::V4(v4) if prefix == 32 && is_tailnet_ipv4(v4) => Some(IpAddr::V4(v4)),
            IpAddr::V6(v6) if prefix == 128 => Some(IpAddr::V6(v6)),
            _ => None,
        }
    } else {
        match raw.parse::<IpAddr>().ok()? {
            IpAddr::V4(v4) if is_tailnet_ipv4(v4) => Some(IpAddr::V4(v4)),
            IpAddr::V6(v6) => Some(IpAddr::V6(v6)),
            _ => None,
        }
    }
}

/// Parse Tailscale `/localapi/v0/whois` JSON payload.
pub fn parse_whois_json(value: &Value) -> Result<TailnetWhoIs, LocalApiError> {
    let node = value
        .get("Node")
        .and_then(Value::as_object)
        .ok_or_else(|| LocalApiError::Malformed("missing Node in WhoIs response".to_owned()))?;
    let user_profile = value
        .get("UserProfile")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            LocalApiError::Malformed("missing UserProfile in WhoIs response".to_owned())
        })?;

    let node_stable_id = node
        .get("StableID")
        .and_then(Value::as_str)
        .filter(|s| is_valid_tailnet_identifier(s))
        .ok_or_else(|| LocalApiError::Malformed("missing or invalid Node.StableID".to_owned()))?
        .to_owned();
    let node_key = node
        .get("Key")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let user_id = parse_json_id_field(user_profile.get("ID"))
        .ok_or_else(|| LocalApiError::Malformed("missing or invalid UserProfile.ID".to_owned()))?;
    if let Some(node_user) = parse_json_id_field(node.get("User"))
        && node_user != user_id
    {
        return Err(LocalApiError::Malformed(
            "Node.User disagrees with UserProfile.ID".to_owned(),
        ));
    }

    let mut addresses = Vec::new();
    let raw_addrs = node
        .get("Addresses")
        .and_then(Value::as_array)
        .ok_or_else(|| LocalApiError::Malformed("missing Node.Addresses".to_owned()))?;
    for entry in raw_addrs {
        if let Some(s) = entry.as_str()
            && let Some(ip) = parse_node_address_entry(s)
        {
            addresses.push(ip);
        }
    }

    let tags = match node.get("Tags") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(_) => {
            return Err(LocalApiError::Malformed(
                "invalid Node.Tags field".to_owned(),
            ));
        }
    };

    let expired = match node.get("Expired") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(LocalApiError::Malformed(
                "invalid Node.Expired field".to_owned(),
            ));
        }
    };

    let has_sharer = match node.get("Sharer") {
        None | Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_u64() != Some(0),
        Some(Value::String(s)) => {
            let t = s.trim();
            !t.is_empty() && t != "0"
        }
        Some(_) => true,
    };

    Ok(TailnetWhoIs {
        node_stable_id,
        node_key,
        addresses,
        user_id,
        tags,
        expired,
        has_sharer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailnet_ipv4_range_and_rejection_boundaries() {
        assert_eq!(
            parse_tailnet_ipv4("100.64.0.1"),
            Some(Ipv4Addr::new(100, 64, 0, 1))
        );
        assert_eq!(
            parse_tailnet_ipv4("100.127.255.254"),
            Some(Ipv4Addr::new(100, 127, 255, 254))
        );
        for invalid in [
            "0.0.0.0",
            "::",
            "127.0.0.1",
            "::1",
            "100.63.255.255",
            "100.128.0.0",
            "192.168.1.10",
            "10.0.0.1",
            "8.8.8.8",
            "100.064.0.1",
            "fd7a:115c:a1e0::1",
            "",
        ] {
            assert_eq!(
                parse_tailnet_ipv4(invalid),
                None,
                "must reject non-tailnet IP {invalid:?}"
            );
        }
    }

    #[test]
    fn localapi_override_url_accepts_only_loopback_http_with_port() {
        assert_eq!(
            parse_loopback_override_url("http://127.0.0.1:41112"),
            Ok(41112)
        );
        for (raw, expected_fragment) in [
            ("https://127.0.0.1:41112", "must use http"),
            ("http://localhost:41112", "host must be 127.0.0.1"),
            ("http://100.64.0.1:41112", "host must be 127.0.0.1"),
            ("http://127.0.0.1:0", "non-zero port"),
            ("http://127.0.0.1", "non-zero port"),
            ("not-a-url", "invalid localapi override URL"),
        ] {
            let err = parse_loopback_override_url(raw)
                .expect_err(&format!("must reject localapi override {raw:?}"));
            assert!(
                err.to_string().contains(expected_fragment),
                "unexpected rejection message for {raw:?}: {err}"
            );
        }
    }

    #[test]
    fn whois_admission_enforces_dg2_same_user_personal_nodes_only() {
        let peer_ip = Ipv4Addr::new(100, 64, 2, 10);
        let base = TailnetWhoIs {
            node_stable_id: "nPEER01CNTRL".to_owned(),
            node_key: "nodekey:abc".to_owned(),
            addresses: vec![IpAddr::V4(peer_ip)],
            user_id: "424242".to_owned(),
            tags: vec![],
            expired: false,
            has_sharer: false,
        };
        assert!(base.validate_peer_admission(peer_ip, "424242").is_ok());

        let mut tagged = base.clone();
        tagged.tags = vec!["tag:server".to_owned()];
        assert_eq!(
            tagged.validate_peer_admission(peer_ip, "424242"),
            Err(WhoIsAdmissionError::TaggedNodeForbidden)
        );

        let mut shared = base.clone();
        shared.has_sharer = true;
        assert_eq!(
            shared.validate_peer_admission(peer_ip, "424242"),
            Err(WhoIsAdmissionError::SharedNodeForbidden)
        );

        let mut expired = base.clone();
        expired.expired = true;
        assert_eq!(
            expired.validate_peer_admission(peer_ip, "424242"),
            Err(WhoIsAdmissionError::Expired)
        );

        assert_eq!(
            base.validate_peer_admission(peer_ip, "999999"),
            Err(WhoIsAdmissionError::UserMismatch)
        );
        assert_eq!(
            base.validate_peer_admission(Ipv4Addr::new(100, 64, 2, 11), "424242"),
            Err(WhoIsAdmissionError::PeerAddressNotOwned)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn localapi_client_speaks_real_uds_and_macos_ipnport_sameuserproof() {
        use axum::extract::Query;
        use axum::http::HeaderMap;
        use axum::{Json, Router, routing::get};
        use serde_json::json;
        use std::collections::HashMap;
        use std::os::unix::fs::PermissionsExt as _;

        // 1) Real loopback HTTP server verifying Basic :<proof> + Sec-Tailscale: localapi
        //    and macOS ipnport / sameuserproof-<port> discovery + world-writable rejection.
        let proof_secret = "proof-secret-value-never-logged";
        let expected_auth = format!(
            "Basic {}",
            BASE64_STANDARD.encode(format!(":{proof_secret}"))
        );
        let expected_auth_clone = expected_auth.clone();
        let app = Router::new()
            .route(
                "/localapi/v0/status",
                get(move |headers: HeaderMap| {
                    let expected = expected_auth_clone.clone();
                    async move {
                        assert_eq!(
                            headers.get("sec-tailscale").and_then(|v| v.to_str().ok()),
                            Some("localapi")
                        );
                        if let Some(auth) = headers.get("authorization") {
                            assert_eq!(auth.to_str().ok(), Some(expected.as_str()));
                        }
                        Json(json!({
                            "BackendState": "Running",
                            "Self": {
                                "ID": "nSELF01CNTRL",
                                "UserID": 123456789u64,
                                "TailscaleIPs": ["fd7a:115c:a1e0::1", "100.64.9.2"]
                            }
                        }))
                    }
                }),
            )
            .route(
                "/localapi/v0/whois",
                get(move |Query(q): Query<HashMap<String, String>>| async move {
                    let addr = q.get("addr").cloned().unwrap_or_default();
                    let ip = addr.split(':').next().unwrap_or_default();
                    Json(json!({
                        "Node": {
                            "StableID": "nCALLER01CNTRL",
                            "Key": "nodekey:1234",
                            "Addresses": [format!("{ip}/32"), "fd7a:115c:a1e0::2/128"],
                            "User": 123456789u64,
                            "Sharer": 0,
                            "Tags": [],
                            "Expired": false
                        },
                        "UserProfile": {
                            "ID": 123456789u64
                        }
                    }))
                }),
            );

        let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = tcp_listener.local_addr().unwrap().port();
        let tcp_task = tokio::spawn(async move {
            let _ = axum::serve(tcp_listener, app.clone()).await;
        });

        let dir = std::env::temp_dir().join(format!(
            "herdr-tailscale-ipnport-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(port.to_string(), dir.join("ipnport")).unwrap();
        let proof_path = dir.join(format!("sameuserproof-{port}"));
        std::fs::write(&proof_path, format!("{proof_secret}\n")).unwrap();
        std::fs::set_permissions(&proof_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let discovered = discover_macos_ipnport_dir(&dir).unwrap();
        // Proof must never leak into Debug output.
        assert!(!format!("{discovered:?}").contains(proof_secret));

        let LocalApiTransport::LoopbackHttp {
            port: discovered_port,
            proof,
        } = discovered
        else {
            panic!("expected loopback http transport");
        };
        assert_eq!(discovered_port, port);
        let client =
            SystemTailscaleLocalApi::from_loopback_port(discovered_port, proof.map(|p| p.0));
        let status = client.status().await.unwrap();
        assert_eq!(status.backend_state, "Running");
        assert_eq!(status.self_node_stable_id, "nSELF01CNTRL");
        assert_eq!(status.self_user_id, "123456789");
        // DG-4: IPv6 ignored, only IPv4 100.64.0.0/10 kept.
        assert_eq!(status.tailscale_ipv4s, vec![Ipv4Addr::new(100, 64, 9, 2)]);

        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 9, 3)), 54321);
        let whois = client.whois(peer).await.unwrap();
        assert_eq!(whois.node_stable_id, "nCALLER01CNTRL");
        assert!(
            whois
                .validate_peer_admission(Ipv4Addr::new(100, 64, 9, 3), "123456789")
                .is_ok()
        );

        // World-writable proof file must be refused fail-closed.
        std::fs::set_permissions(&proof_path, std::fs::Permissions::from_mode(0o642)).unwrap();
        let err = discover_macos_ipnport_dir(&dir).unwrap_err();
        assert!(!err.to_string().contains(proof_secret));
        assert!(err.to_string().contains("world-writable"));

        tcp_task.abort();
        let _ = std::fs::remove_dir_all(&dir);

        // 2) Real Unix domain socket LocalAPI transport (Linux / macOS Homebrew).
        let uds_path = std::env::temp_dir().join(format!(
            "herdr-tailscale-uds-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&uds_path);
        let _uds_socket_guard = crate::test_env::TempUnixSocketGuard::file(&uds_path);
        let uds_listener = tokio::net::UnixListener::bind(&uds_path).unwrap();
        let uds_app = Router::new().route(
            "/localapi/v0/status",
            get(|| async {
                Json(json!({
                    "BackendState": "Running",
                    "Self": {
                        "ID": "nUDS01CNTRL",
                        "UserID": 555u64,
                        "TailscaleIPs": ["100.64.10.2"]
                    }
                }))
            }),
        );
        let uds_task = tokio::spawn(async move {
            let _ = axum::serve(uds_listener, uds_app).await;
        });
        let uds_client = SystemTailscaleLocalApi::from_unix_socket(uds_path.clone());
        let uds_status = uds_client.status().await.unwrap();
        assert_eq!(uds_status.self_node_stable_id, "nUDS01CNTRL");
        assert_eq!(
            uds_status.tailscale_ipv4s,
            vec![Ipv4Addr::new(100, 64, 10, 2)]
        );
        uds_task.abort();
        let _ = std::fs::remove_file(&uds_path);
    }
}
