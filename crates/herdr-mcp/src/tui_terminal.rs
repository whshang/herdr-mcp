//! Read-only Herdr TUI (`herdr.sock`) terminal backend
//! (`herdr_mcp.terminal.{list,read,search}`, 1.5 slice B3).
//!
//! Security and contract invariants:
//! - Built-in local endpoint alias `"tui"` (G1): resolved from `paths.rs`
//!   (`HERDR_SOCKET_PATH`, else `~/.config/herdr/herdr.sock` on Unix) with zero
//!   new config registration and zero silent fallback to Core/tmux/Rex.
//! - Reuses `HerdrClient` read calls (`ping`, `pane.list`, `pane.get`,
//!   `pane.read`) with same-UID verification and connected-socket peer PID
//!   observation on Unix. Strictly read-only: never mutates, never auto-starts a
//!   Herdr TUI server, and never leaks raw socket paths in output.
//! - Identity per design table:
//!   - `endpoint_identity` = `tui_ep_<16-hex>` (SHA-256 of resolved socket path,
//!     same method as `tmux_ep_*` and `rex_ep_*`)
//!   - `endpoint_generation` = `tuigen_<peer_pid>_<dev>_<ino>` (`ping` carries no
//!     instance id); `None` when generation cannot be established
//!   - `object_id` = canonical pane ID `w<id>:p<id>` (valid only within one
//!     server; agent names and `@role` are dispatch selectors, never identity)
//!   - `object_generation` = `<endpoint_generation>:<pane_id>:<terminal_id>`
//!     (or `<endpoint_generation>:<pane_id>` when `terminal_id` is absent; `None`
//!     when `endpoint_generation` cannot be established)
//!   - `terminal_ref` = 6-segment
//!     `tui_ref_v1|tui|<endpoint_identity>|<endpoint_generation_or_unknown>|<pane_id>|<terminal_id_or_none>`
//! - Generation drift / unestablished generation:
//!   - Server restart changes `endpoint_generation`; reads using an old
//!     `tui_ref_v1` for the same `endpoint_identity` re-resolve by `pane_id` and
//!     surface `endpoint_generation_changed: true` plus
//!     `previous_endpoint_generation`.
//!   - When generation cannot be established (`endpoint_generation: None`),
//!     reads may re-resolve while surfacing `generation_established: false`;
//!     explicit `expected_generation` fails closed, and all write verbs remain
//!     refused at the router boundary (`write_refused`).

use std::num::NonZeroI32;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::herdr::{HerdrClient, HerdrError, HerdrSendPhase};
use crate::progressive_skills::{TERMINAL_READ_METHOD, TERMINAL_SEARCH_METHOD};
use crate::tmux_terminal::{
    ReadSource, apply_timeout_flags, optional_endpoint_alias, optional_non_empty_string,
    sanitize_terminal_plain_text, search_literal_lines, truncate_utf8_prefix,
};

pub(crate) const TUI_BUILTIN_ALIAS: &str = "tui";
pub(crate) const TUI_REF_PREFIX: &str = "tui_ref_v1|";
pub(crate) const TUI_GENERATION_PREFIX: &str = "tuigen_";
const TUI_GENERATION_UNKNOWN: &str = "tuigen_unknown";
const TUI_TERMINAL_ID_NONE: &str = "none";
const TUI_RPC_MAX_TIMEOUT: Duration = Duration::from_secs(5);
const SEARCH_LINE_EXCERPT_MAX_BYTES: usize = 512;

/// Built-in Herdr TUI endpoint resolution state supplied to `terminal_router`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum TuiEndpointConfig {
    /// Omitted by callers where built-in TUI is excluded (e.g., remote
    /// allowlist projection or core/tmux/rex-only test entrypoints).
    Disabled,
    /// Built-in TUI endpoint bound to a resolved local socket path (`paths.rs`).
    Configured(PathBuf),
    /// Built-in TUI endpoint whose socket path could not be resolved.
    Unconfigured(String),
}

impl TuiEndpointConfig {
    pub(crate) fn is_enabled(&self) -> bool {
        match self {
            Self::Disabled => false,
            Self::Configured(_) | Self::Unconfigured(_) => true,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TuiError {
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) retryable: bool,
    pub(crate) delivery_state: &'static str,
}

impl TuiError {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            delivery_state: "not_delivered",
        }
    }

    pub(crate) fn retryable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: true,
            delivery_state: "not_delivered",
        }
    }

    pub(crate) fn deadline_exceeded(message: impl Into<String>) -> Self {
        Self::retryable("deadline_exceeded", message)
    }

    pub(crate) fn unknown(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            delivery_state: "unknown",
        }
    }

    pub(crate) fn from_herdr_write_error(
        error: HerdrError,
        socket_path: &Path,
        deadline: Instant,
    ) -> Self {
        match error.send_phase {
            HerdrSendPhase::BeforeWrite => map_herdr_error(error, socket_path, deadline, false),
            HerdrSendPhase::AfterWriteStarted => {
                let message = sanitize_socket_from_message(&error.message, socket_path);
                let code = match error.code.as_str() {
                    "timeout" => {
                        if Instant::now() >= deadline {
                            "deadline_exceeded"
                        } else {
                            "tui_timeout"
                        }
                    }
                    "socket_missing" | "connection_refused" | "socket_error" | "unexpected_eof" => {
                        "herdr_tui_unreachable"
                    }
                    other => other,
                };
                Self::unknown(code, message)
            }
        }
    }

    pub(crate) fn from_herdr_read_error(
        error: HerdrError,
        socket_path: &Path,
        deadline: Instant,
    ) -> Self {
        map_herdr_error(error, socket_path, deadline, false)
    }

    pub(crate) fn into_json(self, method: &str) -> Value {
        let mut obj = json!({
            "ok": false,
            "code": self.code,
            "method": method,
            "runtime": "tui",
            "fallback_allowed": false,
            "delivery_state": self.delivery_state,
            "retryable": self.retryable,
            "message": self.message,
        });
        apply_timeout_flags(&mut obj, &self.code, false);
        obj
    }
}

pub(crate) fn capabilities_json() -> Value {
    json!({
        "list": "supported",
        "get": "supported",
        "read": "supported",
        "search": "supported",
        "wait": "supported",
        "events": "supported",
        "run": "supported",
        "send": "supported",
        "keys": "supported",
        "kill": "supported",
        "put": "supported",
        "label": "unsupported",
        "rm": "unsupported",
        "send_keys": "unsupported",
        "send_text": "unsupported",
        "exec": "supported",
        "dispatch_agent": "supported",
    })
}

/// Hashed endpoint identity for a resolved TUI socket path, using the exact
/// same SHA-256 8-byte lowercase hex method as `tmux_ep_*` and `rex_ep_*`.
pub(crate) fn endpoint_identity_for_socket(socket_path: &str) -> String {
    let digest = Sha256::digest(socket_path.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("tui_ep_{hex}")
}

pub(crate) fn endpoint_identity_for_path(socket_path: &Path) -> String {
    endpoint_identity_for_socket(&socket_path.to_string_lossy())
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TuiEndpointInfo {
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) protocol: Option<u64>,
}

impl TuiEndpointInfo {
    pub(crate) fn generation_established(&self) -> bool {
        self.endpoint_generation.is_some()
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TuiPaneRecord {
    pub(crate) pane_id: String,
    pub(crate) terminal_id: Option<String>,
    pub(crate) workspace_id: Option<String>,
    pub(crate) tab_id: Option<String>,
    pub(crate) focused: bool,
    pub(crate) cwd: Option<String>,
    pub(crate) foreground_cwd: Option<String>,
    pub(crate) title: Option<String>,
    pub(crate) agent_status: Option<String>,
    pub(crate) state_change_seq: Option<u64>,
    pub(crate) completion_seq: Option<u64>,
    pub(crate) viewport_rows: Option<u64>,
    pub(crate) revision: Option<u64>,
}

impl TuiPaneRecord {
    pub(crate) fn object_generation(&self, info: &TuiEndpointInfo) -> Option<String> {
        let ep_gen = info.endpoint_generation.as_deref()?;
        Some(match self.terminal_id.as_deref() {
            Some(tid) => format!("{ep_gen}:{}:{tid}", self.pane_id),
            None => format!("{ep_gen}:{}", self.pane_id),
        })
    }

    pub(crate) fn terminal_ref(&self, info: &TuiEndpointInfo) -> String {
        let ep_gen = info
            .endpoint_generation
            .as_deref()
            .unwrap_or(TUI_GENERATION_UNKNOWN);
        let tid = self.terminal_id.as_deref().unwrap_or(TUI_TERMINAL_ID_NONE);
        format!(
            "tui_ref_v1|{TUI_BUILTIN_ALIAS}|{}|{ep_gen}|{}|{tid}",
            info.endpoint_identity, self.pane_id
        )
    }

    /// Metadata-only projection for `herdr_mcp.terminal.list` (G6: never
    /// includes screen body, preview, raw argv, or socket path).
    pub(crate) fn to_list_json(&self, info: &TuiEndpointInfo) -> Value {
        let target = format!("tui:{}", self.pane_id);
        let object_generation = self.object_generation(info);
        let terminal_ref = self.terminal_ref(info);
        json!({
            "runtime": "tui",
            "backend_kind": "tui",
            "backend_instance": TUI_BUILTIN_ALIAS,
            "endpoint_identity": info.endpoint_identity,
            "endpoint_generation": info.endpoint_generation,
            "generation_established": info.generation_established(),
            "nesting": {"state": "unknown"},
            "pane_id": self.pane_id,
            "workspace_id": self.workspace_id,
            "tab_id": self.tab_id,
            "terminal_id": self.terminal_id,
            "target": target,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "tui",
                "backend_instance": TUI_BUILTIN_ALIAS,
                "endpoint_identity": info.endpoint_identity,
                "endpoint_generation": info.endpoint_generation,
                "object_id": self.pane_id,
                "object_generation": object_generation,
            },
            "focused": self.focused,
            "cwd": self.cwd,
            "foreground_cwd": self.foreground_cwd,
            "title": self.title,
            "agent_status": self.agent_status,
            "state_change_seq": self.state_change_seq,
            "completion_seq": self.completion_seq,
            "viewport_rows": self.viewport_rows,
            "revision": self.revision,
            "capabilities": capabilities_json(),
        })
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TuiListResult {
    pub(crate) info: TuiEndpointInfo,
    pub(crate) panes: Vec<TuiPaneRecord>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct ParsedTuiTerminalRef {
    pub(crate) backend_instance: String,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: Option<String>,
    pub(crate) pane_id: String,
    pub(crate) terminal_id: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct ResolvedTuiTarget {
    pub(crate) info: TuiEndpointInfo,
    pub(crate) record: TuiPaneRecord,
    pub(crate) from_terminal_ref: bool,
    pub(crate) endpoint_generation_changed: bool,
    pub(crate) previous_endpoint_generation: Option<String>,
    pub(crate) expected_generation: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TuiReadSnapshot {
    pub(crate) info: TuiEndpointInfo,
    pub(crate) endpoint_generation_changed: bool,
    pub(crate) previous_endpoint_generation: Option<String>,
    pub(crate) requested_source: ReadSource,
    pub(crate) captured_source: String,
    pub(crate) status: &'static str,
    pub(crate) complete: bool,
    pub(crate) truncated: bool,
    pub(crate) total_bytes: usize,
    pub(crate) truncated_bytes: usize,
    pub(crate) lines_returned: usize,
    pub(crate) bytes_returned: usize,
    pub(crate) revision: Option<u64>,
    pub(crate) snapshot_id: String,
    pub(crate) text: String,
}

fn is_valid_token(raw: &str, max_len: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max_len
        && !raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '|')
}

fn is_valid_endpoint_identity(raw: &str) -> bool {
    let Some(hex) = raw.strip_prefix("tui_ep_") else {
        return false;
    };
    hex.len() == 16
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Canonical Herdr TUI pane ID validator, aligned with `prompt.rs`'s
/// `is_legacy_tui_pane_id` (`w<1..=16 alnum>:p<1..=16 alnum>`).
pub(crate) fn is_valid_tui_pane_id(raw: &str) -> bool {
    let Some((workspace, pane)) = raw.split_once(':') else {
        return false;
    };
    if pane.contains(':') {
        return false;
    }
    let Some(w_id) = workspace.strip_prefix('w') else {
        return false;
    };
    let Some(p_id) = pane.strip_prefix('p') else {
        return false;
    };
    !w_id.is_empty()
        && w_id.len() <= 16
        && w_id.bytes().all(|b| b.is_ascii_alphanumeric())
        && !p_id.is_empty()
        && p_id.len() <= 16
        && p_id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Validates an established TUI endpoint generation `tuigen_<pid>_<dev>_<ino>`.
/// `"tuigen_unknown"` intentionally returns `None` so an unestablished
/// generation can never satisfy a strict generation pin.
pub(crate) fn parse_tui_endpoint_generation(raw: &str) -> Option<(i32, u64, u64)> {
    if raw
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '|')
    {
        return None;
    }
    let rest = raw.strip_prefix(TUI_GENERATION_PREFIX)?;
    let mut parts = rest.split('_');
    let pid_text = parts.next()?;
    let dev_text = parts.next()?;
    let ino_text = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decimal = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !decimal(pid_text) || !decimal(dev_text) || !decimal(ino_text) {
        return None;
    }
    let pid = pid_text.parse::<i32>().ok().and_then(NonZeroI32::new)?;
    if pid.get() <= 0 {
        return None;
    }
    let dev = dev_text.parse::<u64>().ok()?;
    let ino = ino_text.parse::<u64>().ok()?;
    Some((pid.get(), dev, ino))
}

/// Parses `tui:<pane_id>` (e.g. `tui:w1:p1`). Rejects bare pane IDs, agent
/// names, `@role` selectors, repeated schemes, and `/` machine segments.
pub(crate) fn parse_tui_target(raw: &str) -> Result<String, TuiError> {
    let Some(rest) = raw.strip_prefix("tui:") else {
        return Err(TuiError::new(
            "invalid_target",
            format!("target '{raw}' must start with 'tui:'"),
        ));
    };
    if rest.is_empty() || !is_valid_token(rest, 128) {
        return Err(TuiError::new(
            "invalid_target",
            format!("tui target '{raw}' must be a canonical pane ID (e.g. 'tui:w1:p1')"),
        ));
    }
    if rest.starts_with("tui:")
        || rest.starts_with("core:")
        || rest.starts_with("tmux:")
        || rest.starts_with("rex:")
        || rest.contains('/')
    {
        return Err(TuiError::new(
            "invalid_target",
            format!("tui target '{raw}' must not repeat a scheme prefix or contain '/'"),
        ));
    }
    if rest.starts_with('@') {
        return Err(TuiError::new(
            "invalid_target",
            format!(
                "role selector '{raw}' is a dispatch selector, not a canonical TUI pane identity (expected 'tui:w<id>:p<id>')"
            ),
        ));
    }
    if !is_valid_tui_pane_id(rest) {
        return Err(TuiError::new(
            "invalid_target",
            format!(
                "tui target '{raw}' must be a canonical pane ID (e.g. 'tui:w1:p1'); agent names and roles are not terminal identities"
            ),
        ));
    }
    Ok(rest.to_owned())
}

/// Parses a 6-segment `tui_ref_v1|tui|<endpoint_identity>|<endpoint_generation_or_unknown>|<pane_id>|<terminal_id_or_none>`.
pub(crate) fn parse_tui_terminal_ref(raw: &str) -> Result<ParsedTuiTerminalRef, TuiError> {
    if raw.chars().any(char::is_control) {
        return Err(TuiError::new(
            "invalid_target",
            "terminal_ref must not contain control characters",
        ));
    }
    let parts: Vec<&str> = raw.split('|').collect();
    if parts.len() != 6 || parts[0] != "tui_ref_v1" {
        return Err(TuiError::new(
            "invalid_target",
            "malformed tui terminal_ref (expected tui_ref_v1|tui|endpoint_identity|endpoint_generation|pane_id|terminal_id)",
        ));
    }
    if parts[1] != TUI_BUILTIN_ALIAS {
        return Err(TuiError::new(
            "invalid_target",
            format!(
                "malformed tui terminal_ref backend_instance '{}' (expected '{TUI_BUILTIN_ALIAS}')",
                parts[1]
            ),
        ));
    }
    if !is_valid_endpoint_identity(parts[2]) {
        return Err(TuiError::new(
            "invalid_target",
            "malformed endpoint_identity in tui terminal_ref (expected tui_ep_<16-hex>)",
        ));
    }
    let endpoint_generation = if parts[3] == TUI_GENERATION_UNKNOWN {
        None
    } else if parse_tui_endpoint_generation(parts[3]).is_some() {
        Some(parts[3].to_owned())
    } else {
        return Err(TuiError::new(
            "invalid_target",
            "malformed endpoint_generation in tui terminal_ref (expected tuigen_<pid>_<dev>_<ino> or tuigen_unknown)",
        ));
    };
    if !is_valid_tui_pane_id(parts[4]) {
        return Err(TuiError::new(
            "invalid_target",
            "malformed pane_id in tui terminal_ref (expected w<id>:p<id>)",
        ));
    }
    let terminal_id = if parts[5] == TUI_TERMINAL_ID_NONE {
        None
    } else if is_valid_token(parts[5], 128) {
        Some(parts[5].to_owned())
    } else {
        return Err(TuiError::new(
            "invalid_target",
            "malformed terminal_id in tui terminal_ref",
        ));
    };
    Ok(ParsedTuiTerminalRef {
        backend_instance: parts[1].to_owned(),
        endpoint_identity: parts[2].to_owned(),
        endpoint_generation,
        pane_id: parts[4].to_owned(),
        terminal_id,
    })
}

fn socket_dev_ino(socket_path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(socket_path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
        None
    }
}

/// Combines server peer PID with pre/post socket `(dev, ino)` into an
/// established `tuigen_<pid>_<dev>_<ino>` string. Returns `None` if any piece
/// is missing or if the socket inode changed around the call.
pub(crate) fn build_endpoint_generation(
    peer_pid: Option<i32>,
    stat_before: Option<(u64, u64)>,
    stat_after: Option<(u64, u64)>,
) -> Option<String> {
    let pid = peer_pid.filter(|&pid| pid > 0)?;
    let (dev, ino) = stat_before?;
    if stat_after != Some((dev, ino)) {
        return None;
    }
    Some(format!("{TUI_GENERATION_PREFIX}{pid}_{dev}_{ino}"))
}

fn sanitize_socket_from_message(message: &str, socket_path: &Path) -> String {
    let raw_path = socket_path.to_string_lossy();
    if raw_path.is_empty() || !message.contains(raw_path.as_ref()) {
        return message.to_owned();
    }
    message.replace(raw_path.as_ref(), "<tui-socket>")
}

fn map_herdr_error(
    error: HerdrError,
    socket_path: &Path,
    deadline: Instant,
    from_terminal_ref: bool,
) -> TuiError {
    let message = sanitize_socket_from_message(&error.message, socket_path);
    match error.code.as_str() {
        "timeout" => {
            if Instant::now() >= deadline {
                TuiError::deadline_exceeded(message)
            } else {
                TuiError::retryable("tui_timeout", message)
            }
        }
        "socket_missing" => TuiError::new("herdr_tui_unreachable", message),
        "connection_refused" | "socket_error" | "unexpected_eof" => {
            TuiError::retryable("herdr_tui_unreachable", message)
        }
        "pane_not_found" | "not_found" => {
            let code = if from_terminal_ref {
                "stale_target"
            } else {
                "target_not_found"
            };
            TuiError::new(code, message)
        }
        "tui_peer_uid_mismatch" => TuiError::new("tui_peer_uid_mismatch", message),
        other => TuiError::new(other, message),
    }
}

fn tui_rpc(
    client: &HerdrClient,
    socket_path: &Path,
    method: &str,
    params: Value,
    deadline: Instant,
    from_terminal_ref: bool,
) -> Result<(Value, Option<String>), TuiError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(TuiError::deadline_exceeded(format!(
            "overall deadline exceeded before calling Herdr TUI '{method}'"
        )));
    }
    let timeout = remaining.min(TUI_RPC_MAX_TIMEOUT);
    let stat_before = socket_dev_ino(socket_path);
    let (value, peer_pid) = client
        .call_with_timeout_and_peer_pid(method, params, timeout)
        .map_err(|err| map_herdr_error(err, socket_path, deadline, from_terminal_ref))?;
    let stat_after = socket_dev_ino(socket_path);
    let generation = build_endpoint_generation(peer_pid, stat_before, stat_after);
    Ok((value, generation))
}

fn parse_pane_record(raw: &Value) -> Result<TuiPaneRecord, TuiError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| TuiError::new("parse_error", "herdr-tui pane entry must be an object"))?;
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .filter(|id| is_valid_tui_pane_id(id))
        .ok_or_else(|| {
            TuiError::new(
                "parse_error",
                "herdr-tui pane entry missing valid canonical 'pane_id'",
            )
        })?
        .to_owned();
    let terminal_id = obj
        .get("terminal_id")
        .and_then(Value::as_str)
        .filter(|tid| is_valid_token(tid, 128) && *tid != TUI_TERMINAL_ID_NONE)
        .map(str::to_owned);
    let viewport_rows = obj
        .get("scroll")
        .and_then(Value::as_object)
        .and_then(|scroll| scroll.get("viewport_rows"))
        .and_then(Value::as_u64);
    let agent_obj = obj.get("agent").and_then(Value::as_object);
    let agent_status = obj
        .get("agent_status")
        .and_then(Value::as_str)
        .or_else(|| {
            agent_obj
                .and_then(|a| a.get("agent_status"))
                .and_then(Value::as_str)
        })
        .map(str::to_owned);
    let state_change_seq = obj
        .get("state_change_seq")
        .and_then(Value::as_u64)
        .or_else(|| {
            agent_obj
                .and_then(|a| a.get("state_change_seq"))
                .and_then(Value::as_u64)
        });
    let completion_seq = obj
        .get("completion_seq")
        .and_then(Value::as_u64)
        .or_else(|| {
            agent_obj
                .and_then(|a| a.get("completion_seq"))
                .and_then(Value::as_u64)
        });
    Ok(TuiPaneRecord {
        pane_id,
        terminal_id,
        workspace_id: obj
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tab_id: obj.get("tab_id").and_then(Value::as_str).map(str::to_owned),
        focused: obj.get("focused").and_then(Value::as_bool).unwrap_or(false),
        cwd: obj.get("cwd").and_then(Value::as_str).map(str::to_owned),
        foreground_cwd: obj
            .get("foreground_cwd")
            .and_then(Value::as_str)
            .map(str::to_owned),
        title: obj.get("title").and_then(Value::as_str).map(str::to_owned),
        agent_status,
        state_change_seq,
        completion_seq,
        viewport_rows,
        revision: obj.get("revision").and_then(Value::as_u64),
    })
}

fn compute_tui_snapshot_id(object_key: &str, captured_source: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(object_key.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(captured_source.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("tui_snap_{hex}")
}

fn truncate_utf8_tail(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    (&input[start..], true)
}

fn keep_last_lines(input: &str, max_lines: usize) -> (String, bool) {
    if input.is_empty() {
        return (String::new(), false);
    }
    let trailing_newline = input.ends_with('\n');
    let lines: Vec<&str> = input.lines().collect();
    if lines.len() <= max_lines {
        return (input.to_owned(), false);
    }
    let slice = &lines[lines.len() - max_lines..];
    let mut out = slice.join("\n");
    if trailing_newline {
        out.push('\n');
    }
    (out, true)
}

/// Lists panes from the built-in local Herdr TUI endpoint (metadata only, never
/// reads pane bodies).
pub(crate) fn list_endpoint(
    socket_path: &Path,
    deadline: Instant,
) -> Result<TuiListResult, TuiError> {
    if Instant::now() >= deadline {
        return Err(TuiError::deadline_exceeded(
            "overall terminal.list deadline exceeded before contacting the tui endpoint",
        ));
    }
    let client = HerdrClient::new(socket_path);
    let (ping_resp, _ping_gen) = tui_rpc(&client, socket_path, "ping", json!({}), deadline, false)?;
    let version = ping_resp
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let protocol = ping_resp.get("protocol").and_then(Value::as_u64);

    let (list_resp, list_gen) = tui_rpc(
        &client,
        socket_path,
        "pane.list",
        json!({}),
        deadline,
        false,
    )?;
    let raw_panes = list_resp
        .get("panes")
        .and_then(Value::as_array)
        .ok_or_else(|| TuiError::new("parse_error", "herdr-tui pane.list missing panes[]"))?;
    let mut panes = Vec::with_capacity(raw_panes.len());
    for entry in raw_panes {
        panes.push(parse_pane_record(entry)?);
    }

    let info = TuiEndpointInfo {
        endpoint_identity: endpoint_identity_for_path(socket_path),
        endpoint_generation: list_gen,
        version,
        protocol,
    };
    Ok(TuiListResult { info, panes })
}

fn fetch_single_pane_record(
    client: &HerdrClient,
    socket_path: &Path,
    pane_id: &str,
    deadline: Instant,
    from_terminal_ref: bool,
) -> Result<(TuiPaneRecord, Option<String>), TuiError> {
    match tui_rpc(
        client,
        socket_path,
        "pane.get",
        json!({ "pane_id": pane_id }),
        deadline,
        from_terminal_ref,
    ) {
        Ok((resp, generation)) => {
            let raw_pane = resp.get("pane").unwrap_or(&resp);
            let record = parse_pane_record(raw_pane)?;
            Ok((record, generation))
        }
        Err(err) if matches!(err.code.as_str(), "unknown_method" | "method_not_found") => {
            let (list_resp, generation) = tui_rpc(
                client,
                socket_path,
                "pane.list",
                json!({}),
                deadline,
                from_terminal_ref,
            )?;
            let raw_panes = list_resp
                .get("panes")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    TuiError::new("parse_error", "herdr-tui pane.list missing panes[]")
                })?;
            for entry in raw_panes {
                let record = parse_pane_record(entry)?;
                if record.pane_id == pane_id {
                    return Ok((record, generation));
                }
            }
            let code = if from_terminal_ref {
                "stale_target"
            } else {
                "target_not_found"
            };
            Err(TuiError::new(
                code,
                format!("pane '{pane_id}' not found on Herdr TUI endpoint"),
            ))
        }
        Err(err) => Err(err),
    }
}

/// Resolves one Herdr TUI pane target or `tui_ref_v1` for read/search.
///
/// - When `endpoint_generation` changes across a server restart (or cannot be
///   established), reads re-resolve the pane by `pane_id` within the same
///   `endpoint_identity` and report `endpoint_generation_changed: true` /
///   `generation_established: false`.
/// - A mismatched `endpoint_identity` (ref from a different socket path), a
///   same-generation `terminal_id` replacement, or an explicit
///   `expected_generation` mismatch fails closed.
pub(crate) fn resolve_single_pane(
    socket_path: &Path,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Result<ResolvedTuiTarget, TuiError> {
    let explicit_alias = optional_endpoint_alias(object, "backend_instance")
        .map_err(|err| TuiError::new(err.code, err.message))?;
    if let Some(alias) = explicit_alias.as_deref()
        && alias != TUI_BUILTIN_ALIAS
    {
        return Err(TuiError::new(
            "endpoint_not_registered",
            format!(
                "tui endpoint alias '{alias}' does not match built-in alias '{TUI_BUILTIN_ALIAS}'"
            ),
        ));
    }

    let raw_ref = optional_non_empty_string(object, "terminal_ref", 512)
        .map_err(|err| TuiError::new(err.code, err.message))?;
    let raw_target = optional_non_empty_string(object, "target", 256)
        .map_err(|err| TuiError::new(err.code, err.message))?;
    let expected_generation = optional_non_empty_string(object, "expected_generation", 256)
        .map_err(|err| TuiError::new(err.code, err.message))?;

    if raw_ref.is_none() && raw_target.is_none() {
        return Err(TuiError::new(
            "invalid_params",
            "requires 'target' (e.g. 'tui:w1:p1') or 'terminal_ref'",
        ));
    }

    let parsed_ref = match raw_ref.as_deref() {
        Some(value) => Some(parse_tui_terminal_ref(value)?),
        None => None,
    };
    let parsed_target = match raw_target.as_deref() {
        Some(value) => Some(parse_tui_target(value)?),
        None => None,
    };

    if let (Some(reference), Some(target_pane_id)) = (&parsed_ref, &parsed_target)
        && reference.pane_id != *target_pane_id
    {
        return Err(TuiError::new(
            "invalid_target",
            format!(
                "target 'tui:{target_pane_id}' conflicts with terminal_ref pane_id '{}'",
                reference.pane_id
            ),
        ));
    }

    let current_endpoint_identity = endpoint_identity_for_path(socket_path);
    if let Some(reference) = &parsed_ref
        && reference.endpoint_identity != current_endpoint_identity
    {
        return Err(TuiError::new(
            "stale_generation",
            "tui endpoint_identity (resolved socket hash) does not match terminal_ref",
        ));
    }

    let pane_id = parsed_ref
        .as_ref()
        .map(|r| r.pane_id.as_str())
        .or(parsed_target.as_deref())
        .expect("at least one of terminal_ref or target is present");

    if Instant::now() >= deadline {
        return Err(TuiError::deadline_exceeded(
            "overall deadline exceeded before resolving the tui pane",
        ));
    }

    let from_terminal_ref = parsed_ref.is_some();
    let client = HerdrClient::new(socket_path);
    let (record, live_generation) = match fetch_single_pane_record(
        &client,
        socket_path,
        pane_id,
        deadline,
        from_terminal_ref,
    ) {
        Ok(resolved) => resolved,
        Err(err) if err.code == "stale_target" && parsed_ref.is_some() => {
            // `stale_target` from the fetch only means "absent"; whether that
            // absence is a confirmed removal depends on the generation. Probe
            // the endpoint: same generation proves positive absence
            // (`target_not_found`), a drifted generation proves nothing.
            let probed = tui_rpc(&client, socket_path, "ping", json!({}), deadline, false)
                .map(|(_, generation)| generation)
                .unwrap_or(None);
            let ref_generation = parsed_ref
                .as_ref()
                .and_then(|r| r.endpoint_generation.as_deref());
            if probed.is_some() && probed.as_deref() == ref_generation {
                return Err(TuiError::new(
                    "target_not_found",
                    format!(
                        "pane '{pane_id}' is confirmed absent within the verified tui generation"
                    ),
                ));
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };

    let info = TuiEndpointInfo {
        endpoint_identity: current_endpoint_identity,
        endpoint_generation: live_generation,
        version: None,
        protocol: None,
    };

    let mut endpoint_generation_changed = false;
    let mut previous_endpoint_generation = None;
    if let Some(reference) = parsed_ref {
        if reference.endpoint_generation == info.endpoint_generation
            && info.endpoint_generation.is_some()
        {
            if let (Some(ref_tid), Some(live_tid)) = (
                reference.terminal_id.as_deref(),
                record.terminal_id.as_deref(),
            ) && ref_tid != live_tid
            {
                return Err(TuiError::new(
                    "stale_target",
                    "tui pane object identity changed within the same server generation",
                ));
            }
        } else if reference.endpoint_generation != info.endpoint_generation {
            // Server restarted or generation could not be established on one
            // side: reads re-resolve by pane_id and surface the generation shift.
            endpoint_generation_changed = true;
            previous_endpoint_generation = reference.endpoint_generation;
        }
    }

    if let Some(expected) = expected_generation.as_deref() {
        let matches_endpoint = info.endpoint_generation.as_deref() == Some(expected);
        let matches_object = record.object_generation(&info).as_deref() == Some(expected);
        if !matches_endpoint && !matches_object {
            return Err(TuiError::new(
                "stale_generation",
                if info.endpoint_generation.is_none() {
                    "cannot verify expected_generation because TUI endpoint generation could not be established"
                } else {
                    "expected_generation does not match current tui endpoint or object generation"
                },
            ));
        }
    }

    Ok(ResolvedTuiTarget {
        info,
        record,
        from_terminal_ref,
        endpoint_generation_changed,
        previous_endpoint_generation,
        expected_generation,
    })
}

#[derive(Debug, Clone, Copy)]
struct TuiReadOptions {
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, Default)]
struct TuiReadPin<'a> {
    from_terminal_ref: bool,
    initial_endpoint_generation: Option<&'a str>,
    previous_endpoint_generation: Option<&'a str>,
    initial_endpoint_generation_changed: bool,
    expected_generation: Option<&'a str>,
}

fn tui_source_for(source: ReadSource) -> &'static str {
    match source {
        ReadSource::Visible => "visible",
        ReadSource::History => "recent",
    }
}

fn read_snapshot_for_record(
    socket_path: &Path,
    endpoint_identity: &str,
    record: &TuiPaneRecord,
    pin: TuiReadPin<'_>,
    options: TuiReadOptions,
) -> Result<TuiReadSnapshot, TuiError> {
    if Instant::now() >= options.deadline {
        return Err(TuiError::deadline_exceeded(
            "overall deadline exceeded before reading tui pane output",
        ));
    }
    let tui_source = tui_source_for(options.source);
    let client = HerdrClient::new(socket_path);
    let (resp, read_generation) = tui_rpc(
        &client,
        socket_path,
        "pane.read",
        json!({
            "pane_id": record.pane_id,
            "source": tui_source,
            "lines": options.lines,
        }),
        options.deadline,
        pin.from_terminal_ref,
    )?;

    let read_info = TuiEndpointInfo {
        endpoint_identity: endpoint_identity.to_owned(),
        endpoint_generation: read_generation,
        version: None,
        protocol: None,
    };

    if let Some(expected) = pin.expected_generation {
        let matches_endpoint = read_info.endpoint_generation.as_deref() == Some(expected);
        let matches_object = record.object_generation(&read_info).as_deref() == Some(expected);
        if !matches_endpoint && !matches_object {
            return Err(TuiError::new(
                "stale_generation",
                "expected_generation no longer matches tui endpoint or object generation during read",
            ));
        }
    }

    let shifted_during_read =
        pin.initial_endpoint_generation != read_info.endpoint_generation.as_deref();
    let endpoint_generation_changed = pin.initial_endpoint_generation_changed
        || shifted_during_read
        || pin
            .previous_endpoint_generation
            .is_some_and(|prev| read_info.endpoint_generation.as_deref() != Some(prev));
    let previous_endpoint_generation = if pin.previous_endpoint_generation.is_some() {
        pin.previous_endpoint_generation.map(str::to_owned)
    } else if shifted_during_read {
        pin.initial_endpoint_generation.map(str::to_owned)
    } else {
        None
    };

    let read_obj = resp.get("read").unwrap_or(&resp);
    let raw_text = ["text", "content", "output"]
        .into_iter()
        .find_map(|key| read_obj.get(key).and_then(Value::as_str))
        .unwrap_or("");
    let sanitized = sanitize_terminal_plain_text(raw_text);
    let total_bytes = sanitized.len();
    let (line_bounded, lines_clipped) = keep_last_lines(&sanitized, options.lines);
    let (byte_bounded, bytes_clipped) = truncate_utf8_tail(&line_bounded, options.max_bytes);
    let text = byte_bounded.to_owned();
    let truncated_bytes = total_bytes.saturating_sub(text.len());

    let upstream_truncated = read_obj
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let truncated = upstream_truncated || lines_clipped || bytes_clipped;
    let captured_source = read_obj
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or(tui_source)
        .to_owned();
    let unavailable = read_obj
        .get("unavailable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (status, complete) = if unavailable {
        ("unavailable", false)
    } else if truncated {
        ("truncated", false)
    } else {
        ("complete", true)
    };
    let revision = read_obj.get("revision").and_then(Value::as_u64);
    let lines_returned = if text.is_empty() {
        0
    } else {
        text.lines().count()
    };
    let bytes_returned = text.len();
    let snapshot_key = record
        .object_generation(&read_info)
        .unwrap_or_else(|| format!("{endpoint_identity}:{}", record.pane_id));
    let snapshot_id = compute_tui_snapshot_id(&snapshot_key, &captured_source, &text);

    Ok(TuiReadSnapshot {
        info: read_info,
        endpoint_generation_changed,
        previous_endpoint_generation,
        requested_source: options.source,
        captured_source,
        status,
        complete,
        truncated,
        total_bytes,
        truncated_bytes,
        lines_returned,
        bytes_returned,
        revision,
        snapshot_id,
        text,
    })
}

/// Handles `herdr_mcp.terminal.read` for a TUI target or `tui_ref_v1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_read(
    tui_config: &TuiEndpointConfig,
    object: &Map<String, Value>,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    deadline: Instant,
    write_enabled: bool,
    allow_object: impl Fn(&str) -> bool,
) -> Value {
    let method = TERMINAL_READ_METHOD;
    let socket_path = match tui_config {
        TuiEndpointConfig::Configured(path) => path.as_path(),
        TuiEndpointConfig::Unconfigured(reason) => {
            return TuiError::new("herdr_tui_socket_unconfigured", reason).into_json(method);
        }
        TuiEndpointConfig::Disabled => {
            return TuiError::new(
                "endpoint_not_registered",
                "built-in tui endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_pane(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };
    if !allow_object(&resolved.record.pane_id) {
        return crate::terminal_router::remote_object_not_allowed_json(
            method,
            TUI_BUILTIN_ALIAS,
            &resolved.record.pane_id,
        );
    }
    let snapshot = match read_snapshot_for_record(
        socket_path,
        &resolved.info.endpoint_identity,
        &resolved.record,
        TuiReadPin {
            from_terminal_ref: resolved.from_terminal_ref,
            initial_endpoint_generation: resolved.info.endpoint_generation.as_deref(),
            previous_endpoint_generation: resolved.previous_endpoint_generation.as_deref(),
            initial_endpoint_generation_changed: resolved.endpoint_generation_changed,
            expected_generation: resolved.expected_generation.as_deref(),
        },
        TuiReadOptions {
            source,
            lines,
            max_bytes,
            deadline,
        },
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => return err.into_json(method),
    };

    let object_generation = resolved.record.object_generation(&snapshot.info);
    let target = format!("tui:{}", resolved.record.pane_id);
    let terminal_ref = resolved.record.terminal_ref(&snapshot.info);

    json!({
        "ok": true,
        "runtime": "tui",
        "fallback_allowed": false,
        "backend_instance": TUI_BUILTIN_ALIAS,
        "endpoint_identity": snapshot.info.endpoint_identity,
        "endpoint_generation": snapshot.info.endpoint_generation,
        "generation_established": snapshot.info.generation_established(),
        "endpoint_generation_changed": snapshot.endpoint_generation_changed,
        "previous_endpoint_generation": snapshot.previous_endpoint_generation,
        "pane_id": resolved.record.pane_id,
        "workspace_id": resolved.record.workspace_id,
        "tab_id": resolved.record.tab_id,
        "terminal_id": resolved.record.terminal_id,
        "target": target,
        "terminal_ref": terminal_ref,
        "identity": {
            "backend_kind": "tui",
            "backend_instance": TUI_BUILTIN_ALIAS,
            "endpoint_identity": snapshot.info.endpoint_identity,
            "endpoint_generation": snapshot.info.endpoint_generation,
            "object_id": resolved.record.pane_id,
            "object_generation": object_generation,
        },
        "requested_source": snapshot.requested_source.as_str(),
        "captured_source": snapshot.captured_source,
        "status": snapshot.status,
        "complete": snapshot.complete,
        "truncated": snapshot.truncated,
        "lines_requested": lines,
        "lines_returned": snapshot.lines_returned,
        "max_bytes": max_bytes,
        "bytes_returned": snapshot.bytes_returned,
        "total_bytes": snapshot.total_bytes,
        "truncated_bytes": snapshot.truncated_bytes,
        "revision": snapshot.revision,
        "snapshot_id": snapshot.snapshot_id,
        "nesting": {"state": "unknown"},
        "plain_text": true,
        "text": snapshot.text,
        "capabilities": crate::terminal_router::tui_endpoint_capabilities_json(write_enabled),
    })
}

/// Handles single-target `herdr_mcp.terminal.search` for a TUI target or `tui_ref_v1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_search_single(
    tui_config: &TuiEndpointConfig,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    deadline: Instant,
    allow_object: impl Fn(&str) -> bool,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let socket_path = match tui_config {
        TuiEndpointConfig::Configured(path) => path.as_path(),
        TuiEndpointConfig::Unconfigured(reason) => {
            return TuiError::new("herdr_tui_socket_unconfigured", reason).into_json(method);
        }
        TuiEndpointConfig::Disabled => {
            return TuiError::new(
                "endpoint_not_registered",
                "built-in tui endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_pane(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };
    if !allow_object(&resolved.record.pane_id) {
        return crate::terminal_router::remote_object_not_allowed_json(
            method,
            TUI_BUILTIN_ALIAS,
            &resolved.record.pane_id,
        );
    }

    let mut errors: Vec<Value> = Vec::new();
    let mut deadline_exceeded = false;
    let mut matches: Vec<Value> = Vec::new();
    let mut truncated_panes = 0usize;
    let mut matches_truncated = false;
    let mut endpoint_generation = resolved.info.endpoint_generation.clone();
    let mut object_generation = resolved.record.object_generation(&resolved.info);
    let mut endpoint_generation_changed = resolved.endpoint_generation_changed;
    let mut previous_endpoint_generation = resolved.previous_endpoint_generation.clone();
    let searched_panes;

    match read_snapshot_for_record(
        socket_path,
        &resolved.info.endpoint_identity,
        &resolved.record,
        TuiReadPin {
            from_terminal_ref: resolved.from_terminal_ref,
            initial_endpoint_generation: resolved.info.endpoint_generation.as_deref(),
            previous_endpoint_generation: resolved.previous_endpoint_generation.as_deref(),
            initial_endpoint_generation_changed: resolved.endpoint_generation_changed,
            expected_generation: resolved.expected_generation.as_deref(),
        },
        TuiReadOptions {
            source,
            lines,
            max_bytes,
            deadline,
        },
    ) {
        Ok(snapshot) => {
            searched_panes = 1usize;
            endpoint_generation = snapshot.info.endpoint_generation.clone();
            object_generation = resolved.record.object_generation(&snapshot.info);
            endpoint_generation_changed = snapshot.endpoint_generation_changed;
            previous_endpoint_generation = snapshot.previous_endpoint_generation.clone();
            if !snapshot.complete {
                truncated_panes += 1;
            }
            let target = format!("tui:{}", resolved.record.pane_id);
            let terminal_ref = resolved.record.terminal_ref(&snapshot.info);
            for hit in search_literal_lines(&snapshot.text, query, case_sensitive) {
                if matches.len() >= max_matches {
                    matches_truncated = true;
                    break;
                }
                matches.push(json!({
                    "backend_instance": TUI_BUILTIN_ALIAS,
                    "endpoint_identity": snapshot.info.endpoint_identity,
                    "endpoint_generation": snapshot.info.endpoint_generation,
                    "pane_id": resolved.record.pane_id,
                    "target": target,
                    "terminal_ref": terminal_ref,
                    "line_number": hit.line_number,
                    "column": hit.column,
                    "line": truncate_utf8_prefix(&hit.line, SEARCH_LINE_EXCERPT_MAX_BYTES),
                    "snapshot_id": snapshot.snapshot_id,
                    "snapshot_status": snapshot.status,
                    "snapshot_complete": snapshot.complete,
                    "snapshot_truncated": snapshot.truncated,
                }));
            }
        }
        Err(err) => {
            searched_panes = 0usize;
            if err.code == "deadline_exceeded" {
                deadline_exceeded = true;
            }
            errors.push(json!({
                "backend_instance": TUI_BUILTIN_ALIAS,
                "endpoint_identity": resolved.info.endpoint_identity,
                "pane_id": resolved.record.pane_id,
                "code": err.code,
                "retryable": err.retryable,
                "message": err.message,
            }));
        }
    }

    let incomplete =
        deadline_exceeded || matches_truncated || truncated_panes > 0 || !errors.is_empty();
    json!({
        "ok": true,
        "runtime": "tui",
        "fallback_allowed": false,
        "endpoint_identity": resolved.info.endpoint_identity,
        "endpoint_generation": endpoint_generation,
        "object_generation": object_generation,
        "endpoint_generation_changed": endpoint_generation_changed,
        "previous_endpoint_generation": previous_endpoint_generation,
        "query": query,
        "case_sensitive": case_sensitive,
        "requested_source": source.as_str(),
        "matches": matches,
        "match_count": matches.len(),
        "matches_truncated": matches_truncated,
        "searched_panes": searched_panes,
        "panes_truncated": false,
        "truncated_panes": truncated_panes,
        "incomplete": incomplete,
        "deadline_exceeded": deadline_exceeded,
        "errors": errors,
        "search_scope_note": "literal match over bounded Herdr TUI pane snapshot only; no matches indicates absence within the captured range",
    })
}

/// Handles explicit endpoint-scoped `herdr_mcp.terminal.search` with `backend_instance: "tui"`.
/// Never invoked by bare `search` (G6).
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_search_endpoint(
    tui_config: &TuiEndpointConfig,
    query: &str,
    case_sensitive: bool,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    max_panes: usize,
    deadline: Instant,
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let socket_path = match tui_config {
        TuiEndpointConfig::Configured(path) => path.as_path(),
        TuiEndpointConfig::Unconfigured(reason) => {
            return TuiError::new("herdr_tui_socket_unconfigured", reason).into_json(method);
        }
        TuiEndpointConfig::Disabled => {
            return TuiError::new(
                "endpoint_not_registered",
                "built-in tui endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let listed = match list_endpoint(socket_path, deadline) {
        Ok(listed) => listed,
        Err(err) => return err.into_json(method),
    };

    // Filter unlisted panes before applying `max_panes` or reading any body
    // so remote-inaccessible panes never consume budget or appear in summaries.
    let visible_panes: Vec<TuiPaneRecord> = match allowed_objects {
        Some(allowed) => listed
            .panes
            .into_iter()
            .filter(|record| allowed.contains(&record.pane_id))
            .collect(),
        None => listed.panes,
    };

    let mut matches: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut searched_panes = 0usize;
    let mut truncated_panes = 0usize;
    let mut matches_truncated = false;
    let mut panes_truncated = visible_panes.len() > max_panes;
    let mut deadline_exceeded = false;

    for record in visible_panes.into_iter().take(max_panes) {
        if Instant::now() >= deadline {
            deadline_exceeded = true;
            panes_truncated = true;
            errors.push(json!({
                "backend_instance": TUI_BUILTIN_ALIAS,
                "endpoint_identity": listed.info.endpoint_identity,
                "pane_id": record.pane_id,
                "code": "deadline_exceeded",
                "retryable": true,
                "message": "overall terminal.search deadline exceeded before reading remaining tui panes",
            }));
            break;
        }
        match read_snapshot_for_record(
            socket_path,
            &listed.info.endpoint_identity,
            &record,
            TuiReadPin {
                initial_endpoint_generation: listed.info.endpoint_generation.as_deref(),
                ..Default::default()
            },
            TuiReadOptions {
                source,
                lines,
                max_bytes,
                deadline,
            },
        ) {
            Ok(snapshot) => {
                searched_panes += 1;
                if !snapshot.complete {
                    truncated_panes += 1;
                }
                let target = format!("tui:{}", record.pane_id);
                let terminal_ref = record.terminal_ref(&snapshot.info);
                for hit in search_literal_lines(&snapshot.text, query, case_sensitive) {
                    if matches.len() >= max_matches {
                        matches_truncated = true;
                        break;
                    }
                    matches.push(json!({
                        "backend_instance": TUI_BUILTIN_ALIAS,
                        "endpoint_identity": snapshot.info.endpoint_identity,
                        "endpoint_generation": snapshot.info.endpoint_generation,
                        "pane_id": record.pane_id,
                        "target": target,
                        "terminal_ref": terminal_ref,
                        "line_number": hit.line_number,
                        "column": hit.column,
                        "line": truncate_utf8_prefix(&hit.line, SEARCH_LINE_EXCERPT_MAX_BYTES),
                        "snapshot_id": snapshot.snapshot_id,
                        "snapshot_status": snapshot.status,
                        "snapshot_complete": snapshot.complete,
                        "snapshot_truncated": snapshot.truncated,
                    }));
                }
                if matches_truncated {
                    break;
                }
            }
            Err(err) => {
                if err.code == "deadline_exceeded" {
                    deadline_exceeded = true;
                }
                errors.push(json!({
                    "backend_instance": TUI_BUILTIN_ALIAS,
                    "endpoint_identity": listed.info.endpoint_identity,
                    "pane_id": record.pane_id,
                    "code": err.code,
                    "retryable": err.retryable,
                    "message": err.message,
                }));
            }
        }
    }

    let incomplete = deadline_exceeded
        || panes_truncated
        || matches_truncated
        || truncated_panes > 0
        || !errors.is_empty();
    json!({
        "ok": true,
        "runtime": "tui",
        "fallback_allowed": false,
        "endpoint_identity": listed.info.endpoint_identity,
        "endpoint_generation": listed.info.endpoint_generation,
        "query": query,
        "case_sensitive": case_sensitive,
        "requested_source": source.as_str(),
        "matches": matches,
        "match_count": matches.len(),
        "matches_truncated": matches_truncated,
        "searched_panes": searched_panes,
        "panes_truncated": panes_truncated,
        "truncated_panes": truncated_panes,
        "incomplete": incomplete,
        "deadline_exceeded": deadline_exceeded,
        "errors": errors,
        "search_scope_note": "literal match over bounded Herdr TUI pane snapshots only; no matches indicates absence within the captured range",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tui_targets_refs_and_generations_strictly() {
        assert_eq!(parse_tui_target("tui:w1:p1").unwrap(), "w1:p1");
        assert_eq!(parse_tui_target("tui:w12:p34").unwrap(), "w12:p34");
        // Bare IDs, agent names, and @role selectors are rejected as non-identity.
        assert!(parse_tui_target("w1:p1").is_err());
        assert!(parse_tui_target("tui:").is_err());
        assert!(parse_tui_target("tui:claude").is_err());
        assert!(parse_tui_target("tui:@planner").is_err());
        assert!(parse_tui_target("tui:w1:p1:extra").is_err());
        assert!(parse_tui_target("tui:mac/w1:p1").is_err());
        assert!(parse_tui_target("tui:tui:w1:p1").is_err());

        let ep = endpoint_identity_for_socket("/tmp/b3/herdr.sock");
        assert!(ep.starts_with("tui_ep_") && ep.len() == 23, "{ep}");

        let valid_ref = format!("tui_ref_v1|tui|{ep}|tuigen_4242_16777232_9911|w1:p1|term_abc");
        let parsed = parse_tui_terminal_ref(&valid_ref).unwrap();
        assert_eq!(parsed.backend_instance, "tui");
        assert_eq!(parsed.endpoint_identity, ep);
        assert_eq!(
            parsed.endpoint_generation.as_deref(),
            Some("tuigen_4242_16777232_9911")
        );
        assert_eq!(parsed.pane_id, "w1:p1");
        assert_eq!(parsed.terminal_id.as_deref(), Some("term_abc"));

        // Unestablished generation token is parseable for read re-resolve, but
        // fails strict generation validation.
        let unknown_gen_ref = format!("tui_ref_v1|tui|{ep}|tuigen_unknown|w1:p1|none");
        let parsed_unknown = parse_tui_terminal_ref(&unknown_gen_ref).unwrap();
        assert_eq!(parsed_unknown.endpoint_generation, None);
        assert_eq!(parsed_unknown.terminal_id, None);
        assert!(parse_tui_endpoint_generation("tuigen_unknown").is_none());
        assert!(parse_tui_endpoint_generation("tuigen_0_1_2").is_none());

        // Non-tui alias, bad endpoint_identity, and non-pane target in ref are rejected.
        assert!(
            parse_tui_terminal_ref(&format!("tui_ref_v1|work|{ep}|tuigen_1_2_3|w1:p1|none"))
                .is_err()
        );
        assert!(
            parse_tui_terminal_ref("tui_ref_v1|tui|not_hashed|tuigen_1_2_3|w1:p1|none").is_err()
        );
        assert!(
            parse_tui_terminal_ref(&format!("tui_ref_v1|tui|{ep}|tuigen_1_2_3|@planner|none"))
                .is_err()
        );

        // Generation builder requires positive PID and stable before/after socket stat.
        assert_eq!(
            build_endpoint_generation(Some(1234), Some((10, 20)), Some((10, 20))).as_deref(),
            Some("tuigen_1234_10_20")
        );
        assert_eq!(
            build_endpoint_generation(None, Some((10, 20)), Some((10, 20))),
            None
        );
        assert_eq!(
            build_endpoint_generation(Some(0), Some((10, 20)), Some((10, 20))),
            None
        );
        assert_eq!(
            build_endpoint_generation(Some(1234), Some((10, 20)), Some((10, 21))),
            None
        );
        assert_eq!(build_endpoint_generation(Some(1234), None, None), None);
    }

    #[test]
    fn herdr_write_error_after_write_started_maps_to_unknown_and_redacts_socket() {
        let sock = Path::new("/tmp/secret-dir/herdr.sock");
        let future_dl = Instant::now() + Duration::from_secs(10);
        let past_dl = Instant::now() - Duration::from_secs(1);

        let eof = TuiError::from_herdr_write_error(
            HerdrError::after_write("unexpected_eof", "eof on /tmp/secret-dir/herdr.sock"),
            sock,
            future_dl,
        );
        assert_eq!(eof.code, "herdr_tui_unreachable");
        assert_eq!(eof.delivery_state, "unknown");
        assert!(!eof.retryable);
        assert!(!eof.message.contains("/tmp/secret-dir/herdr.sock"));
        assert!(eof.message.contains("<tui-socket>"));

        let to_mid = TuiError::from_herdr_write_error(
            HerdrError::after_write("timeout", "timed out"),
            sock,
            future_dl,
        );
        assert_eq!(to_mid.code, "tui_timeout");
        assert_eq!(to_mid.delivery_state, "unknown");
        assert!(!to_mid.retryable);

        let to_dl = TuiError::from_herdr_write_error(
            HerdrError::after_write("timeout", "timed out"),
            sock,
            past_dl,
        );
        assert_eq!(to_dl.code, "deadline_exceeded");
        assert_eq!(to_dl.delivery_state, "unknown");
        assert!(!to_dl.retryable);

        let before = TuiError::from_herdr_write_error(
            HerdrError::before_write("connection_refused", "refused /tmp/secret-dir/herdr.sock"),
            sock,
            future_dl,
        );
        assert_eq!(before.code, "herdr_tui_unreachable");
        assert_eq!(before.delivery_state, "not_delivered");
        assert!(!before.message.contains("/tmp/secret-dir/herdr.sock"));
    }
}
