#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

// Read-only Rex terminal backend adapter (Slice C of the multi-terminal
// backends roadmap, design: /private/tmp/herdr-multi-term/rex-readonly-design.md),
// wired into the unified `herdr_mcp.terminal.{list,read,search}` route by
// `crate::terminal_router` (Slice B).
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

use std::collections::BTreeMap;
use std::fmt;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(all(test, unix))]
pub(crate) mod mock;
#[cfg(unix)]
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::Digest;
#[cfg(unix)]
use tokio_tungstenite::tungstenite::Message;

use crate::progressive_skills::{
    TERMINAL_DISPATCH_AGENT_METHOD, TERMINAL_EXEC_METHOD, TERMINAL_KEYS_METHOD,
    TERMINAL_KILL_METHOD, TERMINAL_LABEL_METHOD, TERMINAL_PUT_METHOD, TERMINAL_RUN_METHOD,
    TERMINAL_SEND_METHOD,
};
use crate::runtime_adapter::{HC_TERMINAL_SEND_MAX_BYTES, validate_core_spawn_cwd};
use crate::state_store::{OperationLedgerInput, StateStore};
use crate::tmux_terminal::{
    apply_timeout_flags, optional_endpoint_alias, optional_non_empty_string,
};

/// API revision this client was written against (verified on preview.25).
pub const API_REVISION: u64 = 24;
/// Oldest revision this client can drive. Aligned with the Heeler-verified
/// floor; lower servers are refused fail-closed rather than guessed at.
pub const API_MIN_REVISION: u64 = 12;

/// Fixed client label: a rex user must be able to see who connected.
pub const CLIENT_LABEL: &str = "herdr-mcp-readonly";
pub const CLIENT_NAME: &str = "herdr-mcp-readonly";
pub const WRITE_CLIENT_LABEL: &str = "herdr-mcp";
pub const WRITE_CLIENT_NAME: &str = "herdr-mcp";
pub const CLIENT_VERSION: &str = "0.1.0";

pub const SUBPROTOCOL: &str = "rex.control.v1";
pub const CONTROL_PATH: &str = "/api/control";

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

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
/// Discovery-only inbound ceiling for an unregistered candidate socket.
#[cfg(unix)]
const CANDIDATE_MAX_MESSAGE_BYTES: usize = 64 * 1024;
const TERMINAL_CREATOR: &str = "com.superlogical.terminal";
pub(crate) const TERMINAL_SHELL_FLAVOR: &str = "com.superlogical.terminal.shell";
pub(crate) const REX_CREATION_RECEIPT_KIND: &str = "terminal_rex_creation_receipt";
pub(crate) const REX_SPAWN_GAP_KIND: &str = "terminal_rex_spawn_gap";
const REX_RUN_MAX_ARGV_ITEMS: usize = 64;
const REX_RUN_MAX_ARG_BYTES: usize = 4096;
const REX_RUN_MAX_TOTAL_ARGV_BYTES: usize = 64 * 1024;

/// Only blocks created by the terminal creator carry terminal methods such as
/// `format`; other blocks in the same session (e.g. the Onboarding block,
/// creator `com.superlogical.onboarding`) must never be driven as terminals.
fn ensure_terminal_block(block_id: &str, block: &Value) -> Result<(), RexError> {
    if block.get("creator_name").and_then(Value::as_str) == Some(TERMINAL_CREATOR) {
        return Ok(());
    }
    Err(RexError::new(
        "invalid_target",
        format!("block {block_id} is not a '{TERMINAL_CREATOR}' terminal block"),
    ))
}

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

    /// Unified-contract error shape (`herdr_mcp.terminal.*`): tmux-style
    /// `code` plus `fallback_allowed`/`delivery_state` so both backends answer
    /// one contract at the router boundary.
    #[cfg(test)]
    pub fn to_terminal_json(&self, method: &str) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("ok".to_string(), Value::Bool(false));
        map.insert("code".to_string(), Value::String(self.kind.to_string()));
        map.insert("method".to_string(), Value::String(method.to_string()));
        map.insert("runtime".to_string(), Value::String("rex".to_string()));
        map.insert("fallback_allowed".to_string(), Value::Bool(false));
        map.insert(
            "delivery_state".to_string(),
            Value::String("not_delivered".to_string()),
        );
        map.insert("retryable".to_string(), Value::Bool(self.retryable));
        map.insert("message".to_string(), Value::String(self.message.clone()));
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
        "session_not_found" | "not_found" => ("target_not_found", false),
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
                    "rex endpoint '{alias}' socket path must be absolute; relative paths are never accepted"
                ),
            ));
        }
        Ok(Self { alias, socket_path })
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

// ---------------------------------------------------------------------------
// Unified-contract identity helpers (Slice B wiring)
// ---------------------------------------------------------------------------

impl RexEndpoint {
    /// Hashed endpoint identity for generation-bound references: mirrors the
    /// tmux slice's `tmux_ep_` shape so a terminal_ref never embeds the raw
    /// socket path.
    pub(crate) fn hashed_endpoint_identity(&self) -> String {
        hashed_endpoint_identity(&self.socket_path.display().to_string())
    }
}

/// Standalone form of `RexEndpoint::hashed_endpoint_identity` for a socket
/// path string, so refs can be validated without constructing an endpoint.
pub(crate) fn hashed_endpoint_identity(socket_path: &str) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(socket_path.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in digest[..8].iter() {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("rex_ep_{hex}")
}

/// Endpoint generation string bound into refs: instance + start time + the
/// socket's OS fingerprint. A server restart or a recreated socket must
/// produce a different generation, so no stale reference can silently
/// re-attach to a new server's same-shaped sessions.
pub(crate) fn endpoint_generation_string(generation: &EndpointGeneration) -> String {
    format!(
        "rexgen_{}_{}_{}_{}",
        generation.instance_id, generation.started_at, generation.socket.dev, generation.socket.ino
    )
}

/// Object generation for one block: endpoint generation plus the immutable
/// object ids. (The live view `revision` advances with content, so it is not
/// part of object identity; content binding is the snapshot id's job.)
pub(crate) fn object_generation_string(
    generation: &EndpointGeneration,
    session_id: &str,
    block_id: &str,
) -> String {
    format!(
        "{}:{}:{}",
        endpoint_generation_string(generation),
        session_id,
        block_id
    )
}

/// Generation-bound stable reference for one block, aligned with the tmux
/// slice's `tmux_ref_v1` model: alias, hashed endpoint identity, endpoint
/// generation, session id, block id.
pub(crate) fn terminal_ref_for(
    endpoint: &RexEndpoint,
    generation: &EndpointGeneration,
    session_id: &str,
    block_id: &str,
) -> String {
    format!(
        "rex_ref_v1|{}|{}|{}|{}|{}",
        endpoint.alias,
        endpoint.hashed_endpoint_identity(),
        endpoint_generation_string(generation),
        session_id,
        block_id
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedRexTerminalRef {
    pub backend_instance: String,
    pub endpoint_identity: String,
    pub endpoint_generation: String,
    pub session_id: String,
    pub block_id: String,
}

/// Parse and validate a `rex_ref_v1` reference, splitting it into its five
/// fields. Control characters and malformed fields fail closed; the socket
/// path itself is never present in the ref (only its hash), so it cannot be
/// confused with a raw endpoint path.
pub(crate) fn parse_terminal_ref(raw: &str) -> Result<ParsedRexTerminalRef, RexError> {
    if raw.chars().any(char::is_control) {
        return Err(RexError::new(
            "invalid_target",
            "terminal_ref must not contain control characters",
        ));
    }
    let parts: Vec<&str> = raw.split('|').collect();
    if parts.len() != 6 || parts[0] != "rex_ref_v1" {
        return Err(RexError::new(
            "invalid_target",
            "malformed rex terminal_ref (expected rex_ref_v1|alias|endpoint_identity|endpoint_generation|session_id|block_id)",
        ));
    }
    crate::config::validate_terminal_endpoint_alias(parts[1], "terminals.rex")
        .map_err(|msg| RexError::new("invalid_target", msg))?;
    if !parts[2].starts_with("rex_ep_") || parts[2].len() != "rex_ep_".len() + 16 {
        return Err(RexError::new(
            "invalid_target",
            "malformed endpoint_identity in rex terminal_ref",
        ));
    }
    if !parts[3].starts_with("rexgen_") || parts[3].len() <= "rexgen_".len() {
        return Err(RexError::new(
            "invalid_target",
            "malformed endpoint_generation in rex terminal_ref",
        ));
    }
    if !parts[4].starts_with("session:") || !parts[5].starts_with("block:") {
        return Err(RexError::new(
            "invalid_target",
            "malformed session/block ids in rex terminal_ref",
        ));
    }
    Ok(ParsedRexTerminalRef {
        backend_instance: parts[1].to_owned(),
        endpoint_identity: parts[2].to_owned(),
        endpoint_generation: parts[3].to_owned(),
        session_id: parts[4].to_owned(),
        block_id: parts[5].to_owned(),
    })
}

/// Unified per-endpoint capability matrix for Rex (`run`, unconditional text
/// `send`, and `keys` via `block.event` on runtime-created blocks with durable
/// creation receipts; `kill`, resize, data channel and `exec` remain
/// unsupported).
pub(crate) fn capabilities_json() -> Value {
    json!({
        "list": "supported",
        "get": "supported",
        "read": "supported",
        "search": "supported",
        "run": "supported",
        "send": "supported",
        "keys": "supported",
        "kill": "supported",
        "wait": "supported",
        "events": "supported",
        "label": "supported",
        "put": "supported",
        "send_keys": "unsupported",
        "send_text": "supported",
        "exec": "supported",
        "dispatch_agent": "unsupported",
        "view.format": "supported",
        "view.blob_read": "supported",
    })
}

/// One parsed rex target selector. Canonical forms never collide with human
/// label forms because canonical ids are `session:`/`block:`-prefixed and
/// labels carrying `/` or control characters are refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RexTargetSelector {
    /// `rex:session:<uuid>` (session-wide, search only).
    CanonicalSession { session_id: String },
    /// `rex:session:<uuid>/block:<uuid>`.
    CanonicalBlock {
        session_id: String,
        block_id: String,
    },
    /// `rex:<alias>/<session-label>` (session-wide, search only).
    HumanSession {
        alias: String,
        session_label: String,
    },
    /// `rex:<alias>/<session-label>/<block-label>`, also accepting canonical
    /// `session:`/`block:` components inside the alias-qualified form.
    HumanBlock {
        alias: String,
        session: RexLabelOrId,
        block: RexLabelOrId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RexLabelOrId {
    Id(String),
    Label(String),
}

impl RexLabelOrId {
    fn parse_session(component: &str) -> Result<Self, RexError> {
        if component.starts_with("session:") {
            Ok(RexLabelOrId::Id(component.to_owned()))
        } else {
            Ok(RexLabelOrId::Label(validate_rex_label(
                component,
                "session label",
            )?))
        }
    }

    fn parse_block(component: &str) -> Result<Self, RexError> {
        if component.starts_with("block:") {
            Ok(RexLabelOrId::Id(component.to_owned()))
        } else {
            Ok(RexLabelOrId::Label(validate_rex_label(
                component,
                "block label",
            )?))
        }
    }
}

/// Human labels are exact-match discovery selectors only: bounded, control
/// and slash free, and never empty. Reserved characters in labels mean the
/// caller must use the canonical ids returned by `list`.
fn validate_rex_label(raw: &str, what: &str) -> Result<String, RexError> {
    if raw.is_empty() || raw.len() > 128 || raw.chars().any(char::is_control) {
        return Err(RexError::new(
            "invalid_target",
            format!(
                "rex {what} must be 1-128 bytes and control-free; use canonical ids for reserved names"
            ),
        ));
    }
    Ok(raw.to_owned())
}

/// Parse any rex `target` form accepted by the unified route:
/// canonical `rex:session:<uuid>[/block:<uuid>]` and exact human selectors
/// `rex:<alias>/<session-label>[/<block-label>]`.
pub(crate) fn parse_rex_target_selector(target: &str) -> Result<RexTargetSelector, RexError> {
    if target.chars().any(char::is_control) {
        return Err(RexError::new(
            "invalid_target",
            "target must not contain control characters",
        ));
    }
    let rest = target.strip_prefix("rex:").ok_or_else(|| {
        RexError::new(
            "invalid_target",
            format!("rex target must start with `rex:`: {target:?}"),
        )
    })?;
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.len() {
        1 => {
            let session = parts[0];
            if session.starts_with("session:") {
                Ok(RexTargetSelector::CanonicalSession {
                    session_id: session.to_owned(),
                })
            } else {
                Err(RexError::new(
                    "invalid_target",
                    "unqualified rex target must be canonical `rex:session:<uuid>[/block:<uuid>]`; human selectors require the endpoint alias: `rex:<alias>/<session-label>[/<block-label>]`",
                ))
            }
        }
        2 => {
            if parts[0].starts_with("session:") {
                if !parts[1].starts_with("block:") {
                    return Err(RexError::new(
                        "invalid_target",
                        format!(
                            "canonical rex target block component must be `block:<uuid>`, got {:?}",
                            parts[1]
                        ),
                    ));
                }
                Ok(RexTargetSelector::CanonicalBlock {
                    session_id: parts[0].to_owned(),
                    block_id: parts[1].to_owned(),
                })
            } else {
                let alias = parts[0].to_owned();
                crate::config::validate_terminal_endpoint_alias(&alias, "terminals.rex")
                    .map_err(|msg| RexError::new("invalid_target", msg))?;
                Ok(RexTargetSelector::HumanSession {
                    alias,
                    session_label: validate_rex_label(parts[1], "session label")?,
                })
            }
        }
        3 => {
            if parts[0].starts_with("session:") {
                return Err(RexError::new(
                    "invalid_target",
                    "canonical rex targets have at most two components",
                ));
            }
            let alias = parts[0].to_owned();
            crate::config::validate_terminal_endpoint_alias(&alias, "terminals.rex")
                .map_err(|msg| RexError::new("invalid_target", msg))?;
            Ok(RexTargetSelector::HumanBlock {
                alias,
                session: RexLabelOrId::parse_session(parts[1])?,
                block: RexLabelOrId::parse_block(parts[2])?,
            })
        }
        _ => Err(RexError::new(
            "invalid_target",
            format!("rex target has too many path components: {target:?}"),
        )),
    }
}

/// Relationship between a rex block and a nested tmux pane, serialized into
/// list/read entries. Deliberately a three-state string with evidence:
/// process-tree proof does not exist (the tmux server sits between), so this
/// slice only ever emits `unknown` and nothing ever upgrades it. NEVER use
/// `REX_BLOCK` env leftovers, matching cwd, or matching foreground process
/// names as `confirmed` evidence, and never feed this relation into write or
/// dispatch decisions.
pub(crate) fn nesting_relation_json() -> Value {
    json!({"state": "unknown"})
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
        hello_frame_for_client(api_revision, api_min_revision, CLIENT_NAME, CLIENT_LABEL)
    }

    pub fn hello_frame_for_client(
        api_revision: u64,
        api_min_revision: u64,
        client_name: &str,
        client_label: &str,
    ) -> Result<String, RexError> {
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
                "name": client_name,
                "version": CLIENT_VERSION,
                "label": client_label,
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
        /// Whether the server actually reported `api_revision`, so discovery can
        /// tell a malformed welcome from an explicitly supplied revision.
        pub api_revision_reported: bool,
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
        // Missing revision fields mean revision 0 per the protocol text; the
        // presence flag keeps "absent" distinguishable from an explicit 0.
        let api_revision_reported = value.get("api_revision").is_some();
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
            api_revision_reported,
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
pub fn admit_socket(
    socket_path: &Path,
    endpoint_label: &str,
) -> Result<SocketFingerprint, RexError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let metadata = std::fs::symlink_metadata(socket_path).map_err(|error| {
        RexError::new(
            "endpoint_unavailable",
            format!("rex endpoint '{endpoint_label}' socket is unavailable: {error}"),
        )
        .retryable()
    })?;
    if !metadata.file_type().is_socket() {
        return Err(RexError::new(
            "endpoint_unavailable",
            format!("rex endpoint '{endpoint_label}' exists but is not a socket"),
        ));
    }
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(RexError::new(
            "endpoint_unavailable",
            format!(
                "rex endpoint '{endpoint_label}' socket is owned by uid {}, not the current uid {}; refusing to trust another user's server",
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

/// Discovery-only: a foreign-owned listener behind a same-uid socket file is
/// refused before any protocol traffic.
#[cfg(unix)]
fn verify_peer_uid(stream: &tokio::net::UnixStream) -> Result<(), RexError> {
    let credential = stream.peer_cred().map_err(|error| {
        RexError::new(
            "endpoint_unavailable",
            format!("rex peer credentials unverified: {error}"),
        )
    })?;
    let current_uid = unsafe { libc::geteuid() };
    if credential.uid() != current_uid {
        return Err(RexError::new(
            "endpoint_unavailable",
            format!(
                "rex peer uid {} does not match the current uid {current_uid}; refusing to trust another user's server",
                credential.uid()
            ),
        ));
    }
    Ok(())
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
    #[cfg(test)]
    pub async fn connect(endpoint: &RexEndpoint) -> Result<Self, RexError> {
        let fingerprint = admit_socket(&endpoint.socket_path, &endpoint.alias)?;
        Self::connect_with_fingerprint(endpoint, fingerprint).await
    }

    async fn connect_with_fingerprint(
        endpoint: &RexEndpoint,
        fingerprint: SocketFingerprint,
    ) -> Result<Self, RexError> {
        Self::connect_with_fingerprint_and_client(
            endpoint,
            fingerprint,
            CLIENT_NAME,
            CLIENT_LABEL,
            CONNECT_TIMEOUT,
            false,
        )
        .await
    }

    /// `bounded_candidate_ws` is set by discovery probes, which contact a socket
    /// nobody registered (bounding WebSocket frame buffering). Peer UID and
    /// `(dev, ino)` fingerprint checks run unconditionally for every connection.
    async fn connect_with_fingerprint_and_client(
        endpoint: &RexEndpoint,
        fingerprint: SocketFingerprint,
        client_name: &str,
        client_label: &str,
        timeout: Duration,
        bounded_candidate_ws: bool,
    ) -> Result<Self, RexError> {
        let timeout = timeout.min(CONNECT_TIMEOUT);
        let stream = tokio::time::timeout(timeout, async {
            tokio::net::UnixStream::connect(&endpoint.socket_path).await
        })
        .await
        .map_err(|_| {
            RexError::new(
                "endpoint_unavailable",
                format!("connecting to rex endpoint '{}' timed out", endpoint.alias),
            )
            .retryable()
        })?
        .map_err(|error| {
            RexError::new(
                "endpoint_unavailable",
                format!("connecting to rex endpoint '{}': {error}", endpoint.alias),
            )
            .retryable()
        })?;
        verify_peer_uid(&stream)?;
        if admit_socket(&endpoint.socket_path, &endpoint.alias)? != fingerprint {
            return Err(RexError::new(
                "endpoint_mismatch",
                "rex socket was replaced between admission and connect",
            ));
        }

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

        // Discovery talks to a socket nobody registered: bound what an unverified
        // peer can make us buffer (registered endpoints keep library defaults).
        let ws_config = bounded_candidate_ws.then(|| {
            tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                .max_message_size(Some(CANDIDATE_MAX_MESSAGE_BYTES))
                .max_frame_size(Some(CANDIDATE_MAX_MESSAGE_BYTES))
        });
        let (mut ws, response) = tokio::time::timeout(
            timeout,
            tokio_tungstenite::client_async_with_config(request, stream, ws_config),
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

        let hello = if client_name == CLIENT_NAME && client_label == CLIENT_LABEL {
            wire::hello_frame(API_REVISION, API_MIN_REVISION)?
        } else {
            wire::hello_frame_for_client(API_REVISION, API_MIN_REVISION, client_name, client_label)?
        };
        ws.send(Message::Text(hello.into()))
            .await
            .map_err(|error| {
                RexError::new("connection_lost", format!("sending hello: {error}")).retryable()
            })?;

        let welcome = loop {
            let frame = tokio::time::timeout(timeout, ws.next())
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

        // Discovery contacts a socket nobody registered: a welcome with no
        // `api_revision` at all is unverifiable, while an explicitly supplied
        // revision stays subject to the range check below.
        if bounded_candidate_ws && !welcome.api_revision_reported {
            return Err(RexError::new(
                "protocol_incomplete",
                "rex candidate welcome reports no api_revision",
            ));
        }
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

    async fn call_with_timeout_observing(
        &mut self,
        method: &str,
        payload: Value,
        timeout: Duration,
        watch_target: Option<(&str, &str)>,
    ) -> Result<(Value, Option<&'static str>), RexError> {
        let timeout = timeout.min(REQUEST_TIMEOUT);
        let call_deadline = Instant::now() + timeout;
        self.next_id += 1;
        let id = self.next_id;
        let request_id = format!("control-{id}");
        tokio::time::timeout(
            call_deadline.saturating_duration_since(Instant::now()),
            self.ws.send(Message::Text(
                wire::request_frame(id, method, payload).into(),
            )),
        )
        .await
        .map_err(|_| {
            RexError::new(
                "request_timeout",
                format!("sending {method:?} exceeded deadline"),
            )
            .retryable()
        })?
        .map_err(|error| map_ws_error(&error, "sending request"))?;

        let mut observed_event: Option<&'static str> = None;
        let response = loop {
            let remaining = call_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RexError::new(
                    "request_timeout",
                    format!("method {method:?} did not answer within budget"),
                )
                .retryable());
            }
            let frame = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| {
                    RexError::new(
                        "request_timeout",
                        format!("method {method:?} did not answer within budget"),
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
                    if let Some((session_id, block_id)) = watch_target
                        && observed_event.is_none()
                    {
                        observed_event =
                            inspect_target_lifecycle_event(&text, session_id, block_id);
                    }
                    if let Some(response) = wire::parse_response(&text, &request_id)? {
                        break response;
                    }
                }
                Message::Close(close) => return Err(wire_close_error(close)),
                _ => continue,
            }
        };

        match response {
            wire::Response::Payload(payload) => Ok((payload, observed_event)),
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

    async fn call_mutation(
        &mut self,
        method: &str,
        payload: Value,
        timeout: Duration,
        watch_target: Option<(&str, &str)>,
    ) -> Result<Value, RexWriteError> {
        let timeout = timeout.min(REQUEST_TIMEOUT);
        if timeout.is_zero() {
            return Err(RexWriteError::not_sent(
                "deadline_exceeded",
                format!("overall deadline exceeded before sending {method:?}"),
            ));
        }
        let call_deadline = Instant::now() + timeout;
        self.next_id += 1;
        let id = self.next_id;
        let request_id = format!("control-{id}");
        let encoded = wire::request_frame(id, method, payload);

        // Once transmission starts, any I/O error, close, EOF, timeout, or
        // parse failure leaves server-side application uncertain (`unknown`).
        match tokio::time::timeout(
            call_deadline.saturating_duration_since(Instant::now()),
            self.ws.send(Message::Text(encoded.into())),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                return Err(RexWriteError::unknown(
                    "connection_lost",
                    format!("sending {method:?} failed after write started: {error}"),
                ));
            }
            Err(_) => {
                return Err(RexWriteError::unknown(
                    "request_timeout",
                    format!("sending {method:?} timed out after write started"),
                ));
            }
        }

        let mut observed_event: Option<&'static str> = None;
        let response = loop {
            let remaining = call_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RexWriteError::unknown(
                    "request_timeout",
                    format!("timed out waiting for {method:?} reply; delivery is unknown"),
                ));
            }
            let next_frame = tokio::time::timeout(remaining, self.ws.next()).await;
            let frame = match next_frame {
                Ok(Some(Ok(frame))) => frame,
                Ok(Some(Err(error))) => {
                    return Err(RexWriteError::unknown(
                        "connection_lost",
                        format!("connection failed while waiting for {method:?}: {error}"),
                    ));
                }
                Ok(None) => {
                    return Err(RexWriteError::unknown(
                        "connection_lost",
                        format!("connection closed before {method:?} replied; delivery is unknown"),
                    ));
                }
                Err(_) => {
                    return Err(RexWriteError::unknown(
                        "request_timeout",
                        format!("timed out waiting for {method:?} reply; delivery is unknown"),
                    ));
                }
            };
            match frame {
                Message::Text(text) => {
                    if let Some((session_id, block_id)) = watch_target
                        && observed_event.is_none()
                    {
                        observed_event =
                            inspect_target_lifecycle_event(&text, session_id, block_id);
                    }
                    match wire::parse_response(&text, &request_id) {
                        Ok(Some(response)) => break response,
                        Ok(None) => continue,
                        Err(error) => {
                            return Err(RexWriteError::unknown(
                                "protocol_error",
                                format!(
                                    "malformed frame while waiting for {method:?}: {}",
                                    error.message
                                ),
                            ));
                        }
                    }
                }
                Message::Close(close) => {
                    let close_err = wire_close_error(close);
                    return Err(RexWriteError::unknown(
                        close_err.kind,
                        format!(
                            "connection closed while waiting for {method:?}: {}",
                            close_err.message
                        ),
                    ));
                }
                _ => continue,
            }
        };

        if let Some(event_code) = observed_event {
            return Err(RexWriteError::unknown(
                event_code,
                format!(
                    "target lifecycle event '{event_code}' arrived on the attach connection during {method:?}; delivery is unknown"
                ),
            ));
        }

        match response {
            wire::Response::Payload(payload) => Ok(payload),
            wire::Response::Error {
                code,
                status,
                message,
            } => {
                let details = json!({
                    "server_code": code,
                    "server_status": status,
                    "method": method,
                });
                let definite_not_sent = matches!(
                    code.as_str(),
                    "bad_request"
                        | "method_not_found"
                        | "not_found"
                        | "session_not_found"
                        | "revision_too_low"
                );
                let (kind, _) = kind_for_server_code(&code);
                if definite_not_sent {
                    Err(
                        RexWriteError::not_sent(kind, format!("{method}: {message}"))
                            .with_details(details),
                    )
                } else {
                    Err(RexWriteError::unknown(kind, format!("{method}: {message}"))
                        .with_details(details))
                }
            }
        }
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
#[cfg(test)]
pub struct Probe {
    pub generation: EndpointGeneration,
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
                "rex server primary listener is not the registered unix socket of endpoint '{}' with peer_credentials admission",
                endpoint.alias
            ),
        ));
    }
    Ok(())
}

/// Probe one endpoint: connect, negotiate, read `server.status`, verify the
/// primary listener is exactly the registered Unix socket with
/// `peer_credentials` admission. Anything else is fail-closed.
#[cfg(all(test, unix))]
pub async fn probe(endpoint: &RexEndpoint) -> Result<Probe, RexError> {
    let fingerprint = admit_socket(&endpoint.socket_path, &endpoint.alias)?;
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
    let (instance_id, started_at, _host_id) = result?;
    Ok(Probe {
        generation: EndpointGeneration {
            instance_id,
            started_at,
            socket: fingerprint,
        },
        negotiated_revision,
    })
}

/// Discovery probe for an *unregistered* candidate socket (MP4a): peer-uid check,
/// exactly `hello`/`welcome` and one `server.status`, one absolute deadline over
/// dial/upgrade/status/teardown/fingerprint recheck, and the connection dropped on
/// every path (including a silent peer). `server.status` must come from this exact
/// unix listener with `peer_credentials` admission and carry an instance identity.
/// Nothing is attached, enumerated or read and no token is retained.
#[cfg(all(unix, target_os = "macos"))]
pub fn probe_control_status(
    socket_path: &Path,
    deadline: Instant,
    fingerprint: SocketFingerprint,
) -> Result<u64, &'static str> {
    let endpoint =
        RexEndpoint::new("candidate", socket_path.to_path_buf()).map_err(|error| error.kind)?;
    let path = socket_path.to_path_buf();
    let budget = tokio::time::Instant::from_std(deadline);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "internal")?;
    runtime.block_on(async move {
        tokio::time::timeout_at(budget, async move {
            if Instant::now() >= deadline {
                return Err("request_timeout");
            }
            let mut connection = ControlConnection::connect_with_fingerprint_and_client(
                &endpoint,
                fingerprint,
                CLIENT_NAME,
                CLIENT_LABEL,
                CONNECT_TIMEOUT,
                true,
            )
            .await
            .map_err(|error| error.kind)?;
            let revision = connection.welcome.api_revision;
            let status = connection
                .call("server.status", json!({}))
                .await
                .map_err(|error| error.kind)?;
            let instance_known = status
                .get("instance_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
                && status
                    .get("started_at")
                    .and_then(Value::as_str)
                    .is_some_and(|at| !at.is_empty());
            if !instance_known {
                return Err("protocol_incomplete");
            }
            verify_primary_listener(&status, &endpoint).map_err(|error| error.kind)?;
            // The socket must still be the same object that was admitted.
            if admit_socket(&path, "candidate").map_err(|error| error.kind)? != fingerprint {
                return Err("endpoint_mismatch");
            }
            if Instant::now() >= deadline {
                return Err("request_timeout");
            }
            Ok(revision)
        })
        .await
        .map_err(|_| "request_timeout")?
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
    let fingerprint = admit_socket(&endpoint.socket_path, &endpoint.alias)?;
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
            // tail: budget the head inside what remains. The cap counts in
            // rendered-line space and never returns a trailing terminator,
            // so assembly cannot weld a blank line against the marker's own
            // leading newline.
            let head_budget_lines = params.lines - tail_line_count - 1;
            let kept_head = keep_freshest_lines(head_cut, head_budget_lines);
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

/// Keep the freshest `max_lines` lines of `text` in rendered-line space:
/// trailing line terminators are stripped first (a trailing newline only
/// terminates the last line; it does not draw an extra line). Counting
/// bare `\n` bytes instead would undercount unterminated final lines and
/// let the head exceed its line budget, while keeping them would weld a
/// blank line against the omission marker's own leading newline during
/// assembly. The result never ends with a line terminator.
#[cfg(unix)]
fn keep_freshest_lines(text: &str, max_lines: u64) -> &str {
    if max_lines == 0 {
        return "";
    }
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return "";
    }
    let newlines: Vec<usize> = trimmed
        .bytes()
        .enumerate()
        .filter(|(_, byte)| *byte == b'\n')
        .map(|(index, _)| index)
        .collect();
    // `trimmed` has no trailing terminator, so its line count is exactly
    // newlines + 1, including interior blank lines.
    if (newlines.len() as u64) < max_lines {
        return trimmed;
    }
    &trimmed[newlines[newlines.len() - max_lines as usize] + 1..]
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
#[cfg(all(test, unix))]
pub async fn rex_terminal_readonly_call(
    endpoint: &RexEndpoint,
    operation: &str,
    params: Value,
) -> Value {
    rex_terminal_readonly_call_within(endpoint, operation, params, CALL_TIMEOUT).await
}

/// Deadline-budgeted variant used by the unified router: the aggregate call's
/// shared 15s budget is split across endpoints, so each endpoint receives
/// only its remaining slice — never a fresh full budget that would let the
/// aggregate exceed the shared deadline.
#[cfg(all(test, unix))]
pub(crate) async fn rex_terminal_readonly_call_within(
    endpoint: &RexEndpoint,
    operation: &str,
    params: Value,
    overall: Duration,
) -> Value {
    match rex_terminal_readonly_call_inner(endpoint, operation, params, overall, None).await {
        Ok(value) => value,
        Err(err) => err.to_terminal_json(operation),
    }
}

#[cfg(unix)]
fn rex_session_has_allowed_object(
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
    session_id: &str,
) -> bool {
    let Some(allowed) = allowed_objects else {
        return true;
    };
    let prefix = format!("{session_id}/");
    allowed.iter().any(|entry| entry.starts_with(&prefix))
}

#[cfg(unix)]
fn rex_block_is_allowed(
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
    session_id: &str,
    block_id: &str,
) -> bool {
    let Some(allowed) = allowed_objects else {
        return true;
    };
    allowed.contains(&format!("{session_id}/{block_id}"))
}

#[cfg(unix)]
async fn rex_terminal_readonly_call_inner(
    endpoint: &RexEndpoint,
    operation: &str,
    params: Value,
    overall: Duration,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    let machine = params.get("machine").and_then(Value::as_str);
    let result = match operation {
        // All three read entries enforce the local-machine gate identically;
        // list is not exempt.
        "list" => {
            check_local_only(machine)?;
            tokio::time::timeout(
                overall,
                op_list_with_scope(endpoint, &params, allowed_objects),
            )
            .await
        }
        "read" => {
            tokio::time::timeout(
                overall,
                op_read_with_scope(endpoint, &params, allowed_objects),
            )
            .await
        }
        "search" => {
            tokio::time::timeout(
                overall,
                op_search_with_scope(endpoint, &params, allowed_objects),
            )
            .await
        }
        "view_format" => {
            tokio::time::timeout(
                overall,
                op_view_format_with_scope(endpoint, &params, allowed_objects),
            )
            .await
        }
        "view_blob_read" => {
            tokio::time::timeout(
                overall,
                op_view_blob_read_with_scope(endpoint, &params, allowed_objects),
            )
            .await
        }
        other => return Err(refuse_write(other)),
    };
    match result {
        Ok(inner) => inner,
        Err(_) => Err(RexError::new(
            "deadline_exceeded",
            format!(
                "rex {operation} did not complete within {}s overall deadline",
                overall.as_secs()
            ),
        )
        .retryable()),
    }
}

/// Non-Unix stub: the rex control transport this slice implements is a Unix
/// domain socket. Windows named pipes and ssh/tailnet endpoints are out of
/// contract by design, so non-Unix platforms get one explicit refusal rather
/// than a half-ported client.
#[cfg(all(test, not(unix)))]
pub async fn rex_terminal_readonly_call(
    endpoint: &RexEndpoint,
    operation: &str,
    _params: Value,
) -> Value {
    let _ = endpoint;
    if !matches!(operation, "list" | "read" | "search") {
        return refuse_write(operation).to_terminal_json(operation);
    }
    RexError::new(
        "unsupported",
        "rex read-only adapter requires a Unix domain socket transport; this platform is unsupported",
    )
    .to_terminal_json(operation)
}

/// Non-Unix deadline variant: same explicit refusal as the plain entry.
#[cfg(all(test, not(unix)))]
pub(crate) async fn rex_terminal_readonly_call_within(
    endpoint: &RexEndpoint,
    operation: &str,
    params: Value,
    _overall: Duration,
) -> Value {
    rex_terminal_readonly_call(endpoint, operation, params).await
}

/// Explicit safe refusal: every write-shaped verb (input, write, resize,
/// attach-mutating, close, focus, split, data.connect, own_block, CLI capture,
/// ...) is refused in-process before any network traffic. Keeping this a
/// first-class helper makes the refusal testable and greppable.
pub fn refuse_write(verb: &str) -> RexError {
    RexError::new(
        "write_refused",
        format!(
            "the terminal backends are strictly read-only in this slice; refusing {verb:?}. Writes, input, resize, attach-mutation, data channels and CLI capture are out of contract"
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
            "cross_machine_unsupported",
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

#[cfg(all(test, unix))]
async fn op_list(endpoint: &RexEndpoint, params: &Value) -> Result<Value, RexError> {
    op_list_with_scope(endpoint, params, None).await
}

#[cfg(unix)]
async fn op_list_with_scope(
    endpoint: &RexEndpoint,
    params: &Value,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let mut session = open_read_session(endpoint).await?;
    let result = op_list_inner(endpoint, &mut session, allowed_objects).await;
    session.close().await;
    result
}

#[cfg(unix)]
async fn op_list_inner(
    endpoint: &RexEndpoint,
    session: &mut ReadSession,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    let sessions = session.list_sessions().await?;
    let sessions_total = sessions.len();
    let session_cap_hit = allowed_objects.is_none() && sessions_total > MAX_SESSIONS_PER_ENDPOINT;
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
    let candidate_sessions: Vec<&Value> = sessions
        .iter()
        .filter(|entry| {
            let sid = entry
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            !sid.is_empty() && rex_session_has_allowed_object(allowed_objects, sid)
        })
        .collect();
    let visible_sessions_total = candidate_sessions.len();
    let filtered_session_cap_hit =
        allowed_objects.is_some() && visible_sessions_total > MAX_SESSIONS_PER_ENDPOINT;
    for session_entry in candidate_sessions
        .into_iter()
        .take(MAX_SESSIONS_PER_ENDPOINT)
    {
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
            let block_id = block
                .get("block_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if !rex_block_is_allowed(allowed_objects, &session_id, &block_id) {
                continue;
            }
            if total_blocks >= MAX_BLOCKS_PER_ENDPOINT || total_blocks >= MAX_BLOCKS_GLOBAL {
                block_cap_hit = true;
                break;
            }
            total_blocks += 1;
            let block_json = json!({
                "block_id": block_id,
                "label": block.get("label").cloned().unwrap_or(Value::Null),
                "creator_name": block.get("creator_name").cloned().unwrap_or(Value::Null),
                "flavor": block.get("flavor").cloned().unwrap_or(Value::Null),
                "placement": block.get("placement").cloned().unwrap_or(Value::Null),
                "window_id": block.get("window_id").cloned().unwrap_or(Value::Null),
                "canonical": canonical_address(&session_id, &block_id),
                "terminal_ref": terminal_ref_for(endpoint, &session.generation, &session_id, &block_id),
                "revision": revision,
                "is_terminal": block.get("creator_name").and_then(Value::as_str) == Some(TERMINAL_CREATOR),
                "nesting": nesting_relation_json(),
            });
            out_blocks.push(block_json);
        }
        // Hitting the block cap inside this session means every later
        // session would enumerate to nothing; stop the enumeration here.
        if allowed_objects.is_none() || !out_blocks.is_empty() {
            out_sessions.push(json!({
                "session_id": session_id,
                "label": session_entry.get("label").cloned().unwrap_or(Value::Null),
                "revision": revision,
                "active_window_id": view.get("active_window_id").cloned().unwrap_or(Value::Null),
                "blocks": out_blocks,
            }));
        }
        if block_cap_hit {
            break;
        }
    }
    Ok(json!({
        "ok": true,
        "runtime": "rex",
        "fallback_allowed": false,
        "backend_instance": endpoint.alias,
        "endpoint_identity": endpoint.hashed_endpoint_identity(),
        "hashed_endpoint_identity": endpoint.hashed_endpoint_identity(),
        "endpoint_generation": generation_json(&session.generation),
        "endpoint_generation_string": endpoint_generation_string(&session.generation),
        "host_id": session.host_id,
        "negotiated_revision": session.negotiated_revision,
        "sessions": out_sessions,
        "truncated": session_cap_hit || filtered_session_cap_hit || block_cap_hit,
        "sessions_total": if allowed_objects.is_some() { visible_sessions_total } else { sessions_total },
        "capabilities": capabilities_json(),
        "caps": {
            "max_blocks_per_endpoint": MAX_BLOCKS_PER_ENDPOINT,
            "max_blocks_global": MAX_BLOCKS_GLOBAL,
        },
    }))
}

// ---------------------------------------------------------------------------
/// Raw deadline-budgeted entrypoint for the unified router. Unlike
/// `rex_terminal_readonly_call_within` it keeps `Result` so the aggregate
/// merger can combine success payloads instead of flattening already-shaped
/// errors.
#[cfg(unix)]
pub(crate) async fn rex_terminal_call_result_with_scope(
    endpoint: &RexEndpoint,
    operation: &str,
    params: Value,
    overall: Duration,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    rex_terminal_readonly_call_inner(endpoint, operation, params, overall, allowed_objects).await
}

// ---------------------------------------------------------------------------
// Unified target resolution (Slice B wiring)
// ---------------------------------------------------------------------------

/// A fully resolved rex object within one opened read session: canonical ids
/// plus the pinned view revision. Resolution is exact or fails — a label that
/// matches zero or many objects is never silently approximated.
#[cfg(unix)]
pub(crate) struct ResolvedRexTarget {
    pub session_id: String,
    pub block_id: Option<String>,
    /// The live `session.list_blocks` entry for `block_id`, carried from
    /// resolution so block targets are validated without a second roundtrip.
    pub block: Option<Value>,
    pub revision: u64,
}

#[cfg(unix)]
pub(crate) fn validate_expected_generation(
    session: &ReadSession,
    expected_generation: Option<&str>,
    object_session_id: Option<&str>,
    object_block_id: Option<&str>,
) -> Result<(), RexError> {
    let Some(expected) = expected_generation else {
        return Ok(());
    };
    let endpoint_gen = endpoint_generation_string(&session.generation);
    if expected == endpoint_gen {
        return Ok(());
    }
    if let (Some(session_id), Some(block_id)) = (object_session_id, object_block_id)
        && expected == object_generation_string(&session.generation, session_id, block_id)
    {
        return Ok(());
    }
    Err(RexError::new(
        "stale_target",
        "expected_generation does not match the live rex endpoint/block generation (server restarted or object replaced)",
    ))
}

/// Resolve one session id (canonical) or label (exact, unique) against the
/// live server.
#[cfg(unix)]
async fn resolve_session_id(
    session: &mut ReadSession,
    selector: &RexLabelOrId,
) -> Result<String, RexError> {
    match selector {
        RexLabelOrId::Id(session_id) => {
            let sessions = session.list_sessions().await?;
            if sessions
                .iter()
                .any(|entry| entry.get("session_id").and_then(Value::as_str) == Some(session_id))
            {
                Ok(session_id.clone())
            } else {
                Err(RexError::new(
                    "target_not_found",
                    format!("session {session_id} does not exist on this rex endpoint"),
                ))
            }
        }
        RexLabelOrId::Label(label) => {
            let sessions = session.list_sessions().await?;
            let matched: Vec<&Value> = sessions
                .iter()
                .filter(|entry| entry.get("label").and_then(Value::as_str) == Some(label.as_str()))
                .collect();
            match matched.len() {
                0 => Err(RexError::new(
                    "target_not_found",
                    format!("no session with label {label:?} on this rex endpoint"),
                )),
                1 => Ok(matched[0]
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()),
                _ => Err(RexError::new(
                    "ambiguous_target",
                    format!(
                        "session label {label:?} matches {} sessions; use the canonical id returned by terminal.list",
                        matched.len()
                    ),
                )),
            }
        }
    }
}

/// Canonical id of a resolved `session.list_blocks` entry. A block selector
/// always yields `Some(..)` — only session-only selectors leave `block_id`
/// `None`, which search reads as session-wide scope.
#[cfg(unix)]
fn block_id_of(block: &Value) -> String {
    block
        .get("block_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Resolve one block id or label inside `session_id`, returning its live block
/// entry. Labels must match exactly one block; canonical ids must exist in the
/// session.
#[cfg(unix)]
async fn resolve_block(
    session: &mut ReadSession,
    session_id: &str,
    selector: &RexLabelOrId,
) -> Result<Value, RexError> {
    let blocks = session.list_blocks(session_id).await?;
    match selector {
        RexLabelOrId::Id(block_id) => blocks
            .into_iter()
            .find(|b| b.get("block_id").and_then(Value::as_str) == Some(block_id.as_str()))
            .ok_or_else(|| {
                RexError::new(
                    "target_not_found",
                    format!("block {block_id} is not in session {session_id}"),
                )
            }),
        RexLabelOrId::Label(label) => {
            let matched: Vec<&Value> = blocks
                .iter()
                .filter(|b| b.get("label").and_then(Value::as_str) == Some(label.as_str()))
                .collect();
            match matched.len() {
                0 => Err(RexError::new(
                    "target_not_found",
                    format!("no block with label {label:?} in session {session_id}"),
                )),
                1 => Ok(matched[0].clone()),
                _ => Err(RexError::new(
                    "ambiguous_target",
                    format!(
                        "block label {label:?} matches {} blocks in session {session_id}; use the canonical id returned by terminal.list",
                        matched.len()
                    ),
                )),
            }
        }
    }
}

/// Resolve `target`/`terminal_ref` params of one read or search call inside
/// this endpoint. `terminal_ref` generation checking happens here: the ref
/// binds endpoint generation + immutable ids, and anything that no longer
/// matches live state is `stale_target` — never a silent re-read.
#[cfg(unix)]
pub(crate) async fn resolve_rex_target(
    endpoint: &RexEndpoint,
    session: &mut ReadSession,
    object: &serde_json::Map<String, Value>,
    require_block: bool,
) -> Result<ResolvedRexTarget, RexError> {
    let raw_terminal_ref = object
        .get("terminal_ref")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let raw_target = object
        .get("target")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if raw_terminal_ref.is_none() && raw_target.is_none() {
        return Err(RexError::new(
            "invalid_params",
            "requires 'target' (e.g. 'rex:session:<uuid>/block:<uuid>') or 'terminal_ref'",
        ));
    }

    if let Some(raw_ref) = raw_terminal_ref {
        let parsed = parse_terminal_ref(raw_ref)?;
        if parsed.backend_instance != endpoint.alias {
            return Err(RexError::new(
                "invalid_params",
                "terminal_ref belongs to a different rex endpoint alias",
            ));
        }
        if parsed.endpoint_identity != endpoint.hashed_endpoint_identity() {
            return Err(RexError::new(
                "stale_target",
                "terminal_ref endpoint_identity no longer matches registered endpoint",
            ));
        }
        if parsed.endpoint_generation != endpoint_generation_string(&session.generation) {
            return Err(RexError::new(
                "stale_target",
                "rex server generation changed since terminal_ref was issued (server restarted or recreated)",
            ));
        }
        // Generation and identity checks above passed: at this point a missing
        // block is positive proof of absence within the verified generation,
        // so `target_not_found` must surface unchanged — rewriting it to
        // `stale_target` would hide confirmed removal from terminal.events.
        let block = resolve_block(
            session,
            &parsed.session_id,
            &RexLabelOrId::Id(parsed.block_id.clone()),
        )
        .await?;
        // A canonical target supplied alongside the ref must agree with it,
        // never be silently ignored.
        if let Some(target) = raw_target {
            let canonical = canonical_address(&parsed.session_id, &parsed.block_id);
            if target != canonical {
                return Err(RexError::new(
                    "invalid_params",
                    format!("target {target:?} conflicts with terminal_ref object {canonical:?}"),
                ));
            }
        }
        let view = session.session_view(&parsed.session_id).await?;
        let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
        return Ok(ResolvedRexTarget {
            session_id: parsed.session_id,
            block_id: Some(block_id_of(&block)),
            block: Some(block),
            revision,
        });
    }

    let selector = parse_rex_target_selector(raw_target.expect("target present"))?;
    match selector {
        RexTargetSelector::CanonicalSession { session_id } => {
            if require_block {
                return Err(RexError::new(
                    "invalid_target",
                    "read requires a block component: rex:session:<uuid>/block:<uuid>",
                ));
            }
            let session_id = resolve_session_id(session, &RexLabelOrId::Id(session_id)).await?;
            let view = session.session_view(&session_id).await?;
            let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
            Ok(ResolvedRexTarget {
                session_id,
                block_id: None,
                block: None,
                revision,
            })
        }
        RexTargetSelector::CanonicalBlock {
            session_id,
            block_id,
        } => {
            let session_id = resolve_session_id(session, &RexLabelOrId::Id(session_id)).await?;
            let block = resolve_block(session, &session_id, &RexLabelOrId::Id(block_id)).await?;
            let view = session.session_view(&session_id).await?;
            let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
            Ok(ResolvedRexTarget {
                session_id,
                block_id: Some(block_id_of(&block)),
                block: Some(block),
                revision,
            })
        }
        RexTargetSelector::HumanSession {
            alias,
            session_label,
        } => {
            if require_block {
                return Err(RexError::new(
                    "invalid_target",
                    "read requires a block component: rex:<alias>/<session-label>/<block-label>",
                ));
            }
            if alias != endpoint.alias {
                return Err(RexError::new(
                    "invalid_params",
                    format!(
                        "target alias {alias:?} does not match selected rex endpoint {:?}",
                        endpoint.alias
                    ),
                ));
            }
            let session_id =
                resolve_session_id(session, &RexLabelOrId::Label(session_label)).await?;
            let view = session.session_view(&session_id).await?;
            let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
            Ok(ResolvedRexTarget {
                session_id,
                block_id: None,
                block: None,
                revision,
            })
        }
        RexTargetSelector::HumanBlock {
            alias,
            session: session_selector,
            block: block_selector,
        } => {
            if alias != endpoint.alias {
                return Err(RexError::new(
                    "invalid_params",
                    format!(
                        "target alias {alias:?} does not match selected rex endpoint {:?}",
                        endpoint.alias
                    ),
                ));
            }
            let session_id = resolve_session_id(session, &session_selector).await?;
            let block = resolve_block(session, &session_id, &block_selector).await?;
            let view = session.session_view(&session_id).await?;
            let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
            Ok(ResolvedRexTarget {
                session_id,
                block_id: Some(block_id_of(&block)),
                block: Some(block),
                revision,
            })
        }
    }
}

#[cfg(all(test, unix))]
async fn op_read(endpoint: &RexEndpoint, params: &Value) -> Result<Value, RexError> {
    op_read_with_scope(endpoint, params, None).await
}

#[cfg(unix)]
async fn op_read_with_scope(
    endpoint: &RexEndpoint,
    params: &Value,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let object = params.as_object().cloned().unwrap_or_default();
    let read_params = clamp_read_params(
        params.get("max_bytes").and_then(Value::as_u64),
        params.get("lines").and_then(Value::as_u64),
    );
    let expected_generation = params
        .get("expected_generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());

    let mut session = open_read_session(endpoint).await?;
    let result = async {
        let target = resolve_rex_target(endpoint, &mut session, &object, true).await?;
        let (block_id, block) = match (target.block_id.clone(), target.block) {
            (Some(block_id), Some(block)) => (block_id, block),
            _ => {
                return Err(RexError::new(
                    "invalid_target",
                    "read requires a block component: rex:session:<uuid>/block:<uuid>",
                ));
            }
        };
        if !rex_block_is_allowed(allowed_objects, &target.session_id, &block_id) {
            return Err(RexError::new(
                "remote_object_not_allowed",
                format!(
                    "remote caller is not allowed to read object '{}/{}' on endpoint '{}'",
                    target.session_id, block_id, endpoint.alias
                ),
            ));
        }
        validate_expected_generation(
            &session,
            expected_generation,
            Some(&target.session_id),
            Some(&block_id),
        )?;
        // A non-terminal block (e.g. the Onboarding block) has no `format`
        // method: calling it there only answers a misleading "method not
        // found". Refuse it exactly like the write path, before any
        // block.method roundtrip.
        ensure_terminal_block(&block_id, &block)?;
        let read = read_block_bounded(
            &mut session,
            &target.session_id,
            &block_id,
            target.revision,
            read_params,
        )
        .await?;
        let canonical = canonical_address(&target.session_id, &block_id);
        Ok(json!({
            "ok": true,
            "runtime": "rex",
            "fallback_allowed": false,
            "backend_instance": endpoint.alias,
            "endpoint_identity": endpoint.hashed_endpoint_identity(),
            "endpoint_generation": generation_json(&session.generation),
            "endpoint_generation_string": endpoint_generation_string(&session.generation),
            "pane_id": block_id,
            "target": canonical,
            "terminal_ref": terminal_ref_for(endpoint, &session.generation, &target.session_id, &block_id),
            "identity": {
                "backend_kind": "rex",
                "backend_instance": endpoint.alias,
                "endpoint_identity": endpoint.hashed_endpoint_identity(),
                "endpoint_generation": endpoint_generation_string(&session.generation),
                "object_id": block_id,
                "object_generation": object_generation_string(&session.generation, &target.session_id, &block_id),
            },
            "text": read.content.clone(),
            "content": read.content,
            "format": "text",
            "plain_text": true,
            "status": if read.truncated { "truncated" } else { "complete" },
            "complete": !read.truncated,
            "truncated": read.truncated,
            "omitted_middle": read.omitted_middle,
            "total_bytes": read.total_bytes,
            "bytes_returned": read.head_bytes + read.tail_bytes,
            "head_bytes": read.head_bytes,
            "tail_bytes": read.tail_bytes,
            "max_bytes": read_params.max_bytes,
            "lines_requested": read_params.lines,
            "revision": target.revision,
            "snapshot_id": read.snapshot_id,
            "nesting": nesting_relation_json(),
            "capabilities": capabilities_json(),
        }))
    }
    .await;
    session.close().await;
    result
}

#[cfg(unix)]
fn truncate_utf8_bytes(text: &str, budget: usize) -> &str {
    if text.len() <= budget {
        return text;
    }
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(unix)]
fn extract_rex_endpoint_gen_prefix(raw: &str) -> &str {
    raw.split_once(":session:")
        .map_or(raw, |(prefix, _)| prefix)
}

#[cfg(unix)]
fn parse_view_max_bytes(object: &serde_json::Map<String, Value>) -> Result<u64, RexError> {
    match object.get("max_bytes") {
        None | Some(Value::Null) => Ok(DEFAULT_READ_BYTES),
        Some(value) => {
            let Some(n) = value.as_u64() else {
                return Err(RexError::new(
                    "invalid_params",
                    format!("max_bytes must be an integer in 1..={MAX_READ_BYTES}"),
                ));
            };
            if !(1..=MAX_READ_BYTES).contains(&n) {
                return Err(RexError::new(
                    "invalid_params",
                    format!("max_bytes must be an integer in 1..={MAX_READ_BYTES}"),
                ));
            }
            Ok(n)
        }
    }
}

#[cfg(unix)]
fn parse_view_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, RexError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(RexError::new(
            "invalid_params",
            format!("{key} must be a boolean"),
        )),
    }
}

/// Zero-connection pre-flight generation & allowlist check for `terminal.view.*`.
/// Rejects invalid prefixes, conflicting `terminal_ref` vs `expected_generation`,
/// mismatched `endpoint_identity`, and stale socket `dev`/`ino` fingerprints via
/// `admit_socket` (`lstat` only) before opening any WebSocket connection.
#[cfg(unix)]
fn precheck_rex_view_generation(
    endpoint: &RexEndpoint,
    object: &serde_json::Map<String, Value>,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<(), RexError> {
    let raw_terminal_ref = object
        .get("terminal_ref")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let raw_target = object
        .get("target")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let expected_generation = object
        .get("expected_generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());

    if raw_terminal_ref.is_none() && raw_target.is_none() {
        return Err(RexError::new(
            "invalid_params",
            "requires 'target' (e.g. 'rex:session:<uuid>/block:<uuid>') or 'terminal_ref'",
        ));
    }
    if let Some(expected) = expected_generation
        && !expected.starts_with("rexgen_")
    {
        return Err(RexError::new(
            "invalid_params",
            "expected_generation for Rex must start with 'rexgen_'",
        ));
    }

    let parsed_ref = if let Some(raw_ref) = raw_terminal_ref {
        let parsed = parse_terminal_ref(raw_ref)?;
        if parsed.backend_instance != endpoint.alias {
            return Err(RexError::new(
                "invalid_params",
                "terminal_ref belongs to a different rex endpoint alias",
            ));
        }
        if parsed.endpoint_identity != endpoint.hashed_endpoint_identity() {
            return Err(RexError::new(
                "stale_target",
                "terminal_ref endpoint_identity no longer matches registered endpoint",
            ));
        }
        if let Some(expected) = expected_generation {
            let ref_obj_gen = format!(
                "{}:{}:{}",
                parsed.endpoint_generation, parsed.session_id, parsed.block_id
            );
            if expected != parsed.endpoint_generation && expected != ref_obj_gen {
                return Err(RexError::new(
                    "stale_target",
                    "expected_generation does not match terminal_ref endpoint/block generation",
                ));
            }
        }
        if !rex_block_is_allowed(allowed_objects, &parsed.session_id, &parsed.block_id) {
            return Err(RexError::new(
                "remote_object_not_allowed",
                format!(
                    "remote caller is not allowed to read object '{}/{}' on endpoint '{}'",
                    parsed.session_id, parsed.block_id, endpoint.alias
                ),
            ));
        }
        Some(parsed)
    } else {
        None
    };

    if let Some(raw_target) = raw_target {
        match parse_rex_target_selector(raw_target)? {
            RexTargetSelector::CanonicalSession { .. } | RexTargetSelector::HumanSession { .. } => {
                return Err(RexError::new(
                    "invalid_target",
                    "view requires a block target: rex:session:<uuid>/block:<uuid>",
                ));
            }
            RexTargetSelector::HumanBlock { alias, .. } => {
                if alias != endpoint.alias {
                    return Err(RexError::new(
                        "invalid_params",
                        format!(
                            "target alias {alias:?} does not match selected rex endpoint {:?}",
                            endpoint.alias
                        ),
                    ));
                }
            }
            RexTargetSelector::CanonicalBlock {
                session_id,
                block_id,
            } => {
                if let Some(parsed) = parsed_ref.as_ref()
                    && (parsed.session_id != session_id || parsed.block_id != block_id)
                {
                    return Err(RexError::new(
                        "invalid_params",
                        format!(
                            "target {:?} conflicts with terminal_ref object {:?}",
                            canonical_address(&session_id, &block_id),
                            canonical_address(&parsed.session_id, &parsed.block_id)
                        ),
                    ));
                }
                if let Some(expected) = expected_generation
                    && expected.contains(":session:")
                    && !expected.ends_with(&format!(":{session_id}:{block_id}"))
                {
                    return Err(RexError::new(
                        "stale_target",
                        "expected_generation object does not match target block",
                    ));
                }
                if !rex_block_is_allowed(allowed_objects, &session_id, &block_id) {
                    return Err(RexError::new(
                        "remote_object_not_allowed",
                        format!(
                            "remote caller is not allowed to read object '{session_id}/{block_id}' on endpoint '{}'",
                            endpoint.alias
                        ),
                    ));
                }
            }
        }
    }

    let fingerprint = admit_socket(&endpoint.socket_path, &endpoint.alias)?;
    let suffix = format!("_{}_{}", fingerprint.dev, fingerprint.ino);
    if let Some(parsed) = parsed_ref.as_ref()
        && !parsed.endpoint_generation.ends_with(&suffix)
    {
        return Err(RexError::new(
            "stale_target",
            "rex server generation changed since terminal_ref was issued (socket fingerprint mismatch)",
        ));
    }
    if let Some(expected) = expected_generation
        && !extract_rex_endpoint_gen_prefix(expected).ends_with(&suffix)
    {
        return Err(RexError::new(
            "stale_target",
            "expected_generation does not match the live rex endpoint generation (socket fingerprint mismatch)",
        ));
    }
    Ok(())
}

/// Post-hello generation check before `resolve_rex_target` / `session.list_blocks`
/// / `block.method` so a drifted `instance_id` or `started_at` on the same
/// socket inode fails before any block enumeration or body read.
#[cfg(unix)]
fn precheck_live_session_generation(
    session: &ReadSession,
    object: &serde_json::Map<String, Value>,
) -> Result<(), RexError> {
    let live_ep_gen = endpoint_generation_string(&session.generation);
    if let Some(raw_ref) = object
        .get("terminal_ref")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        let parsed = parse_terminal_ref(raw_ref)?;
        if parsed.endpoint_generation != live_ep_gen {
            return Err(RexError::new(
                "stale_target",
                "rex server generation changed since terminal_ref was issued (server restarted or recreated)",
            ));
        }
    }
    if let Some(expected) = object
        .get("expected_generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        && extract_rex_endpoint_gen_prefix(expected) != live_ep_gen
    {
        return Err(RexError::new(
            "stale_target",
            "expected_generation does not match the live rex endpoint generation (server restarted or object replaced)",
        ));
    }
    Ok(())
}

#[cfg(unix)]
async fn op_view_format_with_scope(
    endpoint: &RexEndpoint,
    params: &Value,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let object = params.as_object().cloned().unwrap_or_default();
    let content_format = match object.get("format").and_then(Value::as_str) {
        Some(fmt @ ("html" | "vt")) => fmt,
        _ => {
            return Err(RexError::new(
                "invalid_params",
                "herdr_mcp.terminal.view.format requires 'format' to be 'html' or 'vt'",
            ));
        }
    };
    let max_bytes = parse_view_max_bytes(&object)?;
    let trim = parse_view_bool(&object, "trim", true)?;
    let unwrap = parse_view_bool(&object, "unwrap", true)?;
    let expected_generation = object
        .get("expected_generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());

    precheck_rex_view_generation(endpoint, &object, allowed_objects)?;

    let mut session = open_read_session(endpoint).await?;
    let result = async {
        precheck_live_session_generation(&session, &object)?;
        let target = resolve_rex_target(endpoint, &mut session, &object, true).await?;
        let (block_id, block) = match (target.block_id.clone(), target.block) {
            (Some(block_id), Some(block)) => (block_id, block),
            _ => {
                return Err(RexError::new(
                    "invalid_target",
                    "view.format requires a block component: rex:session:<uuid>/block:<uuid>",
                ));
            }
        };
        if !rex_block_is_allowed(allowed_objects, &target.session_id, &block_id) {
            return Err(RexError::new(
                "remote_object_not_allowed",
                format!(
                    "remote caller is not allowed to read object '{}/{}' on endpoint '{}'",
                    target.session_id, block_id, endpoint.alias
                ),
            ));
        }
        validate_expected_generation(
            &session,
            expected_generation,
            Some(&target.session_id),
            Some(&block_id),
        )?;
        ensure_terminal_block(&block_id, &block)?;

        let head_cap = max_bytes.min(SERVER_MAX_FORMAT_BYTES);
        let reply = session
            .block_method(
                &target.session_id,
                &block_id,
                "format",
                json!({
                    "format": content_format,
                    "max_bytes": head_cap,
                    "trim": trim,
                    "unwrap": unwrap,
                }),
            )
            .await?;

        let raw_content = reply
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RexError::new("protocol_error", "format reply carries no content string")
            })?;
        let total_bytes = reply
            .get("total")
            .and_then(Value::as_u64)
            .unwrap_or(raw_content.len() as u64);
        let blob_id = reply.get("id").and_then(Value::as_u64);
        let content = truncate_utf8_bytes(raw_content, max_bytes as usize).to_string();
        let bytes_returned = content.len() as u64;
        let client_clipped = content.len() < raw_content.len();
        let wire_eof = reply.get("eof").and_then(Value::as_bool);

        let (truncated, complete, eof, next_offset) = if blob_id.is_some() {
            (true, false, false, Some(bytes_returned))
        } else if client_clipped || wire_eof == Some(false) || bytes_returned < total_bytes {
            (true, false, false, None)
        } else {
            (false, true, true, None)
        };

        let snapshot = snapshot_id(
            &session.generation,
            &target.session_id,
            &block_id,
            target.revision,
            &content,
        );
        let canonical = canonical_address(&target.session_id, &block_id);
        let obj_gen = object_generation_string(&session.generation, &target.session_id, &block_id);
        let terminal_ref =
            terminal_ref_for(endpoint, &session.generation, &target.session_id, &block_id);

        Ok(json!({
            "ok": true,
            "runtime": "rex",
            "fallback_allowed": false,
            "backend_instance": endpoint.alias,
            "endpoint_identity": endpoint.hashed_endpoint_identity(),
            "endpoint_generation": generation_json(&session.generation),
            "endpoint_generation_string": endpoint_generation_string(&session.generation),
            "object_generation": obj_gen,
            "pane_id": block_id,
            "target": canonical,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "rex",
                "backend_instance": endpoint.alias,
                "endpoint_identity": endpoint.hashed_endpoint_identity(),
                "endpoint_generation": endpoint_generation_string(&session.generation),
                "object_id": block_id,
                "object_generation": obj_gen,
            },
            "plain_text": false,
            "format": content_format,
            "content_format": content_format,
            "content": content,
            "status": if truncated { "truncated" } else { "complete" },
            "complete": complete,
            "truncated": truncated,
            "eof": eof,
            "blob_id": blob_id,
            "next_offset": next_offset,
            "total_bytes": total_bytes,
            "bytes_returned": bytes_returned,
            "max_bytes": max_bytes,
            "trim": trim,
            "unwrap": unwrap,
            "revision": target.revision,
            "snapshot_id": snapshot,
            "nesting": nesting_relation_json(),
            "capabilities": capabilities_json(),
        }))
    }
    .await;
    session.close().await;
    result
}

#[cfg(unix)]
async fn op_view_blob_read_with_scope(
    endpoint: &RexEndpoint,
    params: &Value,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let object = params.as_object().cloned().unwrap_or_default();
    let blob_id = object
        .get("blob_id")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            RexError::new(
                "invalid_params",
                "herdr_mcp.terminal.view.blob_read requires a non-negative integer 'blob_id'",
            )
        })?;
    let offset = match object.get("offset") {
        None | Some(Value::Null) => 0,
        Some(value) => value.as_u64().ok_or_else(|| {
            RexError::new("invalid_params", "offset must be a non-negative integer")
        })?,
    };
    let max_bytes = parse_view_max_bytes(&object)?;
    let expected_generation = object
        .get("expected_generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());

    precheck_rex_view_generation(endpoint, &object, allowed_objects)?;

    let mut session = open_read_session(endpoint).await?;
    let result = async {
        precheck_live_session_generation(&session, &object)?;
        let target = resolve_rex_target(endpoint, &mut session, &object, true).await?;
        let (block_id, block) = match (target.block_id.clone(), target.block) {
            (Some(block_id), Some(block)) => (block_id, block),
            _ => {
                return Err(RexError::new(
                    "invalid_target",
                    "view.blob_read requires a block component: rex:session:<uuid>/block:<uuid>",
                ));
            }
        };
        if !rex_block_is_allowed(allowed_objects, &target.session_id, &block_id) {
            return Err(RexError::new(
                "remote_object_not_allowed",
                format!(
                    "remote caller is not allowed to read object '{}/{}' on endpoint '{}'",
                    target.session_id, block_id, endpoint.alias
                ),
            ));
        }
        validate_expected_generation(
            &session,
            expected_generation,
            Some(&target.session_id),
            Some(&block_id),
        )?;
        ensure_terminal_block(&block_id, &block)?;

        let reply = session
            .block_method(
                &target.session_id,
                &block_id,
                "blob_read",
                json!({
                    "id": blob_id,
                    "offset": offset,
                    "max_bytes": max_bytes,
                }),
            )
            .await
            .map_err(|error| {
                if error.kind == "unsupported" {
                    RexError::new(
                        "unsupported",
                        "rex server does not support blob_read for paginated view reads; refusing to guess",
                    )
                } else {
                    error
                }
            })?;

        let raw_data = reply
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RexError::new("protocol_error", "blob_read reply carries no data string")
            })?;
        let data = truncate_utf8_bytes(raw_data, max_bytes as usize).to_string();
        let bytes_returned = data.len() as u64;
        let client_clipped = data.len() < raw_data.len();
        let total_bytes = reply.get("total").and_then(Value::as_u64);
        let wire_eof = reply.get("eof").and_then(Value::as_bool);

        let eof = if client_clipped {
            false
        } else {
            wire_eof.unwrap_or_else(|| {
                total_bytes.is_some_and(|total| offset.saturating_add(bytes_returned) >= total)
            })
        };
        let complete = eof;
        let truncated = !eof;
        let next_offset = if eof {
            None
        } else {
            Some(offset.saturating_add(bytes_returned))
        };

        let snapshot = snapshot_id(
            &session.generation,
            &target.session_id,
            &block_id,
            target.revision,
            &data,
        );
        let canonical = canonical_address(&target.session_id, &block_id);
        let obj_gen = object_generation_string(&session.generation, &target.session_id, &block_id);
        let terminal_ref =
            terminal_ref_for(endpoint, &session.generation, &target.session_id, &block_id);

        Ok(json!({
            "ok": true,
            "runtime": "rex",
            "fallback_allowed": false,
            "backend_instance": endpoint.alias,
            "endpoint_identity": endpoint.hashed_endpoint_identity(),
            "endpoint_generation": generation_json(&session.generation),
            "endpoint_generation_string": endpoint_generation_string(&session.generation),
            "object_generation": obj_gen,
            "pane_id": block_id,
            "target": canonical,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "rex",
                "backend_instance": endpoint.alias,
                "endpoint_identity": endpoint.hashed_endpoint_identity(),
                "endpoint_generation": endpoint_generation_string(&session.generation),
                "object_id": block_id,
                "object_generation": obj_gen,
            },
            "plain_text": false,
            "blob_id": blob_id,
            "offset": offset,
            "next_offset": next_offset,
            "data": data,
            "content": data,
            "bytes_returned": bytes_returned,
            "max_bytes": max_bytes,
            "total_bytes": total_bytes,
            "eof": eof,
            "complete": complete,
            "truncated": truncated,
            "status": if truncated { "truncated" } else { "complete" },
            "revision": target.revision,
            "snapshot_id": snapshot,
            "nesting": nesting_relation_json(),
            "capabilities": capabilities_json(),
        }))
    }
    .await;
    session.close().await;
    result
}

/// Read-only single-block metadata resolution for `hm get` on a registered Rex
/// endpoint. Reuses `open_read_session`, `resolve_rex_target`, and
/// `validate_expected_generation` without reading block output bodies.
#[cfg(unix)]
pub(crate) async fn get_single_block(
    endpoint: &RexEndpoint,
    params: &Value,
    overall: Duration,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let object = params.as_object().cloned().unwrap_or_default();
    let expected_generation = params
        .get("expected_generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());

    let fut = async {
        let mut session = open_read_session(endpoint).await?;
        let result = async {
            let target = resolve_rex_target(endpoint, &mut session, &object, true).await?;
            let block_id = target.block_id.clone().ok_or_else(|| {
                RexError::new(
                    "invalid_target",
                    "get requires a block component: rex:session:<uuid>/block:<uuid>",
                )
            })?;
            if !rex_block_is_allowed(allowed_objects, &target.session_id, &block_id) {
                return Err(RexError::new(
                    "remote_object_not_allowed",
                    format!(
                        "remote caller is not allowed to read object '{}/{}' on endpoint '{}'",
                        target.session_id, block_id, endpoint.alias
                    ),
                ));
            }
            validate_expected_generation(
                &session,
                expected_generation,
                Some(&target.session_id),
                Some(&block_id),
            )?;
            let sessions = session.list_sessions().await?;
            let session_label = sessions
                .iter()
                .find(|entry| {
                    entry.get("session_id").and_then(Value::as_str)
                        == Some(target.session_id.as_str())
                })
                .and_then(|entry| entry.get("label"))
                .cloned()
                .unwrap_or(Value::Null);
            let blocks = session.list_blocks(&target.session_id).await?;
            let block = blocks
                .iter()
                .find(|entry| entry.get("block_id").and_then(Value::as_str) == Some(block_id.as_str()))
                .ok_or_else(|| {
                    RexError::new(
                        "stale_target",
                        format!("block {block_id} is no longer in session {}", target.session_id),
                    )
                })?;
            let canonical = canonical_address(&target.session_id, &block_id);
            let endpoint_gen_str = endpoint_generation_string(&session.generation);
            let object_gen_str =
                object_generation_string(&session.generation, &target.session_id, &block_id);
            let is_terminal =
                block.get("creator_name").and_then(Value::as_str) == Some(TERMINAL_CREATOR);
            Ok(json!({
                "ok": true,
                "runtime": "rex",
                "backend_kind": "rex",
                "backend_instance": endpoint.alias,
                "fallback_allowed": false,
                "endpoint_identity": endpoint.hashed_endpoint_identity(),
                "endpoint_generation": endpoint_gen_str,
                "endpoint_generation_detail": generation_json(&session.generation),
                "endpoint_generation_changed": false,
                "previous_endpoint_generation": Value::Null,
                "session_id": target.session_id,
                "session_label": session_label,
                "pane_id": block_id,
                "block_label": block.get("label").cloned().unwrap_or(Value::Null),
                "canonical": canonical,
                "target": canonical,
                "terminal_ref": terminal_ref_for(endpoint, &session.generation, &target.session_id, &block_id),
                "object_generation": object_gen_str,
                "identity": {
                    "backend_kind": "rex",
                    "backend_instance": endpoint.alias,
                    "endpoint_identity": endpoint.hashed_endpoint_identity(),
                    "endpoint_generation": endpoint_gen_str,
                    "object_id": block_id,
                    "object_generation": object_gen_str,
                },
                "is_terminal": is_terminal,
                "creator_name": block.get("creator_name").cloned().unwrap_or(Value::Null),
                "revision": target.revision,
                "nesting": nesting_relation_json(),
                "capabilities": capabilities_json(),
            }))
        }
        .await;
        session.close().await;
        result
    };
    match tokio::time::timeout(overall, fut).await {
        Ok(inner) => inner,
        Err(_) => Err(RexError::new(
            "deadline_exceeded",
            format!(
                "rex get did not complete within {}s overall deadline",
                overall.as_secs()
            ),
        )
        .retryable()),
    }
}

struct SessionSearchOutcome {
    blocks: Vec<Value>,
    searched_panes: usize,
    truncated_panes: usize,
    panes_truncated: bool,
    matches_truncated: bool,
}

/// Searches terminal blocks of one session inside an already-open read
/// session. `block_id` pins one block (single-target search); `None` fans out
/// over all terminal blocks of the session, capped by `pane_cap`. Literal
/// match entries are appended to `matches_out` with capped accumulation.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn search_session_blocks(
    endpoint: &RexEndpoint,
    session: &mut ReadSession,
    session_id: &str,
    block_id: Option<&str>,
    revision: u64,
    read_params: ReadParams,
    needle: &str,
    case_sensitive: bool,
    max_matches: usize,
    pane_cap: usize,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
    matches_out: &mut Vec<Value>,
) -> Result<SessionSearchOutcome, RexError> {
    let blocks = session.list_blocks(session_id).await?;
    let visible_terminal_block_ids: Vec<String> = blocks
        .iter()
        .filter(|b| b.get("creator_name").and_then(Value::as_str) == Some(TERMINAL_CREATOR))
        .filter_map(|b| {
            b.get("block_id")
                .and_then(Value::as_str)
                .filter(|bid| rex_block_is_allowed(allowed_objects, session_id, bid))
                .map(str::to_string)
        })
        .collect();
    let block_ids: Vec<String> = match block_id {
        Some(block_id) => {
            if !rex_block_is_allowed(allowed_objects, session_id, block_id) {
                return Err(RexError::new(
                    "remote_object_not_allowed",
                    format!(
                        "remote caller is not allowed to search object '{session_id}/{block_id}' on endpoint '{}'",
                        endpoint.alias
                    ),
                ));
            }
            vec![block_id.to_owned()]
        }
        None => visible_terminal_block_ids
            .iter()
            .take(pane_cap)
            .cloned()
            .collect(),
    };
    let terminal_blocks_total = visible_terminal_block_ids.len();
    let panes_truncated = block_id.is_none() && terminal_blocks_total > block_ids.len();

    let mut matches_truncated = false;
    let mut blocks_out = Vec::new();
    let mut truncated_panes = 0usize;
    for block_id in &block_ids {
        let read = read_block_bounded(session, session_id, block_id, revision, read_params).await?;
        if read.truncated {
            truncated_panes += 1;
        }
        let mut block_matches = 0usize;
        for (index, line) in read.content.lines().enumerate() {
            // The omission marker is a synthetic placeholder this client
            // inserted, not terminal content: it never matches a search.
            if line == OMITTED_MARKER.trim_matches('\n') {
                continue;
            }
            let haystack = if case_sensitive {
                std::borrow::Cow::Borrowed(line)
            } else {
                std::borrow::Cow::Owned(line.to_lowercase())
            };
            if haystack.contains(needle) {
                block_matches += 1;
                matches_out.push(json!({
                    "backend_instance": endpoint.alias,
                    "endpoint_identity": endpoint.hashed_endpoint_identity(),
                    "endpoint_generation": endpoint_generation_string(&session.generation),
                    "canonical": canonical_address(session_id, block_id),
                    "target": canonical_address(session_id, block_id),
                    "terminal_ref": terminal_ref_for(endpoint, &session.generation, session_id, block_id),
                    // Line numbers index the bounded snapshot, not the
                    // terminal scrollback. When the snapshot is truncated
                    // they are explicitly relative — never fabricated.
                    "line_number": index + 1,
                    "line_index": index,
                    "line_index_base": "snapshot",
                    "line": crate::tmux_terminal::truncate_utf8_prefix(line, SEARCH_LINE_EXCERPT_MAX_BYTES),
                    "snapshot_id": read.snapshot_id,
                    "snapshot_truncated": read.truncated,
                }));
                if matches_out.len() >= max_matches {
                    matches_truncated = true;
                    break;
                }
            }
        }
        blocks_out.push(json!({
            "canonical": canonical_address(session_id, block_id),
            "truncated": read.truncated,
            "omitted_middle": read.omitted_middle,
            "total_bytes": read.total_bytes,
            "matches": block_matches,
            "snapshot_id": read.snapshot_id,
        }));
        if matches_truncated {
            break;
        }
    }
    Ok(SessionSearchOutcome {
        searched_panes: blocks_out.len(),
        blocks: blocks_out,
        truncated_panes,
        panes_truncated,
        matches_truncated,
    })
}

#[cfg(all(test, unix))]
async fn op_search(endpoint: &RexEndpoint, params: &Value) -> Result<Value, RexError> {
    op_search_with_scope(endpoint, params, None).await
}

#[cfg(unix)]
async fn op_search_with_scope(
    endpoint: &RexEndpoint,
    params: &Value,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Result<Value, RexError> {
    check_local_only(params.get("machine").and_then(Value::as_str))?;
    let object = params.as_object().cloned().unwrap_or_default();
    // Unified contract: `query` is a literal substring (never a regex),
    // aligned with the tmux backend. `pattern` is no longer accepted: a
    // caller relying on regex semantics must not silently get literal ones.
    if object.contains_key("pattern") {
        return Err(RexError::new(
            "invalid_params",
            "'pattern' is not part of the unified terminal.search contract; use literal 'query'",
        ));
    }
    let query = params
        .get("query")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            RexError::new(
                "invalid_params",
                "search requires a non-empty `query` string",
            )
        })?;
    if query.len() > 512 {
        return Err(RexError::new(
            "invalid_params",
            "query must be at most 512 bytes",
        ));
    }
    let case_sensitive = params
        .get("case_sensitive")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_matches = params
        .get("max_matches")
        .and_then(Value::as_u64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    let max_panes = params
        .get("max_panes")
        .and_then(Value::as_u64)
        .unwrap_or(25)
        .clamp(1, 50) as usize;
    let read_params = clamp_read_params(
        params.get("max_bytes").and_then(Value::as_u64),
        params.get("lines").and_then(Value::as_u64),
    );
    let expected_generation = params
        .get("expected_generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let needle = if case_sensitive {
        query.to_string()
    } else {
        query.to_lowercase()
    };

    let mut session = open_read_session(endpoint).await?;
    let result = async {
        // Aggregate (endpoint-wide) search: no target and no terminal_ref.
        // Sessions are enumerated and searched serially inside this one
        // connection — bounded by max_panes, max_matches and the shared
        // deadline. expected_generation without a single target is invalid.
        let has_target = object
            .get("target")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
            || object
                .get("terminal_ref")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.is_empty());
        if !has_target {
            if expected_generation.is_some() {
                return Err(RexError::new(
                    "invalid_params",
                    "expected_generation requires a single target or terminal_ref",
                ));
            }
            let sessions = session.list_sessions().await?;
            let mut matches_out = Vec::new();
            let mut matches_truncated = false;
            let mut blocks_out = Vec::new();
            let mut truncated_panes = 0usize;
            let mut panes_truncated = false;
            let mut searched_panes = 0usize;
            let candidate_session_ids: Vec<String> = sessions
                .iter()
                .filter_map(|entry| {
                    let session_id = entry
                        .get("session_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    (!session_id.is_empty()
                        && rex_session_has_allowed_object(allowed_objects, session_id))
                    .then(|| session_id.to_string())
                })
                .collect();
            let sessions_total = if allowed_objects.is_some() {
                candidate_session_ids.len()
            } else {
                sessions.len()
            };
            let session_ids: Vec<String> = candidate_session_ids
                .into_iter()
                .take(MAX_SESSIONS_PER_ENDPOINT)
                .collect();
            let mut searched_sessions = 0usize;
            'outer: for session_id in &session_ids {
                let view = session.session_view(session_id).await?;
                let revision = view.get("revision").and_then(Value::as_u64).unwrap_or(0);
                let outcome = search_session_blocks(
                    endpoint,
                    &mut session,
                    session_id,
                    None,
                    revision,
                    read_params,
                    &needle,
                    case_sensitive,
                    max_matches,
                    max_panes.saturating_sub(searched_panes).max(1),
                    allowed_objects,
                    &mut matches_out,
                )
                .await?;
                searched_sessions += 1;
                searched_panes += outcome.searched_panes;
                truncated_panes += outcome.truncated_panes;
                panes_truncated = panes_truncated || outcome.panes_truncated;
                matches_truncated = matches_truncated || outcome.matches_truncated;
                blocks_out.extend(outcome.blocks);
                if matches_out.len() >= max_matches || searched_panes >= max_panes {
                    break 'outer;
                }
            }
            // Exact boundary semantics: exhausting the pane budget while
            // further sessions remained unsearched means coverage is partial
            // even when searched_panes == max_panes exactly. Breaking on the
            // match cap alone does not count as pane truncation.
            if searched_panes >= max_panes && searched_sessions < session_ids.len() {
                panes_truncated = true;
            }
            // Sessions beyond the endpoint enumeration cap are never even
            // considered: coverage is partial for the same reason.
            if sessions_total > MAX_SESSIONS_PER_ENDPOINT {
                panes_truncated = true;
            }
            let incomplete = matches_truncated || panes_truncated || truncated_panes > 0;
            return Ok(json!({
                "ok": true,
                "runtime": "rex",
                "fallback_allowed": false,
                "backend_instance": endpoint.alias,
                "endpoint_identity": endpoint.hashed_endpoint_identity(),
                "endpoint_generation": generation_json(&session.generation),
                "endpoint_generation_string": endpoint_generation_string(&session.generation),
                "query": query,
                "case_sensitive": case_sensitive,
                "matches": matches_out,
                "match_count": matches_out.len(),
                "matches_truncated": matches_truncated,
                "searched_panes": searched_panes,
                "panes_truncated": panes_truncated,
                "truncated_panes": truncated_panes,
                "incomplete": incomplete,
                "deadline_exceeded": false,
                "errors": [],
                "blocks": blocks_out,
                "capabilities": capabilities_json(),
                "search_scope_note": "literal match over bounded snapshots only; truncated scrollback outside the snapshot window is not searched",
            }));
        }
        let target = resolve_rex_target(endpoint, &mut session, &object, false).await?;
        validate_expected_generation(
            &session,
            expected_generation,
            Some(&target.session_id),
            target.block_id.as_deref(),
        )?;
        let mut matches_out = Vec::new();
        let outcome = search_session_blocks(
            endpoint,
            &mut session,
            &target.session_id,
            target.block_id.as_deref(),
            target.revision,
            read_params,
            &needle,
            case_sensitive,
            max_matches,
            max_panes,
            allowed_objects,
            &mut matches_out,
        )
        .await?;
        let matches_truncated = outcome.matches_truncated;
        let blocks_out = outcome.blocks;
        let truncated_panes = outcome.truncated_panes;
        let panes_truncated = outcome.panes_truncated;
        let searched_panes = outcome.searched_panes;
        let incomplete = matches_truncated || panes_truncated || truncated_panes > 0;
        let object_generation = target
            .block_id
            .as_deref()
            .map(|bid| object_generation_string(&session.generation, &target.session_id, bid));
        Ok(json!({
            "ok": true,
            "runtime": "rex",
            "fallback_allowed": false,
            "backend_instance": endpoint.alias,
            "endpoint_identity": endpoint.hashed_endpoint_identity(),
            "endpoint_generation": generation_json(&session.generation),
            "endpoint_generation_string": endpoint_generation_string(&session.generation),
            "object_generation": object_generation,
            "query": query,
            "case_sensitive": case_sensitive,
            "matches": matches_out,
            "match_count": matches_out.len(),
            "matches_truncated": matches_truncated,
            "searched_panes": searched_panes,
            "panes_truncated": panes_truncated,
            "truncated_panes": truncated_panes,
            "incomplete": incomplete,
            "deadline_exceeded": false,
            "errors": [],
            "blocks": blocks_out,
            "capabilities": capabilities_json(),
            "search_scope_note": "literal match over bounded snapshots only; truncated scrollback outside the snapshot window is not searched",
            "scope_note": "search runs over bounded snapshots only; truncated scrollback outside the snapshot window is not searched",
        }))
    }
    .await;
    session.close().await;
    result
}

// Maximum bytes of one matched line excerpt in search output, aligned with
// the tmux backend so unified aggregate responses stay bounded per hit.
#[cfg(unix)]
const SEARCH_LINE_EXCERPT_MAX_BYTES: usize = 512;

// ---------------------------------------------------------------------------
// Controlled Rex write path (Slice B5: self-created blocks only)
// ---------------------------------------------------------------------------

/// Four-state write receipt for Rex mutations (`sent` / `accepted` / `not_sent` / `unknown`).
/// Maps onto the unified `delivery_state` (`delivered` / `accepted` / `not_delivered` / `unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiptState {
    Sent,
    Accepted,
    NotSent,
    Unknown,
}

impl ReceiptState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Accepted => "accepted",
            Self::NotSent => "not_sent",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn delivery_state(self) -> &'static str {
        match self {
            Self::Sent => "delivered",
            Self::Accepted => "accepted",
            Self::NotSent => "not_delivered",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RexWriteError {
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) receipt_state: ReceiptState,
    pub(crate) retryable: bool,
    pub(crate) details: Value,
}

impl RexWriteError {
    pub(crate) fn not_sent(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            receipt_state: ReceiptState::NotSent,
            retryable: false,
            details: Value::Null,
        }
    }

    pub(crate) fn unknown(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            receipt_state: ReceiptState::Unknown,
            retryable: false,
            details: Value::Null,
        }
    }

    pub(crate) fn from_pre_write_rex_error(err: RexError) -> Self {
        Self {
            code: err.kind.to_owned(),
            message: err.message,
            receipt_state: ReceiptState::NotSent,
            retryable: err.retryable,
            details: err.details,
        }
    }

    pub(crate) fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    pub(crate) fn into_json(self, method: &str) -> Value {
        // Uncertain writes are NEVER retryable.
        let retryable = if self.receipt_state == ReceiptState::Unknown {
            false
        } else {
            self.retryable
        };
        let mut obj = json!({
            "ok": false,
            "code": self.code,
            "method": method,
            "runtime": "rex",
            "fallback_allowed": false,
            "delivery_state": self.receipt_state.delivery_state(),
            "receipt_state": self.receipt_state.as_str(),
            "write_receipt": {
                "state": self.receipt_state.as_str(),
            },
            "retryable": retryable,
            "message": self.message,
        });
        if !self.details.is_null()
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("details".to_owned(), self.details);
        }
        apply_timeout_flags(&mut obj, &self.code, false);
        obj
    }
}

/// Inspects an interleaved Rex control frame for target-disrupting lifecycle
/// events (`block_detached`, `block_closed`, `session_destroyed`).
pub(crate) fn inspect_target_lifecycle_event(
    text: &str,
    target_session: &str,
    target_block: &str,
) -> Option<&'static str> {
    let value: Value = serde_json::from_str(text).ok()?;
    let frame_type = value.get("type").and_then(Value::as_str)?;
    if frame_type != "session_event" && frame_type != "event" {
        return None;
    }
    let payload = value.get("payload").unwrap_or(&value);
    let session_id = payload
        .get("session_id")
        .or_else(|| value.get("session_id"))
        .and_then(Value::as_str);
    if session_id != Some(target_session) {
        return None;
    }
    let nested_event = payload.get("event");
    let event_kind = payload
        .get("kind")
        .or_else(|| payload.get("event_type"))
        .or_else(|| nested_event.and_then(|ev| ev.get("type")))
        .or_else(|| nested_event.and_then(|ev| ev.get("kind")))
        .and_then(Value::as_str)?;
    let event_block_id = payload
        .get("block_id")
        .or_else(|| nested_event.and_then(|ev| ev.get("block_id")))
        .or_else(|| {
            nested_event
                .and_then(|ev| ev.get("payload"))
                .and_then(|inner| inner.get("block_id"))
        })
        .and_then(Value::as_str);

    match event_kind {
        "session_destroyed" => Some("session_destroyed"),
        "block_detached" if event_block_id == Some(target_block) => Some("block_detached"),
        "block_closed" if event_block_id == Some(target_block) => Some("block_closed"),
        _ => None,
    }
}

/// Durable runtime creation receipt for a Rex terminal block created via
/// `block_creator` (`herdr_mcp.terminal.run`). Labels never authorize writes;
/// only a matching active creation receipt does.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct RexCreationReceipt {
    pub(crate) schema_version: u32,
    pub(crate) op_id: String,
    pub(crate) source: String,
    pub(crate) backend_instance: String,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    pub(crate) instance_id: String,
    pub(crate) session_id: String,
    pub(crate) block_id: String,
    pub(crate) flavor: String,
    pub(crate) created_session: bool,
    pub(crate) cwd: String,
    pub(crate) recorded_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
struct RexSpawnGapRecord {
    schema_version: u32,
    op_id: String,
    backend_instance: String,
    endpoint_identity: String,
    endpoint_generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    cwd: String,
    since_ms: u64,
}

fn now_epoch_ms_u64() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn now_epoch_ms_i64() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

fn generate_rex_run_op_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("rex_run_{hex}")
}

fn rex_receipt_row_id(op_id: &str) -> String {
    format!("rex_receipt:{op_id}")
}

fn rex_gap_row_id(op_id: &str) -> String {
    format!("rex_run_gap:{op_id}")
}

fn find_creation_receipt_for_block_in_phases(
    store: &StateStore,
    endpoint_identity: &str,
    session_id: &str,
    block_id: &str,
    phases: &[&str],
) -> Result<Option<(RexCreationReceipt, String)>, String> {
    for phase in phases {
        for row in store.operation_ledgers_by_phase(REX_CREATION_RECEIPT_KIND, phase)? {
            let Some(raw) = row.result_json.as_deref() else {
                continue;
            };
            let Ok(receipt) = serde_json::from_str::<RexCreationReceipt>(raw) else {
                continue;
            };
            if receipt.endpoint_identity == endpoint_identity
                && receipt.session_id == session_id
                && receipt.block_id == block_id
            {
                return Ok(Some((
                    receipt,
                    row.phase.unwrap_or_else(|| (*phase).to_owned()),
                )));
            }
        }
    }
    Ok(None)
}

fn set_rex_receipt_phase(
    store: &mut StateStore,
    receipt: &RexCreationReceipt,
    from: &str,
    to: &str,
) -> Result<bool, String> {
    let state = if to == "active" { "created" } else { to };
    store.transition_operation_ledger_phase(
        &rex_receipt_row_id(&receipt.op_id),
        REX_CREATION_RECEIPT_KIND,
        from,
        to,
        state,
        now_epoch_ms_i64(),
    )
}

fn reserve_rex_run_gap(store: &mut StateStore, gap: &RexSpawnGapRecord) -> Result<(), String> {
    let encoded = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode Rex launch reservation: {error}"))?;
    let row_id = rex_gap_row_id(&gap.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: REX_SPAWN_GAP_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "pending",
        state: "reserved",
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn update_rex_run_gap(
    store: &mut StateStore,
    gap: &RexSpawnGapRecord,
    phase: &str,
    state: &str,
) -> Result<(), String> {
    let encoded = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode Rex launch reservation update: {error}"))?;
    let row_id = rex_gap_row_id(&gap.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: REX_SPAWN_GAP_KIND,
        idempotency_key: None,
        request_hash: None,
        phase,
        state,
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn commit_rex_run_receipt_atomic(
    store: &mut StateStore,
    receipt: &RexCreationReceipt,
    gap: &RexSpawnGapRecord,
) -> Result<(), String> {
    let receipt_json = serde_json::to_string(receipt)
        .map_err(|error| format!("cannot encode Rex creation receipt: {error}"))?;
    let gap_json = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode Rex launch reservation update: {error}"))?;
    let receipt_id = rex_receipt_row_id(&receipt.op_id);
    let gap_id = rex_gap_row_id(&gap.op_id);
    let now = now_epoch_ms_i64();
    store.put_operation_ledgers_atomic(&[
        OperationLedgerInput {
            op_id: &receipt_id,
            kind: REX_CREATION_RECEIPT_KIND,
            idempotency_key: None,
            request_hash: None,
            phase: "active",
            state: "created",
            result_json: &receipt_json,
            now_ms: now,
            expires_at: None,
        },
        OperationLedgerInput {
            op_id: &gap_id,
            kind: REX_SPAWN_GAP_KIND,
            idempotency_key: None,
            request_hash: None,
            phase: "cleared",
            state: "receipt_recorded",
            result_json: &gap_json,
            now_ms: now,
            expires_at: None,
        },
    ])
}

fn check_readonly_guard(action: &str) -> Result<(), RexWriteError> {
    crate::mutation::check_global(action).map_err(|refusal| {
        RexWriteError::not_sent(
            "readonly_mode",
            refusal
                .get("hint")
                .and_then(Value::as_str)
                .unwrap_or("all mutating operations are disabled"),
        )
    })
}

fn validate_allowed_keys(
    object: &Map<String, Value>,
    allowed: &[&str],
    method: &str,
) -> Result<(), RexWriteError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(RexWriteError::not_sent(
                "invalid_params",
                format!("{method} does not accept parameter '{key}' for Rex"),
            ));
        }
    }
    Ok(())
}

fn validate_false_or_omitted(
    object: &Map<String, Value>,
    key: &str,
    method: &str,
    true_message: &str,
) -> Result<(), RexWriteError> {
    match object.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(()),
        Some(Value::Bool(true)) => Err(RexWriteError::not_sent("invalid_params", true_message)),
        Some(_) => Err(RexWriteError::not_sent(
            "invalid_params",
            format!("{method} '{key}' must be false or omitted"),
        )),
    }
}

fn validate_rex_write_label(raw: &str, field: &str) -> Result<String, RexWriteError> {
    if raw.is_empty()
        || raw.len() > 128
        || raw.contains('/')
        || raw.contains('|')
        || raw.chars().any(char::is_control)
    {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            format!("rex '{field}' must be 1-128 bytes without control characters, '/' or '|'"),
        ));
    }
    Ok(raw.to_owned())
}

fn validate_rex_session_id(raw: &str) -> Result<String, RexWriteError> {
    if !raw.starts_with("session:")
        || raw.len() <= "session:".len()
        || raw.len() > 128
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '/' || ch == '|')
    {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            "rex 'session_id' must be a canonical 'session:<id>' without whitespace or control characters",
        ));
    }
    Ok(raw.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RexSendMode {
    Write,
    Paste,
}

impl RexSendMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Paste => "paste",
        }
    }
}

fn validate_rex_send_text(raw: &str) -> Result<(), RexWriteError> {
    if raw.trim().is_empty() {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            "herdr_mcp.terminal.send 'text' must not be empty",
        ));
    }
    if raw.len() > HC_TERMINAL_SEND_MAX_BYTES {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            format!("herdr_mcp.terminal.send 'text' exceeds {HC_TERMINAL_SEND_MAX_BYTES} bytes"),
        ));
    }
    if raw.contains('\0') {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            "herdr_mcp.terminal.send 'text' must not contain NUL bytes",
        ));
    }
    // Reject C0/DEL/C1 control sequences (ESC, Ctrl-C/D/Z, CSI) so text send
    // cannot smuggle terminal escape sequences or interrupt signals. Tab and
    // LF remain permitted as plain text characters.
    if raw
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\n'))
    {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            "herdr_mcp.terminal.send 'text' must not contain control or escape sequences (only plain text, tab, and newline are permitted)",
        ));
    }
    Ok(())
}

/// Result of inspecting `block_creator.list` for `com.superlogical.terminal.shell`.
#[cfg(unix)]
struct VerifiedShellFlavor {
    supports_exit_option: bool,
}

#[cfg(unix)]
fn validate_block_creator_shell_flavor(
    payload: &Value,
) -> Result<VerifiedShellFlavor, RexWriteError> {
    let creators = payload
        .get("creators")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RexWriteError::not_sent(
                "unsupported",
                "rex block_creator.list did not return a creators array",
            )
        })?;
    let terminal_creator = creators
        .iter()
        .find(|creator| creator.get("name").and_then(Value::as_str) == Some(TERMINAL_CREATOR))
        .ok_or_else(|| {
            RexWriteError::not_sent(
                "unsupported",
                format!("rex server does not advertise creator '{TERMINAL_CREATOR}'"),
            )
        })?;
    let flavors = terminal_creator
        .get("flavors")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RexWriteError::not_sent(
                "unsupported",
                format!("rex creator '{TERMINAL_CREATOR}' has no flavors"),
            )
        })?;
    let shell_flavor = flavors
        .iter()
        .find(|flavor| flavor.get("flavor").and_then(Value::as_str) == Some(TERMINAL_SHELL_FLAVOR))
        .ok_or_else(|| {
            RexWriteError::not_sent(
                "unsupported",
                format!("rex server does not advertise flavor '{TERMINAL_SHELL_FLAVOR}'"),
            )
        })?;
    let props = shell_flavor
        .get("options_schema")
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            RexWriteError::not_sent(
                "unsupported",
                format!(
                    "rex flavor '{TERMINAL_SHELL_FLAVOR}' does not publish an options_schema with properties"
                ),
            )
        })?;
    for required_prop in ["command", "cwd", "shell"] {
        if !props.contains_key(required_prop) {
            return Err(RexWriteError::not_sent(
                "unsupported",
                format!(
                    "rex flavor '{TERMINAL_SHELL_FLAVOR}' options_schema lacks required '{required_prop}' property for safe argv/cwd execution"
                ),
            ));
        }
    }
    let supports_exit_option = props
        .get("exit")
        .and_then(|exit| exit.get("properties"))
        .and_then(Value::as_object)
        .is_some_and(|exit_props| exit_props.contains_key("on_completion"));
    Ok(VerifiedShellFlavor {
        supports_exit_option,
    })
}

/// Opens a single attached Rex control connection for a write operation
/// (`terminal.run` or `terminal.send`), verifying socket ownership, protocol
/// revision, primary listener identity, and `session.attach_all`.
#[cfg(unix)]
async fn open_write_session(
    endpoint: &RexEndpoint,
    deadline: Instant,
) -> Result<ReadSession, RexWriteError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(RexWriteError::not_sent(
            "deadline_exceeded",
            "overall deadline exceeded before contacting the rex endpoint",
        ));
    }
    let fingerprint = admit_socket(&endpoint.socket_path, &endpoint.alias)
        .map_err(RexWriteError::from_pre_write_rex_error)?;
    let mut conn = ControlConnection::connect_with_fingerprint_and_client(
        endpoint,
        fingerprint,
        WRITE_CLIENT_NAME,
        WRITE_CLIENT_LABEL,
        remaining,
        false,
    )
    .await
    .map_err(RexWriteError::from_pre_write_rex_error)?;

    let status_timeout = deadline.saturating_duration_since(Instant::now());
    let (status, _) = match conn
        .call_with_timeout_observing("server.status", json!({}), status_timeout, None)
        .await
    {
        Ok(res) => res,
        Err(err) => {
            conn.close().await;
            return Err(RexWriteError::from_pre_write_rex_error(err));
        }
    };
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
        return Err(RexWriteError::not_sent(
            "protocol_error",
            "server.status carries no instance_id; refusing to track generations",
        ));
    }
    if let Err(err) = verify_primary_listener(&status, endpoint) {
        conn.close().await;
        return Err(RexWriteError::from_pre_write_rex_error(err));
    }

    let attach_timeout = deadline.saturating_duration_since(Instant::now());
    if let Err(err) = conn
        .call_with_timeout_observing(
            "session.attach_all",
            json!({"event_scope": "session"}),
            attach_timeout,
            None,
        )
        .await
    {
        conn.close().await;
        if err.kind == "unsupported" || err.kind == "server_error" {
            return Err(RexWriteError::not_sent(
                "unsupported",
                format!(
                    "session.attach_all unavailable on this server: {}",
                    err.message
                ),
            ));
        }
        return Err(RexWriteError::from_pre_write_rex_error(err));
    }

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

/// Handles `herdr_mcp.terminal.run` on a registered local Rex endpoint (Slice B5).
///
/// Creates one placed terminal block via `com.superlogical.terminal.shell`
/// (verified against `block_creator.list` on the same attach connection), using
/// `shell: "none"` + explicit `command` argv + validated `cwd`. Reserves a
/// durable spawn gap before creation and atomically persists a creation receipt
/// on confirmed creation.
#[cfg(unix)]
pub(crate) async fn op_run(
    endpoint: &RexEndpoint,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_RUN_METHOD;
    if let Err(err) = validate_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "argv",
            "cwd",
            "name",
            "label",
            "session_id",
            "session_label",
            "expected_generation",
            "wait",
            "keep",
            "managed_shell",
            "agent_kind",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }
    let explicit_alias = match optional_endpoint_alias(object, "backend_instance") {
        Ok(Some(alias)) if alias == endpoint.alias => alias,
        Ok(Some(alias)) => {
            return RexWriteError::not_sent(
                "invalid_params",
                format!(
                    "backend_instance '{alias}' does not match resolved rex endpoint '{}'",
                    endpoint.alias
                ),
            )
            .into_json(method);
        }
        Ok(None) => {
            return RexWriteError::not_sent(
                "invalid_params",
                "herdr_mcp.terminal.run on Rex requires an explicit 'backend_instance' selector",
            )
            .into_json(method);
        }
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };
    if let Err(err) = validate_false_or_omitted(
        object,
        "wait",
        method,
        "wait=true is unsupported on herdr_mcp.terminal.run; start asynchronously and observe with terminal.read",
    ) {
        return err.into_json(method);
    }
    if let Err(err) = validate_false_or_omitted(
        object,
        "keep",
        method,
        "keep=true is unsupported on herdr_mcp.terminal.run",
    ) {
        return err.into_json(method);
    }

    let managed_shell = match crate::terminal_ops::parse_managed_shell_flag(object) {
        Ok(v) => v,
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };
    let agent_kind = match crate::terminal_ops::parse_and_validate_agent_kind(object) {
        Ok(v) => v,
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };
    if managed_shell && agent_kind.is_some() {
        return RexWriteError::not_sent(
            "invalid_params",
            "managed_shell=true and agent_kind cannot be combined",
        )
        .into_json(method);
    }
    let Some(raw_cwd) = object.get("cwd").and_then(Value::as_str) else {
        return RexWriteError::not_sent(
            "invalid_params",
            "herdr_mcp.terminal.run requires a non-empty directory path 'cwd'",
        )
        .into_json(method);
    };
    let canonical_cwd = match validate_core_spawn_cwd(raw_cwd) {
        Ok(path) => path,
        Err(refusal) => {
            let code = refusal
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("invalid_params");
            let message = refusal
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("invalid cwd for herdr_mcp.terminal.run");
            return RexWriteError::not_sent(code, message).into_json(method);
        }
    };

    let mut managed_spec: Option<crate::terminal_ops::ManagedShellSpec> = None;
    let argv: Vec<String> = if managed_shell {
        if object.get("argv").is_some_and(|v| !v.is_null()) {
            return RexWriteError::not_sent(
                "invalid_params",
                "argv must be omitted when managed_shell=true",
            )
            .into_json(method);
        }
        let spec = match crate::terminal_ops::prepare_managed_shell(&canonical_cwd) {
            Ok(spec) => spec,
            Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
        };
        let argv = spec.argv.clone();
        managed_spec = Some(spec);
        argv
    } else {
        let Some(argv_items) = object.get("argv").and_then(Value::as_array) else {
            return RexWriteError::not_sent(
                "invalid_params",
                "herdr_mcp.terminal.run requires a non-empty 'argv' string array",
            )
            .into_json(method);
        };
        if argv_items.is_empty() || argv_items.len() > REX_RUN_MAX_ARGV_ITEMS {
            return RexWriteError::not_sent(
                "invalid_params",
                format!(
                    "herdr_mcp.terminal.run 'argv' must have 1..={REX_RUN_MAX_ARGV_ITEMS} items"
                ),
            )
            .into_json(method);
        }
        let mut argv = Vec::with_capacity(argv_items.len());
        let mut total_argv_bytes = 0usize;
        for (idx, item) in argv_items.iter().enumerate() {
            let Some(arg) = item.as_str() else {
                return RexWriteError::not_sent(
                    "invalid_params",
                    "every 'argv' entry must be a string",
                )
                .into_json(method);
            };
            if idx == 0 && arg.trim().is_empty() {
                return RexWriteError::not_sent(
                    "invalid_params",
                    "'argv[0]' must be a non-empty executable",
                )
                .into_json(method);
            }
            if arg.contains('\0') {
                return RexWriteError::not_sent(
                    "invalid_params",
                    "'argv' entries must not contain NUL bytes",
                )
                .into_json(method);
            }
            if arg.len() > REX_RUN_MAX_ARG_BYTES {
                return RexWriteError::not_sent(
                    "invalid_params",
                    format!("'argv' entry exceeds {REX_RUN_MAX_ARG_BYTES} bytes"),
                )
                .into_json(method);
            }
            total_argv_bytes = total_argv_bytes.saturating_add(arg.len());
            if total_argv_bytes > REX_RUN_MAX_TOTAL_ARGV_BYTES {
                return RexWriteError::not_sent(
                    "invalid_params",
                    format!("total 'argv' size exceeds {REX_RUN_MAX_TOTAL_ARGV_BYTES} bytes"),
                )
                .into_json(method);
            }
            argv.push(arg.to_owned());
        }
        argv
    };

    let raw_label = match object.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match validate_rex_write_label(s, "label") {
            Ok(v) => Some(v),
            Err(err) => return err.into_json(method),
        },
        Some(_) => {
            return RexWriteError::not_sent("invalid_params", "'label' must be a string")
                .into_json(method);
        }
    };
    let raw_name = match object.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match validate_rex_write_label(s, "name") {
            Ok(v) => Some(v),
            Err(err) => return err.into_json(method),
        },
        Some(_) => {
            return RexWriteError::not_sent("invalid_params", "'name' must be a string")
                .into_json(method);
        }
    };
    let block_label = match (raw_label, raw_name) {
        (Some(l), Some(n)) if l != n => {
            return RexWriteError::not_sent(
                "invalid_params",
                "'label' and 'name' conflict; supply only one",
            )
            .into_json(method);
        }
        (Some(l), _) => Some(l),
        (None, Some(n)) => Some(n),
        (None, None) => None,
    };

    let target_session_id = match object.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match validate_rex_session_id(s) {
            Ok(v) => Some(v),
            Err(err) => return err.into_json(method),
        },
        Some(_) => {
            return RexWriteError::not_sent("invalid_params", "'session_id' must be a string")
                .into_json(method);
        }
    };
    let session_label = match object.get("session_label") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match validate_rex_write_label(s, "session_label") {
            Ok(v) => Some(v),
            Err(err) => return err.into_json(method),
        },
        Some(_) => {
            return RexWriteError::not_sent("invalid_params", "'session_label' must be a string")
                .into_json(method);
        }
    };
    if target_session_id.is_some() && session_label.is_some() {
        return RexWriteError::not_sent(
            "invalid_params",
            "'session_label' applies only when creating a new session (omit 'session_id')",
        )
        .into_json(method);
    }

    let expected_generation = match optional_non_empty_string(object, "expected_generation", 256) {
        Ok(Some(raw)) if !raw.starts_with("rexgen_") => {
            return RexWriteError::not_sent(
                "invalid_params",
                "expected_generation for Rex must start with 'rexgen_'",
            )
            .into_json(method);
        }
        Ok(value) => value,
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };

    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    let mut session = match open_write_session(endpoint, deadline).await {
        Ok(session) => session,
        Err(err) => return err.into_json(method),
    };

    let outcome = async {
        let live_endpoint_gen = endpoint_generation_string(&session.generation);
        if let Some(expected) = expected_generation.as_deref()
            && expected != live_endpoint_gen
        {
            return Err(RexWriteError::not_sent(
                "stale_generation",
                "expected_generation does not match the live rex endpoint generation",
            ));
        }

        // Verify block_creator.list on this same attach connection before
        // attempting creation.
        let creator_timeout = deadline.saturating_duration_since(Instant::now());
        let (creator_list, _) = session
            .conn
            .call_with_timeout_observing("block_creator.list", json!({}), creator_timeout, None)
            .await
            .map_err(RexWriteError::from_pre_write_rex_error)?;
        let flavor_caps = validate_block_creator_shell_flavor(&creator_list)?;

        if let Some(ref existing_session_id) = target_session_id {
            let list_timeout = deadline.saturating_duration_since(Instant::now());
            let (sessions_payload, _) = session
                .conn
                .call_with_timeout_observing("session.list", json!({}), list_timeout, None)
                .await
                .map_err(RexWriteError::from_pre_write_rex_error)?;
            let exists = sessions_payload
                .get("sessions")
                .and_then(Value::as_array)
                .is_some_and(|list| {
                    list.iter().any(|entry| {
                        entry.get("session_id").and_then(Value::as_str)
                            == Some(existing_session_id.as_str())
                    })
                });
            if !exists {
                return Err(RexWriteError::not_sent(
                    "target_not_found",
                    format!("session {existing_session_id} does not exist on rex endpoint '{explicit_alias}'"),
                ));
            }
        }

        let op_id = generate_rex_run_op_id();
        let reserved_at_ms = now_epoch_ms_u64();
        let cwd_string = canonical_cwd.to_string_lossy().into_owned();
        let endpoint_identity = endpoint.hashed_endpoint_identity();
        let gap = RexSpawnGapRecord {
            schema_version: 1,
            op_id: op_id.clone(),
            backend_instance: explicit_alias.clone(),
            endpoint_identity: endpoint_identity.clone(),
            endpoint_generation: live_endpoint_gen.clone(),
            session_id: target_session_id.clone(),
            cwd: cwd_string.clone(),
            since_ms: reserved_at_ms,
        };
        reserve_rex_run_gap(store, &gap).map_err(|error| {
            RexWriteError::not_sent(
                "state_store_unavailable",
                format!("cannot persist Rex launch reservation before terminal.run: {error}"),
            )
        })?;

        let mut options = Map::new();
        options.insert("shell".to_owned(), json!("none"));
        options.insert("command".to_owned(), json!(argv));
        options.insert("cwd".to_owned(), json!(cwd_string));
        if flavor_caps.supports_exit_option {
            options.insert("exit".to_owned(), json!({ "on_completion": false }));
        }
        let mut block_spec = Map::new();
        block_spec.insert("flavor".to_owned(), json!(TERMINAL_SHELL_FLAVOR));
        block_spec.insert("options".to_owned(), Value::Object(options));
        if let Some(ref lbl) = block_label {
            block_spec.insert("label".to_owned(), json!(lbl));
        }
        let layout = json!({ "block": Value::Object(block_spec) });

        let (create_method, create_payload, created_session) =
            if let Some(ref existing_session_id) = target_session_id {
                let mut payload = Map::new();
                payload.insert("session_id".to_owned(), json!(existing_session_id));
                // Never steal focus from the user's active window.
                payload.insert("focus".to_owned(), json!(false));
                payload.insert("layout".to_owned(), layout);
                if let Some(ref lbl) = block_label {
                    payload.insert("window_label".to_owned(), json!(lbl));
                }
                ("session.new_window", Value::Object(payload), false)
            } else {
                let mut window = Map::new();
                window.insert("layout".to_owned(), layout);
                if let Some(ref lbl) = block_label {
                    window.insert("window_label".to_owned(), json!(lbl));
                }
                let mut payload = Map::new();
                payload.insert("initial_windows".to_owned(), json!([Value::Object(window)]));
                if let Some(ref s_lbl) = session_label {
                    payload.insert("label".to_owned(), json!(s_lbl));
                }
                ("session.create", Value::Object(payload), true)
            };

        let call_timeout = deadline.saturating_duration_since(Instant::now());
        let raw = match session
            .conn
            .call_mutation(create_method, create_payload, call_timeout, None)
            .await
        {
            Ok(raw) => raw,
            Err(err) => {
                if err.receipt_state == ReceiptState::NotSent {
                    let _ = update_rex_run_gap(store, &gap, "cleared", "not_delivered");
                    return Err(err);
                }
                let _ = update_rex_run_gap(store, &gap, "pending", "receipt_lost");
                return Ok(attach_lost_receipt_fields(err.into_json(method), &op_id));
            }
        };

        let (session_id, window_id, block_id) = if created_session {
            let sid = raw
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("session:"))
                .map(str::to_owned);
            let first_win = raw
                .get("initial_windows")
                .and_then(Value::as_array)
                .and_then(|wins| wins.first());
            let wid = first_win
                .and_then(|w| w.get("window_id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let bid = first_win
                .and_then(|w| w.get("block_ids"))
                .and_then(Value::as_array)
                .and_then(|ids| ids.first())
                .and_then(Value::as_str)
                .filter(|b| b.starts_with("block:"))
                .map(str::to_owned);
            (sid, wid, bid)
        } else {
            let sid = target_session_id.clone();
            let wid = raw
                .get("window_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let bid = raw
                .get("block_ids")
                .and_then(Value::as_array)
                .and_then(|ids| ids.first())
                .and_then(Value::as_str)
                .filter(|b| b.starts_with("block:"))
                .map(str::to_owned);
            (sid, wid, bid)
        };

        let (Some(session_id), Some(block_id)) = (session_id, block_id) else {
            let _ = update_rex_run_gap(store, &gap, "pending", "receipt_lost");
            let err = RexWriteError::unknown(
                "protocol_error",
                format!(
                    "rex {create_method} reply did not include valid session_id and block_id; block is unclaimed"
                ),
            );
            return Ok(attach_lost_receipt_fields(err.into_json(method), &op_id));
        };

        let receipt = RexCreationReceipt {
            schema_version: 1,
            op_id: op_id.clone(),
            source: "terminal_run".to_owned(),
            backend_instance: explicit_alias.clone(),
            endpoint_identity: endpoint_identity.clone(),
            endpoint_generation: live_endpoint_gen.clone(),
            instance_id: session.generation.instance_id.clone(),
            session_id: session_id.clone(),
            block_id: block_id.clone(),
            flavor: TERMINAL_SHELL_FLAVOR.to_owned(),
            created_session,
            cwd: cwd_string.clone(),
            recorded_at_ms: now_epoch_ms_u64(),
        };

        if let Err(error) = commit_rex_run_receipt_atomic(store, &receipt, &gap) {
            let _ = update_rex_run_gap(store, &gap, "pending", "receipt_lost");
            let err = RexWriteError::unknown(
                "creation_receipt_persist_failed",
                format!(
                    "block '{block_id}' started on Rex, but persisting creation receipt failed: {error}; block is not claimed"
                ),
            );
            return Ok(attach_lost_receipt_fields(err.into_json(method), &op_id));
        }

        let agent_binding = if let Some(ref kind) = agent_kind {
            match crate::terminal_ops::prepare_agent_binding(kind) {
                Ok(spec) => Some(spec),
                Err(err) => return Err(RexWriteError::not_sent(err.code, err.message)),
            }
        } else {
            None
        };
        if let Some(spec) = managed_spec.as_ref()
            && let Err(error) =
                crate::terminal_ops::persist_managed_shell(store, &receipt.op_id, spec)
        {
            if let Some(binding) = agent_binding.as_ref() {
                binding.cleanup();
            }
            return Err(RexWriteError::unknown(
                "state_store_unavailable",
                format!(
                    "rex block '{block_id}' started, but managed shell metadata failed to persist: {error}"
                ),
            ));
        }
        if let Some(binding) = agent_binding.as_ref()
            && let Err(error) =
                crate::terminal_ops::persist_agent_binding(store, &receipt.op_id, binding)
        {
            return Err(RexWriteError::unknown(
                "state_store_unavailable",
                format!(
                    "rex block '{block_id}' started, but agent binding metadata failed to persist: {error}"
                ),
            ));
        }

        let canonical = canonical_address(&session_id, &block_id);
        let terminal_ref = terminal_ref_for(endpoint, &session.generation, &session_id, &block_id);
        let object_generation =
            object_generation_string(&session.generation, &session_id, &block_id);
        let mut resp = json!({
            "ok": true,
            "runtime": "rex",
            "backend_kind": "rex",
            "backend_instance": explicit_alias,
            "delivery_state": ReceiptState::Sent.delivery_state(),
            "receipt_state": ReceiptState::Sent.as_str(),
            "write_receipt": {
                "state": ReceiptState::Sent.as_str(),
            },
            "fallback_allowed": false,
            "op_id": op_id,
            "receipt_recorded": true,
            "creation_receipt": {
                "op_id": receipt.op_id,
                "backend_instance": receipt.backend_instance,
                "endpoint_identity": receipt.endpoint_identity,
                "endpoint_generation": receipt.endpoint_generation,
                "session_id": receipt.session_id,
                "block_id": receipt.block_id,
                "flavor": receipt.flavor,
                "created_session": receipt.created_session,
            },
            "endpoint_identity": endpoint_identity,
            "endpoint_generation": live_endpoint_gen,
            "session_id": session_id,
            "window_id": window_id,
            "pane_id": block_id,
            "block_id": block_id,
            "target": canonical,
            "terminal_ref": terminal_ref,
            "cwd": cwd_string,
            "flavor": TERMINAL_SHELL_FLAVOR,
            "created_session": created_session,
            "identity": {
                "backend_kind": "rex",
                "backend_instance": endpoint.alias,
                "endpoint_identity": endpoint.hashed_endpoint_identity(),
                "endpoint_generation": endpoint_generation_string(&session.generation),
                "object_id": block_id,
                "object_generation": object_generation,
            },
            "capabilities": capabilities_json(),
        });
        if managed_shell {
            resp["managed_shell"] = json!(true);
        }
        if let Some(kind) = agent_kind {
            resp["agent_kind"] = json!(kind);
        }
        Ok(resp)
    }
    .await;

    session.close().await;
    match outcome {
        Ok(value) => value,
        Err(err) => err.into_json(method),
    }
}

#[cfg(unix)]
fn attach_lost_receipt_fields(mut payload: Value, op_id: &str) -> Value {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("op_id".to_owned(), json!(op_id));
        obj.insert("receipt_recorded".to_owned(), json!(false));
    }
    payload
}

type RexBlockPlacementSnapshot = BTreeMap<String, (Option<String>, Option<String>)>;

#[cfg(unix)]
fn rex_block_placement_snapshot(blocks: &[Value]) -> RexBlockPlacementSnapshot {
    blocks
        .iter()
        .filter_map(|block| {
            let block_id = block.get("block_id").and_then(Value::as_str)?.to_owned();
            let placement = block
                .get("placement")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let window_id = block
                .get("window_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some((block_id, (placement, window_id)))
        })
        .collect()
}

#[cfg(unix)]
struct ResolvedRexWriteTarget {
    explicit_alias: String,
    endpoint_identity: String,
    session_id: String,
    block_id: String,
    parsed_ref: Option<ParsedRexTerminalRef>,
    expected_generation: Option<String>,
    receipt: RexCreationReceipt,
    receipt_phase: String,
}

#[cfg(unix)]
struct VerifiedRexWriteSession {
    session: ReadSession,
    live_endpoint_gen: String,
    canonical: String,
    terminal_ref: String,
    object_generation: String,
    block_placements: RexBlockPlacementSnapshot,
}

#[cfg(unix)]
fn optional_bool_default_false(
    object: &Map<String, Value>,
    key: &str,
    method: &str,
) -> Result<bool, RexWriteError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(RexWriteError::not_sent(
            "invalid_params",
            format!("{method} '{key}' must be a boolean"),
        )),
    }
}

#[cfg(unix)]
fn resolve_rex_write_target(
    endpoint: &RexEndpoint,
    store: &StateStore,
    object: &Map<String, Value>,
    method: &str,
) -> Result<ResolvedRexWriteTarget, RexWriteError> {
    let explicit_alias = match optional_endpoint_alias(object, "backend_instance") {
        Ok(Some(alias)) if alias == endpoint.alias => alias,
        Ok(Some(alias)) => {
            return Err(RexWriteError::not_sent(
                "invalid_params",
                format!(
                    "backend_instance '{alias}' does not match resolved rex endpoint '{}'",
                    endpoint.alias
                ),
            ));
        }
        Ok(None) => {
            let msg = match method {
                TERMINAL_SEND_METHOD => {
                    "herdr_mcp.terminal.send on Rex is unconditional (no 'if' equivalent) and requires an explicit 'backend_instance' selector"
                }
                TERMINAL_KILL_METHOD => {
                    "herdr_mcp.terminal.kill on Rex requires an explicit 'backend_instance' selector"
                }
                TERMINAL_PUT_METHOD => {
                    "herdr_mcp.terminal.put on Rex requires an explicit 'backend_instance' selector"
                }
                TERMINAL_EXEC_METHOD => {
                    "herdr_mcp.terminal.exec on Rex requires an explicit 'backend_instance' selector"
                }
                TERMINAL_DISPATCH_AGENT_METHOD => {
                    "herdr_mcp.terminal.dispatch_agent on Rex requires an explicit 'backend_instance' selector"
                }
                _ => {
                    "herdr_mcp.terminal.keys on Rex requires an explicit 'backend_instance' selector"
                }
            };
            return Err(RexWriteError::not_sent("invalid_params", msg));
        }
        Err(err) => return Err(RexWriteError::not_sent(err.code, err.message)),
    };

    let raw_ref = optional_non_empty_string(object, "terminal_ref", 512)
        .map_err(|err| RexWriteError::not_sent(err.code, err.message))?;
    let raw_target = optional_non_empty_string(object, "target", 256)
        .map_err(|err| RexWriteError::not_sent(err.code, err.message))?;
    let expected_generation = match optional_non_empty_string(object, "expected_generation", 256) {
        Ok(Some(raw)) if !raw.starts_with("rexgen_") => {
            return Err(RexWriteError::not_sent(
                "invalid_params",
                "expected_generation for Rex must start with 'rexgen_'",
            ));
        }
        Ok(value) => value,
        Err(err) => return Err(RexWriteError::not_sent(err.code, err.message)),
    };

    if raw_ref.is_none() && raw_target.is_none() {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            format!(
                "{method} requires canonical 'target' ('rex:session:<uuid>/block:<uuid>') or 'terminal_ref'"
            ),
        ));
    }

    let parsed_ref = match raw_ref.as_deref() {
        Some(raw) => {
            Some(parse_terminal_ref(raw).map_err(RexWriteError::from_pre_write_rex_error)?)
        }
        None => None,
    };

    if let Some(ref parsed) = parsed_ref {
        if parsed.backend_instance != explicit_alias {
            return Err(RexWriteError::not_sent(
                "invalid_target",
                format!(
                    "terminal_ref belongs to rex endpoint '{}', conflicting with backend_instance '{explicit_alias}'",
                    parsed.backend_instance
                ),
            ));
        }
        if parsed.endpoint_identity != endpoint.hashed_endpoint_identity() {
            return Err(RexWriteError::unknown(
                "stale_generation",
                "terminal_ref endpoint_identity no longer matches registered rex endpoint",
            ));
        }
    }

    // Labels never authorize writes: reject human label selectors and session-only targets.
    let parsed_target = match raw_target.as_deref() {
        Some(raw) => match parse_rex_target_selector(raw) {
            Ok(RexTargetSelector::CanonicalBlock {
                session_id,
                block_id,
            }) => Some((session_id, block_id)),
            Ok(RexTargetSelector::CanonicalSession { .. }) => {
                return Err(RexWriteError::not_sent(
                    "invalid_target",
                    format!("{method} requires a block target 'rex:session:<uuid>/block:<uuid>'"),
                ));
            }
            Ok(RexTargetSelector::HumanSession { .. } | RexTargetSelector::HumanBlock { .. }) => {
                return Err(RexWriteError::not_sent(
                    "invalid_target",
                    "human label selectors are discovery-only and never authorize writes; use canonical 'rex:session:<uuid>/block:<uuid>' or 'terminal_ref'",
                ));
            }
            Err(err) => return Err(RexWriteError::from_pre_write_rex_error(err)),
        },
        None => None,
    };

    if let (Some(parsed), Some((target_sid, target_bid))) = (&parsed_ref, &parsed_target)
        && (parsed.session_id != *target_sid || parsed.block_id != *target_bid)
    {
        return Err(RexWriteError::not_sent(
            "invalid_target",
            format!(
                "target '{}' conflicts with terminal_ref object '{}'",
                canonical_address(target_sid, target_bid),
                canonical_address(&parsed.session_id, &parsed.block_id)
            ),
        ));
    }

    let (session_id, block_id) = match (&parsed_ref, &parsed_target) {
        (Some(parsed), _) => (parsed.session_id.clone(), parsed.block_id.clone()),
        (None, Some((sid, bid))) => (sid.clone(), bid.clone()),
        (None, None) => unreachable!("checked above"),
    };

    check_readonly_guard(method)?;

    // G3 ownership-by-receipt gate: refuse user blocks before opening any network connection.
    // `kill` additionally recognizes its own in-flight/terminal receipt phases so a
    // fresh key can fail closed without another close request.
    let endpoint_identity = endpoint.hashed_endpoint_identity();
    let phases: &[&str] = if matches!(
        method,
        TERMINAL_KILL_METHOD | TERMINAL_EXEC_METHOD | TERMINAL_PUT_METHOD | TERMINAL_LABEL_METHOD
    ) {
        &["active", "kill_in_flight", "kill_unknown", "kill_accepted"]
    } else {
        &["active"]
    };
    let (receipt, receipt_phase) = match find_creation_receipt_for_block_in_phases(
        store,
        &endpoint_identity,
        &session_id,
        &block_id,
        phases,
    ) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return Err(RexWriteError::not_sent(
                "creation_receipt_missing",
                format!(
                    "refusing write to rex block '{}/{}': no matching runtime creation receipt on endpoint '{explicit_alias}'; labels never authorize writes",
                    session_id, block_id
                ),
            ));
        }
        Err(error) => {
            return Err(RexWriteError::not_sent(
                "state_store_unavailable",
                format!("cannot verify runtime creation receipt: {error}"),
            ));
        }
    };

    Ok(ResolvedRexWriteTarget {
        explicit_alias,
        endpoint_identity,
        session_id,
        block_id,
        parsed_ref,
        expected_generation,
        receipt,
        receipt_phase,
    })
}

#[cfg(unix)]
async fn open_and_verify_rex_write_block(
    endpoint: &RexEndpoint,
    target: &ResolvedRexWriteTarget,
    deadline: Instant,
) -> Result<VerifiedRexWriteSession, RexWriteError> {
    let mut session = open_write_session(endpoint, deadline).await?;
    let outcome = async {
        let live_endpoint_gen = endpoint_generation_string(&session.generation);

        if live_endpoint_gen != target.receipt.endpoint_generation
            || session.generation.instance_id != target.receipt.instance_id
        {
            return Err(RexWriteError::unknown(
                "server_restarted",
                "rex server restarted since this block's creation receipt was recorded; refusing write with unknown delivery state",
            ));
        }

        if let Some(ref parsed) = target.parsed_ref
            && parsed.endpoint_generation != live_endpoint_gen
        {
            return Err(RexWriteError::unknown(
                "stale_generation",
                "rex terminal_ref endpoint_generation does not match live server generation",
            ));
        }

        if let Some(expected) = target.expected_generation.as_deref() {
            let live_obj_gen =
                object_generation_string(&session.generation, &target.session_id, &target.block_id);
            if expected != live_endpoint_gen && expected != live_obj_gen {
                return Err(RexWriteError::unknown(
                    "stale_generation",
                    "expected_generation does not match the live rex endpoint/block generation",
                ));
            }
        }

        let list_timeout = deadline.saturating_duration_since(Instant::now());
        let (blocks_payload, pre_event) = session
            .conn
            .call_with_timeout_observing(
                "session.list_blocks",
                json!({ "session_id": target.session_id }),
                list_timeout,
                Some((&target.session_id, &target.block_id)),
            )
            .await
            .map_err(RexWriteError::from_pre_write_rex_error)?;

        if let Some(event_code) = pre_event {
            return Err(RexWriteError::unknown(
                event_code,
                format!(
                    "target lifecycle event '{event_code}' arrived before write; refusing write with unknown state"
                ),
            ));
        }

        let blocks = blocks_payload
            .get("blocks")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                RexWriteError::not_sent(
                    "protocol_error",
                    "session.list_blocks did not return a blocks array",
                )
            })?;
        let block_placements = rex_block_placement_snapshot(blocks);
        let block = blocks
            .iter()
            .find(|entry| {
                entry.get("block_id").and_then(Value::as_str) == Some(target.block_id.as_str())
            })
            .ok_or_else(|| {
                RexWriteError::not_sent(
                    "target_not_found",
                    format!(
                        "block {} is not in session {}",
                        target.block_id, target.session_id
                    ),
                )
            })?;

        ensure_terminal_block(&target.block_id, block)
            .map_err(RexWriteError::from_pre_write_rex_error)?;
        if let Some(live_flavor) = block.get("flavor").and_then(Value::as_str)
            && live_flavor != target.receipt.flavor
        {
            return Err(RexWriteError::unknown(
                "stale_target",
                format!(
                    "block {} flavor '{live_flavor}' disagrees with creation receipt flavor '{}'",
                    target.block_id, target.receipt.flavor
                ),
            ));
        }
        if let Some(block_host_id) = block.get("host_id").and_then(Value::as_str)
            && !session.host_id.is_empty()
            && block_host_id != session.host_id
        {
            return Err(RexWriteError::not_sent(
                "cross_machine_unsupported",
                "refusing write to remote-hosted rex block",
            ));
        }

        let placement = block.get("placement").and_then(Value::as_str);
        if placement != Some("placed") {
            return Err(RexWriteError::unknown(
                "block_detached",
                format!(
                    "block {} is detached (placement={:?}); refusing write with unknown delivery state",
                    target.block_id,
                    placement.unwrap_or("missing")
                ),
            ));
        }

        let canonical = canonical_address(&target.session_id, &target.block_id);
        let terminal_ref = terminal_ref_for(
            endpoint,
            &session.generation,
            &target.session_id,
            &target.block_id,
        );
        let object_generation =
            object_generation_string(&session.generation, &target.session_id, &target.block_id);
        Ok((
            live_endpoint_gen,
            canonical,
            terminal_ref,
            object_generation,
            block_placements,
        ))
    }
    .await;

    match outcome {
        Ok((live_endpoint_gen, canonical, terminal_ref, object_generation, block_placements)) => {
            Ok(VerifiedRexWriteSession {
                session,
                live_endpoint_gen,
                canonical,
                terminal_ref,
                object_generation,
                block_placements,
            })
        }
        Err(err) => {
            session.close().await;
            Err(err)
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn rex_write_response_base(
    endpoint: &RexEndpoint,
    method: &str,
    target: &ResolvedRexWriteTarget,
    verified: &VerifiedRexWriteSession,
    receipt_state: ReceiptState,
    write_receipt: Value,
) -> Value {
    let ok = receipt_state == ReceiptState::Sent;
    let mut obj = json!({
        "ok": ok,
        "method": method,
        "runtime": "rex",
        "backend_kind": "rex",
        "backend_instance": target.explicit_alias,
        "delivery_state": receipt_state.delivery_state(),
        "receipt_state": receipt_state.as_str(),
        "write_receipt": write_receipt,
        "conditional": false,
        "fallback_allowed": false,
        "endpoint_identity": target.endpoint_identity,
        "endpoint_generation": verified.live_endpoint_gen,
        "session_id": target.session_id,
        "pane_id": target.block_id,
        "block_id": target.block_id,
        "target": verified.canonical,
        "terminal_ref": verified.terminal_ref,
        "creation_receipt_op_id": target.receipt.op_id,
        "identity": {
            "backend_kind": "rex",
            "backend_instance": endpoint.alias,
            "endpoint_identity": target.endpoint_identity,
            "endpoint_generation": verified.live_endpoint_gen,
            "object_id": target.block_id,
            "object_generation": verified.object_generation,
        },
        "capabilities": capabilities_json(),
    });
    if receipt_state == ReceiptState::Accepted
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("code".to_owned(), json!("delivery_accepted"));
        map.insert("retryable".to_owned(), json!(false));
    }
    obj
}

/// Handles `herdr_mcp.terminal.send` (`mode: "write" | "paste"`) on a registered local Rex endpoint.
///
/// Rex has no conditional `if` equivalent: sends are unconditional, require an
/// explicit `backend_instance` selector, and are permitted ONLY on runtime-created
/// blocks with a matching durable creation receipt. `mode: "write"` checks
/// `bytes_written` for `delivered`; `mode: "paste"` only receives an upstream
/// `block.event` ACK and therefore settles as `accepted` (`ok: false`,
/// `code: "delivery_accepted"`, `retryable: false`).
#[cfg(unix)]
pub(crate) async fn op_send(
    endpoint: &RexEndpoint,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_SEND_METHOD;
    if let Err(err) = validate_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "text",
            "mode",
            "if",
            "force",
            "wait",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }
    if let Err(err) = validate_false_or_omitted(
        object,
        "force",
        method,
        "force=true is prohibited on herdr_mcp.terminal.send",
    ) {
        return err.into_json(method);
    }
    if let Err(err) = validate_false_or_omitted(
        object,
        "wait",
        method,
        "wait=true is unsupported on herdr_mcp.terminal.send; send asynchronously and observe with terminal.read",
    ) {
        return err.into_json(method);
    }
    if object.get("if").is_some_and(|v| !v.is_null()) {
        return RexWriteError::not_sent(
            "unsupported",
            "Rex has no conditional 'if' send primitive; herdr_mcp.terminal.send on Rex is unconditional (omit 'if' and pass explicit 'backend_instance')",
        )
        .into_json(method);
    }

    let Some(text) = object.get("text").and_then(Value::as_str) else {
        return RexWriteError::not_sent(
            "invalid_params",
            "herdr_mcp.terminal.send requires a non-empty string 'text'",
        )
        .into_json(method);
    };
    if let Err(err) = validate_rex_send_text(text) {
        return err.into_json(method);
    }

    let send_mode = match object.get("mode") {
        None | Some(Value::Null) => RexSendMode::Write,
        Some(Value::String(raw)) if raw == "write" => RexSendMode::Write,
        Some(Value::String(raw)) if raw == "paste" => RexSendMode::Paste,
        Some(_) => {
            return RexWriteError::not_sent(
                "invalid_params",
                "herdr_mcp.terminal.send 'mode' for Rex must be 'write' or 'paste'",
            )
            .into_json(method);
        }
    };

    let target = match resolve_rex_write_target(endpoint, store, object, method) {
        Ok(target) => target,
        Err(err) => return err.into_json(method),
    };
    let mut verified = match open_and_verify_rex_write_block(endpoint, &target, deadline).await {
        Ok(verified) => verified,
        Err(err) => return err.into_json(method),
    };

    let outcome = async {
        // Transmit on THIS EXACT SAME attach connection.
        let write_timeout = deadline.saturating_duration_since(Instant::now());
        let bytes_written = match send_mode {
            RexSendMode::Write => {
                let reply = verified
                    .session
                    .conn
                    .call_mutation(
                        "block.method",
                        json!({
                            "session_id": target.session_id,
                            "block_id": target.block_id,
                            "method": "write",
                            "args": { "data": text },
                        }),
                        write_timeout,
                        Some((&target.session_id, &target.block_id)),
                    )
                    .await?;
                let written = reply.get("bytes_written").and_then(Value::as_u64);
                if written != Some(text.len() as u64) {
                    return Err(RexWriteError::unknown(
                        "partial_write",
                        format!(
                            "rex write reported bytes_written={written:?} for {} byte payload; delivery is unknown",
                            text.len()
                        ),
                    ));
                }
                written
            }
            RexSendMode::Paste => {
                let reply = verified
                    .session
                    .conn
                    .call_mutation(
                        "block.event",
                        json!({
                            "session_id": target.session_id,
                            "block_id": target.block_id,
                            "event": {
                                "type": "paste",
                                "payload": { "text": text },
                            },
                        }),
                        write_timeout,
                        Some((&target.session_id, &target.block_id)),
                    )
                    .await?;
                if !reply.is_object() {
                    return Err(RexWriteError::unknown(
                        "protocol_error",
                        "rex paste returned a malformed response payload; delivery is unknown",
                    ));
                }
                None
            }
        };

        let (receipt_state, write_receipt, extra_msg) = match send_mode {
            RexSendMode::Write => (
                ReceiptState::Sent,
                json!({"state": ReceiptState::Sent.as_str(), "mode": send_mode.as_str(), "bytes_written": bytes_written}),
                None,
            ),
            RexSendMode::Paste => (
                ReceiptState::Accepted,
                json!({"state": ReceiptState::Accepted.as_str(), "mode": send_mode.as_str(), "bytes_written": Value::Null}),
                Some("rex acknowledged the paste event; terminal effect is not verified by the server ACK"),
            ),
        };
        let mut resp = rex_write_response_base(
            endpoint,
            method,
            &target,
            &verified,
            receipt_state,
            write_receipt,
        );
        if let Some(map) = resp.as_object_mut() {
            map.insert("mode".to_owned(), json!(send_mode.as_str()));
            map.insert("bytes_written".to_owned(), json!(bytes_written));
            if let Some(msg) = extra_msg {
                map.insert("message".to_owned(), json!(msg));
            }
        }
        Ok(resp)
    }
    .await;

    verified.session.close().await;
    match outcome {
        Ok(value) => value,
        Err(err) => err.into_json(method),
    }
}

const REX_KEYS_MAX_ITEMS: usize = 64;
const REX_KEYS_MAX_TOKEN_BYTES: usize = 32;

#[derive(Debug, Clone)]
struct RexKeySpec {
    key: &'static str,
    mods: String,
    press_consumed_mods: String,
    press_text: String,
    unshifted_codepoint: u32,
}

fn is_rex_submit_key(raw: &str) -> bool {
    matches!(
        raw.to_ascii_lowercase().as_str(),
        "enter" | "return" | "kp_enter" | "ctrl+m" | "ctrl+j"
    )
}

fn is_rex_interrupt_key(raw: &str) -> bool {
    matches!(
        raw.to_ascii_lowercase().as_str(),
        "ctrl+c" | "ctrl+d" | "ctrl+z" | "ctrl+\\"
    )
}

struct RexNamedKey {
    key: &'static str,
    implies_shift: bool,
    printable: Option<(char, u32)>,
}

fn map_rex_named_key(token: &str) -> Option<RexNamedKey> {
    let (key, implies_shift, printable) = match token {
        "enter" | "return" => ("enter", false, None),
        "kp_enter" => ("numpad_enter", false, None),
        "tab" => ("tab", false, None),
        "backtab" => ("tab", true, None),
        "escape" | "esc" => ("escape", false, None),
        "backspace" | "bspace" | "bs" => ("backspace", false, None),
        "delete" | "del" | "dc" => ("delete", false, None),
        "insert" | "ins" | "ic" => ("insert", false, None),
        "space" => ("space", false, Some((' ', 32))),
        "up" => ("arrow_up", false, None),
        "down" => ("arrow_down", false, None),
        "left" => ("arrow_left", false, None),
        "right" => ("arrow_right", false, None),
        "home" => ("home", false, None),
        "end" => ("end", false, None),
        "pageup" | "page_up" | "pgup" | "ppage" => ("page_up", false, None),
        "pagedown" | "page_down" | "pgdn" | "npage" => ("page_down", false, None),
        "f1" => ("f1", false, None),
        "f2" => ("f2", false, None),
        "f3" => ("f3", false, None),
        "f4" => ("f4", false, None),
        "f5" => ("f5", false, None),
        "f6" => ("f6", false, None),
        "f7" => ("f7", false, None),
        "f8" => ("f8", false, None),
        "f9" => ("f9", false, None),
        "f10" => ("f10", false, None),
        "f11" => ("f11", false, None),
        "f12" => ("f12", false, None),
        _ => return None,
    };
    Some(RexNamedKey {
        key,
        implies_shift,
        printable,
    })
}

fn map_rex_printable_ascii(ch: char) -> Option<(&'static str, bool, char, u32)> {
    // Returns (rex_key_name, shifted_in_us_layout, typed_char, unshifted_codepoint)
    const LETTERS: [&str; 26] = [
        "key_a", "key_b", "key_c", "key_d", "key_e", "key_f", "key_g", "key_h", "key_i", "key_j",
        "key_k", "key_l", "key_m", "key_n", "key_o", "key_p", "key_q", "key_r", "key_s", "key_t",
        "key_u", "key_v", "key_w", "key_x", "key_y", "key_z",
    ];
    const DIGITS: [&str; 10] = [
        "digit_0", "digit_1", "digit_2", "digit_3", "digit_4", "digit_5", "digit_6", "digit_7",
        "digit_8", "digit_9",
    ];
    match ch {
        'a'..='z' => Some((
            LETTERS[(ch as usize) - ('a' as usize)],
            false,
            ch,
            ch as u32,
        )),
        'A'..='Z' => {
            let lower = ch.to_ascii_lowercase();
            Some((
                LETTERS[(lower as usize) - ('a' as usize)],
                true,
                ch,
                lower as u32,
            ))
        }
        '0'..='9' => Some((DIGITS[(ch as usize) - ('0' as usize)], false, ch, ch as u32)),
        '-' => Some(("minus", false, ch, ch as u32)),
        '_' => Some(("minus", true, ch, '-' as u32)),
        '=' => Some(("equal", false, ch, ch as u32)),
        '+' => Some(("equal", true, ch, '=' as u32)),
        '[' => Some(("bracket_left", false, ch, ch as u32)),
        '{' => Some(("bracket_left", true, ch, '[' as u32)),
        ']' => Some(("bracket_right", false, ch, ch as u32)),
        '}' => Some(("bracket_right", true, ch, ']' as u32)),
        '\\' => Some(("backslash", false, ch, ch as u32)),
        '|' => Some(("backslash", true, ch, '\\' as u32)),
        ';' => Some(("semicolon", false, ch, ch as u32)),
        ':' => Some(("semicolon", true, ch, ';' as u32)),
        '\'' => Some(("quote", false, ch, ch as u32)),
        '"' => Some(("quote", true, ch, '\'' as u32)),
        '`' => Some(("backquote", false, ch, ch as u32)),
        '~' => Some(("backquote", true, ch, '`' as u32)),
        ',' => Some(("comma", false, ch, ch as u32)),
        '<' => Some(("comma", true, ch, ',' as u32)),
        '.' => Some(("period", false, ch, ch as u32)),
        '>' => Some(("period", true, ch, '.' as u32)),
        '/' => Some(("slash", false, ch, ch as u32)),
        '?' => Some(("slash", true, ch, '/' as u32)),
        '!' => Some(("digit_1", true, ch, '1' as u32)),
        '@' => Some(("digit_2", true, ch, '2' as u32)),
        '#' => Some(("digit_3", true, ch, '3' as u32)),
        '$' => Some(("digit_4", true, ch, '4' as u32)),
        '%' => Some(("digit_5", true, ch, '5' as u32)),
        '^' => Some(("digit_6", true, ch, '6' as u32)),
        '&' => Some(("digit_7", true, ch, '7' as u32)),
        '*' => Some(("digit_8", true, ch, '8' as u32)),
        '(' => Some(("digit_9", true, ch, '9' as u32)),
        ')' => Some(("digit_0", true, ch, '0' as u32)),
        _ => None,
    }
}

fn format_rex_mods(ctrl: bool, alt: bool, shift: bool, sup: bool) -> String {
    let mut parts = Vec::with_capacity(4);
    if ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    if sup {
        parts.push("super");
    }
    parts.join("+")
}

fn map_key_token_to_rex(raw: &str) -> Option<RexKeySpec> {
    if raw.is_empty()
        || raw.len() > REX_KEYS_MAX_TOKEN_BYTES
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    let mut chars = raw.chars();
    if let Some(ch) = chars.next()
        && chars.next().is_none()
        && ch.is_ascii_graphic()
    {
        let (key, shifted, typed, unshifted_cp) = map_rex_printable_ascii(ch)?;
        let mods = if shifted { "shift" } else { "" };
        return Some(RexKeySpec {
            key,
            mods: mods.to_owned(),
            press_consumed_mods: mods.to_owned(),
            press_text: typed.to_string(),
            unshifted_codepoint: unshifted_cp,
        });
    }

    let lower = raw.to_ascii_lowercase();
    let (prefix, base) = match lower.rsplit_once('+') {
        Some((prefix, base)) => (Some(prefix), base),
        None => (None, lower.as_str()),
    };

    let mut has_ctrl = false;
    let mut has_alt = false;
    let mut has_shift = false;
    let mut has_super = false;
    if let Some(prefix) = prefix {
        if prefix.is_empty() {
            return None;
        }
        let mut seen = std::collections::HashSet::new();
        for modifier in prefix.split('+') {
            let canonical = match modifier {
                "ctrl" => {
                    has_ctrl = true;
                    "ctrl"
                }
                "alt" => {
                    has_alt = true;
                    "alt"
                }
                "shift" => {
                    has_shift = true;
                    "shift"
                }
                "super" | "meta" => {
                    has_super = true;
                    "super"
                }
                _ => return None,
            };
            if !seen.insert(canonical) {
                return None;
            }
        }
        if seen.is_empty() {
            return None;
        }
    }

    if let Some(named) = map_rex_named_key(base) {
        let shift = has_shift || named.implies_shift;
        let mods = format_rex_mods(has_ctrl, has_alt, shift, has_super);
        let (press_text, unshifted_codepoint) = match named.printable {
            Some((ch, cp)) if !has_ctrl && !has_alt && !has_super => (ch.to_string(), cp),
            Some((_, cp)) => (String::new(), cp),
            None => (String::new(), 0),
        };
        return Some(RexKeySpec {
            key: named.key,
            mods,
            press_consumed_mods: String::new(),
            press_text,
            unshifted_codepoint,
        });
    }

    let mut base_chars = base.chars();
    let base_ch = base_chars.next()?;
    if base_chars.next().is_some() || !base_ch.is_ascii_graphic() {
        return None;
    }
    let (key, _, _, unshifted_cp) = map_rex_printable_ascii(base_ch)?;
    let mods = format_rex_mods(has_ctrl, has_alt, has_shift, has_super);
    let non_shift_mod = has_ctrl || has_alt || has_super;
    let press_text = if non_shift_mod {
        String::new()
    } else if has_shift {
        base_ch.to_ascii_uppercase().to_string()
    } else {
        base_ch.to_string()
    };
    let press_consumed_mods = if has_shift && !non_shift_mod {
        "shift".to_owned()
    } else {
        String::new()
    };
    Some(RexKeySpec {
        key,
        mods,
        press_consumed_mods,
        press_text,
        unshifted_codepoint: unshifted_cp,
    })
}

fn validate_and_map_rex_keys(
    object: &Map<String, Value>,
    allow_submit: bool,
    allow_interrupt: bool,
) -> Result<Vec<RexKeySpec>, RexWriteError> {
    let Some(items) = object.get("keys").and_then(Value::as_array) else {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            "herdr_mcp.terminal.keys requires a non-empty 'keys' string array",
        ));
    };
    if items.is_empty() || items.len() > REX_KEYS_MAX_ITEMS {
        return Err(RexWriteError::not_sent(
            "invalid_params",
            format!("herdr_mcp.terminal.keys 'keys' must have 1..={REX_KEYS_MAX_ITEMS} entries"),
        ));
    }
    let mut specs = Vec::with_capacity(items.len());
    for item in items {
        let Some(token) = item.as_str() else {
            return Err(RexWriteError::not_sent(
                "invalid_params",
                "every entry in 'keys' must be a string",
            ));
        };
        let Some(spec) = map_key_token_to_rex(token) else {
            return Err(RexWriteError::not_sent(
                "invalid_params",
                format!("unsupported or malformed rex key token '{token}'"),
            ));
        };
        if is_rex_submit_key(token) && !allow_submit {
            return Err(RexWriteError::not_sent(
                "submit_key_authorization_required",
                format!(
                    "submit key '{token}' requires explicit allow_submit=true on herdr_mcp.terminal.keys"
                ),
            ));
        }
        if is_rex_interrupt_key(token) && !allow_interrupt {
            return Err(RexWriteError::not_sent(
                "interrupt_key_authorization_required",
                format!(
                    "interrupt key '{token}' requires explicit allow_interrupt=true on herdr_mcp.terminal.keys"
                ),
            ));
        }
        specs.push(spec);
    }
    Ok(specs)
}

fn rex_key_event_payload(
    session_id: &str,
    block_id: &str,
    spec: &RexKeySpec,
    action: &str,
) -> Value {
    let (consumed_mods, text) = if action == "press" {
        (spec.press_consumed_mods.as_str(), spec.press_text.as_str())
    } else {
        ("", "")
    };
    json!({
        "session_id": session_id,
        "block_id": block_id,
        "event": {
            "type": "key",
            "payload": {
                "key": spec.key,
                "mods": spec.mods,
                "consumed_mods": consumed_mods,
                "text": text,
                "unshifted_codepoint": spec.unshifted_codepoint,
                "composing": false,
                "action": action,
            },
        },
    })
}

/// Executes `herdr_mcp.terminal.keys` via `block.event` (`type: "key"`,
/// `press` + `release` per key) on a runtime-created Rex block. Because Rex
/// returns only `{}` ACK without PTY delivery confirmation, full-sequence ACK
/// settles as `accepted` (`ok: false`, `code: "delivery_accepted"`,
/// `retryable: false`); any dropped response or mid-batch failure stops
/// sending remaining frames immediately and returns `unknown`.
#[cfg(unix)]
pub(crate) async fn op_keys(
    endpoint: &RexEndpoint,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_KEYS_METHOD;
    if let Err(err) = validate_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "keys",
            "allow_submit",
            "allow_interrupt",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }

    let allow_submit = match optional_bool_default_false(object, "allow_submit", method) {
        Ok(value) => value,
        Err(err) => return err.into_json(method),
    };
    let allow_interrupt = match optional_bool_default_false(object, "allow_interrupt", method) {
        Ok(value) => value,
        Err(err) => return err.into_json(method),
    };
    let specs = match validate_and_map_rex_keys(object, allow_submit, allow_interrupt) {
        Ok(specs) => specs,
        Err(err) => return err.into_json(method),
    };

    let target = match resolve_rex_write_target(endpoint, store, object, method) {
        Ok(target) => target,
        Err(err) => return err.into_json(method),
    };
    let mut verified = match open_and_verify_rex_write_block(endpoint, &target, deadline).await {
        Ok(verified) => verified,
        Err(err) => return err.into_json(method),
    };

    let key_count = specs.len();
    let total_frames = key_count * 2;
    let outcome = async {
        let mut frames_acked = 0usize;
        let mut frame_idx = 0usize;
        for spec in &specs {
            for action in ["press", "release"] {
                let payload =
                    rex_key_event_payload(&target.session_id, &target.block_id, spec, action);
                let write_timeout = deadline.saturating_duration_since(Instant::now());
                match verified
                    .session
                    .conn
                    .call_mutation(
                        "block.event",
                        payload,
                        write_timeout,
                        Some((&target.session_id, &target.block_id)),
                    )
                    .await
                {
                    Ok(reply) => {
                        if !reply.is_object() {
                            return Err(RexWriteError::unknown(
                                "protocol_error",
                                format!(
                                    "rex block.event key frame {frame_idx}/{total_frames} returned a malformed response; stopping remaining frames with unknown state"
                                ),
                            )
                            .with_details(json!({
                                "frames_acked": frames_acked,
                                "frames_total": total_frames,
                                "failed_frame_index": frame_idx,
                            })));
                        }
                        frames_acked += 1;
                    }
                    Err(mut err) => {
                        // Once any earlier frame was sent/ACKed, any subsequent
                        // failure (even a definite server rejection or timeout)
                        // is a partial commit -> `unknown`, and we stop
                        // sending remaining frames immediately.
                        if frame_idx > 0 {
                            err.receipt_state = ReceiptState::Unknown;
                            err.retryable = false;
                        }
                        err.details = json!({
                            "frames_acked": frames_acked,
                            "frames_total": total_frames,
                            "failed_frame_index": frame_idx,
                            "inner_details": err.details,
                        });
                        return Err(err);
                    }
                }
                frame_idx += 1;
            }
        }

        let mut resp = rex_write_response_base(
            endpoint,
            method,
            &target,
            &verified,
            ReceiptState::Accepted,
            json!({
                "state": ReceiptState::Accepted.as_str(),
                "mode": "key",
                "frames_acked": frames_acked,
                "frames_total": total_frames,
            }),
        );
        if let Some(map) = resp.as_object_mut() {
            map.insert("keys_sent".to_owned(), json!(key_count));
            map.insert("frames_acked".to_owned(), json!(frames_acked));
            map.insert(
                "message".to_owned(),
                json!("rex acknowledged all key event frames; PTY input delivery is not verified by the server ACK"),
            );
        }
        Ok(resp)
    }
    .await;

    verified.session.close().await;
    match outcome {
        Ok(value) => value,
        Err(err) => err.into_json(method),
    }
}

#[cfg(unix)]
fn compare_rex_close_siblings(
    before: &RexBlockPlacementSnapshot,
    after: &RexBlockPlacementSnapshot,
    target_block_id: &str,
) -> bool {
    before.iter().all(|(block_id, before_placement)| {
        block_id == target_block_id || after.get(block_id) == Some(before_placement)
    })
}

#[cfg(unix)]
async fn observe_rex_close_independent(
    endpoint: &RexEndpoint,
    target: &ResolvedRexWriteTarget,
    before: &RexBlockPlacementSnapshot,
    deadline: Instant,
) -> Value {
    let mut session = match open_write_session(endpoint, deadline).await {
        Ok(session) => session,
        Err(err) => {
            return json!({
                "state": "unavailable",
                "error_code": err.code,
                "independent_connection": true,
                "program_exit_proven": false,
            });
        }
    };
    let timeout = deadline.saturating_duration_since(Instant::now());
    let observed = session
        .conn
        .call_with_timeout_observing(
            "session.list_blocks",
            json!({ "session_id": target.session_id }),
            timeout,
            None,
        )
        .await;
    session.close().await;
    let (payload, _) = match observed {
        Ok(value) => value,
        Err(err) => {
            return json!({
                "state": "unavailable",
                "error_code": err.kind,
                "independent_connection": true,
                "program_exit_proven": false,
            });
        }
    };
    let Some(blocks) = payload.get("blocks").and_then(Value::as_array) else {
        return json!({
            "state": "unavailable",
            "error_code": "protocol_error",
            "independent_connection": true,
            "program_exit_proven": false,
        });
    };
    let after = rex_block_placement_snapshot(blocks);
    let target_present = after.contains_key(&target.block_id);
    let siblings_unchanged = compare_rex_close_siblings(before, &after, &target.block_id);
    json!({
        "state": if target_present {
            "target_present"
        } else if siblings_unchanged {
            "target_absent_siblings_unchanged"
        } else {
            "target_absent_siblings_changed"
        },
        "target_present": target_present,
        "siblings_unchanged": siblings_unchanged,
        "independent_connection": true,
        "program_exit_proven": false,
    })
}

/// Rex `terminal.label` writes herdr-side managed metadata for a
/// receipt-owned block. It never mutates the rex object (no native rename)
/// and never authorizes any write, so a successful durable metadata write
/// settles `delivered`.
#[cfg(unix)]
fn check_active_rex_receipt(phase: &str, verb: &str) -> Result<(), RexWriteError> {
    match phase {
        "active" => Ok(()),
        "kill_accepted" => Err(RexWriteError::not_sent(
            "kill_already_accepted",
            format!("this rex block already has an accepted close; refusing {verb}"),
        )),
        _ => Err(RexWriteError::not_sent(
            "kill_outcome_unknown",
            format!(
                "this rex block's creation receipt is not in the active phase; refusing {verb}"
            ),
        )),
    }
}

#[cfg(unix)]
pub(crate) async fn op_label(
    endpoint: &RexEndpoint,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_LABEL_METHOD;
    if let Err(err) = validate_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "label",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }
    let label = match crate::terminal_metadata::validate_label_arg(object) {
        Ok(label) => label,
        Err(message) => {
            return RexWriteError::not_sent("invalid_params", message).into_json(method);
        }
    };

    let target = match resolve_rex_write_target(endpoint, store, object, method) {
        Ok(target) => target,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = check_active_rex_receipt(&target.receipt_phase, "label") {
        return err.into_json(method);
    }
    let verified = match open_and_verify_rex_write_block(endpoint, &target, deadline).await {
        Ok(verified) => verified,
        Err(err) => return err.into_json(method),
    };
    let endpoint_identity = target.endpoint_identity.clone();
    let mut projected = json!({
        "runtime": "rex",
        "backend_kind": "rex",
        "backend_instance": endpoint.alias,
        "endpoint_identity": endpoint_identity,
        "endpoint_generation": verified.live_endpoint_gen,
        "session_id": target.session_id,
        "pane_id": target.block_id,
        "canonical": verified.canonical,
        "target": verified.canonical,
        "terminal_ref": verified.terminal_ref,
        "object_generation": verified.object_generation,
        "identity": {
            "backend_kind": "rex",
            "backend_instance": endpoint.alias,
            "endpoint_identity": endpoint_identity,
            "endpoint_generation": verified.live_endpoint_gen,
            "object_id": target.block_id,
            "object_generation": verified.object_generation,
        },
        "capabilities": capabilities_json(),
    });
    let Some(key) = crate::terminal_metadata::TerminalObjectKey::from_terminal_json(&projected)
    else {
        return RexWriteError::not_sent("internal_error", "rex metadata identity is incomplete")
            .into_json(method);
    };
    if let Err(error) = crate::terminal_metadata::write_label(
        store,
        &key,
        label.clone(),
        &target.receipt.op_id,
        now_epoch_ms_i64(),
    ) {
        return RexWriteError::not_sent("state_store_unavailable", error).into_json(method);
    }
    projected["ok"] = json!(true);
    projected["method"] = json!(method);
    projected["fallback_allowed"] = json!(false);
    projected["delivery_state"] = json!("delivered");
    projected["label"] = label.map_or(Value::Null, |text| json!(text));
    projected["creation_receipt_op_id"] = json!(target.receipt.op_id);
    projected
}

#[cfg(unix)]
pub(crate) async fn op_put(
    endpoint: &RexEndpoint,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_PUT_METHOD;
    if let Err(err) = validate_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "source_path",
            "content_base64",
            "name",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }
    let target = match resolve_rex_write_target(endpoint, store, object, method) {
        Ok(target) => target,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = check_active_rex_receipt(&target.receipt_phase, "put") {
        return err.into_json(method);
    }
    let verified = match open_and_verify_rex_write_block(endpoint, &target, deadline).await {
        Ok(verified) => verified,
        Err(err) => return err.into_json(method),
    };
    let payload = match crate::terminal_ops::extract_and_validate_put_payload(object) {
        Ok(payload) => payload,
        Err(err) => {
            verified.session.close().await;
            return if err.delivery_state == "unknown" {
                RexWriteError::unknown(err.code, err.message).into_json(method)
            } else {
                RexWriteError::not_sent(err.code, err.message).into_json(method)
            };
        }
    };
    let published = match crate::terminal_ops::publish_put_to_receipt_inbox(
        &target.receipt.cwd,
        &target.receipt.op_id,
        &payload,
    ) {
        Ok(path) => path,
        Err(err) => {
            verified.session.close().await;
            return if err.delivery_state == "unknown" {
                RexWriteError::unknown(err.code, err.message).into_json(method)
            } else {
                RexWriteError::not_sent(err.code, err.message).into_json(method)
            };
        }
    };
    let mut resp = rex_write_response_base(
        endpoint,
        method,
        &target,
        &verified,
        ReceiptState::Sent,
        json!({
            "state": ReceiptState::Sent.as_str(),
            "op": "put",
            "bytes": payload.bytes.len(),
            "sha256": payload.sha256,
        }),
    );
    verified.session.close().await;
    if let Some(map) = resp.as_object_mut() {
        map.insert("name".to_owned(), json!(payload.name));
        map.insert("path".to_owned(), json!(published.to_string_lossy()));
        map.insert("bytes".to_owned(), json!(payload.bytes.len()));
        map.insert("sha256".to_owned(), json!(payload.sha256));
        map.insert(
            "source_root".to_owned(),
            payload
                .source_root
                .as_ref()
                .map_or(Value::Null, |p| json!(p.to_string_lossy())),
        );
    }
    resp
}

/// Synchronous router entrypoint for `herdr_mcp.terminal.put` on Rex.
pub(crate) fn handle_put(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, object, deadline);
        RexWriteError::not_sent(
            "rex_unsupported_platform",
            "local rex Unix sockets are only supported on Unix platforms",
        )
        .into_json(TERMINAL_PUT_METHOD)
    }
    #[cfg(unix)]
    run_rex_write_confined(
        TERMINAL_PUT_METHOD,
        endpoint.clone(),
        object.clone(),
        deadline,
        RexWriteOp::Put,
    )
}

#[cfg(unix)]
pub(crate) async fn op_exec(
    endpoint: &RexEndpoint,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_EXEC_METHOD;
    if let Err(err) = validate_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "argv",
            "cwd",
            "confirm_timeout_ms",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }
    let argv = match crate::terminal_ops::validate_exec_argv(object) {
        Ok(argv) => argv,
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };
    let confirm_timeout = match crate::terminal_ops::parse_exec_confirm_timeout(object) {
        Ok(t) => t,
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };

    let target = match resolve_rex_write_target(endpoint, store, object, method) {
        Ok(target) => target,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = check_active_rex_receipt(&target.receipt_phase, "exec") {
        return err.into_json(method);
    }
    let shell = match crate::terminal_ops::verify_managed_shell_ready(store, &target.receipt.op_id)
    {
        Ok(shell) => shell,
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };
    let exec_cwd = match crate::terminal_ops::resolve_exec_cwd(object, Some(&target.receipt.cwd)) {
        Ok(cwd) => cwd,
        Err(err) => return RexWriteError::not_sent(err.code, err.message).into_json(method),
    };
    let mut verified = match open_and_verify_rex_write_block(endpoint, &target, deadline).await {
        Ok(verified) => verified,
        Err(err) => return err.into_json(method),
    };
    let job = match crate::terminal_ops::stage_exec_job(&shell, &argv, &exec_cwd) {
        Ok(job) => job,
        Err(err) => {
            verified.session.close().await;
            return RexWriteError::not_sent(err.code, err.message).into_json(method);
        }
    };

    let write_timeout = deadline.saturating_duration_since(Instant::now());
    let send_res = verified
        .session
        .conn
        .call_mutation(
            "block.method",
            json!({
                "session_id": target.session_id,
                "block_id": target.block_id,
                "method": "write",
                "args": { "data": job.launch_line },
            }),
            write_timeout,
            Some((&target.session_id, &target.block_id)),
        )
        .await;
    let reply = match send_res {
        Ok(reply) => reply,
        Err(err) => {
            if err.receipt_state == ReceiptState::NotSent {
                job.cleanup_before_send();
            }
            verified.session.close().await;
            return err.into_json(method);
        }
    };
    let expected_bytes = job.launch_line.len() as u64;
    if reply.get("bytes_written").and_then(Value::as_u64) != Some(expected_bytes) {
        verified.session.close().await;
        return RexWriteError::unknown(
            "partial_write",
            format!(
                "rex write reported bytes_written={:?} for {expected_bytes} byte exec launch",
                reply.get("bytes_written")
            ),
        )
        .into_json(method);
    }

    let conf = crate::terminal_ops::await_exec_start_confirmation(&job, confirm_timeout, deadline);
    // The `.started` proof is same-UID forgeable, so a rex write ACK plus
    // observed job start still settles only at the accepted receipt grade.
    let _ = conf;
    let receipt_state = ReceiptState::Accepted;
    let mut resp = rex_write_response_base(
        endpoint,
        method,
        &target,
        &verified,
        receipt_state,
        json!({
            "state": receipt_state.as_str(),
            "op": "exec",
            "bytes_written": expected_bytes,
            "exec_token": job.exec_token,
        }),
    );
    verified.session.close().await;
    if let Some(map) = resp.as_object_mut() {
        map.insert("cwd".to_owned(), json!(exec_cwd.to_string_lossy()));
    }
    crate::terminal_ops::apply_exec_confirmation(&mut resp, &job, conf);
    resp
}

/// Synchronous router entrypoint for `herdr_mcp.terminal.exec` on Rex.
pub(crate) fn handle_exec(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, object, deadline);
        RexWriteError::not_sent(
            "rex_unsupported_platform",
            "local rex Unix sockets are only supported on Unix platforms",
        )
        .into_json(TERMINAL_EXEC_METHOD)
    }
    #[cfg(unix)]
    run_rex_write_confined(
        TERMINAL_EXEC_METHOD,
        endpoint.clone(),
        object.clone(),
        deadline,
        RexWriteOp::Exec,
    )
}

/// `herdr_mcp.terminal.dispatch_agent` is closed on Rex: a rex block runs
/// arbitrary caller-controlled code, and the binding state file is forgeable
/// by that same process. No OS fact available to this runtime proves the live
/// block process is the declared supported agent, so the verb refuses with
/// `agent_identity_unverifiable` before any write; a caller-supplied
/// `agent_kind` label is never evidence of a real agent.
pub(crate) fn handle_dispatch_agent(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    _deadline: Instant,
) -> Value {
    let _ = endpoint;
    let method = TERMINAL_DISPATCH_AGENT_METHOD;
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }
    RexWriteError::not_sent(
        "agent_identity_unverifiable",
        "terminal.dispatch_agent is unsupported on rex blocks: the live block process identity cannot be verified as a supported agent through OS facts, and a caller-supplied agent_kind is not evidence",
    )
    .into_json(method)
}

/// Synchronous router entrypoint for `herdr_mcp.terminal.label` on Rex.
pub(crate) fn handle_label(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, object, deadline);
        RexWriteError::not_sent(
            "rex_unsupported_platform",
            "local rex Unix sockets are only supported on Unix platforms",
        )
        .into_json(TERMINAL_LABEL_METHOD)
    }
    #[cfg(unix)]
    run_rex_write_confined(
        TERMINAL_LABEL_METHOD,
        endpoint.clone(),
        object.clone(),
        deadline,
        RexWriteOp::Label,
    )
}

/// Rex `terminal.kill` is an explicit, non-undoable `block.close`. A correlated
/// close ACK settles at `accepted`: it is upstream evidence, but neither the
/// close event nor a later 404 proves child-process exit. The post-close view
/// is nevertheless re-read on a fresh connection and reported as observation.
#[cfg(unix)]
pub(crate) async fn op_kill(
    endpoint: &RexEndpoint,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_KILL_METHOD;
    if let Err(err) = validate_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = check_local_only(object.get("machine").and_then(Value::as_str)) {
        return RexWriteError::from_pre_write_rex_error(err).into_json(method);
    }

    let target = match resolve_rex_write_target(endpoint, store, object, method) {
        Ok(target) => target,
        Err(err) => return err.into_json(method),
    };
    match target.receipt_phase.as_str() {
        "active" => {}
        "kill_accepted" => {
            return RexWriteError::not_sent(
                "kill_already_accepted",
                "this rex block already has an accepted close; refusing to close it again",
            )
            .into_json(method);
        }
        _ => {
            return RexWriteError::unknown(
                "kill_outcome_unknown",
                "a prior close for this rex block is in flight or has unknown outcome; refusing to close it again",
            )
            .into_json(method);
        }
    }

    let mut verified = match open_and_verify_rex_write_block(endpoint, &target, deadline).await {
        Ok(verified) => verified,
        Err(err) => return err.into_json(method),
    };

    let outcome = async {
        if !set_rex_receipt_phase(store, &target.receipt, "active", "kill_in_flight")
            .map_err(|error| {
                RexWriteError::unknown(
                    "receipt_update_failed",
                    format!("cannot mark rex creation receipt kill_in_flight before close: {error}"),
                )
            })?
        {
            return Err(RexWriteError::unknown(
                "receipt_update_failed",
                "cannot reserve rex creation receipt for close; refusing mutation",
            ));
        }

        let write_timeout = deadline.saturating_duration_since(Instant::now());
        let raw = match verified
            .session
            .conn
            .call_mutation(
                "block.close",
                json!({
                    "session_id": target.session_id,
                    "block_id": target.block_id,
                    "keep_last": true,
                    "undoable": false,
                }),
                write_timeout,
                None,
            )
            .await
        {
            Ok(raw) => raw,
            Err(err) => {
                if err.receipt_state == ReceiptState::NotSent {
                    let _ = set_rex_receipt_phase(
                        store,
                        &target.receipt,
                        "kill_in_flight",
                        "active",
                    );
                } else {
                    let _ = set_rex_receipt_phase(
                        store,
                        &target.receipt,
                        "kill_in_flight",
                        "kill_unknown",
                    );
                }
                return Err(err);
            }
        };

        let ack_block_id = raw.get("block_id").and_then(Value::as_str);
        let ack_revision = raw.get("revision").and_then(Value::as_u64);
        if ack_block_id != Some(target.block_id.as_str()) || ack_revision.is_none() {
            let _ = set_rex_receipt_phase(
                store,
                &target.receipt,
                "kill_in_flight",
                "kill_unknown",
            );
            return Err(RexWriteError::unknown(
                "protocol_error",
                "block.close response did not echo the target block_id with a numeric revision; close outcome is unknown",
            ));
        }

        let receipt_update_error = match set_rex_receipt_phase(
            store,
            &target.receipt,
            "kill_in_flight",
            "kill_accepted",
        ) {
            Ok(true) => None,
            Ok(false) => Some("receipt phase changed concurrently".to_owned()),
            Err(error) => Some(error),
        };
        Ok((raw, receipt_update_error))
    }
    .await;

    let (raw, receipt_update_error) = match outcome {
        Ok(value) => value,
        Err(err) => {
            verified.session.close().await;
            return err.into_json(method);
        }
    };

    let revision = raw
        .get("revision")
        .and_then(Value::as_u64)
        .expect("validated close ACK revision");

    let mut write_receipt = json!({
        "state": ReceiptState::Accepted.as_str(),
        "op": "close",
        "ack_block_id": target.block_id,
        "revision": revision,
    });
    if let Some(error) = receipt_update_error.as_deref() {
        write_receipt["receipt_update_error"] = json!(error);
    }
    let mut resp = rex_write_response_base(
        endpoint,
        method,
        &target,
        &verified,
        ReceiptState::Accepted,
        write_receipt,
    );
    let before = verified.block_placements.clone();
    verified.session.close().await;
    let observation = observe_rex_close_independent(endpoint, &target, &before, deadline).await;
    if let Some(map) = resp.as_object_mut() {
        map.insert(
            "close_ack".to_owned(),
            json!({"block_id": target.block_id, "revision": revision}),
        );
        map.insert("post_close_observation".to_owned(), observation);
        map.insert(
            "message".to_owned(),
            json!("rex close ACK correlated to the target block was accepted; independent observation reports block visibility only and does not prove child-process exit"),
        );
        if let Some(error) = receipt_update_error {
            map.insert("receipt_update_error".to_owned(), json!(error));
        }
    }
    resp
}

#[cfg(unix)]
fn resolve_default_state_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("HERDR_MCP_STATE_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let paths = crate::paths::RuntimePaths::discover()?;
    Ok(paths.default_candidate_state_dir())
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum RexWriteOp {
    Run,
    Send,
    Keys,
    Kill,
    Label,
    Put,
    Exec,
}

#[cfg(unix)]
fn run_rex_write_confined(
    method: &'static str,
    endpoint: RexEndpoint,
    object: Map<String, Value>,
    deadline: Instant,
    op: RexWriteOp,
) -> Value {
    let state_dir = match resolve_default_state_dir() {
        Ok(dir) => dir,
        Err(error) => {
            return RexWriteError::not_sent("state_store_unavailable", error).into_json(method);
        }
    };
    // A unit test declares the readonly gate for itself instead of the process
    // (`test_env::readonly`); carry that declaration onto the thread this write
    // runs on.
    #[cfg(test)]
    let declared_readonly = crate::test_env::readonly_declaration();
    let handle = std::thread::spawn(move || {
        #[cfg(test)]
        let _declared_readonly = crate::test_env::adopt_readonly(declared_readonly);
        let mut store = match StateStore::open_in_dir(&state_dir, "state") {
            Ok(store) => store,
            Err(error) => {
                return RexWriteError::not_sent("state_store_unavailable", error).into_json(method);
            }
        };
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                return RexWriteError::not_sent(
                    "internal_error",
                    format!("failed to start the rex write runtime: {error}"),
                )
                .into_json(method);
            }
        };
        match op {
            RexWriteOp::Run => runtime.block_on(op_run(&endpoint, &mut store, &object, deadline)),
            RexWriteOp::Send => runtime.block_on(op_send(&endpoint, &store, &object, deadline)),
            RexWriteOp::Keys => runtime.block_on(op_keys(&endpoint, &store, &object, deadline)),
            RexWriteOp::Kill => runtime.block_on(op_kill(&endpoint, &mut store, &object, deadline)),
            RexWriteOp::Label => {
                runtime.block_on(op_label(&endpoint, &mut store, &object, deadline))
            }
            RexWriteOp::Put => runtime.block_on(op_put(&endpoint, &store, &object, deadline)),
            RexWriteOp::Exec => runtime.block_on(op_exec(&endpoint, &store, &object, deadline)),
        }
    });

    let grace = deadline + Duration::from_secs(2);
    loop {
        if handle.is_finished() {
            return match handle.join() {
                Ok(value) => value,
                Err(_) => RexWriteError::unknown(
                    "internal_error",
                    "rex write operation panicked inside its isolated runtime; delivery is unknown",
                )
                .into_json(method),
            };
        }
        if Instant::now() >= grace {
            let mut resp = RexWriteError::unknown(
                "deadline_exceeded",
                "rex write operation did not finish within its deadline budget; delivery is unknown",
            )
            .into_json(method);
            resp["incomplete"] = json!(true);
            resp["deadline_exceeded"] = json!(true);
            return resp;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Synchronous router entrypoint for `herdr_mcp.terminal.run` on Rex.
pub(crate) fn handle_run(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, object, deadline);
        RexWriteError::not_sent(
            "rex_unsupported_platform",
            "local rex Unix sockets are only supported on Unix platforms",
        )
        .into_json(TERMINAL_RUN_METHOD)
    }
    #[cfg(unix)]
    run_rex_write_confined(
        TERMINAL_RUN_METHOD,
        endpoint.clone(),
        object.clone(),
        deadline,
        RexWriteOp::Run,
    )
}

/// Synchronous router entrypoint for `herdr_mcp.terminal.send` on Rex.
pub(crate) fn handle_send(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, object, deadline);
        RexWriteError::not_sent(
            "rex_unsupported_platform",
            "local rex Unix sockets are only supported on Unix platforms",
        )
        .into_json(TERMINAL_SEND_METHOD)
    }
    #[cfg(unix)]
    run_rex_write_confined(
        TERMINAL_SEND_METHOD,
        endpoint.clone(),
        object.clone(),
        deadline,
        RexWriteOp::Send,
    )
}

/// Synchronous router entrypoint for `herdr_mcp.terminal.keys` on Rex.
pub(crate) fn handle_keys(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, object, deadline);
        RexWriteError::not_sent(
            "rex_unsupported_platform",
            "local rex Unix sockets are only supported on Unix platforms",
        )
        .into_json(TERMINAL_KEYS_METHOD)
    }
    #[cfg(unix)]
    run_rex_write_confined(
        TERMINAL_KEYS_METHOD,
        endpoint.clone(),
        object.clone(),
        deadline,
        RexWriteOp::Keys,
    )
}

/// Synchronous router entrypoint for `herdr_mcp.terminal.kill` on Rex.
pub(crate) fn handle_kill(
    endpoint: &RexEndpoint,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, object, deadline);
        RexWriteError::not_sent(
            "rex_unsupported_platform",
            "local rex Unix sockets are only supported on Unix platforms",
        )
        .into_json(TERMINAL_KILL_METHOD)
    }
    #[cfg(unix)]
    run_rex_write_confined(
        TERMINAL_KILL_METHOD,
        endpoint.clone(),
        object.clone(),
        deadline,
        RexWriteOp::Kill,
    )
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
                api_revision_reported: true,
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
        // Canonical ids parse into session/block selector ids.
        let target =
            parse_rex_target_selector("rex:session:01a2/block:01a3").expect("canonical parses");
        match target {
            RexTargetSelector::CanonicalBlock {
                session_id,
                block_id,
            } => {
                assert_eq!(session_id, "session:01a2");
                assert_eq!(block_id, "block:01a3");
            }
            other => panic!("canonical id must parse as canonical block: {other:?}"),
        }

        let session_only =
            parse_rex_target_selector("rex:session:01a2").expect("session-only parses");
        assert!(
            matches!(session_only, RexTargetSelector::CanonicalSession { .. }),
            "session-only must parse as canonical session"
        );

        // Human labels parse as label selectors (discovery-only).
        let labelled = parse_rex_target_selector("rex:eager-spire/shell").expect("labels parse");
        assert!(matches!(
            labelled,
            RexTargetSelector::HumanBlock { .. } | RexTargetSelector::HumanSession { .. }
        ));

        // Malformed targets and wrong schemes are refused before any routing.
        for bad in [
            "tmux:session:01a2/block:01a3",
            "rex:session:01a2/block:01a3/extra",
            "rex:",
        ] {
            assert!(
                parse_rex_target_selector(bad).is_err(),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "rex local Unix socket paths are Unix-only; Windows Path::is_absolute rejects /tmp/... (follow-up: Windows rex transport)"
    )]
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
        assert_eq!(nesting_relation_json()["state"], "unknown");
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
