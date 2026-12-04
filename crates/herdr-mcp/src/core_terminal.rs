//! Read-only Herdr Core (`hc`) terminal backend (`herdr_mcp.terminal.{list,read,search}`,
//! 1.5 slice B2).
//!
//! Security and contract invariants:
//! - Built-in local endpoint alias `"core"` (G1): resolved from the process's Core socket
//!   (`config.runtime.herdr_core_socket`, `HC_SOCKET`, or `<state>/herdr-core/<session>/<session>.sock`)
//!   with zero new config registration and zero silent fallback to TUI/tmux/Rex.
//! - Reuses `runtime_adapter::herdr_core_explicit_readonly_call` so every connection inherits
//!   OS peer UID verification, pre-hello kernel peer PID checks, protocol generation-1 `hello`
//!   negotiation, `framed: false` enforcement, and Windows fail-closed admission.
//! - Strictly read-only: only invokes `terminal.list`, `terminal.get`, and `terminal.read`.
//!   Never mutates, never auto-starts a Core server, and never leaks raw socket paths in output.
//! - Identity per design table:
//!   - `endpoint_identity` = `core.id` (permanent random id until state is wiped)
//!   - `endpoint_generation` = listener fingerprint `unix:<pid>:<dev>:<ino>:<core_id>`
//!     (hello `generation` is protocol generation, never instance generation)
//!   - `object_id` = terminal `address` (`t7` or `<machine>/t7`)
//!   - `object_generation` = `<core_id>:<address>:<created_ms>`
//!   - `terminal_ref` = 6-segment `core_ref_v1|core|<core_id>|<endpoint_generation>|<address>|<created_ms>`
//! - Stale `endpoint_generation` on `core_ref_v1`: Core addresses are never reused within one
//!   `core.id`, so reads re-resolve across a Core restart when `core.id`, `address`, and
//!   `created_ms` still match, returning the fresh `endpoint_generation` and flagging
//!   `endpoint_generation_changed: true`. Any `core.id` or `created_ms` mismatch, or an explicit
//!   `expected_generation` mismatch, fails closed.

use std::num::NonZeroI32;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::progressive_skills::{
    CORE_TERMINALS_GET_METHOD, CORE_TERMINALS_LIST_METHOD, CORE_TERMINALS_READ_METHOD,
    TERMINAL_READ_METHOD, TERMINAL_SEARCH_METHOD,
};
use crate::runtime_adapter::{
    HC_TERMINALS_LIST_MAX_ITEMS, RuntimeBackend, RuntimeBackendSelection,
    herdr_core_explicit_readonly_call,
};
use crate::tmux_terminal::{
    ReadSource, apply_timeout_flags, optional_endpoint_alias, optional_non_empty_string,
    sanitize_terminal_plain_text, search_literal_lines, truncate_utf8_prefix,
};

pub(crate) const CORE_BUILTIN_ALIAS: &str = "core";
pub(crate) const CORE_REF_PREFIX: &str = "core_ref_v1|";
const SEARCH_LINE_EXCERPT_MAX_BYTES: usize = 512;

/// Built-in Core endpoint resolution state supplied to `terminal_router`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum CoreEndpointConfig {
    /// Omitted by legacy tmux/rex-only test entrypoints (`terminal_readonly_call_with_config`).
    #[cfg(test)]
    Disabled,
    /// Built-in Core endpoint bound to a resolved local socket path.
    Configured(PathBuf),
    /// Built-in Core endpoint whose socket path could not be resolved from config/env.
    Unconfigured(String),
}

impl CoreEndpointConfig {
    pub(crate) fn is_enabled(&self) -> bool {
        match self {
            #[cfg(test)]
            Self::Disabled => false,
            Self::Configured(_) | Self::Unconfigured(_) => true,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CoreError {
    pub(crate) code: String,
    pub(crate) message: String,
    pub(crate) retryable: bool,
    pub(crate) delivery_state: &'static str,
}

impl CoreError {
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

    pub(crate) fn into_json(self, method: &str) -> Value {
        let mut obj = json!({
            "ok": false,
            "code": self.code,
            "method": method,
            "runtime": "core",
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
        "read": "supported",
        "search": "supported",
        "send_keys": "unsupported",
        "send_text": "unsupported",
        "run": "unsupported",
        "exec": "unsupported",
    })
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CoreEndpointInfo {
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    pub(crate) core_name: Option<String>,
    pub(crate) version: String,
    pub(crate) protocol_generation: u32,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CoreTerminalRecord {
    pub(crate) address: String,
    pub(crate) created_ms: u64,
    pub(crate) name: Option<String>,
    pub(crate) title: String,
    pub(crate) state: String,
    pub(crate) cwd: Option<String>,
    pub(crate) pid: Option<u64>,
    pub(crate) rows: Option<u64>,
    pub(crate) cols: Option<u64>,
    pub(crate) turn: Option<u64>,
    pub(crate) status: Option<String>,
    pub(crate) reported: bool,
    pub(crate) keep: bool,
    pub(crate) template: Option<String>,
    pub(crate) parent: Option<String>,
}

impl CoreTerminalRecord {
    pub(crate) fn object_generation(&self, core_id: &str) -> String {
        format!("{core_id}:{}:{}", self.address, self.created_ms)
    }

    pub(crate) fn terminal_ref(&self, info: &CoreEndpointInfo) -> String {
        format!(
            "core_ref_v1|{CORE_BUILTIN_ALIAS}|{}|{}|{}|{}",
            info.endpoint_identity, info.endpoint_generation, self.address, self.created_ms
        )
    }

    /// Metadata-only projection for `herdr_mcp.terminal.list` (G6: never includes
    /// screen body, preview, raw argv, or socket path).
    pub(crate) fn to_list_json(&self, info: &CoreEndpointInfo) -> Value {
        let target = format!("core:{}", self.address);
        let object_generation = self.object_generation(&info.endpoint_identity);
        let terminal_ref = self.terminal_ref(info);
        json!({
            "runtime": "core",
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "endpoint_identity": info.endpoint_identity,
            "endpoint_generation": info.endpoint_generation,
            "nesting": {"state": "unknown"},
            "pane_id": self.address,
            "address": self.address,
            "target": target,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "core",
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": info.endpoint_identity,
                "endpoint_generation": info.endpoint_generation,
                "object_id": self.address,
                "object_generation": object_generation,
            },
            "name": self.name,
            "title": self.title,
            "state": self.state,
            "cwd": self.cwd,
            "pid": self.pid,
            "created_ms": self.created_ms,
            "rows": self.rows,
            "cols": self.cols,
            "turn": self.turn,
            "status": self.status,
            "reported": self.reported,
            "keep": self.keep,
            "template": self.template,
            "parent": self.parent,
            "capabilities": capabilities_json(),
        })
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CoreListResult {
    pub(crate) info: CoreEndpointInfo,
    pub(crate) terminals: Vec<CoreTerminalRecord>,
    pub(crate) total_count: usize,
    pub(crate) truncated: bool,
    pub(crate) hidden_finished: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct ParsedCoreTerminalRef {
    pub(crate) backend_instance: String,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    pub(crate) address: String,
    pub(crate) created_ms: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct ResolvedCoreTarget {
    pub(crate) info: CoreEndpointInfo,
    pub(crate) record: CoreTerminalRecord,
    pub(crate) endpoint_generation_changed: bool,
    pub(crate) previous_endpoint_generation: Option<String>,
    pub(crate) expected_generation: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CoreReadSnapshot {
    pub(crate) info: CoreEndpointInfo,
    pub(crate) endpoint_generation_changed: bool,
    pub(crate) previous_endpoint_generation: Option<String>,
    pub(crate) requested_source: ReadSource,
    pub(crate) captured_source: String,
    pub(crate) why: Value,
    pub(crate) status: &'static str,
    pub(crate) complete: bool,
    pub(crate) truncated: bool,
    pub(crate) total_bytes: usize,
    pub(crate) truncated_bytes: usize,
    pub(crate) lines_returned: usize,
    pub(crate) bytes_returned: usize,
    pub(crate) snapshot_id: String,
    pub(crate) text: String,
}

fn core_selection(socket_path: &Path) -> RuntimeBackendSelection {
    RuntimeBackendSelection {
        backend: RuntimeBackend::HerdrCore,
        source: "terminal_router_builtin",
        herdr_core_socket: Some(socket_path.to_path_buf()),
    }
}

fn is_valid_token(raw: &str, max_len: usize) -> bool {
    !raw.is_empty()
        && raw.len() <= max_len
        && !raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '|')
}

/// Validates a Core listener fingerprint `unix:<pid>:<dev>:<ino>:<core_id>` and
/// returns the embedded `<core_id>` when valid.
pub(crate) fn parse_core_endpoint_generation(raw: &str) -> Option<&str> {
    if raw
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '|')
    {
        return None;
    }
    let mut parts = raw.splitn(5, ':');
    if parts.next()? != "unix" {
        return None;
    }
    let decimal = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let pid_text = parts.next()?;
    let dev_text = parts.next()?;
    let ino_text = parts.next()?;
    let core_id = parts.next()?;
    if !decimal(pid_text) || !decimal(dev_text) || !decimal(ino_text) {
        return None;
    }
    let _pid = pid_text.parse::<i32>().ok().and_then(NonZeroI32::new)?;
    let _dev = dev_text.parse::<u64>().ok()?;
    let _ino = ino_text.parse::<u64>().ok()?;
    if !is_valid_token(core_id, 128) {
        return None;
    }
    Some(core_id)
}

/// Parses `core:<address>` (such as `core:t7` or `core:machine/t7`).
pub(crate) fn parse_core_target(raw: &str) -> Result<String, CoreError> {
    let Some(address) = raw.strip_prefix("core:") else {
        return Err(CoreError::new(
            "invalid_target",
            format!("target '{raw}' must start with 'core:'"),
        ));
    };
    if !is_valid_token(address, 128) {
        return Err(CoreError::new(
            "invalid_target",
            format!(
                "core target '{raw}' must have a 1..=128 byte address without whitespace, '|' or control characters"
            ),
        ));
    }
    Ok(address.to_owned())
}

/// Parses a 6-segment `core_ref_v1|core|<core_id>|<endpoint_generation>|<address>|<created_ms>`.
pub(crate) fn parse_core_terminal_ref(raw: &str) -> Result<ParsedCoreTerminalRef, CoreError> {
    if raw.chars().any(char::is_control) {
        return Err(CoreError::new(
            "invalid_target",
            "terminal_ref must not contain control characters",
        ));
    }
    let parts: Vec<&str> = raw.split('|').collect();
    if parts.len() != 6 || parts[0] != "core_ref_v1" {
        return Err(CoreError::new(
            "invalid_target",
            "malformed core terminal_ref (expected core_ref_v1|core|endpoint_identity|endpoint_generation|address|created_ms)",
        ));
    }
    if parts[1] != CORE_BUILTIN_ALIAS {
        return Err(CoreError::new(
            "invalid_target",
            format!(
                "malformed core terminal_ref backend_instance '{}' (expected '{CORE_BUILTIN_ALIAS}')",
                parts[1]
            ),
        ));
    }
    if !is_valid_token(parts[2], 128) {
        return Err(CoreError::new(
            "invalid_target",
            "malformed endpoint_identity in core terminal_ref",
        ));
    }
    let Some(gen_core_id) = parse_core_endpoint_generation(parts[3]) else {
        return Err(CoreError::new(
            "invalid_target",
            "malformed endpoint_generation in core terminal_ref (expected unix:<pid>:<dev>:<ino>:<core_id>)",
        ));
    };
    if gen_core_id != parts[2] {
        return Err(CoreError::new(
            "invalid_target",
            "core terminal_ref endpoint_generation core_id does not match endpoint_identity",
        ));
    }
    if !is_valid_token(parts[4], 128) {
        return Err(CoreError::new(
            "invalid_target",
            "malformed address in core terminal_ref",
        ));
    }
    let created_ms = parts[5].parse::<u64>().map_err(|_| {
        CoreError::new(
            "invalid_target",
            "malformed created_ms in core terminal_ref",
        )
    })?;
    Ok(ParsedCoreTerminalRef {
        backend_instance: parts[1].to_owned(),
        endpoint_identity: parts[2].to_owned(),
        endpoint_generation: parts[3].to_owned(),
        address: parts[4].to_owned(),
        created_ms,
    })
}

fn sanitize_socket_from_message(message: &str, socket_path: &Path) -> String {
    let raw_path = socket_path.to_string_lossy();
    if raw_path.is_empty() || !message.contains(raw_path.as_ref()) {
        return message.to_owned();
    }
    message.replace(raw_path.as_ref(), "<core-socket>")
}

fn map_core_rpc_error(
    resp: &Value,
    socket_path: &Path,
    deadline: Instant,
    from_terminal_ref: bool,
) -> CoreError {
    let raw_code = resp
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("herdr_core_rpc_error");
    let kind = resp.get("kind").and_then(Value::as_str);
    let raw_message = resp
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("herdr-core call failed");
    let message = sanitize_socket_from_message(raw_message, socket_path);
    let delivery_state = match resp.get("delivery_state").and_then(Value::as_str) {
        Some("unknown") => "unknown",
        _ => "not_delivered",
    };

    if raw_code == "timeout" || kind == Some("timeout") {
        let code = if Instant::now() >= deadline {
            "deadline_exceeded"
        } else {
            "core_timeout"
        };
        return CoreError {
            code: code.to_owned(),
            message,
            retryable: true,
            delivery_state,
        };
    }

    if raw_code == "herdr_core_not_found" || kind == Some("not_found") {
        let code = if from_terminal_ref {
            "stale_target"
        } else {
            "target_not_found"
        };
        return CoreError {
            code: code.to_owned(),
            message,
            retryable: false,
            delivery_state: "not_delivered",
        };
    }

    CoreError {
        code: raw_code.to_owned(),
        message,
        retryable: resp
            .get("retryable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        delivery_state,
    }
}

fn extract_endpoint_info(resp: &Value) -> Result<CoreEndpointInfo, CoreError> {
    let core = resp.get("core").and_then(Value::as_object).ok_or_else(|| {
        CoreError::new("parse_error", "herdr-core response missing 'core' metadata")
    })?;
    let core_id = core
        .get("core_id")
        .and_then(Value::as_str)
        .filter(|id| is_valid_token(id, 128))
        .ok_or_else(|| {
            CoreError::new(
                "parse_error",
                "herdr-core hello response missing valid core.id",
            )
        })?
        .to_owned();
    let target_ref = core
        .get("target_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            CoreError::new(
                "herdr_core_target_unverified",
                "herdr-core listener fingerprint (unix:<pid>:<dev>:<ino>:<core_id>) is unavailable",
            )
        })?;
    let Some(gen_core_id) = parse_core_endpoint_generation(target_ref) else {
        return Err(CoreError::new(
            "parse_error",
            "herdr-core listener fingerprint has unexpected format",
        ));
    };
    if gen_core_id != core_id {
        return Err(CoreError::new(
            "parse_error",
            "herdr-core listener fingerprint core_id disagrees with hello core.id",
        ));
    }
    let protocol_generation = core
        .get("protocol_generation")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let version = core
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let core_name = core
        .get("core_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(CoreEndpointInfo {
        endpoint_identity: core_id,
        endpoint_generation: target_ref.to_owned(),
        core_name,
        version,
        protocol_generation,
    })
}

fn parse_terminal_record(raw: &Value) -> Result<CoreTerminalRecord, CoreError> {
    let obj = raw.as_object().ok_or_else(|| {
        CoreError::new("parse_error", "herdr-core terminal entry must be an object")
    })?;
    let address = obj
        .get("address")
        .and_then(Value::as_str)
        .filter(|addr| is_valid_token(addr, 128))
        .ok_or_else(|| {
            CoreError::new(
                "parse_error",
                "herdr-core terminal entry missing valid 'address'",
            )
        })?
        .to_owned();
    let created_ms = obj
        .get("created_ms")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            CoreError::new(
                "parse_error",
                format!("herdr-core terminal '{address}' missing integer 'created_ms'"),
            )
        })?;
    Ok(CoreTerminalRecord {
        address,
        created_ms,
        name: obj.get("name").and_then(Value::as_str).map(str::to_owned),
        title: obj
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        state: obj
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned(),
        cwd: obj.get("cwd").and_then(Value::as_str).map(str::to_owned),
        pid: obj.get("pid").and_then(Value::as_u64),
        rows: obj.get("rows").and_then(Value::as_u64),
        cols: obj.get("cols").and_then(Value::as_u64),
        turn: obj.get("turn").and_then(Value::as_u64),
        status: obj.get("status").and_then(Value::as_str).map(str::to_owned),
        reported: obj
            .get("reported")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        keep: obj.get("keep").and_then(Value::as_bool).unwrap_or(false),
        template: obj
            .get("template")
            .and_then(Value::as_str)
            .map(str::to_owned),
        parent: obj.get("parent").and_then(Value::as_str).map(str::to_owned),
    })
}

fn compute_core_snapshot_id(object_generation: &str, captured_source: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(object_generation.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(captured_source.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("core_snap_{hex}")
}

/// Lists live terminals from the built-in local Core endpoint (metadata only, no body).
pub(crate) fn list_endpoint(
    socket_path: &Path,
    deadline: Instant,
) -> Result<CoreListResult, CoreError> {
    if Instant::now() >= deadline {
        return Err(CoreError::deadline_exceeded(
            "overall terminal.list deadline exceeded before contacting the core endpoint",
        ));
    }
    let selection = core_selection(socket_path);
    let resp = herdr_core_explicit_readonly_call(
        &selection,
        None,
        CORE_TERMINALS_LIST_METHOD,
        &json!({ "limit": HC_TERMINALS_LIST_MAX_ITEMS }),
    );
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(map_core_rpc_error(&resp, socket_path, deadline, false));
    }
    let info = extract_endpoint_info(&resp)?;
    let raw_terminals = resp
        .get("terminals")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CoreError::new(
                "parse_error",
                "herdr-core terminal.list missing terminals[]",
            )
        })?;
    let mut terminals = Vec::with_capacity(raw_terminals.len());
    for entry in raw_terminals {
        terminals.push(parse_terminal_record(entry)?);
    }
    let total_count = resp
        .get("total_count")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(terminals.len());
    let truncated = resp
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let hidden_finished = resp
        .get("hidden_finished")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok(CoreListResult {
        info,
        terminals,
        total_count,
        truncated,
        hidden_finished,
    })
}

/// Resolves one Core terminal target or `core_ref_v1` for read/search.
///
/// Stale `endpoint_generation` (listener fingerprint changed after Core restart)
/// re-resolves for read when `core.id`, `address`, and `created_ms` still match.
/// An explicit `expected_generation` parameter is always enforced strictly.
pub(crate) fn resolve_single_terminal(
    socket_path: &Path,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Result<ResolvedCoreTarget, CoreError> {
    let explicit_alias = optional_endpoint_alias(object, "backend_instance")
        .map_err(|err| CoreError::new(err.code, err.message))?;
    if let Some(alias) = explicit_alias.as_deref()
        && alias != CORE_BUILTIN_ALIAS
    {
        return Err(CoreError::new(
            "endpoint_not_registered",
            format!(
                "core endpoint alias '{alias}' does not match built-in alias '{CORE_BUILTIN_ALIAS}'"
            ),
        ));
    }

    let raw_ref = optional_non_empty_string(object, "terminal_ref", 512)
        .map_err(|err| CoreError::new(err.code, err.message))?;
    let raw_target = optional_non_empty_string(object, "target", 256)
        .map_err(|err| CoreError::new(err.code, err.message))?;
    let expected_generation = optional_non_empty_string(object, "expected_generation", 256)
        .map_err(|err| CoreError::new(err.code, err.message))?;

    if raw_ref.is_none() && raw_target.is_none() {
        return Err(CoreError::new(
            "invalid_params",
            "requires 'target' (e.g. 'core:t1') or 'terminal_ref'",
        ));
    }

    let parsed_ref = match raw_ref.as_deref() {
        Some(value) => Some(parse_core_terminal_ref(value)?),
        None => None,
    };
    let parsed_target = match raw_target.as_deref() {
        Some(value) => Some(parse_core_target(value)?),
        None => None,
    };

    if let (Some(reference), Some(target_addr)) = (&parsed_ref, &parsed_target)
        && reference.address != *target_addr
    {
        return Err(CoreError::new(
            "invalid_target",
            format!(
                "target 'core:{target_addr}' conflicts with terminal_ref address '{}'",
                reference.address
            ),
        ));
    }

    let address = parsed_ref
        .as_ref()
        .map(|r| r.address.as_str())
        .or(parsed_target.as_deref())
        .expect("at least one of terminal_ref or target is present");

    if Instant::now() >= deadline {
        return Err(CoreError::deadline_exceeded(
            "overall deadline exceeded before resolving the core terminal",
        ));
    }

    let selection = core_selection(socket_path);
    let resp = herdr_core_explicit_readonly_call(
        &selection,
        None,
        CORE_TERMINALS_GET_METHOD,
        &json!({ "terminal": address }),
    );
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(map_core_rpc_error(
            &resp,
            socket_path,
            deadline,
            parsed_ref.is_some(),
        ));
    }
    let info = extract_endpoint_info(&resp)?;
    let raw_terminal = resp.get("terminal").ok_or_else(|| {
        CoreError::new("parse_error", "herdr-core terminal.get missing 'terminal'")
    })?;
    let record = parse_terminal_record(raw_terminal)?;

    let mut endpoint_generation_changed = false;
    let mut previous_endpoint_generation = None;
    if let Some(reference) = parsed_ref {
        if info.endpoint_identity != reference.endpoint_identity {
            return Err(CoreError::new(
                "stale_generation",
                "core endpoint_identity (core.id) changed since terminal_ref was issued",
            ));
        }
        if record.address != reference.address || record.created_ms != reference.created_ms {
            return Err(CoreError::new(
                "stale_target",
                "core terminal object identity changed since terminal_ref was issued",
            ));
        }
        if info.endpoint_generation != reference.endpoint_generation {
            // Core addresses are permanent within one core.id: reads re-resolve
            // across a listener restart and surface the changed fingerprint.
            endpoint_generation_changed = true;
            previous_endpoint_generation = Some(reference.endpoint_generation);
        }
    }

    if let Some(expected) = expected_generation.as_deref() {
        let object_gen = record.object_generation(&info.endpoint_identity);
        if expected != info.endpoint_generation && expected != object_gen {
            return Err(CoreError::new(
                "stale_generation",
                "expected_generation does not match current core endpoint or object generation",
            ));
        }
    }

    Ok(ResolvedCoreTarget {
        info,
        record,
        endpoint_generation_changed,
        previous_endpoint_generation,
        expected_generation,
    })
}

#[derive(Debug, Clone, Copy)]
struct CoreReadOptions {
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, Default)]
struct CoreReadPin<'a> {
    previous_endpoint_generation: Option<&'a str>,
    initial_endpoint_generation_changed: bool,
    expected_generation: Option<&'a str>,
}

fn read_snapshot_for_record(
    socket_path: &Path,
    expected_core_id: &str,
    record: &CoreTerminalRecord,
    pin: CoreReadPin<'_>,
    options: CoreReadOptions,
) -> Result<CoreReadSnapshot, CoreError> {
    if Instant::now() >= options.deadline {
        return Err(CoreError::deadline_exceeded(
            "overall deadline exceeded before reading core terminal output",
        ));
    }
    let selection = core_selection(socket_path);
    let resp = herdr_core_explicit_readonly_call(
        &selection,
        None,
        CORE_TERMINALS_READ_METHOD,
        &json!({
            "terminal": record.address,
            "lines": options.lines as u64,
            "max_bytes": options.max_bytes,
        }),
    );
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(map_core_rpc_error(
            &resp,
            socket_path,
            options.deadline,
            pin.previous_endpoint_generation.is_some(),
        ));
    }
    let read_info = extract_endpoint_info(&resp)?;
    if read_info.endpoint_identity != expected_core_id {
        return Err(CoreError::new(
            "stale_generation",
            "core endpoint_identity changed between resolve and read",
        ));
    }
    let object_gen = record.object_generation(&read_info.endpoint_identity);
    if let Some(expected) = pin.expected_generation
        && expected != read_info.endpoint_generation
        && expected != object_gen
    {
        return Err(CoreError::new(
            "stale_generation",
            "expected_generation no longer matches core endpoint or object generation during read",
        ));
    }

    let endpoint_generation_changed = pin.initial_endpoint_generation_changed
        || pin
            .previous_endpoint_generation
            .is_some_and(|prev| prev != read_info.endpoint_generation);

    let raw_text = resp.get("text").and_then(Value::as_str).unwrap_or("");
    let text = sanitize_terminal_plain_text(raw_text);
    let truncated = resp
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let complete = resp
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && !truncated;
    let captured_source = resp
        .get("how")
        .and_then(Value::as_str)
        .unwrap_or("screen")
        .to_owned();
    let why = resp.get("why").cloned().unwrap_or(Value::Null);
    let status = if complete {
        "complete"
    } else if truncated {
        "truncated"
    } else if why
        .as_str()
        .is_some_and(|reason| reason.to_ascii_lowercase().contains("unavailable"))
    {
        "unavailable"
    } else if why.is_string() {
        "truncated"
    } else {
        "unknown"
    };
    let total_bytes = resp
        .get("total_bytes")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(text.len());
    let truncated_bytes = resp
        .get("truncated_bytes")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(0);
    let lines_returned = if text.is_empty() {
        0
    } else {
        text.lines().count()
    };
    let bytes_returned = text.len();
    let snapshot_id = compute_core_snapshot_id(&object_gen, &captured_source, &text);

    Ok(CoreReadSnapshot {
        info: read_info,
        endpoint_generation_changed,
        previous_endpoint_generation: pin.previous_endpoint_generation.map(str::to_owned),
        requested_source: options.source,
        captured_source,
        why,
        status,
        complete,
        truncated,
        total_bytes,
        truncated_bytes,
        lines_returned,
        bytes_returned,
        snapshot_id,
        text,
    })
}

/// Handles `herdr_mcp.terminal.read` for a Core target or `core_ref_v1`.
pub(crate) fn handle_read(
    core_config: &CoreEndpointConfig,
    object: &Map<String, Value>,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_READ_METHOD;
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        #[cfg(test)]
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_terminal(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };
    let snapshot = match read_snapshot_for_record(
        socket_path,
        &resolved.info.endpoint_identity,
        &resolved.record,
        CoreReadPin {
            previous_endpoint_generation: resolved.previous_endpoint_generation.as_deref(),
            initial_endpoint_generation_changed: resolved.endpoint_generation_changed,
            expected_generation: resolved.expected_generation.as_deref(),
        },
        CoreReadOptions {
            source,
            lines,
            max_bytes,
            deadline,
        },
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => return err.into_json(method),
    };

    let object_generation = resolved
        .record
        .object_generation(&snapshot.info.endpoint_identity);
    let target = format!("core:{}", resolved.record.address);
    let terminal_ref = resolved.record.terminal_ref(&snapshot.info);

    json!({
        "ok": true,
        "runtime": "core",
        "fallback_allowed": false,
        "backend_instance": CORE_BUILTIN_ALIAS,
        "endpoint_identity": snapshot.info.endpoint_identity,
        "endpoint_generation": snapshot.info.endpoint_generation,
        "endpoint_generation_changed": snapshot.endpoint_generation_changed,
        "previous_endpoint_generation": snapshot.previous_endpoint_generation,
        "pane_id": resolved.record.address,
        "address": resolved.record.address,
        "target": target,
        "terminal_ref": terminal_ref,
        "identity": {
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "endpoint_identity": snapshot.info.endpoint_identity,
            "endpoint_generation": snapshot.info.endpoint_generation,
            "object_id": resolved.record.address,
            "object_generation": object_generation,
        },
        "requested_source": snapshot.requested_source.as_str(),
        "captured_source": snapshot.captured_source,
        "how": snapshot.captured_source,
        "why": snapshot.why,
        "status": snapshot.status,
        "complete": snapshot.complete,
        "truncated": snapshot.truncated,
        "lines_requested": lines,
        "lines_returned": snapshot.lines_returned,
        "max_bytes": max_bytes,
        "bytes_returned": snapshot.bytes_returned,
        "total_bytes": snapshot.total_bytes,
        "truncated_bytes": snapshot.truncated_bytes,
        "snapshot_id": snapshot.snapshot_id,
        "nesting": {"state": "unknown"},
        "plain_text": true,
        "text": snapshot.text,
        "capabilities": capabilities_json(),
    })
}

/// Handles single-target `herdr_mcp.terminal.search` for a Core target or `core_ref_v1`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_search_single(
    core_config: &CoreEndpointConfig,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        #[cfg(test)]
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_terminal(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };

    let mut errors: Vec<Value> = Vec::new();
    let mut deadline_exceeded = false;
    let mut matches: Vec<Value> = Vec::new();
    let mut truncated_panes = 0usize;
    let mut matches_truncated = false;
    let mut endpoint_generation_changed = resolved.endpoint_generation_changed;
    let mut previous_endpoint_generation = resolved.previous_endpoint_generation.clone();
    let searched_panes;

    match read_snapshot_for_record(
        socket_path,
        &resolved.info.endpoint_identity,
        &resolved.record,
        CoreReadPin {
            previous_endpoint_generation: resolved.previous_endpoint_generation.as_deref(),
            initial_endpoint_generation_changed: resolved.endpoint_generation_changed,
            expected_generation: resolved.expected_generation.as_deref(),
        },
        CoreReadOptions {
            source,
            lines,
            max_bytes,
            deadline,
        },
    ) {
        Ok(snapshot) => {
            searched_panes = 1usize;
            endpoint_generation_changed = snapshot.endpoint_generation_changed;
            previous_endpoint_generation = snapshot.previous_endpoint_generation.clone();
            if !snapshot.complete {
                truncated_panes += 1;
            }
            let target = format!("core:{}", resolved.record.address);
            let terminal_ref = resolved.record.terminal_ref(&snapshot.info);
            for hit in search_literal_lines(&snapshot.text, query, case_sensitive) {
                if matches.len() >= max_matches {
                    matches_truncated = true;
                    break;
                }
                matches.push(json!({
                    "backend_instance": CORE_BUILTIN_ALIAS,
                    "endpoint_identity": snapshot.info.endpoint_identity,
                    "endpoint_generation": snapshot.info.endpoint_generation,
                    "pane_id": resolved.record.address,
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
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": resolved.info.endpoint_identity,
                "pane_id": resolved.record.address,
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
        "runtime": "core",
        "fallback_allowed": false,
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
        "search_scope_note": "literal match over bounded core terminal snapshot only; no matches indicates absence within the captured range",
    })
}

/// Handles explicit endpoint-scoped `herdr_mcp.terminal.search` with `backend_instance: "core"`.
/// Never invoked by bare `search` (G6).
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_search_endpoint(
    core_config: &CoreEndpointConfig,
    query: &str,
    case_sensitive: bool,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    max_panes: usize,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        #[cfg(test)]
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let listed = match list_endpoint(socket_path, deadline) {
        Ok(listed) => listed,
        Err(err) => return err.into_json(method),
    };

    let mut matches: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut searched_panes = 0usize;
    let mut truncated_panes = 0usize;
    let mut matches_truncated = false;
    let mut panes_truncated = listed.truncated || listed.terminals.len() > max_panes;
    let mut deadline_exceeded = false;

    for record in listed.terminals.into_iter().take(max_panes) {
        if Instant::now() >= deadline {
            deadline_exceeded = true;
            panes_truncated = true;
            errors.push(json!({
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": listed.info.endpoint_identity,
                "pane_id": record.address,
                "code": "deadline_exceeded",
                "retryable": true,
                "message": "overall terminal.search deadline exceeded before reading remaining core terminals",
            }));
            break;
        }
        match read_snapshot_for_record(
            socket_path,
            &listed.info.endpoint_identity,
            &record,
            CoreReadPin::default(),
            CoreReadOptions {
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
                let target = format!("core:{}", record.address);
                let terminal_ref = record.terminal_ref(&snapshot.info);
                for hit in search_literal_lines(&snapshot.text, query, case_sensitive) {
                    if matches.len() >= max_matches {
                        matches_truncated = true;
                        break;
                    }
                    matches.push(json!({
                        "backend_instance": CORE_BUILTIN_ALIAS,
                        "endpoint_identity": snapshot.info.endpoint_identity,
                        "endpoint_generation": snapshot.info.endpoint_generation,
                        "pane_id": record.address,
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
                    "backend_instance": CORE_BUILTIN_ALIAS,
                    "endpoint_identity": listed.info.endpoint_identity,
                    "pane_id": record.address,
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
        "runtime": "core",
        "fallback_allowed": false,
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
        "search_scope_note": "literal match over bounded core terminal snapshots only; no matches indicates absence within the captured range",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_targets_and_refs_strictly() {
        assert_eq!(parse_core_target("core:t7").unwrap(), "t7");
        assert_eq!(parse_core_target("core:mac1/t7").unwrap(), "mac1/t7");
        assert!(parse_core_target("t7").is_err());
        assert!(parse_core_target("core:").is_err());
        assert!(parse_core_target("core:t7 bad").is_err());
        assert!(parse_core_target("core:t7|x").is_err());

        let valid_ref = "core_ref_v1|core|87e13eeb8debe831e6935a3789cee380|unix:96800:16777232:365015278:87e13eeb8debe831e6935a3789cee380|t1|1796354951470";
        let parsed = parse_core_terminal_ref(valid_ref).unwrap();
        assert_eq!(parsed.backend_instance, "core");
        assert_eq!(parsed.endpoint_identity, "87e13eeb8debe831e6935a3789cee380");
        assert_eq!(
            parsed.endpoint_generation,
            "unix:96800:16777232:365015278:87e13eeb8debe831e6935a3789cee380"
        );
        assert_eq!(parsed.address, "t1");
        assert_eq!(parsed.created_ms, 1796354951470);

        // Mismatched core_id inside endpoint_generation is rejected.
        let mismatched = "core_ref_v1|core|aaaa|unix:96800:1:2:bbbb|t1|1796354951470";
        assert!(parse_core_terminal_ref(mismatched).is_err());

        // Non-core alias in ref is rejected.
        let wrong_alias = "core_ref_v1|work|aaaa|unix:96800:1:2:aaaa|t1|1796354951470";
        assert!(parse_core_terminal_ref(wrong_alias).is_err());

        // Zero pid in endpoint_generation is rejected.
        let zero_pid = "core_ref_v1|core|aaaa|unix:0:1:2:aaaa|t1|1796354951470";
        assert!(parse_core_terminal_ref(zero_pid).is_err());
    }
}
