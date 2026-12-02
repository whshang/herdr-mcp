//! Runtime backend abstraction and narrow fail-closed `herdr-core` (`hc`) adapter (#768, #919).
//!
//! Design invariants (from #767 spike `docs/_wip/herdr-core-probe.md`):
//! 1. Explicit per-device selection (`tui` default vs `herdr-core`) with **zero silent fallback**
//!    between runtimes because they share neither agents nor terminals.
//! 2. Frozen Runtime Execution Contract Epoch 5 (18 public tools) stays fixed; tools or methods
//!    outside the active backend's dynamically negotiated capabilities fail closed with
//!    `runtime_capability_unsupported` (`retryable: false`, `delivery_state: "not_delivered"`).
//! 3. `HerdrCoreClient` negotiates `hello { generation: 1, ... }` on every connection and derives
//!    capabilities dynamically from `HelloResult.methods` and `HelloResult.features`.
//! 4. Human boundaries (`blocked` terminals) are never bypassed (`force` is hard-locked `false`),
//!    and remote binary/daemon mutation surfaces (`machine.add`, `server.stop`, etc.) are refused.

use crate::config::Config;
use crate::herdr::HerdrClient;
use crate::paths::RuntimePaths;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub const HERDR_CORE_PROTOCOL_GENERATION: u32 = 1;
pub const RUNTIME_BACKEND_ENV: &str = "HERDR_MCP_RUNTIME_BACKEND";

const HC_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HC_EXEC_MAX_TIMEOUT: Duration = Duration::from_secs(60);
// `file.read` returns up to 8 MiB of text in one newline-delimited reply, and
// JSON string escaping can roughly double that (`"` and `\\` become two bytes),
// so the reply cap must clear the escaped bound with room for the envelope.
const HC_MAX_LINE_BYTES: usize = 20 * 1024 * 1024;
/// Chunk size for reading one reply; a reply is never read byte-at-a-time.
const HC_READ_CHUNK_BYTES: usize = 8 * 1024;
/// Symlink hops followed while resolving a path for the secret-path guard.
const HC_SECRET_PATH_SYMLINK_HOPS: usize = 16;

/// Raw-byte bound `hc 0.1.20` enforces on `file.write` ("base64, at most 8 MB raw").
pub const HC_FILE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Bounded limits for explicit read-only `herdr_mcp.core.terminals.*` methods (#768).
pub const HC_TERMINALS_LIST_MAX_ITEMS: usize = 100;
const HC_TERMINALS_LIST_MAX_LABELS: usize = 32;
pub const HC_TERMINAL_READ_DEFAULT_LINES: u64 = 120;
pub const HC_TERMINAL_READ_MAX_LINES: u64 = 2000;
pub const HC_TERMINAL_READ_DEFAULT_MAX_BYTES: usize = 32 * 1024;
pub const HC_TERMINAL_READ_MAX_BYTES: usize = 256 * 1024;
/// Maximum payload size for `herdr_mcp.core.terminals.send` (64 KiB, NUL-free).
pub const HC_TERMINAL_SEND_MAX_BYTES: usize = 64 * 1024;
/// Managed ownership labels attached to terminals spawned via `--spawn-kind core:<template>` (#1108).
pub const CORE_MANAGED_LABEL_KEY: &str = "herdr_mcp_managed";
pub const CORE_MANAGED_LABEL_VALUE: &str = "true";
pub const CORE_TASK_ID_LABEL_KEY: &str = "herdr_mcp_task_id";
/// Default and hard cap for concurrent live managed `herdr-core` terminals.
pub const CORE_MAX_MANAGED_LIVE_TERMINALS_DEFAULT: usize = 4;
pub const CORE_MAX_MANAGED_LIVE_TERMINALS_CAP: usize = 32;
const HC_TEMPLATE_RUN_TIMEOUT_SECS: u64 = 75;

/// `terminal.wait` is a bounded check-in for an automated caller; a wait may
/// never hold a tool call open for the `hc` default of 180 s.
pub const HC_TERMINAL_WAIT_MAX_SECS: f64 = 20.0;

static NEXT_HC_RPC_ID: AtomicU64 = AtomicU64::new(1);

const PROHIBITED_HC_METHODS: &[&str] = &[
    "machine.add",
    "machine.connect",
    "machine.rename",
    "machine.rm",
    "server.stop",
    "server.restart",
];

/// Raw forwarding is limited to metadata methods that do not expose files or
/// terminals outside the public tools' access policies. File, document, machine,
/// and terminal methods fail closed until equivalent safeguards are available.
const HERDR_CALL_FORWARDABLE_HC_METHODS: &[&str] =
    &["rpc.discover", "server.status", "templates.list"];

fn hc_forwardable_readonly_method(method: &str) -> bool {
    HERDR_CALL_FORWARDABLE_HC_METHODS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(method))
}

/// Why raw `herdr_call` forwarding must refuse `method`, or `None` when it
/// stays inside the read-only allowlist.
///
/// The caller passes the already-trimmed method name; whitespace is never part
/// of any decision (#936 P1-2).
fn hc_forwarding_refusal(method: &str) -> Option<String> {
    if method.is_empty() {
        return Some("herdr_call requires a non-empty method name".to_owned());
    }
    if PROHIBITED_HC_METHODS
        .iter()
        .any(|prohibited| prohibited.eq_ignore_ascii_case(method))
    {
        return Some(format!(
            "herdr-core method '{method}' is prohibited by herdr-mcp runtime ownership rules"
        ));
    }
    if method.to_ascii_lowercase().starts_with("machine.") {
        return Some(format!(
            "herdr-core method '{method}' is not forwardable through herdr_call; machine execution is unavailable on this backend"
        ));
    }
    if !hc_forwardable_readonly_method(method) {
        return Some(format!(
            "herdr-core method '{method}' is not forwardable through herdr_call: raw forwarding is limited to the read-only allowlist [{}]; file, document, terminal and machine operations are unavailable through this raw route",
            HERDR_CALL_FORWARDABLE_HC_METHODS.join(", "),
        ));
    }
    None
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum RuntimeBackend {
    #[default]
    #[serde(rename = "tui")]
    Tui,
    #[serde(rename = "herdr-core")]
    HerdrCore,
}

impl RuntimeBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::HerdrCore => "herdr-core",
        }
    }

    pub const fn is_default_tui(&self) -> bool {
        matches!(self, Self::Tui)
    }

    pub fn parse_explicit(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "tui" => Ok(Self::Tui),
            "herdr-core" => Ok(Self::HerdrCore),
            other => Err(format!(
                "invalid runtime backend '{other}': expected 'tui' or 'herdr-core' (no fallback between runtimes)"
            )),
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RuntimeBackendSelection {
    pub backend: RuntimeBackend,
    pub source: &'static str,
    pub herdr_core_socket: Option<PathBuf>,
}

impl RuntimeBackendSelection {
    pub fn summary_json(&self) -> Value {
        json!({
            "selected": self.backend.as_str(),
            "source": self.source,
            "fallback_allowed": false,
            "herdr_core_socket": self
                .herdr_core_socket
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
        })
    }
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct EnvOverrides {
    pub runtime_backend: Option<String>,
    pub hc_socket: Option<PathBuf>,
    pub hc_session: Option<std::ffi::OsString>,
    pub xdg_state_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl EnvOverrides {
    pub fn from_process() -> Result<Self, String> {
        Ok(Self {
            runtime_backend: optional_unicode_env(RUNTIME_BACKEND_ENV)?,
            hc_socket: std::env::var_os("HC_SOCKET").map(PathBuf::from),
            hc_session: std::env::var_os("HC_SESSION"),
            xdg_state_home: std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            home: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from),
        })
    }
}

fn optional_unicode_env(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} must be valid UTF-8")),
    }
}

pub fn resolve_backend_selection_with_env(
    config: Option<&Config>,
    config_explicit: bool,
    env: &EnvOverrides,
) -> Result<RuntimeBackendSelection, String> {
    let (backend, source) = if let Some(raw) = env.runtime_backend.as_deref() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!(
                "{RUNTIME_BACKEND_ENV} is empty; set 'tui' or 'herdr-core', or unset it"
            ));
        }
        (RuntimeBackend::parse_explicit(trimmed)?, "env")
    } else if let Some(cfg) = config {
        let source = if config_explicit || cfg.runtime_backend != RuntimeBackend::Tui {
            "config"
        } else {
            "default"
        };
        (cfg.runtime_backend, source)
    } else {
        (RuntimeBackend::Tui, "default")
    };

    let herdr_core_socket = if backend == RuntimeBackend::HerdrCore {
        Some(resolve_herdr_core_socket_path(config, env)?)
    } else {
        config
            .and_then(|cfg| cfg.runtime_herdr_core_socket.as_deref())
            .map(PathBuf::from)
    };

    Ok(RuntimeBackendSelection {
        backend,
        source,
        herdr_core_socket,
    })
}

pub fn resolve_backend_selection(config: &Config) -> Result<RuntimeBackendSelection, String> {
    let explicit =
        config.runtime_backend != RuntimeBackend::Tui || config.runtime_herdr_core_socket.is_some();
    resolve_backend_selection_with_env(Some(config), explicit, &EnvOverrides::from_process()?)
}

pub fn resolve_process_backend_selection() -> Result<RuntimeBackendSelection, String> {
    let paths = RuntimePaths::discover()?;
    resolve_backend_selection_from_path(
        &paths.config_file,
        &paths.instance,
        &EnvOverrides::from_process()?,
    )
}

// Use the same instance and config formats as startup, but never migrate files
// during admission. An unreadable config or path-discovery failure must not
// silently select TUI. This read is not an atomic snapshot across later dispatch.
fn resolve_backend_selection_from_path(
    path: &Path,
    instance: &crate::instance::InstanceId,
    env: &EnvOverrides,
) -> Result<RuntimeBackendSelection, String> {
    let (cfg, _) = Config::read_only_for_instance(path, instance)?;
    let explicit =
        cfg.runtime_backend != RuntimeBackend::Tui || cfg.runtime_herdr_core_socket.is_some();
    resolve_backend_selection_with_env(Some(&cfg), explicit, env)
}

pub fn resolve_herdr_core_socket_path(
    config: Option<&Config>,
    env: &EnvOverrides,
) -> Result<PathBuf, String> {
    if let Some(configured) = config.and_then(|cfg| cfg.runtime_herdr_core_socket.as_deref()) {
        let trimmed = configured.trim();
        if trimmed.is_empty() {
            return Err("runtime.herdr_core_socket cannot be empty".to_owned());
        }
        return Ok(PathBuf::from(trimmed));
    }
    if let Some(socket) = &env.hc_socket {
        if socket.as_os_str().is_empty() {
            return Err("HC_SOCKET cannot be empty".to_owned());
        }
        return Ok(socket.clone());
    }
    let session = match env.hc_session.as_deref() {
        Some(raw) => {
            let raw = raw
                .to_str()
                .ok_or_else(|| "HC_SESSION must be valid UTF-8".to_owned())?;
            let trimmed = raw.trim();
            // `.`/`..` would escape the session directory while keeping the fixed
            // `<state>/herdr-core/<session>/<session>.sock` shape.
            if trimmed.is_empty()
                || trimmed == "."
                || trimmed == ".."
                || trimmed.len() > 64
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return Err(format!(
                    "invalid HC_SESSION '{trimmed}': must be 1..=64 ASCII [A-Za-z0-9._-] characters and not '.' or '..'"
                ));
            }
            trimmed
        }
        None => "default",
    };
    let state_base = if let Some(xdg) = &env.xdg_state_home
        && !xdg.as_os_str().is_empty()
    {
        xdg.clone()
    } else if let Some(home) = &env.home
        && !home.as_os_str().is_empty()
    {
        home.join(".local/state")
    } else {
        return Err(
            "cannot resolve herdr-core socket path: set runtime.herdr_core_socket, HC_SOCKET, XDG_STATE_HOME, or HOME"
                .to_owned(),
        );
    };
    Ok(state_base
        .join("herdr-core")
        .join(session)
        .join(format!("{session}.sock")))
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RuntimeCapabilities {
    pub backend: RuntimeBackend,
    pub workspace_pane_graph: bool,
    pub agent_registry: bool,
    pub server_status: bool,
    pub terminal_lifecycle: bool,
    pub terminal_send: bool,
    pub machine_exec: bool,
    pub file_read: bool,
    pub file_write: bool,
    pub file_edit: bool,
    pub fs_list_grep_image_patch: bool,
    pub structured_git: bool,
    pub events_subscribe: bool,
    pub fenced_idempotent_prompt: bool,
}

impl RuntimeCapabilities {
    pub const fn full_tui() -> Self {
        Self {
            backend: RuntimeBackend::Tui,
            workspace_pane_graph: true,
            agent_registry: true,
            server_status: true,
            terminal_lifecycle: true,
            terminal_send: true,
            machine_exec: true,
            file_read: true,
            file_write: true,
            file_edit: true,
            fs_list_grep_image_patch: true,
            structured_git: true,
            events_subscribe: true,
            fenced_idempotent_prompt: true,
        }
    }

    pub fn from_herdr_core_methods(methods: &BTreeSet<String>) -> Self {
        let terminal_lifecycle = [
            "terminal.list",
            "terminal.get",
            "terminal.read",
            "terminal.run",
            "terminal.kill",
        ]
        .iter()
        .all(|method| methods.contains(*method));
        Self {
            backend: RuntimeBackend::HerdrCore,
            workspace_pane_graph: false,
            agent_registry: false,
            server_status: methods.contains("server.status"),
            terminal_lifecycle,
            terminal_send: methods.contains("terminal.send"),
            machine_exec: methods.contains("machine.exec"),
            file_read: methods.contains("file.read"),
            file_write: methods.contains("file.write"),
            file_edit: methods.contains("file.edit"),
            fs_list_grep_image_patch: false,
            structured_git: false,
            events_subscribe: methods.contains("events.subscribe"),
            fenced_idempotent_prompt: false,
        }
    }

    pub fn as_json(&self) -> Value {
        json!({
            "backend": self.backend.as_str(),
            "workspace_pane_graph": self.workspace_pane_graph,
            "agent_registry": self.agent_registry,
            "server_status": self.server_status,
            "terminal_lifecycle": self.terminal_lifecycle,
            "terminal_send": self.terminal_send,
            "machine_exec": self.machine_exec,
            "file_read": self.file_read,
            "file_write": self.file_write,
            "file_edit": self.file_edit,
            "fs_list_grep_image_patch": self.fs_list_grep_image_patch,
            "structured_git": self.structured_git,
            "events_subscribe": self.events_subscribe,
            "fenced_idempotent_prompt": self.fenced_idempotent_prompt,
        })
    }

    pub fn check_public_tool(&self, tool_name: &str) -> Result<(), Value> {
        let required = match tool_name {
            "herdr_skill" | "herdr_call" => return Ok(()),
            "herdr_methods" | "herdr_inspect" => ("server_status", self.server_status),
            "herdr_since" => ("events_subscribe", self.events_subscribe),
            "herdr_fs_read" => ("file_read", self.file_read),
            "herdr_fs_write" => ("file_write", self.file_write),
            "herdr_fs_edit" => ("file_edit", self.file_edit),
            "herdr_fs_list" | "herdr_fs_grep" | "herdr_fs_image" | "herdr_fs_patch" => {
                ("fs_list_grep_image_patch", self.fs_list_grep_image_patch)
            }
            "herdr_git" => ("structured_git", self.structured_git),
            "herdr_exec" => ("machine_exec", self.machine_exec),
            "herdr_exec_start" | "herdr_exec_read" | "herdr_exec_kill" => {
                ("terminal_lifecycle", self.terminal_lifecycle)
            }
            "herdr_prompt" => ("terminal_send", self.terminal_send),
            _ => return Ok(()),
        };
        if required.1 {
            Ok(())
        } else {
            Err(unsupported_capability_error(
                self.backend,
                tool_name,
                required.0,
            ))
        }
    }
}

pub fn unsupported_capability_error(
    backend: RuntimeBackend,
    operation: &str,
    required_capability: &str,
) -> Value {
    json!({
        "ok": false,
        "code": "runtime_capability_unsupported",
        "runtime_backend": backend.as_str(),
        "operation": operation,
        "required_capability": required_capability,
        "fallback_allowed": false,
        "retryable": false,
        "delivery_state": "not_delivered",
    })
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HerdrCoreError {
    pub code: String,
    pub kind: Option<String>,
    pub message: String,
}

impl std::fmt::Display for HerdrCoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(kind) = &self.kind {
            write!(formatter, "{} ({kind}): {}", self.code, self.message)
        } else {
            write!(formatter, "{}: {}", self.code, self.message)
        }
    }
}

impl std::error::Error for HerdrCoreError {}

#[allow(dead_code)]
pub trait HerdrRuntimeAdapter {
    fn backend(&self) -> RuntimeBackend;
    fn capabilities(&self) -> Result<RuntimeCapabilities, HerdrCoreError>;
    fn check_tool_supported(&self, tool_name: &str) -> Result<(), Value> {
        let caps = self.capabilities().map_err(|error| {
            json!({
                "ok": false,
                "code": error.code,
                "message": error.message,
                "runtime_backend": self.backend().as_str(),
                "fallback_allowed": false,
                "retryable": false,
                "delivery_state": "not_delivered",
            })
        })?;
        caps.check_public_tool(tool_name)
    }
    fn status_summary(&self) -> Value;
}

#[allow(dead_code)]
pub struct TuiRuntimeAdapter<'a> {
    client: &'a HerdrClient,
}

#[allow(dead_code)]
impl<'a> TuiRuntimeAdapter<'a> {
    pub const fn new(client: &'a HerdrClient) -> Self {
        Self { client }
    }

    pub const fn client(&self) -> &'a HerdrClient {
        self.client
    }
}

impl HerdrRuntimeAdapter for TuiRuntimeAdapter<'_> {
    fn backend(&self) -> RuntimeBackend {
        RuntimeBackend::Tui
    }

    fn capabilities(&self) -> Result<RuntimeCapabilities, HerdrCoreError> {
        Ok(RuntimeCapabilities::full_tui())
    }

    fn status_summary(&self) -> Value {
        match self.client.ping() {
            Ok(pong) => json!({
                "ok": true,
                "backend": "tui",
                "version": pong.get("version").cloned().unwrap_or(Value::Null),
                "protocol": pong.get("protocol").cloned().unwrap_or(Value::Null),
                "capabilities": RuntimeCapabilities::full_tui().as_json(),
            }),
            Err(error) => json!({
                "ok": false,
                "backend": "tui",
                "code": error.code,
                "message": error.message,
            }),
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HerdrCoreHello {
    pub generation: u32,
    pub version: String,
    pub core_id: Option<String>,
    pub core_name: Option<String>,
    pub framed: bool,
    pub methods: BTreeSet<String>,
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HerdrCoreSessionReport {
    pub hello: HerdrCoreHello,
    pub capabilities: RuntimeCapabilities,
    pub live_terminals: u64,
    pub finished_terminals: u64,
}

/// Typed `terminal.wait` outcome (`hc 0.1.20` `WaitResult`).
///
/// `ended: false` is a bounded check-in, never a failure: the terminal is still
/// running and the caller decides whether to wait again.
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct WaitResult {
    pub ended: bool,
    pub reason: String,
    pub status: Option<String>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub turn: u64,
}

impl WaitResult {
    /// Parse one `terminal.wait` result. Missing optional facts stay `None`
    /// instead of being guessed from screen text (OSC 7501 rule, #767 §3.1).
    pub fn from_hc_result(raw: &Value) -> Self {
        Self {
            ended: raw.get("ended").and_then(Value::as_bool).unwrap_or(false),
            reason: raw
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unspecified")
                .to_owned(),
            status: raw.get("status").and_then(Value::as_str).map(str::to_owned),
            exit_code: raw
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|code| i32::try_from(code).ok()),
            signal: raw
                .get("signal")
                .and_then(Value::as_i64)
                .and_then(|signal| i32::try_from(signal).ok()),
            turn: raw.get("turn").and_then(Value::as_u64).unwrap_or(0),
        }
    }

    #[allow(dead_code)]
    pub fn as_json(&self) -> Value {
        json!({
            "ended": self.ended,
            "reason": self.reason,
            "status": self.status,
            "exit_code": self.exit_code,
            "signal": self.signal,
            "turn": self.turn,
        })
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum HcFailurePhase {
    /// Failed before any business RPC frame left this process (connect, OS peer
    /// UID/PID check, pre-hello target check, `hello` handshake, capability check,
    /// or request encoding).
    PreBusinessRpc,
    /// Failed during or after writing the RPC frame onto the socket. Even for
    /// read-only RPCs, a transport failure after write cannot be reported as
    /// `not_delivered` (#768 open question 5).
    BusinessRpcTransport,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct HcSessionFailure {
    error: HerdrCoreError,
    phase: HcFailurePhase,
}

impl HcSessionFailure {
    fn pre_business(error: HerdrCoreError) -> Self {
        Self {
            error,
            phase: HcFailurePhase::PreBusinessRpc,
        }
    }

    fn business_transport(error: HerdrCoreError) -> Self {
        let phase = if error.code == "encode_error"
            || HC_PREFLIGHT_ERROR_CODES.contains(&error.code.as_str())
        {
            HcFailurePhase::PreBusinessRpc
        } else {
            HcFailurePhase::BusinessRpcTransport
        };
        Self { error, phase }
    }
}

#[derive(Debug, Clone)]
pub struct HerdrCoreClient {
    socket_path: PathBuf,
    timeout: Duration,
    // One public request must not switch to another advertised Core instance.
    // This hello identity is advisory: a same-UID process can impersonate it.
    admitted_hello: Option<HerdrCoreHello>,
    admitted_peer_pid: Option<i32>,
    // Applies only to a conditional public server.status request.
    pre_hello_expected_target: Option<(std::num::NonZeroI32, u64, u64)>,
}

impl HerdrCoreClient {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            timeout: HC_HANDSHAKE_TIMEOUT,
            admitted_hello: None,
            admitted_peer_pid: None,
            pre_hello_expected_target: None,
        }
    }

    #[allow(dead_code)]
    pub fn with_timeout(socket_path: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            socket_path: socket_path.into(),
            timeout: timeout.min(HC_EXEC_MAX_TIMEOUT),
            admitted_hello: None,
            admitted_peer_pid: None,
            pre_hello_expected_target: None,
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Advisory Unix listener identity for conditional cross-request reads.
    /// This is not peer authentication; a same-UID process may replace it.
    pub fn advisory_target_ref(&self, core_id: Option<&str>) -> Option<String> {
        #[cfg(unix)]
        {
            let (dev, ino) = self.listener_node_fingerprint()?;
            let pid = self.admitted_peer_pid?;
            Some(format!(
                "unix:{}:{}:{}:{}",
                pid,
                dev,
                ino,
                core_id.unwrap_or("")
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = core_id;
            None
        }
    }

    /// Listener socket-node fingerprint `(dev, ino)` read from the configured
    /// socket path.
    ///
    /// This is the same source [`Self::advisory_target_ref`] records, so the
    /// fingerprint is comparable *before* the admission `hello`: unlike the
    /// connected fd (a local endpoint whose `fstat` cannot attest the listener
    /// inode) and unlike the self-reported `core.id` (only observable from the
    /// hello reply). It remains a pathname fingerprint: a same-UID process can
    /// still race the path and an inode number can be reused (#768/#935).
    #[cfg(unix)]
    fn listener_node_fingerprint(&self) -> Option<(u64, u64)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let metadata = std::fs::symlink_metadata(&self.socket_path).ok()?;
        if !metadata.file_type().is_socket() {
            return None;
        }
        Some((metadata.dev(), metadata.ino()))
    }

    pub fn admitted_target_ref(&self) -> Option<String> {
        let hello = self.admitted_hello.as_ref()?;
        self.advisory_target_ref(hello.core_id.as_deref())
    }

    pub fn handshake(&self) -> Result<HerdrCoreHello, HerdrCoreError> {
        self.with_negotiated_session(|hello, _stream| Ok(hello))
    }

    fn handshake_with_phase(&self) -> Result<HerdrCoreHello, HcSessionFailure> {
        self.with_negotiated_session_budget_with_phase(
            self.timeout,
            true,
            |hello, _peer_pid, _stream| Ok(hello),
        )
    }

    fn admit_public_tool(&mut self, tool_name: &str) -> Result<(), Value> {
        // OS peer UID and peer PID are verified before `hello` is written,
        // including on unconditional first admission (#768 open question 4).
        let (hello, peer_pid) = self
            .with_negotiated_session_budget_with_phase(
                self.timeout,
                false,
                |hello, peer_pid, _stream| Ok((hello, peer_pid)),
            )
            .map_err(|failure| {
                // Admission never sends a business RPC; even if `hello` timed out
                // or failed to parse, the public tool itself was not delivered.
                json!({
                    "ok": false,
                    "code": failure.error.code,
                    "message": failure.error.message,
                    "runtime_backend": self.backend().as_str(),
                    "fallback_allowed": false,
                    "retryable": false,
                    "delivery_state": "not_delivered",
                })
            })?;
        RuntimeCapabilities::from_herdr_core_methods(&hello.methods)
            .check_public_tool(tool_name)?;
        self.admitted_hello = Some(hello);
        self.admitted_peer_pid = peer_pid;
        Ok(())
    }

    pub fn probe_status(&self) -> Result<HerdrCoreSessionReport, HerdrCoreError> {
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            let capabilities = RuntimeCapabilities::from_herdr_core_methods(&hello.methods);
            if !capabilities.server_status {
                return Err(HerdrCoreError {
                    code: "runtime_capability_unsupported".to_owned(),
                    kind: None,
                    message: "herdr-core hello did not advertise server.status".to_owned(),
                });
            }
            let status = rpc_call_line(
                stream,
                &self.socket_path,
                "server.status",
                json!({}),
                call_timeout,
            )?;
            let live_terminals = status.get("live").and_then(Value::as_u64).unwrap_or(0);
            let finished_terminals = status.get("finished").and_then(Value::as_u64).unwrap_or(0);
            Ok(HerdrCoreSessionReport {
                hello,
                capabilities,
                live_terminals,
                finished_terminals,
            })
        })
    }

    #[allow(dead_code)]
    pub fn inspect_terminals(&self) -> Result<Value, HerdrCoreError> {
        self.inspect_terminals_with_phase()
            .map_err(|failure| failure.error)
    }

    fn inspect_terminals_with_phase(&self) -> Result<Value, HcSessionFailure> {
        let call_timeout = self.timeout;
        self.with_negotiated_session_budget_with_phase(
            call_timeout,
            false,
            |hello, _peer_pid, stream| {
                let capabilities = RuntimeCapabilities::from_herdr_core_methods(&hello.methods);
                if !capabilities.server_status {
                    return Err(HcSessionFailure::pre_business(HerdrCoreError {
                        code: "runtime_capability_unsupported".to_owned(),
                        kind: None,
                        message: "herdr-core did not advertise server.status in hello.methods"
                            .to_owned(),
                    }));
                }
                let status = rpc_call_line(
                    stream,
                    &self.socket_path,
                    "server.status",
                    json!({}),
                    call_timeout,
                )
                .map_err(HcSessionFailure::business_transport)?;
                let mut methods_vec: Vec<String> = hello.methods.iter().cloned().collect();
                methods_vec.sort();
                Ok(json!({
                    "ok": true,
                    "herdr_core": {
                        "version": hello.version,
                        "protocol_generation": hello.generation,
                        "core_id": hello.core_id,
                        "core_name": hello.core_name,
                        "methods_count": methods_vec.len(),
                        "methods": methods_vec,
                        "features": hello.features,
                        "live_terminals": status.get("live").and_then(Value::as_u64).unwrap_or(0),
                        "finished_terminals": status.get("finished").and_then(Value::as_u64).unwrap_or(0),
                        "terminal_counts_scope": "global, not visibility-filtered",
                        "capabilities": capabilities.as_json(),
                        "capabilities_scope": "advertised herdr-core methods, not public tool availability",
                        "public_tools_policy_blocked": herdr_core_policy_blocked_tools(),
                        "public_tools_policy_scope": "policy blocks only; other tools may be unavailable and herdr_call is method-restricted",
                    },
                    "terminals": [],
                    "terminal_details": "unavailable_without_ownership",
                    "workspaces": [],
                    "tabs": [],
                    "panes": [],
                    "agents": [],
                }))
            },
        )
    }

    #[allow(dead_code)]
    pub fn machine_exec(
        &self,
        argv: &[String],
        cwd: Option<&Path>,
        timeout_secs: Option<u64>,
    ) -> Result<Value, HerdrCoreError> {
        if argv.is_empty() {
            return Err(HerdrCoreError {
                code: "invalid_params".to_owned(),
                kind: None,
                message: "machine.exec argv must not be empty".to_owned(),
            });
        }
        let mut params = Map::new();
        params.insert("argv".to_owned(), json!(argv));
        self.machine_exec_params(params, cwd, timeout_secs)
    }

    /// `machine.exec` with a shell `line` instead of `argv`, so `herdr_exec`
    /// can forward a freeform `command` without re-splitting it locally.
    #[cfg(test)]
    pub fn machine_exec_line(
        &self,
        line: &str,
        cwd: Option<&Path>,
        timeout_secs: Option<u64>,
    ) -> Result<Value, HerdrCoreError> {
        if line.trim().is_empty() {
            return Err(HerdrCoreError {
                code: "invalid_params".to_owned(),
                kind: None,
                message: "machine.exec line must not be empty".to_owned(),
            });
        }
        let mut params = Map::new();
        params.insert("line".to_owned(), json!(line));
        self.machine_exec_params(params, cwd, timeout_secs)
    }

    fn machine_exec_params(
        &self,
        mut params: Map<String, Value>,
        cwd: Option<&Path>,
        timeout_secs: Option<u64>,
    ) -> Result<Value, HerdrCoreError> {
        // P2-5: the global readonly gate lives in the shared primitive, so both
        // the `argv` (`machine_exec`) and shell (`machine_exec_line`) entrypoints
        // refuse before any socket work even when a future caller reaches them
        // without the typed `herdr_exec` wrapper.
        hc_mutation_guard("herdr_exec")?;
        // The read/write budget must match the server-side execution window, or a
        // long `machine.exec` would be cut off by the 5 s handshake timeout while
        // the command keeps running on the host.
        let effective_timeout_secs = timeout_secs.unwrap_or(60).clamp(1, 600);
        let call_timeout = Duration::from_secs(effective_timeout_secs) + HC_HANDSHAKE_TIMEOUT;
        self.with_negotiated_session_budget(call_timeout, |hello, stream| {
            if !hello.methods.contains("machine.exec") {
                return Err(HerdrCoreError {
                    code: "runtime_capability_unsupported".to_owned(),
                    kind: None,
                    message: "herdr-core did not advertise machine.exec".to_owned(),
                });
            }
            if let Some(cwd) = cwd {
                params.insert("cwd".to_owned(), json!(cwd.to_string_lossy().into_owned()));
            }
            params.insert("timeout".to_owned(), json!(effective_timeout_secs));
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "machine.exec",
                Value::Object(params),
                call_timeout,
            )?;
            let stdout = decode_hc_base64_field(&raw, "stdout")?;
            let stderr = decode_hc_base64_field(&raw, "stderr")?;
            let exit_code = raw.get("code").and_then(Value::as_i64);
            let timed_out = raw
                .get("timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let truncated = raw
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(json!({
                "ok": !timed_out && exit_code == Some(0),
                "runtime_backend": "herdr-core",
                "exit_code": exit_code,
                "stdout": stdout,
                "stderr": stderr,
                "timed_out": timed_out,
                "truncated": truncated,
                "duration_ms": raw.get("ms").and_then(Value::as_u64),
                "signal": raw.get("signal").and_then(Value::as_i64),
            }))
        })
    }

    #[allow(dead_code)]
    pub fn terminal_send(
        &self,
        terminal: &str,
        text: &str,
        if_state: Option<&str>,
        wait: bool,
        timeout_secs: Option<u64>,
    ) -> Result<Value, HerdrCoreError> {
        let terminal = terminal.trim();
        if terminal.is_empty() {
            return Err(HerdrCoreError {
                code: "invalid_params".to_owned(),
                kind: None,
                message: "terminal address is required".to_owned(),
            });
        }
        if let Some(if_state) = if_state
            && !matches!(if_state, "idle" | "working")
        {
            return Err(HerdrCoreError {
                code: "invalid_params".to_owned(),
                kind: None,
                message: "herdr-core terminal.send `if` only supports 'idle' or 'working'"
                    .to_owned(),
            });
        }
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            if !hello.methods.contains("terminal.send") {
                return Err(HerdrCoreError {
                    code: "runtime_capability_unsupported".to_owned(),
                    kind: None,
                    message: "herdr-core did not advertise terminal.send".to_owned(),
                });
            }
            let mut params = Map::new();
            params.insert("terminal".to_owned(), json!(terminal));
            params.insert("text".to_owned(), json!(text));
            // Human boundary invariant (#767 §3.3): `--force` is hard-locked false
            // so a `blocked` terminal waiting on human permission/question/auth is
            // never answered by an automated caller.
            params.insert("force".to_owned(), json!(false));
            params.insert("wait".to_owned(), json!(wait));
            if let Some(if_state) = if_state {
                params.insert("if".to_owned(), json!(if_state));
            }
            if let Some(timeout_secs) = timeout_secs {
                params.insert("timeout".to_owned(), json!(timeout_secs.clamp(1, 600)));
            }
            match rpc_call_line(
                stream,
                &self.socket_path,
                "terminal.send",
                Value::Object(params),
                call_timeout,
            ) {
                Ok(result) => Ok(json!({
                    "ok": true,
                    "runtime_backend": "herdr-core",
                    "terminal": terminal,
                    "result": result,
                })),
                Err(err) if err.kind.as_deref() == Some("blocked") => Err(HerdrCoreError {
                    code: "human_boundary_blocked".to_owned(),
                    kind: Some("blocked".to_owned()),
                    message: err.message,
                }),
                Err(err) => Err(err),
            }
        })
    }

    /// `file.read`: the caller passes the *already resolved absolute* target, so
    /// `hc` cannot resolve it against a different process cwd. The same target is
    /// what the secret-path denylist checks, before the socket is contacted
    /// (fail-closed, no partial disclosure).
    #[allow(dead_code)]
    pub fn file_read(
        &self,
        target: &Path,
        offset_1based: Option<u64>,
        limit_lines: Option<u64>,
    ) -> Result<Value, HerdrCoreError> {
        let path = hc_absolute_target(target, "file.read")?;
        hc_secret_like_path_guard(Path::new(&path))?;
        if offset_1based == Some(0) {
            return Err(hc_invalid_params(
                "file.read offset is 1-based; pass 1 or greater (omit for the start of the file)",
            ));
        }
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            hc_require_method(&hello, "file.read")?;
            let mut params = Map::new();
            params.insert("path".to_owned(), json!(path));
            if let Some(offset) = offset_1based {
                params.insert("offset".to_owned(), json!(offset));
            }
            if let Some(limit) = limit_lines {
                params.insert("limit".to_owned(), json!(limit));
            }
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "file.read",
                Value::Object(params),
                call_timeout,
            )?;
            Ok(json!({
                "ok": true,
                "runtime_backend": "herdr-core",
                "path": path,
                "text": raw.get("text").and_then(Value::as_str).unwrap_or(""),
                "first": raw.get("first").and_then(Value::as_u64).unwrap_or(0),
                "last": raw.get("last").and_then(Value::as_u64).unwrap_or(0),
                "lines": raw.get("lines").and_then(Value::as_u64).unwrap_or(0),
            }))
        })
    }

    /// `file.write`: readonly gate, secret-path refusal and the 8 MiB bound all
    /// run against the resolved absolute target before the socket is contacted;
    /// `data` is base64 per the OpenRPC schema.
    #[allow(dead_code)]
    pub fn file_write(&self, target: &Path, data: &[u8]) -> Result<Value, HerdrCoreError> {
        let path = hc_absolute_target(target, "file.write")?;
        hc_mutation_guard("herdr_fs_write")?;
        hc_secret_like_path_guard(Path::new(&path))?;
        if data.len() > HC_FILE_MAX_BYTES {
            return Err(HerdrCoreError {
                code: "file_too_large".to_owned(),
                kind: Some("file_too_large".to_owned()),
                message: format!(
                    "file.write payload is {} bytes; herdr-core accepts at most {HC_FILE_MAX_BYTES} bytes (8 MiB) per write",
                    data.len()
                ),
            });
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            hc_require_method(&hello, "file.write")?;
            let mut params = Map::new();
            params.insert("path".to_owned(), json!(path));
            params.insert("data".to_owned(), json!(encoded));
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "file.write",
                Value::Object(params),
                call_timeout,
            )?;
            Ok(json!({
                "ok": true,
                "runtime_backend": "herdr-core",
                "path": raw.get("path").and_then(Value::as_str).unwrap_or(&path),
                "bytes": raw.get("bytes").and_then(Value::as_u64).unwrap_or(data.len() as u64),
            }))
        })
    }

    /// `file.edit`: every `old` must match exactly once in the file as it was and
    /// `hc` applies all edits or none, so a failed call is never partially applied.
    /// The caller passes the resolved absolute target, which is also what the
    /// secret-path guard checks.
    #[allow(dead_code)]
    pub fn file_edit(
        &self,
        target: &Path,
        edits: &[(String, String)],
    ) -> Result<Value, HerdrCoreError> {
        let path = hc_absolute_target(target, "file.edit")?;
        if edits.is_empty() {
            return Err(hc_invalid_params(
                "file.edit requires at least one (old, new) replacement",
            ));
        }
        hc_mutation_guard("herdr_fs_edit")?;
        hc_secret_like_path_guard(Path::new(&path))?;
        // `edits` travels as one JSON array; bound the replacement text itself so a
        // call cannot allocate and send an arbitrarily large edit set.
        let total_edit_bytes = edits.iter().fold(0usize, |total, (old, new)| {
            total.saturating_add(old.len()).saturating_add(new.len())
        });
        if total_edit_bytes > HC_FILE_MAX_BYTES {
            return Err(HerdrCoreError {
                code: "edit_too_large".to_owned(),
                kind: Some("edit_too_large".to_owned()),
                message: format!(
                    "file.edit replacements total {total_edit_bytes} bytes; herdr-core edits are bounded to {HC_FILE_MAX_BYTES} bytes (8 MiB) of old+new text"
                ),
            });
        }
        let payload: Vec<Value> = edits
            .iter()
            .map(|(old, new)| json!({"old": old, "new": new}))
            .collect();
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            hc_require_method(&hello, "file.edit")?;
            let mut params = Map::new();
            params.insert("path".to_owned(), json!(path));
            params.insert("edits".to_owned(), Value::Array(payload));
            // `edit_failed`/`not_found`/`not_text` arrive as `herdr_core_<kind>`
            // with `kind` preserved, so callers never see a half-applied edit.
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "file.edit",
                Value::Object(params),
                call_timeout,
            )?;
            Ok(json!({
                "ok": true,
                "runtime_backend": "herdr-core",
                "path": raw.get("path").and_then(Value::as_str).unwrap_or(&path),
                "bytes": raw.get("bytes").and_then(Value::as_u64),
                "edits_applied": edits.len(),
            }))
        })
    }

    /// `terminal.run`: `argv` or `line` (never both), optional `cwd`/`name`/`labels`.
    ///
    /// No public herdr-mcp tool may call this yet (#936): `hc` terminals live in
    /// one address namespace shared with unrelated agent terminals and carry no
    /// runtime-scoped session id, so a started terminal could not be read or
    /// ended by a public route without inventing ownership. Kept as the typed
    /// wire mapping for a future owned-session design (`cwd` must already be the
    /// resolved absolute directory — see [`herdr_core_absolute_directory`]).
    #[allow(dead_code)]
    pub fn terminal_run(
        &self,
        argv: Option<&[String]>,
        line: Option<&str>,
        cwd: Option<&Path>,
        name: Option<&str>,
        labels: Option<&BTreeMap<String, String>>,
    ) -> Result<Value, HerdrCoreError> {
        let (argv, line) = match (argv, line) {
            (Some(argv), None) => {
                if argv.is_empty() {
                    return Err(hc_invalid_params(
                        "terminal.run argv must not be empty (omit it to send a line)",
                    ));
                }
                (Some(argv), None)
            }
            (None, Some(line)) => {
                if line.trim().is_empty() {
                    return Err(hc_invalid_params("terminal.run line must not be empty"));
                }
                (None, Some(line))
            }
            (Some(_), Some(_)) => {
                return Err(hc_invalid_params(
                    "terminal.run takes argv or line, never both",
                ));
            }
            (None, None) => {
                return Err(hc_invalid_params(
                    "terminal.run requires argv or line; an implicit shell is not started by a tool call",
                ));
            }
        };
        if let Some(name) = name {
            hc_validate_terminal_name(name)?;
        }
        hc_mutation_guard("herdr_exec_start")?;
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            hc_require_method(&hello, "terminal.run")?;
            let mut params = Map::new();
            if let Some(argv) = argv {
                params.insert("argv".to_owned(), json!(argv));
            }
            if let Some(line) = line {
                params.insert("line".to_owned(), json!(line));
            }
            hc_insert_cwd(&mut params, cwd);
            if let Some(name) = name {
                params.insert("name".to_owned(), json!(name));
            }
            if let Some(labels) = labels {
                params.insert("labels".to_owned(), json!(labels));
            }
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "terminal.run",
                Value::Object(params),
                call_timeout,
            )?;
            Ok(json!({
                "ok": true,
                "runtime_backend": "herdr-core",
                "terminal": raw.get("address").cloned().unwrap_or(Value::Null),
                "state": raw.get("state").cloned().unwrap_or(Value::Null),
                "cwd": raw.get("cwd").cloned().unwrap_or(Value::Null),
                "argv": raw.get("argv").cloned().unwrap_or_else(|| json!([])),
                "labels": raw.get("labels").cloned().unwrap_or_else(|| json!({})),
                "name": raw.get("name").cloned().unwrap_or(Value::Null),
                "parent": raw.get("parent").cloned().unwrap_or(Value::Null),
                "turn": raw.get("turn").cloned().unwrap_or(Value::Null),
                "created_ms": raw.get("created_ms").cloned().unwrap_or(Value::Null),
            }))
        })
    }

    /// `terminal.read`: screen plus optional history lines, live or finished.
    ///
    /// Not reachable from any public tool (#936): the address may belong to an
    /// unrelated agent terminal and there is no ownership or byte cursor, so
    /// `herdr_exec_read` and `herdr_call` refuse instead of disclosing a screen.
    #[allow(dead_code)]
    pub fn terminal_read(
        &self,
        terminal: &str,
        lines: Option<u64>,
    ) -> Result<Value, HerdrCoreError> {
        let terminal = hc_required_terminal(terminal, "terminal.read")?;
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            hc_require_method(&hello, "terminal.read")?;
            let mut params = Map::new();
            params.insert("terminal".to_owned(), json!(terminal));
            if let Some(lines) = lines {
                params.insert("lines".to_owned(), json!(lines));
            }
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "terminal.read",
                Value::Object(params),
                call_timeout,
            )?;
            Ok(json!({
                "ok": true,
                "runtime_backend": "herdr-core",
                "terminal": terminal,
                "text": raw.get("text").and_then(Value::as_str).unwrap_or(""),
                // `complete: false` with a `why` (working/blocked/error) means a
                // full-screen program was not scrolled; never claim completeness.
                "complete": raw.get("complete").and_then(Value::as_bool).unwrap_or(false),
                "how": raw.get("how").and_then(Value::as_str).unwrap_or("screen"),
                "why": raw.get("why").cloned().unwrap_or(Value::Null),
            }))
        })
    }

    /// `terminal.kill`: ends the program and reports the observed terminal facts.
    ///
    /// Not reachable from any public tool (#936): the address may belong to an
    /// unrelated agent terminal and there is no ownership proof, so
    /// `herdr_exec_kill` and `herdr_call` refuse instead of killing that work.
    #[allow(dead_code)]
    pub fn terminal_kill(&self, terminal: &str) -> Result<Value, HerdrCoreError> {
        let terminal = hc_required_terminal(terminal, "terminal.kill")?;
        hc_mutation_guard("herdr_exec_kill")?;
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            hc_require_method(&hello, "terminal.kill")?;
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "terminal.kill",
                json!({"terminal": terminal}),
                call_timeout,
            )?;
            Ok(json!({
                "ok": true,
                "runtime_backend": "herdr-core",
                "terminal": raw.get("address").cloned().unwrap_or_else(|| json!(terminal)),
                "state": raw.get("state").cloned().unwrap_or(Value::Null),
                "reason": raw.get("reason").cloned().unwrap_or(Value::Null),
                "exit_code": raw.get("exit_code").cloned().unwrap_or(Value::Null),
                "signal": raw.get("signal").cloned().unwrap_or(Value::Null),
            }))
        })
    }

    /// `terminal.wait`: bounded check-in (`<= 20 s`), optionally ending on an
    /// `output` substring. `ended: false` means still running, not an error.
    #[allow(dead_code)]
    pub fn terminal_wait(
        &self,
        terminal: Option<&str>,
        output: Option<&str>,
        timeout_secs: Option<f64>,
    ) -> Result<WaitResult, HerdrCoreError> {
        let terminal = match terminal {
            Some(terminal) => Some(hc_required_terminal(terminal, "terminal.wait")?),
            None => None,
        };
        let output = match output {
            Some(output) => {
                if output.is_empty() {
                    return Err(hc_invalid_params(
                        "terminal.wait output match must not be empty (omit it to wait on status)",
                    ));
                }
                Some(output)
            }
            None => None,
        };
        let effective_timeout_secs = match timeout_secs {
            Some(seconds) => {
                if !seconds.is_finite() || seconds <= 0.0 {
                    return Err(hc_invalid_params(
                        "terminal.wait timeout must be a positive number of seconds",
                    ));
                }
                seconds.min(HC_TERMINAL_WAIT_MAX_SECS)
            }
            // Never let `hc` fall back to its own 180 s default: an omitted timeout
            // still means "bounded 20 s check-in" and is sent explicitly.
            None => HC_TERMINAL_WAIT_MAX_SECS,
        };
        // The connection budget must outlive the wait itself, otherwise the reply
        // would be cut off by the 5 s handshake timeout before `hc` answers.
        let call_timeout = Duration::from_secs_f64(effective_timeout_secs) + HC_HANDSHAKE_TIMEOUT;
        self.with_negotiated_session_budget(call_timeout, |hello, stream| {
            hc_require_method(&hello, "terminal.wait")?;
            let mut params = Map::new();
            if let Some(terminal) = terminal {
                params.insert("terminal".to_owned(), json!(terminal));
            }
            if let Some(output) = output {
                params.insert("output".to_owned(), json!(output));
            }
            params.insert("timeout".to_owned(), json!(effective_timeout_secs));
            let raw = rpc_call_line(
                stream,
                &self.socket_path,
                "terminal.wait",
                Value::Object(params),
                call_timeout,
            )?;
            Ok(WaitResult::from_hc_result(&raw))
        })
    }

    #[allow(dead_code)]
    pub fn call_allowed_method(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, HerdrCoreError> {
        self.call_allowed_method_with_phase(method, params)
            .map_err(|failure| failure.error)
    }

    fn call_allowed_method_with_phase(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, HcSessionFailure> {
        let method = method.trim();
        if let Some(message) = hc_forwarding_refusal(method) {
            // `terminal.send` keeps its dedicated human-boundary code: with
            // `force=true` the refusal is about the human boundary, not about
            // the read-only allowlist.
            if method.eq_ignore_ascii_case("terminal.send")
                && params.get("force").and_then(Value::as_bool) == Some(true)
            {
                return Err(HcSessionFailure::pre_business(HerdrCoreError {
                    code: "human_boundary_prohibited".to_owned(),
                    kind: None,
                    message: "terminal.send force=true is prohibited (human boundary)".to_owned(),
                }));
            }
            return Err(HcSessionFailure::pre_business(HerdrCoreError {
                code: "herdr_core_method_prohibited".to_owned(),
                kind: None,
                message,
            }));
        }
        let call_timeout = self.timeout;
        self.with_negotiated_session_budget_with_phase(
            call_timeout,
            false,
            |hello, _peer_pid, stream| {
                if !hello.methods.contains(method) {
                    return Err(HcSessionFailure::pre_business(HerdrCoreError {
                        code: "runtime_capability_unsupported".to_owned(),
                        kind: None,
                        message: format!("herdr-core hello.methods did not advertise '{method}'"),
                    }));
                }
                rpc_call_line(stream, &self.socket_path, method, params, call_timeout)
                    .map_err(HcSessionFailure::business_transport)
            },
        )
    }

    fn with_negotiated_session<T>(
        &self,
        op: impl FnOnce(HerdrCoreHello, &mut HcSocketStream) -> Result<T, HerdrCoreError>,
    ) -> Result<T, HerdrCoreError> {
        self.with_negotiated_session_budget(self.timeout, op)
    }

    /// Negotiate `hello` and then run `op` with an explicit per-call budget.
    ///
    /// The budget is the *total* monotonic deadline for one JSON-RPC call, not a
    /// per-`read` idle timeout, so a slow peer cannot stretch a 5 s handshake
    /// window indefinitely by dripping bytes.
    fn with_negotiated_session_budget<T>(
        &self,
        call_timeout: Duration,
        op: impl FnOnce(HerdrCoreHello, &mut HcSocketStream) -> Result<T, HerdrCoreError>,
    ) -> Result<T, HerdrCoreError> {
        self.with_negotiated_session_budget_with_phase(
            call_timeout,
            false,
            |hello, _peer_pid, stream| {
                op(hello, stream).map_err(HcSessionFailure::business_transport)
            },
        )
        .map_err(|failure| failure.error)
    }

    fn with_negotiated_session_budget_with_phase<T>(
        &self,
        call_timeout: Duration,
        hello_is_operation: bool,
        op: impl FnOnce(HerdrCoreHello, Option<i32>, &mut HcSocketStream) -> Result<T, HcSessionFailure>,
    ) -> Result<T, HcSessionFailure> {
        // The pathname fingerprint is advisory and can be replaced between
        // this stat and connect. Compare it before attempting connect; the
        // kernel peer PID can only be checked on the connected socket.
        #[cfg(unix)]
        let expected_peer_pid = if let Some((pid, dev, ino)) = self.pre_hello_expected_target {
            if self.listener_node_fingerprint() != Some((dev, ino)) {
                return Err(HcSessionFailure::pre_business(HerdrCoreError {
                    code: "herdr_core_target_changed".to_owned(),
                    kind: Some("core_target_changed".to_owned()),
                    message: "the configured Core listener socket node changed before connect"
                        .to_owned(),
                }));
            }
            Some(pid)
        } else {
            None
        };
        let mut stream = connect_hc_socket(&self.socket_path, call_timeout)
            .map_err(HcSessionFailure::pre_business)?;
        // Query and verify OS peer PID before writing the first `hello` byte on
        // every Unix connection — including unconditional first admission — so
        // an unverified peer never receives `hello` (#768 open question 4).
        #[cfg(unix)]
        let peer_pid =
            Some(hc_peer_pid(&stream, &self.socket_path).map_err(HcSessionFailure::pre_business)?);
        #[cfg(not(unix))]
        let peer_pid: Option<i32> = None;

        #[cfg(unix)]
        if let Some(expected_pid) = expected_peer_pid
            && peer_pid != Some(expected_pid.get())
        {
            return Err(HcSessionFailure::pre_business(HerdrCoreError {
                code: "herdr_core_target_changed".to_owned(),
                kind: Some("core_target_changed".to_owned()),
                message: "the connected Core peer PID differs from the expected target before admission hello".to_owned(),
            }));
        }
        #[cfg(unix)]
        if let Some(admitted_pid) = self.admitted_peer_pid
            && peer_pid != Some(admitted_pid)
        {
            return Err(HcSessionFailure::pre_business(HerdrCoreError {
                code: "herdr_core_target_changed".to_owned(),
                kind: Some("core_target_changed".to_owned()),
                message: "the OS-verified Core peer process changed after public tool admission"
                    .to_owned(),
            }));
        }
        let hello_raw = rpc_call_line(
            &mut stream,
            &self.socket_path,
            "hello",
            json!({
                "generation": HERDR_CORE_PROTOCOL_GENERATION,
                "calls_you": null,
                "framed": false,
                "core": {
                    "id": "herdr-mcp",
                    "name": "herdr-mcp"
                }
            }),
            call_timeout,
        )
        .map_err(|error| {
            if hello_is_operation {
                HcSessionFailure::business_transport(error)
            } else {
                HcSessionFailure::pre_business(error)
            }
        })?;
        let hello = parse_hello_result(&hello_raw).map_err(|error| {
            if hello_is_operation {
                HcSessionFailure::business_transport(error)
            } else {
                HcSessionFailure::pre_business(error)
            }
        })?;
        if let Some(admitted) = &self.admitted_hello
            && (admitted.generation != hello.generation
                || admitted.version != hello.version
                || admitted.core_id != hello.core_id)
        {
            return Err(HcSessionFailure::pre_business(HerdrCoreError {
                code: "herdr_core_identity_changed".to_owned(),
                kind: Some("core_identity_changed".to_owned()),
                message: "herdr-core hello identity changed after public tool admission; refusing to use a different Core connection".to_owned(),
            }));
        }
        op(hello, peer_pid, &mut stream)
    }
}

impl HerdrRuntimeAdapter for HerdrCoreClient {
    fn backend(&self) -> RuntimeBackend {
        RuntimeBackend::HerdrCore
    }

    fn capabilities(&self) -> Result<RuntimeCapabilities, HerdrCoreError> {
        let hello = self.handshake()?;
        Ok(RuntimeCapabilities::from_herdr_core_methods(&hello.methods))
    }

    fn status_summary(&self) -> Value {
        match self.probe_status() {
            Ok(report) => json!({
                "ok": true,
                "backend": "herdr-core",
                "socket_path": self.socket_path().to_string_lossy(),
                "version": report.hello.version,
                "protocol_generation": report.hello.generation,
                "methods_count": report.hello.methods.len(),
                "features": report.hello.features,
                "live_terminals": report.live_terminals,
                "finished_terminals": report.finished_terminals,
                "capabilities": report.capabilities.as_json(),
            }),
            Err(error) => json!({
                "ok": false,
                "backend": "herdr-core",
                "socket_path": self.socket_path().to_string_lossy(),
                "code": error.code,
                "kind": error.kind,
                "message": error.message,
            }),
        }
    }
}

fn hc_invalid_params(message: impl Into<String>) -> HerdrCoreError {
    HerdrCoreError {
        code: "invalid_params".to_owned(),
        kind: Some("invalid_params".to_owned()),
        message: message.into(),
    }
}

fn hc_require_method(hello: &HerdrCoreHello, method: &str) -> Result<(), HerdrCoreError> {
    if hello.methods.contains(method) {
        return Ok(());
    }
    Err(HerdrCoreError {
        code: "runtime_capability_unsupported".to_owned(),
        kind: None,
        message: format!("herdr-core hello.methods did not advertise '{method}'"),
    })
}

/// Global readonly gate (`HERDR_MCP_READONLY=1`) shared with every other mutating
/// surface, applied before any socket work so a refusal never reaches `hc`.
fn hc_mutation_guard(action: &str) -> Result<(), HerdrCoreError> {
    crate::mutation::check_global(action).map_err(|refusal| HerdrCoreError {
        code: "readonly_mode".to_owned(),
        kind: Some("readonly_mode".to_owned()),
        message: refusal
            .get("hint")
            .and_then(Value::as_str)
            .unwrap_or("all mutating operations are disabled")
            .to_owned(),
    })
}

/// Fail-closed secret-path refusal, reusing the crate-wide `fs_security`
/// denylist (`.env*`, `id_rsa*`, `*secret*`, `*.pem`, `*.key`, ...).
///
/// Check the supplied absolute target and its currently resolved path. A
/// harmless name can hide a secret behind a symlink or in a parent directory.
/// Filesystem state may change after this check and before hc opens the path;
/// path strings and repeated resolution do not prevent that race.
fn hc_secret_like_path_guard(target: &Path) -> Result<(), HerdrCoreError> {
    let resolved = hc_symlink_resolved_path(target, HC_SECRET_PATH_SYMLINK_HOPS)?;
    for checked in [target, resolved.as_path()] {
        if hc_secret_like_path(checked) {
            return Err(HerdrCoreError {
                code: "secret_path_denied".to_owned(),
                kind: Some("secret_path_denied".to_owned()),
                message: format!(
                    "refusing secret-like path '{}' (checked '{}'): herdr-core file primitives apply the fs_security denylist to the supplied and currently resolved paths",
                    target.display(),
                    checked.display()
                ),
            });
        }
    }
    Ok(())
}

/// Resolve one caller-supplied `herdr-core` directory (`root`/`project_root`/`cwd`)
/// to the absolute directory the operation will really use.
///
/// A relative value can never be honoured: `hc` resolves it against the
/// herdr-core process cwd while herdr-mcp resolves it against its own, so the
/// single-writer root lease, the secret-path denylist and the executed directory
/// would name different places (#936). Equivalence cannot be guaranteed, so the
/// call fails closed with `herdr_core_path_ambiguous`.
#[cfg(test)]
pub fn herdr_core_absolute_directory(raw: &str) -> Result<PathBuf, HerdrCoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(hc_invalid_params("directory argument must not be empty"));
    }
    if trimmed.contains('\0') {
        return Err(hc_invalid_params("directory argument must not contain NUL"));
    }
    let path = Path::new(trimmed);
    if path.is_relative() {
        return Err(hc_path_ambiguous(format!(
            "herdr-core cannot honour the relative directory '{trimmed}': hc resolves it against the herdr-core process cwd while herdr-mcp resolves it against its own, so the root lease and the secret-path guard would check a different directory than the one executed; pass an absolute path"
        )));
    }
    hc_resolved_absolute_path(path)
}

/// Resolve the one absolute file target a `herdr-core` `file.*` call will act on.
///
/// `cwd` must already be absolute ([`herdr_core_absolute_directory`]); a relative
/// `path` without an absolute `cwd` fails closed because `hc` would resolve it
/// against its own process cwd, which herdr-mcp cannot observe. The returned
/// path is resolved at this instant; separate lease checks and later opens can
/// observe different filesystem state. Public file routes remain blocked until
/// the authorization and open can be safely coupled.
#[cfg(test)]
pub fn herdr_core_absolute_file_target(
    path: &str,
    cwd: Option<&Path>,
) -> Result<PathBuf, HerdrCoreError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(hc_invalid_params("path is required"));
    }
    if trimmed.contains('\0') {
        return Err(hc_invalid_params("path must not contain NUL"));
    }
    let raw = Path::new(trimmed);
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        let Some(cwd) = cwd else {
            return Err(hc_path_ambiguous(format!(
                "herdr-core cannot honour the relative path '{trimmed}' without an absolute cwd: hc would resolve it against the herdr-core process cwd, which herdr-mcp cannot observe, so the target could differ from the file this call validated; pass an absolute path (or an absolute root/project_root/cwd)"
            )));
        };
        if cwd.is_relative() {
            return Err(hc_path_ambiguous(
                "herdr-core cannot resolve a relative path against a relative cwd; pass an absolute directory",
            ));
        }
        cwd.join(raw)
    };
    hc_resolved_absolute_path(&candidate)
}

/// Resolve each component in filesystem order, including symlinks before `..`.
#[cfg(test)]
fn hc_resolved_absolute_path(path: &Path) -> Result<PathBuf, HerdrCoreError> {
    hc_symlink_resolved_path(path, HC_SECRET_PATH_SYMLINK_HOPS)
}

fn hc_path_ambiguous(message: impl Into<String>) -> HerdrCoreError {
    HerdrCoreError {
        code: "herdr_core_path_ambiguous".to_owned(),
        kind: Some("herdr_core_path_ambiguous".to_owned()),
        message: message.into(),
    }
}

/// The exact UTF-8 path string put on the `hc` wire. A non-UTF-8 path cannot be
/// represented as a JSON string, so it fails closed instead of being lossily
/// rewritten into a different target.
fn hc_absolute_target(target: &Path, method: &str) -> Result<String, HerdrCoreError> {
    if !target.is_absolute() {
        return Err(hc_path_ambiguous(format!(
            "{method} requires an absolute resolved target; refusing to send a relative path to hc"
        )));
    }
    target.to_str().map(str::to_owned).ok_or_else(|| {
        hc_invalid_params(format!(
            "{method} target is not valid UTF-8 and cannot be sent to hc as a JSON path"
        ))
    })
}

/// `fs_security::denied_secret_path` plus credential directories that the
/// herdr-core file methods can reach without a Herdr snapshot in front of them.
fn hc_secret_like_path(path: &Path) -> bool {
    crate::fs_security::denied_home_credential_path(path)
}

/// Resolve components in filesystem order, including dangling symlinks. Missing
/// leaf components are retained, but errors other than NotFound fail closed.
fn hc_symlink_resolved_path(path: &Path, hops: usize) -> Result<PathBuf, HerdrCoreError> {
    use std::collections::VecDeque;
    use std::path::Component;

    if !path.is_absolute() {
        return Err(hc_path_ambiguous(
            "path resolution requires an absolute path",
        ));
    }
    let mut pending: VecDeque<_> = path
        .components()
        .map(|part| part.as_os_str().to_owned())
        .collect();
    let mut resolved = PathBuf::from("/");
    let mut followed = 0;
    let mut missing = false;
    while let Some(part) = pending.pop_front() {
        match Path::new(&part).components().next() {
            Some(Component::RootDir) => {
                resolved = PathBuf::from("/");
                missing = false;
            }
            Some(Component::CurDir) | None => {}
            Some(Component::ParentDir) => {
                if missing {
                    return Err(hc_path_ambiguous(format!(
                        "cannot resolve '..' through missing path '{}'",
                        resolved.display()
                    )));
                }
                resolved.pop();
            }
            Some(Component::Normal(_)) => {
                resolved.push(&part);
                match std::fs::symlink_metadata(&resolved) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        if followed >= hops {
                            return Err(hc_path_ambiguous(format!(
                                "symlink resolution limit exceeded at '{}'",
                                resolved.display()
                            )));
                        }
                        followed += 1;
                        let target = std::fs::read_link(&resolved).map_err(|error| {
                            hc_path_ambiguous(format!(
                                "cannot read symlink '{}': {error}",
                                resolved.display()
                            ))
                        })?;
                        resolved.pop();
                        let parts: Vec<_> = target
                            .components()
                            .map(|part| part.as_os_str().to_owned())
                            .collect();
                        for part in parts.into_iter().rev() {
                            pending.push_front(part);
                        }
                    }
                    Ok(metadata) => {
                        if !pending.is_empty() && !metadata.is_dir() {
                            return Err(hc_path_ambiguous(format!(
                                "path component '{}' is not a directory",
                                resolved.display()
                            )));
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => missing = true,
                    Err(error) => {
                        return Err(hc_path_ambiguous(format!(
                            "cannot inspect path '{}': {error}",
                            resolved.display()
                        )));
                    }
                }
            }
            Some(Component::Prefix(_)) => {
                return Err(hc_path_ambiguous("unsupported path prefix"));
            }
        }
    }
    Ok(resolved)
}

fn hc_required_terminal<'a>(terminal: &'a str, method: &str) -> Result<&'a str, HerdrCoreError> {
    let terminal = terminal.trim();
    if terminal.is_empty() {
        return Err(hc_invalid_params(format!("{method} terminal is required")));
    }
    Ok(terminal)
}

fn hc_validate_terminal_name(name: &str) -> Result<(), HerdrCoreError> {
    let valid = !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
        });
    if valid {
        Ok(())
    } else {
        Err(hc_invalid_params(format!(
            "invalid terminal name '{name}': herdr-core accepts 1..=32 of a-z 0-9 - _ ."
        )))
    }
}

fn hc_insert_cwd(params: &mut Map<String, Value>, cwd: Option<&Path>) {
    if let Some(cwd) = cwd {
        params.insert("cwd".to_owned(), json!(cwd.to_string_lossy().into_owned()));
    }
}

fn decode_hc_base64_field(raw: &Value, key: &str) -> Result<String, HerdrCoreError> {
    let Some(encoded) = raw.get(key).and_then(Value::as_str) else {
        return Ok(String::new());
    };
    if encoded.is_empty() {
        return Ok(String::new());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|error| HerdrCoreError {
            code: "parse_error".to_owned(),
            kind: None,
            message: format!("invalid base64 in herdr-core {key}: {error}"),
        })?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn parse_hello_result(raw: &Value) -> Result<HerdrCoreHello, HerdrCoreError> {
    let generation_u64 = raw
        .get("generation")
        .and_then(Value::as_u64)
        .ok_or_else(|| HerdrCoreError {
            code: "parse_error".to_owned(),
            kind: None,
            message: "herdr-core hello response missing integer generation".to_owned(),
        })?;
    let generation = u32::try_from(generation_u64).map_err(|_| HerdrCoreError {
        code: "unsupported_generation".to_owned(),
        kind: None,
        message: format!("herdr-core protocol generation {generation_u64} out of range"),
    })?;
    if generation != HERDR_CORE_PROTOCOL_GENERATION {
        return Err(HerdrCoreError {
            code: "unsupported_generation".to_owned(),
            kind: Some("unsupported_generation".to_owned()),
            message: format!(
                "herdr-core reported protocol generation {generation}, expected {HERDR_CORE_PROTOCOL_GENERATION}"
            ),
        });
    }
    let version = raw
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let framed = raw.get("framed").and_then(Value::as_bool).unwrap_or(false);
    // This adapter always negotiates `framed: false` and speaks newline-delimited
    // JSON-RPC, so a framed peer would desynchronize the connection: refuse it
    // instead of parsing framed bytes as lines.
    if framed {
        return Err(HerdrCoreError {
            code: "herdr_core_framed_unsupported".to_owned(),
            kind: Some("framed_unsupported".to_owned()),
            message: "herdr-core switched this connection to framed mode; herdr-mcp only speaks newline-delimited JSON-RPC".to_owned(),
        });
    }
    let methods = raw
        .get("methods")
        .and_then(Value::as_array)
        .ok_or_else(|| HerdrCoreError {
            code: "parse_error".to_owned(),
            kind: None,
            message: "herdr-core hello response missing methods[]".to_owned(),
        })?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect::<BTreeSet<_>>();
    let features = raw
        .get("features")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let core_id = raw
        .get("core")
        .and_then(|c| c.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let core_name = raw
        .get("core")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(HerdrCoreHello {
        generation,
        version,
        core_id,
        core_name,
        framed,
        methods,
        features,
    })
}

/// The backend route admitted for one already-declared public tool call.
///
/// `Tui` keeps the historical in-process snapshot/socket implementation.
/// Both variants retain the selection admitted for this invocation; `HerdrCore`
/// also carries the negotiated client for the narrow `hc` primitives (#935).
pub enum PublicToolRoute {
    Tui(RuntimeBackendSelection),
    HerdrCore(HerdrCoreClient, RuntimeBackendSelection),
}

impl PublicToolRoute {
    pub fn herdr_core_client(&self) -> Option<&HerdrCoreClient> {
        match self {
            Self::Tui(_) => None,
            Self::HerdrCore(client, _) => Some(client),
        }
    }

    pub fn selection(&self) -> &RuntimeBackendSelection {
        match self {
            Self::Tui(selection) | Self::HerdrCore(_, selection) => selection,
        }
    }
}

/// Fail-closed admission and routing for one frozen Epoch-5 public tool invocation (#922, #935, #936).
///
/// The tool catalog itself never changes: this gate decides only whether the
/// *selected backend* may serve an already-declared tool. `tui` is the default
/// and admits everything without touching a socket; `herdr-core` re-negotiates
/// `hello` and applies the adapter's capability table. Any backend-selection
/// error (for example `HERDR_MCP_RUNTIME_BACKEND=auto`) fails closed instead of
/// falling back to the TUI path.
///
/// `admitted` is the backend this runtime process selected when it started and
/// carried through `AppState`/`RuntimeContext` for the process lifetime.
/// `admitted_config` carries the same startup pinning: `Some` resolves the
/// drift check against the config file and environment captured at admission
/// ([`verify_admitted_backend_config`]), while `None` resolves the live process
/// environment ([`verify_admitted_backend`]). A request whose pinned
/// env/config resolves to another backend or, while on `herdr-core`, another
/// admitted socket fails closed with `invalid_runtime_backend` and requires a
/// restart (#936).
pub fn public_tool_route(
    tool_name: &str,
    admitted: &RuntimeBackendSelection,
    admitted_config: Option<&AdmittedBackendConfig>,
    expected_target: Option<&Value>,
) -> Result<PublicToolRoute, Value> {
    // 1.2 S0: this admission is the `connect` phase of the request envelope.
    // For `herdr-core` it covers the socket connect, peer-UID check and hello;
    // for `tui` it is the local admission only (typically sub-millisecond).
    let admission_started = std::time::Instant::now();
    let result = (|| {
        let selection = match admitted_config {
            Some(config) => verify_admitted_backend_config(admitted, config),
            None => verify_admitted_backend(admitted),
        }
        .map_err(|error| {
            invalid_runtime_backend_tool_error(tool_name, &error, "backend_selection")
        })?;
        public_tool_route_for_selection(tool_name, &selection, expected_target)
    })();
    crate::observability::add_connect_ms(
        admission_started
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64,
    );
    result
}

/// One admitted-backend comparison for every request path (#768).
///
/// Returns the live selection that still matches `admitted`, so callers route
/// from the same read instead of resolving the config twice and letting a
/// concurrent change slip between the check and the dispatch.
///
/// Without this check an already running TUI candidate would honour a later
/// `runtime.backend = "herdr-core"` edit on its next request, although its
/// state and background workers were only admitted for TUI (#936). Request
/// paths that carry a pinned [`AdmittedBackendConfig`] — the candidate
/// transport entrypoint and `tools/call` — read that startup config instead;
/// see [`verify_admitted_backend_config`] (#991).
pub fn verify_admitted_backend(
    admitted: &RuntimeBackendSelection,
) -> Result<RuntimeBackendSelection, String> {
    let selection = resolve_process_backend_selection()?;
    admission_drift(admitted, &selection)?;
    Ok(selection)
}

/// The admission inputs a runtime captured when it started (#768).
///
/// A running process cannot change its own environment, so the only live input
/// that can drift is the config file this process actually started with.
/// Pinning that path and the start-time overrides keeps every request-time check
/// reading the same file, instead of a path that some later `HERDR_MCP_CONFIG_DIR`
/// mutation redirected.
#[derive(Debug, Clone)]
pub struct AdmittedBackendConfig {
    config_file: PathBuf,
    instance: crate::instance::InstanceId,
    env: EnvOverrides,
    /// Shared by every clone so all request paths reuse one parse (#1038).
    selection_cache: Arc<AdmittedSelectionCache>,
}

impl AdmittedBackendConfig {
    pub fn capture(paths: &RuntimePaths) -> Result<Self, String> {
        Ok(Self {
            config_file: paths.config_file.clone(),
            instance: paths.instance.clone(),
            env: EnvOverrides::from_process()?,
            selection_cache: Arc::default(),
        })
    }

    /// Explicit inputs, used by test fixtures that pin their own config file so
    /// an unrelated process-environment mutation cannot move it.
    #[cfg(test)]
    pub fn from_parts(
        config_file: PathBuf,
        instance: crate::instance::InstanceId,
        env: EnvOverrides,
    ) -> Self {
        Self {
            config_file,
            instance,
            env,
            selection_cache: Arc::default(),
        }
    }

    /// The selection the pinned config file resolves to now.
    ///
    /// Re-parses only when the config source's metadata stamp changed since the
    /// last successful parse (#1038); see [`config_source_stamp`] for when a
    /// source is never served from the cache.
    fn current_selection(&self) -> Result<RuntimeBackendSelection, String> {
        let stamp = config_source_stamp(&self.config_file, SystemTime::now());
        if let Some(selection) = stamp
            .as_ref()
            .and_then(|stamp| self.selection_cache.lookup(stamp))
        {
            return Ok(selection);
        }
        #[cfg(test)]
        self.selection_cache.parses.fetch_add(1, Ordering::Relaxed);
        // The stamp is taken before the read: a write racing this parse leaves
        // a newer stamp on disk, so the next check re-parses instead of
        // trusting a selection stored under the older stamp.
        let resolved =
            resolve_backend_selection_from_path(&self.config_file, &self.instance, &self.env);
        match (&resolved, stamp) {
            (Ok(selection), Some(stamp)) => self.selection_cache.store(stamp, selection.clone()),
            _ => self.selection_cache.clear(),
        }
        resolved
    }

    #[cfg(test)]
    pub(crate) fn config_parse_count(&self) -> u64 {
        self.selection_cache.parses.load(Ordering::Relaxed)
    }
}

/// A file modified this recently is never served from the selection cache: a
/// second same-length write inside one filesystem timestamp tick would leave
/// its `(modified, len)` stamp unchanged.
const ADMITTED_CONFIG_RACY_WINDOW: Duration = Duration::from_secs(2);

/// Process-local parse cache behind [`verify_admitted_backend_config`] (#1038).
#[derive(Debug, Default)]
struct AdmittedSelectionCache {
    entry: Mutex<Option<(ConfigSourceStamp, RuntimeBackendSelection)>>,
    #[cfg(test)]
    parses: AtomicU64,
}

impl AdmittedSelectionCache {
    fn lookup(&self, stamp: &ConfigSourceStamp) -> Option<RuntimeBackendSelection> {
        let entry = self.entry.lock().ok()?;
        entry
            .as_ref()
            .filter(|(cached, _)| cached == stamp)
            .map(|(_, selection)| selection.clone())
    }

    fn store(&self, stamp: ConfigSourceStamp, selection: RuntimeBackendSelection) {
        if let Ok(mut entry) = self.entry.lock() {
            *entry = Some((stamp, selection));
        }
    }

    fn clear(&self) {
        if let Ok(mut entry) = self.entry.lock() {
            *entry = None;
        }
    }
}

/// Which file [`Config::read_only_for_instance`] would parse, and its stamp.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigSourceStamp {
    Json(ConfigFileStamp),
    Legacy(ConfigFileStamp),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigFileStamp {
    modified: SystemTime,
    len: u64,
    /// File identity and inode change time: an atomic rename-replace or a
    /// permission change moves these even when `(modified, len)` is unchanged.
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

enum ConfigFileState {
    Present(ConfigFileStamp),
    Missing,
    Uncacheable,
}

/// The metadata stamp of the config source, or `None` when the source must be
/// read on every check: an absent config (its broken-symlink and ancestor
/// checks need the full read path, and there is nothing to parse), a metadata
/// error, a non-regular file, or a file modified within
/// [`ADMITTED_CONFIG_RACY_WINDOW`].
fn config_source_stamp(config_file: &Path, now: SystemTime) -> Option<ConfigSourceStamp> {
    match config_file_state(config_file, now) {
        ConfigFileState::Present(stamp) => Some(ConfigSourceStamp::Json(stamp)),
        ConfigFileState::Uncacheable => None,
        ConfigFileState::Missing => {
            match config_file_state(&config_file.with_file_name("config.toml"), now) {
                ConfigFileState::Present(stamp) => Some(ConfigSourceStamp::Legacy(stamp)),
                ConfigFileState::Missing | ConfigFileState::Uncacheable => None,
            }
        }
    }
}

fn config_file_state(path: &Path, now: SystemTime) -> ConfigFileState {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A dangling symlink is not "missing": the read path refuses it.
            return match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ConfigFileState::Missing
                }
                _ => ConfigFileState::Uncacheable,
            };
        }
        Err(_) => return ConfigFileState::Uncacheable,
    };
    if !metadata.is_file() {
        return ConfigFileState::Uncacheable;
    }
    let Ok(modified) = metadata.modified() else {
        return ConfigFileState::Uncacheable;
    };
    match now.duration_since(modified) {
        Ok(age) if age >= ADMITTED_CONFIG_RACY_WINDOW => {}
        _ => return ConfigFileState::Uncacheable,
    }
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    ConfigFileState::Present(ConfigFileStamp {
        modified,
        len: metadata.len(),
        #[cfg(unix)]
        identity,
    })
}

/// The same comparison as [`verify_admitted_backend`], read through the pinned
/// startup config instead of the current process environment.
///
/// This is the check the candidate entrypoint applies before any handler runs,
/// on the loopback TCP router, the trusted Unix IPC router and the `tools/call`
/// admission path itself (#991). An unreadable config, a failed path resolution
/// or a changed selection all fail closed: a running runtime never re-admits a
/// backend it did not start with.
pub fn verify_admitted_backend_config(
    admitted: &RuntimeBackendSelection,
    config: &AdmittedBackendConfig,
) -> Result<RuntimeBackendSelection, String> {
    let selection = config.current_selection()?;
    admission_drift(admitted, &selection)?;
    Ok(selection)
}

fn admission_drift(
    admitted: &RuntimeBackendSelection,
    live: &RuntimeBackendSelection,
) -> Result<(), String> {
    // A `tui` runtime never opens `herdr_core_socket`, so an unrelated socket
    // edit to a still-`tui` config is not a drift; only a `herdr-core` socket
    // change moves an execution target. The backend is always compared (#936).
    let socket_drift = live.backend == RuntimeBackend::HerdrCore
        && live.herdr_core_socket != admitted.herdr_core_socket;
    if live.backend != admitted.backend || socket_drift {
        return Err(format!(
            "runtime backend selection changed after startup (admitted '{}', now '{}'); restart the runtime to switch backends",
            admitted.backend.as_str(),
            live.backend.as_str()
        ));
    }
    Ok(())
}

/// Parse the Unix target fields observable before admission hello.
/// The optional core ID is opaque and stays checked after hello.
fn hc_expected_unix_target(value: &str) -> Option<(std::num::NonZeroI32, u64, u64)> {
    let mut parts = value.splitn(5, ':');
    if parts.next()? != "unix" {
        return None;
    }
    let decimal = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let pid_text = parts.next()?;
    let dev_text = parts.next()?;
    let ino_text = parts.next()?;
    if !decimal(pid_text) || !decimal(dev_text) || !decimal(ino_text) {
        return None;
    }
    let pid = pid_text
        .parse::<i32>()
        .ok()
        .and_then(std::num::NonZeroI32::new)?;
    let dev = dev_text.parse::<u64>().ok()?;
    let ino = ino_text.parse::<u64>().ok()?;
    Some((pid, dev, ino))
}

fn public_tool_route_for_selection(
    tool_name: &str,
    selection: &RuntimeBackendSelection,
    expected_target: Option<&Value>,
) -> Result<PublicToolRoute, Value> {
    match selection.backend {
        RuntimeBackend::Tui => Ok(PublicToolRoute::Tui(selection.clone())),
        RuntimeBackend::HerdrCore => {
            // These routes lack the TUI's access and mutation policies and result contract.
            // Reject before even negotiating with hc, regardless of its capabilities.
            // Phase 2 slice 1: the pre-connect refusals come from the single
            // route table, never from ad-hoc membership tests.
            match core_public_route(tool_name) {
                Some(CorePublicRoute {
                    kind: CorePublicRouteKind::PolicyBlockedParity,
                    ..
                }) => {
                    return Err(herdr_core_unsupported(
                        tool_name,
                        "public_tool_policy_parity",
                        "the selected herdr-core backend cannot enforce the public tool's access and safety policies and result contract",
                    ));
                }
                Some(CorePublicRoute {
                    kind: CorePublicRouteKind::PromptTrackingUnsupported,
                    ..
                }) => {
                    return Err(herdr_core_prompt_refusal());
                }
                _ => {}
            }
            let Some(socket_path) = selection.herdr_core_socket.as_deref() else {
                return Err(json!({
                    "ok": false,
                    "code": "herdr_core_socket_unconfigured",
                    "operation": tool_name,
                    "runtime_backend": selection.summary_json(),
                    "fallback_allowed": false,
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "failure_phase": "backend_selection",
                    "message": "herdr-core backend selected without a resolved socket path",
                }));
            };
            let pre_hello_target = expected_target
                .and_then(Value::as_str)
                .and_then(hc_expected_unix_target);
            if expected_target.is_some() && pre_hello_target.is_none() {
                return Err(json!({
                    "ok": false,
                    "code": "invalid_params",
                    "message": "expected_core_target must be a valid Unix target reference",
                    "delivery_state": "not_delivered",
                    "fallback_allowed": false,
                    "retryable": false,
                }));
            }
            let mut client = HerdrCoreClient::new(socket_path);
            client.pre_hello_expected_target = pre_hello_target;
            let capability_check = client.admit_public_tool(tool_name).map_err(|mut rejection| {
                if let Some(object) = rejection.as_object_mut() {
                    object.insert("operation".to_owned(), json!(tool_name));
                    object.insert("failure_phase".to_owned(), json!("backend_capability"));
                    let message = match object.get("required_capability").and_then(Value::as_str) {
                        Some(capability) => format!(
                            "the selected herdr-core backend does not serve '{tool_name}' (required capability '{capability}'); no TUI fallback is allowed"
                        ),
                        None => format!(
                            "the selected herdr-core backend cannot serve '{tool_name}'; no TUI fallback is allowed"
                        ),
                    };
                    object.insert("message".to_owned(), json!(message));
                }
                rejection
            });
            capability_check?;
            // #936: an advertised `terminal.run` is necessary but never
            // sufficient for the `herdr_exec_*` session contract; see
            // `EXEC_SESSION_UNSUPPORTED_PUBLIC_TOOLS`.
            if matches!(
                core_public_route(tool_name).map(|route| route.kind),
                Some(CorePublicRouteKind::SessionOwnershipUnsupported)
            ) {
                return Err(herdr_core_exec_session_unsupported(tool_name));
            }
            // A capability name in `hello` is necessary, never sufficient: the
            // in-process implementation of these tools still reads the live TUI
            // snapshot/socket, so admitting them would silently run on the TUI
            // runtime the operator did not select (#922).
            if matches!(
                core_public_route(tool_name).map(|route| route.kind),
                Some(CorePublicRouteKind::TuiRouted)
            ) {
                return Err(json!({
                    "ok": false,
                    "code": "runtime_capability_unsupported",
                    "operation": tool_name,
                    "required_capability": "public_tool_route",
                    "runtime_backend": selection.backend.as_str(),
                    "fallback_allowed": false,
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "failure_phase": "backend_capability",
                    "message": format!(
                        "'{tool_name}' is implemented on the Herdr TUI snapshot/socket and has no herdr-core route yet; it must not execute on the TUI backend when herdr-core is selected"
                    ),
                }));
            }
            Ok(PublicToolRoute::HerdrCore(client, selection.clone()))
        }
    }
}

/// Public tools whose only implementation is the TUI snapshot/socket path.
///
/// These six have no `hc` primitive at all (no listing, search, image, patch,
/// git or event-cursor surface), so `herdr-core` keeps failing them closed with
/// `runtime_capability_unsupported` (#935).
/// Public tools whose `herdr-core` semantics cannot be preserved safely (#936).
///
/// `hc terminal.run` creates a pty terminal (`t7`, a name, or `machine/t7`) in a
/// single address namespace that also holds every unrelated agent terminal, and
/// `hc` exposes no runtime-scoped session id, no ownership marker, no byte
/// cursor and no agent/repo binding. The public `herdr_exec_read` and
/// `herdr_exec_kill` contracts address a session by a caller-supplied
/// `session_id`, which is indistinguishable from another agent's terminal
/// address: forwarding it would disclose or kill work herdr-mcp does not own.
/// `herdr_exec_start` would create exactly such a session with no safe public
/// way to read or end it, i.e. an orphan claiming unsupported functionality.
///
/// All three fail closed instead of inventing an identity that `hc`
/// does not provide. One-shot `herdr_exec` is separately blocked until its
/// public access and mutation policy can be enforced.
/// Phase 2 slice 1 (#768 / #950): the complete `herdr-core` public route table
/// for the frozen 18-tool catalog.
///
/// Exactly three read-only tools are servable on Core; every other tool is
/// enumerated here with the reason it stays closed, so a new tool can never
/// become servable by falling through a lookup. The refusal reason and the
/// mutation attribute are deliberately separate fields: a read-only tool can be
/// refused (for now) without being classified as mutating, and a mutating tool
/// can be TUI-routed without changing the capability projected by the existing
/// admission order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorePublicRouteKind {
    /// Served by the same admitted Core client; read-only.
    ServableReadOnly,
    /// Access/mutation policy parity cannot be proven on Core (#936).
    PolicyBlockedParity,
    /// `herdr_prompt` task tracking and identity cannot be preserved.
    PromptTrackingUnsupported,
    /// `hc` terminals have no runtime-owned session identity, cursor or cleanup.
    SessionOwnershipUnsupported,
    /// Implemented on the TUI snapshot/socket only (list/grep/image/patch/git/since).
    TuiRouted,
    /// Local skill documents: refused by the local-method gate in `mcp.rs`.
    LocalMethodUnsupported,
}

/// One classified Core route: the refusal reason plus whether the TUI
/// implementation can mutate state. `requires_root_lease()` is true only for
/// routes that really mutate, so slice 4's future read-only file route is not
/// pre-classified as a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CorePublicRoute {
    pub kind: CorePublicRouteKind,
    mutates: bool,
}

impl CorePublicRoute {
    const fn new(kind: CorePublicRouteKind, mutates: bool) -> Self {
        Self { kind, mutates }
    }

    /// Whether the TUI implementation of this tool can mutate state. Used by
    /// the slice-1 invariant test; there is no production gate here (the
    /// existing admission order still produces every refusal envelope).
    #[cfg(test)]
    pub const fn mutates(self) -> bool {
        self.mutates
    }

    /// Routes that would need a Core-side root lease before executing. Only
    /// genuinely mutating routes; today every such route is refused, so this is
    /// a documented precondition, not an implemented gate.
    #[cfg(test)]
    pub const fn requires_root_lease(self) -> bool {
        self.mutates
    }
}

/// Classify one public tool for the `herdr-core` backend. `None` means the name
/// is outside the frozen catalog, so no Core route is claimed for it.
pub fn core_public_route(tool_name: &str) -> Option<CorePublicRoute> {
    use CorePublicRouteKind as Kind;
    let (kind, mutates) = match tool_name {
        // Servable: same admitted client, read-only.
        "herdr_methods" | "herdr_inspect" | "herdr_call" => (Kind::ServableReadOnly, false),
        // Access/mutation policy parity is missing (#936). `fs_read` is
        // read-only; it is refused for now because Core cannot couple the
        // authorization to the object it actually opens (design slice 4).
        "herdr_fs_read" => (Kind::PolicyBlockedParity, false),
        "herdr_fs_write" | "herdr_fs_edit" | "herdr_exec" => (Kind::PolicyBlockedParity, true),
        "herdr_prompt" => (Kind::PromptTrackingUnsupported, true),
        "herdr_exec_start" | "herdr_exec_kill" => (Kind::SessionOwnershipUnsupported, true),
        "herdr_exec_read" => (Kind::SessionOwnershipUnsupported, false),
        // TUI snapshot/socket only. `fs_patch` and `git` can mutate; the other
        // four are read-only.
        "herdr_fs_list" | "herdr_fs_grep" | "herdr_fs_image" | "herdr_since" => {
            (Kind::TuiRouted, false)
        }
        "herdr_fs_patch" | "herdr_git" => (Kind::TuiRouted, true),
        "herdr_skill" => (Kind::LocalMethodUnsupported, false),
        _ => return None,
    };
    Some(CorePublicRoute::new(kind, mutates))
}

/// Tools whose twenty-tool catalog projection is refused on `herdr-core`,
/// derived from the single route table so the two can never drift.
fn herdr_core_policy_blocked_tools() -> Vec<&'static str> {
    crate::contract::tool_names()
        .into_iter()
        .filter(|tool| {
            core_public_route(tool).is_some_and(|route| {
                matches!(
                    route.kind,
                    CorePublicRouteKind::PolicyBlockedParity
                        | CorePublicRouteKind::PromptTrackingUnsupported
                        | CorePublicRouteKind::SessionOwnershipUnsupported
                )
            })
        })
        .collect()
}

/// The single refusal envelope for the unowned `herdr_exec_*` session contract.
///
/// Shared by backend admission ([`public_tool_route`]) and the route-level
/// shims, so neither layer can be changed into creating or addressing an `hc`
/// terminal that herdr-mcp does not own.
pub fn herdr_core_exec_session_unsupported(operation: &str) -> Value {
    json!({
        "ok": false,
        "code": "runtime_capability_unsupported",
        "operation": operation,
        "required_capability": "exec_session_ownership",
        "runtime_backend": RuntimeBackend::HerdrCore.as_str(),
        "fallback_allowed": false,
        "retryable": false,
        "delivery_state": "not_delivered",
        "failure_phase": "backend_capability",
        "message": format!(
            "'{operation}' is refused on the herdr-core backend: hc terminal addresses are one namespace shared with every unrelated agent terminal, and hc exposes no runtime-scoped session id, ownership marker or byte cursor, so a caller-supplied session_id could read or kill work herdr-mcp does not own (and starting a session would create one no public route can safely read or end); one-shot execution also remains unavailable on this backend until public tool policy parity is provided"
        ),
    })
}

/// Phase 2 slice 2 (#768 / #950): execution-class classification for the
/// root-lease gate. Exactly the `herdr_exec*` family is execution; everything
/// else in the frozen catalog is `NotExecution`, and a name outside the catalog
/// is `Unknown` so the gate can fail closed instead of falling through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreExecutionRoute {
    /// One-shot execution or session start/kill: mutating.
    Mutating,
    /// Read-only session inspection.
    ReadOnly,
    /// In the frozen catalog, but not an execution route.
    NotExecution,
    /// Outside the frozen catalog.
    Unknown,
}

pub fn core_execution_route(tool_name: &str) -> CoreExecutionRoute {
    match tool_name {
        "herdr_exec" | "herdr_exec_start" | "herdr_exec_kill" => CoreExecutionRoute::Mutating,
        "herdr_exec_read" => CoreExecutionRoute::ReadOnly,
        _ if core_public_route(tool_name).is_some() => CoreExecutionRoute::NotExecution,
        _ => CoreExecutionRoute::Unknown,
    }
}

/// Fail-closed refusal for an execution-class tool outside the frozen catalog.
pub fn core_execution_unknown_refusal(tool_name: &str) -> Value {
    herdr_core_unsupported(
        tool_name,
        "public_tool_route",
        "unknown herdr-core execution route; no route is claimed for this name and the request was not delivered",
    )
}

/// Tool-level #941 verification usable *before* an execution precondition, so the
/// admitted backend/socket fence stays the first check and its refusal envelope
/// is identical to the one `public_tool_route` produces.
pub fn verify_admitted_backend_for_tool(
    tool_name: &str,
    admitted: &RuntimeBackendSelection,
    admitted_config: Option<&AdmittedBackendConfig>,
) -> Result<(), Value> {
    let verify = match admitted_config {
        Some(config) => verify_admitted_backend_config(admitted, config),
        None => verify_admitted_backend(admitted),
    };
    verify
        .map(|_| ())
        .map_err(|error| invalid_runtime_backend_tool_error(tool_name, &error, "backend_selection"))
}

/// A public tool or forwarded method the selected `herdr-core` backend cannot
/// serve, reported with the same fail-closed envelope as every other admission
/// rejection.
pub fn herdr_core_unsupported(operation: &str, required_capability: &str, message: &str) -> Value {
    json!({
        "ok": false,
        "code": "runtime_capability_unsupported",
        "operation": operation,
        "required_capability": required_capability,
        "runtime_backend": RuntimeBackend::HerdrCore.as_str(),
        "fallback_allowed": false,
        "retryable": false,
        "delivery_state": "not_delivered",
        "failure_phase": "backend_capability",
        "message": message,
    })
}

/// Stable refusal code for a request that reached a runtime whose live backend
/// selection no longer matches the selection it admitted at startup (#768).
pub const INVALID_RUNTIME_BACKEND_CODE: &str = "invalid_runtime_backend";

fn invalid_runtime_backend_tool_error(tool_name: &str, error: &str, phase: &str) -> Value {
    json!({
        "ok": false,
        "code": json!(INVALID_RUNTIME_BACKEND_CODE),
        "operation": tool_name,
        "message": error,
        "fallback_allowed": false,
        "retryable": false,
        "delivery_state": "not_delivered",
        "failure_phase": phase,
    })
}

/// Refusal envelope for `herdr_prompt` under `herdr-core` (#936).
pub fn herdr_core_prompt_refusal() -> Value {
    herdr_core_unsupported(
        "herdr_prompt",
        "prompt_task_tracking_and_identity",
        "herdr-core cannot preserve herdr_prompt task tracking and identity; the prompt was not delivered",
    )
}

/// Canonical refusal policy for local/forwarded methods under `herdr-core`.
///
/// Shared by `dispatch_admitted_tool` (`mcp.rs`) and `herdr_core_methods`
/// discovery so `herdr_methods` never advertises a refused local method as
/// servable on the selected backend.
pub fn herdr_core_local_method_refusal(method: &str) -> Option<(&'static str, &'static str)> {
    let normalized = method.trim().to_ascii_lowercase();
    if normalized == crate::progressive_skills::TEXT_WRITE_METHOD {
        return Some((
            "public_tool_policy_parity",
            "herdr_mcp.text.write cannot run locally while the herdr-core backend is selected",
        ));
    }
    if normalized.starts_with("herdr_mcp.agent.task.")
        || matches!(
            normalized.as_str(),
            crate::codex_history::RESUME_METHOD
                | crate::codex_history::LIST_METHOD
                | crate::codex_history::READ_METHOD
                | crate::progressive_skills::EXEC_WAIT_METHOD
                | crate::progressive_skills::WORK_PICKUP_METHOD
                | "artifact.import"
                | "herdr_mcp.skill.list"
                | "herdr_mcp.skill.describe"
                | "herdr_mcp.skill.load"
                | "herdr_mcp.planning.advise"
                | "herdr_mcp.github.status"
                | "herdr_mcp.cleanup.preview"
        )
    {
        return Some((
            "tui_backend_isolation",
            "this operation depends on TUI state or execution and is unavailable on herdr-core",
        ));
    }
    None
}

// Narrow `herdr-core` tool routes (#935).
//
// Each route maps one already-admitted public tool onto a `HerdrCoreClient`
// primitive. They return the same `{ok: false, code, ...}` envelope as the TUI
// implementations so callers never have to branch on the backend, and every
// refusal carries `retryable: false` plus an explicit delivery state.

/// `herdr_methods` under `herdr-core`: the dynamically negotiated
/// `hello.methods` plus the herdr-mcp local method registry, filtered by
/// `query` (case-insensitive substring, matching the TUI inventory).
pub fn herdr_core_methods(client: &HerdrCoreClient, query: &str) -> Value {
    let hello = match client.handshake_with_phase() {
        Ok(hello) => hello,
        Err(failure) => {
            return herdr_core_error_json(
                &failure.error,
                "herdr_methods",
                hc_delivery_state(&failure.error, failure.phase),
            );
        }
    };
    let needle = query.trim().to_ascii_lowercase();
    let mut methods: Vec<Value> = hello
        .methods
        .iter()
        .filter(|method| needle.is_empty() || method.to_ascii_lowercase().contains(&needle))
        .map(|method| {
            json!({
                "method": method,
                "source": "herdr_core_hello",
                "route": "herdr_core",
                // `forwardable` is the static allowlist verdict, never an
                // authorization: the peer's declaration plus this flag is an
                // observation projection (slice 3).
                "forwardable": hc_forwarding_refusal(method.trim()).is_none(),
                "declared_only": true,
            })
        })
        .collect();
    let mut local: Vec<Value> = crate::progressive_skills::local_method_schemas(query)
        .into_iter()
        .map(|mut schema| {
            let blocked_capability = schema
                .get("method")
                .and_then(Value::as_str)
                .and_then(herdr_core_local_method_refusal)
                .map(|(cap, _)| cap);
            if let Some(object) = schema.as_object_mut() {
                object.insert("route".to_owned(), json!("workstation_local"));
                object.insert("servable".to_owned(), json!(blocked_capability.is_none()));
                object.insert(
                    "blocked_on_backend".to_owned(),
                    json!(blocked_capability.is_some()),
                );
                if let Some(capability) = blocked_capability {
                    object.insert("required_capability".to_owned(), json!(capability));
                }
            }
            schema
        })
        .collect();
    methods.append(&mut local);
    json!({
        "ok": true,
        "count": methods.len(),
        "methods": methods,
        "source": "herdr-core hello.methods (dynamically negotiated)",
        // Observation projection, never an authority: `hello.methods` proves the
        // peer declares a method, not that the caller is authorized, the target
        // is authenticated, or any terminal is owned by this runtime.
        "capability_projection": "declared_by_peer; not authorization, authentication or ownership",
        "local_method_source": "herdr_mcp_local_registry",
        "runtime_backend": "herdr-core",
        "herdr_core": {
            "core_id": hello.core_id,
            "core_name": hello.core_name,
            "protocol_generation": hello.generation,
            "target_ref": client.advisory_target_ref(hello.core_id.as_deref()),
            "identity_scope": "advisory hello and Unix socket identity; not an authenticated or pinned process identity",
        },
    })
}

/// `herdr_exec_start` is refused on `herdr-core` (#936).
///
/// `terminal.run` creates a pty terminal in one address namespace shared with
/// every unrelated agent terminal, and `hc` offers no runtime-scoped session id,
/// ownership marker or byte cursor. Starting one would create a session that no
/// public route can safely read or end, so the route fails closed instead of
/// inventing an identity. The one-shot `herdr_exec` route also fails closed
/// until public tool policy and result contract parity is available.
pub fn herdr_core_exec_start(_client: &HerdrCoreClient, _args: &Value) -> Value {
    herdr_core_exec_session_unsupported("herdr_exec_start")
}

/// `herdr_exec_read` is refused on `herdr-core` (#936).
///
/// The public contract addresses a session by `session_id` and reads a byte
/// cursor. `hc terminal.read` takes a bare terminal address — which may be an
/// unrelated agent terminal — and returns screen/history text with no cursor, so
/// neither ownership nor the cursor contract can be preserved.
pub fn herdr_core_exec_read(_client: &HerdrCoreClient, _args: &Value) -> Value {
    herdr_core_exec_session_unsupported("herdr_exec_read")
}

/// `herdr_exec_kill` is refused on `herdr-core` (#936).
///
/// `hc terminal.kill` accepts any address in the shared terminal namespace, so a
/// caller-supplied `session_id` could end another agent's work. Ownership cannot
/// be proven without inventing identity, so the route fails closed.
pub fn herdr_core_exec_kill(_client: &HerdrCoreClient, _args: &Value) -> Value {
    herdr_core_exec_session_unsupported("herdr_exec_kill")
}

/// The herdr-core transport cannot preserve prompt task tracking and identity.
/// Refuse every prompt before attempting delivery.
pub fn herdr_core_prompt(_client: &HerdrCoreClient, _args: &Value) -> Value {
    herdr_core_prompt_refusal()
}

/// Rejection for an `expected_core_target` on any method other than
/// `server.status` or `herdr_mcp.core.terminals.send` (#944/#946/#768).
///
/// Shared with the pre-admission check in `mcp::tool_call` so the public result
/// cannot drift depending on which phase catches the request, and so the same
/// result is returned whether `params` arrived as an object or as a JSON string.
pub fn herdr_core_expected_target_unsupported() -> Value {
    json!({
        "ok": false,
        "code": "invalid_params",
        "message": "expected_core_target is only supported for read-only server.status, herdr_mcp.core.terminals.send, and herdr_mcp.agent.task.dispatch with a core:<terminal> target",
        "delivery_state": "not_delivered",
        "fallback_allowed": false,
        "retryable": false,
    })
}

/// `herdr_call` forwarding under `herdr-core`.
///
/// Local `herdr_mcp.*` methods never reach here. The method name is trimmed
/// before any decision, so leading whitespace cannot slip past the `machine.*`
/// fence (#936 P1-2). Raw forwarding is then limited to the precise read-only
/// allowlist in [`HERDR_CALL_FORWARDABLE_HC_METHODS`]; every file/machine/
/// terminal primitive fails closed with `herdr_core_method_prohibited` and
/// cannot bypass the
/// single-writer root lease, `HERDR_MCP_READONLY`, the secret-path denylist or
/// the prompt human boundary (#936 P0-1). Methods that are allowlisted but not
/// advertised by `hello.methods` still fail closed with
/// `runtime_capability_unsupported`.
pub fn herdr_core_call(client: &HerdrCoreClient, method: &str, params: Value) -> Value {
    let method = method.trim();
    if let Some(message) = hc_forwarding_refusal(method) {
        return json!({
            "ok": false,
            "code": "herdr_core_method_prohibited",
            "method": method,
            "runtime_backend": "herdr-core",
            "retryable": false,
            "fallback_allowed": false,
            "delivery_state": "not_delivered",
            "message": message,
        });
    }
    let mut params = params;
    let expected_target = params.get("expected_core_target");
    let expected_target = if let Some(value) = expected_target {
        if !method.eq_ignore_ascii_case("server.status") {
            return herdr_core_expected_target_unsupported();
        }
        let Some(expected) = value.as_str().filter(|value| !value.is_empty()) else {
            return json!({
                "ok": false,
                "code": "invalid_params",
                "message": "expected_core_target must be a non-empty string",
                "delivery_state": "not_delivered",
                "fallback_allowed": false,
                "retryable": false,
            });
        };
        let expected = expected.to_owned();
        params
            .as_object_mut()
            .unwrap()
            .remove("expected_core_target");
        Some(expected)
    } else {
        None
    };
    if let Some(expected) = &expected_target
        && client.admitted_target_ref().as_deref() != Some(expected)
    {
        return json!({
            "ok": false,
            "code": "herdr_core_target_changed",
            "message": "the Core listener target differs from the previous request",
            "runtime_backend": "herdr-core",
            "delivery_state": "not_delivered",
            "fallback_allowed": false,
            "retryable": false,
        });
    }
    match client.call_allowed_method_with_phase(method, params) {
        Ok(result) => json!({
            "ok": true,
            "runtime_backend": "herdr-core",
            "method": method,
            "result": result,
        }),
        Err(failure) => herdr_core_error_json(
            &failure.error,
            method,
            hc_delivery_state(&failure.error, failure.phase),
        ),
    }
}

#[cfg(test)]
#[derive(Debug, Clone)]
enum HcExecInvocation {
    Line(#[allow(dead_code)] String),
    Argv(#[allow(dead_code)] Vec<String>),
}

#[cfg(test)]
fn hc_exec_invocation(args: &Value, operation: &str) -> Result<HcExecInvocation, Value> {
    if args.get("steps").is_some_and(|steps| !steps.is_null()) {
        return Err(herdr_core_unsupported(
            operation,
            "exec_steps",
            "herdr-core does not support exec steps; the request was not delivered",
        ));
    }
    let command = hc_first_text(args, &["command"]);
    let program = hc_first_text(args, &["program"]);
    let raw_args = args.get("args");
    if command.is_some() && (program.is_some() || raw_args.is_some()) {
        return Err(hc_invalid_params_value(
            "command and program/args modes are mutually exclusive",
        ));
    }
    if let Some(command) = command {
        if command.trim().is_empty() {
            return Err(hc_invalid_params_value("command must not be empty"));
        }
        return Ok(HcExecInvocation::Line(command.to_owned()));
    }
    let Some(program) = program else {
        if raw_args.is_some() {
            return Err(hc_invalid_params_value(
                "program is required when args is provided",
            ));
        }
        return Err(hc_invalid_params_value(format!(
            "{operation} requires command or program/args"
        )));
    };
    if program.is_empty() || program.contains('\0') {
        return Err(hc_invalid_params_value(
            "program must be non-empty and contain no NUL",
        ));
    }
    let mut argv = vec![program.to_owned()];
    match raw_args {
        None | Some(Value::Null) => {}
        Some(Value::Array(values)) => {
            if values.len() > 128 {
                return Err(hc_invalid_params_value(
                    "args must contain at most 128 strings",
                ));
            }
            for value in values {
                let Some(value) = value.as_str() else {
                    return Err(hc_invalid_params_value("args must be an array of strings"));
                };
                if value.contains('\0') {
                    return Err(hc_invalid_params_value(
                        "args must contain only NUL-free strings",
                    ));
                }
                argv.push(value.to_owned());
            }
        }
        Some(_) => return Err(hc_invalid_params_value("args must be an array of strings")),
    }
    Ok(HcExecInvocation::Argv(argv))
}

#[cfg(test)]
fn hc_arg_text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

#[cfg(test)]
fn hc_first_text<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| hc_arg_text(args, key))
}

#[cfg(test)]
fn hc_invalid_params_value(message: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "code": "invalid_params",
        "runtime_backend": "herdr-core",
        "retryable": false,
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "message": message.into(),
    })
}

/// Error codes refused before an RPC frame is written to `hc`.
const HC_PREFLIGHT_ERROR_CODES: &[&str] = &[
    "invalid_params",
    "encode_error",
    "runtime_capability_unsupported",
    "herdr_core_identity_changed",
    "herdr_core_target_changed",
    "herdr_core_unreachable",
    "herdr_core_socket_unconfigured",
    "herdr_core_windows_ipc_unverified",
    "herdr_core_peer_uid_unverified",
    "herdr_core_peer_uid_mismatch",
    "herdr_core_peer_pid_unverified",
    "unsupported_generation",
    "readonly_mode",
    "secret_path_denied",
    "herdr_core_path_ambiguous",
    "file_too_large",
    "edit_too_large",
    "herdr_core_method_prohibited",
    "human_boundary_prohibited",
    "human_boundary_blocked",
];

fn hc_delivery_state(error: &HerdrCoreError, phase: HcFailurePhase) -> &'static str {
    if phase == HcFailurePhase::PreBusinessRpc
        || HC_PREFLIGHT_ERROR_CODES.contains(&error.code.as_str())
    {
        "not_delivered"
    } else {
        // A transport or framing failure after the RPC frame left this process
        // may already have been received by Core, whether read-only or mutating;
        // never mislabel it `not_delivered` (#768 open question 5).
        "unknown"
    }
}

pub(crate) fn herdr_core_error_json(
    error: &HerdrCoreError,
    operation: &str,
    delivery_state: &str,
) -> Value {
    let mut payload = json!({
        "ok": false,
        "code": error.code,
        "operation": operation,
        "runtime_backend": "herdr-core",
        "message": error.message,
        "retryable": false,
        "fallback_allowed": false,
        "delivery_state": delivery_state,
    });
    if let Some(object) = payload.as_object_mut() {
        if let Some(kind) = &error.kind {
            object.insert("kind".to_owned(), json!(kind));
        }
        if error.code == "runtime_capability_unsupported" {
            object.insert("required_capability".to_owned(), json!("herdr_core_method"));
            object.insert("failure_phase".to_owned(), json!("backend_capability"));
        }
    }
    payload
}

fn explicit_core_error_json(
    code: &str,
    kind: Option<&str>,
    operation: &str,
    message: impl Into<String>,
    delivery_state: &str,
) -> Value {
    let mut payload = json!({
        "ok": false,
        "code": code,
        "operation": operation,
        "runtime": "herdr-core",
        "runtime_backend": "herdr-core",
        "terminal_ownership": "not_asserted",
        "message": message.into(),
        "retryable": false,
        "fallback_allowed": false,
        "delivery_state": delivery_state,
    });
    if let Some(object) = payload.as_object_mut() {
        if let Some(kind) = kind {
            object.insert("kind".to_owned(), json!(kind));
        }
        if code == "runtime_capability_unsupported" {
            object.insert("required_capability".to_owned(), json!("herdr_core_method"));
            object.insert("failure_phase".to_owned(), json!("backend_capability"));
        }
    }
    payload
}

fn explicit_core_session_error(operation: &str, failure: &HcSessionFailure) -> Value {
    explicit_core_error_json(
        &failure.error.code,
        failure.error.kind.as_deref(),
        operation,
        failure.error.message.clone(),
        hc_delivery_state(&failure.error, failure.phase),
    )
}

fn validate_explicit_core_params_object<'a>(
    params: &'a Value,
    operation: &str,
    allowed_keys: &[&str],
) -> Result<&'a Map<String, Value>, Value> {
    let Some(object) = params.as_object() else {
        return Err(explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            operation,
            format!("{operation} params must be a JSON object"),
            "not_delivered",
        ));
    };
    for key in object.keys() {
        if !allowed_keys.contains(&key.as_str()) {
            return Err(explicit_core_error_json(
                "invalid_params",
                Some("invalid_params"),
                operation,
                format!("{operation} does not accept parameter '{key}'"),
                "not_delivered",
            ));
        }
    }
    Ok(object)
}

fn validate_explicit_core_terminal_arg<'a>(
    object: &'a Map<String, Value>,
    operation: &str,
) -> Result<&'a str, Value> {
    let Some(raw) = object.get("terminal").and_then(Value::as_str) else {
        return Err(explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            operation,
            format!("{operation} requires a non-empty string 'terminal'"),
            "not_delivered",
        ));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            operation,
            format!(
                "{operation} 'terminal' must be 1..=128 non-whitespace, control-free characters"
            ),
            "not_delivered",
        ));
    }
    Ok(trimmed)
}

fn truncate_tail_utf8(text: &str, max_bytes: usize) -> (&str, bool, usize) {
    if text.len() <= max_bytes {
        return (text, false, 0);
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (&text[start..], true, start)
}

fn resolve_explicit_core_client(
    selection: &RuntimeBackendSelection,
    admitted_core_client: Option<&HerdrCoreClient>,
    operation: &str,
) -> Result<HerdrCoreClient, Value> {
    if let Some(client) = admitted_core_client {
        return Ok(client.clone());
    }
    let socket = match selection.herdr_core_socket.clone() {
        Some(path) => path,
        None => {
            let env = EnvOverrides::from_process().map_err(|error| {
                explicit_core_error_json(
                    "herdr_core_socket_unconfigured",
                    None,
                    operation,
                    error,
                    "not_delivered",
                )
            })?;
            resolve_herdr_core_socket_path(None, &env).map_err(|error| {
                explicit_core_error_json(
                    "herdr_core_socket_unconfigured",
                    None,
                    operation,
                    error,
                    "not_delivered",
                )
            })?
        }
    };
    Ok(HerdrCoreClient::new(socket))
}

/// Explicit read-only `herdr_mcp.core.*` observation namespace (#768 Option B).
///
/// Works from both default TUI instances and `herdr-core` instances without
/// silent fallback: every call targets `herdr-core` directly through
/// `HerdrCoreClient` (with #941 outbound peer UID + pre-hello OS peer PID +
/// gen-1 `hello` negotiation; Windows fails closed with
/// `herdr_core_windows_ipc_unverified`) and explicitly tags responses with
/// `runtime: "herdr-core"` and `terminal_ownership: "not_asserted"`.
pub fn herdr_core_explicit_readonly_call(
    selection: &RuntimeBackendSelection,
    admitted_core_client: Option<&HerdrCoreClient>,
    method: &str,
    params: &Value,
) -> Value {
    match method {
        crate::progressive_skills::CORE_STATUS_METHOD => {
            if let Err(err) = validate_explicit_core_params_object(params, method, &[]) {
                return err;
            }
            let client = match resolve_explicit_core_client(selection, admitted_core_client, method)
            {
                Ok(client) => client,
                Err(err) => return err,
            };
            let call_timeout = client.timeout;
            match client.with_negotiated_session_budget_with_phase(
                call_timeout,
                false,
                |hello, peer_pid, stream| {
                    let capabilities = RuntimeCapabilities::from_herdr_core_methods(&hello.methods);
                    if !capabilities.server_status {
                        return Err(HcSessionFailure::pre_business(HerdrCoreError {
                            code: "runtime_capability_unsupported".to_owned(),
                            kind: None,
                            message: "herdr-core hello did not advertise server.status".to_owned(),
                        }));
                    }
                    let status = rpc_call_line(
                        stream,
                        &client.socket_path,
                        "server.status",
                        json!({}),
                        call_timeout,
                    )
                    .map_err(HcSessionFailure::business_transport)?;
                    let mut c = client.clone();
                    c.admitted_peer_pid = peer_pid;
                    let target_ref = c.advisory_target_ref(hello.core_id.as_deref());
                    let mut methods_vec: Vec<String> = hello.methods.iter().cloned().collect();
                    methods_vec.sort();
                    Ok(json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "runtime_backend": "herdr-core",
                        "terminal_ownership": "not_asserted",
                        "fallback_allowed": false,
                        "core": {
                            "core_id": hello.core_id,
                            "core_name": hello.core_name,
                            "version": hello.version,
                            "protocol_generation": hello.generation,
                            "target_ref": target_ref,
                            "socket_path": client.socket_path().to_string_lossy(),
                        },
                        "pid": status.get("pid").cloned().unwrap_or(Value::Null),
                        "uptime_ms": status.get("uptime_ms").cloned().unwrap_or(Value::Null),
                        "live_terminals": status.get("live").and_then(Value::as_u64).unwrap_or(0),
                        "finished_terminals": status.get("finished").and_then(Value::as_u64).unwrap_or(0),
                        "terminal_counts_scope": "global, not visibility-filtered",
                        "methods_count": methods_vec.len(),
                        "features": hello.features,
                        "capabilities": capabilities.as_json(),
                    }))
                },
            ) {
                Ok(result) => result,
                Err(failure) => explicit_core_session_error(method, &failure),
            }
        }
        crate::progressive_skills::CORE_TERMINALS_LIST_METHOD => {
            let object = match validate_explicit_core_params_object(
                params,
                method,
                &["all", "labels", "limit"],
            ) {
                Ok(object) => object,
                Err(err) => return err,
            };
            let all = match object.get("all") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(value)) => Some(*value),
                Some(_) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("invalid_params"),
                        method,
                        "herdr_mcp.core.terminals.list 'all' must be a boolean",
                        "not_delivered",
                    );
                }
            };
            let labels = match object.get("labels") {
                None | Some(Value::Null) => None,
                Some(Value::Object(map)) => {
                    if map.len() > HC_TERMINALS_LIST_MAX_LABELS {
                        return explicit_core_error_json(
                            "invalid_params",
                            Some("invalid_params"),
                            method,
                            format!(
                                "herdr_mcp.core.terminals.list 'labels' accepts at most {HC_TERMINALS_LIST_MAX_LABELS} entries"
                            ),
                            "not_delivered",
                        );
                    }
                    let mut validated = Map::new();
                    for (key, value) in map {
                        let Some(val_str) = value.as_str() else {
                            return explicit_core_error_json(
                                "invalid_params",
                                Some("invalid_params"),
                                method,
                                "herdr_mcp.core.terminals.list 'labels' values must be strings",
                                "not_delivered",
                            );
                        };
                        if key.trim().is_empty()
                            || key.len() > 128
                            || val_str.len() > 256
                            || key.chars().any(char::is_control)
                            || val_str.chars().any(char::is_control)
                        {
                            return explicit_core_error_json(
                                "invalid_params",
                                Some("invalid_params"),
                                method,
                                "herdr_mcp.core.terminals.list 'labels' keys/values must be bounded and control-free",
                                "not_delivered",
                            );
                        }
                        validated.insert(key.clone(), json!(val_str));
                    }
                    Some(validated)
                }
                Some(_) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("invalid_params"),
                        method,
                        "herdr_mcp.core.terminals.list 'labels' must be an object of string pairs",
                        "not_delivered",
                    );
                }
            };
            let limit = match object.get("limit") {
                None | Some(Value::Null) => HC_TERMINALS_LIST_MAX_ITEMS,
                Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
                    Some(n) if (1..=HC_TERMINALS_LIST_MAX_ITEMS).contains(&n) => n,
                    _ => {
                        return explicit_core_error_json(
                            "invalid_params",
                            Some("invalid_params"),
                            method,
                            format!(
                                "herdr_mcp.core.terminals.list 'limit' must be an integer in 1..={HC_TERMINALS_LIST_MAX_ITEMS}"
                            ),
                            "not_delivered",
                        );
                    }
                },
            };

            let client = match resolve_explicit_core_client(selection, admitted_core_client, method)
            {
                Ok(client) => client,
                Err(err) => return err,
            };
            let call_timeout = client.timeout;
            match client.with_negotiated_session_budget_with_phase(
                call_timeout,
                false,
                |hello, peer_pid, stream| {
                    hc_require_method(&hello, "terminal.list")
                        .map_err(HcSessionFailure::pre_business)?;
                    let mut rpc_params = Map::new();
                    if let Some(all) = all {
                        rpc_params.insert("all".to_owned(), json!(all));
                    }
                    if let Some(labels) = labels {
                        rpc_params.insert("labels".to_owned(), Value::Object(labels));
                    }
                    let raw = rpc_call_line(
                        stream,
                        &client.socket_path,
                        "terminal.list",
                        Value::Object(rpc_params),
                        call_timeout,
                    )
                    .map_err(HcSessionFailure::business_transport)?;
                    let mut c = client.clone();
                    c.admitted_peer_pid = peer_pid;
                    let target_ref = c.advisory_target_ref(hello.core_id.as_deref());
                    let all_terminals = raw
                        .get("terminals")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let total_count = all_terminals.len();
                    let truncated = total_count > limit;
                    let returned: Vec<Value> = all_terminals.into_iter().take(limit).collect();
                    let returned_count = returned.len();
                    Ok(json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "runtime_backend": "herdr-core",
                        "terminal_ownership": "not_asserted",
                        "fallback_allowed": false,
                        "core": {
                            "core_id": hello.core_id,
                            "core_name": hello.core_name,
                            "version": hello.version,
                            "protocol_generation": hello.generation,
                            "target_ref": target_ref,
                        },
                        "terminals": returned,
                        "returned_count": returned_count,
                        "total_count": total_count,
                        "limit": limit,
                        "truncated": truncated,
                        "hidden_finished": raw.get("hidden_finished").and_then(Value::as_u64).unwrap_or(0),
                        "machines": raw.get("machines").cloned().unwrap_or_else(|| json!([])),
                    }))
                },
            ) {
                Ok(result) => result,
                Err(failure) => explicit_core_session_error(method, &failure),
            }
        }
        crate::progressive_skills::CORE_TERMINALS_GET_METHOD => {
            let object = match validate_explicit_core_params_object(params, method, &["terminal"]) {
                Ok(object) => object,
                Err(err) => return err,
            };
            let terminal = match validate_explicit_core_terminal_arg(object, method) {
                Ok(terminal) => terminal,
                Err(err) => return err,
            };
            let client = match resolve_explicit_core_client(selection, admitted_core_client, method)
            {
                Ok(client) => client,
                Err(err) => return err,
            };
            let call_timeout = client.timeout;
            match client.with_negotiated_session_budget_with_phase(
                call_timeout,
                false,
                |hello, peer_pid, stream| {
                    hc_require_method(&hello, "terminal.get")
                        .map_err(HcSessionFailure::pre_business)?;
                    let raw = rpc_call_line(
                        stream,
                        &client.socket_path,
                        "terminal.get",
                        json!({"terminal": terminal}),
                        call_timeout,
                    )
                    .map_err(HcSessionFailure::business_transport)?;
                    let mut c = client.clone();
                    c.admitted_peer_pid = peer_pid;
                    let target_ref = c.advisory_target_ref(hello.core_id.as_deref());
                    Ok(json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "runtime_backend": "herdr-core",
                        "terminal_ownership": "not_asserted",
                        "fallback_allowed": false,
                        "core": {
                            "core_id": hello.core_id,
                            "core_name": hello.core_name,
                            "version": hello.version,
                            "protocol_generation": hello.generation,
                            "target_ref": target_ref,
                        },
                        "terminal": raw,
                    }))
                },
            ) {
                Ok(result) => result,
                Err(failure) => explicit_core_session_error(method, &failure),
            }
        }
        crate::progressive_skills::CORE_TERMINALS_READ_METHOD => {
            let object = match validate_explicit_core_params_object(
                params,
                method,
                &["terminal", "lines", "max_bytes"],
            ) {
                Ok(object) => object,
                Err(err) => return err,
            };
            let terminal = match validate_explicit_core_terminal_arg(object, method) {
                Ok(terminal) => terminal,
                Err(err) => return err,
            };
            let lines = match object.get("lines") {
                None | Some(Value::Null) => HC_TERMINAL_READ_DEFAULT_LINES,
                Some(value) => match value.as_u64() {
                    Some(n) if (1..=HC_TERMINAL_READ_MAX_LINES).contains(&n) => n,
                    _ => {
                        return explicit_core_error_json(
                            "invalid_params",
                            Some("invalid_params"),
                            method,
                            format!(
                                "herdr_mcp.core.terminals.read 'lines' must be an integer in 1..={HC_TERMINAL_READ_MAX_LINES}"
                            ),
                            "not_delivered",
                        );
                    }
                },
            };
            let max_bytes = match object.get("max_bytes") {
                None | Some(Value::Null) => HC_TERMINAL_READ_DEFAULT_MAX_BYTES,
                Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
                    Some(n) if (1..=HC_TERMINAL_READ_MAX_BYTES).contains(&n) => n,
                    _ => {
                        return explicit_core_error_json(
                            "invalid_params",
                            Some("invalid_params"),
                            method,
                            format!(
                                "herdr_mcp.core.terminals.read 'max_bytes' must be an integer in 1..={HC_TERMINAL_READ_MAX_BYTES}"
                            ),
                            "not_delivered",
                        );
                    }
                },
            };

            let client = match resolve_explicit_core_client(selection, admitted_core_client, method)
            {
                Ok(client) => client,
                Err(err) => return err,
            };
            let call_timeout = client.timeout;
            match client.with_negotiated_session_budget_with_phase(
                call_timeout,
                false,
                |hello, peer_pid, stream| {
                    hc_require_method(&hello, "terminal.read")
                        .map_err(HcSessionFailure::pre_business)?;
                    let raw = rpc_call_line(
                        stream,
                        &client.socket_path,
                        "terminal.read",
                        json!({
                            "terminal": terminal,
                            "lines": lines,
                        }),
                        call_timeout,
                    )
                    .map_err(HcSessionFailure::business_transport)?;
                    let mut c = client.clone();
                    c.admitted_peer_pid = peer_pid;
                    let target_ref = c.advisory_target_ref(hello.core_id.as_deref());
                    let raw_text = raw.get("text").and_then(Value::as_str).unwrap_or("");
                    let raw_complete = raw.get("complete").and_then(Value::as_bool).unwrap_or(false);
                    let (bounded_text, truncated, dropped_bytes) =
                        truncate_tail_utf8(raw_text, max_bytes);
                    // Never claim `complete: true` when we truncated bytes.
                    let complete = raw_complete && !truncated;
                    Ok(json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "runtime_backend": "herdr-core",
                        "terminal_ownership": "not_asserted",
                        "fallback_allowed": false,
                        "core": {
                            "core_id": hello.core_id,
                            "core_name": hello.core_name,
                            "version": hello.version,
                            "protocol_generation": hello.generation,
                            "target_ref": target_ref,
                        },
                        "terminal": terminal,
                        "text": bounded_text,
                        "lines_requested": lines,
                        "max_bytes": max_bytes,
                        "total_bytes": raw_text.len(),
                        "returned_bytes": bounded_text.len(),
                        "truncated": truncated,
                        "truncated_bytes": dropped_bytes,
                        "truncation_edge": if truncated { json!("head_dropped") } else { Value::Null },
                        "complete": complete,
                        "how": raw.get("how").and_then(Value::as_str).unwrap_or("screen"),
                        "why": raw.get("why").cloned().unwrap_or(Value::Null),
                    }))
                },
            ) {
                Ok(result) => result,
                Err(failure) => explicit_core_session_error(method, &failure),
            }
        }
        crate::progressive_skills::CORE_TERMINALS_SEND_METHOD => {
            let object = match validate_explicit_core_params_object(
                params,
                method,
                &[
                    "terminal",
                    "text",
                    "force",
                    "if",
                    "wait",
                    "expected_core_target",
                ],
            ) {
                Ok(object) => object,
                Err(err) => return err,
            };
            let terminal = match validate_explicit_core_terminal_arg(object, method) {
                Ok(terminal) => terminal,
                Err(err) => return err,
            };
            let Some(text) = object.get("text").and_then(Value::as_str) else {
                return explicit_core_error_json(
                    "invalid_params",
                    Some("invalid_params"),
                    method,
                    "herdr_mcp.core.terminals.send requires a non-empty string 'text'",
                    "not_delivered",
                );
            };
            if text.trim().is_empty() {
                return explicit_core_error_json(
                    "invalid_params",
                    Some("invalid_params"),
                    method,
                    "herdr_mcp.core.terminals.send 'text' must not be empty",
                    "not_delivered",
                );
            }
            if text.len() > HC_TERMINAL_SEND_MAX_BYTES {
                return explicit_core_error_json(
                    "invalid_params",
                    Some("invalid_params"),
                    method,
                    format!(
                        "herdr_mcp.core.terminals.send 'text' exceeds the {HC_TERMINAL_SEND_MAX_BYTES}-byte limit"
                    ),
                    "not_delivered",
                );
            }
            if text.contains('\0') {
                return explicit_core_error_json(
                    "invalid_params",
                    Some("invalid_params"),
                    method,
                    "herdr_mcp.core.terminals.send 'text' must not contain NUL bytes",
                    "not_delivered",
                );
            }
            match object.get("force") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => {}
                Some(Value::Bool(true)) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("human_boundary_prohibited"),
                        method,
                        "force=true is prohibited: herdr_mcp.core.terminals.send never bypasses blocked human boundaries",
                        "not_delivered",
                    );
                }
                Some(_) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("invalid_params"),
                        method,
                        "herdr_mcp.core.terminals.send 'force' must be false or omitted",
                        "not_delivered",
                    );
                }
            }
            match object.get("wait") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => {}
                Some(Value::Bool(true)) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("invalid_params"),
                        method,
                        "wait=true is unsupported on herdr_mcp.core.terminals.send; send asynchronously and observe with herdr_mcp.core.terminals.get or .read",
                        "not_delivered",
                    );
                }
                Some(_) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("invalid_params"),
                        method,
                        "herdr_mcp.core.terminals.send 'wait' must be false or omitted",
                        "not_delivered",
                    );
                }
            }
            let if_state = match object.get("if") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if matches!(s.as_str(), "idle" | "working") => {
                    Some(s.as_str())
                }
                Some(_) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("invalid_params"),
                        method,
                        "herdr_mcp.core.terminals.send 'if' only supports 'idle' or 'working'",
                        "not_delivered",
                    );
                }
            };
            let expected_target = match object.get("expected_core_target") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => {
                    let parsed = match hc_expected_unix_target(raw) {
                        Some(parsed) => parsed,
                        None => {
                            return explicit_core_error_json(
                                "invalid_params",
                                Some("invalid_params"),
                                method,
                                "expected_core_target must be unix:<pid>:<dev>:<ino>:<core_id>",
                                "not_delivered",
                            );
                        }
                    };
                    Some((raw.as_str(), parsed))
                }
                Some(_) => {
                    return explicit_core_error_json(
                        "invalid_params",
                        Some("invalid_params"),
                        method,
                        "expected_core_target must be a non-empty string",
                        "not_delivered",
                    );
                }
            };
            if let Err(err) = hc_mutation_guard(method) {
                return explicit_core_error_json(
                    &err.code,
                    err.kind.as_deref(),
                    method,
                    err.message,
                    "not_delivered",
                );
            }

            let mut client =
                match resolve_explicit_core_client(selection, admitted_core_client, method) {
                    Ok(client) => client,
                    Err(err) => return err,
                };
            if let Some((_, parsed_target)) = expected_target {
                client.pre_hello_expected_target = Some(parsed_target);
            }
            let call_timeout = client.timeout;
            match client.with_negotiated_session_budget_with_phase(
                call_timeout,
                false,
                |hello, peer_pid, stream| {
                    hc_require_method(&hello, "terminal.send")
                        .map_err(HcSessionFailure::pre_business)?;
                    let mut c = client.clone();
                    c.admitted_peer_pid = peer_pid;
                    let target_ref = c.advisory_target_ref(hello.core_id.as_deref());
                    if let Some((expected_raw, _)) = expected_target
                        && target_ref.as_deref() != Some(expected_raw)
                    {
                        return Err(HcSessionFailure::pre_business(HerdrCoreError {
                            code: "herdr_core_target_changed".to_owned(),
                            kind: Some("core_target_changed".to_owned()),
                            message: "the Core listener target differs from expected_core_target; terminal.send was not delivered".to_owned(),
                        }));
                    }
                    let mut rpc_params = Map::new();
                    rpc_params.insert("terminal".to_owned(), json!(terminal));
                    rpc_params.insert("text".to_owned(), json!(text));
                    // Hard-locked false: human boundaries (`blocked`) are never bypassed.
                    rpc_params.insert("force".to_owned(), json!(false));
                    rpc_params.insert("wait".to_owned(), json!(false));
                    if let Some(if_state) = if_state {
                        rpc_params.insert("if".to_owned(), json!(if_state));
                    }
                    let raw = rpc_call_line(
                        stream,
                        &client.socket_path,
                        "terminal.send",
                        Value::Object(rpc_params),
                        call_timeout,
                    )
                    .map_err(|mut err| {
                        // Map `hc` structured pre-delivery domain refusals accurately:
                        // `blocked` maps to `human_boundary_blocked` (not delivered).
                        // `status_mismatch`/`not_found`/`finished`/`invalid_params`
                        // are explicit Core rejections before typing (not delivered).
                        // Transport/timeout/EOF/parse errors stay BusinessRpcTransport
                        // (`delivery_state: "unknown"`).
                        if err.kind.as_deref() == Some("blocked") {
                            err.code = "human_boundary_blocked".to_owned();
                            return HcSessionFailure::pre_business(err);
                        }
                        if matches!(
                            err.kind.as_deref(),
                            Some(
                                "status_mismatch"
                                    | "not_found"
                                    | "finished"
                                    | "invalid_params"
                                    | "machine_unknown"
                            )
                        ) {
                            return HcSessionFailure::pre_business(err);
                        }
                        HcSessionFailure::business_transport(err)
                    })?;
                    Ok(json!({
                        "ok": true,
                        "runtime": "herdr-core",
                        "runtime_backend": "herdr-core",
                        "terminal_ownership": "not_asserted",
                        "fallback_allowed": false,
                        "delivery_state": "submitted",
                        "core": {
                            "core_id": hello.core_id,
                            "core_name": hello.core_name,
                            "version": hello.version,
                            "protocol_generation": hello.generation,
                            "target_ref": target_ref,
                        },
                        "terminal": terminal,
                        "turn": raw.get("turn").cloned().unwrap_or(Value::Null),
                        "started": raw.get("started").cloned().unwrap_or(Value::Null),
                        "status": raw.get("status").cloned().unwrap_or(Value::Null),
                    }))
                },
            ) {
                Ok(result) => result,
                Err(failure) => explicit_core_session_error(method, &failure),
            }
        }
        other => explicit_core_error_json(
            "herdr_core_method_prohibited",
            None,
            other,
            format!("unsupported explicit Core read-only method '{other}'"),
            "not_delivered",
        ),
    }
}

/// Controlled `herdr-core` template spawn parameters (#1108 slice 2).
///
/// Templates-only: arbitrary `argv`, `env`, `line`, and remote `on` are never
/// accepted. The first task message is sent atomically with `terminal.run`
/// (`wait=false`, `no_parent=true`, `outlive_parent=true`, `no_notify=true`).
#[derive(Debug, Clone)]
pub struct CoreTemplateSpawnInput {
    pub template: String,
    pub task_text: String,
    pub cwd: String,
    pub task_id: String,
    pub name: Option<String>,
    pub keep: Option<bool>,
    pub expected_core_target: Option<Value>,
}

/// Probe whether the connected `herdr-core` server advertises `terminal.run`'s
/// `keep` (OSC 7577) parameter strictly via OpenRPC `rpc.discover` schema.
/// `terminal.keep` or `hello.features` alone do not prove `terminal.run` accepts
/// `keep`; when `rpc.discover` is unavailable or omits `keep` on `terminal.run`,
/// callers fail closed with `runtime_capability_unsupported`.
fn probe_core_keep_capability(
    hello: &HerdrCoreHello,
    stream: &mut HcSocketStream,
    socket_path: &Path,
    timeout: Duration,
) -> bool {
    if !hello.methods.iter().any(|m| m == "rpc.discover") {
        return false;
    }
    let Ok(doc) = rpc_call_line(stream, socket_path, "rpc.discover", json!({}), timeout) else {
        return false;
    };
    let Some(methods) = doc.get("methods").and_then(Value::as_array) else {
        return false;
    };
    let Some(run_method) = methods
        .iter()
        .find(|m| m.get("name").and_then(Value::as_str) == Some("terminal.run"))
    else {
        return false;
    };
    run_method
        .get("params")
        .and_then(Value::as_array)
        .is_some_and(|params| {
            params
                .iter()
                .any(|p| p.get("name").and_then(Value::as_str) == Some("keep"))
        })
}

pub fn core_template_name_is_valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.bytes().enumerate().all(|(idx, byte)| {
            if idx == 0 {
                byte.is_ascii_alphanumeric()
            } else {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
            }
        })
}

fn core_terminal_name_is_valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
}

pub fn resolve_core_max_managed_terminals() -> usize {
    env::var("HERDR_MCP_CORE_MAX_MANAGED_TERMINALS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|value| value.clamp(1, CORE_MAX_MANAGED_LIVE_TERMINALS_CAP))
        .unwrap_or(CORE_MAX_MANAGED_LIVE_TERMINALS_DEFAULT)
}

/// Validate `spawn.cwd` for `herdr-core` template spawns:
/// must be an existing canonical absolute directory inside `HERDR_MCP_WRITE_ROOTS`
/// when configured, or inside `$HOME` (`$USERPROFILE`) by default.
pub fn validate_core_spawn_cwd(raw_cwd: &str) -> Result<PathBuf, Value> {
    let method = "herdr_mcp.agent.task.dispatch";
    if raw_cwd.is_empty()
        || raw_cwd.len() > 1024
        || raw_cwd.contains('\0')
        || raw_cwd.chars().any(char::is_control)
    {
        return Err(explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            "spawn.cwd must be a valid non-empty path up to 1024 bytes without control characters",
            "not_delivered",
        ));
    }
    let path = Path::new(raw_cwd);
    if !path.is_absolute() {
        return Err(explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            "spawn.cwd for core:<template> must be an absolute path",
            "not_delivered",
        ));
    }
    let canonical = fs::canonicalize(path).map_err(|error| {
        explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            format!("spawn.cwd '{raw_cwd}' must resolve to an existing directory: {error}"),
            "not_delivered",
        )
    })?;
    if !canonical.is_dir() {
        return Err(explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            format!("spawn.cwd '{raw_cwd}' is not a directory"),
            "not_delivered",
        ));
    }

    let allowed_roots: Vec<PathBuf> = match env::var("HERDR_MCP_WRITE_ROOTS") {
        Ok(raw) if !raw.trim().is_empty() => {
            let mut roots = Vec::new();
            for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let canon_root = fs::canonicalize(Path::new(entry)).map_err(|_| {
                    explicit_core_error_json(
                        "invalid_write_roots",
                        Some("invalid_write_roots"),
                        method,
                        "HERDR_MCP_WRITE_ROOTS entries must resolve to existing directories",
                        "not_delivered",
                    )
                })?;
                if !canon_root.is_dir() {
                    return Err(explicit_core_error_json(
                        "invalid_write_roots",
                        Some("invalid_write_roots"),
                        method,
                        "HERDR_MCP_WRITE_ROOTS entries must resolve to existing directories",
                        "not_delivered",
                    ));
                }
                roots.push(canon_root);
            }
            if roots.is_empty() {
                return Err(explicit_core_error_json(
                    "invalid_write_roots",
                    Some("invalid_write_roots"),
                    method,
                    "HERDR_MCP_WRITE_ROOTS must contain at least one valid directory",
                    "not_delivered",
                ));
            }
            roots
        }
        Err(env::VarError::NotUnicode(_)) => {
            return Err(explicit_core_error_json(
                "invalid_write_roots",
                Some("invalid_write_roots"),
                method,
                "HERDR_MCP_WRITE_ROOTS must be valid UTF-8",
                "not_delivered",
            ));
        }
        _ => {
            let home_raw = env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .ok_or_else(|| {
                    explicit_core_error_json(
                        "root_not_whitelisted",
                        Some("root_not_whitelisted"),
                        method,
                        "cannot determine $HOME to validate spawn.cwd allowlist",
                        "not_delivered",
                    )
                })?;
            let canon_home = fs::canonicalize(PathBuf::from(home_raw)).map_err(|error| {
                explicit_core_error_json(
                    "root_not_whitelisted",
                    Some("root_not_whitelisted"),
                    method,
                    format!("cannot canonicalize $HOME for spawn.cwd allowlist: {error}"),
                    "not_delivered",
                )
            })?;
            vec![canon_home]
        }
    };

    if !allowed_roots
        .iter()
        .any(|root| crate::fs_security::path_within(root, &canonical))
    {
        return Err(explicit_core_error_json(
            "root_not_whitelisted",
            Some("root_not_whitelisted"),
            method,
            format!(
                "spawn.cwd '{}' is outside the allowed workspace roots (HERDR_MCP_WRITE_ROOTS or $HOME)",
                canonical.display()
            ),
            "not_delivered",
        ));
    }
    Ok(canonical)
}

/// Spawn a managed `herdr-core` terminal from an existing template with its
/// initial task message (#1108 slice 2). Shared by local `agent dispatch` and
/// remote/Edge `herdr_call` so both surfaces enforce the exact same guardrails.
pub fn herdr_core_spawn_template_terminal(
    selection: &RuntimeBackendSelection,
    input: &CoreTemplateSpawnInput,
) -> Value {
    let method = "herdr_mcp.agent.task.dispatch";
    if let Err(mut readonly_err) = crate::mutation::check_global("herdr_core_spawn") {
        if let Some(obj) = readonly_err.as_object_mut() {
            obj.insert("runtime".to_owned(), json!("herdr-core"));
            obj.insert("runtime_backend".to_owned(), json!("herdr-core"));
            obj.insert("terminal_ownership".to_owned(), json!("not_asserted"));
            obj.insert("delivery_state".to_owned(), json!("not_delivered"));
            obj.insert("fallback_allowed".to_owned(), json!(false));
        }
        return readonly_err;
    }
    if !core_template_name_is_valid(&input.template) {
        return explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            "core:<template> template name must match [a-zA-Z0-9][a-zA-Z0-9._-]{0,63}",
            "not_delivered",
        );
    }
    if input.task_text.trim().is_empty()
        || input.task_text.len() > HC_TERMINAL_SEND_MAX_BYTES
        || input.task_text.contains('\0')
    {
        return explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            format!(
                "dispatch text for core:<template> must be non-empty, NUL-free, and at most {HC_TERMINAL_SEND_MAX_BYTES} bytes"
            ),
            "not_delivered",
        );
    }
    if let Some(name) = input.name.as_deref()
        && !core_terminal_name_is_valid(name)
    {
        return explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            "spawn.name for core:<template> must match [a-z0-9_-]{1,32}",
            "not_delivered",
        );
    }
    let canonical_cwd = match validate_core_spawn_cwd(&input.cwd) {
        Ok(path) => path,
        Err(err) => return err,
    };
    let expected_target = match input.expected_core_target.as_ref() {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match hc_expected_unix_target(raw) {
            Some(parsed) => Some(parsed),
            None => {
                return explicit_core_error_json(
                    "invalid_params",
                    Some("invalid_params"),
                    method,
                    "expected_core_target must be unix:<pid>:<dev>:<ino>:<core_id>",
                    "not_delivered",
                );
            }
        },
        Some(_) => {
            return explicit_core_error_json(
                "invalid_params",
                Some("invalid_params"),
                method,
                "expected_core_target must be a string",
                "not_delivered",
            );
        }
    };

    let mut client = match resolve_explicit_core_client(selection, None, method) {
        Ok(client) => client,
        Err(err) => return err,
    };
    if let Some(parsed_target) = expected_target {
        client.pre_hello_expected_target = Some(parsed_target);
    }
    let max_managed = resolve_core_max_managed_terminals();
    let run_timeout = client
        .timeout
        .max(Duration::from_secs(HC_TEMPLATE_RUN_TIMEOUT_SECS));

    match client.with_negotiated_session_budget_with_phase(
        run_timeout,
        false,
        |hello, peer_pid, stream| {
            let mut c = client.clone();
            c.admitted_peer_pid = peer_pid;
            let target_ref = c.admitted_target_ref();
            for required_method in ["templates.list", "terminal.list", "terminal.run"] {
                hc_require_method(&hello, required_method)
                    .map_err(HcSessionFailure::pre_business)?;
            }

            // 0. If caller explicitly requested `keep` (OSC 7577), verify the
            // server advertises `terminal.run` keep capability via hello/schema
            // before touching templates or spawning; never silently drop it.
            if input.keep.is_some()
                && !probe_core_keep_capability(&hello, stream, &client.socket_path, client.timeout)
            {
                return Err(HcSessionFailure::pre_business(HerdrCoreError {
                    code: "runtime_capability_unsupported".to_owned(),
                    kind: Some("runtime_capability_unsupported".to_owned()),
                    message: "herdr-core server does not advertise terminal.run keep (OSC 7577) support".to_owned(),
                }));
            }

            // 1. Verify template exists and is usable via `templates.list`.
            let templates_raw = rpc_call_line(
                stream,
                &client.socket_path,
                "templates.list",
                json!({}),
                client.timeout,
            )
            .map_err(HcSessionFailure::pre_business)?;
            let matched_template = templates_raw
                .get("templates")
                .and_then(Value::as_array)
                .and_then(|items| {
                    items.iter().find(|item| {
                        item.get("name").and_then(Value::as_str) == Some(input.template.as_str())
                    })
                });
            match matched_template {
                None => {
                    return Err(HcSessionFailure::pre_business(HerdrCoreError {
                        code: "template_not_found".to_owned(),
                        kind: Some("template_not_found".to_owned()),
                        message: format!(
                            "herdr-core template '{}' was not found in templates.list",
                            input.template
                        ),
                    }));
                }
                Some(entry)
                    if entry
                        .get("error")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty()) =>
                {
                    let detail = entry["error"].as_str().unwrap_or("invalid template");
                    return Err(HcSessionFailure::pre_business(HerdrCoreError {
                        code: "invalid_template".to_owned(),
                        kind: Some("invalid_template".to_owned()),
                        message: format!(
                            "herdr-core template '{}' is unusable: {detail}",
                            input.template
                        ),
                    }));
                }
                Some(_) => {}
            }

            // 2. Enforce concurrent live managed terminal cap before spawning.
            let list_raw = rpc_call_line(
                stream,
                &client.socket_path,
                "terminal.list",
                json!({
                    "all": false,
                    "labels": { CORE_MANAGED_LABEL_KEY: CORE_MANAGED_LABEL_VALUE },
                }),
                client.timeout,
            )
            .map_err(HcSessionFailure::pre_business)?;
            let live_managed_count = list_raw
                .get("terminals")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| {
                            item.get("state").and_then(Value::as_str) == Some("live")
                                && item
                                    .pointer(&format!("/labels/{CORE_MANAGED_LABEL_KEY}"))
                                    .and_then(Value::as_str)
                                    == Some(CORE_MANAGED_LABEL_VALUE)
                        })
                        .count()
                })
                .unwrap_or(0);
            if live_managed_count >= max_managed {
                return Err(HcSessionFailure::pre_business(HerdrCoreError {
                    code: "core_managed_terminal_limit_exceeded".to_owned(),
                    kind: Some("core_managed_terminal_limit_exceeded".to_owned()),
                    message: format!(
                        "live herdr-mcp managed core terminals ({live_managed_count}) reached cap ({max_managed}); reclaim finished terminals before spawning another"
                    ),
                }));
            }

            // 3. Spawn template terminal with first task message; hard-lock
            // wait=false, no_parent=true, outlive_parent=true, no_notify=true;
            // never pass env/line/on.
            let mut run_params = serde_json::Map::new();
            run_params.insert("argv".to_owned(), json!([input.template, input.task_text]));
            run_params.insert(
                "cwd".to_owned(),
                json!(canonical_cwd.to_string_lossy().as_ref()),
            );
            run_params.insert(
                "labels".to_owned(),
                json!({
                    CORE_MANAGED_LABEL_KEY: CORE_MANAGED_LABEL_VALUE,
                    CORE_TASK_ID_LABEL_KEY: input.task_id,
                }),
            );
            run_params.insert("no_parent".to_owned(), json!(true));
            run_params.insert("outlive_parent".to_owned(), json!(true));
            run_params.insert("no_notify".to_owned(), json!(true));
            run_params.insert("wait".to_owned(), json!(false));
            if let Some(keep) = input.keep {
                run_params.insert("keep".to_owned(), json!(keep));
            }
            if let Some(name) = input.name.as_deref() {
                run_params.insert("name".to_owned(), json!(name));
            }

            let raw = rpc_call_line(
                stream,
                &client.socket_path,
                "terminal.run",
                Value::Object(run_params),
                run_timeout,
            )
            .map_err(|err| {
                // Pre-spawn rejections returned explicitly by herdr-core (e.g.
                // name_taken, invalid_params, invalid_template, not_found) are
                // provably not_delivered; transport/EOF/timeout after write is unknown.
                if matches!(
                    err.kind.as_deref(),
                    Some(
                        "invalid_params"
                            | "name_taken"
                            | "invalid_template"
                            | "not_found"
                            | "config"
                            | "spawn_failed"
                    )
                ) {
                    return HcSessionFailure::pre_business(err);
                }
                HcSessionFailure::business_transport(err)
            })?;

            let address = raw
                .get("address")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    HcSessionFailure::business_transport(HerdrCoreError {
                        code: "parse_error".to_owned(),
                        kind: None,
                        message: "herdr-core terminal.run response missing terminal address"
                            .to_owned(),
                    })
                })?;

            let first_message = raw.get("first_message").cloned().unwrap_or(Value::Null);
            let first_sent = first_message
                .get("sent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let core_info = json!({
                "core_id": hello.core_id,
                "core_name": hello.core_name,
                "version": hello.version,
                "protocol_generation": hello.generation,
                "target_ref": target_ref,
            });
            let keep_value = raw.get("keep").cloned().unwrap_or(Value::Null);
            if !first_sent {
                let reason = first_message
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("first_message_not_sent");
                let delivery_state = if reason.contains("timeout") || reason.contains("uncertain") {
                    "unknown"
                } else {
                    "not_delivered"
                };
                return Ok(json!({
                    "ok": false,
                    "code": "core_first_message_not_sent",
                    "message": format!(
                        "managed terminal '{address}' started from template '{}', but first_message was not sent ({reason}); do not blindly re-send",
                        input.template
                    ),
                    "runtime": "herdr-core",
                    "runtime_backend": "herdr-core",
                    "terminal_ownership": "herdr_mcp_managed",
                    "fallback_allowed": false,
                    "retryable": false,
                    "spawned": true,
                    "delivery_state": delivery_state,
                    "terminal": address,
                    "template": input.template,
                    "cwd": canonical_cwd.to_string_lossy(),
                    "keep": keep_value,
                    "first_message": first_message,
                    "terminal_snapshot": raw,
                    "core": core_info,
                }));
            }

            Ok(json!({
                "ok": true,
                "runtime": "herdr-core",
                "runtime_backend": "herdr-core",
                "terminal_ownership": "herdr_mcp_managed",
                "fallback_allowed": false,
                "spawned": true,
                "delivery_state": "delivered",
                "terminal": address,
                "name": raw.get("name").cloned().unwrap_or(Value::Null),
                "template": input.template,
                "cwd": canonical_cwd.to_string_lossy(),
                "keep": keep_value,
                "first_message": first_message,
                "terminal_snapshot": raw,
                "core": core_info,
            }))
        },
    ) {
        Ok(result) => result,
        Err(failure) => explicit_core_session_error(method, &failure),
    }
}

/// Reclaim a `herdr-core` terminal ONLY if it carries `herdr_mcp_managed=true`
/// (and matches `expected_task_id` when supplied). Unmanaged user terminals are
/// unconditionally refused before any `terminal.kill` / `terminal.rm` call.
pub fn herdr_core_reclaim_managed_terminal(
    selection: &RuntimeBackendSelection,
    terminal: &str,
    expected_task_id: Option<&str>,
    expected_core_target: Option<&Value>,
) -> Value {
    let method = "herdr_mcp.agent.task.reclaim";
    if let Err(mut readonly_err) = crate::mutation::check_global("herdr_core_reclaim") {
        if let Some(obj) = readonly_err.as_object_mut() {
            obj.insert("runtime".to_owned(), json!("herdr-core"));
            obj.insert("runtime_backend".to_owned(), json!("herdr-core"));
            obj.insert("terminal_ownership".to_owned(), json!("not_asserted"));
            obj.insert("delivery_state".to_owned(), json!("not_delivered"));
            obj.insert("fallback_allowed".to_owned(), json!(false));
        }
        return readonly_err;
    }
    if terminal.trim().is_empty()
        || terminal.len() > 128
        || terminal.chars().any(char::is_control)
        || terminal.contains(char::is_whitespace)
    {
        return explicit_core_error_json(
            "invalid_params",
            Some("invalid_params"),
            method,
            "terminal must be a non-empty herdr-core terminal address",
            "not_delivered",
        );
    }
    let expected_target = match expected_core_target {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match hc_expected_unix_target(raw) {
            Some(parsed) => Some(parsed),
            None => {
                return explicit_core_error_json(
                    "invalid_params",
                    Some("invalid_params"),
                    method,
                    "expected_core_target must be unix:<pid>:<dev>:<ino>:<core_id>",
                    "not_delivered",
                );
            }
        },
        Some(_) => {
            return explicit_core_error_json(
                "invalid_params",
                Some("invalid_params"),
                method,
                "expected_core_target must be a string",
                "not_delivered",
            );
        }
    };

    let mut client = match resolve_explicit_core_client(selection, None, method) {
        Ok(client) => client,
        Err(err) => return err,
    };
    if let Some(parsed_target) = expected_target {
        client.pre_hello_expected_target = Some(parsed_target);
    }
    let call_timeout = client.timeout;

    match client.with_negotiated_session_budget_with_phase(
        call_timeout,
        false,
        |hello, _peer_pid, stream| {
            for required_method in ["terminal.get", "terminal.kill", "terminal.rm"] {
                hc_require_method(&hello, required_method)
                    .map_err(HcSessionFailure::pre_business)?;
            }

            let info = rpc_call_line(
                stream,
                &client.socket_path,
                "terminal.get",
                json!({ "terminal": terminal }),
                call_timeout,
            )
            .map_err(HcSessionFailure::pre_business)?;

            let is_managed = info
                .pointer(&format!("/labels/{CORE_MANAGED_LABEL_KEY}"))
                .and_then(Value::as_str)
                == Some(CORE_MANAGED_LABEL_VALUE);
            if !is_managed {
                return Err(HcSessionFailure::pre_business(HerdrCoreError {
                    code: "terminal_not_managed".to_owned(),
                    kind: Some("terminal_not_managed".to_owned()),
                    message: format!(
                        "refusing to reclaim terminal '{terminal}': missing {CORE_MANAGED_LABEL_KEY}={CORE_MANAGED_LABEL_VALUE} label"
                    ),
                }));
            }
            if let Some(expected_tid) = expected_task_id {
                let observed_tid = info
                    .pointer(&format!("/labels/{CORE_TASK_ID_LABEL_KEY}"))
                    .and_then(Value::as_str);
                if observed_tid != Some(expected_tid) {
                    return Err(HcSessionFailure::pre_business(HerdrCoreError {
                        code: "terminal_task_mismatch".to_owned(),
                        kind: Some("terminal_task_mismatch".to_owned()),
                        message: format!(
                            "refusing to reclaim terminal '{terminal}': label {CORE_TASK_ID_LABEL_KEY} does not match task '{expected_tid}'"
                        ),
                    }));
                }
            }

            let was_live = info.get("state").and_then(Value::as_str) == Some("live");
            if was_live {
                rpc_call_line(
                    stream,
                    &client.socket_path,
                    "terminal.kill",
                    json!({ "terminal": terminal }),
                    call_timeout,
                )
                .map_err(HcSessionFailure::business_transport)?;
            }
            let removed = rpc_call_line(
                stream,
                &client.socket_path,
                "terminal.rm",
                json!({ "terminal": terminal }),
                call_timeout,
            )
            .is_ok();

            Ok(json!({
                "ok": true,
                "reclaimed": true,
                "killed": was_live,
                "removed": removed,
                "terminal": terminal,
                "runtime": "herdr-core",
                "runtime_backend": "herdr-core",
                "terminal_ownership": "herdr_mcp_managed",
                "fallback_allowed": false,
            }))
        },
    ) {
        Ok(result) => result,
        Err(failure) => explicit_core_session_error(method, &failure),
    }
}

pub fn inspect_herdr_core(selection: &RuntimeBackendSelection) -> Value {
    let Some(socket_path) = selection.herdr_core_socket.as_deref() else {
        return json!({
            "ok": false,
            "code": "herdr_core_socket_unconfigured",
            "message": "herdr-core backend selected without a resolved socket path",
            "runtime_backend": selection.summary_json(),
            "fallback_allowed": false,
            "context": "herdr_inspect",
        });
    };
    let client = HerdrCoreClient::new(socket_path);
    inspect_herdr_core_with_client(selection, &client)
}

pub fn inspect_herdr_core_with_client(
    selection: &RuntimeBackendSelection,
    client: &HerdrCoreClient,
) -> Value {
    match client.inspect_terminals_with_phase() {
        Ok(mut output) => {
            if let Some(obj) = output.as_object_mut() {
                obj.insert("runtime_backend".to_owned(), selection.summary_json());
                // Slice 3: global terminal counts are an observation projection.
                // This runtime does not own `hc` terminals, so neither the
                // counts nor `hello.methods` prove terminal ownership.
                obj.insert(
                    "terminal_ownership".to_owned(),
                    json!("not_asserted: global hc terminal counts are observations only"),
                );
            }
            output
        }
        Err(failure) => {
            let delivery_state = hc_delivery_state(&failure.error, failure.phase);
            let failure_phase = match failure.phase {
                HcFailurePhase::PreBusinessRpc => "herdr_core_handshake",
                HcFailurePhase::BusinessRpcTransport => "herdr_core_rpc",
            };
            json!({
                "ok": false,
                "code": failure.error.code,
                "kind": failure.error.kind,
                "message": failure.error.message,
                "runtime_backend": selection.summary_json(),
                "fallback_allowed": false,
                "retryable": false,
                "delivery_state": delivery_state,
                "context": "herdr_inspect",
                "failure_phase": failure_phase,
            })
        }
    }
}

/// Read-only process admission state observed from the local runtime's
/// `GET /health` endpoint (#768).
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct RuntimeProcessAdmissionObservation {
    pub admitted_backend: Option<String>,
    pub admitted_socket: Option<String>,
    pub health_reported_drift: bool,
    pub drift_message: Option<String>,
}

#[allow(dead_code)]
pub fn doctor_report_json(config: &Config) -> Value {
    doctor_report_json_with_admission(config, None)
}

pub fn doctor_report_json_with_admission(
    config: &Config,
    observation: Option<&RuntimeProcessAdmissionObservation>,
) -> Value {
    match resolve_backend_selection(config) {
        Ok(selection) => {
            let mut base = selection.summary_json();
            let configured_socket = selection
                .herdr_core_socket
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            let (admission_state, selection_scope, drift_message) = match observation {
                Some(obs) if obs.health_reported_drift => (
                    "drifted",
                    "observed via /health (503 invalid_runtime_backend); restart the runtime service to apply the configured backend",
                    obs.drift_message.clone().or_else(|| {
                        Some("running process reported runtime backend drift on /health".to_owned())
                    }),
                ),
                Some(obs) if obs.admitted_backend.is_some() => {
                    let backend_matches =
                        obs.admitted_backend.as_deref() == Some(selection.backend.as_str());
                    let socket_matches = selection.backend != RuntimeBackend::HerdrCore
                        || obs.admitted_socket == configured_socket;
                    if backend_matches && socket_matches {
                        (
                            "matched",
                            "observed via /health; running process admitted backend matches current configuration",
                            None,
                        )
                    } else {
                        (
                            "drifted",
                            "observed via /health; running process admitted backend differs from current configuration — restart the runtime service",
                            Some(format!(
                                "configured backend '{}' does not match running process admitted backend '{}'",
                                selection.backend.as_str(),
                                obs.admitted_backend.as_deref().unwrap_or("unknown"),
                            )),
                        )
                    }
                }
                _ => (
                    "not_observed",
                    "configured; a running runtime serves only the backend it admitted at startup and refuses drift with invalid_runtime_backend",
                    None,
                ),
            };
            if let Some(object) = base.as_object_mut() {
                object.insert("selection_scope".to_owned(), json!(selection_scope));
                object.insert("process_admission".to_owned(), json!(admission_state));
                if let Some(obs) = observation {
                    if let Some(admitted) = &obs.admitted_backend {
                        object.insert("admitted_backend".to_owned(), json!(admitted));
                    }
                    if let Some(socket) = &obs.admitted_socket {
                        object.insert("admitted_herdr_core_socket".to_owned(), json!(socket));
                    }
                }
                if let Some(message) = drift_message {
                    object.insert("drift_message".to_owned(), json!(message));
                }
            }
            if selection.backend == RuntimeBackend::HerdrCore
                && let Some(socket_path) = selection.herdr_core_socket.as_deref()
            {
                // Read-only diagnostic probe of the configured socket; the
                // client verifies the peer's effective uid before `hello`.
                let session = HerdrCoreClient::new(socket_path).status_summary();
                if let Some(obj) = base.as_object_mut() {
                    obj.insert("herdr_core_session".to_owned(), session);
                    obj.insert(
                        "herdr_core_session_scope".to_owned(),
                        json!("live probe of the configured socket, not process admission"),
                    );
                }
            }
            base
        }
        Err(error) => json!({
            "selected": "invalid",
            "source": "env",
            "fallback_allowed": false,
            "process_admission": "not_observed",
            "error": error,
        }),
    }
}

pub fn status_line(config: &Config) -> String {
    match resolve_backend_selection(config) {
        Ok(selection) => format!(
            "{} (source={}, fallback=disabled)",
            selection.backend.as_str(),
            selection.source
        ),
        Err(error) => format!("invalid ({error})"),
    }
}

#[cfg(unix)]
type HcSocketStream = std::os::unix::net::UnixStream;

#[cfg(not(unix))]
type HcSocketStream = std::io::Empty;

#[cfg(unix)]
fn connect_hc_socket(
    socket_path: &Path,
    timeout: Duration,
) -> Result<HcSocketStream, HerdrCoreError> {
    // `UnixStream::connect` has no timeout and can block while the listener's
    // backlog is full. Connect on a helper thread so every Core call keeps a
    // hard upper bound; on timeout nothing was written, so the caller reports
    // a pre-delivery failure. A late connect is dropped when the thread ends.
    let (connected_tx, connected_rx) = std::sync::mpsc::channel();
    let target = socket_path.to_path_buf();
    std::thread::Builder::new()
        .name("herdr-mcp-hc-connect".to_owned())
        .spawn(move || {
            let _ = connected_tx.send(std::os::unix::net::UnixStream::connect(&target));
        })
        .map_err(|error| map_hc_io_error(error, socket_path))?;
    let stream = match connected_rx.recv_timeout(timeout) {
        Ok(connected) => connected.map_err(|error| map_hc_io_error(error, socket_path))?,
        Err(_) => {
            return Err(map_hc_io_error(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out"),
                socket_path,
            ));
        }
    };
    // #768: the pinned path is not an identity. Verify the peer's OS
    // credential before the first `hello` byte can be written.
    verify_hc_peer_uid(&stream, socket_path)?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|error| map_hc_io_error(error, socket_path))?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|error| map_hc_io_error(error, socket_path))?;
    Ok(stream)
}

/// OS-verified peer identity for one `herdr-core` Unix socket connection (#768).
///
/// `connect_hc_socket` only ever opened the configured path, so any process able
/// to create or replace that pathname could answer `hello`, and the adapter has
/// no expected `core.id` to compare against (`hello.core_id` is an advertised
/// label, not a shared secret). The only credential the platform exposes to an
/// unprivileged client is the peer's effective UID recorded on the connected
/// socket, so require it to equal this process's effective UID and fail closed
/// before the handshake when it is missing or different.
///
/// This is a same-user isolation check, not authentication: a process already
/// running as this user can still impersonate `herdr-core`, and a long-term
/// `core_id` binding remains open (#768).
#[cfg(unix)]
fn verify_hc_peer_uid(stream: &HcSocketStream, socket_path: &Path) -> Result<(), HerdrCoreError> {
    let peer_uid = hc_peer_effective_uid(stream, socket_path)?;
    ensure_hc_peer_uid(peer_uid, hc_current_effective_uid(), socket_path)
}

/// The comparison seam for [`verify_hc_peer_uid`].
///
/// A different-UID peer needs a second account and root to create, so the
/// mismatch branch is exercised here directly instead of via a socket.
#[cfg(unix)]
fn ensure_hc_peer_uid(
    peer_uid: libc::uid_t,
    current_uid: libc::uid_t,
    socket_path: &Path,
) -> Result<(), HerdrCoreError> {
    if peer_uid == current_uid {
        return Ok(());
    }
    Err(HerdrCoreError {
        code: "herdr_core_peer_uid_mismatch".to_owned(),
        kind: Some("peer_uid_mismatch".to_owned()),
        message: format!(
            "herdr-core socket {} is served by effective uid {peer_uid}, not this process's effective uid {current_uid}; refusing to negotiate with an unverified peer",
            socket_path.display()
        ),
    })
}

#[cfg(unix)]
fn hc_current_effective_uid() -> libc::uid_t {
    // `geteuid` has no failure mode.
    unsafe { libc::geteuid() }
}

/// Read the peer's effective UID from the connected socket.
///
/// A missing or unsupported credential is a refusal, never an implicit pass.
#[cfg(unix)]
fn hc_peer_pid(stream: &HcSocketStream, socket_path: &Path) -> Result<i32, HerdrCoreError> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if rc == 0 && len as usize == std::mem::size_of::<libc::pid_t>() && pid > 0 {
            return Ok(pid);
        }
    }
    #[cfg(target_os = "linux")]
    {
        let mut credential = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credential.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc == 0 && hc_peer_credential_is_complete(len) {
            let pid = unsafe { credential.assume_init() }.pid;
            if pid > 0 {
                return Ok(pid);
            }
        }
    }
    Err(HerdrCoreError {
        code: "herdr_core_peer_pid_unverified".to_owned(),
        kind: Some("peer_pid_unverified".to_owned()),
        message: format!(
            "cannot verify connected Core peer PID at {}; refusing conditional target binding",
            socket_path.display()
        ),
    })
}

#[cfg(unix)]
fn hc_peer_effective_uid(
    stream: &HcSocketStream,
    socket_path: &Path,
) -> Result<libc::uid_t, HerdrCoreError> {
    use std::os::unix::io::AsRawFd;
    let fd = stream.as_raw_fd();

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if rc == 0 {
            return Ok(uid);
        }
        Err(hc_peer_uid_unverified(
            socket_path,
            &std::io::Error::last_os_error(),
        ))
    }

    #[cfg(target_os = "linux")]
    {
        let mut credential = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credential.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc == 0 {
            if !hc_peer_credential_is_complete(len) {
                // A truncated `SO_PEERCRED` reply must never be read as a uid.
                return Err(hc_peer_uid_unverified(
                    socket_path,
                    &std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "SO_PEERCRED returned {len} bytes, expected {}",
                            std::mem::size_of::<libc::ucred>()
                        ),
                    ),
                ));
            }
            // SAFETY: `getsockopt` succeeded and filled a complete `ucred`.
            return Ok(unsafe { credential.assume_init() }.uid);
        }
        Err(hc_peer_uid_unverified(
            socket_path,
            &std::io::Error::last_os_error(),
        ))
    }

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    Err(hc_peer_uid_unverified(
        socket_path,
        &std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no peer credential query on this platform",
        ),
    ))
}

/// A `SO_PEERCRED` reply shorter than `struct ucred` is not a credential.
#[cfg(target_os = "linux")]
fn hc_peer_credential_is_complete(len: libc::socklen_t) -> bool {
    usize::try_from(len).is_ok_and(|len| len == std::mem::size_of::<libc::ucred>())
}

#[cfg(unix)]
fn hc_peer_uid_unverified(socket_path: &Path, error: &std::io::Error) -> HerdrCoreError {
    HerdrCoreError {
        code: "herdr_core_peer_uid_unverified".to_owned(),
        kind: Some("peer_uid_unverified".to_owned()),
        message: format!(
            "cannot verify the peer effective uid of herdr-core socket {}: {error}; refusing to negotiate with an unverified peer",
            socket_path.display()
        ),
    }
}

#[cfg(not(unix))]
fn connect_hc_socket(
    socket_path: &Path,
    _timeout: Duration,
) -> Result<HcSocketStream, HerdrCoreError> {
    Err(HerdrCoreError {
        code: "herdr_core_windows_ipc_unverified".to_owned(),
        kind: None,
        message: format!(
            "herdr-core Windows local IPC transport and ACL model are not yet verified ({})",
            socket_path.display()
        ),
    })
}

fn rpc_call_line(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    method: &str,
    params: Value,
    call_timeout: Duration,
) -> Result<Value, HerdrCoreError> {
    let id = NEXT_HC_RPC_ID.fetch_add(1, Ordering::Relaxed);
    // One monotonic deadline for the whole request/reply exchange. Per-`read`
    // timeouts are derived from the remaining time, so a peer that drips bytes
    // cannot restart the budget on every read.
    let deadline = Instant::now() + call_timeout;
    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_vec(&request).map_err(|error| HerdrCoreError {
        code: "encode_error".to_owned(),
        kind: None,
        message: error.to_string(),
    })?;
    encoded.push(b'\n');
    hc_apply_write_budget(stream, socket_path, deadline)?;
    stream
        .write_all(&encoded)
        .map_err(|error| map_hc_io_error(error, socket_path))?;

    let line = read_hc_line(stream, socket_path, deadline, call_timeout)?;
    let envelope: Value = serde_json::from_slice(&line).map_err(|error| HerdrCoreError {
        code: "parse_error".to_owned(),
        kind: None,
        message: error.to_string(),
    })?;

    // Fail closed on a mismatched or missing id: a reordered/crossed reply must
    // never be reported as the result of this request.
    if envelope.get("id").and_then(Value::as_u64) != Some(id) {
        return Err(HerdrCoreError {
            code: "herdr_core_response_id_mismatch".to_owned(),
            kind: Some("response_id_mismatch".to_owned()),
            message: format!(
                "herdr-core reply for '{method}' carried id {:?}, expected {id}",
                envelope.get("id").cloned().unwrap_or(Value::Null)
            ),
        });
    }

    if let Some(error) = envelope.get("error") {
        let kind = error
            .get("data")
            .and_then(|d| d.get("kind"))
            .and_then(Value::as_str)
            .or_else(|| error.get("kind").and_then(Value::as_str))
            .map(str::to_owned);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("herdr-core RPC error")
            .to_owned();
        // `hc` reports every domain failure as code -32000 with a stable
        // `data.kind`; the kind (not the numeric code) decides the typed error so
        // `edit_failed`, `not_found`, `blocked`, ... stay distinguishable.
        let code = if kind.as_deref() == Some("unsupported_generation") {
            "unsupported_generation".to_owned()
        } else if let Some(ref k) = kind {
            format!("herdr_core_{k}")
        } else {
            "herdr_core_rpc_error".to_owned()
        };
        return Err(HerdrCoreError {
            code,
            kind,
            message,
        });
    }

    Ok(envelope.get("result").cloned().unwrap_or_else(|| json!({})))
}

/// Read one newline-delimited reply in chunks under a single total deadline.
///
/// Before every chunk the socket read timeout is re-armed with the remaining
/// budget, so the deadline is monotonic across the whole call rather than a
/// per-read idle timeout. Bytes after the terminating newline are discarded: this
/// client sends one request at a time and never subscribes to event streams, so a
/// peer has nothing else to say on the connection.
fn read_hc_line(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    deadline: Instant,
    call_timeout: Duration,
) -> Result<Vec<u8>, HerdrCoreError> {
    let mut output = Vec::with_capacity(1024);
    let mut chunk = [0_u8; HC_READ_CHUNK_BYTES];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(hc_deadline_exceeded(socket_path, call_timeout));
        }
        hc_set_stream_read_timeout(stream, remaining)
            .map_err(|error| map_hc_io_error(error, socket_path))?;
        let count = stream.read(&mut chunk).map_err(|error| {
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                hc_deadline_exceeded(socket_path, call_timeout)
            } else {
                HerdrCoreError {
                    code: "herdr_core_socket_error".to_owned(),
                    kind: None,
                    message: error.to_string(),
                }
            }
        })?;
        if count == 0 {
            return Err(HerdrCoreError {
                code: "unexpected_eof".to_owned(),
                kind: None,
                message: "herdr-core socket closed before newline-delimited JSON-RPC reply"
                    .to_owned(),
            });
        }
        match chunk[..count].iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                output.extend_from_slice(&chunk[..newline]);
                if output.len() > HC_MAX_LINE_BYTES {
                    return Err(hc_response_too_large());
                }
                return Ok(output);
            }
            None => output.extend_from_slice(&chunk[..count]),
        }
        if output.len() > HC_MAX_LINE_BYTES {
            return Err(hc_response_too_large());
        }
    }
}

fn hc_response_too_large() -> HerdrCoreError {
    HerdrCoreError {
        code: "response_too_large".to_owned(),
        kind: None,
        message: format!("herdr-core reply exceeded {HC_MAX_LINE_BYTES} bytes"),
    }
}

fn hc_deadline_exceeded(socket_path: &Path, call_timeout: Duration) -> HerdrCoreError {
    HerdrCoreError {
        code: "timeout".to_owned(),
        kind: Some("timeout".to_owned()),
        message: format!(
            "{}: no complete herdr-core reply within the {:.1}s call budget",
            socket_path.display(),
            call_timeout.as_secs_f64()
        ),
    }
}

#[cfg(unix)]
fn hc_set_stream_read_timeout(
    stream: &mut HcSocketStream,
    remaining: Duration,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))
}

#[cfg(not(unix))]
fn hc_set_stream_read_timeout(
    _stream: &mut HcSocketStream,
    _remaining: Duration,
) -> std::io::Result<()> {
    Ok(())
}

fn hc_apply_write_budget(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    deadline: Instant,
) -> Result<(), HerdrCoreError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(hc_deadline_exceeded(socket_path, Duration::ZERO));
    }
    #[cfg(unix)]
    stream
        .set_write_timeout(Some(remaining.max(Duration::from_millis(1))))
        .map_err(|error| map_hc_io_error(error, socket_path))?;
    #[cfg(not(unix))]
    let _ = (stream, socket_path);
    Ok(())
}

fn map_hc_io_error(error: std::io::Error, socket_path: &Path) -> HerdrCoreError {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            "herdr_core_unreachable"
        }
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "timeout",
        _ => "herdr_core_socket_error",
    };
    HerdrCoreError {
        code: code.to_owned(),
        kind: None,
        message: format!("{}: {error}", socket_path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admitted_cache_fixture(name: &str) -> (PathBuf, AdmittedBackendConfig) {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-admitted-cache-{name}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let config_file = root.join("config.json");
        let config = AdmittedBackendConfig::from_parts(
            config_file,
            crate::instance::InstanceId::default_instance(),
            EnvOverrides::default(),
        );
        (root, config)
    }

    fn write_config_aged(path: &Path, content: &str, age: Duration) {
        std::fs::write(path, content).unwrap();
        set_config_age(path, age);
    }

    fn set_config_age(path: &Path, age: Duration) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    const CORE_CONFIG: &str =
        r#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/isolated/core.sock"}}"#;

    /// A `tui` config padded to exactly `CORE_CONFIG`'s length.
    fn tui_config() -> String {
        format!(
            "{:<width$}",
            r#"{"runtime":{"backend":"tui"}}"#,
            width = CORE_CONFIG.len()
        )
    }

    fn tui_admission() -> RuntimeBackendSelection {
        resolve_backend_selection_with_env(None, false, &EnvOverrides::default()).unwrap()
    }

    /// #1038: a steady config is parsed once; a changed mtime or an atomic
    /// same-length replace is re-parsed, and the #936 drift refusal still fires.
    #[test]
    fn admitted_config_check_reparses_only_when_the_config_stamp_changes() {
        let tui_config = tui_config();
        assert_eq!(tui_config.len(), CORE_CONFIG.len());
        let (root, config) = admitted_cache_fixture("stamp");
        let path = root.join("config.json");
        let admitted = tui_admission();
        write_config_aged(&path, &tui_config, Duration::from_secs(120));

        for _ in 0..3 {
            assert_eq!(
                verify_admitted_backend_config(&admitted, &config).unwrap(),
                admitted
            );
        }
        assert_eq!(config.config_parse_count(), 1, "steady config re-parsed");
        let shared = config.clone();
        verify_admitted_backend_config(&admitted, &shared).unwrap();
        assert_eq!(shared.config_parse_count(), 1, "clones share one cache");

        // Same length, different (still old) mtime: re-parsed, drift refused.
        write_config_aged(&path, CORE_CONFIG, Duration::from_secs(90));
        let error = verify_admitted_backend_config(&admitted, &config).unwrap_err();
        assert!(
            error.contains("runtime backend selection changed"),
            "{error}"
        );
        assert_eq!(config.config_parse_count(), 2);
        verify_admitted_backend_config(&admitted, &config).unwrap_err();
        assert_eq!(config.config_parse_count(), 2, "drifted config re-parsed");

        // Atomic rename-replace with the same length and mtime: a new file
        // identity, so the replacement is parsed rather than served stale.
        let staged = root.join("config.json.next");
        write_config_aged(&staged, &tui_config, Duration::from_secs(90));
        let previous_modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(previous_modified)
            .unwrap();
        std::fs::rename(&staged, &path).unwrap();
        assert_eq!(
            verify_admitted_backend_config(&admitted, &config).unwrap(),
            admitted
        );
        assert_eq!(config.config_parse_count(), 3);
        verify_admitted_backend_config(&admitted, &config).unwrap();
        assert_eq!(config.config_parse_count(), 3);
        let _ = std::fs::remove_dir_all(root);
    }

    /// #1038: sources whose stamp cannot prove "unchanged" are read on every
    /// check — a just-written file, a failed parse, and an absent config.
    #[test]
    fn admitted_config_check_rereads_recent_invalid_and_absent_sources() {
        let (root, config) = admitted_cache_fixture("uncached");
        let path = root.join("config.json");
        let admitted = tui_admission();

        std::fs::write(&path, tui_config()).unwrap();
        verify_admitted_backend_config(&admitted, &config).unwrap();
        verify_admitted_backend_config(&admitted, &config).unwrap();
        assert_eq!(config.config_parse_count(), 2, "recent write was cached");

        write_config_aged(&path, "{not json", Duration::from_secs(120));
        assert!(
            verify_admitted_backend_config(&admitted, &config)
                .unwrap_err()
                .contains("invalid config")
        );
        verify_admitted_backend_config(&admitted, &config).unwrap_err();
        assert_eq!(config.config_parse_count(), 4, "a failed parse was cached");

        std::fs::remove_file(&path).unwrap();
        verify_admitted_backend_config(&admitted, &config).unwrap();
        verify_admitted_backend_config(&admitted, &config).unwrap();
        assert_eq!(config.config_parse_count(), 6, "absent config was cached");

        // A dangling symlink is not "absent": it still fails closed.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("missing-target.json"), &path).unwrap();
            verify_admitted_backend_config(&admitted, &config).unwrap_err();
            verify_admitted_backend_config(&admitted, &config).unwrap_err();
        }

        // A legacy TOML source is stamped and cached like the JSON one.
        let _ = std::fs::remove_file(&path);
        write_config_aged(
            &root.join("config.toml"),
            "# legacy config\n",
            Duration::from_secs(120),
        );
        let before = config.config_parse_count();
        verify_admitted_backend_config(&admitted, &config).unwrap();
        verify_admitted_backend_config(&admitted, &config).unwrap();
        assert_eq!(config.config_parse_count(), before + 1);
        set_config_age(&root.join("config.toml"), Duration::from_secs(60));
        verify_admitted_backend_config(&admitted, &config).unwrap();
        assert_eq!(config.config_parse_count(), before + 2);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_session_is_checked_only_when_socket_needs_it() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::process::Command;
        const CHILD: &str = "HERDR_TEST_SESSION_PRIORITY";
        if let Ok(case) = std::env::var(CHILD) {
            let mut config = Config::default();
            if case == "config-socket" {
                config.runtime_herdr_core_socket = Some("/isolated/config.sock".to_owned());
            }
            let from_process = resolve_process_backend_selection();
            let from_config = resolve_backend_selection(&config);
            for result in [from_process, from_config] {
                match case.as_str() {
                    "tui" => assert_eq!(result.unwrap().backend, RuntimeBackend::Tui),
                    "config-socket" => assert_eq!(
                        result.unwrap().herdr_core_socket.as_deref(),
                        Some(Path::new("/isolated/config.sock"))
                    ),
                    "env-socket" => assert_eq!(
                        result.unwrap().herdr_core_socket.as_deref(),
                        Some(Path::new("/isolated/env.sock"))
                    ),
                    "session-required" => assert!(
                        result
                            .unwrap_err()
                            .contains("HC_SESSION must be valid UTF-8")
                    ),
                    _ => panic!("unexpected child case"),
                }
            }
            return;
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-session-priority-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&root).unwrap();
        for case in ["tui", "config-socket", "env-socket", "session-required"] {
            let dir = root.join(case);
            let config_dir = dir.join("config");
            std::fs::create_dir_all(&config_dir).unwrap();
            if case == "config-socket" {
                std::fs::write(config_dir.join("config.json"), r#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/isolated/config.sock"}}"#).unwrap();
            }
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "runtime_adapter::tests::non_unicode_session_is_checked_only_when_socket_needs_it", "--nocapture"])
                .env_clear()
                .env("HOME", &dir)
                .env("TMPDIR", &dir)
                .env("HERDR_MCP_CONFIG_DIR", &config_dir)
                .env(CHILD, case)
                .env("HC_SESSION", OsString::from_vec(vec![0xff]));
            if case != "tui" {
                child.env(RUNTIME_BACKEND_ENV, "herdr-core");
            }
            if case == "config-socket" || case == "env-socket" {
                child.env("HC_SOCKET", "/isolated/env.sock");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "child for {case} failed: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "child did not execute targeted test"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_runtime_overrides_are_rejected_by_process_resolvers() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::process::Command;
        const CHILD: &str = "HERDR_TEST_NON_UNICODE_OVERRIDE";
        if let Ok(name) = std::env::var(CHILD) {
            let error = resolve_process_backend_selection().unwrap_err();
            assert!(error.contains(&name), "unexpected error: {error}");
            let error = resolve_backend_selection(&Config::default()).unwrap_err();
            assert!(error.contains(&name), "unexpected error: {error}");
            return;
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("herdr-invalid-env-{}-{unique}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for name in [RUNTIME_BACKEND_ENV, "HC_SESSION"] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "runtime_adapter::tests::non_unicode_runtime_overrides_are_rejected_by_process_resolvers", "--nocapture"])
                .env_clear()
                .env("HOME", &root)
                .env("TMPDIR", &root)
                .env("HERDR_MCP_CONFIG_DIR", root.join("config"))
                .env(CHILD, name)
                .env(name, OsString::from_vec(vec![0xff]));
            if name == "HC_SESSION" {
                child.env(RUNTIME_BACKEND_ENV, "herdr-core");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "child for {name} failed: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "child did not execute the targeted test"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn config_backed_selection_uses_real_files_and_fails_closed() {
        use std::fs;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("herdr-selection-{}-{unique}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join("config.json");
        let legacy = root.join("config.toml");
        let instance = crate::instance::InstanceId::parse("uat").unwrap();
        let env = EnvOverrides::default();
        let select = || resolve_backend_selection_from_path(&path, &instance, &env);
        assert_eq!(select().unwrap().backend, RuntimeBackend::Tui);
        fs::write(&legacy, "[runtime]\nport = 9000\n").unwrap();
        assert_eq!(select().unwrap().backend, RuntimeBackend::Tui);
        assert!(!path.exists(), "admission must not migrate legacy config");
        fs::write(
            &path,
            r#"{"runtime":{"backend":"herdr-core","herdr_core_socket":"/test/one.sock"}}"#,
        )
        .unwrap();
        let selected = select().unwrap();
        assert_eq!(selected.backend, RuntimeBackend::HerdrCore);
        assert_eq!(
            selected.herdr_core_socket.as_deref(),
            Some(Path::new("/test/one.sock"))
        );
        fs::write(&path, r#"{"runtime":{"backend":"auto"}}"#).unwrap();
        assert!(
            select().is_err(),
            "invalid modern config cannot fall back to legacy TUI"
        );
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(
            select().is_err(),
            "unreadable modern config cannot fall back to legacy TUI"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn public_core_policy_gaps_fail_closed_before_contact_and_tui_stays_admitted() {
        use std::os::unix::net::UnixListener;

        let socket = std::env::temp_dir().join(format!(
            "herdr-policy-admission-{}.sock",
            std::process::id()
        ));
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let core = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "test",
            herdr_core_socket: Some(socket.clone()),
        };
        let tui = RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        for tool in [
            "herdr_fs_read",
            "herdr_fs_write",
            "herdr_fs_edit",
            "herdr_exec",
        ] {
            let rejection = match public_tool_route_for_selection(tool, &core, None) {
                Err(rejection) => rejection,
                Ok(_) => panic!("{tool} was admitted on herdr-core"),
            };
            assert_eq!(rejection["ok"], false);
            assert_eq!(rejection["code"], "runtime_capability_unsupported");
            assert_eq!(rejection["operation"], tool);
            assert_eq!(
                rejection["required_capability"],
                "public_tool_policy_parity"
            );
            assert_eq!(rejection["delivery_state"], "not_delivered");
            assert_eq!(rejection["retryable"], false);
            assert_eq!(rejection["fallback_allowed"], false);
            assert!(matches!(
                public_tool_route_for_selection(tool, &tui, None),
                Ok(PublicToolRoute::Tui(_))
            ));
        }
        let prompt_rejection = match public_tool_route_for_selection("herdr_prompt", &core, None) {
            Err(rejection) => rejection,
            Ok(_) => panic!("herdr_prompt was admitted on herdr-core"),
        };
        assert_eq!(prompt_rejection["ok"], false);
        assert_eq!(prompt_rejection["code"], "runtime_capability_unsupported");
        assert_eq!(
            prompt_rejection["required_capability"],
            "prompt_task_tracking_and_identity"
        );
        assert_eq!(prompt_rejection["delivery_state"], "not_delivered");
        assert!(matches!(
            public_tool_route_for_selection("herdr_prompt", &tui, None),
            Ok(PublicToolRoute::Tui(_))
        ));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(listener);
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn explicit_backend_selection_never_falls_back_on_unknown_values() {
        assert_eq!(
            RuntimeBackend::parse_explicit("tui").unwrap(),
            RuntimeBackend::Tui
        );
        assert_eq!(
            RuntimeBackend::parse_explicit("herdr-core").unwrap(),
            RuntimeBackend::HerdrCore
        );
        assert!(RuntimeBackend::parse_explicit("auto").is_err());
        assert!(RuntimeBackend::parse_explicit("fallback").is_err());

        let bad_env = EnvOverrides {
            runtime_backend: Some("herdr-app".to_owned()),
            ..EnvOverrides::default()
        };
        let err = resolve_backend_selection_with_env(None, false, &bad_env).unwrap_err();
        assert!(err.contains("no fallback"));
    }

    #[test]
    fn socket_resolution_honors_config_then_env_then_xdg_session() {
        let env = EnvOverrides {
            runtime_backend: Some("herdr-core".to_owned()),
            hc_session: Some("uat768".into()),
            xdg_state_home: Some(PathBuf::from("/tmp/xdg-state-test")),
            ..EnvOverrides::default()
        };
        let resolved = resolve_backend_selection_with_env(None, false, &env).unwrap();
        assert_eq!(resolved.backend, RuntimeBackend::HerdrCore);
        assert_eq!(resolved.source, "env");
        assert_eq!(
            resolved.herdr_core_socket.unwrap(),
            PathBuf::from("/tmp/xdg-state-test/herdr-core/uat768/uat768.sock")
        );

        for rejected_session in ["../escape", ".", "..", "./escape", ""] {
            let traversal = EnvOverrides {
                runtime_backend: Some("herdr-core".to_owned()),
                hc_session: Some(rejected_session.into()),
                xdg_state_home: Some(PathBuf::from("/tmp/xdg-state-test")),
                ..EnvOverrides::default()
            };
            assert!(
                resolve_backend_selection_with_env(None, false, &traversal).is_err(),
                "HC_SESSION {rejected_session:?} must be rejected"
            );
        }
    }

    #[test]
    fn capability_negotiation_derives_dynamic_subset_and_fails_closed_for_missing_tools() {
        let methods: BTreeSet<String> = [
            "hello",
            "server.status",
            "terminal.list",
            "terminal.get",
            "terminal.read",
            "terminal.run",
            "terminal.kill",
            "terminal.send",
            "machine.exec",
            "file.read",
            "file.write",
            "file.edit",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let caps = RuntimeCapabilities::from_herdr_core_methods(&methods);
        assert!(caps.check_public_tool("herdr_skill").is_ok());
        assert!(caps.check_public_tool("herdr_inspect").is_ok());
        assert!(caps.check_public_tool("herdr_exec").is_ok());
        assert!(caps.check_public_tool("herdr_fs_read").is_ok());
        assert!(caps.check_public_tool("herdr_fs_edit").is_ok());
        assert!(caps.check_public_tool("herdr_prompt").is_ok());

        for unservable in [
            "herdr_fs_list",
            "herdr_fs_grep",
            "herdr_fs_image",
            "herdr_fs_patch",
            "herdr_git",
            "herdr_since",
        ] {
            let err = caps.check_public_tool(unservable).unwrap_err();
            assert_eq!(err["ok"], false);
            assert_eq!(err["code"], "runtime_capability_unsupported");
            assert_eq!(err["runtime_backend"], "herdr-core");
            assert_eq!(err["fallback_allowed"], false);
            assert_eq!(err["retryable"], false);
            assert_eq!(err["delivery_state"], "not_delivered");
        }
    }

    #[cfg(unix)]
    #[test]
    fn herdr_core_openrpc_handshake_exec_inspect_and_human_boundary_guard() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::thread;

        let sock = std::env::temp_dir().join(format!(
            "herdr-core-mock-{}-{}.sock",
            std::process::id(),
            NEXT_HC_RPC_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _sock_guard_sock = crate::test_env::TempUnixSocketGuard::file(&sock);
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let server = thread::spawn(move || {
            // Serve 4 sequential sessions: inspect, machine.exec, blocked terminal.send, prohibited method
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    let id = req["id"].clone();
                    match req["method"].as_str().unwrap() {
                        "hello" => {
                            assert_eq!(req["params"]["generation"], 1);
                            assert!(req["params"]["calls_you"].is_null());
                            assert_eq!(req["params"]["framed"], false);
                            writeln!(
                                stream,
                                "{}",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "generation": 1,
                                        "version": "0.1.14",
                                        "core": { "id": "core_test", "name": "test-host" },
                                        "framed": false,
                                        "methods": [
                                            "hello",
                                            "server.status",
                                            "terminal.list",
                                            "terminal.get",
                                            "terminal.read",
                                            "terminal.run",
                                            "terminal.kill",
                                            "terminal.send",
                                            "machine.exec"
                                        ],
                                        "features": ["osc7501"]
                                    }
                                })
                            )
                            .unwrap();
                        }
                        "server.status" => {
                            writeln!(
                                stream,
                                "{}",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": { "live": 2, "finished": 0, "version": "0.1.14" }
                                })
                            )
                            .unwrap();
                        }
                        "terminal.list" => {
                            writeln!(
                                stream,
                                "{}",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "terminals": [
                                            {
                                                "address": "t1",
                                                "state": "live",
                                                "cwd": "/tmp/work",
                                                "argv": ["claude"],
                                                "labels": {"role": "worker"},
                                                "reported": true,
                                                "status": {"state": "idle"},
                                                "turn": 2
                                            },
                                            {
                                                "address": "t2",
                                                "state": "live",
                                                "cwd": "/tmp/plain",
                                                "argv": ["sh"],
                                                "labels": {},
                                                "reported": false,
                                                "status": {"state": "ignored"},
                                                "turn": 0
                                            }
                                        ]
                                    }
                                })
                            )
                            .unwrap();
                        }
                        "machine.exec" => {
                            let stdout_b64 =
                                base64::engine::general_purpose::STANDARD.encode(b"hello-hc\n");
                            writeln!(
                                stream,
                                "{}",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "code": 0,
                                        "stdout": stdout_b64,
                                        "stderr": "",
                                        "timed_out": false,
                                        "truncated": false,
                                        "ms": 4
                                    }
                                })
                            )
                            .unwrap();
                        }
                        "terminal.send" => {
                            // Verify force is hard-locked false!
                            assert_eq!(req["params"]["force"], false);
                            writeln!(
                                stream,
                                "{}",
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": {
                                        "code": -32009,
                                        "message": "t1 is blocked (waiting)",
                                        "data": { "kind": "blocked" }
                                    }
                                })
                            )
                            .unwrap();
                        }
                        other => panic!("unexpected method {other}"),
                    }
                }
            }
        });

        let client = HerdrCoreClient::new(&sock);
        let inspected = client.inspect_terminals().unwrap();
        assert_eq!(inspected["ok"], true);
        assert_eq!(inspected["herdr_core"]["version"], "0.1.14");
        assert_eq!(
            inspected["herdr_core"]["capabilities_scope"],
            "advertised herdr-core methods, not public tool availability"
        );
        let blocked = inspected["herdr_core"]["public_tools_policy_blocked"]
            .as_array()
            .unwrap();
        for name in [
            "herdr_fs_read",
            "herdr_exec",
            "herdr_exec_kill",
            "herdr_prompt",
        ] {
            assert!(blocked.contains(&json!(name)), "missing {name}");
        }
        assert_eq!(inspected["terminals"], json!([]));
        assert_eq!(
            inspected["terminal_details"],
            "unavailable_without_ownership"
        );
        assert_eq!(
            inspected["herdr_core"]["terminal_counts_scope"],
            "global, not visibility-filtered"
        );

        let exec_res = client
            .machine_exec(
                &["printf".to_owned(), "hello-hc\n".to_owned()],
                None,
                Some(5),
            )
            .unwrap();
        assert_eq!(exec_res["ok"], true);
        assert_eq!(exec_res["stdout"], "hello-hc\n");

        let send_err = client
            .terminal_send("t1", "continue", Some("idle"), false, Some(5))
            .unwrap_err();
        assert_eq!(send_err.code, "human_boundary_blocked");

        let prohibited = client
            .call_allowed_method("machine.add", json!({"name": "vps"}))
            .unwrap_err();
        assert_eq!(prohibited.code, "herdr_core_method_prohibited");

        let force_blocked = client
            .call_allowed_method(
                "terminal.send",
                json!({"terminal": "t1", "text": "x", "force": true}),
            )
            .unwrap_err();
        assert_eq!(force_blocked.code, "human_boundary_prohibited");

        server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
    }

    /// #768: the Core socket peer's OS credential, verified before `hello`.
    #[cfg(unix)]
    mod hc_peer_identity {
        use super::*;
        use std::os::unix::net::UnixListener;

        static NEXT_PEER_SOCKET: AtomicU64 = AtomicU64::new(0);

        fn peer_socket_path(tag: &str) -> PathBuf {
            std::env::temp_dir().join(format!(
                "herdr-core-peer-{tag}-{}-{}.sock",
                std::process::id(),
                NEXT_PEER_SOCKET.fetch_add(1, Ordering::Relaxed)
            ))
        }

        /// A same-UID listener is admitted, and the UID comes from the connected
        /// socket rather than from the configured path.
        #[test]
        fn connects_to_a_same_uid_peer_with_the_uid_reported_by_the_socket() {
            let socket = peer_socket_path("same-uid");
            let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
            let _listener = UnixListener::bind(&socket).unwrap();
            let stream = connect_hc_socket(&socket, Duration::from_millis(200)).unwrap();
            assert_eq!(
                hc_peer_effective_uid(&stream, &socket).unwrap(),
                hc_current_effective_uid()
            );
            assert_eq!(
                hc_peer_pid(&stream, &socket).unwrap(),
                std::process::id() as i32
            );
            std::fs::remove_file(&socket).ok();
        }

        #[test]
        fn advisory_target_changes_when_socket_listener_is_replaced() {
            let socket = peer_socket_path("target-rebind");
            let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
            let first_listener = UnixListener::bind(&socket).unwrap();
            let mut client = HerdrCoreClient::new(&socket);
            client.admitted_peer_pid = Some(std::process::id() as i32);
            let original = client.advisory_target_ref(Some("same-core")).unwrap();
            assert_eq!(
                original,
                client.advisory_target_ref(Some("same-core")).unwrap()
            );

            std::fs::remove_file(&socket).unwrap();
            let second_listener = UnixListener::bind(&socket).unwrap();
            let replacement = client.advisory_target_ref(Some("same-core")).unwrap();
            assert_ne!(original, replacement);

            drop(second_listener);
            drop(first_listener);
            std::fs::remove_file(&socket).ok();
        }

        /// A truncated `SO_PEERCRED` reply is not a credential at all, so it is
        /// refused before any uid (including 0) is read out of it.
        #[cfg(target_os = "linux")]
        #[test]
        fn refuses_a_truncated_linux_peer_credential() {
            let full = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
            assert!(hc_peer_credential_is_complete(full));
            assert!(!hc_peer_credential_is_complete(full - 1));
            assert!(!hc_peer_credential_is_complete(0));
        }

        /// A peer running as another effective UID is refused with a stable code
        /// instead of being negotiated with. The comparison is injected because
        /// binding a socket as a second account needs root; the credential read
        /// itself is covered by the test above.
        #[test]
        fn refuses_a_peer_with_another_effective_uid() {
            let socket = PathBuf::from("/tmp/herdr-core-peer-foreign.sock");
            let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
            let error = ensure_hc_peer_uid(
                hc_current_effective_uid() + 1,
                hc_current_effective_uid(),
                &socket,
            )
            .unwrap_err();
            assert_eq!(error.code, "herdr_core_peer_uid_mismatch");
            assert_eq!(error.kind.as_deref(), Some("peer_uid_mismatch"));
            assert!(error.message.contains(&socket.display().to_string()));
        }
    }

    /// Typed `herdr-core` file/terminal primitives (#925) against a real Unix
    /// OpenRPC socket fake: the adapter must speak the `hc 0.1.20` wire schema and
    /// every guard must refuse before the socket is contacted.
    #[cfg(unix)]
    mod hc_primitives {
        use super::*;
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex};
        use std::thread;

        static NEXT_MOCK: AtomicU64 = AtomicU64::new(0);

        type HcRecorder = Arc<Mutex<Vec<(String, Value)>>>;

        fn recorder() -> HcRecorder {
            Arc::new(Mutex::new(Vec::new()))
        }

        fn recorded(recorder: &HcRecorder, method: &str) -> Vec<Value> {
            recorder
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == method)
                .map(|(_, params)| params.clone())
                .collect()
        }

        /// A socket path that was never bound: any call that reaches it fails with
        /// `herdr_core_unreachable`, which is how these tests prove a guard ran first.
        fn absent_socket_path(tag: &str) -> PathBuf {
            std::env::temp_dir().join(format!(
                "herdr-core-absent-{tag}-{}-{}.sock",
                std::process::id(),
                NEXT_MOCK.fetch_add(1, Ordering::Relaxed)
            ))
        }

        #[derive(Debug, Clone, Copy, Default)]
        struct MockHcOptions {
            /// Advertise `framed: true` in `hello` (adapter must fail closed).
            framed: bool,
            /// Answer with `request_id + offset` to exercise id verification.
            reply_id_offset: u64,
            /// Verify compatibility with a Core that does not advertise its id.
            omit_core_id: bool,
            /// Simulate a malformed but syntactically valid hello result.
            omit_hello_methods: bool,
        }

        struct MockHcServer {
            socket_path: PathBuf,
            handle: thread::JoinHandle<()>,
            _socket_guard: crate::test_env::TempUnixSocketGuard,
        }

        impl MockHcServer {
            fn start(
                tag: &str,
                sessions: usize,
                methods: &[&str],
                recorder: HcRecorder,
                reply: impl Fn(&str, &Value) -> Result<Value, Value> + Send + 'static,
            ) -> Self {
                Self::start_with(
                    MockHcOptions::default(),
                    tag,
                    sessions,
                    methods,
                    recorder,
                    reply,
                )
            }

            fn start_with(
                options: MockHcOptions,
                tag: &str,
                sessions: usize,
                methods: &[&str],
                recorder: HcRecorder,
                reply: impl Fn(&str, &Value) -> Result<Value, Value> + Send + 'static,
            ) -> Self {
                let socket_path = std::env::temp_dir().join(format!(
                    "herdr-core-mock-{tag}-{}-{}.sock",
                    std::process::id(),
                    NEXT_MOCK.fetch_add(1, Ordering::Relaxed)
                ));
                let _ = std::fs::remove_file(&socket_path);
                let listener = UnixListener::bind(&socket_path).unwrap();
                let methods: Vec<String> =
                    methods.iter().map(|method| (*method).to_owned()).collect();
                let handle = thread::spawn(move || {
                    for _ in 0..sessions {
                        let (mut stream, _) = listener.accept().unwrap();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap() == 0 {
                                break;
                            }
                            let request: Value = serde_json::from_str(&line).unwrap();
                            let id = request["id"].as_u64().unwrap() + options.reply_id_offset;
                            let request_id = request["id"].clone();
                            let method = request["method"].as_str().unwrap().to_owned();
                            let params = request["params"].clone();
                            let envelope = if method == "hello" {
                                assert_eq!(params["generation"], HERDR_CORE_PROTOCOL_GENERATION);
                                assert_eq!(params["framed"], false);
                                let mut result = json!({
                                    "generation": HERDR_CORE_PROTOCOL_GENERATION,
                                    "version": "0.1.20",
                                    "core": { "id": "core_mock", "name": "mock-host" },
                                    "framed": options.framed,
                                    "methods": methods,
                                    "features": []
                                });
                                if options.omit_core_id {
                                    result["core"].as_object_mut().unwrap().remove("id");
                                }
                                if options.omit_hello_methods {
                                    result.as_object_mut().unwrap().remove("methods");
                                }
                                json!({ "jsonrpc": "2.0", "id": id, "result": result })
                            } else {
                                assert_eq!(
                                    request_id.as_u64().unwrap() + options.reply_id_offset,
                                    id
                                );
                                recorder
                                    .lock()
                                    .unwrap()
                                    .push((method.clone(), params.clone()));
                                match reply(&method, &params) {
                                    Ok(result) => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": result
                                    }),
                                    Err(error) => json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "error": error
                                    }),
                                }
                            };
                            // A client that abandoned the call (deadline) closes the
                            // connection; stop serving instead of panicking.
                            if writeln!(stream, "{envelope}").is_err() {
                                break;
                            }
                        }
                    }
                });
                Self {
                    _socket_guard: crate::test_env::TempUnixSocketGuard::file(&socket_path),
                    socket_path,
                    handle,
                }
            }

            fn socket_path(&self) -> &Path {
                &self.socket_path
            }

            fn client(&self) -> HerdrCoreClient {
                HerdrCoreClient::new(&self.socket_path)
            }

            fn finish(self) {
                self.handle.join().unwrap();
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }

        /// The absolute target that the resolvers produce for a caller's
        /// `cwd` + relative `path`, used by the wire-level tests below.
        fn target(cwd: &str, path: &str) -> PathBuf {
            super::herdr_core_absolute_file_target(path, Some(Path::new(cwd))).unwrap()
        }

        #[test]
        fn methods_distinguish_forwardable_from_advertised() {
            let server = MockHcServer::start(
                "methods-policy",
                2,
                &["hello", "server.status", "file.read"],
                recorder(),
                |_, _| panic!("inventory must not call a backend method"),
            );
            let mut client = server.client();
            client.admit_public_tool("herdr_methods").unwrap();
            let result = super::herdr_core_methods(&client, "");
            assert_eq!(result["herdr_core"]["core_id"], "core_mock");
            assert_eq!(result["herdr_core"]["core_name"], "mock-host");
            assert_eq!(result["herdr_core"]["protocol_generation"], 1);
            assert!(
                result["herdr_core"]["identity_scope"]
                    .as_str()
                    .unwrap()
                    .contains("not an authenticated")
            );
            let methods = result["methods"].as_array().unwrap();
            for (name, expected) in [("server.status", true), ("file.read", false)] {
                let entry = methods.iter().find(|item| item["method"] == name).unwrap();
                assert_eq!(entry["forwardable"], expected, "{name}");
            }
            server.finish();
        }

        #[test]
        fn public_core_route_preserves_stable_identity_on_read_only_calls() {
            let seen = recorder();
            let server = MockHcServer::start(
                "identity-stable",
                4,
                &["hello", "server.status"],
                seen.clone(),
                |method, _| {
                    assert_eq!(method, "server.status");
                    Ok(json!({ "live": 1, "finished": 0 }))
                },
            );
            let mut client = server.client();
            client.admit_public_tool("herdr_methods").unwrap();
            assert_eq!(super::herdr_core_methods(&client, "")["ok"], true);
            let status = super::herdr_core_call(&client, "server.status", json!({}));
            assert_eq!(status["ok"], true);
            assert_eq!(status["result"]["live"], 1);
            let selection = RuntimeBackendSelection {
                backend: RuntimeBackend::HerdrCore,
                source: "test",
                herdr_core_socket: Some(server.socket_path.clone()),
            };
            let inspect = super::inspect_herdr_core_with_client(&selection, &client);
            assert_eq!(inspect["ok"], true);
            assert_eq!(inspect["herdr_core"]["core_id"], "core_mock");
            assert_eq!(recorded(&seen, "server.status").len(), 2);
            server.finish();
        }

        #[cfg(unix)]
        #[test]
        fn public_core_route_refuses_changed_peer_pid_before_status_rpc() {
            let seen = recorder();
            let server = MockHcServer::start(
                "peer-pid-drift",
                2,
                &["hello", "server.status"],
                seen.clone(),
                |_, _| panic!("wrong peer PID must not receive a status request"),
            );
            let mut client = server.client();
            client.admit_public_tool("herdr_methods").unwrap();
            assert!(client.admitted_peer_pid.is_some());
            client.admitted_peer_pid = Some(-1);
            let refused = super::herdr_core_call(&client, "server.status", json!({}));
            assert_eq!(refused["code"], "herdr_core_target_changed");
            assert_eq!(refused["delivery_state"], "not_delivered");
            assert_eq!(refused["fallback_allowed"], false);
            assert_eq!(refused["retryable"], false);
            assert!(recorded(&seen, "server.status").is_empty());
            server.finish();
        }

        #[test]
        fn public_core_route_rejects_hello_identity_drift_before_forwarding() {
            for changed_field in ["protocol_generation", "version", "core_id"] {
                let seen = recorder();
                let server = MockHcServer::start(
                    changed_field,
                    4,
                    &["hello", "server.status"],
                    seen.clone(),
                    |_, _| panic!("identity drift must refuse before forwarding"),
                );
                let mut client = server.client();
                client.admit_public_tool("herdr_methods").unwrap();
                let admitted = client.admitted_hello.as_mut().unwrap();
                match changed_field {
                    "protocol_generation" => admitted.generation += 1,
                    "version" => admitted.version.push_str("-previous"),
                    "core_id" => admitted.core_id = Some("previous_core".to_owned()),
                    _ => unreachable!(),
                }

                let result = super::herdr_core_call(&client, "server.status", json!({}));
                assert_eq!(
                    result["code"], "herdr_core_identity_changed",
                    "{changed_field}"
                );
                assert_eq!(result["delivery_state"], "not_delivered", "{changed_field}");
                assert_eq!(result["retryable"], false);
                assert_eq!(result["fallback_allowed"], false);

                let methods = super::herdr_core_methods(&client, "");
                assert_eq!(
                    methods["code"], "herdr_core_identity_changed",
                    "{changed_field}"
                );
                assert_eq!(methods["delivery_state"], "not_delivered");
                let selection = RuntimeBackendSelection {
                    backend: RuntimeBackend::HerdrCore,
                    source: "test",
                    herdr_core_socket: Some(server.socket_path.clone()),
                };
                let inspect = super::inspect_herdr_core_with_client(&selection, &client);
                assert_eq!(
                    inspect["code"], "herdr_core_identity_changed",
                    "{changed_field}"
                );
                assert_eq!(inspect["fallback_allowed"], false);
                assert_eq!(inspect["delivery_state"], "not_delivered");
                assert_eq!(inspect["retryable"], false);
                assert!(recorded(&seen, "server.status").is_empty());
                server.finish();
            }
        }

        #[test]
        fn public_core_admission_refuses_missing_or_invalid_handshake() {
            let mut unreachable = HerdrCoreClient::new(absent_socket_path("identity-admission"));
            let missing = unreachable.admit_public_tool("herdr_methods").unwrap_err();
            assert_eq!(missing["code"], "herdr_core_unreachable");
            assert_eq!(missing["delivery_state"], "not_delivered");
            assert_eq!(missing["fallback_allowed"], false);

            let anonymous = MockHcServer::start_with(
                MockHcOptions {
                    omit_core_id: true,
                    ..MockHcOptions::default()
                },
                "no-core-id",
                1,
                &["hello", "server.status"],
                recorder(),
                |_, _| panic!("admission must only negotiate hello"),
            );
            let mut compatible = anonymous.client();
            compatible.admit_public_tool("herdr_methods").unwrap();
            assert!(
                compatible
                    .admitted_hello
                    .as_ref()
                    .unwrap()
                    .core_id
                    .is_none()
            );
            anonymous.finish();

            let seen = recorder();
            let invalid = MockHcServer::start_with(
                MockHcOptions {
                    omit_hello_methods: true,
                    ..MockHcOptions::default()
                },
                "bad-hello",
                1,
                &["hello", "server.status"],
                seen.clone(),
                |_, _| panic!("an invalid handshake must not forward"),
            );
            let mut client = invalid.client();
            let error = client.admit_public_tool("herdr_methods").unwrap_err();
            assert_eq!(error["code"], "parse_error");
            assert_eq!(error["delivery_state"], "not_delivered");
            assert_eq!(error["fallback_allowed"], false);
            assert!(recorded(&seen, "server.status").is_empty());
            invalid.finish();
        }

        #[test]
        fn file_write_encodes_base64_and_file_read_maps_line_window() {
            let seen = recorder();
            // `/tmp` is `/private/tmp` on macOS, so the expectation is produced
            // by the same resolver the route uses rather than hardcoded.
            let expected = target("/tmp/work", "notes/demo.txt");
            let expected_str = expected.to_str().unwrap().to_owned();
            let wire = expected_str.clone();
            let server = MockHcServer::start(
                "file-io",
                2,
                &["hello", "file.read", "file.write"],
                seen.clone(),
                move |method, params| match method {
                    "file.write" => {
                        let encoded = params["data"].as_str().unwrap();
                        let decoded = base64::engine::general_purpose::STANDARD
                            .decode(encoded)
                            .unwrap();
                        assert_eq!(decoded, b"hello from herdr-core\n");
                        // The wire carries the resolved absolute target and no
                        // `cwd`, so `hc`'s own cwd cannot change the file (#936).
                        assert_eq!(params["path"], wire);
                        assert!(params.get("cwd").is_none(), "{params}");
                        Ok(json!({"path": params["path"], "bytes": 23}))
                    }
                    "file.read" => {
                        assert_eq!(params["path"], wire);
                        assert!(params.get("cwd").is_none(), "{params}");
                        assert_eq!(params["offset"], 2);
                        assert_eq!(params["limit"], 3);
                        Ok(json!({
                            "text": "line two\nline three\n",
                            "first": 2,
                            "last": 3,
                            "lines": 9
                        }))
                    }
                    other => panic!("unexpected method {other}"),
                },
            );
            let client = server.client();

            let written = client
                .file_write(&expected, b"hello from herdr-core\n")
                .unwrap();
            assert_eq!(written["ok"], true);
            assert_eq!(written["runtime_backend"], "herdr-core");
            assert_eq!(written["path"], expected_str);
            assert!(expected.is_absolute(), "{}", expected.display());
            assert_eq!(written["bytes"], 23);

            let read = client.file_read(&expected, Some(2), Some(3)).unwrap();
            assert_eq!(read["ok"], true);
            assert_eq!(read["runtime_backend"], "herdr-core");
            assert_eq!(read["text"], "line two\nline three\n");
            assert_eq!(read["first"], 2);
            assert_eq!(read["last"], 3);
            assert_eq!(read["lines"], 9);

            // The wire payload really was base64, not raw text.
            let write_params = recorded(&seen, "file.write");
            assert_eq!(write_params.len(), 1);
            let sent = write_params[0]["data"].as_str().unwrap();
            assert_eq!(sent, "aGVsbG8gZnJvbSBoZXJkci1jb3JlCg==");
            server.finish();
        }

        #[test]
        fn secret_like_paths_are_refused_before_the_socket_is_contacted() {
            let client = HerdrCoreClient::new(absent_socket_path("secret"));
            for path in [
                ".env",
                ".env.production",
                "config/id_rsa",
                "certs/server.pem",
                "state/api-token.json",
            ] {
                let target = super::herdr_core_absolute_file_target(
                    path,
                    Some(Path::new("/tmp/herdr-core-secret-probe")),
                )
                .unwrap();
                let read = client.file_read(&target, None, None).unwrap_err();
                assert_eq!(read.code, "secret_path_denied", "file.read {path}");
                assert_eq!(read.kind.as_deref(), Some("secret_path_denied"));

                let write = client.file_write(&target, b"x").unwrap_err();
                assert_eq!(write.code, "secret_path_denied", "file.write {path}");

                let edit = client
                    .file_edit(&target, &[("a".to_owned(), "b".to_owned())])
                    .unwrap_err();
                assert_eq!(edit.code, "secret_path_denied", "file.edit {path}");
            }
            // Control: a non-secret path on the same absent socket is reachable and
            // fails at the transport, proving the refusals above were pre-socket.
            let reachable = client
                .file_read(
                    Path::new("/tmp/herdr-core-probe/notes/readme.md"),
                    None,
                    None,
                )
                .unwrap_err();
            assert_eq!(reachable.code, "herdr_core_unreachable");
        }

        #[test]
        fn relative_paths_and_directories_are_refused_before_any_file_access() {
            // #936: a relative `path`/`cwd` resolves against the herdr-core
            // process cwd, which is not this process's cwd, so neither the
            // secret-path guard nor the root lease could name the executed file.
            let client = HerdrCoreClient::new(absent_socket_path("ambiguous"));

            let no_cwd =
                super::herdr_core_absolute_file_target("notes/demo.txt", None).unwrap_err();
            assert_eq!(no_cwd.code, "herdr_core_path_ambiguous");
            assert_eq!(no_cwd.kind.as_deref(), Some("herdr_core_path_ambiguous"));

            let relative_cwd =
                super::herdr_core_absolute_directory("crates/herdr-mcp").unwrap_err();
            assert_eq!(relative_cwd.code, "herdr_core_path_ambiguous");

            // The primitives themselves refuse a relative target rather than
            // sending it to `hc`.
            for target in [Path::new("notes/demo.txt"), Path::new(".")] {
                assert_eq!(
                    client.file_read(target, None, None).unwrap_err().code,
                    "herdr_core_path_ambiguous",
                    "{}",
                    target.display()
                );
                assert_eq!(
                    client.file_write(target, b"x").unwrap_err().code,
                    "herdr_core_path_ambiguous"
                );
                assert_eq!(
                    client
                        .file_edit(target, &[("a".to_owned(), "b".to_owned())])
                        .unwrap_err()
                        .code,
                    "herdr_core_path_ambiguous"
                );
            }

            // An absolute directory still resolves normally (control).
            let resolved = super::herdr_core_absolute_directory("/tmp/work").unwrap();
            assert!(resolved.is_absolute(), "{}", resolved.display());
            assert!(resolved.ends_with("work"), "{}", resolved.display());
        }

        #[test]
        fn file_write_refuses_payloads_above_the_eight_mebibyte_bound() {
            let client = HerdrCoreClient::new(absent_socket_path("too-large"));
            let target = Path::new("/tmp/herdr-core-big/notes/big.txt");
            let oversized = vec![b'a'; HC_FILE_MAX_BYTES + 1];
            let refused = client.file_write(target, &oversized).unwrap_err();
            assert_eq!(refused.code, "file_too_large");
            assert_eq!(refused.kind.as_deref(), Some("file_too_large"));
            assert!(refused.message.contains("8388608"));

            // Exactly 8 MiB is admitted by the bound and then stops at the absent
            // socket, so the check is an exclusive ceiling rather than a guess.
            let at_bound = client
                .file_write(target, &vec![b'a'; HC_FILE_MAX_BYTES])
                .unwrap_err();
            assert_eq!(at_bound.code, "herdr_core_unreachable");
        }

        #[test]
        fn readonly_mode_refuses_mutations_before_contacting_the_socket() {
            // `HERDR_MCP_READONLY` is process-global and Rust tests share one
            // process, so the probe runs in a child of this same test binary where
            // the environment cannot leak into sibling tests.
            let executable = std::env::current_exe().unwrap();
            let output = std::process::Command::new(executable)
                .args(["readonly_child_probe", "--ignored", "--nocapture"])
                .env("HERDR_MCP_READONLY", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "readonly child probe failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        #[test]
        #[ignore = "child probe launched by readonly_mode_refuses_mutations_before_contacting_the_socket"]
        fn readonly_child_probe() {
            assert_eq!(std::env::var("HERDR_MCP_READONLY").as_deref(), Ok("1"));
            let client = HerdrCoreClient::new(absent_socket_path("readonly-child"));

            assert_eq!(
                client
                    .file_write(Path::new("/tmp/work/notes/demo.txt"), b"x")
                    .unwrap_err()
                    .code,
                "readonly_mode"
            );
            assert_eq!(
                client
                    .file_edit(
                        Path::new("/tmp/work/notes/demo.txt"),
                        &[("a".to_owned(), "b".to_owned())]
                    )
                    .unwrap_err()
                    .code,
                "readonly_mode"
            );
            assert_eq!(
                client
                    .terminal_run(None, Some("true"), None, None, None)
                    .unwrap_err()
                    .code,
                "readonly_mode"
            );
            assert_eq!(
                client.terminal_kill("t9").unwrap_err().code,
                "readonly_mode"
            );
            // P2-5: the guard lives in the shared `machine.exec` primitive, so
            // the `argv` and shell entrypoints refuse on their own.
            assert_eq!(
                client
                    .machine_exec(&["true".to_owned()], None, Some(1))
                    .unwrap_err()
                    .code,
                "readonly_mode"
            );
            assert_eq!(
                client
                    .machine_exec_line("true", None, Some(1))
                    .unwrap_err()
                    .code,
                "readonly_mode"
            );
            // Reads and waits stay available in readonly mode: they only fail at the
            // transport, never with `readonly_mode`.
            assert_eq!(
                client
                    .file_read(Path::new("/tmp/work/notes/demo.txt"), None, None)
                    .unwrap_err()
                    .code,
                "herdr_core_unreachable"
            );
            assert_eq!(
                client
                    .terminal_wait(Some("t9"), None, Some(5.0))
                    .unwrap_err()
                    .code,
                "herdr_core_unreachable"
            );
        }

        #[test]
        fn file_edit_sends_exact_once_edits_and_maps_edit_failed() {
            let seen = recorder();
            let expected = target("/tmp/work", "src/lib.rs");
            let expected_str = expected.to_str().unwrap().to_owned();
            let expected_wire = expected_str.clone();
            let call = Arc::new(AtomicU64::new(0));
            let server = MockHcServer::start(
                "file-edit",
                2,
                &["hello", "file.edit"],
                seen.clone(),
                move |method, params| {
                    assert_eq!(method, "file.edit");
                    assert_eq!(params["path"], expected_wire);
                    assert!(params.get("cwd").is_none(), "{params}");
                    assert_eq!(
                        params["edits"],
                        json!([
                            {"old": "fn a() {}", "new": "fn a() { 1 }"},
                            {"old": "fn b() {}", "new": "fn b() { 2 }"}
                        ])
                    );
                    if call.fetch_add(1, Ordering::SeqCst) == 0 {
                        Ok(json!({"path": params["path"], "bytes": 42}))
                    } else {
                        Err(json!({
                            "code": -32000,
                            "message": "'fn a() {}' is not unique",
                            "data": { "kind": "edit_failed" }
                        }))
                    }
                },
            );
            let client = server.client();
            let edits = vec![
                ("fn a() {}".to_owned(), "fn a() { 1 }".to_owned()),
                ("fn b() {}".to_owned(), "fn b() { 2 }".to_owned()),
            ];

            let applied = client.file_edit(&expected, &edits).unwrap();
            assert_eq!(applied["ok"], true);
            assert_eq!(applied["path"], expected_str);
            assert_eq!(applied["bytes"], 42);
            assert_eq!(applied["edits_applied"], 2);

            let failure = client.file_edit(&expected, &edits).unwrap_err();
            assert_eq!(failure.code, "herdr_core_edit_failed");
            assert_eq!(failure.kind.as_deref(), Some("edit_failed"));

            // Both edits travelled in one all-or-none request, never one-by-one.
            assert_eq!(recorded(&seen, "file.edit").len(), 2);
            server.finish();
        }

        #[test]
        fn terminal_run_read_kill_and_wait_map_typed_results() {
            let seen = recorder();
            let server = MockHcServer::start(
                "terminal",
                4,
                &[
                    "hello",
                    "terminal.run",
                    "terminal.read",
                    "terminal.kill",
                    "terminal.wait",
                ],
                seen.clone(),
                |method, params| match method {
                    "terminal.run" => {
                        assert_eq!(params["argv"], json!(["sleep", "30"]));
                        assert!(params.get("line").is_none());
                        assert_eq!(params["cwd"], "/tmp/work");
                        assert_eq!(params["name"], "worker-1");
                        assert_eq!(params["labels"], json!({"role": "worker"}));
                        Ok(json!({
                            "address": "t9",
                            "state": "live",
                            "cwd": "/tmp/work",
                            "argv": ["sleep", "30"],
                            "labels": {"role": "worker"},
                            "name": "worker-1",
                            "parent": "t1",
                            "turn": 0,
                            "created_ms": 1700000000000_u64,
                            "screen": "exact",
                            "cols": 200,
                            "rows": 120
                        }))
                    }
                    "terminal.read" => {
                        assert_eq!(params["terminal"], "t9");
                        assert_eq!(params["lines"], 40);
                        Ok(json!({
                            "text": "working...\n",
                            "complete": false,
                            "how": "screen",
                            "why": "working"
                        }))
                    }
                    "terminal.kill" => {
                        assert_eq!(params["terminal"], "t9");
                        Ok(json!({
                            "address": "t9",
                            "state": "finished",
                            "reason": "killed",
                            "exit_code": null,
                            "signal": 15,
                            "labels": {},
                            "argv": ["sleep", "30"],
                            "cwd": "/tmp/work",
                            "created_ms": 1700000000000_u64,
                            "screen": "exact",
                            "cols": 200,
                            "rows": 120
                        }))
                    }
                    "terminal.wait" => {
                        assert_eq!(params["terminal"], "t9");
                        assert_eq!(params["output"], "READY");
                        // A caller asking for 10 minutes still gets at most 20 s.
                        assert_eq!(params["timeout"], HC_TERMINAL_WAIT_MAX_SECS);
                        Ok(json!({
                            "terminal": "t9",
                            "ended": false,
                            "reason": "timeout",
                            "status": "working",
                            "turn": 3,
                            "children": []
                        }))
                    }
                    other => panic!("unexpected method {other}"),
                },
            );
            let client = server.client();

            let mut labels = BTreeMap::new();
            labels.insert("role".to_owned(), "worker".to_owned());
            let argv = vec!["sleep".to_owned(), "30".to_owned()];
            let started = client
                .terminal_run(
                    Some(&argv),
                    None,
                    Some(Path::new("/tmp/work")),
                    Some("worker-1"),
                    Some(&labels),
                )
                .unwrap();
            assert_eq!(started["ok"], true);
            assert_eq!(started["terminal"], "t9");
            assert_eq!(started["state"], "live");
            assert_eq!(started["name"], "worker-1");
            assert_eq!(started["labels"], json!({"role": "worker"}));

            let read = client.terminal_read("t9", Some(40)).unwrap();
            assert_eq!(read["ok"], true);
            assert_eq!(read["text"], "working...\n");
            assert_eq!(read["complete"], false);
            assert_eq!(read["how"], "screen");
            assert_eq!(read["why"], "working");

            let killed = client.terminal_kill("t9").unwrap();
            assert_eq!(killed["ok"], true);
            assert_eq!(killed["state"], "finished");
            assert_eq!(killed["reason"], "killed");
            assert_eq!(killed["signal"], 15);

            let waited = client
                .terminal_wait(Some("t9"), Some("READY"), Some(600.0))
                .unwrap();
            assert_eq!(
                waited,
                WaitResult {
                    ended: false,
                    reason: "timeout".to_owned(),
                    status: Some("working".to_owned()),
                    exit_code: None,
                    signal: None,
                    turn: 3,
                }
            );
            assert_eq!(waited.as_json()["reason"], "timeout");
            // Each terminal method went to its own RPC, never a shared fallback.
            for method in [
                "terminal.run",
                "terminal.read",
                "terminal.kill",
                "terminal.wait",
            ] {
                assert_eq!(recorded(&seen, method).len(), 1, "{method}");
            }
            server.finish();
        }

        /// #936: `herdr_exec_start`/`read`/`kill` have no safe `herdr-core`
        /// semantics — `hc` terminal addresses are one namespace shared with
        /// unrelated agent terminals, with no runtime-owned session id and no
        /// byte cursor — so they fail closed without ever contacting `hc`.
        /// The socket does not exist here, so a route that still created, read
        /// or killed a terminal would report `herdr_core_unreachable` instead.
        #[test]
        fn exec_session_tools_fail_closed_without_touching_hc() {
            let client = HerdrCoreClient::new(absent_socket_path("exec-session"));
            for (operation, value) in [
                (
                    "herdr_exec_start",
                    super::herdr_core_exec_start(
                        &client,
                        &json!({"root": "/tmp/work", "command": "printf orphan"}),
                    ),
                ),
                (
                    "herdr_exec_read",
                    super::herdr_core_exec_read(&client, &json!({"session_id": "t1"})),
                ),
                (
                    "herdr_exec_kill",
                    super::herdr_core_exec_kill(&client, &json!({"session_id": "t1"})),
                ),
            ] {
                assert_eq!(value["ok"], false, "{operation}: {value}");
                assert_eq!(
                    value["code"], "runtime_capability_unsupported",
                    "{operation}: {value}"
                );
                assert_eq!(
                    value["required_capability"], "exec_session_ownership",
                    "{operation}: {value}"
                );
                assert_eq!(value["delivery_state"], "not_delivered", "{operation}");
                assert_eq!(value["runtime_backend"], "herdr-core", "{operation}");
                assert_eq!(value["fallback_allowed"], false, "{operation}");
            }

            // The raw read channel refuses the same unowned terminal addresses.
            for method in ["terminal.read", "terminal.kill", "terminal.run"] {
                let refused = client
                    .call_allowed_method(method, json!({"terminal": "t1"}))
                    .unwrap_err();
                assert_eq!(refused.code, "herdr_core_method_prohibited", "{method}");
            }
            // Shared terminal metadata has no ownership check either.
            assert!(super::hc_forwarding_refusal("terminal.list").is_some());
            assert!(super::hc_forwarding_refusal("terminal.get").is_some());
        }

        #[test]
        fn unadvertised_primitives_fail_closed_before_the_rpc() {
            // The mock refuses any non-hello method with a panic, so reaching the
            // socket would fail loudly instead of silently downgrading.
            let server =
                MockHcServer::start("no-file", 1, &["hello"], recorder(), |method, _params| {
                    panic!("unexpected method {method}")
                });
            let client = server.client();
            let refused = client
                .file_read(
                    Path::new("/tmp/herdr-core-probe/notes/readme.md"),
                    None,
                    None,
                )
                .unwrap_err();
            assert_eq!(refused.code, "runtime_capability_unsupported");
            server.finish();
        }

        #[test]
        fn exec_steps_are_rejected_before_command_mode_is_selected() {
            for operation in ["herdr_exec", "herdr_exec_start"] {
                for steps in [json!([]), json!([{"command": "echo second"}]), json!(false)] {
                    for invocation in [
                        json!({"command": "echo first"}),
                        json!({"program": "echo", "args": ["first"]}),
                    ] {
                        let mut args = invocation;
                        args["steps"] = steps.clone();
                        let error = hc_exec_invocation(&args, operation).unwrap_err();
                        assert_eq!(error["required_capability"], "exec_steps", "{args}");
                        assert_eq!(error["operation"], operation);
                        assert_eq!(error["delivery_state"], "not_delivered");
                    }
                }
                for args in [
                    json!({"command": "echo first"}),
                    json!({"command": "echo first", "steps": null}),
                ] {
                    assert!(matches!(
                        hc_exec_invocation(&args, operation),
                        Ok(HcExecInvocation::Line(_))
                    ));
                }
            }
        }

        #[test]
        fn invalid_primitive_arguments_are_refused_before_the_socket() {
            let client = HerdrCoreClient::new(absent_socket_path("invalid-args"));
            let probe = Path::new("/tmp/herdr-core-probe/notes/readme.md");
            assert_eq!(
                client.file_read(probe, Some(0), None).unwrap_err().code,
                "invalid_params"
            );
            assert_eq!(
                client.file_write(probe, b"x").unwrap_err().code,
                "herdr_core_unreachable"
            );
            assert_eq!(
                client.file_edit(probe, &[]).unwrap_err().code,
                "invalid_params"
            );
            assert_eq!(
                client
                    .terminal_run(Some(&[]), None, None, None, None)
                    .unwrap_err()
                    .code,
                "invalid_params"
            );
            assert_eq!(
                client
                    .terminal_run(
                        Some(&["sleep".to_owned()]),
                        Some("sleep 1"),
                        None,
                        None,
                        None
                    )
                    .unwrap_err()
                    .code,
                "invalid_params"
            );
            assert_eq!(
                client
                    .terminal_run(None, Some("sleep 1"), None, Some("Bad Name"), None)
                    .unwrap_err()
                    .code,
                "invalid_params"
            );
            assert_eq!(
                client.terminal_read("", None).unwrap_err().code,
                "invalid_params"
            );
            assert_eq!(
                client.terminal_kill("  ").unwrap_err().code,
                "invalid_params"
            );
            for timeout in [0.0_f64, -1.0, f64::NAN, f64::INFINITY] {
                assert_eq!(
                    client
                        .terminal_wait(Some("t9"), None, Some(timeout))
                        .unwrap_err()
                        .code,
                    "invalid_params",
                    "timeout {timeout}"
                );
            }
            assert_eq!(
                client
                    .terminal_wait(Some("t9"), Some(""), Some(1.0))
                    .unwrap_err()
                    .code,
                "invalid_params"
            );
        }

        fn unique_tmp_dir(tag: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!(
                "herdr-core-paths-{tag}-{}-{}",
                std::process::id(),
                NEXT_MOCK.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        #[test]
        fn hc_file_reads_still_refuse_extended_credential_segments() {
            // Canonicalize the fixture root so platform temp-directory aliases
            // do not consume the symlink budget the guard walks.
            let root = std::fs::canonicalize(unique_tmp_dir("refused-segments")).unwrap();
            // The fixture root is too long for a macOS `sun_path`, so the absent
            // socket uses the short helper the sibling tests share.
            let client = HerdrCoreClient::new(absent_socket_path("refused-segments"));
            for segment in [
                ".ssh",
                ".gnupg",
                ".aws",
                ".azure",
                ".kube",
                ".docker",
                ".netrc",
                ".npmrc",
                ".pypirc",
                ".git-credentials",
                ".htpasswd",
                ".password-store",
            ] {
                let path = root.join(segment).join("fixture.txt");
                assert_eq!(
                    client.file_read(&path, None, None).unwrap_err().code,
                    "secret_path_denied",
                    "{segment}"
                );
            }
            assert_eq!(
                client
                    .file_read(&root.join("ordinary.txt"), None, None)
                    .unwrap_err()
                    .code,
                "herdr_core_unreachable"
            );
            std::fs::remove_dir_all(&root).unwrap();
        }

        #[test]
        fn dangling_symlink_chains_fail_closed_and_parent_follows_symlink() {
            // Canonicalize the fixture root so platform temp-directory aliases
            // do not consume the symlink budget intended for this chain.
            let root = std::fs::canonicalize(unique_tmp_dir("symlink-chain")).unwrap();
            let limit = super::HC_SECRET_PATH_SYMLINK_HOPS;
            for index in 0..=limit {
                let destination = if index == limit {
                    ".env".to_owned()
                } else {
                    format!("link-{}", index + 1)
                };
                std::os::unix::fs::symlink(destination, root.join(format!("link-{index}")))
                    .unwrap();
            }
            let client = HerdrCoreClient::new(absent_socket_path("symlink-chain"));
            let too_long = root.join("link-0");
            assert_eq!(
                client.file_read(&too_long, None, None).unwrap_err().code,
                "herdr_core_path_ambiguous"
            );
            assert_eq!(
                client.file_write(&too_long, b"x").unwrap_err().code,
                "herdr_core_path_ambiguous"
            );
            assert_eq!(
                client
                    .file_edit(&too_long, &[("a".to_owned(), "b".to_owned())])
                    .unwrap_err()
                    .code,
                "herdr_core_path_ambiguous"
            );
            assert_eq!(
                client
                    .file_read(&root.join("link-1"), None, None)
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );

            std::fs::create_dir_all(root.join("safe/nested")).unwrap();
            std::fs::create_dir_all(root.join(".ssh/nested")).unwrap();
            std::os::unix::fs::symlink("../.ssh/nested", root.join("safe/alias")).unwrap();
            let path = root.join("safe/alias/../config");
            let resolved =
                super::herdr_core_absolute_file_target(path.to_str().unwrap(), None).unwrap();
            assert_eq!(
                resolved,
                std::fs::canonicalize(root.join(".ssh"))
                    .unwrap()
                    .join("config")
            );
            assert_eq!(
                client.file_read(&path, None, None).unwrap_err().code,
                "secret_path_denied"
            );
            let missing_parent = root.join("missing/../readme");
            assert_eq!(
                super::herdr_core_absolute_file_target(missing_parent.to_str().unwrap(), None)
                    .unwrap_err()
                    .code,
                "herdr_core_path_ambiguous"
            );
            std::fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn secret_paths_are_refused_through_symlinks_and_secret_working_directories() {
            let root = unique_tmp_dir("symlinks");
            let root_str = root.to_str().unwrap();
            let env_file = root.join(".env");
            std::fs::write(&env_file, "TOKEN=1\n").unwrap();
            // A harmless name pointing at a real secret file.
            std::os::unix::fs::symlink(&env_file, root.join("notes.txt")).unwrap();
            // A harmless name pointing at a secret file that does not exist yet.
            std::os::unix::fs::symlink("state/.env", root.join("later.txt")).unwrap();
            let ssh_dir = root.join(".ssh");
            std::fs::create_dir_all(&ssh_dir).unwrap();
            std::fs::write(ssh_dir.join("config"), "Host *\n").unwrap();
            std::fs::write(root.join("readme.md"), "ok\n").unwrap();
            std::fs::create_dir(root.join("sub")).unwrap();

            let client = HerdrCoreClient::new(absent_socket_path("symlinks"));
            let ssh_str = ssh_dir.to_str().unwrap();

            // `notes.txt -> .env` resolved from an absolute cwd, and spelled as
            // an absolute path.
            assert_eq!(
                client
                    .file_read(&target(root_str, "notes.txt"), None, None)
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );
            assert_eq!(
                client
                    .file_read(&root.join("notes.txt"), None, None)
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );
            // Dangling symlink to a not-yet-created `.env`.
            assert_eq!(
                client
                    .file_read(&target(root_str, "later.txt"), None, None)
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );
            // The secret hides in `cwd` while the leaf name looks clean.
            assert_eq!(
                client
                    .file_read(&target(ssh_str, "config"), None, None)
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );
            // `..` still resolves onto the refused target.
            assert_eq!(
                client
                    .file_read(&target(root_str, "sub/../.env"), None, None)
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );
            // Mutations run the same guard.
            assert_eq!(
                client
                    .file_write(&target(root_str, "notes.txt"), b"x")
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );
            assert_eq!(
                client
                    .file_edit(
                        &target(root_str, "notes.txt"),
                        &[("a".to_owned(), "b".to_owned())]
                    )
                    .unwrap_err()
                    .code,
                "secret_path_denied"
            );
            // Control: a benign absolute target is not refused, so the guard did
            // not start blanket-rejecting resolved paths; it stops at the transport.
            assert_eq!(
                client
                    .file_read(&target(root_str, "readme.md"), None, None)
                    .unwrap_err()
                    .code,
                "herdr_core_unreachable"
            );
            let _ = std::fs::remove_dir_all(&root);
        }

        #[test]
        fn edit_text_above_the_eight_mebibyte_bound_is_refused() {
            let client = HerdrCoreClient::new(absent_socket_path("edit-too-large"));
            let edits = vec![("a".repeat(HC_FILE_MAX_BYTES), "b".to_owned())];
            let refused = client
                .file_edit(Path::new("/tmp/work/notes/demo.txt"), &edits)
                .unwrap_err();
            assert_eq!(refused.code, "edit_too_large");
            assert_eq!(refused.kind.as_deref(), Some("edit_too_large"));
        }

        #[test]
        fn terminal_wait_and_machine_exec_get_a_budget_that_outlives_the_handshake_timeout() {
            let seen = recorder();
            let server = MockHcServer::start(
                "budget",
                3,
                &["hello", "terminal.wait", "machine.exec", "file.read"],
                seen.clone(),
                |method, _params| {
                    // Longer than the client's 150 ms session budget: only a call
                    // whose budget is derived from its own timeout can survive.
                    thread::sleep(Duration::from_millis(500));
                    match method {
                        "terminal.wait" => Ok(json!({
                            "terminal": "t9",
                            "ended": false,
                            "reason": "timeout",
                            "status": "working",
                            "turn": 1,
                            "children": []
                        })),
                        "machine.exec" => Ok(json!({
                            "code": 0,
                            "stdout": "",
                            "stderr": "",
                            "timed_out": false,
                            "truncated": false,
                            "ms": 500
                        })),
                        "file.read" => Ok(json!({
                            "text": "late\n",
                            "first": 1,
                            "last": 1,
                            "lines": 1
                        })),
                        other => panic!("unexpected method {other}"),
                    }
                },
            );
            let client =
                HerdrCoreClient::with_timeout(server.socket_path(), Duration::from_millis(150));

            let waited = client.terminal_wait(Some("t9"), None, Some(5.0)).unwrap();
            assert_eq!(waited.reason, "timeout");

            let exec = client
                .machine_exec(&["true".to_owned()], None, Some(1))
                .unwrap();
            assert_eq!(exec["ok"], true);

            // Control: a plain call still stops at the 150 ms session budget.
            let late = client
                .file_read(Path::new("/tmp/work/notes/readme.md"), None, None)
                .unwrap_err();
            assert_eq!(late.code, "timeout");

            // Both bounded calls carried their own explicit server-side timeout.
            assert_eq!(recorded(&seen, "terminal.wait")[0]["timeout"], 5.0);
            assert_eq!(recorded(&seen, "machine.exec")[0]["timeout"], 1);
            server.finish();
        }

        #[test]
        fn terminal_wait_sends_the_bounded_default_when_the_caller_omits_it() {
            let seen = recorder();
            let server = MockHcServer::start(
                "wait-default",
                1,
                &["hello", "terminal.wait"],
                seen.clone(),
                |_method, _params| {
                    Ok(json!({
                        "terminal": "t9",
                        "ended": false,
                        "reason": "timeout",
                        "status": "working",
                        "turn": 4,
                        "children": []
                    }))
                },
            );
            let waited = server
                .client()
                .terminal_wait(Some("t9"), None, None)
                .unwrap();
            assert_eq!(waited.reason, "timeout");
            assert_eq!(
                recorded(&seen, "terminal.wait")[0]["timeout"],
                HC_TERMINAL_WAIT_MAX_SECS
            );
            server.finish();
        }

        #[test]
        fn file_read_reassembles_a_reply_larger_than_one_read_chunk() {
            let body = "x".repeat(32 * 1024);
            let expected = body.clone();
            let server = MockHcServer::start(
                "chunked",
                1,
                &["hello", "file.read"],
                recorder(),
                move |method, _params| {
                    assert_eq!(method, "file.read");
                    Ok(json!({
                        "text": body,
                        "first": 1,
                        "last": 1,
                        "lines": 1
                    }))
                },
            );
            let read = server
                .client()
                .file_read(Path::new("/tmp/work/notes/big.txt"), None, None)
                .unwrap();
            assert_eq!(read["text"], expected);
            assert_eq!(read["text"].as_str().unwrap().len(), 32 * 1024);
            server.finish();
        }

        #[test]
        fn crossed_reply_ids_fail_closed() {
            let server = MockHcServer::start_with(
                MockHcOptions {
                    reply_id_offset: 1000,
                    ..MockHcOptions::default()
                },
                "id-mismatch",
                1,
                &["hello"],
                recorder(),
                |_method, _params| Ok(json!({})),
            );
            let refused = server.client().handshake().unwrap_err();
            assert_eq!(refused.code, "herdr_core_response_id_mismatch");
            assert_eq!(refused.kind.as_deref(), Some("response_id_mismatch"));
            server.finish();
        }

        #[test]
        fn framed_hello_fails_closed() {
            let server = MockHcServer::start_with(
                MockHcOptions {
                    framed: true,
                    ..MockHcOptions::default()
                },
                "framed",
                1,
                &["hello"],
                recorder(),
                |_method, _params| Ok(json!({})),
            );
            let refused = server.client().handshake().unwrap_err();
            assert_eq!(refused.code, "herdr_core_framed_unsupported");
            server.finish();
        }
    }
    /// #768 Phase 2 slice 1: the route table is total over the frozen catalog,
    /// servable only for the three read-only tools, and the mutation attribute is
    /// independent of the refusal reason (a read-only tool may be refused without
    /// being classified as mutating). Nothing here adds a gate: the existing
    /// admission order still produces every envelope.
    #[test]
    fn core_public_route_table_is_total_and_never_serves_a_mutating_tool() {
        let catalog = crate::contract::tool_names();
        assert_eq!(catalog.len(), 18, "frozen catalog size");
        let mut servable = Vec::new();
        for tool in &catalog {
            let route = core_public_route(tool).unwrap_or_else(|| {
                panic!("frozen tool {tool} has no herdr-core route classification")
            });
            if route.kind == CorePublicRouteKind::ServableReadOnly {
                servable.push(*tool);
            }
            if route.requires_root_lease() {
                assert!(
                    route.mutates(),
                    "{tool}: requires_root_lease implies mutates"
                );
                assert_ne!(
                    route.kind,
                    CorePublicRouteKind::ServableReadOnly,
                    "a mutating tool must never be servable on herdr-core: {tool}"
                );
            }
        }
        servable.sort_unstable();
        assert_eq!(
            servable,
            vec!["herdr_call", "herdr_inspect", "herdr_methods"],
            "only the three read-only Core routes are servable"
        );
        // Read-only refusals stay read-only: the future slice-4 file read is not
        // pre-classified as a write, and TUI-routed read tools are not either.
        for tool in [
            "herdr_fs_read",
            "herdr_fs_list",
            "herdr_fs_grep",
            "herdr_fs_image",
            "herdr_since",
            "herdr_skill",
        ] {
            let route = core_public_route(tool).unwrap();
            assert!(!route.mutates(), "{tool} must not be classified mutating");
            assert!(!route.requires_root_lease(), "{tool}");
        }
        for tool in [
            "herdr_fs_write",
            "herdr_fs_edit",
            "herdr_exec",
            "herdr_fs_patch",
            "herdr_git",
        ] {
            assert!(
                core_public_route(tool).unwrap().requires_root_lease(),
                "{tool} mutates and needs the root-lease precondition"
            );
        }
        // Outside the catalog no Core route is claimed, so nothing falls through.
        assert!(core_public_route("herdr_unknown").is_none());
    }
    /// #768 Phase 2 slice 2: only the `herdr_exec*` family is execution; the
    /// rest of the frozen catalog is `NotExecution` and an off-catalog name is
    /// `Unknown` (fail closed at the gate, never "not an execution route").
    #[test]
    fn core_execution_route_classification_is_explicit_and_fail_closed() {
        for tool in ["herdr_exec", "herdr_exec_start", "herdr_exec_kill"] {
            assert_eq!(
                core_execution_route(tool),
                CoreExecutionRoute::Mutating,
                "{tool}"
            );
        }
        assert_eq!(
            core_execution_route("herdr_exec_read"),
            CoreExecutionRoute::ReadOnly
        );
        for tool in crate::contract::tool_names()
            .into_iter()
            .filter(|tool| !tool.starts_with("herdr_exec"))
        {
            assert_eq!(
                core_execution_route(tool),
                CoreExecutionRoute::NotExecution,
                "{tool}"
            );
        }
        assert_eq!(
            core_execution_route("herdr_unknown"),
            CoreExecutionRoute::Unknown
        );
        let refusal = core_execution_unknown_refusal("herdr_unknown");
        assert_eq!(refusal["ok"], json!(false));
        assert_eq!(refusal["code"], json!("runtime_capability_unsupported"));
        assert_eq!(refusal["required_capability"], json!("public_tool_route"));
        assert_eq!(refusal["delivery_state"], json!("not_delivered"));
        assert_eq!(refusal["fallback_allowed"], json!(false));
    }
    /// #768 Phase 2 slice 3 (Windows): the Core IPC transport is explicitly
    /// unsupported, never "assumed working". The refusal code is stable and the
    /// platform classification of the route table does not depend on the OS.
    #[cfg(windows)]
    #[test]
    fn windows_core_ipc_is_explicitly_unverified_and_classification_is_platform_independent() {
        let error = connect_hc_socket(Path::new("/nonexistent/herdr.sock"), Duration::from_secs(1))
            .expect_err("Windows Core IPC must fail closed");
        assert_eq!(error.code, "herdr_core_windows_ipc_unverified");
        let client = HerdrCoreClient::new("/nonexistent/herdr.sock");
        let refusal = herdr_core_methods(&client, "");
        assert_eq!(refusal["ok"], json!(false), "{refusal}");
        assert_eq!(
            refusal["code"],
            json!("herdr_core_windows_ipc_unverified"),
            "{refusal}"
        );
        assert_eq!(
            refusal["delivery_state"],
            json!("not_delivered"),
            "{refusal}"
        );
        assert_eq!(refusal["fallback_allowed"], json!(false), "{refusal}");
        // Classification itself is OS-independent: the same three read-only
        // routes are servable and every mutating route stays refused.
        assert_eq!(
            core_public_route("herdr_methods").map(|route| route.kind),
            Some(CorePublicRouteKind::ServableReadOnly)
        );
        assert_eq!(
            core_public_route("herdr_fs_write").map(|route| route.kind),
            Some(CorePublicRouteKind::PolicyBlockedParity)
        );
    }

    /// #768 open question 5: a transport failure after a read-only RPC frame was
    /// written onto the socket must report `delivery_state: "unknown"`, never
    /// `"not_delivered"`; failures before the business RPC leaves this process
    /// stay `"not_delivered"`.
    #[cfg(unix)]
    #[test]
    fn readonly_post_write_transport_failure_reports_unknown_while_preflight_stays_not_delivered() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket_path =
            PathBuf::from(format!("/tmp/hc-del-{}-{}.sock", std::process::id(), nonce));
        let _guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        // Connection 1 (herdr_call server.status): answer hello, read server.status,
        // then drop connection without replying → business RPC left this process.
        // Connection 2 (inspect_herdr_core_with_client): same after hello.
        // Connection 3 (herdr_methods): read hello and drop without replying → hello left.
        // Connection 4 (inspect_herdr_core_with_client): read hello and drop without
        // replying → server.status never left this process → not_delivered.
        let handle = std::thread::spawn(move || {
            for idx in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                if idx >= 2 {
                    // Drop immediately after receiving `hello`.
                    drop(stream);
                    continue;
                }
                let hello_reply = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "generation": 1,
                        "version": "0.1.22-test",
                        "core": {"id": "core-delivery", "name": "test"},
                        "framed": false,
                        "methods": ["hello", "server.status"],
                        "features": []
                    }
                });
                writeln!(stream, "{hello_reply}").unwrap();
                stream.flush().unwrap();
                line.clear();
                let _ = reader.read_line(&mut line);
                // Business RPC arrived on the socket; close without replying.
                drop(stream);
            }
        });

        let client = HerdrCoreClient::new(&socket_path);
        let selection = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "test",
            herdr_core_socket: Some(socket_path.clone()),
        };

        // 1. herdr_call server.status EOF after write → unknown
        let call_eof = herdr_core_call(&client, "server.status", json!({}));
        assert_eq!(call_eof["ok"], json!(false), "{call_eof}");
        assert_eq!(call_eof["code"], json!("unexpected_eof"), "{call_eof}");
        assert_eq!(call_eof["delivery_state"], json!("unknown"), "{call_eof}");
        assert_eq!(call_eof["fallback_allowed"], json!(false));

        // 2. herdr_inspect server.status EOF after write → unknown + herdr_core_rpc phase
        let inspect_eof = inspect_herdr_core_with_client(&selection, &client);
        assert_eq!(inspect_eof["ok"], json!(false), "{inspect_eof}");
        assert_eq!(
            inspect_eof["code"],
            json!("unexpected_eof"),
            "{inspect_eof}"
        );
        assert_eq!(
            inspect_eof["delivery_state"],
            json!("unknown"),
            "{inspect_eof}"
        );
        assert_eq!(
            inspect_eof["failure_phase"],
            json!("herdr_core_rpc"),
            "{inspect_eof}"
        );

        // 3. herdr_methods hello EOF after write → unknown (hello itself is the RPC)
        let methods_eof = herdr_core_methods(&client, "");
        assert_eq!(methods_eof["ok"], json!(false), "{methods_eof}");
        assert_eq!(
            methods_eof["code"],
            json!("unexpected_eof"),
            "{methods_eof}"
        );
        assert_eq!(
            methods_eof["delivery_state"],
            json!("unknown"),
            "{methods_eof}"
        );

        // 4. herdr_inspect hello EOF before server.status is sent → not_delivered + handshake phase
        let inspect_hello_eof = inspect_herdr_core_with_client(&selection, &client);
        assert_eq!(inspect_hello_eof["ok"], json!(false), "{inspect_hello_eof}");
        assert_eq!(
            inspect_hello_eof["code"],
            json!("unexpected_eof"),
            "{inspect_hello_eof}"
        );
        assert_eq!(
            inspect_hello_eof["delivery_state"],
            json!("not_delivered"),
            "{inspect_hello_eof}"
        );
        assert_eq!(
            inspect_hello_eof["failure_phase"],
            json!("herdr_core_handshake"),
            "{inspect_hello_eof}"
        );

        handle.join().unwrap();

        // 5. Unreachable socket before connect → always not_delivered
        let absent = HerdrCoreClient::new(format!(
            "/tmp/hc-del-absent-{}-{}.sock",
            std::process::id(),
            nonce
        ));
        let call_absent = herdr_core_call(&absent, "server.status", json!({}));
        assert_eq!(call_absent["code"], json!("herdr_core_unreachable"));
        assert_eq!(call_absent["delivery_state"], json!("not_delivered"));
        let methods_absent = herdr_core_methods(&absent, "");
        assert_eq!(methods_absent["code"], json!("herdr_core_unreachable"));
        assert_eq!(methods_absent["delivery_state"], json!("not_delivered"));
    }

    /// #768 open question 4: unconditional first admission captures and checks
    /// the OS peer PID before `hello` is written.
    #[cfg(unix)]
    #[test]
    fn unconditional_first_admission_records_pre_hello_peer_pid() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket_path =
            PathBuf::from(format!("/tmp/hc-pid-{}-{}.sock", std::process::id(), nonce));
        let _guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let req: Value = serde_json::from_str(&line).unwrap();
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "generation": 1,
                    "version": "0.1.22-test",
                    "core": {"id": "core-pid", "name": "test"},
                    "framed": false,
                    "methods": ["hello", "server.status"],
                    "features": []
                }
            });
            writeln!(stream, "{reply}").unwrap();
            stream.flush().unwrap();
        });

        let mut client = HerdrCoreClient::new(&socket_path);
        assert!(client.pre_hello_expected_target.is_none());
        assert!(client.admitted_peer_pid.is_none());
        client.admit_public_tool("herdr_methods").unwrap();
        assert_eq!(
            client.admitted_peer_pid,
            Some(i32::try_from(std::process::id()).unwrap())
        );

        handle.join().unwrap();
    }

    /// #768 Option B: single-instance explicit read-only `herdr_mcp.core.*`
    /// methods work from a default TUI selection (without falling back to TUI),
    /// enforce strict parameter & byte/line/item bounds, report
    /// `runtime: "herdr-core"` + `terminal_ownership: "not_asserted"`, and fail
    /// closed when Core is unreachable.
    #[cfg(unix)]
    #[test]
    fn explicit_core_readonly_methods_support_single_instance_coexistence_bounds_and_fail_closed() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_root = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let socket_path = tmp_root.join(format!(
            "hc-optb-{}-{}.sock",
            std::process::id(),
            nonce % 1_000_000
        ));
        let _guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        let handle = std::thread::spawn(move || {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let hello_req: Value = serde_json::from_str(&line).unwrap();
                let hello_reply = json!({
                    "jsonrpc": "2.0",
                    "id": hello_req["id"],
                    "result": {
                        "generation": 1,
                        "version": "0.1.22-test",
                        "core": {"id": "core-optb", "name": "optb"},
                        "framed": false,
                        "methods": [
                            "hello",
                            "server.status",
                            "terminal.list",
                            "terminal.get",
                            "terminal.read"
                        ],
                        "features": ["framed"]
                    }
                });
                writeln!(stream, "{hello_reply}").unwrap();
                stream.flush().unwrap();

                line.clear();
                let _ = reader.read_line(&mut line);
                let req: Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap();
                let result = match method {
                    "server.status" => json!({
                        "live": 3,
                        "finished": 1,
                        "pid": 4242,
                        "uptime_ms": 9999
                    }),
                    "terminal.list" => {
                        assert_eq!(req["params"]["all"], json!(true));
                        assert_eq!(req["params"]["labels"]["role"], json!("worker"));
                        json!({
                            "terminals": [
                                {"address": "t1", "state": "live", "cwd": "/tmp"},
                                {"address": "t2", "state": "live", "cwd": "/tmp"},
                                {"address": "t3", "state": "finished", "cwd": "/tmp"}
                            ],
                            "hidden_finished": 0,
                            "machines": []
                        })
                    }
                    "terminal.get" => {
                        assert_eq!(req["params"]["terminal"], json!("t16"));
                        json!({
                            "address": "t16",
                            "state": "live",
                            "cwd": "/repo",
                            "argv": ["zsh"],
                            "labels": {},
                            "created_ms": 1,
                            "screen": "exact",
                            "cols": 120,
                            "rows": 40
                        })
                    }
                    "terminal.read" => {
                        assert_eq!(req["params"]["terminal"], json!("t16"));
                        assert_eq!(req["params"]["lines"], json!(25));
                        json!({
                            "text": "prefix-中文-tail-output-1234567890",
                            "complete": true,
                            "how": "history",
                            "why": null
                        })
                    }
                    other => panic!("unexpected rpc method: {other}"),
                };
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": result,
                });
                writeln!(stream, "{reply}").unwrap();
                stream.flush().unwrap();
                // Wait for the client to close the connection (matching real `hc`)
                // so macOS does not return EINVAL on setsockopt after peer close.
                line.clear();
                let _ = reader.read_line(&mut line);
            }
        });

        // Default TUI backend selection, with explicit herdr_core_socket configured.
        let tui_selection = RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "default",
            herdr_core_socket: Some(socket_path.clone()),
        };

        // 1. status
        let status = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_STATUS_METHOD,
            &json!({}),
        );
        assert_eq!(status["ok"], json!(true), "{status}");
        assert_eq!(status["runtime"], json!("herdr-core"));
        assert_eq!(status["terminal_ownership"], json!("not_asserted"));
        assert_eq!(status["fallback_allowed"], json!(false));
        assert_eq!(status["live_terminals"], json!(3));

        // 2. terminals.list with all, labels, and limit=2 (truncating 3 -> 2)
        let list = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_LIST_METHOD,
            &json!({"all": true, "labels": {"role": "worker"}, "limit": 2}),
        );
        assert_eq!(list["ok"], json!(true), "{list}");
        assert_eq!(list["runtime"], json!("herdr-core"));
        assert_eq!(list["terminal_ownership"], json!("not_asserted"));
        assert_eq!(list["returned_count"], json!(2));
        assert_eq!(list["total_count"], json!(3));
        assert_eq!(list["truncated"], json!(true));

        // 3. terminals.get
        let get = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
            &json!({"terminal": "t16"}),
        );
        assert_eq!(get["ok"], json!(true), "{get}");
        assert_eq!(get["terminal"]["address"], json!("t16"));
        assert_eq!(get["terminal_ownership"], json!("not_asserted"));

        // 4. terminals.read with tight max_bytes -> honest UTF-8 tail truncation & complete=false
        let read_trunc = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_READ_METHOD,
            &json!({"terminal": "t16", "lines": 25, "max_bytes": 16}),
        );
        assert_eq!(read_trunc["ok"], json!(true), "{read_trunc}");
        assert_eq!(read_trunc["runtime"], json!("herdr-core"));
        assert_eq!(read_trunc["terminal_ownership"], json!("not_asserted"));
        assert_eq!(read_trunc["truncated"], json!(true));
        assert_eq!(read_trunc["complete"], json!(false));
        assert_eq!(read_trunc["truncation_edge"], json!("head_dropped"));
        assert!(read_trunc["returned_bytes"].as_u64().unwrap() <= 16);
        assert!(read_trunc["text"].as_str().unwrap().ends_with("1234567890"));

        // 5. Same call works when reusing an admitted Core client on a Core backend.
        let core_client = HerdrCoreClient::new(&socket_path);
        let core_selection = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "config",
            herdr_core_socket: Some(socket_path.clone()),
        };
        let status_core = herdr_core_explicit_readonly_call(
            &core_selection,
            Some(&core_client),
            crate::progressive_skills::CORE_STATUS_METHOD,
            &json!({}),
        );
        assert_eq!(status_core["ok"], json!(true), "{status_core}");

        handle.join().unwrap();

        // 6. Parameter validation fails closed before touching any socket.
        for (method, bad_params) in [
            (
                crate::progressive_skills::CORE_STATUS_METHOD,
                json!({"unexpected": 1}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_LIST_METHOD,
                json!({"limit": 0}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_LIST_METHOD,
                json!({"limit": 101}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
                json!({}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_GET_METHOD,
                json!({"terminal": "   "}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_READ_METHOD,
                json!({"terminal": "t16", "lines": 0}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_READ_METHOD,
                json!({"terminal": "t16", "lines": 2001}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_READ_METHOD,
                json!({"terminal": "t16", "max_bytes": 0}),
            ),
            (
                crate::progressive_skills::CORE_TERMINALS_READ_METHOD,
                json!({"terminal": "t16", "max_bytes": 262145}),
            ),
        ] {
            let err = herdr_core_explicit_readonly_call(&tui_selection, None, method, &bad_params);
            assert_eq!(err["ok"], json!(false), "{method} {bad_params}: {err}");
            assert_eq!(err["code"], json!("invalid_params"), "{err}");
            assert_eq!(err["runtime"], json!("herdr-core"));
            assert_eq!(err["terminal_ownership"], json!("not_asserted"));
            assert_eq!(err["delivery_state"], json!("not_delivered"));
            assert_eq!(err["fallback_allowed"], json!(false));
        }

        // 7. Unreachable Core socket fails closed with zero fallback to TUI.
        let absent_selection = RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "default",
            herdr_core_socket: Some(tmp_root.join(format!(
                "hc-optb-absent-{}-{}.sock",
                std::process::id(),
                nonce % 1_000_000
            ))),
        };
        let unreachable = herdr_core_explicit_readonly_call(
            &absent_selection,
            None,
            crate::progressive_skills::CORE_STATUS_METHOD,
            &json!({}),
        );
        assert_eq!(unreachable["ok"], json!(false), "{unreachable}");
        assert_eq!(unreachable["code"], json!("herdr_core_unreachable"));
        assert_eq!(unreachable["runtime"], json!("herdr-core"));
        assert_eq!(unreachable["terminal_ownership"], json!("not_asserted"));
        assert_eq!(unreachable["delivery_state"], json!("not_delivered"));
        assert_eq!(unreachable["fallback_allowed"], json!(false));
    }

    /// #768 bidirectional messaging: `herdr_mcp.core.terminals.send` enforces
    /// strict parameter/size/NUL/force/wait guards, pre-handshake
    /// `expected_core_target` checks, `blocked -> human_boundary_blocked`,
    /// honest post-write `delivery_state: "unknown"`, write-intent ledger
    /// classification, and zero silent TUI fallback.
    #[cfg(unix)]
    #[test]
    fn explicit_core_terminal_send_enforces_human_boundary_target_check_and_honest_delivery() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_root = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let socket_path = tmp_root.join(format!(
            "hc-send-{}-{}.sock",
            std::process::id(),
            nonce % 1_000_000
        ));
        let _guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        let sent_count = Arc::new(AtomicU64::new(0));
        let sent_count_thread = sent_count.clone();
        // Connections:
        // 0: status (to obtain live target_ref)
        // 1: send (success with matching expected_core_target & if="idle")
        // 2: send (Core returns blocked -> human_boundary_blocked / not_delivered)
        // 3: send (Core returns status_mismatch -> herdr_core_status_mismatch / not_delivered)
        // 4: send with wrong core_id in expected_core_target -> hello only, client aborts before send!
        // 5: send where Core drops connection after receiving terminal.send -> delivery_state=unknown
        let handle = std::thread::spawn(move || {
            for idx in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let hello_req: Value = serde_json::from_str(&line).unwrap();
                let hello_reply = json!({
                    "jsonrpc": "2.0",
                    "id": hello_req["id"],
                    "result": {
                        "generation": 1,
                        "version": "0.1.22-test",
                        "core": {"id": "core-send-id", "name": "send-test"},
                        "framed": false,
                        "methods": ["hello", "server.status", "terminal.send"],
                        "features": ["framed"]
                    }
                });
                writeln!(stream, "{hello_reply}").unwrap();
                stream.flush().unwrap();

                line.clear();
                let n = reader.read_line(&mut line).unwrap_or(0);
                if n == 0 {
                    // Client rejected post-hello core_id mismatch before sending terminal.send.
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap();
                if method == "terminal.send" {
                    sent_count_thread.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(req["params"]["force"], json!(false));
                    assert_eq!(req["params"]["wait"], json!(false));
                }
                if idx == 5 {
                    // Drop immediately after receiving terminal.send without replying.
                    drop(stream);
                    continue;
                }
                let reply = match idx {
                    0 => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {"live": 1, "finished": 0, "pid": 1234, "uptime_ms": 50}
                    }),
                    1 => {
                        assert_eq!(req["params"]["terminal"], json!("t16"));
                        assert_eq!(req["params"]["text"], json!("hello from tui"));
                        assert_eq!(req["params"]["if"], json!("idle"));
                        json!({
                            "jsonrpc": "2.0",
                            "id": req["id"],
                            "result": {"turn": 7, "started": true, "status": "idle"}
                        })
                    }
                    2 => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "error": {"code": -32000, "message": "blocked", "data": {"kind": "blocked"}}
                    }),
                    3 => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "error": {"code": -32000, "message": "status_mismatch", "data": {"kind": "status_mismatch"}}
                    }),
                    _ => unreachable!("idx={idx}"),
                };
                writeln!(stream, "{reply}").unwrap();
                stream.flush().unwrap();
                line.clear();
                let _ = reader.read_line(&mut line);
            }
        });

        let tui_selection = RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "default",
            herdr_core_socket: Some(socket_path.clone()),
        };

        // Ledger write-intent classification: send is write-intent; the 4 read methods are read-only.
        assert!(
            !crate::durable_request_ledger::is_read_only_client_request_method(
                crate::progressive_skills::CORE_TERMINALS_SEND_METHOD
            )
        );
        assert!(
            crate::durable_request_ledger::is_read_only_client_request_method(
                crate::progressive_skills::CORE_TERMINALS_READ_METHOD
            )
        );

        // 0. Obtain live target_ref
        let status = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_STATUS_METHOD,
            &json!({}),
        );
        assert_eq!(status["ok"], json!(true), "{status}");
        let target_ref = status["core"]["target_ref"].as_str().unwrap().to_owned();

        // 1. Successful send with matching expected_core_target and if="idle"
        let ok_send = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &json!({
                "terminal": "t16",
                "text": "hello from tui",
                "if": "idle",
                "expected_core_target": target_ref,
            }),
        );
        assert_eq!(ok_send["ok"], json!(true), "{ok_send}");
        assert_eq!(ok_send["runtime"], json!("herdr-core"));
        assert_eq!(ok_send["terminal_ownership"], json!("not_asserted"));
        assert_eq!(ok_send["fallback_allowed"], json!(false));
        assert_eq!(ok_send["delivery_state"], json!("submitted"));
        assert_eq!(ok_send["turn"], json!(7));

        // 2. Blocked human boundary -> human_boundary_blocked / not_delivered
        let blocked = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &json!({"terminal": "t16", "text": "ping"}),
        );
        assert_eq!(blocked["ok"], json!(false), "{blocked}");
        assert_eq!(blocked["code"], json!("human_boundary_blocked"));
        assert_eq!(blocked["delivery_state"], json!("not_delivered"));
        assert_eq!(blocked["fallback_allowed"], json!(false));

        // 3. status_mismatch -> herdr_core_status_mismatch / not_delivered
        let mismatch = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &json!({"terminal": "t16", "text": "ping", "if": "idle"}),
        );
        assert_eq!(mismatch["ok"], json!(false), "{mismatch}");
        assert_eq!(mismatch["code"], json!("herdr_core_status_mismatch"));
        assert_eq!(mismatch["delivery_state"], json!("not_delivered"));

        // 4. Stale core_id in expected_core_target -> rejected before terminal.send
        let wrong_core_id = target_ref.replace("core-send-id", "other-core-id");
        let stale_core = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &json!({
                "terminal": "t16",
                "text": "should not send",
                "expected_core_target": wrong_core_id,
            }),
        );
        assert_eq!(stale_core["ok"], json!(false), "{stale_core}");
        assert_eq!(stale_core["code"], json!("herdr_core_target_changed"));
        assert_eq!(stale_core["delivery_state"], json!("not_delivered"));

        // 5. Post-write EOF -> delivery_state MUST be "unknown"
        let post_write_eof = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &json!({"terminal": "t16", "text": "sent then dropped"}),
        );
        assert_eq!(post_write_eof["ok"], json!(false), "{post_write_eof}");
        assert_eq!(post_write_eof["code"], json!("unexpected_eof"));
        assert_eq!(post_write_eof["delivery_state"], json!("unknown"));
        assert_eq!(post_write_eof["fallback_allowed"], json!(false));

        handle.join().unwrap();
        // Connections 1, 2, 3, 5 sent terminal.send; connection 4 aborted before send.
        assert_eq!(sent_count.load(Ordering::Relaxed), 4);

        // Pre-connect stale dev/ino target -> rejected before connect
        let stale_dev = format!("unix:{}:999999:999999:core-send-id", std::process::id());
        let pre_connect_stale = herdr_core_explicit_readonly_call(
            &tui_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &json!({
                "terminal": "t16",
                "text": "no connect",
                "expected_core_target": stale_dev,
            }),
        );
        assert_eq!(
            pre_connect_stale["code"],
            json!("herdr_core_target_changed")
        );
        assert_eq!(pre_connect_stale["delivery_state"], json!("not_delivered"));

        // Strict parameter guards (all fail closed before socket with not_delivered)
        let oversized = "x".repeat(HC_TERMINAL_SEND_MAX_BYTES + 1);
        for bad in [
            json!({"terminal": "t16", "text": "hi", "force": true}),
            json!({"terminal": "t16", "text": "hi", "wait": true}),
            json!({"terminal": "t16", "text": "   "}),
            json!({"terminal": "t16", "text": "bad\0nul"}),
            json!({"terminal": "t16", "text": oversized}),
            json!({"terminal": "t16", "text": "hi", "if": "blocked"}),
            json!({"terminal": "t16", "text": "hi", "expected_core_target": "bogus"}),
            json!({"terminal": "", "text": "hi"}),
        ] {
            let err = herdr_core_explicit_readonly_call(
                &tui_selection,
                None,
                crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
                &bad,
            );
            assert_eq!(err["ok"], json!(false), "{bad}: {err}");
            assert_eq!(err["code"], json!("invalid_params"), "{bad}: {err}");
            assert_eq!(err["delivery_state"], json!("not_delivered"));
            assert_eq!(err["fallback_allowed"], json!(false));
        }

        // Core unreachable -> fail closed, zero TUI fallback
        let absent_selection = RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "default",
            herdr_core_socket: Some(tmp_root.join(format!(
                "hc-send-absent-{}-{}.sock",
                std::process::id(),
                nonce % 1_000_000
            ))),
        };
        let unreachable = herdr_core_explicit_readonly_call(
            &absent_selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &json!({"terminal": "t16", "text": "hi"}),
        );
        assert_eq!(unreachable["code"], json!("herdr_core_unreachable"));
        assert_eq!(unreachable["delivery_state"], json!("not_delivered"));
        assert_eq!(unreachable["fallback_allowed"], json!(false));
    }
}
