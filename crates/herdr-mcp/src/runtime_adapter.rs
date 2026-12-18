//! Runtime backend abstraction and narrow fail-closed `herdr-core` (`hc`) adapter (#768, #919).
//!
//! Design invariants (from #767 spike `docs/history/architecture/herdr-core-probe.md`):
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
pub use crate::config::RuntimeBackend;
use crate::paths::RuntimePaths;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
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
// A single newline-delimited reply is bounded so a misbehaving peer cannot make
// this process buffer an unbounded line; JSON string escaping can inflate a
// payload well past its raw size, so the cap keeps headroom for the envelope.
const HC_MAX_LINE_BYTES: usize = 20 * 1024 * 1024;
/// Chunk size for reading one reply; a reply is never read byte-at-a-time.
const HC_READ_CHUNK_BYTES: usize = 8 * 1024;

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
/// Bounded budget for the single launch-acceptance `terminal.get` reread.
const CORE_LAUNCH_REREAD_TIMEOUT: Duration = Duration::from_secs(3);
/// Bounded budget, line count, and byte cap for the refusal tail.
const CORE_LAUNCH_TAIL_TIMEOUT: Duration = Duration::from_secs(2);
const CORE_LAUNCH_TAIL_LINES: usize = 20;
const CORE_LAUNCH_TAIL_MAX_BYTES: usize = 8 * 1024;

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
    pub xdg_runtime_dir: Option<PathBuf>,
    pub xdg_state_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl EnvOverrides {
    pub fn from_process() -> Result<Self, String> {
        Ok(Self {
            runtime_backend: optional_unicode_env(RUNTIME_BACKEND_ENV)?,
            hc_socket: std::env::var_os("HC_SOCKET").map(PathBuf::from),
            hc_session: std::env::var_os("HC_SESSION"),
            xdg_runtime_dir: process_xdg_runtime_dir(),
            xdg_state_home: std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            home: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from),
        })
    }
}

/// Resolve the runtime directory `hc` uses for Unix domain sockets.
///
/// Mirrors `hc` 0.1.23:
/// - Non-empty `XDG_RUNTIME_DIR` wins on Unix platforms (`<dir>/herdr-core/<session>.sock`).
/// - On Linux, when `XDG_RUNTIME_DIR` is unset or empty, `/run/user/<euid>` is used if
///   that directory exists (`is_dir()`).
/// - Otherwise returns `None`, so the caller falls back to the state directory
///   (`<XDG_STATE_HOME|HOME/.local/state>/herdr-core/<session>/<session>.sock`).
fn process_xdg_runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    #[cfg(target_os = "linux")]
    {
        linux_run_user_runtime_dir(
            Path::new("/run/user"),
            u64::from(hc_current_effective_uid()),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_run_user_runtime_dir(run_user_root: &Path, uid: u64) -> Option<PathBuf> {
    let candidate = run_user_root.join(uid.to_string());
    candidate.is_dir().then_some(candidate)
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
                "{RUNTIME_BACKEND_ENV} is empty; set 'tui', 'herdr-core', or 'none', or unset it"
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
    } else if backend == RuntimeBackend::None {
        None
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
    if let Some(xdg_runtime_dir) = &env.xdg_runtime_dir
        && !xdg_runtime_dir.as_os_str().is_empty()
    {
        return Ok(xdg_runtime_dir
            .join("herdr-core")
            .join(format!("{session}.sock")));
    }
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
            "cannot resolve herdr-core socket path: set runtime.herdr_core_socket, HC_SOCKET, XDG_RUNTIME_DIR, XDG_STATE_HOME, or HOME"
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
    /// `hello.methods` contains `terminal.get`. Public `herdr_prompt` reads
    /// baseline terminal state/turn/identity before dispatching `terminal.send`.
    pub terminal_get: bool,
    pub terminal_send: bool,
    pub machine_exec: bool,
    pub file_read: bool,
    pub file_write: bool,
    pub file_edit: bool,
    pub fs_list_grep_image_patch: bool,
    /// `hello.methods` contains `terminal.list`. Public file tools (read and
    /// write/edit/patch), read-only `herdr_git`, and runtime-executed `herdr_exec*`
    /// use that listing as topology; they never call `file.*`, `machine.exec`, or
    /// `terminal.run/read/kill`.
    pub terminal_list: bool,
    /// `hello.methods` contains `doc.get`. `herdr_exec` reads the Core-bound
    /// `herdr-app` layout document on the same admitted endpoint to resolve
    /// public workspace membership without consulting terminal labels.
    pub doc_get: bool,
    pub structured_git: bool,
    pub events_subscribe: bool,
    pub fenced_idempotent_prompt: bool,
}

impl RuntimeCapabilities {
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
            terminal_get: methods.contains("terminal.get"),
            terminal_send: methods.contains("terminal.send"),
            machine_exec: methods.contains("machine.exec"),
            file_read: methods.contains("file.read"),
            file_write: methods.contains("file.write"),
            file_edit: methods.contains("file.edit"),
            fs_list_grep_image_patch: false,
            terminal_list: methods.contains("terminal.list"),
            doc_get: methods.contains("doc.get"),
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
            "terminal_get": self.terminal_get,
            "terminal_send": self.terminal_send,
            "machine_exec": self.machine_exec,
            "file_read": self.file_read,
            "file_write": self.file_write,
            "file_edit": self.file_edit,
            "fs_list_grep_image_patch": self.fs_list_grep_image_patch,
            "terminal_list": self.terminal_list,
            "doc_get": self.doc_get,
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
            "herdr_fs_read" | "herdr_fs_list" | "herdr_fs_grep" | "herdr_fs_image"
            | "herdr_fs_write" | "herdr_fs_edit" | "herdr_fs_patch" | "herdr_git"
            | "herdr_exec_start" | "herdr_exec_read" | "herdr_exec_kill" => {
                ("terminal_list", self.terminal_list)
            }
            "herdr_exec" => {
                if !self.terminal_list {
                    ("terminal_list", false)
                } else {
                    ("doc_get", self.doc_get)
                }
            }
            "herdr_prompt" => {
                if !self.terminal_get {
                    ("terminal_get", false)
                } else {
                    ("terminal_send", self.terminal_send)
                }
            }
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
struct HerdrCoreSessionDetail {
    detail: &'static str,
    socket_path: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HerdrCoreError {
    pub code: String,
    pub kind: Option<String>,
    pub message: String,
    session_detail: Option<Box<HerdrCoreSessionDetail>>,
    before_write: bool,
}

impl HerdrCoreError {
    fn new(code: impl Into<String>, kind: Option<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            kind,
            message: message.into(),
            session_detail: None,
            before_write: false,
        }
    }

    fn mark_before_write(mut self) -> Self {
        self.before_write = true;
        self
    }

    fn with_session_detail(mut self, detail: &'static str, socket_path: &Path) -> Self {
        self.session_detail = Some(Box::new(HerdrCoreSessionDetail {
            detail,
            socket_path: socket_path.to_string_lossy().into_owned(),
        }));
        self
    }

    pub fn detail(&self) -> Option<&'static str> {
        self.session_detail.as_deref().map(|info| info.detail)
    }

    pub fn socket_path(&self) -> Option<&str> {
        self.session_detail
            .as_deref()
            .map(|info| info.socket_path.as_str())
    }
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
        let phase = if error.before_write
            || error.code == "encode_error"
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

    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn handshake(&self) -> Result<HerdrCoreHello, HerdrCoreError> {
        self.with_negotiated_session(|hello, _stream| Ok(hello))
    }

    fn handshake_with_phase(&self) -> Result<(HerdrCoreHello, Option<i32>), HcSessionFailure> {
        self.with_negotiated_session_budget_with_phase(
            self.timeout,
            true,
            |hello, peer_pid, _stream| Ok((hello, peer_pid)),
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
                let mut payload = json!({
                    "ok": false,
                    "code": failure.error.code,
                    "message": failure.error.message,
                    "runtime_backend": RuntimeBackend::HerdrCore.as_str(),
                    "fallback_allowed": false,
                    "retryable": false,
                    "delivery_state": "not_delivered",
                });
                if let Some(object) = payload.as_object_mut() {
                    if let Some(detail) = failure.error.detail() {
                        object.insert("detail".to_owned(), json!(detail));
                    }
                    if let Some(socket_path) = failure.error.socket_path() {
                        object.insert("socket_path".to_owned(), json!(socket_path));
                    }
                }
                payload
            })?;
        RuntimeCapabilities::from_herdr_core_methods(&hello.methods)
            .check_public_tool(tool_name)?;
        self.admitted_hello = Some(hello);
        self.admitted_peer_pid = peer_pid;
        Ok(())
    }

    /// Fresh `terminal.list` for project-root topology.
    ///
    /// `all` is false so finished terminals stay out of the default page, and
    /// no label filter is sent. The caller still drops anything that is not
    /// a positively local live terminal. This never calls `file.*`.
    pub fn list_terminals_for_topology(&self) -> Result<Value, Value> {
        let timeout = self.timeout;
        self.with_negotiated_session_budget_with_phase(
            timeout,
            false,
            |hello, _peer_pid, stream| {
                hc_require_method(&hello, "terminal.list")
                    .map_err(HcSessionFailure::pre_business)?;
                rpc_call_line(
                    stream,
                    &self.socket_path,
                    "terminal.list",
                    json!({"all": false}),
                    timeout,
                )
                .map_err(HcSessionFailure::business_transport)
            },
        )
        .map_err(|failure| {
            herdr_core_error_json(
                &failure.error,
                "terminal.list",
                hc_delivery_state(&failure.error, failure.phase),
            )
        })
    }

    /// Fresh `terminal.list` plus the Core-bound `herdr-app` layout document
    /// for `herdr_exec` workspace membership, fetched over one negotiated
    /// session on the single admitted local Core endpoint. Never calls
    /// `terminal.run`, `machine.exec`, or `file.*`, and never widens the raw
    /// `herdr_call` forwarding allowlist.
    pub fn list_terminals_and_workspace_layout(&self) -> Result<(Value, Value), Value> {
        let timeout = self.timeout;
        self.with_negotiated_session_budget_with_phase(
            timeout,
            false,
            |hello, _peer_pid, stream| {
                hc_require_method(&hello, "terminal.list")
                    .map_err(HcSessionFailure::pre_business)?;
                hc_require_method(&hello, "doc.get").map_err(HcSessionFailure::pre_business)?;
                let listed = rpc_call_line(
                    stream,
                    &self.socket_path,
                    "terminal.list",
                    json!({"all": false}),
                    timeout,
                )
                .map_err(HcSessionFailure::business_transport)?;
                let layout_doc = rpc_call_line(
                    stream,
                    &self.socket_path,
                    "doc.get",
                    json!({"name": "herdr-app"}),
                    timeout,
                )
                .map_err(HcSessionFailure::business_transport)?;
                Ok((listed, layout_doc))
            },
        )
        .map_err(|failure| {
            herdr_core_error_json(
                &failure.error,
                "herdr_exec",
                hc_delivery_state(&failure.error, failure.phase),
            )
        })
    }

    pub fn probe_status(&self) -> Result<HerdrCoreSessionReport, HerdrCoreError> {
        let call_timeout = self.timeout;
        self.with_negotiated_session(|hello, stream| {
            let capabilities = RuntimeCapabilities::from_herdr_core_methods(&hello.methods);
            if !capabilities.server_status {
                return Err(HerdrCoreError::new(
                    "runtime_capability_unsupported",
                    None,
                    "herdr-core hello did not advertise server.status",
                ));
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
            Err(error) => {
                let mut payload = json!({
                    "ok": false,
                    "backend": "herdr-core",
                    "socket_path": self.socket_path().to_string_lossy(),
                    "code": error.code,
                    "kind": error.kind,
                    "message": error.message,
                });
                if let Some(detail) = error.detail()
                    && let Some(object) = payload.as_object_mut()
                {
                    object.insert("detail".to_owned(), json!(detail));
                }
                payload
            }
        }
    }

    fn inspect_terminals_with_phase(&self) -> Result<Value, HcSessionFailure> {
        let call_timeout = self.timeout;
        self.with_negotiated_session_budget_with_phase(
            call_timeout,
            false,
            |hello, _peer_pid, stream| {
                let capabilities = RuntimeCapabilities::from_herdr_core_methods(&hello.methods);
                if !capabilities.server_status {
                    return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                        "runtime_capability_unsupported",
                        None,
                        "herdr-core did not advertise server.status in hello.methods",
                    )));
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
        let deadline = Instant::now() + call_timeout;
        self.with_negotiated_session_deadline_with_phase(
            deadline,
            call_timeout,
            hello_is_operation,
            |hello, peer_pid, stream, _deadline| op(hello, peer_pid, stream),
        )
    }

    fn with_negotiated_session_deadline_with_phase<T>(
        &self,
        deadline: Instant,
        call_timeout: Duration,
        hello_is_operation: bool,
        op: impl FnOnce(
            HerdrCoreHello,
            Option<i32>,
            &mut HcSocketStream,
            Instant,
        ) -> Result<T, HcSessionFailure>,
    ) -> Result<T, HcSessionFailure> {
        let connect_budget = deadline.saturating_duration_since(Instant::now());
        if connect_budget.is_zero() {
            return Err(HcSessionFailure::pre_business(
                hc_deadline_exceeded(&self.socket_path, call_timeout)
                    .mark_before_write()
                    .with_session_detail("connect_failed", &self.socket_path),
            ));
        }
        // The pathname fingerprint is advisory and can be replaced between
        // this stat and connect. Compare it before attempting connect; the
        // kernel peer PID can only be checked on the connected socket.
        #[cfg(unix)]
        let expected_peer_pid = if let Some((pid, dev, ino)) = self.pre_hello_expected_target {
            if self.listener_node_fingerprint() != Some((dev, ino)) {
                return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                    "herdr_core_target_changed",
                    Some("core_target_changed".to_owned()),
                    "the configured Core listener socket node changed before connect",
                )));
            }
            Some(pid)
        } else {
            None
        };
        let mut stream = connect_hc_socket(&self.socket_path, connect_budget)
            .map_err(HcSessionFailure::pre_business)?;
        // Query and verify OS peer PID before writing the first `hello` byte on
        // every Unix connection — including unconditional first admission — so
        // an unverified peer never receives `hello` (#768 open question 4).
        #[cfg(unix)]
        let peer_pid = Some(
            hc_peer_pid(&stream, &self.socket_path)
                .map_err(|error| error.with_session_detail("connect_failed", &self.socket_path))
                .map_err(HcSessionFailure::pre_business)?,
        );
        #[cfg(not(unix))]
        let peer_pid: Option<i32> = None;

        #[cfg(unix)]
        if let Some(expected_pid) = expected_peer_pid
            && peer_pid != Some(expected_pid.get())
        {
            return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                "herdr_core_target_changed",
                Some("core_target_changed".to_owned()),
                "the connected Core peer PID differs from the expected target before admission hello",
            )));
        }
        #[cfg(unix)]
        if let Some(admitted_pid) = self.admitted_peer_pid
            && peer_pid != Some(admitted_pid)
        {
            return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                "herdr_core_target_changed",
                Some("core_target_changed".to_owned()),
                "the OS-verified Core peer process changed after public tool admission",
            )));
        }
        let hello_raw = rpc_call_line_with_deadline(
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
            deadline,
            call_timeout,
        )
        .map_err(|error| {
            let error = error.with_session_detail("handshake_failed", &self.socket_path);
            if hello_is_operation {
                HcSessionFailure::business_transport(error)
            } else {
                HcSessionFailure::pre_business(error)
            }
        })?;
        let hello = parse_hello_result(&hello_raw).map_err(|error| {
            let error = error.with_session_detail("handshake_failed", &self.socket_path);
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
            return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                "herdr_core_identity_changed",
                Some("core_identity_changed".to_owned()),
                "herdr-core hello identity changed after public tool admission; refusing to use a different Core connection",
            )));
        }
        op(hello, peer_pid, &mut stream, deadline)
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
                return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                    "human_boundary_prohibited",
                    None,
                    "terminal.send force=true is prohibited (human boundary)",
                )));
            }
            return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                "herdr_core_method_prohibited",
                None,
                message,
            )));
        }
        let call_timeout = self.timeout;
        self.with_negotiated_session_budget_with_phase(
            call_timeout,
            false,
            |hello, _peer_pid, stream| {
                if !hello.methods.contains(method) {
                    return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                        "runtime_capability_unsupported",
                        None,
                        format!("herdr-core hello.methods did not advertise '{method}'"),
                    )));
                }
                rpc_call_line(stream, &self.socket_path, method, params, call_timeout)
                    .map_err(HcSessionFailure::business_transport)
            },
        )
    }
}

fn hc_require_method(hello: &HerdrCoreHello, method: &str) -> Result<(), HerdrCoreError> {
    if hello.methods.contains(method) {
        return Ok(());
    }
    Err(HerdrCoreError::new(
        "runtime_capability_unsupported",
        None,
        format!("herdr-core hello.methods did not advertise '{method}'"),
    ))
}

/// Global readonly gate (`HERDR_MCP_READONLY=1`) shared with every other mutating
/// surface, applied before any socket work so a refusal never reaches `hc`.
fn hc_mutation_guard(action: &str) -> Result<(), HerdrCoreError> {
    crate::mutation::check_global(action).map_err(|refusal| {
        HerdrCoreError::new(
            "readonly_mode",
            Some("readonly_mode".to_owned()),
            refusal
                .get("hint")
                .and_then(Value::as_str)
                .unwrap_or("all mutating operations are disabled"),
        )
    })
}

/// The single herdr-core `hello` parser.
///
/// Endpoint identity is `core.id` (nested under `core`); the adapter, the
/// runtime probe and `core_terminal`'s Core RPC session all agree through this
/// one function so they can never disagree on which endpoint they talk to.
pub(crate) fn parse_hello_result(raw: &Value) -> Result<HerdrCoreHello, HerdrCoreError> {
    let generation_u64 = raw
        .get("generation")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            HerdrCoreError::new(
                "parse_error",
                None,
                "herdr-core hello response missing integer generation",
            )
        })?;
    let generation = u32::try_from(generation_u64).map_err(|_| {
        HerdrCoreError::new(
            "unsupported_generation",
            None,
            format!("herdr-core protocol generation {generation_u64} out of range"),
        )
    })?;
    if generation != HERDR_CORE_PROTOCOL_GENERATION {
        return Err(HerdrCoreError::new(
            "unsupported_generation",
            Some("unsupported_generation".to_owned()),
            format!(
                "herdr-core reported protocol generation {generation}, expected {HERDR_CORE_PROTOCOL_GENERATION}"
            ),
        ));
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
        return Err(HerdrCoreError::new(
            "herdr_core_framed_unsupported",
            Some("framed_unsupported".to_owned()),
            "herdr-core switched this connection to framed mode; herdr-mcp only speaks newline-delimited JSON-RPC",
        ));
    }
    let methods = raw
        .get("methods")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            HerdrCoreError::new(
                "parse_error",
                None,
                "herdr-core hello response missing methods[]",
            )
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
#[allow(clippy::large_enum_variant)]
pub enum PublicToolRoute {
    Tui(RuntimeBackendSelection),
    HerdrCore(HerdrCoreClient, RuntimeBackendSelection),
    None(RuntimeBackendSelection),
}

impl PublicToolRoute {
    pub fn herdr_core_client(&self) -> Option<&HerdrCoreClient> {
        match self {
            Self::Tui(_) | Self::None(_) => None,
            Self::HerdrCore(client, _) => Some(client),
        }
    }

    pub fn selection(&self) -> &RuntimeBackendSelection {
        match self {
            Self::Tui(selection) | Self::HerdrCore(_, selection) | Self::None(selection) => {
                selection
            }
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

    /// Read the pinned config file without mutating or migrating it.
    pub(crate) fn read_only_config(&self) -> Result<crate::config::Config, String> {
        crate::config::Config::read_only_for_instance(&self.config_file, &self.instance)
            .map(|(config, _)| config)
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
        RuntimeBackend::None => match none_public_tool_route(tool_name) {
            Some(NonePublicToolRoute::WorkstationLocal) => {
                Ok(PublicToolRoute::None(selection.clone()))
            }
            Some(NonePublicToolRoute::BlockedOnBackend) | None => {
                Err(terminal_runtime_not_configured_error(tool_name))
            }
        },
        RuntimeBackend::HerdrCore => {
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
                    let session_detail = object
                        .get("detail")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let socket_path = object
                        .get("socket_path")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(detail) = session_detail {
                        object.insert("failure_phase".to_owned(), json!("herdr_core_session"));
                        let message = match socket_path.as_deref() {
                            Some(socket) => format!(
                                "the selected herdr-core backend cannot establish a session for '{tool_name}' ({detail}, socket={socket}); no TUI fallback is allowed"
                            ),
                            None => format!(
                                "the selected herdr-core backend cannot establish a session for '{tool_name}' ({detail}); no TUI fallback is allowed"
                            ),
                        };
                        object.insert("message".to_owned(), json!(message));
                    } else {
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
                }
                rejection
            });
            capability_check?;
            if let Some(expected_raw) = expected_target.and_then(Value::as_str)
                && client.admitted_target_ref().as_deref() != Some(expected_raw)
            {
                return Err(json!({
                    "ok": false,
                    "code": "herdr_core_target_changed",
                    "operation": tool_name,
                    "runtime_backend": selection.backend.as_str(),
                    "fallback_allowed": false,
                    "retryable": false,
                    "delivery_state": "not_delivered",
                    "failure_phase": "backend_target",
                    "message": "the Core listener target differs from expected_core_target; the request was not delivered",
                }));
            }
            // A capability name in `hello` is necessary, never sufficient: these
            // tools still read the live TUI snapshot, so admitting them would
            // silently run on the TUI runtime the operator did not select.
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

/// Phase 2 slice 1 (#768 / #950): the complete `herdr-core` public route table
/// for the frozen 18-tool catalog.
///
/// Every frozen tool is classified here, so a new tool can never become
/// servable by falling through a lookup. File tools (read and write/edit/patch)
/// and read-only `herdr_git` are served by this runtime from the admitted Core
/// terminal list. The refusal reason and the mutation attribute stay separate:
/// a read-only tool can be refused without being classified as mutating, and
/// every servable mutating route stays explicitly distinct from read-only
/// routes.
///
/// #936 refused Core exec because `hc terminal.run` creates a pty terminal
/// (`t7`, a name, or `machine/t7`) in a single address namespace that also holds
/// every unrelated agent terminal, and `hc` exposes no runtime-scoped session
/// id, no ownership marker, no byte cursor and no agent/repo binding: a
/// caller-supplied `session_id` is indistinguishable from another agent's
/// terminal address, so forwarding it would disclose or kill work herdr-mcp
/// does not own. C3 preserves that reasoning but replaces the refusal: the
/// `herdr_exec*` routes now run in this process with their own session ids,
/// byte cursors and ownership records, so Core is still never asked to run
/// `terminal.run`/`machine.exec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CorePublicRouteKind {
    /// Served on the selected backend. Read-only. File, read-only Git, and
    /// `herdr_exec_read` run in this runtime; the admitted client only
    /// supplies `terminal.list`.
    ServableReadOnly,
    /// Served in this runtime from Core `terminal.list` topology (and Core's
    /// `herdr-app` layout doc for `herdr_exec`) or via `prompt.rs` task-tracked
    /// explicit Core agent dispatch (`herdr_prompt`, using `terminal.get` +
    /// `terminal.send`) with the runtime's root-lease, readonly, busy-agent,
    /// protected-root refusal, secret-path, target-binding, and durable
    /// idempotency gates. Never forwards to `hc` `file.write`/`file.edit`,
    /// `machine.exec`, or `terminal.run/kill`.
    ServableMutating,
    /// Implemented on the TUI snapshot/socket only (since).
    TuiRouted,
    /// Local skill documents: refused by the local-method gate in `mcp.rs`.
    LocalMethodUnsupported,
}

/// One classified Core route: the refusal reason plus whether the TUI
/// implementation can mutate state. `requires_root_lease()` is true only for
/// routes that really mutate, so the read-only file route is never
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
    /// the slice-1 invariant test; the production gate is the separate
    /// `core_execution_route` classification that `mcp.rs` applies before
    /// dispatch.
    #[cfg(test)]
    pub const fn mutates(self) -> bool {
        self.mutates
    }

    /// Routes that need a Core-side root lease before executing. Only
    /// genuinely mutating routes, and the gate is implemented: `mcp.rs` takes
    /// the root mutation lease for every `CoreExecutionRoute::Mutating` tool
    /// before dispatch.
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
        // Servable and read-only. File, read-only Git, and exec-read tools
        // execute in this runtime; Core supplies cwd topology via
        // `terminal.list` and is never asked to read files, run git, or read
        // unrelated terminals.
        "herdr_methods" | "herdr_inspect" | "herdr_call" | "herdr_fs_read" | "herdr_fs_list"
        | "herdr_fs_grep" | "herdr_fs_image" | "herdr_git" | "herdr_exec_read" => {
            (Kind::ServableReadOnly, false)
        }
        // Servable runtime-executed mutations using Core `terminal.list` (and
        // Core-bound `herdr-app` layout doc for `herdr_exec`) plus the
        // runtime's root-lease, readonly, busy-agent, protected-root refusal,
        // secret-path, and durable idempotency gates, plus C4 task-tracked
        // `herdr_prompt` on explicitly addressed Core agents (`terminal.get` +
        // `terminal.send`). Never calls `hc` `file.write`/`file.edit`,
        // `machine.exec`, or `terminal.run/kill`.
        "herdr_fs_write" | "herdr_fs_edit" | "herdr_fs_patch" | "herdr_exec"
        | "herdr_exec_start" | "herdr_exec_kill" | "herdr_prompt" => (Kind::ServableMutating, true),
        // Still TUI snapshot/socket only.
        "herdr_since" => (Kind::TuiRouted, false),
        "herdr_skill" => (Kind::LocalMethodUnsupported, false),
        _ => return None,
    };
    Some(CorePublicRoute::new(kind, mutates))
}

/// Tools whose twenty-tool catalog projection is policy-refused on `herdr-core`
/// before backend capability negotiation, derived from the single route table.
/// After C4 every remaining non-servable tool (`herdr_since`, `herdr_skill`) is
/// refused by its TUI-routed or local-method gate rather than a pre-connect
/// policy block.
fn herdr_core_policy_blocked_tools() -> Vec<&'static str> {
    Vec::new()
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

/// Stable refusal code when `runtime.backend` is `none` and a caller invokes a
/// pane/workspace/agent/PTY operation.
pub const TERMINAL_RUNTIME_NOT_CONFIGURED_CODE: &str = "terminal_runtime_not_configured";

pub fn terminal_runtime_not_configured_error(operation: &str) -> Value {
    json!({
        "ok": false,
        "code": TERMINAL_RUNTIME_NOT_CONFIGURED_CODE,
        "operation": operation,
        "runtime_backend": RuntimeBackend::None.as_str(),
        "delivery_state": "not_delivered",
        "fallback_allowed": false,
        "retryable": false,
        "message": "No terminal runtime is configured. Install Herdr and set runtime.backend=tui, or configure herdr-core explicitly.",
    })
}

/// Local methods whose implementation genuinely depends on a live Herdr TUI
/// runtime (pane/session/exec/snapshot topology).
///
/// Shared by `method_requires_terminal_runtime` (`none` backend refusal) and
/// `herdr_core_local_method_refusal` (`herdr-core` `tui_backend_isolation`).
pub fn method_requires_tui_runtime(normalized: &str) -> bool {
    normalized.starts_with("herdr_mcp.agent.task.")
        || matches!(
            normalized,
            crate::codex_history::RESUME_METHOD
                | crate::codex_history::LIST_METHOD
                | crate::codex_history::READ_METHOD
                | crate::progressive_skills::EXEC_WAIT_METHOD
                | crate::progressive_skills::WORK_PICKUP_METHOD
                | "artifact.import"
                | crate::progressive_skills::GITHUB_STATUS_METHOD
                | crate::progressive_skills::CLEANUP_PREVIEW_METHOD
        )
}

/// Positive classification: returns `true` iff `herdr_call` for `method`
/// requires a configured terminal runtime (`tui` or `herdr-core`).
///
/// Non-local methods (outside `herdr_mcp.*`, `continuity.*`, `work_memory.*`,
/// `artifact.*`) are raw Herdr TUI/Core RPCs and require a terminal runtime.
/// Within local namespaces, TUI-dependent methods
/// (`method_requires_tui_runtime`), `herdr_mcp.core.*`, and
/// `herdr_mcp.terminal.*` require a terminal runtime.
pub fn method_requires_terminal_runtime(method: &str) -> bool {
    let normalized = method.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return true;
    }
    if method_requires_tui_runtime(&normalized)
        || normalized.starts_with("herdr_mcp.core.")
        || crate::progressive_skills::is_terminal_namespace_method(&normalized)
    {
        return true;
    }
    !(normalized.starts_with("herdr_mcp.")
        || normalized.starts_with("continuity.")
        || normalized.starts_with("work_memory.")
        || normalized.starts_with("artifact."))
}

/// Returns true only when `terminals` has registered tmux/rex endpoints AND
/// `params` explicitly points to one of them (never implicit/bare fallback).
pub fn explicit_registered_tmux_or_rex_target(
    terminals: &crate::config::TerminalsConfig,
    params: &Value,
) -> bool {
    if terminals.tmux.is_empty() && terminals.rex.is_empty() {
        return false;
    }
    let Some(object) = params.as_object() else {
        return false;
    };
    if let Some(alias) = object
        .get("backend_instance")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return terminals.tmux.contains_key(alias) || terminals.rex.contains_key(alias);
    }
    if let Some(target) = object.get("target").and_then(Value::as_str).map(str::trim) {
        if target.starts_with("tmux:") {
            return !terminals.tmux.is_empty();
        }
        if target.starts_with("rex:") {
            return !terminals.rex.is_empty();
        }
    }
    if let Some(terminal_ref) = object
        .get("terminal_ref")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        if terminal_ref.starts_with("tmux_ref_v1|") {
            return !terminals.tmux.is_empty();
        }
        if terminal_ref.starts_with("rex_ref_v1|") {
            return !terminals.rex.is_empty();
        }
    }
    false
}

/// Single admission decision for `RuntimeBackend::None` terminal requests:
/// registered tmux/rex endpoints (plus a bare `list`/`search` fan-out) stay
/// servable; built-in selections, unregistered aliases, unselected verbs and a
/// `terminal_runtime_not_configured_error`-shaped empty inventory do not.
pub fn none_terminal_endpoint_admission(
    terminals: &crate::config::TerminalsConfig,
    method: &str,
    params: &Value,
) -> Result<(), Value> {
    use crate::progressive_skills as ps;
    let text = |key: &str| params.get(key).and_then(Value::as_str).map(str::trim);
    let builtin = text("backend_instance").is_some_and(|alias| {
        alias == crate::core_terminal::CORE_BUILTIN_ALIAS
            || alias == crate::tui_terminal::TUI_BUILTIN_ALIAS
    }) || text("target")
        .is_some_and(|target| target.starts_with("core:") || target.starts_with("tui:"))
        || text("terminal_ref").is_some_and(|reference| {
            reference.starts_with(crate::core_terminal::CORE_REF_PREFIX)
                || reference.starts_with(crate::tui_terminal::TUI_REF_PREFIX)
        });
    let verb = ps::is_terminal_readonly_method(method) || ps::is_terminal_write_method(method);
    if builtin || !verb {
        return Err(terminal_runtime_not_configured_error(method));
    }
    if explicit_registered_tmux_or_rex_target(terminals, params) {
        return Ok(());
    }
    let bare = matches!(
        method,
        ps::TERMINAL_LIST_METHOD | ps::TERMINAL_SEARCH_METHOD
    ) && ![
        "target",
        "terminal_ref",
        "backend_instance",
        "expected_generation",
    ]
    .iter()
    .any(|key| params.get(*key).is_some_and(|value| !value.is_null()));
    if bare && (!terminals.tmux.is_empty() || !terminals.rex.is_empty()) {
        Ok(())
    } else {
        Err(terminal_runtime_not_configured_error(method))
    }
}

/// Namespace admission decision for `RuntimeBackend::None` `herdr_mcp.terminal.*`
/// requests: built-in `core`/`tui` selections, registered `tmux`/`rex` endpoints,
/// bare `list`/`search` fan-out, and bare `terminal.run` (declarative selection)
/// are admitted to `terminal_router`; unregistered aliases, bare single-object
/// verbs, and non-terminal methods fail closed with `terminal_runtime_not_configured`.
pub fn none_terminal_namespace_admission(
    terminals: &crate::config::TerminalsConfig,
    method: &str,
    params: &Value,
) -> Result<(), Value> {
    use crate::progressive_skills as ps;
    let text = |key: &str| params.get(key).and_then(Value::as_str).map(str::trim);
    let verb = ps::is_terminal_readonly_method(method) || ps::is_terminal_write_method(method);
    if !verb {
        return Err(terminal_runtime_not_configured_error(method));
    }
    let builtin = text("backend_instance").is_some_and(|alias| {
        alias == crate::core_terminal::CORE_BUILTIN_ALIAS
            || alias == crate::tui_terminal::TUI_BUILTIN_ALIAS
    }) || text("target")
        .is_some_and(|target| target.starts_with("core:") || target.starts_with("tui:"))
        || text("terminal_ref").is_some_and(|reference| {
            reference.starts_with(crate::core_terminal::CORE_REF_PREFIX)
                || reference.starts_with(crate::tui_terminal::TUI_REF_PREFIX)
        });
    if builtin || explicit_registered_tmux_or_rex_target(terminals, params) {
        return Ok(());
    }
    let bare = matches!(
        method,
        ps::TERMINAL_LIST_METHOD | ps::TERMINAL_SEARCH_METHOD | ps::TERMINAL_RUN_METHOD
    ) && ![
        "target",
        "terminal_ref",
        "backend_instance",
        "expected_generation",
    ]
    .iter()
    .any(|key| params.get(*key).is_some_and(|value| !value.is_null()));
    if bare {
        Ok(())
    } else {
        Err(terminal_runtime_not_configured_error(method))
    }
}

/// Servability of one `herdr_methods` row under `none`: shared admission first, then
/// each registered alias against its own provider capability matrix.
pub fn none_terminal_method_servable(
    method: &str,
    terminals: Option<&crate::config::TerminalsConfig>,
) -> bool {
    use crate::config::TerminalBackendKind;
    let (Some(terminals), Some(capability)) =
        (terminals, method.strip_prefix("herdr_mcp.terminal."))
    else {
        return false;
    };
    // A bare fan-out carries no selector, so the shared decision alone settles it.
    if none_terminal_endpoint_admission(terminals, method, &json!({})).is_ok() {
        return true;
    }
    [
        (TerminalBackendKind::Tmux, &terminals.tmux, &terminals.rex),
        (TerminalBackendKind::Rex, &terminals.rex, &terminals.tmux),
    ]
    .into_iter()
    .any(|(kind, endpoints, other)| {
        crate::terminal_router::provider_supports(kind, capability)
            && endpoints
                .keys()
                .filter(|alias| !other.contains_key(*alias))
                .any(|alias| {
                    none_terminal_endpoint_admission(
                        terminals,
                        method,
                        &json!({"backend_instance": alias.clone()}),
                    )
                    .is_ok()
                })
    })
}

/// Chokepoint for `herdr_call` methods under `RuntimeBackend::None`.
pub fn check_none_herdr_call_method(
    method: &str,
    params: &Value,
    terminals: Option<&crate::config::TerminalsConfig>,
) -> Result<(), Value> {
    if crate::pty_terminal::SUPPORTED
        && ((crate::progressive_skills::is_terminal_namespace_method(method)
            && crate::pty_terminal::selected(params))
            || method == crate::progressive_skills::TERMINAL_LIST_METHOD
                && params["backend_instance"].is_null())
    {
        return Ok(());
    }
    if !method_requires_terminal_runtime(method) {
        return Ok(());
    }
    match terminals {
        Some(terminals) => none_terminal_namespace_admission(terminals, method, params),
        None => Err(terminal_runtime_not_configured_error(method)),
    }
}

const NONE_PUBLIC_TOOLS: [&str; 18] = [
    "herdr_methods",
    "herdr_inspect",
    "herdr_call",
    "herdr_since",
    "herdr_fs_read",
    "herdr_fs_list",
    "herdr_fs_grep",
    "herdr_fs_image",
    "herdr_fs_edit",
    "herdr_fs_write",
    "herdr_fs_patch",
    "herdr_git",
    "herdr_exec_start",
    "herdr_exec_read",
    "herdr_exec_kill",
    "herdr_exec",
    "herdr_prompt",
    "herdr_skill",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonePublicToolRoute {
    WorkstationLocal,
    BlockedOnBackend,
}

/// Shared public-tool classifier for `RuntimeBackend::None`, used by both
/// request routing (`public_tool_route_for_selection`) and capability
/// discovery (`none_backend_methods`).
pub fn none_public_tool_route(tool_name: &str) -> Option<NonePublicToolRoute> {
    match tool_name {
        "herdr_methods" | "herdr_inspect" | "herdr_call" | "herdr_fs_read" | "herdr_fs_list"
        | "herdr_fs_grep" | "herdr_fs_image" | "herdr_fs_write" | "herdr_fs_edit"
        | "herdr_fs_patch" | "herdr_git" | "herdr_exec" | "herdr_exec_start"
        | "herdr_exec_read" | "herdr_exec_kill" => Some(NonePublicToolRoute::WorkstationLocal),
        "herdr_prompt" | "herdr_since" | "herdr_skill" => {
            Some(NonePublicToolRoute::BlockedOnBackend)
        }
        _ => None,
    }
}

/// `herdr_methods` under `none`: local non-pane registry + public-tool
/// capability catalog, never invoking Herdr CLI or Core socket. `terminals` is
/// the same inventory the request path admits from, so `herdr_mcp.terminal.*`
/// rows report servable exactly when that admission would serve them.
pub fn none_backend_methods(
    query: &str,
    terminals: Option<&crate::config::TerminalsConfig>,
) -> Value {
    let needle = query.trim().to_ascii_lowercase();
    let methods: Vec<Value> = crate::progressive_skills::local_method_schemas(query)
        .into_iter()
        .map(|mut schema| {
            let servable = schema
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|method| {
                    !method_requires_terminal_runtime(method)
                        || none_terminal_method_servable(method, terminals)
                        || crate::terminal_router::provider_methods(
                            crate::config::TerminalBackendKind::Core,
                        )
                        .contains(&method)
                        || crate::terminal_router::provider_methods(
                            crate::config::TerminalBackendKind::Tui,
                        )
                        .contains(&method)
                        || crate::pty_terminal::SUPPORTED
                            && crate::terminal_router::provider_methods(
                                crate::config::TerminalBackendKind::Pty,
                            )
                            .contains(&method)
                });
            if let Some(object) = schema.as_object_mut() {
                object.insert("route".to_owned(), json!("workstation_local"));
                object.insert("servable".to_owned(), json!(servable));
                object.insert("blocked_on_backend".to_owned(), json!(!servable));
                if !servable {
                    object.insert(
                        "required_capability".to_owned(),
                        json!(TERMINAL_RUNTIME_NOT_CONFIGURED_CODE),
                    );
                }
            }
            schema
        })
        .collect();
    let public_tools: Vec<Value> = NONE_PUBLIC_TOOLS
        .iter()
        .copied()
        .filter(|tool| needle.is_empty() || tool.to_ascii_lowercase().contains(&needle))
        .map(|tool| {
            let servable =
                none_public_tool_route(tool) == Some(NonePublicToolRoute::WorkstationLocal);
            let mut row = serde_json::Map::new();
            row.insert("tool".to_owned(), json!(tool));
            row.insert(
                "route".to_owned(),
                json!(if servable {
                    "workstation_local"
                } else {
                    "terminal_runtime"
                }),
            );
            row.insert("servable".to_owned(), json!(servable));
            row.insert("blocked_on_backend".to_owned(), json!(!servable));
            if !servable {
                row.insert(
                    "required_capability".to_owned(),
                    json!(TERMINAL_RUNTIME_NOT_CONFIGURED_CODE),
                );
            }
            Value::Object(row)
        })
        .collect();
    json!({
        "ok": true,
        "count": methods.len(),
        "methods": methods,
        "public_tools": public_tools,
        "source": "herdr_mcp_local_registry",
        "local_method_source": "herdr_mcp_local_registry",
        "runtime_backend": RuntimeBackend::None.as_str(),
        "terminal": "not_configured",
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
    // Shared TUI-runtime classifier plus the four snapshot-adjacent local
    // helpers (`skill.*`, `planning.advise`) that `herdr-core` keeps fenced
    // under `tui_backend_isolation` to preserve herdr-core observable behavior.
    if method_requires_tui_runtime(&normalized)
        || matches!(
            normalized.as_str(),
            crate::progressive_skills::LOCAL_LIST_METHOD
                | crate::progressive_skills::LOCAL_DESCRIBE_METHOD
                | crate::progressive_skills::LOCAL_LOAD_METHOD
                | crate::progressive_skills::PLANNING_ADVISE_METHOD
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
    let (hello, peer_pid) = match client.handshake_with_phase() {
        Ok(result) => result,
        Err(failure) => {
            return herdr_core_error_json(
                &failure.error,
                "herdr_methods",
                hc_delivery_state(&failure.error, failure.phase),
            );
        }
    };
    let mut target_client = client.clone();
    if target_client.admitted_peer_pid.is_none() {
        target_client.admitted_peer_pid = peer_pid;
    }
    let target_ref = target_client.advisory_target_ref(hello.core_id.as_deref());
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
            "target_ref": target_ref,
            "identity_scope": "advisory hello and Unix socket identity; not an authenticated or pinned process identity",
        },
    })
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
        if let Some(detail) = error.detail() {
            object.insert("detail".to_owned(), json!(detail));
        }
        if let Some(socket_path) = error.socket_path() {
            object.insert("socket_path".to_owned(), json!(socket_path));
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
    let mut payload = explicit_core_error_json(
        &failure.error.code,
        failure.error.kind.as_deref(),
        operation,
        failure.error.message.clone(),
        hc_delivery_state(&failure.error, failure.phase),
    );
    if let Some(object) = payload.as_object_mut() {
        if let Some(detail) = failure.error.detail() {
            object.insert("detail".to_owned(), json!(detail));
        }
        if let Some(socket_path) = failure.error.socket_path() {
            object.insert("socket_path".to_owned(), json!(socket_path));
        }
    }
    payload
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
    herdr_core_explicit_call_with_deadline(selection, admitted_core_client, method, params, None)
}

pub(crate) fn herdr_core_explicit_readonly_call_with_hello_methods(
    selection: &RuntimeBackendSelection,
    admitted_core_client: Option<&HerdrCoreClient>,
    method: &str,
    params: &Value,
) -> (Value, Option<BTreeSet<String>>) {
    let mut negotiated_methods = None;
    let resp = herdr_core_explicit_call_with_deadline_inner(
        selection,
        admitted_core_client,
        method,
        params,
        None,
        Some(&mut negotiated_methods),
    );
    (resp, negotiated_methods)
}

pub(crate) fn herdr_core_explicit_call_with_deadline(
    selection: &RuntimeBackendSelection,
    admitted_core_client: Option<&HerdrCoreClient>,
    method: &str,
    params: &Value,
    deadline: Option<Instant>,
) -> Value {
    herdr_core_explicit_call_with_deadline_inner(
        selection,
        admitted_core_client,
        method,
        params,
        deadline,
        None,
    )
}

fn herdr_core_explicit_call_with_deadline_inner(
    selection: &RuntimeBackendSelection,
    admitted_core_client: Option<&HerdrCoreClient>,
    method: &str,
    params: &Value,
    deadline: Option<Instant>,
    negotiated_methods_out: Option<&mut Option<BTreeSet<String>>>,
) -> Value {
    let _ = deadline;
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
                        return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                            "runtime_capability_unsupported",
                            None,
                            "herdr-core hello did not advertise server.status",
                        )));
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
                    if let Some(slot) = negotiated_methods_out {
                        *slot = Some(hello.methods.clone());
                    }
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
            let object = match validate_explicit_core_params_object(
                params,
                method,
                &["terminal", "expected_core_target"],
            ) {
                Ok(object) => object,
                Err(err) => return err,
            };
            let terminal = match validate_explicit_core_terminal_arg(object, method) {
                Ok(terminal) => terminal,
                Err(err) => return err,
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
                    hc_require_method(&hello, "terminal.get")
                        .map_err(HcSessionFailure::pre_business)?;
                    let mut c = client.clone();
                    c.admitted_peer_pid = peer_pid;
                    let target_ref = c.advisory_target_ref(hello.core_id.as_deref());
                    if let Some((expected_raw, _)) = expected_target
                        && target_ref.as_deref() != Some(expected_raw)
                    {
                        return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                            "herdr_core_target_changed",
                            Some("core_target_changed".to_owned()),
                            "the Core listener target differs from expected_core_target; terminal.get was not delivered",
                        )));
                    }
                    let raw = rpc_call_line(
                        stream,
                        &client.socket_path,
                        "terminal.get",
                        json!({"terminal": terminal}),
                        call_timeout,
                    )
                    .map_err(HcSessionFailure::business_transport)?;
                    if let Some(slot) = negotiated_methods_out {
                        *slot = Some(hello.methods);
                    }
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
            let call_deadline = match deadline {
                Some(explicit) => explicit.min(Instant::now() + call_timeout),
                None => Instant::now() + call_timeout,
            };
            match client.with_negotiated_session_deadline_with_phase(
                call_deadline,
                call_timeout,
                false,
                |hello, peer_pid, stream, deadline| {
                    hc_require_method(&hello, "terminal.send")
                        .map_err(HcSessionFailure::pre_business)?;
                    let mut c = client.clone();
                    c.admitted_peer_pid = peer_pid;
                    let target_ref = c.advisory_target_ref(hello.core_id.as_deref());
                    if let Some((expected_raw, _)) = expected_target
                        && target_ref.as_deref() != Some(expected_raw)
                    {
                        return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                            "herdr_core_target_changed",
                            Some("core_target_changed".to_owned()),
                            "the Core listener target differs from expected_core_target; terminal.send was not delivered",
                        )));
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
                    let raw = rpc_call_line_with_deadline(
                        stream,
                        &client.socket_path,
                        "terminal.send",
                        Value::Object(rpc_params),
                        deadline,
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

/// Shell program names. A template launch that leaves one of these in the
/// foreground never produced an agent.
const CORE_SHELL_PROGRAMS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "mksh",
    "ash",
    "csh",
    "tcsh",
    "nu",
    "xonsh",
    "pwsh",
    "powershell",
];

/// Lowercased basename of a program name or command string, with a login-shell
/// argv[0] leading `-` removed (`-zsh` -> `zsh`, `/usr/bin/fish -l` -> `fish`).
fn core_program_basename(name: &str) -> String {
    let first = name.split_whitespace().next().unwrap_or("");
    let base = first.rsplit('/').next().unwrap_or(first);
    base.trim_start_matches('-').to_ascii_lowercase()
}

fn core_foreground_is_shell(name: &str) -> bool {
    CORE_SHELL_PROGRAMS.contains(&core_program_basename(name).as_str())
}

/// Launch acceptance for a template spawn, judged from the `RunResult` (or the
/// refreshed `Terminal`) already in hand.
///
/// `first_message.sent=true` only proves `herdr-core` typed the task after the
/// template reported ready; the program itself can have exited at once and left
/// a shell behind. Returns the evidence object when the record does not prove a
/// live agent.
fn core_launch_agent_evidence(record: &Value) -> Option<Value> {
    let foreground = record.get("foreground").filter(|value| value.is_object());
    let foreground_name = foreground
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let status_app = record
        .pointer("/status/app")
        .and_then(Value::as_str)
        .filter(|app| !app.is_empty());
    // A program that named itself through OSC 7501 is a running agent: herdr-core
    // nulls the status once the program exits, so a live app name is positive
    // evidence even when a wrapper shell owns the foreground process group.
    if status_app.is_some() {
        return None;
    }
    let mut evidence = json!({
        "foreground": foreground.cloned().unwrap_or(Value::Null),
        "status_app": Value::Null,
        "reported": record.get("reported").and_then(Value::as_bool) == Some(true),
    });
    let Some(name) = foreground_name else {
        evidence["code"] = json!("core_launch_foreground_missing");
        evidence["detail"] =
            json!("herdr-core reports no foreground process for the spawned terminal");
        return Some(evidence);
    };
    if core_foreground_is_shell(name) {
        evidence["code"] = json!("core_launch_shell_foreground");
        evidence["detail"] = json!(format!(
            "the template program is gone; the foreground process is the shell '{name}'"
        ));
        evidence["foreground_name"] = json!(name);
        return Some(evidence);
    }
    // A live non-shell foreground is the template program itself; its first
    // OSC 7501 report may legitimately arrive later (wrappers can delay it), so a
    // missing `status.app` alone is not evidence of a failed launch.
    None
}

/// Bounded, redacted `terminal.read` tail for a `core_launch_not_an_agent`
/// refusal. ANSI/control stripping plus credential redaction; never raw secrets.
fn core_launch_terminal_tail(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    address: &str,
) -> Option<String> {
    let raw = rpc_call_line(
        stream,
        socket_path,
        "terminal.read",
        json!({ "terminal": address, "lines": CORE_LAUNCH_TAIL_LINES }),
        CORE_LAUNCH_TAIL_TIMEOUT,
    )
    .ok()?;
    let text = raw.get("text").and_then(Value::as_str)?;
    let stripped = crate::prompt::strip_ansi_and_control(text);
    let redacted = crate::work_capture::redact(&stripped);
    let tail = redacted
        .lines()
        .rev()
        .take(CORE_LAUNCH_TAIL_LINES)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let mut start = tail.len().saturating_sub(CORE_LAUNCH_TAIL_MAX_BYTES);
    while start < tail.len() && !tail.is_char_boundary(start) {
        start += 1;
    }
    let tail = &tail[start..];
    (!tail.trim().is_empty()).then(|| tail.to_owned())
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
                return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                    "runtime_capability_unsupported",
                    Some("runtime_capability_unsupported".to_owned()),
                    "herdr-core server does not advertise terminal.run keep (OSC 7577) support",
                )));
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
                    return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                        "template_not_found",
                        Some("template_not_found".to_owned()),
                        format!(
                            "herdr-core template '{}' was not found in templates.list",
                            input.template
                        ),
                    )));
                }
                Some(entry)
                    if entry
                        .get("error")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty()) =>
                {
                    let detail = entry["error"].as_str().unwrap_or("invalid template");
                    return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                        "invalid_template",
                        Some("invalid_template".to_owned()),
                        format!(
                            "herdr-core template '{}' is unusable: {detail}",
                            input.template
                        ),
                    )));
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
                return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                    "core_managed_terminal_limit_exceeded",
                    Some("core_managed_terminal_limit_exceeded".to_owned()),
                    format!(
                        "live herdr-mcp managed core terminals ({live_managed_count}) reached cap ({max_managed}); reclaim finished terminals before spawning another"
                    ),
                )));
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
                    HcSessionFailure::business_transport(HerdrCoreError::new(
                        "parse_error",
                        None,
                        "herdr-core terminal.run response missing terminal address",
                    ))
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
            // Launch acceptance: `first_message.sent=true` only proves herdr-core
            // typed the task after the template reported ready. The program can
            // still have exited at once, leaving a shell behind. Judge the
            // RunResult already in hand and allow exactly one bounded
            // `terminal.get` reread before refusing; never sleep, never poll,
            // never re-send.
            let mut accepted_snapshot = raw.clone();
            if first_sent {
                let mut evidence = core_launch_agent_evidence(&accepted_snapshot);
                if evidence.is_some()
                    && let Ok(fresh) = rpc_call_line(
                        stream,
                        &client.socket_path,
                        "terminal.get",
                        json!({ "terminal": address }),
                        CORE_LAUNCH_REREAD_TIMEOUT,
                    )
                {
                    accepted_snapshot = fresh;
                    // A reread `Terminal` keeps `first_message` only when it was
                    // not sent; carry the run's own record so the delivery and
                    // start evidence stay readable downstream.
                    if let Some(object) = accepted_snapshot.as_object_mut() {
                        object.insert("first_message".to_owned(), first_message.clone());
                    }
                    evidence = core_launch_agent_evidence(&accepted_snapshot);
                }
                if let Some(evidence) = evidence {
                    let evidence_code = evidence
                        .get("code")
                        .and_then(Value::as_str)
                        .unwrap_or("core_launch_not_an_agent")
                        .to_owned();
                    let mut refusal = json!({
                        "ok": false,
                        "code": "core_launch_not_an_agent",
                        "message": format!(
                            "managed terminal '{address}' was spawned from template '{}' and first_message was sent, but no agent is running (evidence: {evidence_code}); do not re-send, reclaim this terminal",
                            input.template
                        ),
                        "runtime": "herdr-core",
                        "runtime_backend": "herdr-core",
                        "terminal_ownership": "herdr_mcp_managed",
                        "fallback_allowed": false,
                        "retryable": false,
                        "spawned": true,
                        "delivery_state": "not_delivered",
                        "terminal": address,
                        "template": input.template,
                        "cwd": canonical_cwd.to_string_lossy(),
                        "keep": keep_value,
                        "first_message": first_message,
                        "launch_evidence": evidence,
                        "terminal_snapshot": accepted_snapshot,
                        "core": core_info,
                    });
                    if let Some(tail) =
                        core_launch_terminal_tail(stream, &client.socket_path, address)
                    {
                        refusal["terminal_tail"] = json!(tail);
                        refusal["terminal_tail_redacted"] = json!(true);
                    }
                    return Ok(refusal);
                }
            }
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
                "terminal_snapshot": accepted_snapshot,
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
                return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                    "terminal_not_managed",
                    Some("terminal_not_managed".to_owned()),
                    format!(
                        "refusing to reclaim terminal '{terminal}': missing {CORE_MANAGED_LABEL_KEY}={CORE_MANAGED_LABEL_VALUE} label"
                    ),
                )));
            }
            if let Some(expected_tid) = expected_task_id {
                let observed_tid = info
                    .pointer(&format!("/labels/{CORE_TASK_ID_LABEL_KEY}"))
                    .and_then(Value::as_str);
                if observed_tid != Some(expected_tid) {
                    return Err(HcSessionFailure::pre_business(HerdrCoreError::new(
                        "terminal_task_mismatch",
                        Some("terminal_task_mismatch".to_owned()),
                        format!(
                            "refusing to reclaim terminal '{terminal}': label {CORE_TASK_ID_LABEL_KEY} does not match task '{expected_tid}'"
                        ),
                    )));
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
            let mut payload = json!({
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
            });
            if let Some(object) = payload.as_object_mut() {
                if let Some(detail) = failure.error.detail() {
                    object.insert("detail".to_owned(), json!(detail));
                }
                if let Some(socket_path) = failure.error.socket_path() {
                    object.insert("socket_path".to_owned(), json!(socket_path));
                }
            }
            payload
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
            if selection.backend == RuntimeBackend::None
                && let Some(obj) = base.as_object_mut()
            {
                obj.insert("terminal".to_owned(), json!("not_configured"));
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
    let stream = connect_unix_stream_with_timeout(socket_path, timeout).map_err(|error| {
        let detail = if error.kind() == std::io::ErrorKind::NotFound {
            "socket_missing"
        } else {
            "connect_failed"
        };
        map_hc_io_error(error, socket_path).with_session_detail(detail, socket_path)
    })?;
    // #768: the pinned path is not an identity. Verify the peer's OS
    // credential before the first `hello` byte can be written.
    verify_hc_peer_uid(&stream, socket_path)
        .map_err(|error| error.with_session_detail("connect_failed", socket_path))?;
    // No read timeout is armed here: `hc_wait_readable` owns the monotonic call
    // budget on the read path, and macOS rejects `setsockopt(SO_RCVTIMEO)` with
    // `EINVAL` once the peer has closed its end (#1124) — a redundant arming
    // call would turn a clean EOF into a connection error.
    hc_arm_write_timeout(&stream, timeout).map_err(|error| {
        map_hc_io_error(error, socket_path).with_session_detail("connect_failed", socket_path)
    })?;
    Ok(stream)
}

/// Non-blocking Unix domain socket connect with a monotonic `poll` timeout.
///
/// Replaces `UnixStream::connect` (which has no connect timeout and would
/// either block unboundedly on a saturated listener backlog or require a
/// detached helper thread per call). Every error path closes the socket via
/// `OwnedFd` and spawns zero threads.
#[cfg(unix)]
pub(crate) fn connect_unix_stream_with_timeout(
    socket_path: &Path,
    timeout: Duration,
) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let bytes = socket_path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty()
        || bytes.contains(&0)
        || bytes.len() >= std::mem::size_of_val(&addr.sun_path)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid unix socket path",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    // SAFETY: `bytes.len() < size_of_val(&addr.sun_path)` and `addr` is zeroed,
    // so the copy stays within `sun_path` and leaves at least one NUL byte.
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
    }
    let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let addr_len = (path_offset + bytes.len() + 1) as libc::socklen_t;
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        addr.sun_len = addr_len as u8;
    }

    #[cfg(target_os = "linux")]
    let raw_fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` was just returned by `socket(2)` and has no other owner.
    let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let fd = owned_fd.as_raw_fd();

    #[cfg(not(target_os = "linux"))]
    {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let on: libc::c_int = 1;
        // Match `std::os::unix::net::UnixStream::connect`: turn closed-peer
        // writes into `EPIPE` rather than raising `SIGPIPE`.
        if unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                (&on as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }

    let deadline = Instant::now() + timeout;
    let mut backoff = Duration::from_millis(1);
    loop {
        let rc = unsafe {
            libc::connect(
                fd,
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::EINTR => {
                if Instant::now() >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "connect timed out",
                    ));
                }
            }
            Some(code) if code == libc::EINPROGRESS => {
                hc_wait_connect(fd, deadline)?;
                break;
            }
            Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {
                // On Linux `AF_UNIX`, a full listener backlog can fail
                // non-blocking `connect` with `EAGAIN` instead of `EINPROGRESS`.
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "connect timed out",
                    ));
                }
                std::thread::sleep(backoff.min(remaining));
                backoff = (backoff * 2).min(Duration::from_millis(5));
            }
            _ => return Err(err),
        }
    }

    let stream = std::os::unix::net::UnixStream::from(owned_fd);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[cfg(unix)]
fn hc_wait_connect(fd: std::os::fd::RawFd, deadline: Instant) -> std::io::Result<()> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connect timed out",
            ));
        }
        let millis = remaining.as_millis().max(1).min(i32::MAX as u128) as libc::c_int;
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut descriptor, 1, millis) };
        if ready > 0 {
            let mut so_err: libc::c_int = 0;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let rc = unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut so_err as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            if rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if so_err != 0 {
                return Err(std::io::Error::from_raw_os_error(so_err));
            }
            return Ok(());
        }
        if ready == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connect timed out",
            ));
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Arm `SO_SNDTIMEO`, tolerating the terminal-connection rejection.
///
/// macOS returns `EINVAL` from `setsockopt` once the peer has closed its end
/// (#1124). That state cannot block the following `write`: the kernel fails it
/// immediately, so the real outcome must come from the write itself (`EPIPE` →
/// `herdr_core_socket_error`) instead of from an arming call that is only a
/// liveness guard. Every other arming failure stays fatal.
#[cfg(unix)]
fn hc_arm_write_timeout(stream: &HcSocketStream, timeout: Duration) -> std::io::Result<()> {
    match stream.set_write_timeout(Some(timeout.max(Duration::from_micros(1)))) {
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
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
    Err(HerdrCoreError::new(
        "herdr_core_peer_uid_mismatch",
        Some("peer_uid_mismatch".to_owned()),
        format!(
            "herdr-core socket {} is served by effective uid {peer_uid}, not this process's effective uid {current_uid}; refusing to negotiate with an unverified peer",
            socket_path.display()
        ),
    ))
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
    Err(HerdrCoreError::new(
        "herdr_core_peer_pid_unverified",
        Some("peer_pid_unverified".to_owned()),
        format!(
            "cannot verify connected Core peer PID at {}; refusing conditional target binding",
            socket_path.display()
        ),
    ))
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
    HerdrCoreError::new(
        "herdr_core_peer_uid_unverified",
        Some("peer_uid_unverified".to_owned()),
        format!(
            "cannot verify the peer effective uid of herdr-core socket {}: {error}; refusing to negotiate with an unverified peer",
            socket_path.display()
        ),
    )
}

#[cfg(not(unix))]
fn connect_hc_socket(
    socket_path: &Path,
    _timeout: Duration,
) -> Result<HcSocketStream, HerdrCoreError> {
    Err(HerdrCoreError::new(
        "herdr_core_windows_ipc_unverified",
        None,
        format!(
            "herdr-core Windows local IPC transport and ACL model are not yet verified ({})",
            socket_path.display()
        ),
    )
    .with_session_detail("connect_failed", socket_path))
}

fn rpc_call_line(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    method: &str,
    params: Value,
    call_timeout: Duration,
) -> Result<Value, HerdrCoreError> {
    rpc_call_line_with_deadline(
        stream,
        socket_path,
        method,
        params,
        Instant::now() + call_timeout,
        call_timeout,
    )
}

fn rpc_call_line_with_deadline(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    method: &str,
    params: Value,
    deadline: Instant,
    call_timeout: Duration,
) -> Result<Value, HerdrCoreError> {
    let id = NEXT_HC_RPC_ID.fetch_add(1, Ordering::Relaxed);
    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let mut encoded = serde_json::to_vec(&request)
        .map_err(|error| HerdrCoreError::new("encode_error", None, error.to_string()))?;
    encoded.push(b'\n');
    hc_write_all_with_deadline(stream, socket_path, &encoded, deadline, call_timeout)?;

    let line = read_hc_line(stream, socket_path, deadline, call_timeout)?;
    let envelope: Value = serde_json::from_slice(&line)
        .map_err(|error| HerdrCoreError::new("parse_error", None, error.to_string()))?;

    // Fail closed on a mismatched or missing id: a reordered/crossed reply must
    // never be reported as the result of this request.
    if envelope.get("id").and_then(Value::as_u64) != Some(id) {
        return Err(HerdrCoreError::new(
            "herdr_core_response_id_mismatch",
            Some("response_id_mismatch".to_owned()),
            format!(
                "herdr-core reply for '{method}' carried id {:?}, expected {id}",
                envelope.get("id").cloned().unwrap_or(Value::Null)
            ),
        ));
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
        return Err(HerdrCoreError::new(code, kind, message));
    }

    Ok(envelope.get("result").cloned().unwrap_or_else(|| json!({})))
}

/// Read one newline-delimited reply in chunks under a single total deadline.
///
/// Before every chunk the socket is awaited with the remaining budget, so the
/// deadline is monotonic across the whole call rather than a per-read idle
/// timeout. Bytes after the terminating newline are discarded: this client sends
/// one request at a time and never subscribes to event streams, so a peer has
/// nothing else to say on the connection.
fn read_hc_line(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    deadline: Instant,
    call_timeout: Duration,
) -> Result<Vec<u8>, HerdrCoreError> {
    let mut output = Vec::with_capacity(1024);
    let mut chunk = [0_u8; HC_READ_CHUNK_BYTES];
    loop {
        // #1124: readiness is awaited with `poll`, never by re-arming
        // `SO_RCVTIMEO`. macOS rejects that `setsockopt` with `EINVAL` as soon as
        // the peer has closed its end, which is exactly the state in which the
        // next `read` would report a clean EOF; aborting on the arming error
        // turned `unexpected_eof` into an unclassifiable transport error.
        if !hc_wait_readable(stream, deadline)
            .map_err(|error| map_hc_io_error(error, socket_path))?
        {
            return Err(hc_deadline_exceeded(socket_path, call_timeout));
        }
        let count = match stream.read(&mut chunk) {
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) {
                        hc_deadline_exceeded(socket_path, call_timeout)
                    } else {
                        HerdrCoreError::new("herdr_core_socket_error", None, error.to_string())
                    },
                );
            }
        };
        if count == 0 {
            if Instant::now() > deadline {
                return Err(hc_deadline_exceeded(socket_path, call_timeout));
            }
            return Err(HerdrCoreError::new(
                "unexpected_eof",
                None,
                "herdr-core socket closed before newline-delimited JSON-RPC reply",
            ));
        }
        match chunk[..count].iter().position(|byte| *byte == b'\n') {
            Some(newline) => {
                if Instant::now() > deadline {
                    return Err(hc_deadline_exceeded(socket_path, call_timeout));
                }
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
        if Instant::now() >= deadline {
            return Err(hc_deadline_exceeded(socket_path, call_timeout));
        }
    }
}

fn hc_response_too_large() -> HerdrCoreError {
    HerdrCoreError::new(
        "response_too_large",
        None,
        format!("herdr-core reply exceeded {HC_MAX_LINE_BYTES} bytes"),
    )
}

fn hc_deadline_exceeded(socket_path: &Path, call_timeout: Duration) -> HerdrCoreError {
    HerdrCoreError::new(
        "timeout",
        Some("timeout".to_owned()),
        format!(
            "{}: no complete herdr-core reply within the {:.1}s call budget",
            socket_path.display(),
            call_timeout.as_secs_f64()
        ),
    )
}

/// Wait until the connection answers without blocking, or the deadline passes.
///
/// Returns `true` when `read` is guaranteed to return without blocking and
/// `false` when the remaining call budget is exhausted. A closed peer is a
/// *ready* connection here (`POLLIN|POLLHUP`), so EOF stays a clean, classifiable
/// `unexpected_eof` result instead of depending on a re-armable socket timeout
/// (#1124).
#[cfg(unix)]
fn hc_wait_readable(stream: &HcSocketStream, deadline: Instant) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        // `poll` takes whole milliseconds; round up so a sub-millisecond budget
        // still arms a real wait instead of spinning.
        let millis = remaining.as_millis().max(1).min(i32::MAX as u128) as libc::c_int;
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // `poll` has no failure mode that affects memory safety.
        let ready = unsafe { libc::poll(&mut descriptor, 1, millis) };
        if ready > 0 {
            return Ok(true);
        }
        if ready == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(unix))]
fn hc_wait_readable(_stream: &HcSocketStream, _deadline: Instant) -> std::io::Result<bool> {
    Ok(true)
}

fn hc_write_all_with_deadline(
    stream: &mut HcSocketStream,
    socket_path: &Path,
    encoded: &[u8],
    deadline: Instant,
    call_timeout: Duration,
) -> Result<(), HerdrCoreError> {
    let mut written = 0usize;
    while written < encoded.len() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let err = hc_deadline_exceeded(socket_path, call_timeout);
            return Err(if written == 0 {
                err.mark_before_write()
            } else {
                err
            });
        }
        #[cfg(unix)]
        hc_arm_write_timeout(stream, remaining).map_err(|error| {
            let err = map_hc_io_error(error, socket_path);
            if written == 0 {
                err.mark_before_write()
            } else {
                err
            }
        })?;
        #[cfg(not(unix))]
        let _ = remaining;
        match stream.write(&encoded[written..]) {
            Ok(0) => {
                return Err(HerdrCoreError::new(
                    "herdr_core_socket_error",
                    None,
                    format!("{}: write returned zero bytes", socket_path.display()),
                ));
            }
            Ok(count) => {
                written += count;
                if Instant::now() > deadline {
                    return Err(hc_deadline_exceeded(socket_path, call_timeout));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(map_hc_io_error(error, socket_path)),
        }
    }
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
    HerdrCoreError::new(code, None, format!("{}: {error}", socket_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// user keeps a healthy agent whose first status report is late | Given a
    /// launch whose foreground is the agent's wrapper process and no OSC 7501
    /// status yet | When launch evidence is judged | Then it is accepted, while
    /// a shell foreground or no foreground is still refused.
    #[test]
    fn user_core_launch_given_late_status_report_when_judged_then_not_refused() {
        let late =
            json!({"foreground": {"name": "Python", "pid": 7}, "status": null, "reported": false});
        assert!(core_launch_agent_evidence(&late).is_none());
        let shell = json!({"foreground": {"name": "-zsh", "pid": 7}, "status": null});
        assert_eq!(
            core_launch_agent_evidence(&shell).unwrap()["code"],
            "core_launch_shell_foreground"
        );
        let gone = json!({"foreground": null, "status": null});
        assert_eq!(
            core_launch_agent_evidence(&gone).unwrap()["code"],
            "core_launch_foreground_missing"
        );
    }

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
    #[cfg_attr(
        windows,
        ignore = "same-length same-mtime atomic rename detection relies on Unix (dev, ino) file identity (follow-up: track Windows file index in ConfigStamp)"
    )]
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
    fn public_core_prompt_precheck_fails_closed_before_contact_and_tui_stays_admitted() {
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
        let core_unconfigured = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "test",
            herdr_core_socket: None,
        };
        let tui = RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "test",
            herdr_core_socket: None,
        };
        let unconfigured =
            match public_tool_route_for_selection("herdr_prompt", &core_unconfigured, None) {
                Err(rejection) => rejection,
                Ok(_) => panic!("herdr_prompt without socket was admitted on herdr-core"),
            };
        assert_eq!(unconfigured["ok"], false);
        assert_eq!(unconfigured["code"], "herdr_core_socket_unconfigured");
        assert_eq!(unconfigured["delivery_state"], "not_delivered");
        assert_eq!(unconfigured["retryable"], false);
        assert_eq!(unconfigured["fallback_allowed"], false);

        let bad_target = json!("not-a-unix-target");
        let target_rejection =
            match public_tool_route_for_selection("herdr_prompt", &core, Some(&bad_target)) {
                Err(rejection) => rejection,
                Ok(_) => panic!("herdr_prompt with invalid target was admitted on herdr-core"),
            };
        assert_eq!(target_rejection["ok"], false);
        assert_eq!(target_rejection["code"], "invalid_params");
        assert_eq!(target_rejection["delivery_state"], "not_delivered");
        assert_eq!(target_rejection["retryable"], false);
        assert_eq!(target_rejection["fallback_allowed"], false);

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
    fn none_backend_round_trip_and_pane_calls_fail_closed_without_touching_backends() {
        let instance = crate::instance::InstanceId::default_instance();
        let fresh_no_herdr = Config::fresh_default_for_instance(&instance, false);
        assert_eq!(fresh_no_herdr.runtime_backend, RuntimeBackend::None);
        let rendered = fresh_no_herdr.render();
        assert!(
            rendered.contains("\"backend\": \"none\""),
            "none must persist in config JSON: {rendered}"
        );

        let fresh_with_herdr = Config::fresh_default_for_instance(&instance, true);
        assert_eq!(fresh_with_herdr.runtime_backend, RuntimeBackend::Tui);
        assert_eq!(
            RuntimeBackend::parse_explicit("none").unwrap(),
            RuntimeBackend::None
        );

        let root = std::env::temp_dir().join(format!(
            "herdr-none-roundtrip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let cfg_path = root.join("config.json");
        fresh_no_herdr.save(&cfg_path).unwrap();
        let reloaded = Config::load_for_instance(&cfg_path, &instance).unwrap();
        assert_eq!(reloaded.runtime_backend, RuntimeBackend::None);

        let omitted_path = root.join("omitted.json");
        std::fs::write(&omitted_path, r#"{"runtime":{"port":8772}}"#).unwrap();
        let omitted = Config::load_for_instance(&omitted_path, &instance).unwrap();
        assert_eq!(omitted.runtime_backend, RuntimeBackend::Tui);

        let selection =
            resolve_backend_selection_with_env(Some(&reloaded), true, &EnvOverrides::default())
                .unwrap();
        assert_eq!(selection.backend, RuntimeBackend::None);
        assert_eq!(selection.source, "config");
        assert_eq!(selection.herdr_core_socket, None);

        for pane_tool in ["herdr_prompt", "herdr_since", "herdr_skill"] {
            let err = match public_tool_route_for_selection(pane_tool, &selection, None) {
                Err(err) => err,
                Ok(_) => panic!("{pane_tool} must fail closed under none"),
            };
            assert_eq!(err["ok"], false);
            assert_eq!(err["code"], TERMINAL_RUNTIME_NOT_CONFIGURED_CODE);
            assert_eq!(err["runtime_backend"], "none");
            assert_eq!(err["delivery_state"], "not_delivered");
            assert_eq!(err["fallback_allowed"], false);
            assert_eq!(err["retryable"], false);
            let msg = err["message"].as_str().unwrap_or("");
            assert!(msg.contains("tui") && msg.contains("herdr-core"), "{msg}");
        }

        for local_tool in [
            "herdr_methods",
            "herdr_inspect",
            "herdr_call",
            "herdr_fs_read",
            "herdr_fs_list",
            "herdr_fs_grep",
            "herdr_fs_image",
            "herdr_fs_write",
            "herdr_fs_edit",
            "herdr_fs_patch",
            "herdr_git",
            "herdr_exec",
            "herdr_exec_start",
            "herdr_exec_read",
            "herdr_exec_kill",
        ] {
            assert!(
                matches!(
                    public_tool_route_for_selection(local_tool, &selection, None),
                    Ok(PublicToolRoute::None(_))
                ),
                "expected {local_tool} to route locally under none"
            );
        }

        let mut terminals = crate::config::TerminalsConfig::default();
        terminals
            .tmux
            .insert("work".to_owned(), "/tmp/fake-tmux.sock".to_owned());
        for allowed in [
            "continuity.resume",
            "work_memory.search",
            "herdr_mcp.browser_session.inspect",
            "herdr_mcp.skill.list",
            "herdr_mcp.skill.describe",
            "herdr_mcp.skill.load",
            "herdr_mcp.planning.advise",
            "herdr_mcp.text.write",
            "herdr_mcp.text.read",
            "artifact.list",
            "artifact.info",
        ] {
            assert!(
                check_none_herdr_call_method(allowed, &json!({}), None).is_ok(),
                "expected {allowed} to be allowed under none"
            );
        }
        assert!(
            check_none_herdr_call_method(
                "herdr_mcp.terminal.list",
                &json!({"backend_instance": "work"}),
                Some(&terminals),
            )
            .is_ok()
        );
        // Explicitly registered endpoints stay usable under `none`: bare
        // list/search fan out over them and read/run/send accept their explicit
        // target/alias. Everything else below is still refused.
        for admitted in [
            ("herdr_mcp.terminal.list", json!({})),
            ("herdr_mcp.terminal.search", json!({"query": "needle"})),
            ("herdr_mcp.terminal.read", json!({"target": "tmux:%0"})),
            (
                "herdr_mcp.terminal.run",
                json!({"backend_instance": "work"}),
            ),
            (
                "herdr_mcp.terminal.send",
                json!({"backend_instance": "work"}),
            ),
            (
                "herdr_mcp.terminal.list",
                json!({"backend_instance": "tui"}),
            ),
            ("herdr_mcp.terminal.read", json!({"target": "core:t1"})),
            ("herdr_mcp.terminal.run", json!({})),
        ] {
            assert!(
                check_none_herdr_call_method(admitted.0, &admitted.1, Some(&terminals)).is_ok(),
                "expected {} to be admitted for a registered endpoint",
                admitted.0
            );
        }
        for refused in [
            ("pane.read", json!({})),
            ("herdr_mcp.core.status", json!({})),
            ("herdr_mcp.agent.task.dispatch", json!({})),
            ("herdr_mcp.exec.wait", json!({})),
            ("work.pickup", json!({})),
            ("artifact.import", json!({})),
            ("herdr_mcp.codex_session.list", json!({})),
            ("herdr_mcp.github.status", json!({})),
            ("herdr_mcp.cleanup.preview", json!({})),
            (
                "herdr_mcp.terminal.run",
                json!({"backend_instance": "ghost"}),
            ),
            ("herdr_mcp.terminal.send", json!({})),
        ] {
            let err = check_none_herdr_call_method(refused.0, &refused.1, Some(&terminals))
                .expect_err(&format!("expected refusal for {}", refused.0));
            assert_eq!(err["code"], TERMINAL_RUNTIME_NOT_CONFIGURED_CODE);
            assert_eq!(err["runtime_backend"], "none");
            assert_eq!(err["delivery_state"], "not_delivered");
            assert_eq!(err["fallback_allowed"], false);
        }

        let none_methods = none_backend_methods("", None);
        let none_rows = none_methods["methods"].as_array().unwrap();
        let public_tool_rows = none_methods["public_tools"].as_array().unwrap();
        assert_eq!(public_tool_rows.len(), NONE_PUBLIC_TOOLS.len());
        for row in public_tool_rows {
            let tool = row["tool"].as_str().unwrap();
            let servable = row["servable"].as_bool().unwrap();
            let route_ok = public_tool_route_for_selection(tool, &selection, None).is_ok();
            assert_eq!(servable, route_ok, "{tool}: {row}");
            assert_eq!(row["blocked_on_backend"], !servable, "{tool}: {row}");
            if !servable {
                assert_eq!(
                    row["required_capability"], TERMINAL_RUNTIME_NOT_CONFIGURED_CODE,
                    "{tool}: {row}"
                );
            }
        }
        for blocked_method in [
            "herdr_mcp.agent.task.dispatch",
            "herdr_mcp.exec.wait",
            "herdr_mcp.core.status",
        ] {
            let row = none_rows
                .iter()
                .find(|entry| entry["method"] == blocked_method)
                .unwrap_or_else(|| panic!("missing {blocked_method} in none_backend_methods"));
            assert_eq!(row["servable"], false, "{blocked_method}: {row}");
            assert_eq!(row["blocked_on_backend"], true, "{blocked_method}: {row}");
            assert_eq!(
                row["required_capability"], TERMINAL_RUNTIME_NOT_CONFIGURED_CODE,
                "{blocked_method}: {row}"
            );
        }
        let list = none_rows
            .iter()
            .find(|entry| entry["method"] == "herdr_mcp.terminal.list")
            .unwrap();
        assert_eq!(list["servable"], true, "{list}");
        for servable_method in [
            "herdr_mcp.skill.list",
            "herdr_mcp.skill.describe",
            "herdr_mcp.skill.load",
            "herdr_mcp.planning.advise",
            "herdr_mcp.text.write",
        ] {
            let row = none_rows
                .iter()
                .find(|entry| entry["method"] == servable_method)
                .unwrap_or_else(|| panic!("missing {servable_method} in none_backend_methods"));
            assert_eq!(row["servable"], true, "{servable_method}: {row}");
            assert_eq!(row["blocked_on_backend"], false, "{servable_method}: {row}");
        }
        assert_eq!(
            herdr_core_local_method_refusal("herdr_mcp.text.write").map(|(cap, _)| cap),
            Some("public_tool_policy_parity")
        );
        assert_eq!(
            herdr_core_local_method_refusal("herdr_mcp.skill.list").map(|(cap, _)| cap),
            Some("tui_backend_isolation")
        );
        assert_eq!(herdr_core_local_method_refusal("herdr_mcp.text.read"), None);

        let inspect = crate::inspect::inspect_core_with_selection(
            &crate::herdr::HerdrClient::detached(),
            None,
            &selection,
        );
        assert_eq!(inspect["ok"], true);
        assert_eq!(inspect["runtime_backend"]["selected"], "none");
        assert_eq!(inspect["terminal"], "not_configured");
        assert!(
            !crate::mcp_http::CandidateWorkerPlan::for_backend(RuntimeBackend::None)
                .starts_tui_workers()
        );

        let _ = std::fs::remove_dir_all(root);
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

    #[cfg(unix)]
    #[test]
    fn linux_default_socket_resolves_to_xdg_runtime_dir_not_state_dir() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let _guard = crate::test_env::lock();
        let saved: Vec<(&str, Option<std::ffi::OsString>)> = [
            RUNTIME_BACKEND_ENV,
            "HC_SOCKET",
            "HC_SESSION",
            "XDG_RUNTIME_DIR",
            "XDG_STATE_HOME",
            "HOME",
        ]
        .into_iter()
        .map(|k| (k, std::env::var_os(k)))
        .collect();

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000;
        let root = PathBuf::from(format!("/tmp/b1172-repro-{}-{nonce}", std::process::id()));
        let rt_dir = root.join("rt");
        let st_dir = root.join("st");
        let hc_rt_dir = rt_dir.join("herdr-core");
        let hc_st_dir = st_dir.join("herdr-core").join("default");
        std::fs::create_dir_all(&hc_rt_dir).unwrap();
        std::fs::create_dir_all(&hc_st_dir).unwrap();
        // State directory exists (like Linux ~/.local/state/herdr-core/default) with no socket.
        std::fs::write(hc_st_dir.join("core.json"), r#"{"id":"testcore"}"#).unwrap();

        let expected_socket = hc_rt_dir.join("default.sock");
        let listener = UnixListener::bind(&expected_socket).unwrap();
        let server = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].clone();
                let reply = match req["method"].as_str() {
                    Some("hello") => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "generation": HERDR_CORE_PROTOCOL_GENERATION,
                            "version": "0.1.23",
                            "core": { "id": "testcore", "name": "linux-host" },
                            "framed": false,
                            "methods": ["hello", "server.status"],
                            "features": []
                        }
                    }),
                    Some("server.status") => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "live": 1, "finished": 0 }
                    }),
                    _ => break,
                };
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                let _ = stream.write_all(&bytes);
            }
        });

        unsafe {
            std::env::remove_var(RUNTIME_BACKEND_ENV);
            std::env::remove_var("HC_SOCKET");
            std::env::remove_var("HC_SESSION");
            std::env::set_var("XDG_RUNTIME_DIR", &rt_dir);
            std::env::set_var("XDG_STATE_HOME", &st_dir);
            std::env::set_var("HOME", &root);
        }

        let cfg = Config {
            runtime_backend: RuntimeBackend::HerdrCore,
            ..Default::default()
        };
        let resolved = resolve_backend_selection(&cfg);
        let summary = resolved
            .as_ref()
            .ok()
            .and_then(|sel| sel.herdr_core_socket.as_deref())
            .map(|sock| HerdrCoreClient::new(sock).status_summary());

        unsafe {
            for (k, v) in saved {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }

        let resolved = resolved.unwrap();
        let summary = summary.unwrap();
        // Wake the listener thread if our resolver missed the socket so cleanup never hangs.
        if summary["ok"] != json!(true) {
            let _ = std::os::unix::net::UnixStream::connect(&expected_socket);
        }
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(
            resolved.herdr_core_socket.as_deref(),
            Some(expected_socket.as_path()),
            "resolved socket should match $XDG_RUNTIME_DIR/herdr-core/default.sock; summary={summary}"
        );
        assert_eq!(summary["ok"], json!(true), "summary={summary}");
        assert_eq!(summary["version"], json!("0.1.23"));
        assert_eq!(summary["live_terminals"], json!(1));

        // macOS / unset-XDG_RUNTIME_DIR path stays `<state>/herdr-core/<session>/<session>.sock`.
        // No `EnvOverrides.xdg_runtime_dir` here: this test must compile unchanged
        // against the pre-fix tree so its failure is a genuine red-before signal.
        let macos_env = EnvOverrides {
            runtime_backend: Some("herdr-core".to_owned()),
            xdg_state_home: None,
            home: Some(PathBuf::from("/Users/example")),
            ..EnvOverrides::default()
        };
        assert_eq!(
            resolve_herdr_core_socket_path(None, &macos_env).unwrap(),
            PathBuf::from("/Users/example/.local/state/herdr-core/default/default.sock")
        );
    }

    /// Precedence and Linux `/run/user/<uid>` fallback for the runtime-directory
    /// rules covered above. Uses the `EnvOverrides.xdg_runtime_dir` injection point
    /// added together with the resolver fix.
    #[test]
    fn herdr_core_runtime_dir_precedence_and_linux_run_user_fallback() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000;

        // Precedence: config > HC_SOCKET > XDG_RUNTIME_DIR (default & custom session) > state dir.
        let custom_session_env = EnvOverrides {
            runtime_backend: Some("herdr-core".to_owned()),
            hc_session: Some("work".into()),
            xdg_runtime_dir: Some(PathBuf::from("/run/user/1000")),
            xdg_state_home: Some(PathBuf::from("/home/u/.local/state")),
            home: Some(PathBuf::from("/home/u")),
            ..EnvOverrides::default()
        };
        assert_eq!(
            resolve_herdr_core_socket_path(None, &custom_session_env).unwrap(),
            PathBuf::from("/run/user/1000/herdr-core/work.sock")
        );
        let hc_socket_env = EnvOverrides {
            hc_socket: Some(PathBuf::from("/override/env.sock")),
            ..custom_session_env.clone()
        };
        assert_eq!(
            resolve_herdr_core_socket_path(None, &hc_socket_env).unwrap(),
            PathBuf::from("/override/env.sock")
        );
        let cfg_override = Config {
            runtime_backend: RuntimeBackend::HerdrCore,
            runtime_herdr_core_socket: Some("/override/cfg.sock".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            resolve_herdr_core_socket_path(Some(&cfg_override), &hc_socket_env).unwrap(),
            PathBuf::from("/override/cfg.sock")
        );

        // Linux `/run/user/<uid>` fallback only triggers when `/run/user/<uid>` is a directory.
        let run_user_root = PathBuf::from(format!(
            "/tmp/b1172-run-user-{}-{nonce}",
            std::process::id()
        ));
        let uid0 = run_user_root.join("0");
        let uid1_file = run_user_root.join("1");
        std::fs::create_dir_all(&uid0).unwrap();
        std::fs::write(&uid1_file, b"").unwrap();
        assert_eq!(linux_run_user_runtime_dir(&run_user_root, 0), Some(uid0));
        assert_eq!(linux_run_user_runtime_dir(&run_user_root, 1), None);
        assert_eq!(linux_run_user_runtime_dir(&run_user_root, 2), None);
        let _ = std::fs::remove_dir_all(&run_user_root);
    }

    /// Create a Unix socket **file** at `path` that nothing is listening on.
    ///
    /// `UnixListener::bind` also calls `listen()`, and macOS does not retire a
    /// closed listening `AF_UNIX` socket synchronously. A `connect()` issued in
    /// the same scheduling window can still be handed to the dying listener and
    /// then observe `EOF`, `EPIPE`, or an unverifiable peer instead of
    /// `ECONNREFUSED`, which is exactly the stale-socket flake this fixture used
    /// to produce under `-j8`. Binding a stream socket *without* `listen()`
    /// leaves the socket inode behind with no listener at all, which is the
    /// kernel state a crashed Core leaves, so the path can no longer answer.
    #[cfg(unix)]
    fn bind_stale_socket_file(path: &Path) {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let bytes = path.as_os_str().as_bytes();
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        assert!(
            !bytes.is_empty()
                && !bytes.contains(&0)
                && bytes.len() < std::mem::size_of_val(&addr.sun_path),
            "stale socket path is not a valid sockaddr_un: {}",
            path.display()
        );
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        // SAFETY: the length is asserted to fit above and `addr` is zeroed, so
        // the copy stays inside `sun_path` and leaves a NUL terminator.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                addr.sun_path.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
        }
        let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
        let addr_len = (path_offset + bytes.len() + 1) as libc::socklen_t;
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            addr.sun_len = addr_len as u8;
        }

        let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(
            raw_fd >= 0,
            "stale socket fixture could not create a socket: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `raw_fd` was just returned by `socket(2)` and has no other owner.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let rc = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        assert_eq!(
            rc,
            0,
            "binding the stale socket file {} failed: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        // Dropping `fd` closes the socket; it was never put into `listen()`.
    }

    #[cfg(unix)]
    #[test]
    fn core_session_failure_reports_phase_detail_and_socket_in_status_and_refusal() {
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000;
        let root = PathBuf::from(format!("/tmp/b1172-fail-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();

        // 1. socket_missing: socket path does not exist -> herdr_core_unreachable + socket_missing.
        let missing_sock = root.join("missing.sock");
        let missing_str = missing_sock.to_string_lossy().into_owned();
        let missing_sel = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "config",
            herdr_core_socket: Some(missing_sock.clone()),
        };
        let missing_status = HerdrCoreClient::new(&missing_sock).status_summary();
        assert_eq!(missing_status["code"], json!("herdr_core_unreachable"));
        assert_eq!(missing_status["detail"], json!("socket_missing"));
        assert_eq!(missing_status["socket_path"], json!(missing_str));

        let missing_refusal = public_tool_route_for_selection("herdr_inspect", &missing_sel, None)
            .err()
            .expect("missing socket must fail closed");
        assert_eq!(missing_refusal["code"], json!("herdr_core_unreachable"));
        assert_eq!(missing_refusal["detail"], json!("socket_missing"));
        assert_eq!(missing_refusal["socket_path"], json!(missing_str));
        assert_eq!(
            missing_refusal["failure_phase"],
            json!("herdr_core_session")
        );
        assert!(
            missing_refusal["message"]
                .as_str()
                .unwrap()
                .contains("socket_missing"),
            "{missing_refusal}"
        );
        assert!(
            missing_refusal["message"]
                .as_str()
                .unwrap()
                .contains(&missing_str),
            "{missing_refusal}"
        );

        let missing_inspect =
            inspect_herdr_core_with_client(&missing_sel, &HerdrCoreClient::new(&missing_sock));
        assert_eq!(missing_inspect["code"], json!("herdr_core_unreachable"));
        assert_eq!(missing_inspect["detail"], json!("socket_missing"));
        assert_eq!(missing_inspect["socket_path"], json!(missing_str));

        // 2. connect_failed: stale socket file on disk with no listening socket -> ConnectionRefused.
        let stale_sock = root.join("stale.sock");
        let stale_str = stale_sock.to_string_lossy().into_owned();
        bind_stale_socket_file(&stale_sock);
        let stale_sel = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "config",
            herdr_core_socket: Some(stale_sock.clone()),
        };
        let stale_status = HerdrCoreClient::new(&stale_sock).status_summary();
        assert_eq!(stale_status["code"], json!("herdr_core_unreachable"));
        assert_eq!(stale_status["detail"], json!("connect_failed"));
        assert_eq!(stale_status["socket_path"], json!(stale_str));

        let stale_refusal = public_tool_route_for_selection("herdr_inspect", &stale_sel, None)
            .err()
            .expect("stale socket must fail closed");
        assert_eq!(stale_refusal["code"], json!("herdr_core_unreachable"));
        assert_eq!(stale_refusal["detail"], json!("connect_failed"));
        assert_eq!(stale_refusal["socket_path"], json!(stale_str));

        // 3. handshake_failed: listener accepts, reads the hello request, then drops without replying.
        let eof_sock = root.join("eof.sock");
        let eof_str = eof_sock.to_string_lossy().into_owned();
        let listener = UnixListener::bind(&eof_sock).unwrap();
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            for _ in 0..2 {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                }
            }
        });
        let eof_sel = RuntimeBackendSelection {
            backend: RuntimeBackend::HerdrCore,
            source: "config",
            herdr_core_socket: Some(eof_sock.clone()),
        };
        let eof_status = HerdrCoreClient::new(&eof_sock).status_summary();
        assert_eq!(eof_status["code"], json!("unexpected_eof"));
        assert_eq!(eof_status["detail"], json!("handshake_failed"));
        assert_eq!(eof_status["socket_path"], json!(eof_str));

        let eof_refusal = public_tool_route_for_selection("herdr_inspect", &eof_sel, None)
            .err()
            .expect("eof handshake must fail closed");
        assert_eq!(eof_refusal["code"], json!("unexpected_eof"));
        assert_eq!(eof_refusal["detail"], json!("handshake_failed"));
        assert_eq!(eof_refusal["socket_path"], json!(eof_str));
        assert_eq!(eof_refusal["failure_phase"], json!("herdr_core_session"));

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn capability_negotiation_derives_dynamic_subset_and_fails_closed_for_missing_tools() {
        let methods: BTreeSet<String> = [
            "hello",
            "server.status",
            "terminal.list",
            "doc.get",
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
        assert!(caps.check_public_tool("herdr_exec_start").is_ok());
        assert!(caps.check_public_tool("herdr_exec_read").is_ok());
        assert!(caps.check_public_tool("herdr_exec_kill").is_ok());
        assert!(caps.check_public_tool("herdr_fs_read").is_ok());
        assert!(caps.check_public_tool("herdr_fs_list").is_ok());
        assert!(caps.check_public_tool("herdr_fs_grep").is_ok());
        assert!(caps.check_public_tool("herdr_fs_image").is_ok());
        assert!(caps.check_public_tool("herdr_fs_write").is_ok());
        assert!(caps.check_public_tool("herdr_fs_edit").is_ok());
        assert!(caps.check_public_tool("herdr_fs_patch").is_ok());
        assert!(caps.check_public_tool("herdr_git").is_ok());
        assert!(caps.check_public_tool("herdr_prompt").is_ok());
        assert!(caps.terminal_list);
        assert!(caps.doc_get);
        assert!(caps.terminal_get);
        assert!(caps.terminal_send);

        let err = caps.check_public_tool("herdr_since").unwrap_err();
        assert_eq!(err["ok"], false);
        assert_eq!(err["code"], "runtime_capability_unsupported");
        assert_eq!(err["runtime_backend"], "herdr-core");
        assert_eq!(err["fallback_allowed"], false);
        assert_eq!(err["retryable"], false);
        assert_eq!(err["delivery_state"], "not_delivered");

        let mut without_get = methods.clone();
        without_get.remove("terminal.get");
        let caps = RuntimeCapabilities::from_herdr_core_methods(&without_get);
        assert!(!caps.terminal_get);
        let err = caps.check_public_tool("herdr_prompt").unwrap_err();
        assert_eq!(err["required_capability"], "terminal_get");
        assert_eq!(err["delivery_state"], "not_delivered");

        let mut without_send = methods.clone();
        without_send.remove("terminal.send");
        let caps = RuntimeCapabilities::from_herdr_core_methods(&without_send);
        assert!(!caps.terminal_send);
        let err = caps.check_public_tool("herdr_prompt").unwrap_err();
        assert_eq!(err["required_capability"], "terminal_send");
        assert_eq!(err["delivery_state"], "not_delivered");

        let mut without_doc = methods.clone();
        without_doc.remove("doc.get");
        let caps = RuntimeCapabilities::from_herdr_core_methods(&without_doc);
        assert!(!caps.doc_get);
        let err = caps.check_public_tool("herdr_exec").unwrap_err();
        assert_eq!(err["required_capability"], "doc_get");
        assert_eq!(err["delivery_state"], "not_delivered");
        assert!(caps.check_public_tool("herdr_exec_start").is_ok());
        assert!(caps.check_public_tool("herdr_exec_read").is_ok());
        assert!(caps.check_public_tool("herdr_exec_kill").is_ok());

        let mut without_list = methods;
        without_list.remove("terminal.list");
        let caps = RuntimeCapabilities::from_herdr_core_methods(&without_list);
        assert!(!caps.terminal_list);
        for tool in [
            "herdr_fs_read",
            "herdr_fs_list",
            "herdr_fs_grep",
            "herdr_fs_image",
            "herdr_fs_write",
            "herdr_fs_edit",
            "herdr_fs_patch",
            "herdr_git",
            "herdr_exec",
            "herdr_exec_start",
            "herdr_exec_read",
            "herdr_exec_kill",
        ] {
            let err = caps.check_public_tool(tool).unwrap_err();
            assert_eq!(err["required_capability"], "terminal_list", "{tool}");
            assert_eq!(err["delivery_state"], "not_delivered", "{tool}");
        }
    }

    #[cfg(unix)]
    mod hc_peer_identity {
        use super::*;
        use std::os::unix::net::UnixListener;

        static NEXT_PEER_SOCKET: AtomicU64 = AtomicU64::new(0);

        fn peer_socket_path(tag: &str) -> PathBuf {
            crate::test_env::short_socket_base().join(format!(
                "herdr-core-peer-{tag}-{}-{}.sock",
                std::process::id(),
                NEXT_PEER_SOCKET.fetch_add(1, Ordering::Relaxed)
            ))
        }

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
            // temp-socket-path-only: this path only appears in the refusal
            // message; nothing is bound or created, so a guard here would
            // delete a socket another process might own.
            let socket = PathBuf::from("/tmp/herdr-core-peer-foreign.sock");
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
            crate::test_env::short_socket_base().join(format!(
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
                let socket_path = crate::test_env::short_socket_base().join(format!(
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

            fn client(&self) -> HerdrCoreClient {
                HerdrCoreClient::new(&self.socket_path)
            }

            fn finish(self) {
                self.handle.join().unwrap();
                let _ = std::fs::remove_file(&self.socket_path);
            }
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
        fn raw_terminal_and_doc_methods_stay_prohibited_on_herdr_call() {
            for method in [
                "terminal.list",
                "terminal.get",
                "terminal.run",
                "terminal.read",
                "terminal.kill",
                "machine.exec",
                "doc.get",
                "doc.set",
            ] {
                assert!(
                    super::hc_forwarding_refusal(method).is_some(),
                    "{method} must stay prohibited for raw herdr_call forwarding"
                );
            }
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
    /// The route table is total over the frozen catalog. Read-only servable
    /// routes never mutate; servable mutating routes are restricted to the
    /// three runtime-executed file mutation tools and require the root lease.
    #[test]
    fn core_public_route_table_is_total_and_classifies_servable_routes() {
        let catalog = crate::contract::tool_names();
        assert_eq!(catalog.len(), 18, "frozen catalog size");
        let mut servable_ro = Vec::new();
        let mut servable_mut = Vec::new();
        for tool in &catalog {
            let route = core_public_route(tool).unwrap_or_else(|| {
                panic!("frozen tool {tool} has no herdr-core route classification")
            });
            match route.kind {
                CorePublicRouteKind::ServableReadOnly => {
                    assert!(!route.mutates(), "{tool}: ServableReadOnly must not mutate");
                    servable_ro.push(*tool);
                }
                CorePublicRouteKind::ServableMutating => {
                    assert!(
                        route.requires_root_lease(),
                        "{tool}: ServableMutating must require root lease"
                    );
                    servable_mut.push(*tool);
                }
                _ => {}
            }
            if route.requires_root_lease() {
                assert!(
                    route.mutates(),
                    "{tool}: requires_root_lease implies mutates"
                );
                assert_ne!(
                    route.kind,
                    CorePublicRouteKind::ServableReadOnly,
                    "a mutating tool must never be ServableReadOnly on herdr-core: {tool}"
                );
            }
        }
        servable_ro.sort_unstable();
        assert_eq!(
            servable_ro,
            vec![
                "herdr_call",
                "herdr_exec_read",
                "herdr_fs_grep",
                "herdr_fs_image",
                "herdr_fs_list",
                "herdr_fs_read",
                "herdr_git",
                "herdr_inspect",
                "herdr_methods",
            ],
            "read-only Core routes, including runtime file, read-only git, and exec-read tools"
        );
        servable_mut.sort_unstable();
        assert_eq!(
            servable_mut,
            vec![
                "herdr_exec",
                "herdr_exec_kill",
                "herdr_exec_start",
                "herdr_fs_edit",
                "herdr_fs_patch",
                "herdr_fs_write",
                "herdr_prompt",
            ],
            "runtime-executed file mutation, exec, and prompt routes on Core"
        );
        for tool in [
            "herdr_fs_read",
            "herdr_fs_list",
            "herdr_fs_grep",
            "herdr_fs_image",
            "herdr_git",
            "herdr_exec_read",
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
            "herdr_fs_patch",
            "herdr_exec",
            "herdr_exec_start",
            "herdr_exec_kill",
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
            Some(CorePublicRouteKind::ServableMutating)
        );
        assert_eq!(
            core_public_route("herdr_exec").map(|route| route.kind),
            Some(CorePublicRouteKind::ServableMutating)
        );
        assert_eq!(
            core_public_route("herdr_exec_start").map(|route| route.kind),
            Some(CorePublicRouteKind::ServableMutating)
        );
        assert_eq!(
            core_public_route("herdr_exec_read").map(|route| route.kind),
            Some(CorePublicRouteKind::ServableReadOnly)
        );
        assert_eq!(
            core_public_route("herdr_exec_kill").map(|route| route.kind),
            Some(CorePublicRouteKind::ServableMutating)
        );
        assert_eq!(
            core_public_route("herdr_prompt").map(|route| route.kind),
            Some(CorePublicRouteKind::ServableMutating)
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

    /// #1124 fixture: a connected `herdr-core`-style socket whose peer accepted
    /// the connection, optionally buffered `pending` bytes, and then closed —
    /// but only after `connect_hc_socket` returned. The handshake removes the
    /// race between the peer closing and the client arming the connection, so a
    /// failure can only come from the read/write path under test.
    #[cfg(unix)]
    fn connect_to_closed_peer(
        label: &str,
        pending: &'static [u8],
    ) -> (
        HcSocketStream,
        PathBuf,
        crate::test_env::TempUnixSocketGuard,
    ) {
        use std::io::Write;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let socket_path = PathBuf::from(format!(
            "/tmp/hc-cold-{label}-{}-{nonce}.sock",
            std::process::id()
        ));
        let guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();
        // The peer reports the accepted connection, then waits for the client to
        // finish connecting before it disappears.
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (close_tx, close_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            accepted_tx.send(()).unwrap();
            if !pending.is_empty() {
                stream.write_all(pending).unwrap();
                stream.flush().unwrap();
            }
            close_rx.recv().unwrap();
            drop(stream);
        });
        let stream = connect_hc_socket(&socket_path, Duration::from_millis(500)).unwrap();
        accepted_rx.recv().unwrap();
        // Only now, with the client's socket fully configured, may the peer
        // close; `join` then guarantees the close happened before the I/O.
        close_tx.send(()).unwrap();
        handle.join().unwrap();
        (stream, socket_path, guard)
    }

    /// #1124: a peer that is already gone when the client starts waiting must
    /// still be a clean, classifiable `unexpected_eof`.
    ///
    /// macOS rejects `setsockopt` with `EINVAL` once the peer has closed its end,
    /// so the old per-chunk timeout re-arm aborted the call with
    /// `herdr_core_socket_error` before `read` could report the EOF.
    #[cfg(unix)]
    #[test]
    fn closed_peer_before_first_read_stays_unexpected_eof() {
        let read_code = |label: &str, pending: &'static [u8]| {
            let (mut stream, socket_path, _guard) = connect_to_closed_peer(label, pending);
            let deadline = Instant::now() + Duration::from_secs(5);
            read_hc_line(&mut stream, &socket_path, deadline, Duration::from_secs(5))
                .map_err(|error| error.code)
        };

        // Pure EOF, and EOF behind a partial line that never gets its newline.
        assert_eq!(read_code("eof", b"").unwrap_err(), "unexpected_eof");
        assert_eq!(
            read_code("partial", b"partial-without-newline").unwrap_err(),
            "unexpected_eof"
        );
    }

    /// #1124: arming the write timeout on a connection the peer already closed
    /// must not become the reported failure.
    ///
    /// macOS rejects that `setsockopt` with `EINVAL` in exactly this state, so the
    /// arming stays best-effort and the real `write` outcome is what gets
    /// classified (a transport error, never a clean EOF or a timeout).
    #[cfg(unix)]
    #[test]
    fn closed_peer_write_arming_is_best_effort_and_the_write_reports_the_real_error() {
        use std::io::Write;

        let (mut stream, socket_path, _guard) = connect_to_closed_peer("write", b"");
        hc_arm_write_timeout(&stream, Duration::from_millis(500))
            .expect("arming a closed connection must not fail the call");
        let error = stream
            .write_all(b"{\"jsonrpc\":\"2.0\"}\n")
            .expect_err("a write to a closed peer cannot succeed");
        assert_ne!(
            error.kind(),
            std::io::ErrorKind::InvalidInput,
            "the write must report the transport failure, not an arming argument error: {error}"
        );
        assert_eq!(
            map_hc_io_error(error, &socket_path).code,
            "herdr_core_socket_error"
        );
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
        assert!(!crate::mcp::is_read_only_client_request_method(
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD
        ));
        assert!(crate::mcp::is_read_only_client_request_method(
            crate::progressive_skills::CORE_TERMINALS_READ_METHOD
        ));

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

    #[cfg(unix)]
    #[test]
    fn connect_hc_socket_nonblocking_connects_and_fails_fast_on_missing() {
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_root = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let missing = tmp_root.join(format!("hc-nb-miss-{}-{nonce}.sock", std::process::id()));
        let err = connect_hc_socket(&missing, Duration::from_millis(50)).unwrap_err();
        assert_eq!(err.code, "herdr_core_unreachable");
        assert_eq!(
            err.session_detail.as_deref().map(|d| d.detail),
            Some("socket_missing")
        );

        let live = tmp_root.join(format!("hc-nb-live-{}-{nonce}.sock", std::process::id()));
        let _guard = crate::test_env::TempUnixSocketGuard::file(&live);
        let listener = UnixListener::bind(&live).unwrap();
        let accept_thread = std::thread::spawn(move || listener.accept().unwrap());
        let stream = connect_hc_socket(&live, Duration::from_secs(1)).unwrap();
        let (_accepted, _) = accept_thread.join().unwrap();
        drop(stream);
    }

    #[cfg(unix)]
    #[test]
    fn hc_wait_connect_times_out_via_poll_without_spawning_threads() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };

        let flags = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        assert_eq!(
            unsafe {
                libc::fcntl(
                    write_fd.as_raw_fd(),
                    libc::F_SETFL,
                    flags | libc::O_NONBLOCK,
                )
            },
            0
        );

        // Fill the pipe buffer until `POLLOUT` clears so `hc_wait_connect`
        // must hit the poll timeout deterministically.
        let chunk = [0x55u8; 4096];
        loop {
            let rc =
                unsafe { libc::write(write_fd.as_raw_fd(), chunk.as_ptr().cast(), chunk.len()) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
                break;
            }
        }

        let start = Instant::now();
        let err = hc_wait_connect(write_fd.as_raw_fd(), start + Duration::from_millis(30))
            .expect_err("full pipe must time out on POLLOUT");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "poll timeout took too long: {:?}",
            start.elapsed()
        );
        drop(read_fd);
        drop(write_fd);
    }

    #[cfg(unix)]
    #[test]
    fn connect_hc_socket_saturated_backlog_stays_bounded_without_leaking() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_root = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let socket_path = tmp_root.join(format!("hc-backlog-{}-{nonce}.sock", std::process::id()));
        let _guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);

        let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
        assert!(raw >= 0);
        let listener_fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        let bytes = socket_path.as_os_str().as_bytes();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                addr.sun_path.as_mut_ptr().cast::<u8>(),
                bytes.len(),
            );
        }
        let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
        let addr_len = (path_offset + bytes.len() + 1) as libc::socklen_t;
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            addr.sun_len = addr_len as u8;
        }
        assert_eq!(
            unsafe {
                libc::bind(
                    listener_fd.as_raw_fd(),
                    (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                    addr_len,
                )
            },
            0
        );
        assert_eq!(unsafe { libc::listen(listener_fd.as_raw_fd(), 1) }, 0);

        // Fill the un-accepted listen queue so subsequent connects hit backlog pressure.
        let mut held = Vec::new();
        for _ in 0..32 {
            match connect_unix_stream_with_timeout(&socket_path, Duration::from_millis(15)) {
                Ok(stream) => held.push(stream),
                Err(_) => break,
            }
        }
        assert!(
            !held.is_empty(),
            "at least one socket should fit in the listen backlog"
        );

        for _ in 0..5 {
            let start = Instant::now();
            let err = connect_hc_socket(&socket_path, Duration::from_millis(35))
                .expect_err("saturated backlog must not connect without accept");
            assert!(
                start.elapsed() < Duration::from_millis(500),
                "saturated connect exceeded timeout bound: {:?}",
                start.elapsed()
            );
            assert!(
                matches!(err.code.as_str(), "timeout" | "herdr_core_unreachable"),
                "unexpected error code: {:?}",
                err
            );
            assert_eq!(
                err.session_detail.as_deref().map(|d| d.detail),
                Some("connect_failed")
            );
        }
        drop(held);
        drop(listener_fd);
    }

    #[cfg(unix)]
    #[test]
    fn core_send_with_deadline_shares_single_budget_across_hello_and_send() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_root = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let socket_path = tmp_root.join(format!(
            "hc-shared-deadline-{}-{nonce}.sock",
            std::process::id()
        ));
        let _guard = crate::test_env::TempUnixSocketGuard::file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        let (hello_seen_tx, hello_seen_rx) = std::sync::mpsc::channel::<()>();
        let (hello_release_tx, hello_release_rx) = std::sync::mpsc::channel::<()>();
        let (send_seen_tx, send_seen_rx) = std::sync::mpsc::channel::<()>();
        let (send_release_tx, send_release_rx) = std::sync::mpsc::channel::<()>();
        let (late_send_seen_tx, late_send_seen_rx) = std::sync::mpsc::channel::<()>();
        let (late_send_release_tx, late_send_release_rx) = std::sync::mpsc::channel::<()>();
        let send_count = Arc::new(AtomicU64::new(0));
        let send_count_bg = Arc::clone(&send_count);

        let handle = std::thread::spawn(move || {
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let hello_req: Value = serde_json::from_str(&line).unwrap();
                if idx == 0 {
                    // Subcase 1: hold hello past client's deadline.
                    let _ = hello_seen_tx.send(());
                    let _ = hello_release_rx.recv_timeout(Duration::from_secs(2));
                    continue;
                }
                let hello_reply = json!({
                    "jsonrpc": "2.0",
                    "id": hello_req["id"],
                    "result": {
                        "generation": 1,
                        "version": "0.1.22-test",
                        "core": {"id": "core-deadline-id", "name": "deadline-test"},
                        "framed": false,
                        "methods": ["hello", "terminal.send"],
                        "features": ["framed"]
                    }
                });
                let _ = writeln!(stream, "{hello_reply}");
                let _ = stream.flush();

                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                if req["method"] == "terminal.send" {
                    send_count_bg.fetch_add(1, Ordering::SeqCst);
                }
                if idx == 1 {
                    // Subcase 2: hello succeeded quickly, now stall terminal.send past shared deadline.
                    let _ = send_seen_tx.send(());
                    let _ = send_release_rx.recv_timeout(Duration::from_secs(2));
                    continue;
                }
                // Subcase 3: reply to terminal.send arrives only after deadline.
                let _ = late_send_seen_tx.send(());
                let _ = late_send_release_rx.recv_timeout(Duration::from_secs(2));
                let late_reply = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {"turn": 1, "started": true, "status": "idle"}
                });
                let _ = writeln!(stream, "{late_reply}");
                let _ = stream.flush();
            }
        });

        let selection = RuntimeBackendSelection {
            backend: RuntimeBackend::Tui,
            source: "default",
            herdr_core_socket: Some(socket_path),
        };
        let params = json!({"terminal": "t16", "text": "ping"});

        // Subcase 1: deadline expires during hello -> not_delivered, zero terminal.send calls.
        let started1 = Instant::now();
        let res1 = herdr_core_explicit_call_with_deadline(
            &selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &params,
            Some(started1 + Duration::from_millis(80)),
        );
        let elapsed1 = started1.elapsed();
        hello_seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = hello_release_tx.send(());
        assert_eq!(res1["ok"], json!(false), "{res1}");
        assert_eq!(res1["code"], json!("timeout"), "{res1}");
        assert_eq!(res1["delivery_state"], json!("not_delivered"), "{res1}");
        assert_eq!(send_count.load(Ordering::SeqCst), 0);
        assert!(elapsed1 < Duration::from_secs(2), "elapsed1={elapsed1:?}");

        // Subcase 2: hello passes, terminal.send stalls past shared deadline -> unknown (<2s, not 10s).
        let started2 = Instant::now();
        let res2 = herdr_core_explicit_call_with_deadline(
            &selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &params,
            Some(started2 + Duration::from_millis(120)),
        );
        let elapsed2 = started2.elapsed();
        send_seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let _ = send_release_tx.send(());
        assert_eq!(res2["ok"], json!(false), "{res2}");
        assert_eq!(res2["code"], json!("timeout"), "{res2}");
        assert_eq!(res2["delivery_state"], json!("unknown"), "{res2}");
        assert!(elapsed2 < Duration::from_secs(2), "elapsed2={elapsed2:?}");

        // Subcase 3: late terminal.send reply arriving after deadline is never accepted as ok.
        let started3 = Instant::now();
        let res3 = herdr_core_explicit_call_with_deadline(
            &selection,
            None,
            crate::progressive_skills::CORE_TERMINALS_SEND_METHOD,
            &params,
            Some(started3 + Duration::from_millis(100)),
        );
        late_send_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        let _ = late_send_release_tx.send(());
        assert_eq!(res3["ok"], json!(false), "{res3}");
        assert_eq!(res3["code"], json!("timeout"), "{res3}");
        assert_eq!(res3["delivery_state"], json!("unknown"), "{res3}");

        handle.join().unwrap();
    }
}
