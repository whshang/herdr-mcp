// Read-only Rex terminal backend adapter (Slice C of the multi-terminal
// backends roadmap, design: /private/tmp/herdr-multi-term/rex-readonly-design.md).
//
// Contract summary:
// - Read-only only: list / read / search. Any write, input, attach-mutating or
//   data-channel operation is refused in-process before the network. The
//   adapter never opens `rex.data.terminal.v1` data channels, never calls the
//   rex CLI, and never starts or restarts a rex server.
// - Transport: WebSocket over the registered Unix socket at `/api/control`
//   with subprotocol `rex.control.v1`. Frames were verified against a live
//   isolated rex server (preview.25, API revision 24):
//     hello:    {"type":"hello","client":{...},"api_revision":N,"api_min_revision":M}
//     welcome:  {"type":"welcome","protocol":...,"api_revision":N,
//                "api_server_revision":N,"limits":{...},"client":{...}}
//     request:  {"type":"request","id":"control-N","method":"x.y","payload":{...}}
//     response: {"type":"response","id":"control-N","seq":S,"payload":{...}|"error":{...}}
//   Session-scoped methods (`session.view`, `session.list_blocks`,
//   `block.method`) require the connection to be attached; one
//   `session.attach_all{event_scope:"session"}` per call-session satisfies all
//   of them (verified live).
// - Fail-closed: revision negotiation outside [12, 24], missing/mis-owned
//   socket, wrong primary listener, or mid-call server restart all return
//   structured errors; nothing is retried blindly and nothing is faked.
// - `reconnect_token` is a credential: this adapter never resumes connections,
//   so the token is dropped at parse time and never appears in errors or logs.

#![allow(dead_code)]

use std::fmt;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

#[cfg(all(test, unix))]
mod mock;
#[cfg(unix)]
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::Digest;
#[cfg(unix)]
use tokio_tungstenite::tungstenite::Message;

/// API revision this client was written against (verified on preview.25).
pub const API_REVISION: u64 = 24;
/// Oldest revision this client can drive. Aligned with the Heeler-verified
/// floor; lower servers are refused fail-closed rather than guessed at.
pub const API_MIN_REVISION: u64 = 12;

/// Fixed client label: a rex user must be able to see who connected.
pub const CLIENT_LABEL: &str = "herdr-mcp-readonly";
pub const CLIENT_NAME: &str = "herdr-mcp-readonly";
pub const CLIENT_VERSION: &str = "0.1.0";

pub const SUBPROTOCOL: &str = "rex.control.v1";
pub const CONTROL_PATH: &str = "/api/control";

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);

pub const MAX_BLOCKS_PER_ENDPOINT: usize = 100;
pub const MAX_BLOCKS_GLOBAL: usize = 200;
/// Session enumeration is bounded too: listing blocks costs one view plus one
/// list_blocks roundtrip per session, so the count must stay inside the call
/// deadline even on a busy server.
pub const MAX_SESSIONS_PER_ENDPOINT: usize = 32;
/// Marker inserted between head and tail pages when bytes were omitted. Its
/// length is part of the byte budget math in `read_block_bounded`.
pub const OMITTED_MARKER: &str = "\n[... omitted middle range ...]\n";

pub const DEFAULT_READ_LINES: u64 = 120;
pub const MAX_READ_LINES: u64 = 2000;
pub const DEFAULT_READ_BYTES: u64 = 32 * 1024;
pub const MAX_READ_BYTES: u64 = 256 * 1024;
/// Server-side ceiling for `max_bytes` (960 KiB), documented in the format schema.
pub const SERVER_MAX_FORMAT_BYTES: u64 = 960 * 1024;

const HELLO_MAX_BYTES: usize = 511;
const TERMINAL_CREATOR: &str = "com.superlogical.terminal";

// ---------------------------------------------------------------------------
// Error surface
// ---------------------------------------------------------------------------

/// Structured failure with a stable `kind` string; callers key on `kind`,
/// never on the message text. `message` is sanitized: it never carries the
/// reconnect token (the token is never parsed into memory in the first place).
#[derive(Debug, Clone)]
pub struct RexError {
    pub kind: &'static str,
    pub message: String,
    pub retryable: bool,
    pub details: Value,
}

impl RexError {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable: false,
            details: Value::Null,
        }
    }

    pub fn retryable(mut self) -> Self {
        self.retryable = true;
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("error".to_string(), Value::String(self.kind.to_string()));
        map.insert("message".to_string(), Value::String(self.message.clone()));
        map.insert("retryable".to_string(), Value::Bool(self.retryable));
        if !self.details.is_null() {
            map.insert("details".to_string(), self.details.clone());
        }
        Value::Object(map)
    }
}

impl fmt::Display for RexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for RexError {}

/// Server error-code → kind mapping. Unknown codes fall back to
/// `server_error`; `code` is the authoritative signal, `status` only color.
fn kind_for_server_code(code: &str) -> (&'static str, bool) {
    match code {
        "method_not_found" => ("unsupported", false),
        "session_not_found" | "not_found" => ("not_found", false),
        "bad_request" | "revision_too_low" => ("bad_request", false),
        "conflict" => ("conflict", true),
        "too_large" => ("too_large", false),
        _ => ("server_error", true),
    }
}

// ---------------------------------------------------------------------------
// Identity model
// ---------------------------------------------------------------------------

/// One registered rex endpoint: an alias plus the canonical absolute path of
/// its Unix socket. Registration is explicit (config file, later slice); the
/// adapter never scans the machine for sockets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RexEndpoint {
    pub alias: String,
    pub socket_path: PathBuf,
}

impl RexEndpoint {
    /// Validate a registration candidate. Relative paths, non-ASCII aliases,
    /// control characters and whitespace are rejected up front so downstream
    /// addressing is unambiguous.
    pub fn new(
        alias: impl Into<String>,
        socket_path: impl Into<PathBuf>,
    ) -> Result<Self, RexError> {
        let alias = alias.into();
        let socket_path = socket_path.into();
        if alias.is_empty()
            || alias.len() > 64
            || !alias
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(RexError::new(
                "invalid_endpoint",
                format!("rex endpoint alias {alias:?} must be 1-64 chars of [A-Za-z0-9._-]"),
            ));
        }
        if !socket_path.is_absolute() {
            return Err(RexError::new(
                "invalid_endpoint",
                format!(
                    "rex endpoint socket path must be absolute: {}",
                    socket_path.display()
                ),
            ));
        }
        Ok(Self { alias, socket_path })
    }

    pub fn endpoint_identity(&self) -> String {
        format!("{}@{}", self.alias, self.socket_path.display())
    }
}

/// OS fingerprint of the socket file. `(dev, ino)` pins the exact filesystem
/// object so a deleted-and-recreated socket at the same path never aliases the
/// instance it replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketFingerprint {
    pub dev: u64,
    pub ino: u64,
}

/// Generation of the endpoint instance: everything that must match before any
/// object id minted earlier may be trusted as the same live object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointGeneration {
    pub instance_id: String,
    pub started_at: String,
    pub socket: SocketFingerprint,
}

/// Canonical object address: `rex:<session-id>/<block-id>`.
pub fn canonical_address(session_id: &str, block_id: &str) -> String {
    format!("rex:{session_id}/{block_id}")
}

/// Parsed canonical target `rex:<session>/<block>` or endpoint-qualified
/// `rex:<alias>/<session>/<block>`. Labels are discovery-only in this slice;
/// a canonical id never collides with a label because ids are `session:` /
/// `block:` prefixed UUIDs and labels with reserved characters are refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RexTarget {
    pub session_id: String,
    pub block_id: Option<String>,
}

pub fn parse_canonical_target(target: &str) -> Result<RexTarget, RexError> {
    let rest = target.strip_prefix("rex:").ok_or_else(|| {
        RexError::new(
            "bad_target",
            format!("rex target must start with `rex:`: {target:?}"),
        )
    })?;
    let mut parts = rest.split('/');
    let session = parts.next().unwrap_or_default();
    let session_id = if session.starts_with("session:") {
        session.to_string()
    } else {
        return Err(RexError::new(
            "bad_target",
            format!(
                "rex target session component must be a canonical `session:<uuid>` id, got {session:?}"
            ),
        ));
    };
    let block_id = match parts.next() {
        None => None,
        Some(block) if block.starts_with("block:") => Some(block.to_string()),
        Some(other) => {
            return Err(RexError::new(
                "bad_target",
                format!(
                    "rex target block component must be a canonical `block:<uuid>` id, got {other:?}"
                ),
            ));
        }
    };
    if parts.next().is_some() {
        return Err(RexError::new(
            "bad_target",
            format!("rex target has extra path components: {target:?}"),
        ));
    }
    Ok(RexTarget {
        session_id,
        block_id,
    })
}

/// Relationship between a rex block and a nested tmux pane. Deliberately a
/// three-state with evidence: process-tree proof does not exist (the tmux
/// server sits between), so the default is `unknown` and nothing in this
/// slice ever upgrades it. NEVER use `REX_BLOCK` env leftovers, matching cwd,
/// or matching foreground process names as `confirmed` evidence, and never
/// feed this relation into write or dispatch decisions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum NestingRelation {
    Confirmed {
        evidence: String,
    },
    Probable {
        evidence: String,
    },
    #[default]
    Unknown,
}

impl NestingRelation {
    pub fn to_json(&self) -> Value {
        match self {
            NestingRelation::Confirmed { evidence } => {
                json!({"state": "confirmed", "evidence": evidence})
            }
            NestingRelation::Probable { evidence } => {
                json!({"state": "probable", "evidence": evidence})
            }
            NestingRelation::Unknown => json!({"state": "unknown"}),
        }
    }
}

/// Stable id for one content snapshot: binds content to the exact endpoint
/// generation, object and revision it came from. No cross-block atomicity is
/// implied or fabricated; each block snapshot is independently identified.
pub fn snapshot_id(
    generation: &EndpointGeneration,
    session_id: &str,
    block_id: &str,
    revision: u64,
    content: &str,
) -> String {
    let mut hasher = sha2::Sha256::new();
    for part in [
        generation.instance_id.as_str(),
        generation.started_at.as_str(),
        session_id,
        block_id,
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    // The socket fingerprint is part of the generation: a same-path socket
    // recreated by a restarted server must yield different snapshot ids even
    // if instance fields ever collided.
    hasher.update(generation.socket.dev.to_string().as_bytes());
    hasher.update([0u8]);
    hasher.update(generation.socket.ino.to_string().as_bytes());
    hasher.update([0u8]);
    hasher.update(revision.to_string().as_bytes());
    hasher.update([0u8]);
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

// ---------------------------------------------------------------------------
// Wire types (pure, zero IO)
// ---------------------------------------------------------------------------

pub mod wire {
    use super::*;

    /// Client identity sent in `hello`. `kind`/`platform` mirror what rex
    /// itself reports (`cli`/`macos`); we use `script` because this adapter is
    /// automation, not the interactive CLI, and rex's own taxonomy treats
    /// non-interactive callers as scripts.
    pub fn hello_frame(api_revision: u64, api_min_revision: u64) -> Result<String, RexError> {
        let platform = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else {
            "linux"
        };
        let frame = json!({
            "type": "hello",
            "client": {
                "kind": "script",
                "platform": platform,
                "name": CLIENT_NAME,
                "version": CLIENT_VERSION,
                "label": CLIENT_LABEL,
            },
            "api_revision": api_revision,
            "api_min_revision": api_min_revision,
        });
        let encoded = frame.to_string();
        // Protocol: hello is at most 511 bytes; oversize hellos are dropped
        // and the client would have to reconnect fresh. Ours is far below;
        // this is a guard against a future field change.
        if encoded.len() > HELLO_MAX_BYTES {
            return Err(RexError::new(
                "internal",
                format!(
                    "hello frame is {} bytes, protocol maximum is {HELLO_MAX_BYTES}",
                    encoded.len()
                ),
            ));
        }
        Ok(encoded)
    }

    /// Parsed welcome. SECURITY: `reconnect_token` is intentionally NOT
    /// extracted. This adapter never resumes a connection, so the token must
    /// not exist in memory, errors or logs.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Welcome {
        pub api_revision: u64,
        pub api_server_revision: u64,
        pub api_min_revision: u64,
        pub client_id: String,
        pub max_message_bytes: u64,
    }

    pub fn parse_welcome(text: &str) -> Result<Welcome, RexError> {
        let value: Value = serde_json::from_str(text).map_err(|error| {
            RexError::new("protocol_error", format!("welcome is not JSON: {error}"))
        })?;
        if value.get("type").and_then(Value::as_str) != Some("welcome") {
            return Err(RexError::new(
                "protocol_error",
                "first server frame is not a welcome",
            ));
        }
        // Missing revision fields mean revision 0 per the protocol text.
        let api_revision = value
            .get("api_revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let api_server_revision = value
            .get("api_server_revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let api_min_revision = value
            .get("api_min_revision")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let client_id = value
            .get("client")
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let max_message_bytes = value
            .get("limits")
            .and_then(|l| l.get("max_message_bytes"))
            .and_then(Value::as_u64)
            .unwrap_or(64 * 1024);
        Ok(Welcome {
            api_revision,
            api_server_revision,
            api_min_revision,
            client_id,
            max_message_bytes,
        })
    }

    /// Fail-closed revision check: the negotiated revision must be inside our
    /// supported window, and we never proceed when the server had to fall
    /// below what the protocol text we rely on guarantees.
    pub fn check_revision_compatible(welcome: &Welcome) -> Result<(), RexError> {
        if !(API_MIN_REVISION..=API_REVISION).contains(&welcome.api_revision) {
            return Err(RexError::new(
                "revision_incompatible",
                format!(
                    "rex server negotiated API revision {} outside supported range {API_MIN_REVISION}..={API_REVISION}",
                    welcome.api_revision
                ),
            )
            .with_details(json!({
                "negotiated": welcome.api_revision,
                "server_newest": welcome.api_server_revision,
                "server_oldest": welcome.api_min_revision,
                "client_newest": API_REVISION,
                "client_oldest": API_MIN_REVISION,
            })));
        }
        Ok(())
    }

    pub fn request_frame(id: u64, method: &str, payload: Value) -> String {
        json!({
            "type": "request",
            "id": format!("control-{id}"),
            "method": method,
            "payload": payload,
        })
        .to_string()
    }

    /// One response frame. `payload`/`error` are exclusive on the wire.
    #[derive(Debug)]
    pub enum Response {
        Payload(Value),
        Error {
            code: String,
            status: u64,
            message: String,
        },
    }

    /// Parse a response frame addressed to `request_id`. Returns `Ok(None)`
    /// for any other frame (events, responses to other ids, pings the library
    /// already answered); callers loop until their response arrives.
    pub fn parse_response(text: &str, request_id: &str) -> Result<Option<Response>, RexError> {
        let value: Value = serde_json::from_str(text).map_err(|error| {
            RexError::new("protocol_error", format!("frame is not JSON: {error}"))
        })?;
        if value.get("type").and_then(Value::as_str) != Some("response") {
            return Ok(None);
        }
        if value.get("id").and_then(Value::as_str) != Some(request_id) {
            return Ok(None);
        }
        if let Some(error) = value.get("error") {
            return Ok(Some(Response::Error {
                code: error
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
                status: error.get("status").and_then(Value::as_u64).unwrap_or(0),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            }));
        }
        Ok(Some(Response::Payload(
            value.get("payload").cloned().unwrap_or(Value::Null),
        )))
    }
}

// ---------------------------------------------------------------------------
// Socket admission (no autostart, ever)
// ---------------------------------------------------------------------------

/// Validate the socket file itself before dialing: must exist, be a socket,
/// be owned by the current uid. Anything else is `endpoint_unavailable` and
/// the failure is final — the adapter never starts a server, never creates a
/// socket, never falls back to another path.
#[cfg(unix)]
pub fn admit_socket(socket_path: &Path) -> Result<SocketFingerprint, RexError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let metadata = std::fs::symlink_metadata(socket_path).map_err(|error| {
        RexError::new(
            "endpoint_unavailable",
            format!("rex socket {} unavailable: {error}", socket_path.display()),
        )
        .retryable()
    })?;
    if !metadata.file_type().is_socket() {
        return Err(RexError::new(
            "endpoint_unavailable",
            format!(
                "rex endpoint {} exists but is not a socket",
                socket_path.display()
            ),
        ));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(RexError::new(
            "endpoint_unavailable",
            format!(
                "rex socket {} is owned by uid {}, not the current uid {}; refusing to trust another user's server",
                socket_path.display(),
                metadata.uid(),
                unsafe { libc::geteuid() }
            ),
        ));
    }
    Ok(SocketFingerprint {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

// ---------------------------------------------------------------------------
// Control connection
// ---------------------------------------------------------------------------

#[cfg(unix)]
type WsStream = tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>;

/// One short-lived control connection. A fresh connection per operation is
/// deliberate (the rex CLI does exactly the same): state cannot go stale
/// because nothing is cached across calls.
#[cfg(unix)]
pub struct ControlConnection {
    ws: WsStream,
    next_id: u64,
    pub welcome: wire::Welcome,
}

#[cfg(unix)]
impl ControlConnection {
    pub async fn connect(endpoint: &RexEndpoint) -> Result<Self, RexError> {
        let fingerprint = admit_socket(&endpoint.socket_path)?;
        Self::connect_with_fingerprint(endpoint, fingerprint).await
    }

    async fn connect_with_fingerprint(
        endpoint: &RexEndpoint,
        _fingerprint: SocketFingerprint,
    ) -> Result<Self, RexError> {
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, async {
            tokio::net::UnixStream::connect(&endpoint.socket_path).await
        })
        .await
        .map_err(|_| {
            RexError::new(
                "endpoint_unavailable",
                format!(
                    "connecting to rex socket {} timed out",
                    endpoint.socket_path.display()
                ),
            )
            .retryable()
        })?
        .map_err(|error| {
            RexError::new(
                "endpoint_unavailable",
                format!(
                    "connecting to rex socket {}: {error}",
                    endpoint.socket_path.display()
                ),
            )
            .retryable()
        })?;

        let request = tokio_tungstenite::tungstenite::http::Request::builder()
            .method("GET")
            .uri(format!("ws://localhost{CONTROL_PATH}"))
            .header("Host", "localhost")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header(
                "Sec-WebSocket-Key",
                tokio_tungstenite::tungstenite::handshake::client::generate_key(),
            )
            .header("Sec-WebSocket-Protocol", SUBPROTOCOL)
            .body(())
            .map_err(|error| {
                RexError::new("internal", format!("building control request: {error}"))
            })?;

        let (mut ws, response) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::client_async(request, stream),
        )
        .await
        .map_err(|_| {
            RexError::new("endpoint_unavailable", "websocket handshake timed out").retryable()
        })?
        .map_err(|error| {
            RexError::new(
                "endpoint_unavailable",
                format!("websocket handshake failed: {error}"),
            )
            .retryable()
        })?;

        let negotiated = response
            .headers()
            .get("Sec-WebSocket-Protocol")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if negotiated != SUBPROTOCOL {
            return Err(RexError::new(
                "protocol_error",
                format!("server negotiated subprotocol {negotiated:?}, want {SUBPROTOCOL:?}"),
            ));
        }

        ws.send(Message::Text(
            wire::hello_frame(API_REVISION, API_MIN_REVISION)?.into(),
        ))
        .await
        .map_err(|error| {
            RexError::new("connection_lost", format!("sending hello: {error}")).retryable()
        })?;

        let welcome = loop {
            let frame = tokio::time::timeout(CONNECT_TIMEOUT, ws.next())
                .await
                .map_err(|_| {
                    RexError::new("endpoint_unavailable", "waiting for welcome timed out")
                        .retryable()
                })?
                .ok_or_else(|| {
                    RexError::new("connection_lost", "connection closed before welcome").retryable()
                })?
                .map_err(|error| map_ws_error(&error, "reading welcome"))?;
            match frame {
                Message::Text(text) => break wire::parse_welcome(&text)?,
                Message::Close(close) => {
                    return Err(wire_close_error(close));
                }
                // Ping/binary frames before welcome are not meaningful; skip.
                _ => continue,
            }
        };

        wire::check_revision_compatible(&welcome)?;

        Ok(Self {
            ws,
            next_id: 0,
            welcome,
        })
    }

    /// Call one method and wait for its response. Event frames interleaved
    /// with responses are drained and discarded — this slice deliberately has
    /// no event subscription of its own; `attach_all` produces them as an
    /// unavoidable protocol cost.
    pub async fn call(&mut self, method: &str, payload: Value) -> Result<Value, RexError> {
        self.next_id += 1;
        let id = self.next_id;
        let request_id = format!("control-{id}");
        self.ws
            .send(Message::Text(
                wire::request_frame(id, method, payload).into(),
            ))
            .await
            .map_err(|error| map_ws_error(&error, "sending request"))?;

        let response = loop {
            let frame = tokio::time::timeout(REQUEST_TIMEOUT, self.ws.next())
                .await
                .map_err(|_| {
                    RexError::new(
                        "request_timeout",
                        format!(
                            "method {method:?} did not answer within {}s",
                            REQUEST_TIMEOUT.as_secs()
                        ),
                    )
                    .retryable()
                })?
                .ok_or_else(|| {
                    RexError::new(
                        "connection_lost",
                        format!("connection closed while waiting for {method:?}"),
                    )
                    .retryable()
                })?
                .map_err(|error| map_ws_error(&error, "reading response"))?;
            match frame {
                Message::Text(text) => {
                    if let Some(response) = wire::parse_response(&text, &request_id)? {
                        break response;
                    }
                }
                Message::Close(close) => return Err(wire_close_error(close)),
                _ => continue,
            }
        };

        match response {
            wire::Response::Payload(payload) => Ok(payload),
            wire::Response::Error {
                code,
                status,
                message,
            } => {
                let (kind, retryable) = kind_for_server_code(&code);
                let mut error = RexError::new(kind, format!("{method}: {message}"));
                error.retryable = retryable;
                Err(error.with_details(json!({
                    "server_code": code,
                    "server_status": status,
                    "method": method,
                })))
            }
        }
    }

    pub async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.ws.close(None)).await;
    }
}

#[cfg(unix)]
fn map_ws_error(error: &tokio_tungstenite::tungstenite::Error, context: &str) -> RexError {
    RexError::new("connection_lost", format!("{context}: {error}")).retryable()
}

#[cfg(unix)]
fn wire_close_error(
    close: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>,
) -> RexError {
    let reason = close
        .as_ref()
        .map(|frame| frame.reason.to_string())
        .unwrap_or_default();
    // Revision refusals arrive as policy-violation closes whose reason names
    // the ranges; surface them as the dedicated kind. The reason never
    // carries the token (tokens only exist inside welcome JSON).
    if reason.contains("API revision") || reason.contains("api revision") {
        RexError::new(
            "revision_incompatible",
            format!("server closed the connection during negotiation: {reason}"),
        )
    } else {
        RexError::new(
            "connection_lost",
            format!("server closed the connection: {reason}"),
        )
        .retryable()
    }
}

// ---------------------------------------------------------------------------
// Probe: endpoint identity + generation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
#[cfg(unix)]
pub struct Probe {
    pub endpoint_identity: String,
    pub generation: EndpointGeneration,
    pub host_id: String,
    pub negotiated_revision: u64,
}

/// The primary-listener invariant shared by `probe` and `open_read_session`:
/// the server's primary listener must be exactly the registered Unix socket
/// under `peer_credentials` admission. A mismatch means the registration
/// points at something other than what the server considers its identity
/// endpoint (restored foreign state-dir, tailnet relay, path rewrite), and
/// nothing the server says may be trusted under this endpoint's name.
#[cfg(unix)]
fn verify_primary_listener(status: &Value, endpoint: &RexEndpoint) -> Result<(), RexError> {
    let registered = endpoint.socket_path.display().to_string();
    let primary_ok = status
        .get("listeners")
        .and_then(Value::as_array)
        .map(|listeners| {
            listeners.iter().any(|listener| {
                listener.get("primary").and_then(Value::as_bool) == Some(true)
                    && listener.get("transport").and_then(Value::as_str) == Some("unix")
                    && listener.get("admission").and_then(Value::as_str) == Some("peer_credentials")
                    && listener
                        .get("addresses")
                        .and_then(Value::as_array)
                        .map(|addresses| {
                            addresses
                                .iter()
                                .any(|a| a.as_str() == Some(registered.as_str()))
                        })
                        .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if !primary_ok {
        return Err(RexError::new(
            "endpoint_mismatch",
            format!(
                "rex server primary listener is not the registered unix socket {registered} with peer_credentials admission"
            ),
        ));
    }
    Ok(())
}

/// Probe one endpoint: connect, negotiate, read `server.status`, verify the
/// primary listener is exactly the registered Unix socket with
/// `peer_credentials` admission. Anything else is fail-closed.
#[cfg(unix)]
pub async fn probe(endpoint: &RexEndpoint) -> Result<Probe, RexError> {
    let fingerprint = admit_socket(&endpoint.socket_path)?;
    let mut conn = ControlConnection::connect_with_fingerprint(endpoint, fingerprint).await?;
    let status = conn.call("server.status", json!({})).await;
    let result = status.and_then(|status| {
        let instance_id = status
            .get("instance_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let started_at = status
            .get("started_at")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let host_id = status
            .get("host_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if instance_id.is_empty() {
            return Err(RexError::new(
                "protocol_error",
                "server.status carries no instance_id; refusing to track generations",
            ));
        }
        verify_primary_listener(&status, endpoint)?;
        Ok((instance_id, started_at, host_id))
    });
    let negotiated_revision = conn.welcome.api_revision;
    conn.close().await;
    let (instance_id, started_at, host_id) = result?;
    Ok(Probe {
        endpoint_identity: endpoint.endpoint_identity(),
        generation: EndpointGeneration {
            instance_id,
            started_at,
            socket: fingerprint,
        },
        host_id,
        negotiated_revision,
    })
}

// ---------------------------------------------------------------------------
// Read-only session
// ---------------------------------------------------------------------------

/// Open one control connection attached to the whole server at the
/// `session`-event scope. This is the minimal attach surface verified on a
/// live server: it unlocks every session-scoped read method in one request.
#[cfg(unix)]
pub struct ReadSession {
    conn: ControlConnection,
    pub generation: EndpointGeneration,
    pub host_id: String,
    pub negotiated_revision: u64,
}

#[cfg(unix)]
impl fmt::Debug for ReadSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadSession")
            .field("generation", &self.generation)
            .field("host_id", &self.host_id)
            .field("negotiated_revision", &self.negotiated_revision)
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
pub async fn open_read_session(endpoint: &RexEndpoint) -> Result<ReadSession, RexError> {
    let fingerprint = admit_socket(&endpoint.socket_path)?;
    let mut conn = ControlConnection::connect_with_fingerprint(endpoint, fingerprint).await?;
    let status = conn.call("server.status", json!({})).await?;
    let instance_id = status
        .get("instance_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let started_at = status
        .get("started_at")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let host_id = status
        .get("host_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if instance_id.is_empty() {
        conn.close().await;
        return Err(RexError::new(
            "protocol_error",
            "server.status carries no instance_id; refusing to track generations",
        ));
    }
    // The read session is the identity-bearing path: it must enforce the
    // same primary-listener invariant as `probe`, otherwise a registration
    // pointing at the wrong server would silently read foreign sessions.
    if let Err(error) = verify_primary_listener(&status, endpoint) {
        conn.close().await;
        return Err(error);
    }
    conn.call("session.attach_all", json!({"event_scope": "session"}))
        .await
        .map_err(|error| {
            if error.kind == "unsupported" || error.kind == "server_error" {
                RexError::new(
                    "unsupported",
                    format!(
                        "session.attach_all unavailable on this server: {}",
                        error.message
                    ),
                )
            } else {
                error
            }
        })?;
    let negotiated_revision = conn.welcome.api_revision;
    Ok(ReadSession {
        conn,
        generation: EndpointGeneration {
            instance_id,
            started_at,
            socket: fingerprint,
        },
        host_id,
        negotiated_revision,
    })
}

#[cfg(unix)]
impl ReadSession {
    pub async fn close(self) {
        self.conn.close().await;
    }

    pub async fn call(&mut self, method: &str, payload: Value) -> Result<Value, RexError> {
        self.conn.call(method, payload).await
    }

    /// List sessions. Returns the raw `session.attach_all` session list,
    /// refreshed: `session.list` carries the same shape and requires no attach.
    pub async fn list_sessions(&mut self) -> Result<Vec<Value>, RexError> {
        let payload = self.conn.call("session.list", json!({})).await?;
        Ok(payload
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn list_blocks(&mut self, session_id: &str) -> Result<Vec<Value>, RexError> {
        let payload = self
            .conn
            .call("session.list_blocks", json!({"session_id": session_id}))
            .await?;
        Ok(payload
            .get("blocks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub async fn session_view(&mut self, session_id: &str) -> Result<Value, RexError> {
        self.conn
            .call("session.view", json!({"session_id": session_id}))
            .await
    }

    pub async fn block_method(
        &mut self,
        session_id: &str,
        block_id: &str,
        method: &str,
        args: Value,
    ) -> Result<Value, RexError> {
        self.conn
            .call(
                "block.method",
                json!({
                    "session_id": session_id,
                    "block_id": block_id,
                    "method": method,
                    "args": args,
                }),
            )
            .await
    }
}

// ---------------------------------------------------------------------------
// Bounded read
// ---------------------------------------------------------------------------

/// Read parameters after clamping: the contract table of the design.
#[derive(Debug, Clone, Copy)]
pub struct ReadParams {
    pub max_bytes: u64,
    pub lines: u64,
    pub trim: bool,
    pub unwrap: bool,
}

impl Default for ReadParams {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_READ_BYTES,
            lines: DEFAULT_READ_LINES,
            trim: true,
            unwrap: true,
        }
    }
}

pub fn clamp_read_params(raw_max_bytes: Option<u64>, raw_lines: Option<u64>) -> ReadParams {
    let mut params = ReadParams::default();
    if let Some(bytes) = raw_max_bytes {
        params.max_bytes = bytes.clamp(1, MAX_READ_BYTES);
    }
    if let Some(lines) = raw_lines {
        params.lines = lines.clamp(1, MAX_READ_LINES);
    }
    params
}

/// Outcome of one bounded block read. `truncated` distinguishes three honest
/// states: complete snapshot, head-only truncation, or head+tail assembly with
/// a documented omitted middle range. Line numbers are never fabricated for
/// omitted ranges.
#[derive(Debug)]
pub struct BoundedRead {
    pub content: String,
    pub total_bytes: u64,
    pub truncated: bool,
    pub omitted_middle: bool,
    pub head_bytes: u64,
    pub tail_bytes: u64,
    pub snapshot_id: String,
}

/// Read one block bounded: head page via `format`, and — when the snapshot
/// does not fit — a tail page via `blob_read` at a byte offset, so callers see
/// both the oldest visible context and the freshest output without ever
/// assembling the full (potentially 64 MiB) scrollback.
#[cfg(unix)]
pub async fn read_block_bounded(
    session: &mut ReadSession,
    session_id: &str,
    block_id: &str,
    revision: u64,
    params: ReadParams,
) -> Result<BoundedRead, RexError> {
    // Byte-budget contract: the assembled content must never exceed
    // `params.max_bytes`, on either the complete or the truncated path.
    //
    // Budget split: the head page gets at most ceil(max/2) once truncation is
    // confirmed; the tail page gets the remainder minus the omission marker.
    // When the two windows overlap, overlap bytes are deduplicated — never
    // concatenated twice — and `omitted_middle` is true exactly when a byte
    // range between the windows is not shown.
    let head_cap = params.max_bytes.min(SERVER_MAX_FORMAT_BYTES);
    let head = session
        .block_method(
            session_id,
            block_id,
            "format",
            json!({
                "format": "text",
                "max_bytes": head_cap,
                "trim": params.trim,
                "unwrap": params.unwrap,
            }),
        )
        .await?;

    let raw_content = head
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| RexError::new("protocol_error", "format reply carries no content string"))?
        .to_string();
    let total = head
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(raw_content.len() as u64);

    if head.get("id").is_none() {
        // Whole output in one reply. Well-behaved servers clip it at
        // head_cap = max_bytes, but revision-window servers may ignore
        // max_bytes entirely and still omit the pagination `id`; the client
        // enforces the budget itself rather than trusting the wire.
        let (capped, line_capped) = apply_line_cap(&raw_content, params.lines);
        let byte_capped = capped.len() as u64 > params.max_bytes;
        let content = cut_at_budget(&capped, params.max_bytes as usize).to_string();
        let snapshot = snapshot_id(
            &session.generation,
            session_id,
            block_id,
            revision,
            &content,
        );
        return Ok(BoundedRead {
            snapshot_id: snapshot,
            total_bytes: total,
            truncated: line_capped || byte_capped,
            omitted_middle: false,
            head_bytes: content.len() as u64,
            tail_bytes: 0,
            content,
        });
    }

    // Truncated at the server: re-budget head and tail inside max_bytes.
    let blob = head.get("id").and_then(Value::as_u64).unwrap_or(0);
    let head_budget = params.max_bytes.div_ceil(2);
    let head_cut = cut_at_budget(&raw_content, head_budget as usize);
    let head_bytes = head_cut.len() as u64;

    // Reserve the marker bytes whenever a middle range could exist; when the
    // windows turn out to overlap the reservation is simply unused budget.
    let marker_len = OMITTED_MARKER.len() as u64;
    let tail_budget = params
        .max_bytes
        .saturating_sub(head_bytes)
        .saturating_sub(marker_len);

    if tail_budget == 0 {
        // No room for any tail byte: return the head page alone and say so.
        let (content, _) = apply_line_cap(head_cut, params.lines);
        let snapshot = snapshot_id(
            &session.generation,
            session_id,
            block_id,
            revision,
            &content,
        );
        return Ok(BoundedRead {
            snapshot_id: snapshot,
            total_bytes: total,
            truncated: true,
            // No tail page exists at all here, so there is no second window
            // for a "middle" to sit between: reporting omitted_middle would
            // contradict the content, which carries no OMITTED_MARKER.
            // `truncated: true` alone expresses that the tail was never read.
            omitted_middle: false,
            // Byte accounting tracks the content as returned, not the
            // pre-cap head cut: the line cap can only ever drop bytes.
            head_bytes: content.len() as u64,
            tail_bytes: 0,
            content,
        });
    }

    let tail_start = total.saturating_sub(tail_budget);
    // Exact overlap semantics: bytes [tail_start, head_bytes) are already in
    // the head page; only the strictly-new suffix of the tail window may be
    // appended, and a middle exists exactly when the tail window starts past
    // the end of the head page.
    let omitted_middle = tail_start > head_bytes;
    let tail = session
        .block_method(
            session_id,
            block_id,
            "blob_read",
            json!({
                "id": blob,
                "offset": tail_start,
                "max_bytes": tail_budget,
            }),
        )
        .await
        .map_err(|error| {
            if error.kind == "unsupported" {
                RexError::new(
                    "unsupported",
                    "server cannot paginate truncated reads (blob_read missing); refusing to guess",
                )
            } else {
                error
            }
        })?;
    let tail_data = tail
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| RexError::new("protocol_error", "blob_read reply carries no data string"))?;

    // Deduplicate overlap first: only bytes at absolute offsets beyond the
    // head page end are new content.
    let deduped = if omitted_middle {
        tail_data
    } else {
        // Align the skip forward to a char boundary: overlapping bytes may
        // end mid-codepoint, and slicing there would panic on multi-byte
        // UTF-8. Rounding forward can only ever drop bytes the head already
        // displayed, never fresh content.
        let mut skip = (head_bytes - tail_start).min(tail_data.len() as u64) as usize;
        while skip < tail_data.len() && !tail_data.is_char_boundary(skip) {
            skip += 1;
        }
        &tail_data[skip..]
    };
    // In the omitted-middle case the tail window starts mid-line: drop the
    // partial first line so no half line is presented as a whole one. In the
    // overlap case the first byte continues bytes the head already showed,
    // so the partial line belongs to the head page, not the tail.
    let tail_new = if omitted_middle {
        match deduped.find('\n') {
            // Full lines follow the partial one: drop just the partial.
            Some(pos) if pos + 1 < deduped.len() => &deduped[pos + 1..],
            // The window holds only the partial line (no newline at all, or
            // the newline is the last byte): dropping it would erase the
            // freshest output entirely, which is worse than showing one
            // honestly-partial fragment. Keep the tail as-is.
            _ => deduped,
        }
    } else {
        deduped
    };

    // Client-side byte backstop: a revision-window server may ignore the
    // blob_read max_bytes hint, so the tail is clipped to its own budget
    // before assembly. Combined with head_cut <= max/2 and the reserved
    // marker bytes this guarantees content.len() <= params.max_bytes even
    // against a misbehaving server.
    let tail_new = cut_at_budget(tail_new, tail_budget as usize);

    // Structured line budgeting, never post-hoc marker detection. The
    // assembly decides up front how many lines each section may occupy, so
    // the marker (when present) always sits between a non-empty head and a
    // non-empty tail, and `omitted_middle` is true exactly when the marker
    // text is in the content. `apply_line_cap` joins lines with `\n`, which
    // drops leading/trailing newlines of the input; because the marker is
    // newline-wrapped, gluing everything first would let it land exactly on
    // the content boundary and silently vanish from `lines()`.
    let (content, omitted_middle, head_bytes_out, tail_bytes_out) = if !omitted_middle {
        // Overlap case: no middle exists, so assembly is a plain concat and
        // the line cap applies to the whole thing.
        let combined = format!("{head_cut}{tail_new}");
        let (content, _) = apply_line_cap(&combined, params.lines);
        // The split is best-effort bookkeeping: the head portion is whatever
        // survived of head_cut inside the final content.
        let head_kept = content.len().min(head_cut.len()) as u64;
        let total_len = content.len() as u64;
        (
            content,
            false,
            head_kept,
            total_len.saturating_sub(head_kept),
        )
    } else {
        let tail_line_count = tail_new.lines().count() as u64;
        if tail_new.is_empty() {
            // Nothing fresh in the tail window: the middle degenerates to
            // "everything after the head", which truncation already states.
            let (content, _) = apply_line_cap(head_cut, params.lines);
            let head_len = content.len() as u64;
            (content, false, head_len, 0)
        } else if tail_line_count >= params.lines {
            // The tail alone fills the line budget: freshest content wins,
            // and there is no room for the marker to sit meaningfully.
            let (content, _) = apply_line_cap(tail_new, params.lines);
            let len = content.len() as u64;
            (content, false, 0, len)
        } else if params.lines - tail_line_count < 2 {
            // Fewer than two spare lines cannot fit one head line plus the
            // marker plus the tail: a bare marker with no head in front of
            // it would misstate what was omitted, so the tail stands alone.
            let (content, _) = apply_line_cap(tail_new, params.lines);
            let len = content.len() as u64;
            (content, false, 0, len)
        } else {
            // Room for at least one head line, the marker and the whole
            // tail: budget the head inside what remains. The cap preserves
            // the input verbatim (including its trailing newline) so the
            // `\n` count matches the visual line count exactly.
            let head_budget_lines = params.lines - tail_line_count - 1;
            let capped_head = keep_freshest_lines(head_cut, head_budget_lines);
            // The marker opens with its own `\n`: an unstripped trailing
            // newline on the head would weld a blank line into the content
            // and push the real line count one past the budget.
            let kept_head = capped_head
                .strip_suffix("\r\n")
                .or_else(|| capped_head.strip_suffix('\n'))
                .unwrap_or(capped_head);
            if kept_head.is_empty() {
                let (content, _) = apply_line_cap(tail_new, params.lines);
                let len = content.len() as u64;
                (content, false, 0, len)
            } else {
                let content = format!("{kept_head}{OMITTED_MARKER}{tail_new}");
                let head_len = kept_head.len() as u64;
                let tail_len = tail_new.len() as u64;
                (content, true, head_len, tail_len)
            }
        }
    };
    let snapshot = snapshot_id(
        &session.generation,
        session_id,
        block_id,
        revision,
        &content,
    );
    Ok(BoundedRead {
        snapshot_id: snapshot,
        total_bytes: total,
        truncated: true,
        omitted_middle,
        head_bytes: head_bytes_out,
        tail_bytes: tail_bytes_out,
        content,
    })
}

/// Cut `text` at or before `budget` bytes, preferring a newline boundary near
/// the end and always landing on a char boundary. Never exceeds the budget.
#[cfg(unix)]
fn cut_at_budget(text: &str, budget: usize) -> &str {
    if text.len() <= budget {
        return text;
    }
    let bytes = text.as_bytes();
    // Prefer ending at a line boundary inside the final quarter of the budget.
    let floor = budget.saturating_sub(budget / 4);
    if let Some(pos) = bytes[floor..budget].iter().rposition(|b| *b == b'\n') {
        return &text[..floor + pos + 1];
    }
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Keep at most `max_lines` lines, dropping the oldest (terminals scroll, so
/// the freshest lines are the tail). Returns whether lines were dropped.
#[cfg(unix)]
fn apply_line_cap(content: &str, max_lines: u64) -> (String, bool) {
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() as u64 <= max_lines {
        return (content.to_string(), false);
    }
    let keep = &lines[lines.len() - max_lines as usize..];
    (keep.join("\n"), true)
}

/// Keep the freshest `max_lines` lines of `text` as a verbatim slice of the
/// input. Unlike [`apply_line_cap`], which joins lines back together, this
/// preserves trailing newlines exactly — line counting for the truncated
/// read assembly is defined over `\n` positions, and re-joining would drop
/// a final newline and miscount the section.
#[cfg(unix)]
fn keep_freshest_lines(text: &str, max_lines: u64) -> &str {
    let newline_count = text.bytes().filter(|b| *b == b'\n').count() as u64;
    if newline_count <= max_lines {
        return text;
    }
    let mut seen = 0u64;
    let mut byte_index = 0usize;
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            seen += 1;
            if seen == newline_count - max_lines {
                byte_index = index + 1;
                break;
            }
        }
    }
    &text[byte_index..]
}

// ---------------------------------------------------------------------------
// Public read-only operations
// ---------------------------------------------------------------------------

/// The only entry point this slice exports. `operation` is one of
/// `list` / `read` / `search`; every other verb, including anything shaped
/// like a write, hits [`refuse_write`] semantics.
/// Unix implementation: every operation runs inside the CALL_TIMEOUT overall
/// deadline. Exceeding it is `deadline_exceeded` — never a silent partial
/// success — and the partially opened control connections are dropped with
/// the future.
#[cfg(unix)]
pub async fn rex_terminal_readonly_call(
    endpoint: &RexEndpoint,
    operation: &str,
    params: Value,
) -> Value {
    let machine = params.get("machine").and_then(Value::as_str);
    let result = match operation {
        // All three read entries enforce the local-machine gate identically;
        // list is not exempt.
        "list" => {
            if let Err(error) = check_local_only(machine) {
                return error.to_json();
            }
            tokio::time::timeout(CALL_TIMEOUT, op_list(endpoint, &params)).await
        }
        "read" => tokio::time::timeout(CALL_TIMEOUT, op_read(endpoint, &params)).await,
        "search" => tokio::time::timeout(CALL_TIMEOUT, op_search(endpoint, &params)).await,
        other => return refuse_write(other).to_json(),
    };
    match result {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => error.to_json(),
        Err(_) => RexError::new(
            "deadline_exceeded",
            format!(
                "rex {operation} did not complete within {}s overall deadline",
                CALL_TIMEOUT.as_secs()
            ),
        )
        .retryable()
        .to_json(),
    }
}

/// Non-Unix stub: the rex control transport this slice implements is a Unix
/// domain socket. Windows named pipes and ssh/tailnet endpoints are out of
/// contract by design, so non-Unix platforms get one explicit refusal rather
/// than a half-ported client.
#[cfg(not(unix))]
pub async fn rex_terminal_readonly_call(
    endpoint: &RexEndpoint,
    operation: &str,
    _params: Value,
) -> Value {
    let _ = endpoint;
    if !matches!(operation, "list" | "read" | "search") {
        return refuse_write(operation).to_json();
    }
    RexError::new(
        "unsupported",
        "rex read-only adapter requires a Unix domain socket transport; this platform is unsupported",
    )
    .to_json()
}

/// Explicit safe refusal: every write-shaped verb (input, write, resize,
/// attach-mutating, close, focus, split, data.connect, own_block, CLI capture,
/// ...) is refused in-process before any network traffic. Keeping this a
/// first-class helper makes the refusal testable and greppable.
pub fn refuse_write(verb: &str) -> RexError {
    RexError::new(
        "write_refused",
        format!(
            "rex adapter is strictly read-only; refusing {verb:?}. Writes, input, resize, attach-mutation, data channels and CLI capture are out of contract"
        ),
    )
}

/// `unsupported` for any cross-machine request. herdr-mcp terminal endpoints
/// are local-loopback-only by design; the rex adapter never follows tailnet
/// or ssh endpoints even when the server offers them.
pub fn check_local_only(machine_param: Option<&str>) -> Result<(), RexError> {
    if let Some(machine) = machine_param
        && !machine.is_empty()
    {
        return Err(RexError::new(
            "unsupported",
            format!(
                "rex adapter serves the local machine only; machine={machine:?} is unsupported"
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn generation_json(generation: &EndpointGeneration) -> Value {
    json!({
        "instance_id": generation.instance_id,
        "started_at": generation.started_at,
        "socket_dev": generation.socket.dev,
        "socket_ino": generation.socket.ino,
    })
}

#[cfg(unix)]
async fn op_list(endpoint: &RexEndpoint, params: &Value) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let mut session = open_read_session(endpoint).await?;
    let result = op_list_inner(endpoint, &mut session).await;
    session.close().await;
    result
}

#[cfg(unix)]
async fn op_list_inner(
    endpoint: &RexEndpoint,
    session: &mut ReadSession,
) -> Result<Value, RexError> {
    let sessions = session.list_sessions().await?;
    let sessions_total = sessions.len();
    let session_cap_hit = sessions_total > MAX_SESSIONS_PER_ENDPOINT;
    let mut out_sessions = Vec::new();
    // Block caps count across the whole endpoint, not per session: a server
    // with many small sessions must hit the same ceiling as one with a few
    // large ones.
    let mut total_blocks = 0usize;
    // The two caps are independent stopping conditions: the session cap only
    // limits how many sessions are enumerated (the `.take()` below), while
    // the block cap stops enumeration early. Conflating them would exit
    // after the first session whenever a server has more than 32 sessions.
    let mut block_cap_hit = false;
    for session_entry in sessions.iter().take(MAX_SESSIONS_PER_ENDPOINT) {
        let session_id = session_entry
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if session_id.is_empty() {
            continue;
        }

        // A session whose block window is already exhausted would enumerate
        // to an empty `blocks: []` after spending two roundtrips; stop before
        // the roundtrips instead. This covers the exact-fit case where the
        // previous session consumed precisely the last block slot.
        if total_blocks >= MAX_BLOCKS_PER_ENDPOINT || total_blocks >= MAX_BLOCKS_GLOBAL {
            block_cap_hit = true;
            break;
        }
        let view = session.session_view(&session_id).await?;
        let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
        let blocks = session.list_blocks(&session_id).await?;
        let mut out_blocks = Vec::new();
        for block in &blocks {
            if total_blocks >= MAX_BLOCKS_PER_ENDPOINT || total_blocks >= MAX_BLOCKS_GLOBAL {
                block_cap_hit = true;
                break;
            }
            total_blocks += 1;
            let block_id = block
                .get("block_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            out_blocks.push(json!({
                "block_id": block_id,
                "label": block.get("label").cloned().unwrap_or(Value::Null),
                "creator_name": block.get("creator_name").cloned().unwrap_or(Value::Null),
                "flavor": block.get("flavor").cloned().unwrap_or(Value::Null),
                "placement": block.get("placement").cloned().unwrap_or(Value::Null),
                "window_id": block.get("window_id").cloned().unwrap_or(Value::Null),
                "canonical": canonical_address(&session_id, &block_id),
                "revision": revision,
                "is_terminal": block.get("creator_name").and_then(Value::as_str) == Some(TERMINAL_CREATOR),
                "nesting": NestingRelation::Unknown.to_json(),
            }));
        }
        // Hitting the block cap inside this session means every later
        // session would enumerate to nothing; stop the enumeration here.
        out_sessions.push(json!({
            "session_id": session_id,
            "label": session_entry.get("label").cloned().unwrap_or(Value::Null),
            "revision": revision,
            "active_window_id": view.get("active_window_id").cloned().unwrap_or(Value::Null),
            "blocks": out_blocks,
        }));
        if block_cap_hit {
            break;
        }
    }
    Ok(json!({
        "runtime": "rex",
        "fallback_allowed": false,
        "endpoint_identity": endpoint.endpoint_identity(),
        "endpoint_generation": generation_json(&session.generation),
        "host_id": session.host_id,
        "negotiated_revision": session.negotiated_revision,
        "sessions": out_sessions,
        "truncated": session_cap_hit || block_cap_hit,
        "sessions_total": sessions_total,
        "caps": {
            "max_blocks_per_endpoint": MAX_BLOCKS_PER_ENDPOINT,
            "max_blocks_global": MAX_BLOCKS_GLOBAL,
        },
    }))
}

#[cfg(unix)]
async fn op_read(endpoint: &RexEndpoint, params: &Value) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let target_str = params
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| RexError::new("bad_target", "read requires a `target` string"))?;
    let target = parse_canonical_target(target_str)?;
    let block_id = target.block_id.clone().ok_or_else(|| {
        RexError::new(
            "bad_target",
            "read requires a block component: rex:<session>/<block>",
        )
    })?;
    let read_params = clamp_read_params(
        params.get("max_bytes").and_then(Value::as_u64),
        params.get("lines").and_then(Value::as_u64),
    );

    let mut session = open_read_session(endpoint).await?;
    let result = async {
        // Confirm the block exists in this session and pin its revision. A
        // missing block must be `not_found`, never an empty read.
        let view = session.session_view(&target.session_id).await?;
        let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
        let blocks = session.list_blocks(&target.session_id).await?;
        if !blocks
            .iter()
            .any(|b| b.get("block_id").and_then(Value::as_str) == Some(block_id.as_str()))
        {
            return Err(RexError::new(
                "not_found",
                format!("block {block_id} is not in session {}", target.session_id),
            ));
        }
        let read = read_block_bounded(
            &mut session,
            &target.session_id,
            &block_id,
            revision,
            read_params,
        )
        .await?;
        Ok(json!({
            "runtime": "rex",
            "fallback_allowed": false,
            "endpoint_identity": endpoint.endpoint_identity(),
            "endpoint_generation": generation_json(&session.generation),
            "target": canonical_address(&target.session_id, &block_id),
            "content": read.content,
            "format": "text",
            "truncated": read.truncated,
            "omitted_middle": read.omitted_middle,
            "total_bytes": read.total_bytes,
            "head_bytes": read.head_bytes,
            "tail_bytes": read.tail_bytes,
            "revision": revision,
            "snapshot_id": read.snapshot_id,
        }))
    }
    .await;
    session.close().await;
    result
}

#[cfg(unix)]
async fn op_search(endpoint: &RexEndpoint, params: &Value) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let pattern = params
        .get("pattern")
        .and_then(Value::as_str)
        .ok_or_else(|| RexError::new("bad_target", "search requires a `pattern` string"))?;
    let regex = regex::Regex::new(pattern)
        .map_err(|error| RexError::new("bad_target", format!("invalid search regex: {error}")))?;
    let target_str = params
        .get("target")
        .and_then(Value::as_str)
        .ok_or_else(|| RexError::new("bad_target", "search requires a `target` string"))?;
    let target = parse_canonical_target(target_str)?;
    let read_params = clamp_read_params(
        params.get("max_bytes").and_then(Value::as_u64),
        params.get("lines").and_then(Value::as_u64),
    );

    let mut session = open_read_session(endpoint).await?;
    let result = async {
        let view = session.session_view(&target.session_id).await?;
        let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
        let blocks = session.list_blocks(&target.session_id).await?;
        let block_ids: Vec<String> = match &target.block_id {
            Some(block_id) => {
                if !blocks
                    .iter()
                    .any(|b| b.get("block_id").and_then(Value::as_str) == Some(block_id.as_str()))
                {
                    return Err(RexError::new(
                        "not_found",
                        format!("block {block_id} is not in session {}", target.session_id),
                    ));
                }
                vec![block_id.clone()]
            }
            None => blocks
                .iter()
                .filter(|b| b.get("creator_name").and_then(Value::as_str) == Some(TERMINAL_CREATOR))
                .filter_map(|b| b.get("block_id").and_then(Value::as_str).map(str::to_string))
                .take(MAX_BLOCKS_PER_ENDPOINT)
                .collect(),
        };
        let mut matches_out = Vec::new();
        let mut blocks_out = Vec::new();
        for block_id in &block_ids {
            let read = read_block_bounded(&mut session, &target.session_id, block_id, revision, read_params).await?;
            let mut block_matches = 0usize;
            for (index, line) in read.content.lines().enumerate() {
                // The omission marker is a synthetic placeholder this client
                // inserted, not terminal content: it never matches a search.
                if line == OMITTED_MARKER.trim_matches('\n') {
                    continue;
                }
                if regex.is_match(line) {
                    block_matches += 1;
                    matches_out.push(json!({
                        "canonical": canonical_address(&target.session_id, block_id),
                        // Line numbers index the bounded snapshot, not the
                        // terminal scrollback. When the snapshot is truncated
                        // they are explicitly relative — never fabricated.
                        "line_index": index,
                        "line_index_base": "snapshot",
                        "line": line,
                        "snapshot_id": read.snapshot_id,
                    }));
                    if matches_out.len() >= 200 {
                        break;
                    }
                }
            }
            blocks_out.push(json!({
                "canonical": canonical_address(&target.session_id, block_id),
                "truncated": read.truncated,
                "omitted_middle": read.omitted_middle,
                "total_bytes": read.total_bytes,
                "matches": block_matches,
                "snapshot_id": read.snapshot_id,
            }));
            // The 200-match ceiling is global across the whole search, not
            // per block: once it is hit, later blocks are never read.
            if matches_out.len() >= 200 {
                break;
            }
        }
        Ok(json!({
            "runtime": "rex",
            "fallback_allowed": false,
            "endpoint_identity": endpoint.endpoint_identity(),
            "endpoint_generation": generation_json(&session.generation),
            "pattern": pattern,
            "matches": matches_out,
            "blocks": blocks_out,
            "scope_note": "search runs over bounded snapshots only; truncated scrollback outside the snapshot window is not searched",
        }))
    }
    .await;
    session.close().await;
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- pure wire/unit layer ----------------------------------------------

    #[test]
    fn hello_frame_shape_and_size_bound() {
        let frame = wire::hello_frame(API_REVISION, API_MIN_REVISION).expect("hello encodes");
        let value: Value = serde_json::from_str(&frame).expect("hello is JSON");
        assert_eq!(value["type"], "hello");
        assert_eq!(value["api_revision"], 24);
        assert_eq!(value["api_min_revision"], 12);
        assert_eq!(value["client"]["label"], CLIENT_LABEL);
        // The hello must never carry a reconnect token (fresh client every time).
        assert!(value.get("reconnect_token").is_none());
        assert!(frame.len() <= 511, "hello is {} bytes", frame.len());
    }

    #[test]
    fn welcome_parsing_never_retains_reconnect_token() {
        // Even when the server sends a token, parsing must not expose it.
        let parsed = wire::parse_welcome(
            r#"{"type":"welcome","protocol":"rex.control.v1","limits":{"max_message_bytes":1048576},"client":{"id":"client:01","reconnect_token":"SECRET-TOKEN"},"api_revision":24,"api_server_revision":24}"#,
        )
        .expect("welcome parses");
        assert_eq!(parsed.api_revision, 24);
        assert_eq!(parsed.client_id, "client:01");
        // The struct has no token field at all; serialization of the struct
        // cannot leak it. Debug formatting must not either.
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("SECRET-TOKEN"));
    }

    #[test]
    fn revision_window_accepts_12_to_24() {
        for revision in [12u64, 18, 24] {
            let mut welcome = wire::parse_welcome(&format!(
                r#"{{"type":"welcome","api_revision":{revision},"api_server_revision":24,"client":{{"id":"c"}}}}"#
            ))
            .expect("welcome parses");
            welcome.api_revision = revision;
            wire::check_revision_compatible(&welcome)
                .unwrap_or_else(|e| panic!("revision {revision} must be accepted: {e}"));
        }
    }

    #[test]
    fn revision_window_refuses_outside_12_to_24() {
        for revision in [0u64, 11, 25, 30] {
            let welcome = wire::Welcome {
                api_revision: revision,
                api_server_revision: revision.max(24),
                api_min_revision: 0,
                client_id: "c".into(),
                max_message_bytes: 1024,
            };
            let error = wire::check_revision_compatible(&welcome)
                .expect_err(&format!("revision {revision} must be refused"));
            assert_eq!(error.kind, "revision_incompatible");
            // Details must report the server range for diagnostics.
            assert!(error.details.get("server_newest").is_some());
        }
    }

    #[test]
    fn response_parsing_matches_id_and_splits_error() {
        let ok = wire::parse_response(
            r#"{"type":"response","id":"control-1","seq":0,"payload":{"sessions":[]}}"#,
            "control-1",
        )
        .expect("parse")
        .expect("matched");
        assert!(matches!(ok, wire::Response::Payload(_)));

        // Wrong id must not match.
        assert!(
            wire::parse_response(
                r#"{"type":"response","id":"control-2","seq":0,"payload":{}}"#,
                "control-1"
            )
            .expect("parse")
            .is_none()
        );

        // Event frames are ignored.
        assert!(
            wire::parse_response(
                r#"{"type":"session_event","payload":{"session_id":"s"}}"#,
                "control-1"
            )
            .expect("parse")
            .is_none()
        );

        let err = wire::parse_response(
            r#"{"type":"response","id":"control-1","seq":0,"error":{"code":"method_not_found","message":"no handler","status":404}}"#,
            "control-1",
        )
        .expect("parse")
        .expect("matched");
        match err {
            wire::Response::Error { code, status, .. } => {
                assert_eq!(code, "method_not_found");
                assert_eq!(status, 404);
                assert_eq!(kind_for_server_code(&code).0, "unsupported");
            }
            _ => panic!("must parse as error"),
        }
    }

    #[test]
    fn canonical_target_parsing() {
        let target =
            parse_canonical_target("rex:session:01a2/block:01a3").expect("canonical parses");
        assert_eq!(target.session_id, "session:01a2");
        assert_eq!(target.block_id.as_deref(), Some("block:01a3"));

        let session_only = parse_canonical_target("rex:session:01a2").expect("session-only parses");
        assert!(session_only.block_id.is_none());

        for bad in [
            "tmux:session:01a2/block:01a3",
            "rex:eager-spire/block:01a3",
            "rex:session:01a2/shell",
            "rex:session:01a2/block:01a3/extra",
            "rex:",
        ] {
            let error = parse_canonical_target(bad).expect_err(&format!("{bad} must be refused"));
            assert_eq!(error.kind, "bad_target");
        }
    }

    #[test]
    fn endpoint_registration_validation() {
        assert!(RexEndpoint::new("main", "/tmp/x.sock").is_ok());
        assert_eq!(
            RexEndpoint::new("main", "relative/x.sock")
                .expect_err("relative refused")
                .kind,
            "invalid_endpoint"
        );
        assert_eq!(
            RexEndpoint::new("bad alias", "/tmp/x.sock")
                .expect_err("space alias refused")
                .kind,
            "invalid_endpoint"
        );
        assert_eq!(
            RexEndpoint::new("", "/tmp/x.sock")
                .expect_err("empty alias refused")
                .kind,
            "invalid_endpoint"
        );
    }

    #[test]
    fn nesting_defaults_to_unknown() {
        assert_eq!(NestingRelation::default(), NestingRelation::Unknown);
        let json = NestingRelation::Unknown.to_json();
        assert_eq!(json["state"], "unknown");
    }

    #[test]
    fn write_refusal_is_explicit_and_offline() {
        for verb in [
            "write",
            "send",
            "input",
            "resize",
            "capture",
            "data.connect",
            "own_block",
        ] {
            let error = refuse_write(verb);
            assert_eq!(error.kind, "write_refused");
            assert!(!error.retryable);
        }
    }

    #[test]
    fn snapshot_id_binds_generation_and_content() {
        let generation = EndpointGeneration {
            instance_id: "i1".into(),
            started_at: "t1".into(),
            socket: SocketFingerprint { dev: 1, ino: 2 },
        };
        let a = snapshot_id(&generation, "session:x", "block:y", 1, "content");
        let b = snapshot_id(&generation, "session:x", "block:y", 1, "content");
        assert_eq!(a, b);
        let c = snapshot_id(&generation, "session:x", "block:y", 2, "content");
        assert_ne!(a, c, "revision must change the snapshot id");
        let d = snapshot_id(&generation, "session:x", "block:y", 1, "other");
        assert_ne!(a, d, "content must change the snapshot id");
        let other_gen = EndpointGeneration {
            instance_id: "i2".into(),
            ..generation.clone()
        };
        let e = snapshot_id(&other_gen, "session:x", "block:y", 1, "content");
        assert_ne!(a, e, "endpoint generation must change the snapshot id");
    }

    #[test]
    fn read_param_clamping() {
        let params = clamp_read_params(Some(u64::MAX), Some(99999));
        assert_eq!(params.max_bytes, MAX_READ_BYTES);
        assert_eq!(params.lines, MAX_READ_LINES);
        let params = clamp_read_params(Some(0), Some(0));
        assert_eq!(params.max_bytes, 1);
        assert_eq!(params.lines, 1);
    }

    // Integration and live tests live in `rex_terminal/mock.rs`.
}
