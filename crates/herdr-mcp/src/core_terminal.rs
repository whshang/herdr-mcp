#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

//! Herdr Core (`hc`) terminal backend (`herdr_mcp.terminal.{list,read,search}`
//! from 1.5 slice B2, and receipt-gated write verbs `herdr_mcp.terminal.{run,send,keys}`
//! from 1.5 slice B4).
//!
//! Security and contract invariants:
//! - Built-in local endpoint alias `"core"` (G1): resolved from the process's Core socket
//!   (`config.runtime.herdr_core_socket`, `HC_SOCKET`, then the same default `hc` uses:
//!   `$XDG_RUNTIME_DIR/herdr-core/<session>.sock` on Unix, falling back to
//!   `<state>/herdr-core/<session>/<session>.sock` when no runtime dir is available)
//!   with zero new config registration and zero silent fallback to TUI/tmux/Rex.
//! - Every Core connection enforces OS peer UID verification, pre-hello kernel peer PID
//!   checks, listener `(dev, ino)` fingerprint checks, protocol generation-1 `hello`
//!   negotiation, `framed: false` enforcement, and Windows fail-closed admission.
//! - Write admission (B4, G3):
//!   - `terminal.run` starts a terminal with explicit `argv` and canonical `cwd` (`wait=false`,
//!     `keep=false`, `no_parent=true`, `outlive_parent=true`, `no_notify=true`; no raw `line`,
//!     `env`, or `on`), reserving a durable spawn gap BEFORE sending the RPC and atomically
//!     persisting a creation receipt `{core_id, address, created_ms, op_id}` on success.
//!   - If `terminal.run` loses its response (`delivery_state: "unknown"`), the pending spawn gap
//!     remains active so unidentified new terminals in that scope are never claimed for writes
//!     and never contribute roots to C1 `core_topology`.
//!   - `terminal.send` and `terminal.keys` require a matching durable creation receipt
//!     `{core_id, address, created_ms}` in `StateStore`; labels NEVER authorize write, cleanup,
//!     or exclusion.
//!   - `terminal.send` requires `if` (`"idle"` or `"working"`), refuses terminals that do not
//!     report OSC 7501, locks `force=false` and `wait=false`, rejects stale `core_ref_v1`
//!     endpoint generations, and routes through the single shared `send_core_terminal_rpc`
//!     function also used by legacy `agent.task.dispatch core:`.
//!   - `terminal.keys` requires explicit `allow_submit: true` for submit keys (`enter`/`return`/
//!     `ctrl+m`/`ctrl+j`) and `allow_interrupt: true` for interrupt keys (`ctrl+c`/`ctrl+d`/
//!     `ctrl+z`/`ctrl+\`), and rejects stale `core_ref_v1` endpoint generations.
//!   - `HERDR_MCP_READONLY` refuses every Core write verb before touching any socket.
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
//!   `endpoint_generation_changed: true`. Writes ALWAYS refuse stale `endpoint_generation`.

use std::collections::{BTreeSet, HashSet};
use std::num::NonZeroI32;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::paths::RuntimePaths;
use crate::progressive_skills::{
    CORE_TERMINALS_GET_METHOD, CORE_TERMINALS_LIST_METHOD, CORE_TERMINALS_READ_METHOD,
    CORE_TERMINALS_SEND_METHOD, TERMINAL_DISPATCH_AGENT_METHOD, TERMINAL_EXEC_METHOD,
    TERMINAL_KEYS_METHOD, TERMINAL_KILL_METHOD, TERMINAL_LABEL_METHOD, TERMINAL_PUT_METHOD,
    TERMINAL_READ_METHOD, TERMINAL_RM_METHOD, TERMINAL_RUN_METHOD, TERMINAL_SEARCH_METHOD,
    TERMINAL_SEND_METHOD,
};
use crate::runtime_adapter::{
    HC_TERMINAL_SEND_MAX_BYTES, HC_TERMINALS_LIST_MAX_ITEMS, HERDR_CORE_PROTOCOL_GENERATION,
    RuntimeBackend, RuntimeBackendSelection, herdr_core_explicit_call_with_deadline,
    herdr_core_explicit_readonly_call, herdr_core_explicit_readonly_call_with_hello_methods,
    parse_hello_result, validate_core_spawn_cwd,
};
use crate::state_store::{OperationLedgerInput, StateStore};
use crate::tmux_terminal::{
    ReadSource, apply_timeout_flags, optional_endpoint_alias, optional_non_empty_string,
    sanitize_terminal_plain_text, search_literal_lines, truncate_utf8_prefix,
};

pub(crate) const CORE_BUILTIN_ALIAS: &str = "core";
pub(crate) const CORE_REF_PREFIX: &str = "core_ref_v1|";
pub(crate) const CORE_CREATION_RECEIPT_KIND: &str = "terminal_core_creation_receipt";
pub(crate) const CORE_SPAWN_GAP_KIND: &str = "terminal_core_spawn_gap";
const SEARCH_LINE_EXCERPT_MAX_BYTES: usize = 512;
const CORE_RUN_MAX_ARGV_ITEMS: usize = 64;
const CORE_RUN_MAX_ARG_BYTES: usize = 4096;
const CORE_RUN_MAX_TOTAL_ARGV_BYTES: usize = 64 * 1024;
const CORE_RUN_MAX_LABELS: usize = 16;
const CORE_RUN_MAX_LABEL_BYTES: usize = 128;
const CORE_KEYS_MAX_ITEMS: usize = 64;
const CORE_KEYS_MAX_TOKEN_BYTES: usize = 32;
const CORE_RPC_MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const CORE_MACHINE_RPC_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const CORE_WRITE_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const CORE_WAIT_SOCKET_HEADROOM: Duration = Duration::from_secs(2);
const CORE_WAIT_CANCEL_SLICE: Duration = Duration::from_millis(200);
const CORE_EVENTS_DRAIN_WINDOW: Duration = Duration::from_millis(15);
/// Authoritative herdr-core template-name source (`crate::runtime_adapter` uses
/// the same method for `--spawn-kind core:<template>`).
const CORE_TEMPLATES_LIST_METHOD: &str = "templates.list";
/// Hard cap on the read-only template-name probe; it may never consume more than
/// a quarter of the remaining budget either, so `terminal.run` keeps its own.
const CORE_TEMPLATE_PROBE_MAX_TIMEOUT: Duration = Duration::from_secs(2);

/// Built-in Core endpoint resolution state supplied to `terminal_router`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum CoreEndpointConfig {
    /// Omitted by callers where built-in Core is excluded (e.g., remote
    /// allowlist projection or tmux/rex-only test entrypoints).
    Disabled,
    /// Built-in Core endpoint bound to a resolved local socket path.
    Configured(PathBuf),
    /// Built-in Core endpoint whose socket path could not be resolved from config/env.
    Unconfigured(String),
}

impl CoreEndpointConfig {
    pub(crate) fn is_enabled(&self) -> bool {
        match self {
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
        "get": "supported",
        "read": "supported",
        "search": "supported",
        "run": "supported",
        "send": "supported",
        "keys": "supported",
        "kill": "supported",
        "rm": "supported",
        "wait": "supported",
        "events": "supported",
        "label": "supported",
        "put": "supported",
        "send_keys": "unsupported",
        "send_text": "unsupported",
        "exec": "supported",
        "dispatch_agent": "unsupported",
    })
}

/// Direct Core RPC methods required by each Core terminal verb (including
/// unconditional preconditions such as `terminal.get`). Composite verbs
/// (`search`, `wait`, `events`, `label`, `exec`) and static unsupported
/// verbs (`dispatch_agent`) return `None`.
pub(crate) fn direct_required_rpc_methods(verb: &str) -> Option<&'static [&'static str]> {
    match verb {
        "list" => Some(&["terminal.list"]),
        "get" => Some(&["terminal.get"]),
        "read" => Some(&["terminal.get", "terminal.read"]),
        "run" => Some(&["terminal.run"]),
        "send" => Some(&["terminal.get", "terminal.send"]),
        "keys" => Some(&["terminal.get", "terminal.keys"]),
        "kill" => Some(&["terminal.get", "terminal.kill"]),
        "rm" => Some(&["terminal.get", "terminal.rm"]),
        "put" => Some(&["terminal.get", "terminal.put"]),
        _ => None,
    }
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
    pub(crate) reason: Option<String>,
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
    pub(crate) hello_methods: Option<BTreeSet<String>>,
    pub(crate) terminals: Vec<CoreTerminalRecord>,
    pub(crate) total_count: usize,
    pub(crate) truncated: bool,
    pub(crate) hidden_finished: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CoreListError {
    pub(crate) error: CoreError,
    pub(crate) hello_methods: Option<BTreeSet<String>>,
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
    pub(crate) hello_methods: Option<BTreeSet<String>>,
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

fn map_core_rpc_error(resp: &Value, socket_path: &Path, deadline: Instant) -> CoreError {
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

    // herdr-core terminal addresses are permanent identity within their
    // core.id, so `not_found` is positive proof of removal regardless of
    // whether the caller followed a plain target or a generation-bound ref.
    if raw_code == "herdr_core_not_found" || kind == Some("not_found") {
        let code = "target_not_found";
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
        reason: obj.get("reason").and_then(Value::as_str).map(str::to_owned),
        cwd: obj.get("cwd").and_then(Value::as_str).map(str::to_owned),
        pid: obj.get("pid").and_then(Value::as_u64),
        rows: obj.get("rows").and_then(Value::as_u64),
        cols: obj.get("cols").and_then(Value::as_u64),
        turn: obj.get("turn").and_then(Value::as_u64),
        status: obj
            .get("status")
            .and_then(|v| {
                v.as_str()
                    .or_else(|| v.get("state").and_then(Value::as_str))
            })
            .map(str::to_owned),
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

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct HcRemoteRpcOutcome {
    pub(crate) info: CoreEndpointInfo,
    pub(crate) result: Value,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum HcRemoteRpcError {
    CapabilityUnavailable {
        info: CoreEndpointInfo,
        missing_method: String,
    },
    MachineUnknown {
        info: CoreEndpointInfo,
    },
    MachineNotConnected {
        info: CoreEndpointInfo,
        state: String,
        state_reason: Option<String>,
        message: String,
    },
    RpcFailed {
        info: Option<CoreEndpointInfo>,
        error: CoreError,
    },
}

/// Executes one preflighted Core `machine.exec` / `file.{read,write,edit}` RPC
/// against an explicit `hc_machine` on a single `CoreUnixSession` (zero retries).
pub(crate) fn call_hc_remote_machine_rpc(
    socket_path: &Path,
    hc_machine: &str,
    rpc_method: &str,
    rpc_params: Value,
    preflight_timeout: Duration,
    rpc_timeout: Duration,
) -> Result<HcRemoteRpcOutcome, Box<HcRemoteRpcError>> {
    #[cfg(unix)]
    {
        let mut rpc_params = rpc_params;
        let mut session =
            CoreUnixSession::connect(socket_path, None, preflight_timeout).map_err(|mut err| {
                err.delivery_state = "not_delivered";
                Box::new(HcRemoteRpcError::RpcFailed {
                    info: None,
                    error: err,
                })
            })?;
        let info = session.info.clone();
        if !session.methods.contains(rpc_method) {
            return Err(Box::new(HcRemoteRpcError::CapabilityUnavailable {
                info,
                missing_method: rpc_method.to_owned(),
            }));
        }
        if !session.methods.contains("machine.list") {
            return Err(Box::new(HcRemoteRpcError::CapabilityUnavailable {
                info,
                missing_method: "machine.list".to_owned(),
            }));
        }

        let list_result = session
            .rpc_call_raw("machine.list", json!({}), preflight_timeout)
            .map_err(|mut err| {
                err.delivery_state = "not_delivered";
                Box::new(HcRemoteRpcError::RpcFailed {
                    info: Some(info.clone()),
                    error: err,
                })
            })?;
        let machines = list_result
            .get("machines")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                Box::new(HcRemoteRpcError::RpcFailed {
                    info: Some(info.clone()),
                    error: CoreError::new(
                        "protocol_error",
                        "herdr-core machine.list reply missing machines array",
                    ),
                })
            })?;

        let Some(matched) = machines
            .iter()
            .find(|m| m.get("name").and_then(Value::as_str) == Some(hc_machine))
        else {
            return Err(Box::new(HcRemoteRpcError::MachineUnknown { info }));
        };

        let state = matched
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        if state != "connected" {
            let state_reason = matched
                .get("why")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let message = match &state_reason {
                Some(reason) if !reason.trim().is_empty() => {
                    format!("hc_machine '{hc_machine}' is in state '{state}': {reason}")
                }
                _ => format!("hc_machine '{hc_machine}' is in state '{state}', not 'connected'"),
            };
            return Err(Box::new(HcRemoteRpcError::MachineNotConnected {
                info,
                state,
                state_reason,
                message,
            }));
        }

        if let Some(obj) = rpc_params.as_object_mut() {
            obj.insert("on".to_owned(), json!(hc_machine));
        }

        let result = session
            .rpc_call_raw_with_limit(
                rpc_method,
                rpc_params,
                rpc_timeout,
                CORE_MACHINE_RPC_MAX_LINE_BYTES,
            )
            .map_err(|error| {
                Box::new(HcRemoteRpcError::RpcFailed {
                    info: Some(info.clone()),
                    error,
                })
            })?;

        Ok(HcRemoteRpcOutcome { info, result })
    }
    #[cfg(not(unix))]
    {
        let _ = (
            socket_path,
            hc_machine,
            rpc_method,
            rpc_params,
            preflight_timeout,
            rpc_timeout,
        );
        Err(Box::new(HcRemoteRpcError::RpcFailed {
            info: None,
            error: CoreError::new(
                "unsupported_platform",
                "herdr-core Unix socket remote machine RPC is supported on Unix platforms",
            ),
        }))
    }
}

/// Lists live terminals from the built-in local Core endpoint (metadata only, no body).
pub(crate) fn list_hc_machines(
    socket_path: &Path,
    deadline: Instant,
) -> Result<Vec<Value>, CoreError> {
    #[cfg(unix)]
    {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(CoreError::deadline_exceeded(
                "overall machine.list deadline exceeded before contacting herdr-core",
            ));
        }
        let mut session = CoreUnixSession::connect(socket_path, None, timeout)?;
        session.require_method("machine.list")?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CoreError::deadline_exceeded(
                "overall machine.list deadline exceeded before machine.list RPC",
            ));
        }
        let result = session.rpc_call_raw("machine.list", json!({}), remaining)?;
        let machines = result
            .get("machines")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                CoreError::new(
                    "protocol_error",
                    "herdr-core machine.list reply missing machines array",
                )
            })?;
        Ok(machines)
    }
    #[cfg(not(unix))]
    {
        let _ = (socket_path, deadline);
        Err(CoreError::new(
            "unsupported_platform",
            "herdr-core Unix socket machine.list is supported on Unix platforms",
        ))
    }
}

pub(crate) fn list_endpoint(
    socket_path: &Path,
    deadline: Instant,
) -> Result<CoreListResult, CoreError> {
    list_endpoint_with_all(socket_path, None, deadline).map_err(|err| err.error)
}

/// Lists terminals from the built-in local Core endpoint (metadata only, no body),
/// optionally requesting finished terminals via `all: Some(true)`.
pub(crate) fn list_endpoint_with_all(
    socket_path: &Path,
    all: Option<bool>,
    deadline: Instant,
) -> Result<CoreListResult, CoreListError> {
    let map_err_none = |error: CoreError| CoreListError {
        error,
        hello_methods: None,
    };
    if Instant::now() >= deadline {
        return Err(map_err_none(CoreError::deadline_exceeded(
            "overall terminal.list deadline exceeded before contacting the core endpoint",
        )));
    }
    let selection = core_selection(socket_path);
    let mut params = Map::new();
    params.insert("limit".to_owned(), json!(HC_TERMINALS_LIST_MAX_ITEMS));
    if let Some(all) = all {
        params.insert("all".to_owned(), json!(all));
    }
    let (resp, hello_methods) = herdr_core_explicit_readonly_call_with_hello_methods(
        &selection,
        None,
        CORE_TERMINALS_LIST_METHOD,
        &Value::Object(params),
    );
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(CoreListError {
            error: map_core_rpc_error(&resp, socket_path, deadline),
            hello_methods,
        });
    }
    let info = extract_endpoint_info(&resp).map_err(map_err_none)?;
    let raw_terminals = resp
        .get("terminals")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            map_err_none(CoreError::new(
                "parse_error",
                "herdr-core terminal.list missing terminals[]",
            ))
        })?;
    let mut terminals = Vec::with_capacity(raw_terminals.len());
    for entry in raw_terminals {
        terminals.push(parse_terminal_record(entry).map_err(map_err_none)?);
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
        hello_methods,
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
    let (resp, hello_methods) = herdr_core_explicit_readonly_call_with_hello_methods(
        &selection,
        None,
        CORE_TERMINALS_GET_METHOD,
        &json!({ "terminal": address }),
    );
    if resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(map_core_rpc_error(&resp, socket_path, deadline));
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
        hello_methods,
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
        return Err(map_core_rpc_error(&resp, socket_path, options.deadline));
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_read(
    core_config: &CoreEndpointConfig,
    object: &Map<String, Value>,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    deadline: Instant,
    write_enabled: bool,
    allow_object: impl Fn(&str) -> bool,
) -> Value {
    let method = TERMINAL_READ_METHOD;
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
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
    if !allow_object(&resolved.record.address) {
        return crate::terminal_router::remote_object_not_allowed_json(
            method,
            CORE_BUILTIN_ALIAS,
            &resolved.record.address,
        );
    }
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
        "capabilities": crate::terminal_router::core_endpoint_capabilities_json(
            write_enabled,
            resolved.hello_methods.as_ref(),
        ),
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
    allow_object: impl Fn(&str) -> bool,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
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
    if !allow_object(&resolved.record.address) {
        return crate::terminal_router::remote_object_not_allowed_json(
            method,
            CORE_BUILTIN_ALIAS,
            &resolved.record.address,
        );
    }

    let mut errors: Vec<Value> = Vec::new();
    let mut deadline_exceeded = false;
    let mut matches: Vec<Value> = Vec::new();
    let mut truncated_panes = 0usize;
    let mut matches_truncated = false;
    let mut endpoint_generation_changed = resolved.endpoint_generation_changed;
    let mut previous_endpoint_generation = resolved.previous_endpoint_generation.clone();
    let mut active_info = resolved.info.clone();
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
            active_info = snapshot.info.clone();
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

    let object_generation = resolved
        .record
        .object_generation(&active_info.endpoint_identity);
    let incomplete =
        deadline_exceeded || matches_truncated || truncated_panes > 0 || !errors.is_empty();
    json!({
        "ok": true,
        "runtime": "core",
        "fallback_allowed": false,
        "endpoint_identity": active_info.endpoint_identity,
        "endpoint_generation": active_info.endpoint_generation,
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
    allowed_objects: Option<&std::collections::BTreeSet<String>>,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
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

    // Filter unlisted objects before applying `max_panes` or reading any body
    // so remote-inaccessible terminals never consume budget or appear in summaries.
    let visible_terminals: Vec<CoreTerminalRecord> = match allowed_objects {
        Some(allowed) => listed
            .terminals
            .into_iter()
            .filter(|record| allowed.contains(&record.address))
            .collect(),
        None => listed.terminals,
    };

    let mut matches: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut searched_panes = 0usize;
    let mut truncated_panes = 0usize;
    let mut matches_truncated = false;
    let upstream_may_hide_allowed = match allowed_objects {
        Some(allowed) => listed.truncated && visible_terminals.len() < allowed.len(),
        None => listed.truncated,
    };
    let mut panes_truncated = upstream_may_hide_allowed || visible_terminals.len() > max_panes;
    let mut deadline_exceeded = false;

    for record in visible_terminals.into_iter().take(max_panes) {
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
        "search_scope_note": "literal match over bounded core terminal snapshots only; no matches indicates absence within the captured range",
    })
}

// ---------------------------------------------------------------------------
// Shared Core `terminal.send` RPC (used by BOTH `terminal.send` and legacy `prompt.rs`)
// ---------------------------------------------------------------------------

/// Single shared Core `terminal.send` RPC entry used by both the strict
/// `herdr_mcp.terminal.send` route and the legacy `herdr_mcp.agent.task.dispatch`
/// `core:` route. Admission differs per caller (`terminal.send` requires `if`,
/// a matching creation receipt, OSC 7501 reporting, and fresh `core_ref_v1`;
/// legacy `core:` dispatch preserves its existing `report_only` contract),
/// while the wire send implementation is shared in one place.
pub(crate) fn send_core_terminal_rpc(
    selection: &RuntimeBackendSelection,
    terminal: &str,
    text: &str,
    expected_core_target: Option<&Value>,
    if_state: Option<&str>,
) -> Value {
    send_core_terminal_rpc_with_client(
        selection,
        None,
        terminal,
        text,
        expected_core_target,
        if_state,
    )
}

pub(crate) fn send_core_terminal_rpc_with_client(
    selection: &RuntimeBackendSelection,
    admitted_core_client: Option<&crate::runtime_adapter::HerdrCoreClient>,
    terminal: &str,
    text: &str,
    expected_core_target: Option<&Value>,
    if_state: Option<&str>,
) -> Value {
    send_core_terminal_rpc_with_client_and_deadline(
        selection,
        admitted_core_client,
        terminal,
        text,
        expected_core_target,
        if_state,
        None,
    )
}

pub(crate) fn send_core_terminal_rpc_with_client_and_deadline(
    selection: &RuntimeBackendSelection,
    admitted_core_client: Option<&crate::runtime_adapter::HerdrCoreClient>,
    terminal: &str,
    text: &str,
    expected_core_target: Option<&Value>,
    if_state: Option<&str>,
    deadline: Option<Instant>,
) -> Value {
    let mut params = Map::new();
    params.insert("terminal".to_owned(), json!(terminal));
    params.insert("text".to_owned(), json!(text));
    params.insert("force".to_owned(), json!(false));
    params.insert("wait".to_owned(), json!(false));
    if let Some(if_state) = if_state {
        params.insert("if".to_owned(), json!(if_state));
    }
    if let Some(expected) = expected_core_target {
        params.insert("expected_core_target".to_owned(), expected.clone());
    }
    herdr_core_explicit_call_with_deadline(
        selection,
        admitted_core_client,
        CORE_TERMINALS_SEND_METHOD,
        &Value::Object(params),
        deadline,
    )
}

// ---------------------------------------------------------------------------
// Durable runtime creation receipts & launch-reservation gaps (B4 + C1 shared)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct CoreCreationReceipt {
    pub(crate) schema_version: u32,
    pub(crate) op_id: String,
    pub(crate) source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task_id: Option<String>,
    pub(crate) core_id: String,
    pub(crate) address: String,
    pub(crate) created_ms: u64,
    pub(crate) cwd: String,
    pub(crate) recorded_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
struct CoreSpawnGapRecord {
    schema_version: u32,
    op_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    core_id: Option<String>,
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

fn generate_run_op_id() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("core_run_{hex}")
}

fn receipt_row_id(op_id: &str) -> String {
    format!("core_receipt:{op_id}")
}

fn gap_row_id(op_id: &str) -> String {
    format!("core_run_gap:{op_id}")
}

/// Opens the canonical runtime `StateStore` (`HERDR_MCP_STATE_DIR` or
/// `<dev_state_dir>/candidate/state.db`), matching `mcp_http` and `local_agent_cli`.
pub(crate) fn open_default_state_store() -> Result<StateStore, String> {
    let state_dir = if let Some(dir) = std::env::var_os("HERDR_MCP_STATE_DIR") {
        PathBuf::from(dir)
    } else {
        let paths = RuntimePaths::discover()?;
        paths.default_candidate_state_dir()
    };
    StateStore::open_in_dir(&state_dir, "state")
}

/// Persists a runtime creation receipt for a Core terminal (used by `prompt.rs`
/// template spawns; `terminal.run` writes receipts atomically with clearing its
/// pre-launch reservation).
pub(crate) fn record_creation_receipt(
    store: &mut StateStore,
    receipt: &CoreCreationReceipt,
) -> Result<(), String> {
    let encoded = serde_json::to_string(receipt)
        .map_err(|error| format!("cannot encode Core creation receipt: {error}"))?;
    let row_id = receipt_row_id(&receipt.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: CORE_CREATION_RECEIPT_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "active",
        state: "created",
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

pub(crate) fn mark_creation_receipt_reclaimed(
    store: &mut StateStore,
    receipt: &CoreCreationReceipt,
) -> Result<(), String> {
    let encoded = serde_json::to_string(receipt)
        .map_err(|error| format!("cannot encode reclaimed Core creation receipt: {error}"))?;
    let row_id = receipt_row_id(&receipt.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: CORE_CREATION_RECEIPT_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "reclaimed",
        state: "reclaimed",
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn set_receipt_phase(
    store: &mut StateStore,
    receipt: &CoreCreationReceipt,
    from: &str,
    to: &str,
) -> Result<bool, String> {
    let state = if to == "active" { "created" } else { to };
    store.transition_operation_ledger_phase(
        &receipt_row_id(&receipt.op_id),
        CORE_CREATION_RECEIPT_KIND,
        from,
        to,
        state,
        now_epoch_ms_i64(),
    )
}

fn find_creation_receipt_in_phases(
    store: &StateStore,
    core_id: &str,
    address: &str,
    created_ms: u64,
    phases: &[&str],
) -> Result<Option<(CoreCreationReceipt, String)>, String> {
    for phase in phases {
        for row in store.operation_ledgers_by_phase(CORE_CREATION_RECEIPT_KIND, phase)? {
            let Some(receipt) = row
                .result_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<CoreCreationReceipt>(raw).ok())
            else {
                continue;
            };
            if receipt.core_id == core_id
                && receipt.address == address
                && receipt.created_ms == created_ms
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

/// Finds an active runtime creation receipt matching the exact live identity
/// `(core_id, address, created_ms)`. Labels are never consulted.
pub(crate) fn find_matching_creation_receipt(
    store: &StateStore,
    core_id: &str,
    address: &str,
    created_ms: u64,
) -> Result<Option<CoreCreationReceipt>, String> {
    Ok(
        find_creation_receipt_in_phases(store, core_id, address, created_ms, &["active"])?
            .map(|(receipt, _)| receipt),
    )
}

/// Finds an active creation receipt linked to a `prompt.rs` task id and address.
pub(crate) fn find_creation_receipt_for_task(
    store: &StateStore,
    task_id: &str,
    address: &str,
) -> Result<Option<CoreCreationReceipt>, String> {
    let rows = store.operation_ledgers_by_phase(CORE_CREATION_RECEIPT_KIND, "active")?;
    for row in rows {
        let Some(raw) = row.result_json.as_deref() else {
            continue;
        };
        let Ok(receipt) = serde_json::from_str::<CoreCreationReceipt>(raw) else {
            continue;
        };
        if receipt.task_id.as_deref() == Some(task_id) && receipt.address == address {
            return Ok(Some(receipt));
        }
    }
    Ok(None)
}

/// Returns all runtime-owned Core terminal addresses (from creation receipts)
/// and unresolved launch-reservation gaps for C1 `core_topology` root exclusion.
pub(crate) fn list_runtime_core_ownership(
    store: &StateStore,
) -> Result<(BTreeSet<String>, Vec<crate::core_topology::SpawnGap>), String> {
    let mut addresses = BTreeSet::new();
    let mut gaps = Vec::new();
    for phase in ["active", "kill_in_flight", "kill_unknown"] {
        for row in store.operation_ledgers_by_phase(CORE_CREATION_RECEIPT_KIND, phase)? {
            let Some(raw) = row.result_json.as_deref() else {
                continue;
            };
            if let Ok(receipt) = serde_json::from_str::<CoreCreationReceipt>(raw) {
                addresses.insert(receipt.address);
            }
        }
    }
    for row in store.operation_ledgers_by_phase(CORE_SPAWN_GAP_KIND, "pending")? {
        let Some(raw) = row.result_json.as_deref() else {
            continue;
        };
        if let Ok(gap) = serde_json::from_str::<CoreSpawnGapRecord>(raw) {
            gaps.push(crate::core_topology::SpawnGap {
                cwd: PathBuf::from(gap.cwd),
                since_ms: gap.since_ms,
            });
        }
    }
    Ok((addresses, gaps))
}

fn reserve_run_gap(store: &mut StateStore, gap: &CoreSpawnGapRecord) -> Result<(), String> {
    let encoded = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode Core launch reservation: {error}"))?;
    let row_id = gap_row_id(&gap.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: CORE_SPAWN_GAP_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "pending",
        state: "reserved",
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn update_run_gap(
    store: &mut StateStore,
    gap: &CoreSpawnGapRecord,
    phase: &str,
    state: &str,
) -> Result<(), String> {
    let encoded = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode Core launch reservation update: {error}"))?;
    let row_id = gap_row_id(&gap.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: CORE_SPAWN_GAP_KIND,
        idempotency_key: None,
        request_hash: None,
        phase,
        state,
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn commit_run_receipt_atomic(
    store: &mut StateStore,
    receipt: &CoreCreationReceipt,
    gap: &CoreSpawnGapRecord,
) -> Result<(), String> {
    let receipt_json = serde_json::to_string(receipt)
        .map_err(|error| format!("cannot encode Core creation receipt: {error}"))?;
    let gap_json = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode Core launch reservation update: {error}"))?;
    let receipt_id = receipt_row_id(&receipt.op_id);
    let gap_id = gap_row_id(&gap.op_id);
    let now = now_epoch_ms_i64();
    store.put_operation_ledgers_atomic(&[
        OperationLedgerInput {
            op_id: &receipt_id,
            kind: CORE_CREATION_RECEIPT_KIND,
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
            kind: CORE_SPAWN_GAP_KIND,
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

// ---------------------------------------------------------------------------
// Authenticated Unix Core RPC session for `terminal.run`, `terminal.keys`, and reclaim
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedExpectedUnixTarget {
    pid: NonZeroI32,
    dev: u64,
    ino: u64,
    core_id: String,
    raw: String,
}

fn parse_expected_unix_target(raw: &str) -> Option<ParsedExpectedUnixTarget> {
    let core_id = parse_core_endpoint_generation(raw)?;
    let mut parts = raw.splitn(5, ':');
    let _scheme = parts.next()?;
    let pid = parts
        .next()?
        .parse::<i32>()
        .ok()
        .and_then(NonZeroI32::new)?;
    let dev = parts.next()?.parse::<u64>().ok()?;
    let ino = parts.next()?.parse::<u64>().ok()?;
    Some(ParsedExpectedUnixTarget {
        pid,
        dev,
        ino,
        core_id: core_id.to_owned(),
        raw: raw.to_owned(),
    })
}

fn check_readonly_guard(action: &str) -> Result<(), CoreError> {
    crate::mutation::check_global(action).map_err(|refusal| {
        CoreError::new(
            "readonly_mode",
            refusal
                .get("hint")
                .and_then(Value::as_str)
                .unwrap_or("all mutating operations are disabled"),
        )
    })
}

#[cfg(unix)]
struct CoreUnixSession {
    stream: std::os::unix::net::UnixStream,
    socket_path: PathBuf,
    info: CoreEndpointInfo,
    methods: HashSet<String>,
    next_id: u64,
    /// True when the last `rpc_call_raw` consumed a whole reply line whose `id`
    /// matched, i.e. the stream is still at a message boundary. Timeout, IO,
    /// EOF, oversize and parse failures leave it false: the reply is half-read
    /// and its consumed bytes are gone, so the connection can never answer in a
    /// well-ordered way again.
    last_reply_complete: bool,
}

#[cfg(unix)]
impl CoreUnixSession {
    fn connect(
        socket_path: &Path,
        expected_target: Option<&ParsedExpectedUnixTarget>,
        timeout: Duration,
    ) -> Result<Self, CoreError> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        use std::os::unix::net::UnixStream;

        let metadata = std::fs::symlink_metadata(socket_path).map_err(|error| {
            CoreError::new(
                "herdr_core_unreachable",
                sanitize_socket_from_message(
                    &format!("cannot stat herdr-core socket: {error}"),
                    socket_path,
                ),
            )
        })?;
        if !metadata.file_type().is_socket() {
            return Err(CoreError::new(
                "herdr_core_unreachable",
                "configured herdr-core path is not a Unix domain socket",
            ));
        }
        let dev = metadata.dev();
        let ino = metadata.ino();
        if let Some(expected) = expected_target
            && (dev != expected.dev || ino != expected.ino)
        {
            return Err(CoreError::new(
                "stale_generation",
                "herdr-core listener socket fingerprint changed before connect",
            ));
        }

        let stream = UnixStream::connect(socket_path).map_err(|error| {
            CoreError::new(
                "herdr_core_unreachable",
                sanitize_socket_from_message(
                    &format!("cannot connect to herdr-core socket: {error}"),
                    socket_path,
                ),
            )
        })?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));

        verify_unix_peer_uid(&stream)?;
        let peer_pid = read_unix_peer_pid(&stream)?;
        if let Some(expected) = expected_target
            && peer_pid != expected.pid.get()
        {
            return Err(CoreError::new(
                "stale_generation",
                "herdr-core peer PID changed before hello handshake",
            ));
        }

        let mut session = Self {
            stream,
            socket_path: socket_path.to_path_buf(),
            info: CoreEndpointInfo {
                endpoint_identity: String::new(),
                endpoint_generation: String::new(),
                core_name: None,
                version: String::new(),
                protocol_generation: 0,
            },
            methods: HashSet::new(),
            next_id: 1,
            last_reply_complete: false,
        };

        let hello_raw = session
            .rpc_call_raw(
                "hello",
                json!({
                    "generation": HERDR_CORE_PROTOCOL_GENERATION,
                    "framed": false,
                    "client": "herdr-mcp",
                }),
                timeout,
            )
            .map_err(|mut err| {
                // Handshake happens before any business mutation RPC.
                err.delivery_state = "not_delivered";
                err
            })?;

        // Single hello parser: identity here MUST match the adapter's
        // (`/core/id` via `parse_hello_result`), otherwise `terminal.run`/
        // `keys`/`send` and the adapter could disagree on endpoint identity.
        let hello = parse_hello_result(&hello_raw).map_err(|error| CoreError {
            code: error.code,
            message: error.message,
            retryable: false,
            delivery_state: "not_delivered",
        })?;
        let generation = hello.generation;
        let core_id = hello
            .core_id
            .filter(|id| is_valid_token(id, 128))
            .ok_or_else(|| {
                CoreError::new("parse_error", "herdr-core hello missing valid core.id")
            })?;
        let endpoint_generation = format!("unix:{peer_pid}:{dev}:{ino}:{core_id}");
        if let Some(expected) = expected_target
            && (core_id != expected.core_id || endpoint_generation != expected.raw)
        {
            return Err(CoreError::new(
                "stale_generation",
                "herdr-core listener identity differs from expected endpoint_generation",
            ));
        }

        session.info = CoreEndpointInfo {
            endpoint_identity: core_id,
            endpoint_generation,
            core_name: hello.core_name,
            version: hello.version,
            protocol_generation: generation,
        };
        session.methods = hello.methods.into_iter().collect();
        Ok(session)
    }

    /// Closes `self` and dials a brand-new admitted session.
    ///
    /// Only used when a previous reply was left half-read on this stream: those
    /// bytes are already lost, so any later request here would read the
    /// remainder first and answer `parse_error`. Closing first also releases a
    /// listener that serves one connection at a time. A failed reconnect keeps
    /// the ordinary connect-failure result (`herdr_core_unreachable` /
    /// `stale_generation`, `delivery_state:"not_delivered"`).
    fn replace_with_fresh(
        self,
        expected_target: Option<&ParsedExpectedUnixTarget>,
        timeout: Duration,
    ) -> Result<Self, CoreError> {
        let socket_path = self.socket_path.clone();
        drop(self);
        let fresh = Self::connect(&socket_path, expected_target, timeout)?;
        // Same admission the run path performs right after connecting.
        fresh.require_method("terminal.run")?;
        Ok(fresh)
    }

    fn require_method(&self, method: &str) -> Result<(), CoreError> {
        if self.methods.contains(method) {
            Ok(())
        } else {
            Err(CoreError::new(
                "runtime_capability_unsupported",
                format!("herdr-core hello did not advertise '{method}'"),
            ))
        }
    }

    fn rpc_call_raw(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CoreError> {
        self.rpc_call_raw_with_limit(method, params, timeout, CORE_RPC_MAX_LINE_BYTES)
    }

    /// Sends one JSON-RPC request and reads its line-delimited reply bounded by
    /// `max_line_bytes`. Returns `Ok(result)` on JSON-RPC success, or
    /// `Err(CoreError)` where transport/EOF/timeout/parse failures after
    /// writing the request carry `delivery_state = "unknown"` and
    /// `retryable = false`.
    fn rpc_call_raw_with_limit(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        max_line_bytes: usize,
    ) -> Result<Value, CoreError> {
        use std::io::{BufReader, Write};

        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.last_reply_complete = false;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_string(&payload).map_err(|error| {
            CoreError::new("encode_error", format!("encode rpc failed: {error}"))
        })?;
        line.push('\n');

        let _ = self.stream.set_write_timeout(Some(timeout));
        let _ = self.stream.set_read_timeout(Some(timeout));

        self.stream.write_all(line.as_bytes()).map_err(|error| {
            // Once write_all begins, partial bytes may have reached the peer.
            CoreError {
                code: "herdr_core_transport_error".to_owned(),
                message: sanitize_socket_from_message(
                    &format!("herdr-core write failed for {method}: {error}"),
                    &self.socket_path,
                ),
                retryable: false,
                delivery_state: "unknown",
            }
        })?;
        self.stream.flush().map_err(|error| CoreError {
            code: "herdr_core_transport_error".to_owned(),
            message: sanitize_socket_from_message(
                &format!("herdr-core flush failed for {method}: {error}"),
                &self.socket_path,
            ),
            retryable: false,
            delivery_state: "unknown",
        })?;

        let mut reader = BufReader::new(&self.stream);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let read =
                read_bounded_line(&mut reader, &mut buf, max_line_bytes).map_err(|error| {
                    let is_timeout = matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    );
                    CoreError {
                        code: if is_timeout {
                            "core_timeout".to_owned()
                        } else {
                            "herdr_core_transport_error".to_owned()
                        },
                        message: sanitize_socket_from_message(
                            &format!("herdr-core read failed for {method}: {error}"),
                            &self.socket_path,
                        ),
                        retryable: false,
                        delivery_state: "unknown",
                    }
                })?;
            if read == 0 {
                return Err(CoreError {
                    code: "herdr_core_eof".to_owned(),
                    message: format!("herdr-core closed connection before replying to {method}"),
                    retryable: false,
                    delivery_state: "unknown",
                });
            }
            let text = std::str::from_utf8(&buf).map_err(|_| CoreError {
                code: "parse_error".to_owned(),
                message: format!("herdr-core returned non-UTF-8 response for {method}"),
                retryable: false,
                delivery_state: "unknown",
            })?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let envelope: Value = serde_json::from_str(trimmed).map_err(|error| CoreError {
                code: "parse_error".to_owned(),
                message: format!("herdr-core returned malformed JSON for {method}: {error}"),
                retryable: false,
                delivery_state: "unknown",
            })?;
            // Skip asynchronous notifications that carry no matching `id`.
            if envelope.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            // A whole line for this request arrived, so the stream is back at a
            // message boundary whatever the payload says.
            self.last_reply_complete = true;
            if let Some(error) = envelope.get("error") {
                let kind = error.pointer("/data/kind").and_then(Value::as_str);
                let message = sanitize_socket_from_message(
                    error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("herdr-core RPC returned error"),
                    &self.socket_path,
                );
                let (code, delivery_state) = match kind {
                    Some(
                        k @ ("invalid_params" | "name_taken" | "invalid_template" | "not_found"
                        | "finished" | "config" | "spawn_failed" | "machine_unknown"
                        | "status_mismatch" | "not_text" | "edit_failed" | "needs_update"),
                    ) => (k.to_owned(), "not_delivered"),
                    Some("blocked") => ("human_boundary_blocked".to_owned(), "not_delivered"),
                    Some(other) => (format!("herdr_core_{other}"), "unknown"),
                    None => ("herdr_core_rpc_error".to_owned(), "unknown"),
                };
                return Err(CoreError {
                    code,
                    message,
                    retryable: false,
                    delivery_state,
                });
            }
            return envelope.get("result").cloned().ok_or_else(|| CoreError {
                code: "parse_error".to_owned(),
                message: format!("herdr-core response for {method} missing 'result'"),
                retryable: false,
                delivery_state: "unknown",
            });
        }
    }

    /// Calls `events.subscribe` and drains any immediately queued `event` /
    /// `missed` notifications from the same `BufReader` within `drain_window`.
    fn subscribe_events_and_drain(
        &mut self,
        params: Value,
        call_timeout: Duration,
        drain_window: Duration,
        max_events: usize,
    ) -> Result<(Value, Vec<Value>, bool), CoreError> {
        use std::io::{BufReader, Write};

        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.last_reply_complete = false;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "events.subscribe",
            "params": params,
        });
        let mut line = serde_json::to_string(&payload).map_err(|error| {
            CoreError::new("encode_error", format!("encode rpc failed: {error}"))
        })?;
        line.push('\n');

        let _ = self.stream.set_write_timeout(Some(call_timeout));
        let _ = self.stream.set_read_timeout(Some(call_timeout));

        self.stream.write_all(line.as_bytes()).map_err(|error| {
            CoreError::new(
                "herdr_core_transport_error",
                sanitize_socket_from_message(
                    &format!("herdr-core write failed for events.subscribe: {error}"),
                    &self.socket_path,
                ),
            )
        })?;
        self.stream.flush().map_err(|error| {
            CoreError::new(
                "herdr_core_transport_error",
                sanitize_socket_from_message(
                    &format!("herdr-core flush failed for events.subscribe: {error}"),
                    &self.socket_path,
                ),
            )
        })?;

        let mut reader = BufReader::new(&self.stream);
        let mut buf = Vec::new();
        let mut early_events: Vec<Value> = Vec::new();
        let mut missed = false;

        let result = loop {
            buf.clear();
            let read = read_bounded_line(&mut reader, &mut buf, CORE_RPC_MAX_LINE_BYTES).map_err(
                |error| {
                    let is_timeout = matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    );
                    CoreError {
                        code: if is_timeout {
                            "core_timeout".to_owned()
                        } else {
                            "herdr_core_transport_error".to_owned()
                        },
                        message: sanitize_socket_from_message(
                            &format!("herdr-core read failed for events.subscribe: {error}"),
                            &self.socket_path,
                        ),
                        retryable: is_timeout,
                        delivery_state: "not_delivered",
                    }
                },
            )?;
            if read == 0 {
                return Err(CoreError::new(
                    "herdr_core_eof",
                    "herdr-core closed connection before replying to events.subscribe",
                ));
            }
            let text = std::str::from_utf8(&buf).map_err(|_| {
                CoreError::new(
                    "parse_error",
                    "herdr-core returned non-UTF-8 response for events.subscribe",
                )
            })?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let envelope: Value = serde_json::from_str(trimmed).map_err(|error| {
                CoreError::new(
                    "parse_error",
                    format!("herdr-core returned malformed JSON for events.subscribe: {error}"),
                )
            })?;
            if envelope.get("id").and_then(Value::as_u64) != Some(id) {
                match envelope.get("method").and_then(Value::as_str) {
                    Some("missed") => {
                        missed = true;
                    }
                    Some("event") if early_events.len() < max_events => {
                        if let Some(sanitized) = sanitize_core_native_event(&envelope) {
                            early_events.push(sanitized);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            self.last_reply_complete = true;
            if let Some(error) = envelope.get("error") {
                let kind = error.pointer("/data/kind").and_then(Value::as_str);
                let message = sanitize_socket_from_message(
                    error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("herdr-core events.subscribe returned error"),
                    &self.socket_path,
                );
                let code = match kind {
                    Some("not_found") => "target_not_found".to_owned(),
                    Some(k @ ("invalid_params" | "machine_unknown" | "config")) => k.to_owned(),
                    Some(other) => format!("herdr_core_{other}"),
                    None => "herdr_core_rpc_error".to_owned(),
                };
                return Err(CoreError::new(code, message));
            }
            break envelope.get("result").cloned().ok_or_else(|| {
                CoreError::new(
                    "parse_error",
                    "herdr-core response for events.subscribe missing 'result'",
                )
            })?;
        };

        // Drain any queued notifications on the same BufReader within the bounded window.
        let drain_deadline = Instant::now() + drain_window;
        let _ = self.stream.set_read_timeout(Some(drain_window));
        while !missed && early_events.len() < max_events && Instant::now() < drain_deadline {
            buf.clear();
            match read_bounded_line(&mut reader, &mut buf, CORE_RPC_MAX_LINE_BYTES) {
                Ok(0) => break,
                Ok(_) => {
                    let Ok(text) = std::str::from_utf8(&buf) else {
                        break;
                    };
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(notif) = serde_json::from_str::<Value>(trimmed) else {
                        break;
                    };
                    match notif.get("method").and_then(Value::as_str) {
                        Some("heartbeat") => continue,
                        Some("missed") => {
                            missed = true;
                            break;
                        }
                        Some("event") => {
                            if let Some(sanitized) = sanitize_core_native_event(&notif) {
                                early_events.push(sanitized);
                            }
                        }
                        _ => {}
                    }
                }
                Err(_) => break,
            }
        }
        let _ = self.stream.set_read_timeout(Some(call_timeout));

        Ok((result, early_events, missed))
    }
}

#[cfg(unix)]
fn read_bounded_line<R: std::io::BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let newline_pos = available.iter().position(|b| *b == b'\n');
        let take = newline_pos.map_or(available.len(), |idx| idx + 1);
        if total + take > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "herdr-core response line exceeded size limit",
            ));
        }
        buf.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if newline_pos.is_some() {
            return Ok(total);
        }
    }
}

#[cfg(unix)]
fn verify_unix_peer_uid(stream: &std::os::unix::net::UnixStream) -> Result<(), CoreError> {
    use std::os::unix::io::AsRawFd;

    let fd = stream.as_raw_fd();
    let current_uid = unsafe { libc::geteuid() };

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let peer_uid = {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if rc != 0 {
            return Err(CoreError::new(
                "herdr_core_peer_uid_unverified",
                "cannot verify herdr-core peer UID",
            ));
        }
        uid
    };

    #[cfg(target_os = "linux")]
    let peer_uid = {
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc != 0 || (len as usize) < std::mem::size_of::<libc::ucred>() {
            return Err(CoreError::new(
                "herdr_core_peer_uid_unverified",
                "cannot verify herdr-core peer UID",
            ));
        }
        unsafe { cred.assume_init() }.uid
    };

    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux")))]
    return Err(CoreError::new(
        "herdr_core_peer_uid_unverified",
        "peer UID verification unsupported on this platform",
    ));

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "linux"))]
    {
        if peer_uid != current_uid {
            return Err(CoreError::new(
                "herdr_core_peer_uid_mismatch",
                format!(
                    "herdr-core peer effective uid {peer_uid} does not match current uid {current_uid}"
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn read_unix_peer_pid(stream: &std::os::unix::net::UnixStream) -> Result<i32, CoreError> {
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
        let mut cred = std::mem::MaybeUninit::<libc::ucred>::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                cred.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc == 0 && (len as usize) >= std::mem::size_of::<libc::ucred>() {
            let pid = unsafe { cred.assume_init() }.pid;
            if pid > 0 {
                return Ok(pid);
            }
        }
    }

    Err(CoreError::new(
        "herdr_core_peer_pid_unverified",
        "cannot verify connected herdr-core peer PID",
    ))
}

// ---------------------------------------------------------------------------
// Strict write target resolution & key validation
// ---------------------------------------------------------------------------

fn validate_allowed_keys(
    object: &Map<String, Value>,
    allowed: &[&str],
    method: &str,
) -> Result<(), CoreError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(CoreError::new(
                "invalid_params",
                format!("{method} does not accept parameter '{key}'"),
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
) -> Result<(), CoreError> {
    match object.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(()),
        Some(Value::Bool(true)) => Err(CoreError::new("invalid_params", true_message)),
        Some(_) => Err(CoreError::new(
            "invalid_params",
            format!("{method} '{key}' must be false or omitted"),
        )),
    }
}

fn optional_bool_default_false(
    object: &Map<String, Value>,
    key: &str,
    method: &str,
) -> Result<bool, CoreError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(CoreError::new(
            "invalid_params",
            format!("{method} '{key}' must be a boolean"),
        )),
    }
}

fn validate_core_terminal_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

fn is_approved_named_key(token: &str) -> bool {
    matches!(
        token,
        "enter"
            | "return"
            | "kp_enter"
            | "esc"
            | "escape"
            | "tab"
            | "backtab"
            | "space"
            | "backspace"
            | "bs"
            | "delete"
            | "del"
            | "insert"
            | "ins"
            | "home"
            | "end"
            | "pageup"
            | "pgup"
            | "pagedown"
            | "pgdn"
            | "up"
            | "down"
            | "left"
            | "right"
            | "f1"
            | "f2"
            | "f3"
            | "f4"
            | "f5"
            | "f6"
            | "f7"
            | "f8"
            | "f9"
            | "f10"
            | "f11"
            | "f12"
    )
}

fn is_single_printable_ascii(token: &str) -> bool {
    let mut chars = token.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    chars.next().is_none() && ch.is_ascii_graphic()
}

fn is_approved_key_token(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > CORE_KEYS_MAX_TOKEN_BYTES
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return false;
    }
    if is_single_printable_ascii(raw) {
        return true;
    }
    let lower = raw.to_ascii_lowercase();
    if is_approved_named_key(&lower) {
        return true;
    }
    if let Some((prefix, base)) = lower.rsplit_once('+') {
        if base.is_empty() || (!is_single_printable_ascii(base) && !is_approved_named_key(base)) {
            return false;
        }
        let mut seen = HashSet::new();
        for modifier in prefix.split('+') {
            if !matches!(modifier, "ctrl" | "alt" | "shift" | "super" | "meta") {
                return false;
            }
            if !seen.insert(modifier) {
                return false;
            }
        }
        return !seen.is_empty();
    }
    false
}

fn is_submit_key(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "enter" | "return" | "kp_enter" | "ctrl+m" | "ctrl+j"
    ) {
        return true;
    }
    if let Some((_, base)) = lower.rsplit_once('+') {
        return matches!(base, "enter" | "return" | "kp_enter");
    }
    false
}

fn is_interrupt_key(raw: &str) -> bool {
    matches!(
        raw.to_ascii_lowercase().as_str(),
        "ctrl+c" | "ctrl+d" | "ctrl+z" | "ctrl+\\"
    )
}

pub(crate) fn validate_keys_tokens(
    object: &Map<String, Value>,
    allow_submit: bool,
    allow_interrupt: bool,
) -> Result<Vec<String>, (&'static str, String)> {
    let Some(items) = object.get("keys").and_then(Value::as_array) else {
        return Err((
            "invalid_params",
            "herdr_mcp.terminal.keys requires a non-empty 'keys' string array".to_owned(),
        ));
    };
    if items.is_empty() || items.len() > CORE_KEYS_MAX_ITEMS {
        return Err((
            "invalid_params",
            format!("herdr_mcp.terminal.keys 'keys' must have 1..={CORE_KEYS_MAX_ITEMS} entries"),
        ));
    }
    let mut keys = Vec::with_capacity(items.len());
    for item in items {
        let Some(token) = item.as_str() else {
            return Err((
                "invalid_params",
                "every entry in 'keys' must be a string".to_owned(),
            ));
        };
        if !is_approved_key_token(token) {
            return Err((
                "invalid_params",
                format!("unsupported or malformed key token '{token}'"),
            ));
        }
        if is_submit_key(token) && !allow_submit {
            return Err((
                "submit_key_authorization_required",
                format!(
                    "submit key '{token}' requires explicit allow_submit=true on herdr_mcp.terminal.keys"
                ),
            ));
        }
        if is_interrupt_key(token) && !allow_interrupt {
            return Err((
                "interrupt_key_authorization_required",
                format!(
                    "interrupt key '{token}' requires explicit allow_interrupt=true on herdr_mcp.terminal.keys"
                ),
            ));
        }
        keys.push(token.to_owned());
    }
    Ok(keys)
}

fn validate_keys_arg(
    object: &Map<String, Value>,
    allow_submit: bool,
    allow_interrupt: bool,
) -> Result<Vec<String>, CoreError> {
    validate_keys_tokens(object, allow_submit, allow_interrupt)
        .map_err(|(code, msg)| CoreError::new(code, msg))
}

/// Pre-connect listener `(dev, ino)` fence for Core writes (`terminal.put`,
/// `send`, `keys`, `exec`). Rejects stale `unix:<pid>:<dev>:<ino>:<core_id>`
/// generations via pure `lstat` before opening any socket connection.
fn precheck_core_write_endpoint_generation(
    socket_path: &Path,
    object: &Map<String, Value>,
) -> Result<(), CoreError> {
    let raw_ref = optional_non_empty_string(object, "terminal_ref", 512)
        .map_err(|err| CoreError::new(err.code, err.message))?;
    let expected_generation = optional_non_empty_string(object, "expected_generation", 256)
        .map_err(|err| CoreError::new(err.code, err.message))?;

    let parsed_ref = match raw_ref.as_deref() {
        Some(value) => Some(parse_core_terminal_ref(value)?),
        None => None,
    };

    if let (Some(reference), Some(expected)) = (&parsed_ref, expected_generation.as_deref())
        && expected.starts_with("unix:")
        && reference.endpoint_generation != expected
    {
        return Err(CoreError::new(
            "stale_generation",
            "expected_generation conflicts with terminal_ref endpoint_generation",
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        if let Ok(metadata) = std::fs::symlink_metadata(socket_path)
            && metadata.file_type().is_socket()
        {
            let live_dev = metadata.dev();
            let live_ino = metadata.ino();
            if let Some(reference) = &parsed_ref
                && let Some(parsed_gen) = parse_expected_unix_target(&reference.endpoint_generation)
                && (parsed_gen.dev != live_dev || parsed_gen.ino != live_ino)
            {
                return Err(CoreError::new(
                    "stale_generation",
                    "core terminal_ref endpoint_generation does not match current listener socket fingerprint",
                ));
            }
            if let Some(expected) = expected_generation.as_deref()
                && expected.starts_with("unix:")
                && let Some(parsed_gen) = parse_expected_unix_target(expected)
                && (parsed_gen.dev != live_dev || parsed_gen.ino != live_ino)
            {
                return Err(CoreError::new(
                    "stale_generation",
                    "expected_generation does not match current core listener socket fingerprint",
                ));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = socket_path;
    }

    Ok(())
}

/// Strict target resolution for Core writes (`terminal.send` / `terminal.keys`).
///
/// Unlike read resolution (`resolve_single_terminal`), a stale `endpoint_generation`
/// in `core_ref_v1` (e.g. after Core restart) is ALWAYS refused (`stale_generation`).
fn resolve_single_terminal_for_write(
    socket_path: &Path,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Result<ResolvedCoreTarget, CoreError> {
    precheck_core_write_endpoint_generation(socket_path, object)?;
    let resolved = resolve_single_terminal(socket_path, object, deadline)?;
    if resolved.endpoint_generation_changed {
        return Err(CoreError::new(
            "stale_generation",
            "core terminal_ref endpoint_generation is stale after Core restart; re-resolve with terminal.list/read before writing",
        ));
    }
    if resolved.record.state != "live" {
        return Err(CoreError::new(
            "finished",
            format!(
                "core terminal '{}' is '{}' (not live); refusing write",
                resolved.record.address, resolved.record.state
            ),
        ));
    }
    Ok(resolved)
}

fn verify_owned_terminal_receipt(
    store: &StateStore,
    resolved: &ResolvedCoreTarget,
) -> Result<CoreCreationReceipt, CoreError> {
    match find_matching_creation_receipt(
        store,
        &resolved.info.endpoint_identity,
        &resolved.record.address,
        resolved.record.created_ms,
    ) {
        Ok(Some(receipt)) => Ok(receipt),
        Ok(None) => Err(CoreError::new(
            "creation_receipt_missing",
            format!(
                "refusing write to core terminal '{}': no matching runtime creation receipt for (core_id={}, address={}, created_ms={}); labels never authorize writes",
                resolved.record.address,
                resolved.info.endpoint_identity,
                resolved.record.address,
                resolved.record.created_ms
            ),
        )),
        Err(error) => Err(CoreError::new(
            "state_store_unavailable",
            format!("cannot verify runtime creation receipt: {error}"),
        )),
    }
}

fn map_core_write_rpc_error(resp: &Value, socket_path: &Path, deadline: Instant) -> CoreError {
    let mut err = map_core_rpc_error(resp, socket_path, deadline);
    let kind = resp.get("kind").and_then(Value::as_str);
    if kind == Some("status_mismatch") {
        err.code = "status_mismatch".to_owned();
        err.delivery_state = "not_delivered";
        err.retryable = false;
    } else if kind == Some("blocked") || err.code == "human_boundary_blocked" {
        err.code = "human_boundary_blocked".to_owned();
        err.delivery_state = "not_delivered";
        err.retryable = false;
    } else if err.delivery_state == "unknown" {
        // Uncertain writes are NEVER retryable.
        err.retryable = false;
    }
    err
}

// ---------------------------------------------------------------------------
// Core write handlers (`terminal.run`, `terminal.send`, `terminal.keys`)
// ---------------------------------------------------------------------------

/// Whether `argv[0]` names a template in a `templates.list` reply
/// (`{"templates":[{"name":...}]}`, the same match `crate::runtime_adapter`
/// uses for `--spawn-kind core:<template>`).
///
/// herdr-core switches `terminal.run` to *template mode* when `argv[0]` names a
/// template, and then holds the reply until the agent it launched is ready — up
/// to 60s (`hc schema` terminal.run; `hc --skill`: "Template launches allow up
/// to 60 seconds for readiness"). That is past this call's write budget, so
/// template argv must be refused before anything is transmitted instead of
/// timing out into `delivery_state:"unknown"` plus an unclaimable orphan
/// terminal for a launch that actually succeeded.
fn core_run_argv0_names_template(templates_raw: &Value, argv0: &str) -> bool {
    templates_raw
        .get("templates")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("name").and_then(Value::as_str) == Some(argv0))
        })
}

struct ManagedShellGuard(Option<crate::terminal_ops::ManagedShellSpec>);

impl ManagedShellGuard {
    #[cfg_attr(not(unix), allow(dead_code))]
    fn as_ref(&self) -> Option<&crate::terminal_ops::ManagedShellSpec> {
        self.0.as_ref()
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ManagedShellGuard {
    fn drop(&mut self) {
        if let Some(spec) = self.0.take() {
            spec.cleanup();
        }
    }
}

#[cfg(unix)]
struct AgentBindingGuard(Option<crate::terminal_ops::AgentBindingSpec>);

#[cfg(unix)]
impl AgentBindingGuard {
    fn as_ref(&self) -> Option<&crate::terminal_ops::AgentBindingSpec> {
        self.0.as_ref()
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for AgentBindingGuard {
    fn drop(&mut self) {
        if let Some(binding) = self.0.take() {
            binding.cleanup();
        }
    }
}

/// Handles `herdr_mcp.terminal.run` on the built-in local Core endpoint.
pub(crate) fn handle_run(
    core_config: &CoreEndpointConfig,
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
            "labels",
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
        "keep=true is unsupported on herdr_mcp.terminal.run; runtime-created terminals disable keep recovery",
    ) {
        return err.into_json(method);
    }

    let managed_shell = match crate::terminal_ops::parse_managed_shell_flag(object) {
        Ok(v) => v,
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };
    let agent_kind = match crate::terminal_ops::parse_and_validate_agent_kind(object) {
        Ok(v) => v,
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };
    if managed_shell && agent_kind.is_some() {
        return CoreError::new(
            "invalid_params",
            "managed_shell=true and agent_kind cannot be combined",
        )
        .into_json(method);
    }

    let Some(raw_cwd) = object.get("cwd").and_then(Value::as_str) else {
        return CoreError::new(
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
            return CoreError::new(code, message).into_json(method);
        }
    };

    let mut managed_guard = ManagedShellGuard(None);
    let argv: Vec<String> = if managed_shell {
        if object.get("argv").is_some_and(|v| !v.is_null()) {
            return CoreError::new(
                "invalid_params",
                "argv must be omitted when managed_shell=true",
            )
            .into_json(method);
        }
        let spec = match crate::terminal_ops::prepare_managed_shell(&canonical_cwd) {
            Ok(spec) => spec,
            Err(err) => return CoreError::new(err.code, err.message).into_json(method),
        };
        let argv = spec.argv.clone();
        managed_guard = ManagedShellGuard(Some(spec));
        argv
    } else {
        let Some(argv_items) = object.get("argv").and_then(Value::as_array) else {
            return CoreError::new(
                "invalid_params",
                "herdr_mcp.terminal.run requires a non-empty 'argv' string array",
            )
            .into_json(method);
        };
        if argv_items.is_empty() || argv_items.len() > CORE_RUN_MAX_ARGV_ITEMS {
            return CoreError::new(
                "invalid_params",
                format!(
                    "herdr_mcp.terminal.run 'argv' must have 1..={CORE_RUN_MAX_ARGV_ITEMS} items"
                ),
            )
            .into_json(method);
        }
        let mut argv = Vec::with_capacity(argv_items.len());
        let mut total_argv_bytes = 0usize;
        for (idx, item) in argv_items.iter().enumerate() {
            let Some(arg) = item.as_str() else {
                return CoreError::new("invalid_params", "every 'argv' entry must be a string")
                    .into_json(method);
            };
            if idx == 0 && arg.trim().is_empty() {
                return CoreError::new(
                    "invalid_params",
                    "'argv[0]' must be a non-empty executable",
                )
                .into_json(method);
            }
            if arg.contains('\0') {
                return CoreError::new(
                    "invalid_params",
                    "'argv' entries must not contain NUL bytes",
                )
                .into_json(method);
            }
            if arg.len() > CORE_RUN_MAX_ARG_BYTES {
                return CoreError::new(
                    "invalid_params",
                    format!("'argv' entry exceeds {CORE_RUN_MAX_ARG_BYTES} bytes"),
                )
                .into_json(method);
            }
            total_argv_bytes = total_argv_bytes.saturating_add(arg.len());
            if total_argv_bytes > CORE_RUN_MAX_TOTAL_ARGV_BYTES {
                return CoreError::new(
                    "invalid_params",
                    format!("total 'argv' size exceeds {CORE_RUN_MAX_TOTAL_ARGV_BYTES} bytes"),
                )
                .into_json(method);
            }
            argv.push(arg.to_owned());
        }
        argv
    };

    let name = match object.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) if validate_core_terminal_name(raw) => Some(raw.clone()),
        Some(_) => {
            return CoreError::new(
                "invalid_params",
                "herdr_mcp.terminal.run 'name' must match [a-z0-9_.-]{1,32}",
            )
            .into_json(method);
        }
    };

    let labels = match object.get("labels") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => {
            if map.len() > CORE_RUN_MAX_LABELS {
                return CoreError::new(
                    "invalid_params",
                    format!("herdr_mcp.terminal.run 'labels' may have at most {CORE_RUN_MAX_LABELS} entries"),
                )
                .into_json(method);
            }
            let mut validated = Map::new();
            for (k, v) in map {
                let Some(val) = v.as_str() else {
                    return CoreError::new(
                        "invalid_params",
                        "herdr_mcp.terminal.run 'labels' values must be strings",
                    )
                    .into_json(method);
                };
                if k.is_empty()
                    || k.len() > CORE_RUN_MAX_LABEL_BYTES
                    || val.len() > CORE_RUN_MAX_LABEL_BYTES
                    || k.chars().any(|ch| ch.is_control() || ch.is_whitespace())
                    || val.chars().any(char::is_control)
                {
                    return CoreError::new(
                        "invalid_params",
                        "herdr_mcp.terminal.run 'labels' keys/values must be bounded and control-free",
                    )
                    .into_json(method);
                }
                validated.insert(k.clone(), Value::String(val.to_owned()));
            }
            Some(validated)
        }
        Some(_) => {
            return CoreError::new(
                "invalid_params",
                "herdr_mcp.terminal.run 'labels' must be an object of string values",
            )
            .into_json(method);
        }
    };

    let expected_target = match optional_non_empty_string(object, "expected_generation", 256) {
        Ok(None) => None,
        Ok(Some(raw)) => match parse_expected_unix_target(&raw) {
            Some(parsed) => Some(parsed),
            None => {
                return CoreError::new(
                    "invalid_params",
                    "expected_generation must be unix:<pid>:<dev>:<ino>:<core_id>",
                )
                .into_json(method);
            }
        },
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };

    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    if Instant::now() >= deadline {
        return CoreError::deadline_exceeded(
            "overall deadline exceeded before contacting the core endpoint",
        )
        .into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (
            store,
            argv,
            canonical_cwd,
            name,
            labels,
            expected_target,
            socket_path,
            managed_guard,
            agent_kind,
        );
        CoreError::new(
            "herdr_core_windows_ipc_unverified",
            "herdr-core terminal.run is fail-closed on non-Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let mut session =
            match CoreUnixSession::connect(socket_path, expected_target.as_ref(), remaining) {
                Ok(session) => session,
                Err(err) => return err.into_json(method),
            };
        if let Err(err) = session.require_method("terminal.run") {
            return err.into_json(method);
        }

        // Template-mode guard. `argv[0]` naming a herdr-core template makes the
        // peer start the template's command and answer only after agent
        // readiness (up to 60s), which is far beyond `CORE_WRITE_RPC_TIMEOUT`
        // and the routed call's overall deadline. Timing out here would record
        // `delivery_state:"unknown"` and a pending spawn gap, leaving the live
        // terminal unclaimable for a launch that succeeded. `templates.list` is
        // the authoritative name source (feature-detected: a peer that does not
        // advertise it cannot have template mode), so refuse a template name
        // before reserving anything. Program argv keeps the ordinary path.
        //
        // The probe is read-only and bounded to a small slice of the remaining
        // budget, and its failure is NOT a refusal: launching programs is this
        // verb's main job, so a flaky `templates.list` falls back to the
        // pre-guard behavior (`terminal.run` with nearly its full budget). Only a
        // failure that left the reply half-read costs the session: those bytes
        // are gone, so the run request would read the remainder first and answer
        // `parse_error` with `delivery_state:"unknown"`, which is exactly the
        // orphan this guard exists to prevent. In that case dial a fresh admitted
        // session inside the remaining budget before transmitting anything.
        if managed_guard.as_ref().is_none() && session.methods.contains(CORE_TEMPLATES_LIST_METHOD)
        {
            let probe_timeout = (deadline.saturating_duration_since(Instant::now()) / 4)
                .min(CORE_TEMPLATE_PROBE_MAX_TIMEOUT);
            match session.rpc_call_raw(CORE_TEMPLATES_LIST_METHOD, json!({}), probe_timeout) {
                Ok(templates_raw) => {
                    if core_run_argv0_names_template(&templates_raw, &argv[0]) {
                        let template = &argv[0];
                        return CoreError::new(
                            "core_template_argv_unsupported",
                            format!(
                                "'{template}' is a herdr-core template name, not a program: herdr-core starts template mode for it and may hold the reply for up to 60s of agent readiness, beyond this runtime's {}s write budget, which would leave an unclaimable orphan terminal; launch the template with `agent dispatch --spawn-kind core:{template}` (spawn.kind \"core:{template}\"), and to run a program that happens to share that name, pass its absolute path instead (for example \"/usr/bin/{template}\")",
                                CORE_WRITE_RPC_TIMEOUT.as_secs(),
                            ),
                        )
                        .into_json(method);
                    }
                }
                // A complete JSON-RPC error reply answered the probe, so the
                // stream is still at a message boundary and stays reusable.
                Err(_) if session.last_reply_complete => {}
                Err(_) => {
                    let remaining = deadline
                        .saturating_duration_since(Instant::now())
                        .min(CORE_WRITE_RPC_TIMEOUT);
                    // A zero budget would disable the socket timeouts of the
                    // fresh session; nothing has been written yet, so stop here.
                    if remaining.is_zero() {
                        return CoreError::deadline_exceeded(
                            "overall deadline exceeded before reconnecting after the template probe",
                        )
                        .into_json(method);
                    }
                    session = match session.replace_with_fresh(expected_target.as_ref(), remaining)
                    {
                        Ok(fresh) => fresh,
                        Err(err) => return err.into_json(method),
                    };
                }
            }
        }

        let mut binding_guard = AgentBindingGuard(if let Some(ref kind) = agent_kind {
            match crate::terminal_ops::prepare_agent_binding(kind) {
                Ok(spec) => Some(spec),
                Err(err) => return CoreError::new(err.code, err.message).into_json(method),
            }
        } else {
            None
        });

        let op_id = generate_run_op_id();
        let reserved_at_ms = now_epoch_ms_u64();
        let cwd_string = canonical_cwd.to_string_lossy().into_owned();
        let gap = CoreSpawnGapRecord {
            schema_version: 1,
            op_id: op_id.clone(),
            core_id: Some(session.info.endpoint_identity.clone()),
            cwd: cwd_string.clone(),
            since_ms: reserved_at_ms,
        };
        // Core ⑦: persist the launch reservation BEFORE transmitting `terminal.run`
        // so any response loss or crash leaves an active SpawnGap in C1 topology and
        // never lets unidentified new terminals be claimed.
        if let Err(error) = reserve_run_gap(store, &gap) {
            return CoreError::new(
                "state_store_unavailable",
                format!("cannot persist Core launch reservation before terminal.run: {error}"),
            )
            .into_json(method);
        }

        let mut rpc_params = Map::new();
        rpc_params.insert("argv".to_owned(), json!(argv));
        rpc_params.insert("cwd".to_owned(), json!(cwd_string));
        rpc_params.insert("wait".to_owned(), json!(false));
        rpc_params.insert("keep".to_owned(), json!(false));
        rpc_params.insert("no_parent".to_owned(), json!(true));
        rpc_params.insert("outlive_parent".to_owned(), json!(true));
        rpc_params.insert("no_notify".to_owned(), json!(true));
        if let Some(name) = name {
            rpc_params.insert("name".to_owned(), json!(name));
        }
        if let Some(labels) = labels {
            rpc_params.insert("labels".to_owned(), Value::Object(labels));
        }

        let call_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let raw =
            match session.rpc_call_raw("terminal.run", Value::Object(rpc_params), call_timeout) {
                Ok(raw) => raw,
                Err(err) => {
                    if err.delivery_state == "not_delivered" {
                        let _ = update_run_gap(store, &gap, "cleared", "not_delivered");
                        return err.into_json(method);
                    }
                    let _ = update_run_gap(store, &gap, "pending", "receipt_lost");
                    let mut payload = err.into_json(method);
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("op_id".to_owned(), json!(op_id));
                        obj.insert("receipt_recorded".to_owned(), json!(false));
                    }
                    return payload;
                }
            };

        let record = match parse_terminal_record(&raw) {
            Ok(record) => record,
            Err(err) => {
                let _ = update_run_gap(store, &gap, "pending", "receipt_lost");
                let mut payload = CoreError {
                    code: err.code,
                    message: err.message,
                    retryable: false,
                    delivery_state: "unknown",
                }
                .into_json(method);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("op_id".to_owned(), json!(op_id));
                    obj.insert("receipt_recorded".to_owned(), json!(false));
                }
                return payload;
            }
        };

        let receipt = CoreCreationReceipt {
            schema_version: 1,
            op_id: op_id.clone(),
            source: "terminal_run".to_owned(),
            task_id: None,
            core_id: session.info.endpoint_identity.clone(),
            address: record.address.clone(),
            created_ms: record.created_ms,
            cwd: cwd_string.clone(),
            recorded_at_ms: now_epoch_ms_u64(),
        };
        if let Err(error) = commit_run_receipt_atomic(store, &receipt, &gap) {
            let _ = update_run_gap(store, &gap, "pending", "receipt_lost");
            let mut payload = CoreError {
                code: "creation_receipt_persist_failed".to_owned(),
                message: format!(
                    "terminal '{}' started on Core, but persisting creation receipt failed: {error}; terminal is not claimed",
                    record.address
                ),
                retryable: false,
                delivery_state: "unknown",
            }
            .into_json(method);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("op_id".to_owned(), json!(op_id));
                obj.insert("receipt_recorded".to_owned(), json!(false));
            }
            return payload;
        }

        if let Some(spec) = managed_guard.as_ref()
            && let Err(error) =
                crate::terminal_ops::persist_managed_shell(store, &receipt.op_id, spec)
        {
            return CoreError {
                code: "state_store_unavailable".to_owned(),
                message: format!(
                    "Core terminal started, but managed shell metadata failed to persist: {error}"
                ),
                retryable: false,
                delivery_state: "unknown",
            }
            .into_json(method);
        }
        managed_guard.disarm();
        if let Some(binding) = binding_guard.as_ref()
            && let Err(error) =
                crate::terminal_ops::persist_agent_binding(store, &receipt.op_id, binding)
        {
            return CoreError {
                code: "state_store_unavailable".to_owned(),
                message: format!(
                    "Core terminal started, but agent binding metadata failed to persist: {error}"
                ),
                retryable: false,
                delivery_state: "unknown",
            }
            .into_json(method);
        }
        binding_guard.disarm();

        let target = format!("core:{}", record.address);
        let terminal_ref = record.terminal_ref(&session.info);
        let object_generation = record.object_generation(&session.info.endpoint_identity);
        let mut resp = json!({
            "ok": true,
            "runtime": "core",
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "delivery_state": "delivered",
            "fallback_allowed": false,
            "op_id": op_id,
            "receipt_recorded": true,
            "creation_receipt": {
                "op_id": receipt.op_id,
                "core_id": receipt.core_id,
                "address": receipt.address,
                "created_ms": receipt.created_ms,
            },
            "endpoint_identity": session.info.endpoint_identity,
            "endpoint_generation": session.info.endpoint_generation,
            "pane_id": record.address,
            "address": record.address,
            "target": target,
            "terminal_ref": terminal_ref,
            "created_ms": record.created_ms,
            "cwd": cwd_string,
            "state": record.state,
            "reported": record.reported,
            "keep": record.keep,
            "turn": record.turn,
            "identity": {
                "backend_kind": "core",
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": session.info.endpoint_identity,
                "endpoint_generation": session.info.endpoint_generation,
                "object_id": record.address,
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
        resp
    }
}

/// `herdr_mcp.terminal.dispatch_agent` is closed on `herdr-core`: `herdr-core`
/// provides no authoritative live agent identity, and neither a caller-supplied
/// `agent_kind` label nor process/template/OSC 7501 `status.app` metadata proves
/// that a live terminal runs a supported agent. After cross-machine validation
/// and `HERDR_MCP_READONLY` (`readonly_mode`), refuses with
/// `agent_identity_unverifiable` (`delivery_state: "not_delivered"`) before any
/// socket or write RPC.
pub(crate) fn handle_dispatch_agent(
    _core_config: &CoreEndpointConfig,
    _store: &mut StateStore,
    object: &Map<String, Value>,
    _deadline: Instant,
) -> Value {
    let method = TERMINAL_DISPATCH_AGENT_METHOD;
    if let Err(err) = crate::tmux_terminal::reject_cross_machine(object) {
        return CoreError::new(err.code, err.message).into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }
    CoreError::new(
        "agent_identity_unverifiable",
        "terminal.dispatch_agent is unsupported on herdr-core terminals: herdr-core provides no authoritative live agent identity, and neither caller-supplied agent_kind nor process/OSC 7501 metadata is proof of a supported agent",
    )
    .into_json(method)
}

/// Receipt-gated `herdr_mcp.terminal.exec` for Core: launches bounded `argv`
/// inside a verified `managed_shell=true` Core terminal only when both native
/// OSC 7501 (`reported && idle`) and the shell state file prove readiness.
pub(crate) fn handle_exec(
    core_config: &CoreEndpointConfig,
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
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }
    let argv = match crate::terminal_ops::validate_exec_argv(object) {
        Ok(argv) => argv,
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };
    let confirm_timeout = match crate::terminal_ops::parse_exec_confirm_timeout(object) {
        Ok(t) => t,
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };

    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_terminal_for_write(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };
    let receipt = match verify_owned_terminal_receipt(store, &resolved) {
        Ok(receipt) => receipt,
        Err(err) => return err.into_json(method),
    };

    if resolved.record.status.as_deref() == Some("blocked") {
        return CoreError::new(
            "human_boundary_blocked",
            format!(
                "core terminal '{}' is in blocked state; refusing exec",
                resolved.record.address
            ),
        )
        .into_json(method);
    }
    if resolved.record.status.as_deref() == Some("working") {
        return CoreError::new(
            "shell_busy",
            format!(
                "core terminal '{}' is busy (status=working); refusing exec",
                resolved.record.address
            ),
        )
        .into_json(method);
    }
    if !resolved.record.reported || resolved.record.status.as_deref() != Some("idle") {
        return CoreError::new(
            "shell_state_unknown",
            format!(
                "core terminal '{}' does not report idle shell readiness (reported={}, status={:?})",
                resolved.record.address, resolved.record.reported, resolved.record.status
            ),
        )
        .into_json(method);
    }

    let shell = match crate::terminal_ops::verify_managed_shell_ready(store, &receipt.op_id) {
        Ok(shell) => shell,
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };
    let exec_cwd = match crate::terminal_ops::resolve_exec_cwd(object, Some(&receipt.cwd)) {
        Ok(cwd) => cwd,
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };
    if Instant::now() >= deadline {
        return CoreError::deadline_exceeded(
            "overall deadline exceeded before executing command in core terminal",
        )
        .into_json(method);
    }
    let job = match crate::terminal_ops::stage_exec_job(&shell, &argv, &exec_cwd) {
        Ok(job) => job,
        Err(err) => return CoreError::new(err.code, err.message).into_json(method),
    };

    let selection = core_selection(socket_path);
    let expected_target = json!(resolved.info.endpoint_generation);
    let send_text = job.launch_line.trim_end_matches('\n');
    let send_resp = send_core_terminal_rpc(
        &selection,
        &resolved.record.address,
        send_text,
        Some(&expected_target),
        Some("idle"),
    );
    if send_resp.get("ok").and_then(Value::as_bool) != Some(true) {
        let mapped = map_core_write_rpc_error(&send_resp, socket_path, deadline);
        if mapped.delivery_state == "not_delivered" {
            job.cleanup_before_send();
        }
        return mapped.into_json(method);
    }

    let conf = crate::terminal_ops::await_exec_start_confirmation(&job, confirm_timeout, deadline);
    let target = format!("core:{}", resolved.record.address);
    let terminal_ref = resolved.record.terminal_ref(&resolved.info);
    let object_generation = resolved
        .record
        .object_generation(&resolved.info.endpoint_identity);
    let mut response = json!({
        "ok": true,
        "method": method,
        "runtime": "core",
        "backend_kind": "core",
        "backend_instance": CORE_BUILTIN_ALIAS,
        "fallback_allowed": false,
        "creation_receipt_op_id": receipt.op_id,
        "endpoint_identity": resolved.info.endpoint_identity,
        "endpoint_generation": resolved.info.endpoint_generation,
        "pane_id": resolved.record.address,
        "address": resolved.record.address,
        "target": target,
        "terminal_ref": terminal_ref,
        "cwd": exec_cwd.to_string_lossy(),
        "turn": send_resp.get("turn").cloned().unwrap_or(Value::Null),
        "identity": {
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "endpoint_identity": resolved.info.endpoint_identity,
            "endpoint_generation": resolved.info.endpoint_generation,
            "object_id": resolved.record.address,
            "object_generation": object_generation,
        },
        "capabilities": capabilities_json(),
    });
    crate::terminal_ops::apply_exec_confirmation(&mut response, &job, conf);
    response
}

/// Handles `herdr_mcp.terminal.send` for a runtime-created Core terminal.
pub(crate) fn handle_send(
    core_config: &CoreEndpointConfig,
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
            "if",
            "force",
            "wait",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = validate_false_or_omitted(
        object,
        "force",
        method,
        "force=true is prohibited on herdr_mcp.terminal.send (human boundary)",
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

    let Some(text) = object.get("text").and_then(Value::as_str) else {
        return CoreError::new(
            "invalid_params",
            "herdr_mcp.terminal.send requires a non-empty string 'text'",
        )
        .into_json(method);
    };
    if text.trim().is_empty() {
        return CoreError::new(
            "invalid_params",
            "herdr_mcp.terminal.send 'text' must not be empty",
        )
        .into_json(method);
    }
    if text.len() > HC_TERMINAL_SEND_MAX_BYTES {
        return CoreError::new(
            "invalid_params",
            format!("herdr_mcp.terminal.send 'text' exceeds {HC_TERMINAL_SEND_MAX_BYTES} bytes"),
        )
        .into_json(method);
    }
    if text.contains('\0') {
        return CoreError::new(
            "invalid_params",
            "herdr_mcp.terminal.send 'text' must not contain NUL bytes",
        )
        .into_json(method);
    }

    let if_state = match object.get("if").and_then(Value::as_str) {
        Some(state @ ("idle" | "working")) => state,
        _ => {
            return CoreError::new(
                "invalid_params",
                "herdr_mcp.terminal.send requires 'if' set to 'idle' or 'working'",
            )
            .into_json(method);
        }
    };

    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_terminal_for_write(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };
    let receipt = match verify_owned_terminal_receipt(store, &resolved) {
        Ok(receipt) => receipt,
        Err(err) => return err.into_json(method),
    };

    // Core ②: terminals that do not report OSC 7501 are refused before sending.
    if !resolved.record.reported {
        return CoreError::new(
            "status_mismatch",
            format!(
                "core terminal '{}' does not report OSC 7501 status; refusing conditional send",
                resolved.record.address
            ),
        )
        .into_json(method);
    }

    if Instant::now() >= deadline {
        return CoreError::deadline_exceeded(
            "overall deadline exceeded before sending to core terminal",
        )
        .into_json(method);
    }

    let selection = core_selection(socket_path);
    let expected_target = json!(resolved.info.endpoint_generation);
    let send_resp = send_core_terminal_rpc(
        &selection,
        &resolved.record.address,
        text,
        Some(&expected_target),
        Some(if_state),
    );
    if send_resp.get("ok").and_then(Value::as_bool) != Some(true) {
        return map_core_write_rpc_error(&send_resp, socket_path, deadline).into_json(method);
    }

    let target = format!("core:{}", resolved.record.address);
    let terminal_ref = resolved.record.terminal_ref(&resolved.info);
    let object_generation = resolved
        .record
        .object_generation(&resolved.info.endpoint_identity);
    json!({
        "ok": true,
        "runtime": "core",
        "backend_kind": "core",
        "backend_instance": CORE_BUILTIN_ALIAS,
        "delivery_state": "delivered",
        "fallback_allowed": false,
        "endpoint_identity": resolved.info.endpoint_identity,
        "endpoint_generation": resolved.info.endpoint_generation,
        "pane_id": resolved.record.address,
        "address": resolved.record.address,
        "target": target,
        "terminal_ref": terminal_ref,
        "identity": {
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "endpoint_identity": resolved.info.endpoint_identity,
            "endpoint_generation": resolved.info.endpoint_generation,
            "object_id": resolved.record.address,
            "object_generation": object_generation,
        },
        "if": if_state,
        "turn": send_resp.get("turn").cloned().unwrap_or(Value::Null),
        "started": send_resp.get("started").cloned().unwrap_or(Value::Null),
        "status": send_resp.get("status").cloned().unwrap_or(Value::Null),
        "creation_receipt_op_id": receipt.op_id,
        "capabilities": capabilities_json(),
    })
}

/// Handles `herdr_mcp.terminal.keys` for a runtime-created Core terminal.
pub(crate) fn handle_keys(
    core_config: &CoreEndpointConfig,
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

    let allow_submit = match optional_bool_default_false(object, "allow_submit", method) {
        Ok(v) => v,
        Err(err) => return err.into_json(method),
    };
    let allow_interrupt = match optional_bool_default_false(object, "allow_interrupt", method) {
        Ok(v) => v,
        Err(err) => return err.into_json(method),
    };
    let keys = match validate_keys_arg(object, allow_submit, allow_interrupt) {
        Ok(keys) => keys,
        Err(err) => return err.into_json(method),
    };

    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_terminal_for_write(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };
    let receipt = match verify_owned_terminal_receipt(store, &resolved) {
        Ok(receipt) => receipt,
        Err(err) => return err.into_json(method),
    };

    if Instant::now() >= deadline {
        return CoreError::deadline_exceeded(
            "overall deadline exceeded before sending keys to core terminal",
        )
        .into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (keys, receipt, socket_path);
        CoreError::new(
            "herdr_core_windows_ipc_unverified",
            "herdr-core terminal.keys is fail-closed on non-Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let expected_target = parse_expected_unix_target(&resolved.info.endpoint_generation);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let mut session =
            match CoreUnixSession::connect(socket_path, expected_target.as_ref(), remaining) {
                Ok(session) => session,
                Err(err) => return err.into_json(method),
            };
        if let Err(err) = session.require_method("terminal.keys") {
            return err.into_json(method);
        }

        let call_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let raw = match session.rpc_call_raw(
            "terminal.keys",
            json!({
                "terminal": resolved.record.address,
                "keys": keys,
            }),
            call_timeout,
        ) {
            Ok(raw) => raw,
            Err(err) => return err.into_json(method),
        };

        let target = format!("core:{}", resolved.record.address);
        let terminal_ref = resolved.record.terminal_ref(&resolved.info);
        let object_generation = resolved
            .record
            .object_generation(&resolved.info.endpoint_identity);
        json!({
            "ok": true,
            "runtime": "core",
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "delivery_state": "delivered",
            "fallback_allowed": false,
            "endpoint_identity": resolved.info.endpoint_identity,
            "endpoint_generation": resolved.info.endpoint_generation,
            "pane_id": resolved.record.address,
            "address": resolved.record.address,
            "target": target,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "core",
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": resolved.info.endpoint_identity,
                "endpoint_generation": resolved.info.endpoint_generation,
                "object_id": resolved.record.address,
                "object_generation": object_generation,
            },
            "keys_sent": keys.len(),
            "turn": raw.get("turn").cloned().unwrap_or(Value::Null),
            "status": raw.get("status").cloned().unwrap_or(Value::Null),
            "creation_receipt_op_id": receipt.op_id,
            "capabilities": capabilities_json(),
        })
    }
}

pub(crate) const CORE_TERMINAL_PUT_MAX_BYTES: usize = 8 * 1024 * 1024;

fn finish_kill_payload(
    store: &mut StateStore,
    resolved: &ResolvedCoreTarget,
    receipt: &CoreCreationReceipt,
    killed: bool,
    already_reclaimed: bool,
    raw: Option<&Value>,
    message: Option<String>,
) -> Value {
    let reclaim = if already_reclaimed {
        Ok(())
    } else {
        mark_creation_receipt_reclaimed(store, receipt)
    };
    let target = format!("core:{}", resolved.record.address);
    let terminal_ref = resolved.record.terminal_ref(&resolved.info);
    let object_generation = resolved
        .record
        .object_generation(&resolved.info.endpoint_identity);
    let state = if raw.is_some() {
        "finished"
    } else {
        resolved.record.state.as_str()
    };
    let reason = raw
        .and_then(|v| v.get("reason"))
        .and_then(Value::as_str)
        .or(resolved.record.reason.as_deref());
    let mut obj = json!({
        "ok": killed, "method": TERMINAL_KILL_METHOD, "runtime": "core", "backend_kind": "core",
        "backend_instance": CORE_BUILTIN_ALIAS,
        "delivery_state": if killed { "delivered" } else { "not_delivered" },
        "fallback_allowed": false, "retryable": false, "killed": killed, "already_finished": !killed,
        "receipt_reclaimed": reclaim.is_ok(),
        "endpoint_identity": resolved.info.endpoint_identity, "endpoint_generation": resolved.info.endpoint_generation,
        "pane_id": resolved.record.address, "address": resolved.record.address,
        "created_ms": resolved.record.created_ms, "target": target, "terminal_ref": terminal_ref,
        "identity": {
            "backend_kind": "core", "backend_instance": CORE_BUILTIN_ALIAS,
            "endpoint_identity": resolved.info.endpoint_identity,
            "endpoint_generation": resolved.info.endpoint_generation,
            "object_id": resolved.record.address, "object_generation": object_generation,
        },
        "state": state, "reason": reason,
        "exit_code": raw.and_then(|v| v.get("exit_code")).and_then(Value::as_i64),
        "signal": raw.and_then(|v| v.get("signal")).and_then(Value::as_i64),
        "finished_ms": raw.and_then(|v| v.get("finished_ms")).and_then(Value::as_u64),
        "creation_receipt_op_id": receipt.op_id, "capabilities": capabilities_json(),
    });
    if let Some(map) = obj.as_object_mut() {
        if !killed {
            map.insert("code".to_owned(), json!("finished"));
        }
        if let Err(err) = reclaim {
            map.insert("receipt_update_error".to_owned(), json!(err));
        }
        if let Some(msg) = message {
            map.insert("message".to_owned(), json!(msg));
        }
    }
    obj
}

/// Handles `herdr_mcp.terminal.kill` / `hm kill --confirm` on a runtime-created
/// Core terminal (B4 durable receipt required; user terminals and unreceipted
/// terminals fail closed with `creation_receipt_missing` before any `terminal.kill`
/// RPC).
pub(crate) fn handle_kill(
    core_config: &CoreEndpointConfig,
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
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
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
    if resolved.endpoint_generation_changed {
        return CoreError::new("stale_generation", "core terminal_ref endpoint_generation is stale after Core restart; re-resolve before killing").into_json(method);
    }

    let (receipt, phase) = match find_creation_receipt_in_phases(
        store,
        &resolved.info.endpoint_identity,
        &resolved.record.address,
        resolved.record.created_ms,
        &["active", "kill_in_flight", "kill_unknown", "reclaimed"],
    ) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return CoreError::new(
                "creation_receipt_missing",
                format!(
                    "refusing kill on '{}': no runtime creation receipt",
                    resolved.record.address
                ),
            )
            .into_json(method);
        }
        Err(err) => {
            return CoreError::new(
                "state_store_unavailable",
                format!("cannot verify runtime creation receipt: {err}"),
            )
            .into_json(method);
        }
    };

    match phase.as_str() {
        "active" => {}
        "reclaimed" => {
            let msg = format!(
                "core terminal '{}' receipt is already reclaimed; no kill sent",
                resolved.record.address
            );
            return finish_kill_payload(store, &resolved, &receipt, false, true, None, Some(msg));
        }
        _ => {
            return CoreError::new(
                "kill_outcome_unknown",
                format!(
                    "core terminal '{}' has uncertain/in-flight kill outcome ({phase})",
                    resolved.record.address
                ),
            )
            .into_json(method);
        }
    }

    if resolved.record.state != "live" {
        if resolved.record.state == "finished" {
            let msg = format!(
                "core terminal '{}' already finished (reason={}) before this kill request; not killed by this request",
                resolved.record.address,
                resolved.record.reason.as_deref().unwrap_or("unknown")
            );
            return finish_kill_payload(store, &resolved, &receipt, false, false, None, Some(msg));
        }
        return CoreError::new(
            "finished",
            format!(
                "core terminal '{}' is '{}' (not live)",
                resolved.record.address, resolved.record.state
            ),
        )
        .into_json(method);
    }
    if Instant::now() >= deadline {
        return CoreError::deadline_exceeded(
            "overall deadline exceeded before killing core terminal",
        )
        .into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (receipt, socket_path);
        CoreError::new(
            "herdr_core_windows_ipc_unverified",
            "herdr-core terminal.kill is fail-closed on non-Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let expected_target = parse_expected_unix_target(&resolved.info.endpoint_generation);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let mut session =
            match CoreUnixSession::connect(socket_path, expected_target.as_ref(), remaining) {
                Ok(session) => session,
                Err(err) => return err.into_json(method),
            };
        if let Err(err) = session.require_method("terminal.kill") {
            return err.into_json(method);
        }

        match set_receipt_phase(store, &receipt, "active", "kill_in_flight") {
            Ok(true) => {}
            Ok(false) => {
                return CoreError::new(
                    "kill_outcome_unknown",
                    format!(
                        "core terminal '{}' receipt changed state before kill dispatch",
                        resolved.record.address
                    ),
                )
                .into_json(method);
            }
            Err(err) => {
                return CoreError::new(
                    "state_store_unavailable",
                    format!("cannot reserve kill on receipt before terminal.kill: {err}"),
                )
                .into_json(method);
            }
        }

        let call_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let raw = match session.rpc_call_raw(
            "terminal.kill",
            json!({ "terminal": resolved.record.address }),
            call_timeout,
        ) {
            Ok(raw) => raw,
            Err(mut err) => {
                if err.delivery_state == "not_delivered" {
                    let _ = set_receipt_phase(store, &receipt, "kill_in_flight", "active");
                } else {
                    let _ = set_receipt_phase(store, &receipt, "kill_in_flight", "kill_unknown");
                    err.retryable = false;
                }
                return err.into_json(method);
            }
        };

        let explicit_state = raw.get("state").and_then(Value::as_str);
        let identity_ok = parse_terminal_record(&raw).is_ok_and(|rec| {
            rec.address == resolved.record.address && rec.created_ms == resolved.record.created_ms
        });
        if !identity_ok || explicit_state != Some("finished") {
            let _ = set_receipt_phase(store, &receipt, "kill_in_flight", "kill_unknown");
            return CoreError {
                code: "kill_unconfirmed".to_owned(),
                message: format!("herdr-core terminal.kill did not confirm finished state ({}, {}, state={explicit_state:?})", resolved.record.address, resolved.record.created_ms),
                retryable: false,
                delivery_state: "unknown",
            }
            .into_json(method);
        }

        let reason = raw.get("reason").and_then(Value::as_str);
        if reason == Some("killed") {
            return finish_kill_payload(store, &resolved, &receipt, true, false, Some(&raw), None);
        }
        if reason.is_some() || raw.get("exit_code").and_then(Value::as_i64).is_some() {
            let msg = format!(
                "core terminal '{}' had already exited naturally (reason={}) instead of being killed by this request",
                resolved.record.address,
                reason.unwrap_or("exited")
            );
            return finish_kill_payload(
                store,
                &resolved,
                &receipt,
                false,
                false,
                Some(&raw),
                Some(msg),
            );
        }

        let _ = set_receipt_phase(store, &receipt, "kill_in_flight", "kill_unknown");
        CoreError {
            code: "kill_unconfirmed".to_owned(),
            message: format!(
                "herdr-core terminal.kill returned state=finished without reason for '{}'",
                resolved.record.address
            ),
            retryable: false,
            delivery_state: "unknown",
        }
        .into_json(method)
    }
}

/// Handles `herdr_mcp.terminal.rm` for a runtime-created Core terminal record.
/// Only a confirmed-terminal object may be removed; a bare native rm ACK is at
/// most `accepted`, and a bounded same-connection reread returning not_found is
/// the evidence that settles `delivered`.
pub(crate) fn handle_rm(
    core_config: &CoreEndpointConfig,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_RM_METHOD;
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
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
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
    if resolved.endpoint_generation_changed {
        return CoreError::new(
            "stale_generation",
            "core terminal_ref endpoint_generation is stale after Core restart; re-resolve before rm",
        )
        .into_json(method);
    }
    let (receipt, phase) = match find_creation_receipt_in_phases(
        store,
        &resolved.info.endpoint_identity,
        &resolved.record.address,
        resolved.record.created_ms,
        &[
            "active",
            "reclaimed",
            "rm_in_flight",
            "rm_unknown",
            "rm_accepted",
            "rm_delivered",
        ],
    ) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return CoreError::new(
                "creation_receipt_missing",
                format!(
                    "refusing rm on '{}': no runtime creation receipt",
                    resolved.record.address
                ),
            )
            .into_json(method);
        }
        Err(err) => {
            return CoreError::new(
                "state_store_unavailable",
                format!("cannot verify runtime creation receipt: {err}"),
            )
            .into_json(method);
        }
    };
    let source_phase = match phase.as_str() {
        "active" | "reclaimed" => phase.clone(),
        "rm_accepted" | "rm_delivered" => {
            return CoreError::new(
                "rm_already_accepted",
                format!(
                    "core terminal '{}' already has an accepted/delivered rm; no rm sent",
                    resolved.record.address
                ),
            )
            .into_json(method);
        }
        _ => {
            return CoreError {
                code: "rm_outcome_unknown".to_owned(),
                message: format!(
                    "core terminal '{}' has uncertain/in-flight rm outcome ({phase})",
                    resolved.record.address
                ),
                retryable: false,
                delivery_state: "unknown",
            }
            .into_json(method);
        }
    };
    if resolved.record.state != "finished" {
        return CoreError::new(
            "terminal_not_finished",
            format!(
                "core terminal '{}' is '{}' (not confirmed finished); refusing rm and never implicitly killing",
                resolved.record.address, resolved.record.state
            ),
        )
        .into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (receipt, source_phase, socket_path);
        CoreError::new(
            "herdr_core_windows_ipc_unverified",
            "herdr-core terminal.rm is fail-closed on non-Unix platforms",
        )
        .into_json(method)
    }
    #[cfg(unix)]
    {
        let expected_target = parse_expected_unix_target(&resolved.info.endpoint_generation);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let mut session =
            match CoreUnixSession::connect(socket_path, expected_target.as_ref(), remaining) {
                Ok(session) => session,
                Err(err) => return err.into_json(method),
            };
        if let Err(err) = session.require_method("terminal.rm") {
            return err.into_json(method);
        }
        if let Err(err) = session.require_method("terminal.get") {
            return err.into_json(method);
        }
        match set_receipt_phase(store, &receipt, &source_phase, "rm_in_flight") {
            Ok(true) => {}
            Ok(false) => {
                return CoreError::new(
                    "rm_outcome_unknown",
                    "receipt changed state before rm dispatch",
                )
                .into_json(method);
            }
            Err(err) => {
                return CoreError::new(
                    "state_store_unavailable",
                    format!("cannot reserve rm on receipt before terminal.rm: {err}"),
                )
                .into_json(method);
            }
        }
        let call_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let raw = match session.rpc_call_raw(
            "terminal.rm",
            json!({ "terminal": resolved.record.address }),
            call_timeout,
        ) {
            Ok(raw) => raw,
            Err(mut err) => {
                if err.delivery_state == "not_delivered" {
                    let _ = set_receipt_phase(store, &receipt, "rm_in_flight", &source_phase);
                } else {
                    let _ = set_receipt_phase(store, &receipt, "rm_in_flight", "rm_unknown");
                    err.retryable = false;
                }
                return err.into_json(method);
            }
        };
        if raw.get("removed").and_then(Value::as_str) != Some(resolved.record.address.as_str()) {
            let _ = set_receipt_phase(store, &receipt, "rm_in_flight", "rm_unknown");
            return CoreError {
                code: "rm_unconfirmed".to_owned(),
                message: format!(
                    "herdr-core terminal.rm did not echo removed='{}'; outcome is unknown",
                    resolved.record.address
                ),
                retryable: false,
                delivery_state: "unknown",
            }
            .into_json(method);
        }

        let verify_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let gone = match session.rpc_call_raw(
            "terminal.get",
            json!({ "terminal": resolved.record.address }),
            verify_timeout,
        ) {
            Err(err) if err.code == "not_found" => true,
            Ok(_) => false,
            Err(_) => false,
        };
        let final_phase = if gone { "rm_delivered" } else { "rm_accepted" };
        let receipt_update_error =
            match set_receipt_phase(store, &receipt, "rm_in_flight", final_phase) {
                Ok(true) => None,
                Ok(false) => Some("receipt phase changed concurrently".to_owned()),
                Err(err) => Some(err),
            };
        let target = format!("core:{}", resolved.record.address);
        let terminal_ref = resolved.record.terminal_ref(&resolved.info);
        let object_generation = resolved
            .record
            .object_generation(&resolved.info.endpoint_identity);
        let mut out = json!({
            "ok": gone,
            "method": method,
            "runtime": "core",
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "delivery_state": if gone { "delivered" } else { "accepted" },
            "fallback_allowed": false,
            "retryable": false,
            "removed": gone,
            "remove_acknowledged": true,
            "verification": {
                "method": "terminal.get",
                "state": if gone { "not_found" } else { "not_confirmed" },
                "bounded_reread": true,
                "same_connection": true,
            },
            "endpoint_identity": resolved.info.endpoint_identity,
            "endpoint_generation": resolved.info.endpoint_generation,
            "pane_id": resolved.record.address,
            "address": resolved.record.address,
            "created_ms": resolved.record.created_ms,
            "target": target,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "core",
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": resolved.info.endpoint_identity,
                "endpoint_generation": resolved.info.endpoint_generation,
                "object_id": resolved.record.address,
                "object_generation": object_generation,
            },
            "creation_receipt_op_id": receipt.op_id,
            "capabilities": capabilities_json(),
        });
        if !gone {
            out["message"] = json!(
                "terminal.rm echoed the removed address, but bounded reread did not confirm deletion; settling accepted rather than delivered"
            );
        }
        if let Some(err) = receipt_update_error {
            out["receipt_update_error"] = json!(err);
        }
        out
    }
}

/// Handles `herdr_mcp.terminal.label` on a runtime-owned Core terminal. The
/// label is herdr-side managed metadata only: it never renames the native
/// Core title and never authorizes any write. Writing the durable metadata
/// projection is the entire effect, so a successful write settles `delivered`.
pub(crate) fn handle_label(
    core_config: &CoreEndpointConfig,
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
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }
    let label = match crate::terminal_metadata::validate_label_arg(object) {
        Ok(label) => label,
        Err(message) => return CoreError::new("invalid_params", message).into_json(method),
    };
    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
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
    if resolved.endpoint_generation_changed {
        return CoreError::new(
            "stale_generation",
            "core terminal_ref endpoint_generation is stale after Core restart; re-resolve before label",
        )
        .into_json(method);
    }
    let receipt = match find_matching_creation_receipt(
        store,
        &resolved.info.endpoint_identity,
        &resolved.record.address,
        resolved.record.created_ms,
    ) {
        Ok(Some(receipt)) => receipt,
        Ok(None) => {
            return CoreError::new(
                "creation_receipt_missing",
                format!(
                    "refusing label on '{}': no active runtime creation receipt",
                    resolved.record.address
                ),
            )
            .into_json(method);
        }
        Err(err) => {
            return CoreError::new(
                "state_store_unavailable",
                format!("cannot verify runtime creation receipt: {err}"),
            )
            .into_json(method);
        }
    };
    let mut projected = resolved.record.to_list_json(&resolved.info);
    if let Some(obj) = projected.as_object_mut() {
        obj.insert(
            "object_generation".to_owned(),
            json!(
                resolved
                    .record
                    .object_generation(&resolved.info.endpoint_identity)
            ),
        );
    }
    let Some(key) = crate::terminal_metadata::TerminalObjectKey::from_terminal_json(&projected)
    else {
        return CoreError::new("internal_error", "core metadata identity is incomplete")
            .into_json(method);
    };
    if let Err(error) = crate::terminal_metadata::write_label(
        store,
        &key,
        label.clone(),
        &receipt.op_id,
        now_epoch_ms_i64(),
    ) {
        return CoreError::new("state_store_unavailable", error).into_json(method);
    }
    projected["ok"] = json!(true);
    projected["method"] = json!(method);
    projected["fallback_allowed"] = json!(false);
    projected["delivery_state"] = json!("delivered");
    projected["label"] = label.map_or(Value::Null, |text| json!(text));
    projected["creation_receipt_op_id"] = json!(receipt.op_id);
    projected
}

#[cfg(any(unix, test))]
fn verify_core_put_receipt(
    raw: &Value,
    expected_len: u64,
) -> Result<(&'static str, Option<&str>, Option<u64>), CoreError> {
    let reported_path = raw
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let reported_bytes = raw.get("bytes").and_then(Value::as_u64);
    if reported_bytes.is_some_and(|n| n != expected_len) {
        return Err(CoreError {
            code: "put_receipt_mismatch".to_owned(),
            message: format!(
                "core terminal.put reported bytes={reported_bytes:?} for {expected_len}-byte payload"
            ),
            retryable: false,
            delivery_state: "unknown",
        });
    }
    let delivery_state = if reported_path.is_some() && reported_bytes == Some(expected_len) {
        "delivered"
    } else {
        "accepted"
    };
    Ok((delivery_state, reported_path, reported_bytes))
}

/// Handles `hm put` on a live local Core terminal after the caller has passed
/// the existing `fs_security` allowed-root path gate.
pub(crate) fn handle_put(
    core_config: &CoreEndpointConfig,
    object: &Map<String, Value>,
    file_name: &str,
    bytes: &[u8],
    source_root: &Path,
    deadline: Instant,
) -> Value {
    let method = "herdr_mcp.terminal.put";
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
    if file_name.is_empty()
        || file_name.len() > 255
        || file_name == "."
        || file_name == ".."
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.chars().any(char::is_control)
    {
        return CoreError::new(
            "invalid_params",
            "put file name must be a non-empty basename without path separators or control characters",
        )
        .into_json(method);
    }
    if bytes.len() > CORE_TERMINAL_PUT_MAX_BYTES {
        return CoreError::new(
            "file_too_large",
            format!(
                "file size {} bytes exceeds Core terminal.put limit of {CORE_TERMINAL_PUT_MAX_BYTES} bytes",
                bytes.len()
            ),
        )
        .into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_terminal_for_write(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };

    if Instant::now() >= deadline {
        return CoreError::deadline_exceeded(
            "overall deadline exceeded before sending file to core terminal",
        )
        .into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (source_root, socket_path, resolved);
        CoreError::new(
            "herdr_core_windows_ipc_unverified",
            "herdr-core terminal.put is fail-closed on non-Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        use base64::Engine as _;

        let expected_target = parse_expected_unix_target(&resolved.info.endpoint_generation);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let mut session =
            match CoreUnixSession::connect(socket_path, expected_target.as_ref(), remaining) {
                Ok(session) => session,
                Err(err) => return err.into_json(method),
            };
        if let Err(err) = session.require_method("terminal.put") {
            return err.into_json(method);
        }

        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let call_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let raw = match session.rpc_call_raw(
            "terminal.put",
            json!({
                "terminal": resolved.record.address,
                "name": file_name,
                "data": encoded,
            }),
            call_timeout,
        ) {
            Ok(raw) => raw,
            Err(err) => return err.into_json(method),
        };

        let (delivery_state, reported_path, reported_bytes) =
            match verify_core_put_receipt(&raw, bytes.len() as u64) {
                Ok(verified) => verified,
                Err(err) => return err.into_json(method),
            };
        let ok = delivery_state == "delivered";
        let target = format!("core:{}", resolved.record.address);
        let terminal_ref = resolved.record.terminal_ref(&resolved.info);
        let object_generation = resolved
            .record
            .object_generation(&resolved.info.endpoint_identity);
        let session_methods: BTreeSet<String> = session.methods.iter().cloned().collect();
        let mut response = json!({
            "ok": ok,
            "method": method,
            "runtime": "core",
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "delivery_state": delivery_state,
            "fallback_allowed": false,
            "endpoint_identity": resolved.info.endpoint_identity,
            "endpoint_generation": resolved.info.endpoint_generation,
            "pane_id": resolved.record.address,
            "address": resolved.record.address,
            "target": target,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "core",
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": resolved.info.endpoint_identity,
                "endpoint_generation": resolved.info.endpoint_generation,
                "object_id": resolved.record.address,
                "object_generation": object_generation,
            },
            "name": file_name,
            "path": reported_path.map_or(Value::Null, |p| json!(p)),
            "bytes": reported_bytes.map_or(Value::Null, |n| json!(n)),
            "source_root": source_root.to_string_lossy(),
            "capabilities": crate::terminal_router::core_endpoint_capabilities_json(true, Some(&session_methods)),
        });
        if delivery_state == "accepted" {
            response["code"] = json!("delivery_accepted");
            response["retryable"] = json!(false);
        }
        response
    }
}

/// Receipt-gated `herdr_mcp.terminal.put` handler routed through `terminal_router`.
/// Verifies an active Core creation receipt before contacting Core's `terminal.put`
/// RPC, enforces `fs_security`/symlink refusal via `terminal_ops`, and never
/// fabricates a `delivered` grade when Core omits or mismatches `bytes`.
pub(crate) fn handle_routed_put(
    core_config: &CoreEndpointConfig,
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
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    let socket_path = match core_config {
        CoreEndpointConfig::Configured(path) => path.as_path(),
        CoreEndpointConfig::Unconfigured(reason) => {
            return CoreError::new("herdr_core_socket_unconfigured", reason).into_json(method);
        }
        CoreEndpointConfig::Disabled => {
            return CoreError::new(
                "endpoint_not_registered",
                "built-in core endpoint is not enabled in this router context",
            )
            .into_json(method);
        }
    };

    let resolved = match resolve_single_terminal_for_write(socket_path, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };
    let receipt = match verify_owned_terminal_receipt(store, &resolved) {
        Ok(receipt) => receipt,
        Err(err) => return err.into_json(method),
    };

    let payload = match crate::terminal_ops::extract_and_validate_put_payload(object) {
        Ok(payload) => payload,
        Err(err) => {
            return CoreError {
                code: err.code.to_owned(),
                message: err.message,
                retryable: false,
                delivery_state: err.delivery_state,
            }
            .into_json(method);
        }
    };

    if Instant::now() >= deadline {
        return CoreError::deadline_exceeded(
            "overall deadline exceeded before sending file to core terminal",
        )
        .into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (socket_path, receipt, payload);
        CoreError::new(
            "herdr_core_windows_ipc_unverified",
            "herdr-core terminal.put is fail-closed on non-Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        use base64::Engine as _;

        let expected_target = parse_expected_unix_target(&resolved.info.endpoint_generation);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let mut session =
            match CoreUnixSession::connect(socket_path, expected_target.as_ref(), remaining) {
                Ok(session) => session,
                Err(err) => return err.into_json(method),
            };
        if let Err(err) = session.require_method("terminal.put") {
            return err.into_json(method);
        }

        let encoded = base64::engine::general_purpose::STANDARD.encode(&payload.bytes);
        let call_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        let raw = match session.rpc_call_raw(
            "terminal.put",
            json!({
                "terminal": resolved.record.address,
                "name": payload.name,
                "data": encoded,
            }),
            call_timeout,
        ) {
            Ok(raw) => raw,
            Err(err) => return err.into_json(method),
        };

        let (delivery_state, reported_path, reported_bytes) =
            match verify_core_put_receipt(&raw, payload.bytes.len() as u64) {
                Ok(verified) => verified,
                Err(err) => return err.into_json(method),
            };
        let ok = delivery_state == "delivered";
        let target = format!("core:{}", resolved.record.address);
        let terminal_ref = resolved.record.terminal_ref(&resolved.info);
        let object_generation = resolved
            .record
            .object_generation(&resolved.info.endpoint_identity);
        let session_methods: BTreeSet<String> = session.methods.iter().cloned().collect();
        let mut response = json!({
            "ok": ok,
            "method": method,
            "runtime": "core",
            "backend_kind": "core",
            "backend_instance": CORE_BUILTIN_ALIAS,
            "delivery_state": delivery_state,
            "fallback_allowed": false,
            "creation_receipt_op_id": receipt.op_id,
            "endpoint_identity": resolved.info.endpoint_identity,
            "endpoint_generation": resolved.info.endpoint_generation,
            "pane_id": resolved.record.address,
            "address": resolved.record.address,
            "target": target,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "core",
                "backend_instance": CORE_BUILTIN_ALIAS,
                "endpoint_identity": resolved.info.endpoint_identity,
                "endpoint_generation": resolved.info.endpoint_generation,
                "object_id": resolved.record.address,
                "object_generation": object_generation,
            },
            "name": payload.name,
            "path": reported_path.map_or(Value::Null, |p| json!(p)),
            "bytes": reported_bytes.map_or(Value::Null, |n| json!(n)),
            "sha256": payload.sha256,
            "source_root": payload.source_root.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "capabilities": crate::terminal_router::core_endpoint_capabilities_json(true, Some(&session_methods)),
        });
        if delivery_state == "accepted" {
            response["code"] = json!("delivery_accepted");
            response["retryable"] = json!(false);
        }
        response
    }
}

// ---------------------------------------------------------------------------
// Receipt-verified Core cleanup gate (used by `prompt.rs::task_reclaim`)
// ---------------------------------------------------------------------------

/// Verifies that a live Core endpoint and terminal match the durable creation
/// receipt (`core_id`, `address`, `created_ms`) BEFORE any cleanup RPC
/// (`terminal.kill`/`terminal.rm`) may run. Labels never authorize or substitute
/// for a creation receipt. Returns the verified listener `target_ref`
/// (`unix:<pid>:<dev>:<ino>:<core_id>`) so the subsequent reclaim call stays
/// pinned to the exact same Core listener.
pub(crate) fn verify_owned_terminal_for_reclaim(
    selection: &RuntimeBackendSelection,
    receipt: &CoreCreationReceipt,
    expected_core_target: Option<&Value>,
) -> Result<String, Value> {
    let method = "herdr_mcp.agent.task.reclaim";
    let fail = |code: &str, message: String| {
        json!({
            "ok": false,
            "code": code,
            "message": message,
            "runtime": "herdr-core",
            "terminal": receipt.address,
            "delivery_state": "not_delivered",
            "fallback_allowed": false,
            "retryable": false,
        })
    };
    if let Err(err) = check_readonly_guard(method) {
        return Err(fail(&err.code, err.message));
    }
    let expected_target = match expected_core_target {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match parse_expected_unix_target(raw) {
            Some(parsed) => Some(parsed),
            None => {
                return Err(fail(
                    "invalid_params",
                    "expected_core_target must be unix:<pid>:<dev>:<ino>:<core_id>".to_owned(),
                ));
            }
        },
        Some(_) => {
            return Err(fail(
                "invalid_params",
                "expected_core_target must be a string".to_owned(),
            ));
        }
    };

    let socket_path = match selection.herdr_core_socket.as_deref() {
        Some(path) => path.to_path_buf(),
        None => match crate::runtime_adapter::EnvOverrides::from_process()
            .and_then(|env| crate::runtime_adapter::resolve_herdr_core_socket_path(None, &env))
        {
            Ok(path) => path,
            Err(reason) => return Err(fail("herdr_core_socket_unconfigured", reason)),
        },
    };

    #[cfg(not(unix))]
    {
        let _ = (expected_target, socket_path);
        Err(fail(
            "herdr_core_windows_ipc_unverified",
            "herdr-core reclaim is fail-closed on non-Unix platforms".to_owned(),
        ))
    }

    #[cfg(unix)]
    {
        let mut session = CoreUnixSession::connect(
            &socket_path,
            expected_target.as_ref(),
            CORE_WRITE_RPC_TIMEOUT,
        )
        .map_err(|err| fail(&err.code, err.message))?;
        session
            .require_method("terminal.get")
            .map_err(|err| fail(&err.code, err.message))?;
        if session.info.endpoint_identity != receipt.core_id {
            return Err(fail(
                "creation_receipt_mismatch",
                format!(
                    "refusing to reclaim '{}': live core_id '{}' does not match creation receipt core_id '{}'",
                    receipt.address, session.info.endpoint_identity, receipt.core_id
                ),
            ));
        }

        let live_raw = session
            .rpc_call_raw(
                "terminal.get",
                json!({ "terminal": receipt.address }),
                CORE_WRITE_RPC_TIMEOUT,
            )
            .map_err(|err| fail(&err.code, err.message))?;
        let live = parse_terminal_record(&live_raw).map_err(|err| {
            fail(
                "terminal_identity_unverified",
                format!(
                    "refusing to reclaim '{}': cannot verify live terminal identity ({})",
                    receipt.address, err.message
                ),
            )
        })?;
        if live.address != receipt.address || live.created_ms != receipt.created_ms {
            return Err(fail(
                "creation_receipt_mismatch",
                format!(
                    "refusing to reclaim '{}': live terminal ({}, created_ms={}) does not match creation receipt ({}, created_ms={})",
                    receipt.address,
                    live.address,
                    live.created_ms,
                    receipt.address,
                    receipt.created_ms
                ),
            ));
        }
        Ok(session.info.endpoint_generation)
    }
}

// ---------------------------------------------------------------------------
// S6a: Native Core `terminal.wait` and `events.subscribe` passthrough
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct CoreNativeWaitResult {
    pub(crate) info: CoreEndpointInfo,
    pub(crate) hello_methods: BTreeSet<String>,
    pub(crate) record: CoreTerminalRecord,
    pub(crate) endpoint_generation_changed: bool,
    pub(crate) previous_endpoint_generation: Option<String>,
    pub(crate) ended: bool,
    pub(crate) reason: String,
    pub(crate) status: Option<String>,
    pub(crate) turn: u64,
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) from: Option<String>,
    pub(crate) children: Vec<Value>,
}

#[derive(Debug, Clone)]
pub(crate) enum CoreNativeWaitOutcome {
    Result(Box<CoreNativeWaitResult>),
    Unsupported,
    Cancelled,
}

#[derive(Debug, Clone)]
pub(crate) struct CoreNativeEventsResult {
    pub(crate) info: CoreEndpointInfo,
    pub(crate) hello_methods: BTreeSet<String>,
    pub(crate) record: CoreTerminalRecord,
    pub(crate) status_detail: Value,
    pub(crate) endpoint_generation_changed: bool,
    pub(crate) previous_endpoint_generation: Option<String>,
    pub(crate) seq: u64,
    pub(crate) native_events: Vec<Value>,
    pub(crate) missed: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum CoreNativeEventsOutcome {
    Subscribed(Box<CoreNativeEventsResult>),
    Unsupported,
}

#[cfg(unix)]
fn sanitize_core_native_event(envelope: &Value) -> Option<Value> {
    let raw_params = envelope.get("params").and_then(Value::as_object)?;
    let mut out = Map::new();
    for key in [
        "seq",
        "kind",
        "terminal",
        "address",
        "status",
        "turn",
        "state",
        "title",
        "labels",
        "exit_code",
        "signal",
        "keep",
        "rows",
        "cols",
    ] {
        if let Some(val) = raw_params.get(key) {
            out.insert(key.to_owned(), val.clone());
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

#[cfg(unix)]
fn parse_wait_status_word(raw: Option<&Value>) -> Option<String> {
    let value = raw?;
    value
        .as_str()
        .or_else(|| value.get("state").and_then(Value::as_str))
        .map(str::to_owned)
}

#[cfg(unix)]
struct ValidatedCoreSelectorParts {
    parsed_ref: Option<ParsedCoreTerminalRef>,
    parsed_target: Option<String>,
    expected_generation: Option<String>,
}

#[cfg(unix)]
fn validate_core_selector_parts(
    object: &Map<String, Value>,
) -> Result<ValidatedCoreSelectorParts, CoreError> {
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

    Ok(ValidatedCoreSelectorParts {
        parsed_ref,
        parsed_target,
        expected_generation,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn native_wait(
    socket_path: &Path,
    object: &Map<String, Value>,
    output: Option<&str>,
    children: Option<&str>,
    wait_deadline: Instant,
    overall_deadline: Instant,
    request_cancellation: Option<&std::sync::atomic::AtomicBool>,
    allow_object: impl Fn(&str) -> bool,
) -> Result<CoreNativeWaitOutcome, CoreError> {
    #[cfg(not(unix))]
    {
        let _ = (
            socket_path,
            object,
            output,
            children,
            wait_deadline,
            overall_deadline,
            request_cancellation,
            allow_object,
        );
        Ok(CoreNativeWaitOutcome::Unsupported)
    }

    #[cfg(unix)]
    {
        use std::sync::atomic::Ordering;

        let ValidatedCoreSelectorParts {
            parsed_ref,
            parsed_target,
            expected_generation,
        } = validate_core_selector_parts(object)?;
        let address = parsed_ref
            .as_ref()
            .map(|r| r.address.as_str())
            .or(parsed_target.as_deref())
            .expect("at least one of terminal_ref or target is present");

        if request_cancellation.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Ok(CoreNativeWaitOutcome::Cancelled);
        }
        let connect_timeout = overall_deadline.saturating_duration_since(Instant::now());
        if connect_timeout.is_zero() {
            return Err(CoreError::deadline_exceeded(
                "overall deadline exceeded before calling Core terminal.wait",
            ));
        }

        let mut session = CoreUnixSession::connect(socket_path, None, connect_timeout)?;
        if !session.methods.contains("terminal.wait") {
            return Ok(CoreNativeWaitOutcome::Unsupported);
        }

        if let Some(reference) = &parsed_ref
            && session.info.endpoint_identity != reference.endpoint_identity
        {
            return Err(CoreError::new(
                "stale_generation",
                "core endpoint_identity (core.id) changed since terminal_ref was issued",
            ));
        }
        if !allow_object(address) {
            return Err(CoreError::new(
                "remote_object_not_allowed",
                format!("remote caller is not allowed to observe core terminal '{address}'"),
            ));
        }

        let get_timeout = overall_deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        if get_timeout.is_zero() {
            return Err(CoreError::deadline_exceeded(
                "overall deadline exceeded before resolving core terminal",
            ));
        }
        let raw_terminal = session
            .rpc_call_raw("terminal.get", json!({ "terminal": address }), get_timeout)
            .map_err(|mut err| {
                if err.code == "not_found" {
                    err.code = "target_not_found".to_owned();
                    err.delivery_state = "not_delivered";
                }
                err
            })?;
        let record = parse_terminal_record(&raw_terminal)?;

        let mut endpoint_generation_changed = false;
        let mut previous_endpoint_generation = None;
        if let Some(reference) = &parsed_ref {
            if record.address != reference.address || record.created_ms != reference.created_ms {
                return Err(CoreError::new(
                    "stale_target",
                    "core terminal object identity changed since terminal_ref was issued",
                ));
            }
            if session.info.endpoint_generation != reference.endpoint_generation {
                endpoint_generation_changed = true;
                previous_endpoint_generation = Some(reference.endpoint_generation.clone());
            }
        }
        if let Some(expected) = expected_generation.as_deref() {
            let object_gen = record.object_generation(&session.info.endpoint_identity);
            if expected != session.info.endpoint_generation && expected != object_gen {
                return Err(CoreError::new(
                    "stale_generation",
                    "expected_generation does not match current core endpoint or object generation",
                ));
            }
        }
        if !allow_object(&record.address) {
            return Err(CoreError::new(
                "remote_object_not_allowed",
                format!(
                    "remote caller is not allowed to observe core terminal '{}'",
                    record.address
                ),
            ));
        }

        let hello_methods: BTreeSet<String> = session.methods.iter().cloned().collect();
        let effective_deadline = wait_deadline.min(overall_deadline);

        loop {
            if request_cancellation.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Ok(CoreNativeWaitOutcome::Cancelled);
            }
            let remaining = effective_deadline.saturating_duration_since(Instant::now());
            let sliced_for_cancel =
                request_cancellation.is_some() && remaining > CORE_WAIT_CANCEL_SLICE;
            let rpc_wait = if sliced_for_cancel {
                CORE_WAIT_CANCEL_SLICE
            } else {
                remaining
            };
            let socket_timeout = rpc_wait.saturating_add(CORE_WAIT_SOCKET_HEADROOM);

            let mut wait_params = json!({
                "terminal": record.address,
                "timeout": rpc_wait.as_secs_f64(),
            });
            if let Some(out) = output {
                wait_params["output"] = json!(out);
            }
            if let Some(ch) = children {
                wait_params["children"] = json!(ch);
            }

            let raw_wait = session
                .rpc_call_raw("terminal.wait", wait_params, socket_timeout)
                .map_err(|mut err| {
                    if err.code == "not_found" {
                        err.code = "target_not_found".to_owned();
                        err.delivery_state = "not_delivered";
                    }
                    err
                })?;

            let ended = raw_wait
                .get("ended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = raw_wait
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("timeout")
                .to_owned();
            let status = parse_wait_status_word(raw_wait.get("status"));
            let turn = raw_wait
                .get("turn")
                .and_then(Value::as_u64)
                .unwrap_or(record.turn.unwrap_or(0));
            let exit_code = raw_wait
                .get("exit_code")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());
            let signal = raw_wait
                .get("signal")
                .and_then(Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());
            let from = raw_wait
                .get("from")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let wait_children = raw_wait
                .get("children")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            if request_cancellation.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Ok(CoreNativeWaitOutcome::Cancelled);
            }

            if ended
                || reason != "timeout"
                || !sliced_for_cancel
                || Instant::now() >= effective_deadline
            {
                return Ok(CoreNativeWaitOutcome::Result(Box::new(
                    CoreNativeWaitResult {
                        info: session.info,
                        hello_methods,
                        record,
                        endpoint_generation_changed,
                        previous_endpoint_generation,
                        ended,
                        reason,
                        status,
                        turn,
                        exit_code,
                        signal,
                        from,
                        children: wait_children,
                    },
                )));
            }
        }
    }
}

pub(crate) fn subscribe_events_snapshot(
    socket_path: &Path,
    object: &Map<String, Value>,
    limit: usize,
    deadline: Instant,
    allow_object: impl Fn(&str) -> bool,
) -> Result<CoreNativeEventsOutcome, CoreError> {
    #[cfg(not(unix))]
    {
        let _ = (socket_path, object, limit, deadline, allow_object);
        Ok(CoreNativeEventsOutcome::Unsupported)
    }

    #[cfg(unix)]
    {
        let ValidatedCoreSelectorParts {
            parsed_ref,
            parsed_target,
            expected_generation,
        } = validate_core_selector_parts(object)?;
        let address = parsed_ref
            .as_ref()
            .map(|r| r.address.as_str())
            .or(parsed_target.as_deref())
            .expect("at least one of terminal_ref or target is present");

        let connect_timeout = deadline.saturating_duration_since(Instant::now());
        if connect_timeout.is_zero() {
            return Err(CoreError::deadline_exceeded(
                "overall deadline exceeded before calling Core events.subscribe",
            ));
        }

        let mut session = CoreUnixSession::connect(socket_path, None, connect_timeout)?;
        if !session.methods.contains("events.subscribe") {
            return Ok(CoreNativeEventsOutcome::Unsupported);
        }

        if let Some(reference) = &parsed_ref
            && session.info.endpoint_identity != reference.endpoint_identity
        {
            return Err(CoreError::new(
                "stale_generation",
                "core endpoint_identity (core.id) changed since terminal_ref was issued",
            ));
        }
        if !allow_object(address) {
            return Err(CoreError::new(
                "remote_object_not_allowed",
                format!("remote caller is not allowed to observe core terminal '{address}'"),
            ));
        }

        let call_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CORE_WRITE_RPC_TIMEOUT);
        if call_timeout.is_zero() {
            return Err(CoreError::deadline_exceeded(
                "overall deadline exceeded before subscribing to Core events",
            ));
        }

        let (sub_result, native_events, missed) = session.subscribe_events_and_drain(
            json!({ "terminal": address }),
            call_timeout,
            CORE_EVENTS_DRAIN_WINDOW,
            limit,
        )?;
        let seq = sub_result.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let terminals = sub_result
            .get("terminals")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                CoreError::new(
                    "parse_error",
                    "herdr-core events.subscribe missing 'terminals' array",
                )
            })?;
        let raw_terminal = terminals
            .iter()
            .find(|t| t.get("address").and_then(Value::as_str) == Some(address))
            .or_else(|| (terminals.len() == 1).then(|| &terminals[0]))
            .ok_or_else(|| {
                CoreError::new(
                    "target_not_found",
                    format!("core terminal '{address}' not found in events.subscribe snapshot"),
                )
            })?;
        let record = parse_terminal_record(raw_terminal)?;
        let status_detail = raw_terminal.get("status").cloned().unwrap_or(Value::Null);

        let mut endpoint_generation_changed = false;
        let mut previous_endpoint_generation = None;
        if let Some(reference) = &parsed_ref {
            if record.address != reference.address || record.created_ms != reference.created_ms {
                return Err(CoreError::new(
                    "stale_target",
                    "core terminal object identity changed since terminal_ref was issued",
                ));
            }
            if session.info.endpoint_generation != reference.endpoint_generation {
                endpoint_generation_changed = true;
                previous_endpoint_generation = Some(reference.endpoint_generation.clone());
            }
        }
        if let Some(expected) = expected_generation.as_deref() {
            let object_gen = record.object_generation(&session.info.endpoint_identity);
            if expected != session.info.endpoint_generation && expected != object_gen {
                return Err(CoreError::new(
                    "stale_generation",
                    "expected_generation does not match current core endpoint or object generation",
                ));
            }
        }
        if !allow_object(&record.address) {
            return Err(CoreError::new(
                "remote_object_not_allowed",
                format!(
                    "remote caller is not allowed to observe core terminal '{}'",
                    record.address
                ),
            ));
        }

        let hello_methods: BTreeSet<String> = session.methods.iter().cloned().collect();
        Ok(CoreNativeEventsOutcome::Subscribed(Box::new(
            CoreNativeEventsResult {
                info: session.info,
                hello_methods,
                record,
                status_detail,
                endpoint_generation_changed,
                previous_endpoint_generation,
                seq,
                native_events,
                missed,
            },
        )))
    }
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

    #[test]
    fn validates_keys_and_separate_submit_interrupt_authorization() {
        let normal = json!({"keys": ["a", "b", "esc", "up", "alt+x"]});
        let obj = normal.as_object().unwrap();
        assert_eq!(
            validate_keys_arg(obj, false, false).unwrap(),
            vec!["a", "b", "esc", "up", "alt+x"]
        );

        let submit = json!({"keys": ["a", "enter"]});
        let submit_err = validate_keys_arg(submit.as_object().unwrap(), false, false).unwrap_err();
        assert_eq!(submit_err.code, "submit_key_authorization_required");
        assert!(validate_keys_arg(submit.as_object().unwrap(), true, false).is_ok());

        let ctrl_m = json!({"keys": ["ctrl+m"]});
        assert_eq!(
            validate_keys_arg(ctrl_m.as_object().unwrap(), false, false)
                .unwrap_err()
                .code,
            "submit_key_authorization_required"
        );

        let interrupt = json!({"keys": ["ctrl+c"]});
        let int_err = validate_keys_arg(interrupt.as_object().unwrap(), false, false).unwrap_err();
        assert_eq!(int_err.code, "interrupt_key_authorization_required");
        assert!(validate_keys_arg(interrupt.as_object().unwrap(), false, true).is_ok());

        let bad = json!({"keys": ["ctrl+ctrl+c"]});
        assert_eq!(
            validate_keys_arg(bad.as_object().unwrap(), true, true)
                .unwrap_err()
                .code,
            "invalid_params"
        );
    }

    #[test]
    fn creation_receipt_and_spawn_gap_roundtrip_and_c1_projection() {
        let mut store = StateStore::open(":memory:").unwrap();
        let gap = CoreSpawnGapRecord {
            schema_version: 1,
            op_id: "op_gap_1".to_owned(),
            core_id: Some("core_a".to_owned()),
            cwd: "/tmp/proj-a".to_owned(),
            since_ms: 1_700_000_000_000,
        };
        reserve_run_gap(&mut store, &gap).unwrap();
        let (owned, gaps) = list_runtime_core_ownership(&store).unwrap();
        assert!(owned.is_empty());
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].cwd, PathBuf::from("/tmp/proj-a"));
        assert_eq!(gaps[0].since_ms, 1_700_000_000_000);

        let receipt = CoreCreationReceipt {
            schema_version: 1,
            op_id: "op_gap_1".to_owned(),
            source: "terminal_run".to_owned(),
            task_id: None,
            core_id: "core_a".to_owned(),
            address: "t7".to_owned(),
            created_ms: 1_700_000_000_050,
            cwd: "/tmp/proj-a".to_owned(),
            recorded_at_ms: 1_700_000_000_060,
        };
        commit_run_receipt_atomic(&mut store, &receipt, &gap).unwrap();

        assert_eq!(
            find_matching_creation_receipt(&store, "core_a", "t7", 1_700_000_000_050)
                .unwrap()
                .as_ref()
                .map(|r| r.op_id.as_str()),
            Some("op_gap_1")
        );
        // Mismatched core_id or created_ms never matches.
        assert!(
            find_matching_creation_receipt(&store, "core_b", "t7", 1_700_000_000_050)
                .unwrap()
                .is_none()
        );
        assert!(
            find_matching_creation_receipt(&store, "core_a", "t7", 1_700_000_000_051)
                .unwrap()
                .is_none()
        );
        let (owned, gaps) = list_runtime_core_ownership(&store).unwrap();
        assert!(owned.contains("t7"));
        assert!(gaps.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn core_session_hello_identity_comes_from_the_single_adapter_parser() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let base = if Path::new("/private/tmp").is_dir() {
            PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!("hm-b4b-hello-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let sock_path = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        // A hello that carries BOTH a legacy top-level `core_id` and the
        // adapter's `/core/id`, deliberately different: only one identity may
        // win, and it is the adapter's.
        let srv = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let req: Value = serde_json::from_str(line.trim()).unwrap();
            let reply = json!({
                "jsonrpc": "2.0",
                "id": req["id"].clone(),
                "result": {
                    "generation": HERDR_CORE_PROTOCOL_GENERATION,
                    "version": "0.1.23",
                    "core_id": "core_legacy_top_level",
                    "core": {"id": "core_adapter_identity", "name": "mock-core"},
                    "methods": ["terminal.run", "terminal.keys", "terminal.send"],
                }
            });
            writeln!(stream, "{reply}").unwrap();
            stream.flush().unwrap();
        });

        let session = CoreUnixSession::connect(&sock_path, None, Duration::from_secs(5)).unwrap();
        srv.join().unwrap();

        assert_eq!(session.info.endpoint_identity, "core_adapter_identity");
        assert!(
            session
                .info
                .endpoint_generation
                .ends_with(":core_adapter_identity")
        );
        assert_eq!(session.info.core_name.as_deref(), Some("mock-core"));
        assert!(session.methods.contains("terminal.send"));
    }

    #[cfg(unix)]
    #[test]
    fn core_dispatch_agent_fails_closed_with_agent_identity_unverifiable_and_zero_writes() {
        use crate::hm::tests::fake_core::{FakeCoreServer, FakeCoreState, temp_socket_dir};

        struct EnvFixtureGuard {
            root: PathBuf,
            prev_state: Option<std::ffi::OsString>,
            prev_roots: Option<std::ffi::OsString>,
        }
        impl Drop for EnvFixtureGuard {
            fn drop(&mut self) {
                match &self.prev_state {
                    Some(v) => unsafe { std::env::set_var("HERDR_MCP_STATE_DIR", v) },
                    None => unsafe { std::env::remove_var("HERDR_MCP_STATE_DIR") },
                }
                match &self.prev_roots {
                    Some(v) => unsafe { std::env::set_var("HERDR_MCP_WRITE_ROOTS", v) },
                    None => unsafe { std::env::remove_var("HERDR_MCP_WRITE_ROOTS") },
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        assert_eq!(capabilities_json()["dispatch_agent"], json!("unsupported"));

        let _env_guard = crate::test_env::lock();
        let root = temp_socket_dir("coredagfail");
        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        let prev_state = std::env::var_os("HERDR_MCP_STATE_DIR");
        let prev_roots = std::env::var_os("HERDR_MCP_WRITE_ROOTS");
        unsafe {
            std::env::set_var("HERDR_MCP_STATE_DIR", &state_dir);
            std::env::set_var("HERDR_MCP_WRITE_ROOTS", &root);
        }
        let _fixture_guard = EnvFixtureGuard {
            root: root.clone(),
            prev_state,
            prev_roots,
        };

        let fake = FakeCoreServer::start(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods: vec![
                    "server.status".to_owned(),
                    "terminal.list".to_owned(),
                    "terminal.get".to_owned(),
                    "terminal.run".to_owned(),
                    "terminal.send".to_owned(),
                ],
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
        );

        let core_config = CoreEndpointConfig::Configured(core_sock.clone());
        let mut store = StateStore::open(":memory:").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);

        let run_req = json!({
            "backend_instance": "core",
            "agent_kind": "claude",
            "argv": ["/bin/cat"],
            "cwd": work_dir.to_string_lossy(),
        });
        let created = handle_run(
            &core_config,
            &mut store,
            run_req.as_object().unwrap(),
            deadline,
        );
        assert_eq!(created["ok"], json!(true), "handle_run failed: {created}");
        let core_ref = created["terminal_ref"].as_str().unwrap().to_owned();
        let addr = created["address"].as_str().unwrap().to_owned();

        let assert_refused = |resp: Value, label: &str| {
            assert_eq!(resp["ok"], json!(false), "{label}: {resp}");
            assert_eq!(
                resp["code"],
                json!("agent_identity_unverifiable"),
                "{label}: {resp}"
            );
            assert_eq!(
                resp["delivery_state"],
                json!("not_delivered"),
                "{label}: {resp}"
            );
            assert_eq!(resp["fallback_allowed"], json!(false), "{label}: {resp}");
            assert_eq!(fake.send_rpc_count(), 0, "{label}: zero writes required");
            assert!(
                fake.write.lock().unwrap().recorded_sends.is_empty(),
                "{label}: recorded_sends must remain empty"
            );
        };

        // 1. Unknown live agent identity (`/bin/cat`, status.state=idle, foreground.name="cat").
        {
            let mut st = fake.state.lock().unwrap();
            let term = st
                .terminals
                .iter_mut()
                .find(|t| t["address"] == json!(addr))
                .unwrap();
            term["foreground"] = json!({
                "pid": std::process::id(),
                "name": "cat",
                "cwd": work_dir.to_string_lossy(),
            });
            term["status"] = json!({"state": "idle"});
        }
        let req = json!({"terminal_ref": core_ref, "prompt": "NEVER_UNKNOWN"});
        assert_refused(
            handle_dispatch_agent(&core_config, &mut store, req.as_object().unwrap(), deadline),
            "unknown live identity",
        );

        // 2. Mismatched OSC 7501 status.app="codex" and template="codex".
        {
            let mut st = fake.state.lock().unwrap();
            let term = st
                .terminals
                .iter_mut()
                .find(|t| t["address"] == json!(addr))
                .unwrap();
            term["template"] = json!("codex");
            term["status"] = json!({"state": "idle", "app": "codex"});
        }
        let req = json!({"terminal_ref": core_ref, "prompt": "NEVER_MISMATCH"});
        assert_refused(
            handle_dispatch_agent(&core_config, &mut store, req.as_object().unwrap(), deadline),
            "mismatched status.app and template",
        );

        // 3. Child-claimed matching status.app="claude", template="claude", foreground.name="claude".
        {
            let mut st = fake.state.lock().unwrap();
            let term = st
                .terminals
                .iter_mut()
                .find(|t| t["address"] == json!(addr))
                .unwrap();
            term["template"] = json!("claude");
            term["foreground"]["name"] = json!("claude");
            term["status"] = json!({"state": "idle", "app": "claude"});
        }
        let req = json!({"terminal_ref": core_ref, "prompt": "NEVER_SELF_CLAIMED"});
        assert_refused(
            handle_dispatch_agent(&core_config, &mut store, req.as_object().unwrap(), deadline),
            "self-claimed status.app/template/foreground",
        );

        // 4. Waiting approval and blocked/permission states also refuse with zero writes.
        for status_val in [
            json!({"state": "waiting_approval"}),
            json!({"state": "blocked", "kind": "permission"}),
        ] {
            {
                let mut st = fake.state.lock().unwrap();
                let term = st
                    .terminals
                    .iter_mut()
                    .find(|t| t["address"] == json!(addr))
                    .unwrap();
                term["status"] = status_val.clone();
            }
            let req = json!({"terminal_ref": core_ref, "prompt": "NEVER_BLOCKED"});
            assert_refused(
                handle_dispatch_agent(&core_config, &mut store, req.as_object().unwrap(), deadline),
                &format!("human boundary {status_val}"),
            );
        }

        // 5. HERDR_MCP_READONLY=1 refuses with readonly_mode (still zero sends),
        // while cross-machine still refuses first with cross_machine_unsupported.
        {
            let _ro = crate::test_env::readonly(true);
            let req = json!({"terminal_ref": core_ref, "prompt": "NEVER_READONLY"});
            let ro_resp =
                handle_dispatch_agent(&core_config, &mut store, req.as_object().unwrap(), deadline);
            assert_eq!(ro_resp["ok"], json!(false), "{ro_resp}");
            assert_eq!(ro_resp["code"], json!("readonly_mode"), "{ro_resp}");
            assert_eq!(
                ro_resp["delivery_state"],
                json!("not_delivered"),
                "{ro_resp}"
            );
            assert_eq!(ro_resp["fallback_allowed"], json!(false), "{ro_resp}");
            assert_eq!(fake.send_rpc_count(), 0);
            assert!(fake.write.lock().unwrap().recorded_sends.is_empty());

            let xm_req =
                json!({"machine": "other-host", "terminal_ref": core_ref, "prompt": "NEVER_XM"});
            let xm_resp = handle_dispatch_agent(
                &core_config,
                &mut store,
                xm_req.as_object().unwrap(),
                deadline,
            );
            assert_eq!(xm_resp["ok"], json!(false), "{xm_resp}");
            assert_eq!(
                xm_resp["code"],
                json!("cross_machine_unsupported"),
                "{xm_resp}"
            );
            assert_eq!(fake.send_rpc_count(), 0);
        }

        drop(fake);
    }

    /// Deterministic fixture for the `terminal.run` template-mode guard: a
    /// private state/write-root tree, one `StateStore`, and one fake herdr-core
    /// that can advertise `templates.list`, answer it, or fail it.
    #[cfg(unix)]
    fn with_core_run_fixture<F>(
        tag: &str,
        methods: Vec<String>,
        templates: Vec<Value>,
        templates_error: Option<String>,
        body: F,
    ) where
        F: FnOnce(
            &CoreEndpointConfig,
            &mut StateStore,
            &crate::hm::tests::fake_core::FakeCoreServer,
            &Path,
        ),
    {
        use crate::hm::tests::fake_core::{
            FakeCoreServer, FakeCoreState, FakeCoreWriteExt, temp_socket_dir,
        };

        struct EnvFixtureGuard {
            root: PathBuf,
            prev_state: Option<std::ffi::OsString>,
            prev_roots: Option<std::ffi::OsString>,
        }
        impl Drop for EnvFixtureGuard {
            fn drop(&mut self) {
                match &self.prev_state {
                    Some(v) => unsafe { std::env::set_var("HERDR_MCP_STATE_DIR", v) },
                    None => unsafe { std::env::remove_var("HERDR_MCP_STATE_DIR") },
                }
                match &self.prev_roots {
                    Some(v) => unsafe { std::env::set_var("HERDR_MCP_WRITE_ROOTS", v) },
                    None => unsafe { std::env::remove_var("HERDR_MCP_WRITE_ROOTS") },
                }
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        let root = temp_socket_dir(tag);
        let core_sock = root.join("core.sock");
        let _sock_guard = crate::test_env::TempUnixSocketGuard::file(&core_sock);
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        let prev_state = std::env::var_os("HERDR_MCP_STATE_DIR");
        let prev_roots = std::env::var_os("HERDR_MCP_WRITE_ROOTS");
        unsafe {
            std::env::set_var("HERDR_MCP_STATE_DIR", &state_dir);
            std::env::set_var("HERDR_MCP_WRITE_ROOTS", &root);
        }
        let _fixture_guard = EnvFixtureGuard {
            root: root.clone(),
            prev_state,
            prev_roots,
        };

        let fake = FakeCoreServer::start_with_write(
            &core_sock,
            FakeCoreState {
                core_id: "0123456789abcdef0123456789abcdef".to_owned(),
                methods,
                terminals: vec![],
                hidden_finished: 0,
                screen_by_addr: vec![],
            },
            FakeCoreWriteExt {
                templates,
                templates_error,
                ..FakeCoreWriteExt::default()
            },
        );

        let core_config = CoreEndpointConfig::Configured(core_sock.clone());
        let mut store = StateStore::open(":memory:").unwrap();
        body(&core_config, &mut store, &fake, &work_dir);
        drop(fake);
    }

    #[cfg(unix)]
    #[test]
    fn user_template_argv_given_core_template_name_when_terminal_run_then_refused_without_spawning()
    {
        let _env_guard = crate::test_env::lock();
        with_core_run_fixture(
            "coretplrefuse",
            vec![
                "terminal.list".to_owned(),
                CORE_TEMPLATES_LIST_METHOD.to_owned(),
                "terminal.run".to_owned(),
            ],
            vec![json!({"name": "reviewer"})],
            None,
            |core_config, store, fake, work_dir| {
                let req = json!({
                    "backend_instance": "core",
                    "argv": ["reviewer", "please review the diff"],
                    "cwd": work_dir.to_string_lossy(),
                });
                let resp = handle_run(
                    core_config,
                    store,
                    req.as_object().unwrap(),
                    Instant::now() + Duration::from_secs(15),
                );
                assert_eq!(resp["ok"], json!(false), "{resp}");
                assert_eq!(
                    resp["code"],
                    json!("core_template_argv_unsupported"),
                    "{resp}"
                );
                assert_eq!(resp["delivery_state"], json!("not_delivered"), "{resp}");
                assert_eq!(resp["retryable"], json!(false), "{resp}");
                assert_eq!(resp["fallback_allowed"], json!(false), "{resp}");
                assert!(
                    resp["message"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("agent dispatch --spawn-kind core:reviewer"),
                    "refusal must name the actual template and its supported path: {resp}"
                );
                assert!(
                    resp["message"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("absolute path"),
                    "refusal must tell same-named program users to pass an absolute path: {resp}"
                );
                assert_eq!(
                    fake.run_rpc_count(),
                    0,
                    "template argv must never reach terminal.run"
                );
                let (_, gaps) = list_runtime_core_ownership(store).unwrap();
                assert!(
                    gaps.is_empty(),
                    "a refusal must not reserve a spawn gap: {gaps:?}"
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn user_program_argv_given_core_advertising_templates_when_terminal_run_then_spawns() {
        let _env_guard = crate::test_env::lock();
        with_core_run_fixture(
            "coretplprogram",
            vec![
                "terminal.list".to_owned(),
                CORE_TEMPLATES_LIST_METHOD.to_owned(),
                "terminal.run".to_owned(),
            ],
            vec![json!({"name": "reviewer"})],
            None,
            |core_config, store, fake, work_dir| {
                let req = json!({
                    "backend_instance": "core",
                    "argv": ["/bin/cat"],
                    "cwd": work_dir.to_string_lossy(),
                });
                let resp = handle_run(
                    core_config,
                    store,
                    req.as_object().unwrap(),
                    Instant::now() + Duration::from_secs(15),
                );
                assert_eq!(resp["ok"], json!(true), "{resp}");
                assert_eq!(resp["delivery_state"], json!("delivered"), "{resp}");
                assert_eq!(resp["receipt_recorded"], json!(true), "{resp}");
                assert_eq!(
                    fake.run_rpc_count(),
                    1,
                    "ordinary program argv keeps the terminal.run path"
                );
                let (_, gaps) = list_runtime_core_ownership(store).unwrap();
                assert!(
                    gaps.is_empty(),
                    "a delivered run clears its spawn gap: {gaps:?}"
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn user_run_given_templates_list_failure_when_terminal_run_then_still_spawns() {
        let _env_guard = crate::test_env::lock();
        with_core_run_fixture(
            "coretplprobe",
            vec![
                "terminal.list".to_owned(),
                CORE_TEMPLATES_LIST_METHOD.to_owned(),
                "terminal.run".to_owned(),
            ],
            vec![json!({"name": "reviewer"})],
            Some("templates directory is unreadable".to_owned()),
            |core_config, store, fake, work_dir| {
                let req = json!({
                    "backend_instance": "core",
                    "argv": ["/bin/cat"],
                    "cwd": work_dir.to_string_lossy(),
                });
                let resp = handle_run(
                    core_config,
                    store,
                    req.as_object().unwrap(),
                    Instant::now() + Duration::from_secs(15),
                );
                // A read-only probe failure must never add a refusal to the main
                // path: the run proceeds exactly as before the template guard.
                assert_eq!(resp["ok"], json!(true), "{resp}");
                assert_eq!(resp["delivery_state"], json!("delivered"), "{resp}");
                assert_eq!(resp["receipt_recorded"], json!(true), "{resp}");
                assert_eq!(
                    fake.run_rpc_count(),
                    1,
                    "a failed template probe must still reach terminal.run"
                );
                let (_, gaps) = list_runtime_core_ownership(store).unwrap();
                assert!(
                    gaps.is_empty(),
                    "a delivered run clears its spawn gap: {gaps:?}"
                );
            },
        );
    }

    /// A probe that stalls half-way through its own reply line leaves bytes that
    /// can never be re-synchronized. Sharing that connection would make
    /// `terminal.run` read the fragment first and settle as `parse_error` plus
    /// `delivery_state:"unknown"` — the unclaimable orphan this guard exists to
    /// prevent. The run must therefore go out over a freshly admitted session.
    #[cfg(unix)]
    #[test]
    fn user_run_given_templates_list_reply_stalled_past_probe_deadline_when_terminal_run_then_spawns_on_fresh_session()
     {
        let _env_guard = crate::test_env::lock();
        with_core_run_fixture(
            "coretplstall",
            vec![
                "terminal.list".to_owned(),
                CORE_TEMPLATES_LIST_METHOD.to_owned(),
                "terminal.run".to_owned(),
            ],
            vec![json!({"name": "reviewer"})],
            None,
            |core_config, store, fake, work_dir| {
                // The fixture writes the first fragment of its `templates.list`
                // reply and holds the rest until a later request arrives on the
                // same connection, so the probe's bounded read deadline expires
                // half-way through the reply.
                fake.write.lock().unwrap().templates_hold_partial = true;
                let req = json!({
                    "backend_instance": "core",
                    "argv": ["/bin/cat"],
                    "cwd": work_dir.to_string_lossy(),
                });
                let resp = handle_run(
                    core_config,
                    store,
                    req.as_object().unwrap(),
                    Instant::now() + Duration::from_millis(4_000),
                );
                assert_eq!(resp["ok"], json!(true), "{resp}");
                assert_ne!(resp["code"], json!("parse_error"), "{resp}");
                assert_eq!(resp["delivery_state"], json!("delivered"), "{resp}");
                assert_eq!(resp["receipt_recorded"], json!(true), "{resp}");
                assert_eq!(
                    fake.run_rpc_count(),
                    1,
                    "the run still reaches terminal.run exactly once"
                );
                let (_, gaps) = list_runtime_core_ownership(store).unwrap();
                assert!(
                    gaps.is_empty(),
                    "a delivered run must not leave a pending spawn gap: {gaps:?}"
                );
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn core_run_cleans_managed_shell_dir_on_early_failure_and_prepares_agent_binding_before_rpc() {
        let _env_guard = crate::test_env::lock();
        with_core_run_fixture(
            "coreruncleanup",
            vec!["terminal.list".to_owned(), "terminal.run".to_owned()],
            vec![],
            None,
            |core_config, store, fake, work_dir| {
                let state_dir = std::env::var_os("HERDR_MCP_STATE_DIR").unwrap();
                let managed_root = PathBuf::from(state_dir).join("managed-shells");

                // 1. Invalid terminal name after managed_shell preparation
                let bad_name = json!({
                    "backend_instance": "core",
                    "managed_shell": true,
                    "cwd": work_dir.to_string_lossy(),
                    "name": "INVALID NAME!",
                });
                let resp = handle_run(
                    core_config,
                    store,
                    bad_name.as_object().unwrap(),
                    Instant::now() + Duration::from_secs(5),
                );
                assert_eq!(resp["ok"], json!(false), "{resp}");
                assert_eq!(resp["code"], json!("invalid_params"), "{resp}");
                let leftover: Vec<_> = std::fs::read_dir(&managed_root)
                    .map(|it| it.filter_map(Result::ok).collect())
                    .unwrap_or_default();
                assert!(
                    leftover.is_empty(),
                    "managed-shell temp dirs must be cleaned on early failure: {leftover:?}"
                );

                // 2. Unreachable socket after managed_shell preparation
                let missing_sock = CoreEndpointConfig::Configured(work_dir.join("missing.sock"));
                let unreach = json!({
                    "backend_instance": "core",
                    "managed_shell": true,
                    "cwd": work_dir.to_string_lossy(),
                });
                let resp2 = handle_run(
                    &missing_sock,
                    store,
                    unreach.as_object().unwrap(),
                    Instant::now() + Duration::from_secs(5),
                );
                assert_eq!(resp2["ok"], json!(false), "{resp2}");
                let leftover2: Vec<_> = std::fs::read_dir(&managed_root)
                    .map(|it| it.filter_map(Result::ok).collect())
                    .unwrap_or_default();
                assert!(
                    leftover2.is_empty(),
                    "managed-shell temp dirs must be cleaned on unreachable socket: {leftover2:?}"
                );
                assert_eq!(fake.run_rpc_count(), 0);
            },
        );
    }

    #[cfg(unix)]
    #[test]
    fn core_handle_put_verifies_receipt_bytes_and_path() {
        let _env_guard = crate::test_env::lock();
        with_core_run_fixture(
            "coreputreceipt",
            vec![
                "terminal.list".to_owned(),
                "terminal.get".to_owned(),
                "terminal.put".to_owned(),
            ],
            vec![],
            None,
            |core_config, _store, fake, work_dir| {
                fake.state.lock().unwrap().terminals = vec![json!({
                    "address": "t1",
                    "created_ms": 1_796_354_951_470u64,
                    "title": "shell",
                    "state": "live",
                    "cwd": work_dir.to_string_lossy(),
                })];

                let params = json!({
                    "backend_instance": "core",
                    "target": "core:t1",
                });
                let obj = params.as_object().unwrap();

                // 1. Mismatched bytes -> put_receipt_mismatch + delivery_state=unknown
                fake.write.lock().unwrap().put_wrong_bytes = Some(999);
                let mismatch = handle_put(
                    core_config,
                    obj,
                    "a.txt",
                    b"hello",
                    work_dir,
                    Instant::now() + Duration::from_secs(5),
                );
                assert_eq!(mismatch["ok"], json!(false), "{mismatch}");
                assert_eq!(
                    mismatch["code"],
                    json!("put_receipt_mismatch"),
                    "{mismatch}"
                );
                assert_eq!(mismatch["delivery_state"], json!("unknown"), "{mismatch}");
                assert_eq!(mismatch["retryable"], json!(false), "{mismatch}");

                // 2. Omitted bytes -> ok=false, code=delivery_accepted, delivery_state=accepted
                {
                    let mut w = fake.write.lock().unwrap();
                    w.put_wrong_bytes = None;
                    w.put_omit_bytes = true;
                }
                let accepted = handle_put(
                    core_config,
                    obj,
                    "b.txt",
                    b"hello",
                    work_dir,
                    Instant::now() + Duration::from_secs(5),
                );
                assert_eq!(accepted["ok"], json!(false), "{accepted}");
                assert_eq!(accepted["code"], json!("delivery_accepted"), "{accepted}");
                assert_eq!(accepted["delivery_state"], json!("accepted"), "{accepted}");
                assert_eq!(accepted["retryable"], json!(false), "{accepted}");
                assert!(accepted["bytes"].is_null(), "{accepted}");

                // 3. Matching bytes and non-empty path -> delivered
                fake.write.lock().unwrap().put_omit_bytes = false;
                let delivered = handle_put(
                    core_config,
                    obj,
                    "c.txt",
                    b"hello",
                    work_dir,
                    Instant::now() + Duration::from_secs(5),
                );
                assert_eq!(delivered["ok"], json!(true), "{delivered}");
                assert_eq!(
                    delivered["delivery_state"],
                    json!("delivered"),
                    "{delivered}"
                );
                assert_eq!(delivered["bytes"], json!(5), "{delivered}");
            },
        );
    }
}
