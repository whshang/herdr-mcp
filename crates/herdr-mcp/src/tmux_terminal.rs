#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

//! Read-only tmux terminal backend (`herdr_mcp.terminal.{list,read,search}`, issue #1120 slice 1).
//!
//! Security and contract invariants:
//! - Only user-registered local tmux endpoints from `config.json` (`terminals.tmux`) are accessed.
//!   Unregistered sockets are never enumerated, and request parameters may never supply a raw
//!   socket path, executable path, command template, or environment override.
//! - This slice never *mutates* through the tmux CLI: it only uses `display-message`, `list-panes`,
//!   `list-sessions`, `show-hooks`, and `capture-pane`, and never attaches, resizes,
//!   switches screens, scrolls, installs hooks, or writes options. Every call passes
//!   `-N -S <socket>` so an absent socket never auto-starts a server, every format is fixed and
//!   delimited by a printable-ASCII sentinel and parsed strictly, and every run is bounded by both
//!   a per-command timeout
//!   (`TMUX_CLI_TIMEOUT`) and an overall request deadline (`TMUX_OVERALL_DEADLINE`).
//! - **The read commands are not side-effect-free on the server side.** tmux runs the matching
//!   `after-*` hook for each command it queues (`cmd-queue.c`, `CMD_AFTERHOOK`), so
//!   `list-panes`/`display-message`/`capture-pane`/`list-sessions` can execute user-configured
//!   hooks inside the same server. Explicit endpoint registration is the trust boundary: an
//!   endpoint the user registers is treated as a server whose hook configuration the user
//!   accepts. On top of that, pre-probe hook verification inspects four layers — global
//!   (`show-hooks -g`), session (`show-hooks -t <session>`), window (both the target-resolved
//!   `show-hooks -t <window>` and the explicit window table `show-hooks -w -t <window>`, because
//!   tmux stores a hook by its own scope and `-w` alone silently misses every `after-*` hook) and
//!   pane (`show-hooks -p -t <pane>`) — refuses an endpoint with a configured `after-*` hook for
//!   these commands (`tmux_hooks_present`), and fails closed when hook state is unreadable or
//!   unparseable (`tmux_hook_check_failed`). This check cannot be complete: probing global hooks
//!   is itself a queued command, and a session-level `after-list-sessions` or
//!   `after-display-message` hook can only be observed after the session enumeration that
//!   triggers it, so on an untrusted server such hooks may already have run once before the
//!   endpoint is refused. Slice 1 therefore makes no "no side effects" claim.
//! - Generation continuity is verified across `list-panes` and atomically inside `capture-pane`
//!   via `PRE ; capture-pane ; POST` in a single tmux client invocation plus OS socket `(dev, ino)`
//!   checks; capture completeness is derived strictly from that capture invocation's own live
//!   markers, never from an earlier `list-panes` snapshot. Marker lines are decoded as strict
//!   UTF-8 (invalid bytes are a `parse_error`); only the pane body between them is decoded
//!   lossily, because terminal output is arbitrary bytes.
//! - Access is restricted to local loopback callers; remote and Edge/relay callers are refused
//!   fail-closed (`local_loopback_required`) before any client-request ledger replay.
//! - Every response (success or error) carries `"runtime": "tmux"` and `"fallback_allowed": false`.

use crate::child_process;
use crate::config::{TerminalsConfig, validate_terminal_endpoint_alias};
use crate::progressive_skills::{
    TERMINAL_DISPATCH_AGENT_METHOD, TERMINAL_EXEC_METHOD, TERMINAL_KEYS_METHOD,
    TERMINAL_KILL_METHOD, TERMINAL_PUT_METHOD, TERMINAL_RUN_METHOD, TERMINAL_SEND_METHOD,
};
#[cfg(test)]
use crate::progressive_skills::{
    TERMINAL_LIST_METHOD, TERMINAL_READ_METHOD, TERMINAL_SEARCH_METHOD,
};
use crate::runtime_adapter::validate_core_spawn_cwd;
use crate::state_store::{OperationLedgerInput, StateStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

/// Prefix/suffix of the per-call tmux format field separator.
///
/// The separator must be printable 7-bit ASCII. tmux versions before 3.5 (for example the
/// tmux 3.4 shipped by Ubuntu 24.04) escape or drop C0 control bytes such as `\x1f` in
/// `display-message -p` and `list-panes -F` output whenever there is no client context, so a
/// control-character delimiter silently collapses into a single field
/// (`tmux probe expected 3 fields, got 1`). Non-ASCII UTF-8 is equally unusable because a
/// `LC_ALL=C` environment makes tmux replace it with `_`.
///
/// The sentinel is unique per call and carries no tmux format metacharacter
/// (`#`, `{`, `}`, `,`, `:`), no shell metacharacter, and no non-ASCII byte.
const FIELD_SEP_PREFIX: &str = "__HMFS_";
const FIELD_SEP_SUFFIX: &str = "__";
const FIELD_SEP_NONCE_BYTES: usize = 8;

const TMUX_CLI_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const TMUX_MIN_VERSION: (u32, u32) = (3, 3);

const LIST_STDOUT_CAP_BYTES: usize = 512 * 1024;
const PROBE_STDOUT_CAP_BYTES: usize = 16 * 1024;
const HOOKS_STDOUT_CAP_BYTES: usize = 128 * 1024;

const CAPTURE_STDOUT_HARD_CAP_BYTES: usize = 512 * 1024;

const SEARCH_MAX_QUERY_BYTES: usize = 512;

const TMUX_CREATION_RECEIPT_KIND: &str = "tmux_creation_receipt_v1";
const TMUX_SPAWN_GAP_KIND: &str = "tmux_run_gap_v1";
const TMUX_RUN_MAX_ARGV_ITEMS: usize = 64;
const TMUX_RUN_MAX_ARG_BYTES: usize = 4096;
const TMUX_RUN_MAX_TOTAL_ARGV_BYTES: usize = 32 * 1024;
const TMUX_RUN_MAX_NAME_BYTES: usize = 64;
const TMUX_SEND_MAX_BYTES: usize = 8 * 1024;
/// Stay comfortably below tmux's 16 KiB `MAX_IMSGSIZE` so one atomic `if-shell`
/// invocation never hits `command too long` or splits across partial writes.
const TMUX_IF_SHELL_CMD_MAX_BYTES: usize = 12 * 1024;
const TMUX_KEYS_MAX_ITEMS: usize = 64;
const TMUX_KEYS_MAX_TOKEN_BYTES: usize = 32;
const WRITE_STDOUT_CAP_BYTES: usize = 16 * 1024;

/// Every `after-*` hook that can be triggered by slice-1 read-only or hook-probe
/// tmux commands. If any of these is configured at global, session, window, or
/// pane scope, the endpoint is refused fail-closed (`tmux_hooks_present`).
const FORBIDDEN_AFTER_HOOKS: &[&str] = &[
    "after-display-message",
    "after-list-panes",
    "after-capture-pane",
    "after-list-sessions",
    "after-list-windows",
    "after-show-options",
];

/// Superset of `FORBIDDEN_AFTER_HOOKS` checked before any managed tmux write
/// (`run`, `send`, `keys`, `kill`), adding write-side `after-*` hooks.
const FORBIDDEN_WRITE_AFTER_HOOKS: &[&str] = &[
    "after-display-message",
    "after-list-panes",
    "after-capture-pane",
    "after-list-sessions",
    "after-list-windows",
    "after-show-options",
    "after-new-session",
    "after-new-window",
    "after-send-keys",
    "after-kill-pane",
    "after-if-shell",
];

const PROBE_FIELDS: [&str; 3] = ["pid", "start_time", "version"];
const RUN_CREATED_FIELD_COUNT: usize = 7;
const RUN_CREATED_FIELDS: [&str; RUN_CREATED_FIELD_COUNT] = [
    "pid",
    "start_time",
    "session_id",
    "window_id",
    "pane_id",
    "pane_pid",
    "pane_dead",
];
const HOOK_PANES_FIELDS: [&str; 2] = ["window_id", "pane_id"];
const LIST_PANES_FIELD_COUNT: usize = 19;
const LIST_PANES_FIELDS: [&str; LIST_PANES_FIELD_COUNT] = [
    "session_id",
    "session_name",
    "window_id",
    "window_index",
    "window_name",
    "window_linked",
    "pane_id",
    "pane_index",
    "pane_pid",
    "pane_dead",
    "pane_dead_status",
    "pane_width",
    "pane_height",
    "pane_current_command",
    "pane_current_path",
    "pane_title",
    "alternate_on",
    "history_size",
    "history_limit",
];
/// Capture markers prepend their own tag, so only these 8 fields follow the separator.
const CAPTURE_MARKER_FIELD_COUNT: usize = 9;
const CAPTURE_MARKER_FIELDS: [&str; CAPTURE_MARKER_FIELD_COUNT - 1] = [
    "pid",
    "start_time",
    "pane_id",
    "pane_pid",
    "alternate_on",
    "history_size",
    "history_limit",
    "pane_height",
];

/// Build one per-call printable-ASCII field separator (`__HMFS_<hex>__`).
fn generate_field_separator() -> Result<String, TmuxError> {
    let mut nonce_bytes = [0u8; FIELD_SEP_NONCE_BYTES];
    getrandom::fill(&mut nonce_bytes).map_err(|error| {
        TmuxError::new(
            "rng_failed",
            format!("failed to generate random tmux field separator: {error}"),
        )
    })?;
    let nonce_hex: String = nonce_bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{FIELD_SEP_PREFIX}{nonce_hex}{FIELD_SEP_SUFFIX}"))
}

fn build_field_format(fields: &[&str], sep: &str) -> String {
    let mut format = String::new();
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            format.push_str(sep);
        }
        format.push_str("#{");
        format.push_str(field);
        format.push('}');
    }
    format
}

fn build_probe_format(sep: &str) -> String {
    build_field_format(&PROBE_FIELDS, sep)
}

fn build_run_created_format(sep: &str) -> String {
    build_field_format(&RUN_CREATED_FIELDS, sep)
}

fn build_hook_panes_format(sep: &str) -> String {
    build_field_format(&HOOK_PANES_FIELDS, sep)
}

fn build_list_panes_format(sep: &str) -> String {
    build_field_format(&LIST_PANES_FIELDS, sep)
}

/// Build a capture marker format: `<tag><sep>#{field}<sep>...`.
fn build_capture_marker_format(tag: &str, sep: &str) -> String {
    let mut format = String::from(tag);
    for field in CAPTURE_MARKER_FIELDS {
        format.push_str(sep);
        format.push_str("#{");
        format.push_str(field);
        format.push('}');
    }
    format
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum ReadSource {
    Visible,
    History,
}

impl ReadSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::History => "history",
        }
    }
}

/// Unified per-endpoint capability matrix for tmux (B7: `run`/`send`/`keys`/`kill`
/// on runtime-created panes verified by durable creation receipts; raw `send_keys`,
/// `send_text`, and `exec` remain unsupported).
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
        "send_text": "unsupported",
        "exec": "supported",
        "dispatch_agent": "supported",
    })
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TmuxError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) retryable: bool,
    pub(crate) delivery_state: &'static str,
}

impl TmuxError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
            delivery_state: "not_delivered",
        }
    }

    pub(crate) fn retryable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: true,
            delivery_state: "not_delivered",
        }
    }

    pub(crate) fn unknown(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
            delivery_state: "unknown",
        }
    }

    pub(crate) fn into_json(self, method: &str) -> Value {
        let mut obj = json!({
            "ok": false,
            "code": self.code,
            "method": method,
            "runtime": "tmux",
            "fallback_allowed": false,
            "delivery_state": self.delivery_state,
            "retryable": self.retryable,
            "message": self.message,
        });
        apply_timeout_flags(&mut obj, self.code, false);
        obj
    }
}

/// Timeout honesty for one result: a per-command `tmux_timeout` and the overall
/// `deadline_exceeded` both leave a read incomplete, but only the latter means
/// the request budget is spent. Returns `(incomplete, deadline_exceeded)`.
pub(crate) fn timeout_flags(code: &str) -> (bool, bool) {
    match code {
        "deadline_exceeded" => (true, true),
        "tmux_timeout" | "core_timeout" | "tui_timeout" => (true, false),
        _ => (false, false),
    }
}

/// Aggregate (`list`/`search`) and single-target responses report the same
/// `incomplete`/`deadline_exceeded` pair for the same cause. `deadline_exceeded`
/// passed in is the aggregate's own overall-budget flag, which can be set by an
/// earlier endpoint even when the reported `code` is something else.
pub(crate) fn apply_timeout_flags(response: &mut Value, code: &str, deadline_exceeded: bool) {
    let (incomplete, deadline_from_code) = timeout_flags(code);
    let incomplete = incomplete || deadline_exceeded;
    let deadline = deadline_from_code || deadline_exceeded;
    if let Some(map) = response.as_object_mut()
        && incomplete
    {
        map.insert("incomplete".to_owned(), json!(true));
        map.insert("deadline_exceeded".to_owned(), json!(deadline));
    }
}

/// Fail-closed refusal when a non-loopback or Edge/relay caller invokes
/// `herdr_mcp.terminal.{list,read,search}` in slice 1.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct EndpointProbe {
    pub(crate) alias: String,
    pub(crate) socket_path: PathBuf,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    pub(crate) server_pid: u64,
    pub(crate) server_start_time: u64,
    pub(crate) socket_dev: u64,
    pub(crate) socket_ino: u64,
    pub(crate) tmux_version: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct RawTmuxPaneRow {
    session_id: String,
    session_name: String,
    window_id: String,
    window_index: u64,
    window_name: String,
    window_linked: bool,
    pane_id: String,
    pane_index: u64,
    pane_pid: u64,
    pane_dead: bool,
    pane_dead_status: Option<i32>,
    pane_width: u64,
    pane_height: u64,
    pane_current_command: String,
    pane_current_path: String,
    pane_title: String,
    alternate_on: bool,
    history_size: usize,
    history_limit: usize,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TmuxPaneLocation {
    pub(crate) session_id: String,
    pub(crate) session_name: String,
    pub(crate) window_id: String,
    pub(crate) window_index: u64,
    pub(crate) window_name: String,
    pub(crate) window_linked: bool,
    pub(crate) pane_index: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct TmuxPane {
    pub(crate) pane_id: String,
    pub(crate) pane_pid: u64,
    pub(crate) pane_dead: bool,
    pub(crate) pane_dead_status: Option<i32>,
    pub(crate) pane_width: u64,
    pub(crate) pane_height: u64,
    pub(crate) pane_current_command: String,
    pub(crate) pane_current_path: String,
    pub(crate) pane_title: String,
    pub(crate) alternate_on: bool,
    pub(crate) history_size: usize,
    pub(crate) history_limit: usize,
    pub(crate) locations: Vec<TmuxPaneLocation>,
}

impl TmuxPane {
    pub(crate) fn object_generation(&self, endpoint_generation: &str) -> String {
        format!("{endpoint_generation}:{}:{}", self.pane_id, self.pane_pid)
    }

    pub(crate) fn terminal_ref(&self, probe: &EndpointProbe) -> String {
        format!(
            "tmux_ref_v1|{}|{}|{}|{}|{}",
            probe.alias,
            probe.endpoint_identity,
            probe.endpoint_generation,
            self.pane_id,
            self.pane_pid
        )
    }

    fn primary_human_selector(&self) -> Option<String> {
        let primary = self.locations.first()?;
        if is_valid_selector_session_name(&primary.session_name) {
            Some(format!(
                "tmux:{}:{}.{}",
                primary.session_name, primary.window_index, primary.pane_index
            ))
        } else {
            None
        }
    }

    pub(crate) fn to_json(&self, probe: &EndpointProbe) -> Value {
        let primary = self.locations.first();
        let object_generation = self.object_generation(&probe.endpoint_generation);
        let terminal_ref = self.terminal_ref(probe);
        let locations: Vec<Value> = self
            .locations
            .iter()
            .map(|loc| {
                json!({
                    "session_id": loc.session_id,
                    "session_name": loc.session_name,
                    "window_id": loc.window_id,
                    "window_index": loc.window_index,
                    "window_name": loc.window_name,
                    "window_linked": loc.window_linked,
                    "pane_index": loc.pane_index,
                })
            })
            .collect();
        json!({
            "runtime": "tmux",
            "backend_kind": "tmux",
            "backend_instance": probe.alias,
            "endpoint_identity": probe.endpoint_identity,
            "endpoint_generation": probe.endpoint_generation,
            "nesting": {"state": "unknown"},
            "pane_id": self.pane_id,
            "target": format!("tmux:{}", self.pane_id),
            "human_selector": self.primary_human_selector(),
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "tmux",
                "backend_instance": probe.alias,
                "endpoint_identity": probe.endpoint_identity,
                "endpoint_generation": probe.endpoint_generation,
                "object_id": self.pane_id,
                "object_generation": object_generation,
            },
            "session_id": primary.map(|loc| loc.session_id.as_str()),
            "session_name": primary.map(|loc| loc.session_name.as_str()),
            "window_id": primary.map(|loc| loc.window_id.as_str()),
            "window_index": primary.map(|loc| loc.window_index),
            "window_name": primary.map(|loc| loc.window_name.as_str()),
            "pane_index": primary.map(|loc| loc.pane_index),
            "linked_locations_count": self.locations.len(),
            "locations": locations,
            "pane_pid": self.pane_pid,
            "pane_dead": self.pane_dead,
            "pane_dead_status": self.pane_dead_status,
            "pane_width": self.pane_width,
            "pane_height": self.pane_height,
            "pane_current_command": self.pane_current_command,
            "pane_current_path": self.pane_current_path,
            "pane_title": self.pane_title,
            "alternate_screen": self.alternate_on,
            "history_size": self.history_size,
            "history_limit": self.history_limit,
        })
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) enum TmuxTargetSelector {
    PaneId(String),
    SessionWindowPane {
        session_name: String,
        window_index: u64,
        pane_index: u64,
    },
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct ParsedTerminalRef {
    pub(crate) backend_instance: String,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    pub(crate) pane_id: String,
    pub(crate) pane_pid: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct CaptureMarker {
    server_pid: u64,
    server_start_time: u64,
    pane_id: String,
    pane_pid: u64,
    alternate_on: bool,
    history_size: usize,
    history_limit: usize,
    pane_height: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct CaptureSnapshot {
    pub(crate) text: String,
    pub(crate) status: &'static str,
    pub(crate) complete: bool,
    pub(crate) truncated: bool,
    pub(crate) metadata_drifted: bool,
    pub(crate) degraded: bool,
    pub(crate) degraded_reason: Option<&'static str>,
    pub(crate) alternate_screen: bool,
    pub(crate) history_size: usize,
    pub(crate) history_limit: usize,
    pub(crate) requested_source: ReadSource,
    pub(crate) captured_source: &'static str,
    pub(crate) lines_returned: usize,
    pub(crate) bytes_returned: usize,
    pub(crate) omitted_history_lines: usize,
    pub(crate) snapshot_id: String,
}

pub(crate) fn resolve_single_pane(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Result<(EndpointProbe, TmuxPane), TmuxError> {
    let explicit_alias = optional_endpoint_alias(object, "backend_instance")?;
    let expected_generation = optional_non_empty_string(object, "expected_generation", 256)?;
    let raw_terminal_ref = optional_non_empty_string(object, "terminal_ref", 512)?;
    let raw_target = optional_non_empty_string(object, "target", 256)?;

    if raw_terminal_ref.is_none() && raw_target.is_none() {
        return Err(TmuxError::new(
            "invalid_params",
            "requires 'target' (e.g. 'tmux:%0') or 'terminal_ref'",
        ));
    }

    let parsed_ref = match raw_terminal_ref.as_deref() {
        Some(value) => Some(parse_terminal_ref(value)?),
        None => None,
    };
    let parsed_target = match raw_target.as_deref() {
        Some(value) => Some(parse_tmux_target(value)?),
        None => None,
    };

    // Resolve endpoint alias.
    let alias: &str = match (&parsed_ref, explicit_alias.as_deref()) {
        (Some(tref), Some(alias)) => {
            if tref.backend_instance != alias {
                return Err(TmuxError::new(
                    "invalid_params",
                    "backend_instance conflicts with terminal_ref endpoint",
                ));
            }
            alias
        }
        (Some(tref), None) => tref.backend_instance.as_str(),
        (None, Some(alias)) => alias,
        (None, None) => match terminals.tmux.len() {
            0 => {
                return Err(TmuxError::new(
                    "endpoint_not_registered",
                    "no tmux endpoints are registered in config.terminals.tmux",
                ));
            }
            1 => terminals
                .tmux
                .keys()
                .next()
                .map(String::as_str)
                .unwrap_or_default(),
            _ => {
                return Err(TmuxError::new(
                    "ambiguous_endpoint",
                    "multiple tmux endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                ));
            }
        },
    };

    let Some(socket_path) = terminals.tmux.get(alias) else {
        return Err(TmuxError::new(
            "endpoint_not_registered",
            format!("tmux endpoint '{alias}' is not registered in config.terminals.tmux"),
        ));
    };

    if let Some(tref) = parsed_ref.as_ref() {
        let configured_identity = endpoint_identity_for_socket(socket_path);
        if tref.endpoint_identity != configured_identity {
            return Err(TmuxError::new(
                "stale_target",
                "terminal_ref endpoint_identity no longer matches registered endpoint",
            ));
        }
        if let Some(TmuxTargetSelector::PaneId(pid)) = parsed_target.as_ref()
            && pid != &tref.pane_id
        {
            return Err(TmuxError::new(
                "invalid_params",
                "target conflicts with terminal_ref pane_id",
            ));
        }
    }

    let (probe, panes) = probe_and_list_endpoint(tmux_bin, alias, socket_path, deadline)?;

    if let Some(tref) = parsed_ref.as_ref()
        && probe.endpoint_generation != tref.endpoint_generation
    {
        return Err(TmuxError::new(
            "stale_target",
            "tmux server generation changed since terminal_ref was issued (server restarted or recreated)",
        ));
    }

    let pane = if let Some(tref) = parsed_ref.as_ref() {
        // The endpoint generation check above already passed, so a pane missing
        // from the verified-generation listing is positive proof of absence:
        // `target_not_found` (confirmed removal) rather than `stale_target`.
        let found = panes
            .into_iter()
            .find(|pane| pane.pane_id == tref.pane_id)
            .ok_or_else(|| {
                TmuxError::new(
                    "target_not_found",
                    format!(
                        "pane '{}' no longer exists on tmux endpoint '{}'",
                        tref.pane_id, probe.alias
                    ),
                )
            })?;
        if found.pane_pid != tref.pane_pid {
            return Err(TmuxError::new(
                "stale_target",
                "pane process identity changed since terminal_ref was issued",
            ));
        }
        // When both terminal_ref and a human selector are supplied, verify they agree
        // instead of silently ignoring the selector.
        if let Some(TmuxTargetSelector::SessionWindowPane {
            session_name,
            window_index,
            pane_index,
        }) = parsed_target.as_ref()
            && !found.locations.iter().any(|loc| {
                &loc.session_name == session_name
                    && loc.window_index == *window_index
                    && loc.pane_index == *pane_index
            })
        {
            return Err(TmuxError::new(
                "invalid_params",
                format!(
                    "target selector 'tmux:{session_name}:{window_index}.{pane_index}' conflicts with terminal_ref"
                ),
            ));
        }
        found
    } else {
        match parsed_target.expect("target must be present when terminal_ref is absent") {
            TmuxTargetSelector::PaneId(pane_id) => panes
                .into_iter()
                .find(|pane| pane.pane_id == pane_id)
                .ok_or_else(|| {
                    TmuxError::new(
                        "target_not_found",
                        format!(
                            "pane '{pane_id}' not found on tmux endpoint '{}'",
                            probe.alias
                        ),
                    )
                })?,
            TmuxTargetSelector::SessionWindowPane {
                session_name,
                window_index,
                pane_index,
            } => {
                let mut matched: Vec<TmuxPane> = panes
                    .into_iter()
                    .filter(|pane| {
                        pane.locations.iter().any(|loc| {
                            loc.session_name == session_name
                                && loc.window_index == window_index
                                && loc.pane_index == pane_index
                        })
                    })
                    .collect();
                match matched.len() {
                    0 => {
                        return Err(TmuxError::new(
                            "target_not_found",
                            format!(
                                "no exact match for 'tmux:{session_name}:{window_index}.{pane_index}' on tmux endpoint '{}'",
                                probe.alias
                            ),
                        ));
                    }
                    1 => matched.remove(0),
                    _ => {
                        return Err(TmuxError::new(
                            "ambiguous_target",
                            format!(
                                "selector 'tmux:{session_name}:{window_index}.{pane_index}' matched multiple panes; use canonical 'tmux:%<pane_id>' or 'terminal_ref'"
                            ),
                        ));
                    }
                }
            }
        }
    };

    if let Some(expected) = expected_generation.as_deref() {
        let object_gen = pane.object_generation(&probe.endpoint_generation);
        if expected != probe.endpoint_generation && expected != object_gen {
            return Err(TmuxError::new(
                "stale_target",
                "expected_generation does not match the live tmux endpoint/pane generation",
            ));
        }
    }

    Ok((probe, pane))
}

#[cfg(unix)]
pub(crate) fn probe_and_list_endpoint(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    deadline: Instant,
) -> Result<(EndpointProbe, Vec<TmuxPane>), TmuxError> {
    probe_and_list_endpoint_with_hooks(
        tmux_bin,
        alias,
        socket_path,
        deadline,
        FORBIDDEN_AFTER_HOOKS,
    )
}

#[cfg(unix)]
fn probe_and_list_endpoint_for_write(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    deadline: Instant,
) -> Result<(EndpointProbe, Vec<TmuxPane>), TmuxError> {
    probe_and_list_endpoint_with_hooks(
        tmux_bin,
        alias,
        socket_path,
        deadline,
        FORBIDDEN_WRITE_AFTER_HOOKS,
    )
}

#[cfg(unix)]
fn probe_and_list_endpoint_with_hooks(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    deadline: Instant,
    forbidden_hooks: &[&'static str],
) -> Result<(EndpointProbe, Vec<TmuxPane>), TmuxError> {
    let probe_before =
        probe_endpoint_with_hooks(tmux_bin, alias, socket_path, deadline, forbidden_hooks)?;
    let field_sep = generate_field_separator()?;
    let list_format = build_list_panes_format(&field_sep);
    let output = run_tmux_readonly(
        tmux_bin,
        &probe_before.socket_path,
        &["list-panes", "-a", "-F", list_format.as_str()],
        LIST_STDOUT_CAP_BYTES,
        deadline,
    )?;
    if output.truncated {
        return Err(TmuxError::new(
            "output_limit_exceeded",
            "tmux list-panes output exceeded bounded read limit",
        ));
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| TmuxError::new("parse_error", "tmux list-panes returned non-UTF-8 output"))?;
    let rows = parse_list_panes_output(&stdout, &field_sep)?;
    let panes = deduplicate_panes(rows)?;

    // Re-verify endpoint generation after list-panes so a server restart mid-list
    // never binds panes from a new server to an older generation.
    let probe_after =
        probe_endpoint_with_hooks(tmux_bin, alias, socket_path, deadline, forbidden_hooks)?;
    if probe_before.endpoint_generation != probe_after.endpoint_generation {
        return Err(TmuxError::retryable(
            "stale_target",
            "tmux server generation changed while listing panes",
        ));
    }

    Ok((probe_after, panes))
}

#[cfg(not(unix))]
pub(crate) fn probe_and_list_endpoint(
    _tmux_bin: &Path,
    _alias: &str,
    _socket_path: &str,
    _deadline: Instant,
) -> Result<(EndpointProbe, Vec<TmuxPane>), TmuxError> {
    Err(TmuxError::new(
        "tmux_unsupported_platform",
        "local tmux Unix sockets are only supported on Unix platforms",
    ))
}

#[cfg(unix)]
fn stat_socket_dev_ino(path: &Path, alias: &str) -> Result<(u64, u64), TmuxError> {
    let metadata = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(TmuxError::new(
                "socket_not_found",
                format!(
                    "registered tmux endpoint '{alias}' socket does not exist (server not started)"
                ),
            ));
        }
        Err(error) => {
            return Err(TmuxError::new(
                "socket_unavailable",
                format!("cannot stat registered tmux endpoint '{alias}': {error}"),
            ));
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(TmuxError::new(
            "invalid_socket",
            format!("registered tmux endpoint '{alias}' path is not a Unix domain socket"),
        ));
    }
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn stat_socket_dev_ino(_path: &Path, _alias: &str) -> Result<(u64, u64), TmuxError> {
    Err(TmuxError::new(
        "tmux_unsupported_platform",
        "local tmux Unix sockets are only supported on Unix platforms",
    ))
}

#[cfg(unix)]
fn probe_endpoint_for_write(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    deadline: Instant,
) -> Result<EndpointProbe, TmuxError> {
    probe_endpoint_with_hooks(
        tmux_bin,
        alias,
        socket_path,
        deadline,
        FORBIDDEN_WRITE_AFTER_HOOKS,
    )
}

#[cfg(unix)]
fn probe_endpoint_with_hooks(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    deadline: Instant,
    forbidden_hooks: &[&'static str],
) -> Result<EndpointProbe, TmuxError> {
    let path = PathBuf::from(socket_path);
    let (dev, ino) = stat_socket_dev_ino(&path, alias)?;

    // Inspect global hooks first before running display-message or session/window queries.
    verify_scope_hooks_clean(
        tmux_bin,
        &path,
        alias,
        "global",
        &["show-hooks", "-g"],
        deadline,
        forbidden_hooks,
    )?;

    let field_sep = generate_field_separator()?;
    let probe_format = build_probe_format(&field_sep);
    let output = run_tmux_readonly(
        tmux_bin,
        &path,
        &["display-message", "-p", probe_format.as_str()],
        PROBE_STDOUT_CAP_BYTES,
        deadline,
    )?;
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| TmuxError::new("parse_error", "tmux probe returned non-UTF-8 output"))?;
    let (server_pid, server_start_time, tmux_version) = parse_probe_output(&stdout, &field_sep)?;
    let parsed_version = parse_tmux_version(&tmux_version).ok_or_else(|| {
        TmuxError::new(
            "parse_error",
            format!("could not parse tmux version '{tmux_version}'"),
        )
    })?;
    if parsed_version < TMUX_MIN_VERSION {
        return Err(TmuxError::new(
            "tmux_version_unsupported",
            format!(
                "tmux version '{tmux_version}' is below minimum supported version {}.{}",
                TMUX_MIN_VERSION.0, TMUX_MIN_VERSION.1
            ),
        ));
    }

    // Inspect the session, window, and pane hook layers across the endpoint (the
    // global layer ran above, before the first display-message); fail closed on any
    // configured forbidden after-* hook or unreadable hook state.
    verify_session_and_window_hooks_clean(tmux_bin, &path, alias, deadline, forbidden_hooks)?;

    let endpoint_identity = endpoint_identity_for_socket(socket_path);
    let endpoint_generation = format!("tmuxgen_{server_pid}_{server_start_time}_{dev}_{ino}");

    Ok(EndpointProbe {
        alias: alias.to_owned(),
        socket_path: path,
        endpoint_identity,
        endpoint_generation,
        server_pid,
        server_start_time,
        socket_dev: dev,
        socket_ino: ino,
        tmux_version,
    })
}

/// Verify the session, window, and pane hook layers of one endpoint. The global
/// layer is checked earlier, before the first `display-message` probe.
#[cfg(unix)]
fn verify_session_and_window_hooks_clean(
    tmux_bin: &Path,
    socket_path: &Path,
    alias: &str,
    deadline: Instant,
    forbidden_hooks: &[&'static str],
) -> Result<(), TmuxError> {
    let sessions_out = run_tmux_readonly(
        tmux_bin,
        socket_path,
        &["list-sessions", "-F", "#{session_id}"],
        HOOKS_STDOUT_CAP_BYTES,
        deadline,
    )
    .map_err(|err| classify_hook_probe_error(err, alias, "list-sessions"))?;
    if sessions_out.truncated {
        return Err(TmuxError::new(
            "tmux_hook_check_failed",
            format!(
                "tmux endpoint '{alias}' list-sessions output exceeded hook-verification cap; refusing endpoint fail-closed"
            ),
        ));
    }
    let sessions_text = String::from_utf8(sessions_out.stdout).map_err(|_| {
        TmuxError::new(
            "tmux_hook_check_failed",
            format!("tmux endpoint '{alias}' list-sessions returned non-UTF-8 output"),
        )
    })?;
    let mut session_ids = BTreeSet::new();
    for line in sessions_text
        .strip_suffix('\n')
        .unwrap_or(&sessions_text)
        .split('\n')
        .filter(|line| !line.is_empty())
    {
        let sid = validate_prefixed_id(line, '$', "session_id").map_err(|_| {
            TmuxError::new(
                "tmux_hook_check_failed",
                format!("tmux endpoint '{alias}' returned invalid session_id during hook check"),
            )
        })?;
        session_ids.insert(sid);
    }
    for sid in session_ids {
        let scope = format!("session:{sid}");
        verify_scope_hooks_clean(
            tmux_bin,
            socket_path,
            alias,
            &scope,
            &["show-hooks", "-t", &sid],
            deadline,
            forbidden_hooks,
        )?;
    }

    let field_sep = generate_field_separator()?;
    let hook_panes_format = build_hook_panes_format(&field_sep);
    let panes_out = run_tmux_readonly(
        tmux_bin,
        socket_path,
        &["list-panes", "-a", "-F", hook_panes_format.as_str()],
        HOOKS_STDOUT_CAP_BYTES,
        deadline,
    )
    .map_err(|err| classify_hook_probe_error(err, alias, "list-panes"))?;
    if panes_out.truncated {
        return Err(TmuxError::new(
            "tmux_hook_check_failed",
            format!(
                "tmux endpoint '{alias}' list-panes output exceeded hook-verification cap; refusing endpoint fail-closed"
            ),
        ));
    }
    let panes_text = String::from_utf8(panes_out.stdout).map_err(|_| {
        TmuxError::new(
            "tmux_hook_check_failed",
            format!("tmux endpoint '{alias}' list-panes returned non-UTF-8 output"),
        )
    })?;
    let mut window_ids = BTreeSet::new();
    let mut pane_ids = BTreeSet::new();
    for line in panes_text
        .strip_suffix('\n')
        .unwrap_or(&panes_text)
        .split('\n')
        .filter(|line| !line.is_empty())
    {
        // Strictly two fields: exactly one separator, no trailing or extra field.
        let mut parts = line.split(&field_sep);
        let (Some(raw_window), Some(raw_pane), None) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(TmuxError::new(
                "tmux_hook_check_failed",
                format!(
                    "tmux endpoint '{alias}' returned an unparseable list-panes row during hook check"
                ),
            ));
        };
        let wid = validate_prefixed_id(raw_window, '@', "window_id").map_err(|_| {
            TmuxError::new(
                "tmux_hook_check_failed",
                format!("tmux endpoint '{alias}' returned invalid window_id during hook check"),
            )
        })?;
        let pid = validate_prefixed_id(raw_pane, '%', "pane_id").map_err(|_| {
            TmuxError::new(
                "tmux_hook_check_failed",
                format!("tmux endpoint '{alias}' returned invalid pane_id during hook check"),
            )
        })?;
        window_ids.insert(wid);
        pane_ids.insert(pid);
    }
    for wid in window_ids {
        // Two queries are required. tmux fixes a hook's scope by its own name, so a
        // `set-hook -w` write of a session-scope hook such as `after-capture-pane` is
        // stored in the session table and only appears through the target-resolved
        // view (`show-hooks -t <window>`), while a genuine window-scope hook such as
        // `pane-died` only appears in the explicit window table (`show-hooks -w`).
        // Probing only `-w` reports "no hooks" for every real after-* hook.
        verify_scope_hooks_clean(
            tmux_bin,
            socket_path,
            alias,
            &format!("window:{wid}"),
            &["show-hooks", "-t", &wid],
            deadline,
            forbidden_hooks,
        )?;
        verify_scope_hooks_clean(
            tmux_bin,
            socket_path,
            alias,
            &format!("window-table:{wid}"),
            &["show-hooks", "-w", "-t", &wid],
            deadline,
            forbidden_hooks,
        )?;
    }
    for pid in pane_ids {
        verify_scope_hooks_clean(
            tmux_bin,
            socket_path,
            alias,
            &format!("pane:{pid}"),
            &["show-hooks", "-p", "-t", &pid],
            deadline,
            forbidden_hooks,
        )?;
    }
    Ok(())
}

#[cfg(unix)]
fn verify_scope_hooks_clean(
    tmux_bin: &Path,
    socket_path: &Path,
    alias: &str,
    scope: &str,
    args: &[&str],
    deadline: Instant,
    forbidden_hooks: &[&'static str],
) -> Result<(), TmuxError> {
    let output = run_tmux_readonly(
        tmux_bin,
        socket_path,
        args,
        HOOKS_STDOUT_CAP_BYTES,
        deadline,
    )
    .map_err(|err| classify_hook_probe_error(err, alias, scope))?;
    if output.truncated {
        return Err(TmuxError::new(
            "tmux_hook_check_failed",
            format!(
                "tmux endpoint '{alias}' show-hooks ({scope}) output exceeded verification cap; refusing endpoint fail-closed"
            ),
        ));
    }
    let text = String::from_utf8(output.stdout).map_err(|_| {
        TmuxError::new(
            "tmux_hook_check_failed",
            format!("tmux endpoint '{alias}' show-hooks ({scope}) returned non-UTF-8 output"),
        )
    })?;
    match scan_configured_hooks_against(&text, forbidden_hooks) {
        HookScan::Clean => Ok(()),
        HookScan::Forbidden(hook_name) => Err(TmuxError::new(
            "tmux_hooks_present",
            format!(
                "tmux endpoint '{alias}' has configured '{hook_name}' hook at {scope} scope; refusing endpoint with after-* hooks"
            ),
        )),
        HookScan::Unrecognized => Err(TmuxError::new(
            "tmux_hook_check_failed",
            format!(
                "tmux endpoint '{alias}' show-hooks ({scope}) returned a line this backend cannot interpret; refusing the endpoint fail-closed rather than assuming no hook is configured"
            ),
        )),
    }
}

#[cfg(unix)]
fn classify_hook_probe_error(err: TmuxError, alias: &str, step: &str) -> TmuxError {
    if matches!(
        err.code,
        "deadline_exceeded" | "tmux_timeout" | "tmux_server_unavailable" | "socket_not_found"
    ) {
        return err;
    }
    TmuxError::new(
        "tmux_hook_check_failed",
        format!(
            "cannot verify tmux hooks ({step}) for endpoint '{alias}': {}; refusing endpoint fail-closed",
            err.message
        ),
    )
}

/// One `tmux show-hooks` line, classified without ever silently skipping it.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum HookLine<'a> {
    /// Blank/whitespace-only line.
    Blank,
    /// A hook name with no command: printed by `show-hooks` for unconfigured hooks.
    Unconfigured(&'a str),
    /// A hook name plus a non-empty command (optionally `name[index]`).
    Configured(&'a str),
    /// A non-empty line this slice cannot interpret.
    Unrecognized,
}

/// Extract the base hook name from a `tmux show-hooks` line when that line
/// represents a configured hook entry (e.g. `after-list-panes[0] cmd` or
/// `after-list-panes cmd`), a bare unconfigured hook name, or an empty line.
/// Anything else is `Unrecognized` so the caller can fail closed: a hook state
/// the parser does not understand must never be read as "no hook configured".
fn classify_hook_line(line: &str) -> HookLine<'_> {
    let trimmed = line.trim_end_matches('\r').trim_start();
    if trimmed.is_empty() {
        return HookLine::Blank;
    }
    let (name_field, command) = match trimmed.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, Some(rest)),
        None => (trimmed, None),
    };
    let (base, index_ok) = match name_field.split_once('[') {
        Some((base, index)) => match index.strip_suffix(']') {
            Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                (base, true)
            }
            _ => (base, false),
        },
        None => (name_field, true),
    };
    let base = base.trim();
    if !index_ok
        || base.is_empty()
        || !base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return HookLine::Unrecognized;
    }
    match command {
        Some(rest) if !rest.trim().is_empty() => HookLine::Configured(base),
        _ => HookLine::Unconfigured(base),
    }
}

/// Result of scanning one `show-hooks` scope.
enum HookScan {
    Clean,
    Forbidden(&'static str),
    /// A line the parser cannot interpret: the scope is unknown, so refuse it.
    Unrecognized,
}

#[cfg(test)]
fn scan_configured_hooks(show_hooks_output: &str) -> HookScan {
    scan_configured_hooks_against(show_hooks_output, FORBIDDEN_AFTER_HOOKS)
}

fn scan_configured_hooks_against(
    show_hooks_output: &str,
    forbidden_hooks: &[&'static str],
) -> HookScan {
    for line in show_hooks_output.split('\n') {
        match classify_hook_line(line) {
            HookLine::Blank | HookLine::Unconfigured(_) => {}
            HookLine::Configured(names) => {
                if let Some(&matched) = forbidden_hooks.iter().find(|&&h| h == names) {
                    return HookScan::Forbidden(matched);
                }
            }
            HookLine::Unrecognized => return HookScan::Unrecognized,
        }
    }
    HookScan::Clean
}

pub(crate) fn capture_pane_snapshot(
    tmux_bin: &Path,
    probe: &EndpointProbe,
    pane: &TmuxPane,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
    deadline: Instant,
) -> Result<CaptureSnapshot, TmuxError> {
    // Re-verify socket (dev, ino) right before invoking tmux.
    let (pre_dev, pre_ino) = stat_socket_dev_ino(&probe.socket_path, &probe.alias)?;
    if pre_dev != probe.socket_dev || pre_ino != probe.socket_ino {
        return Err(TmuxError::new(
            "stale_target",
            "tmux socket inode changed before capture-pane (server restarted or recreated)",
        ));
    }

    let mut nonce_bytes = [0u8; 16];
    getrandom::fill(&mut nonce_bytes).map_err(|error| {
        TmuxError::new(
            "rng_failed",
            format!("failed to generate random capture marker nonce: {error}"),
        )
    })?;
    let nonce_hex: String = nonce_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let pre_tag = format!("__HM_PRE_{nonce_hex}__");
    let post_tag = format!("__HM_POST_{nonce_hex}__");
    let field_sep = generate_field_separator()?;
    let pre_fmt = build_capture_marker_format(&pre_tag, &field_sep);
    let post_fmt = build_capture_marker_format(&post_tag, &field_sep);

    // Execute PRE marker + capture-pane + POST marker in ONE single tmux client
    // invocation so generation identity and completion status come strictly from
    // this capture rather than an earlier `list-panes` snapshot.
    let mut args: Vec<String> = vec![
        "display-message".to_owned(),
        "-p".to_owned(),
        "-t".to_owned(),
        pane.pane_id.clone(),
        pre_fmt,
        ";".to_owned(),
        "capture-pane".to_owned(),
        "-p".to_owned(),
        "-J".to_owned(),
    ];
    if source == ReadSource::History {
        args.push("-S".to_owned());
        args.push(format!("-{lines}"));
    }
    args.push("-t".to_owned());
    args.push(pane.pane_id.clone());
    args.push(";".to_owned());
    args.push("display-message".to_owned());
    args.push("-p".to_owned());
    args.push("-t".to_owned());
    args.push(pane.pane_id.clone());
    args.push(post_fmt);

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = run_tmux_readonly(
        tmux_bin,
        &probe.socket_path,
        &arg_refs,
        CAPTURE_STDOUT_HARD_CAP_BYTES,
        deadline,
    )?;

    // Re-verify OS socket (dev, ino) immediately after capture.
    let (post_dev, post_ino) = stat_socket_dev_ino(&probe.socket_path, &probe.alias)?;
    if post_dev != probe.socket_dev || post_ino != probe.socket_ino {
        return Err(TmuxError::new(
            "stale_target",
            "tmux socket inode changed during capture-pane (server restarted or recreated)",
        ));
    }

    let raw = &output.stdout;
    // `BoundedOutput::truncated` covers stdout OR stderr. Only a stdout cap can
    // have cut the POST marker, so the capture classification uses the stdout
    // boundary explicitly: a stderr-only truncation is not a truncated capture
    // and must not silently downgrade a complete read.
    let stdout_truncated = stdout_capture_truncated(output.truncated, output.stdout.len());
    parse_atomic_capture_output(
        raw,
        stdout_truncated,
        &pre_tag,
        &post_tag,
        &field_sep,
        probe,
        pane,
        source,
        lines,
        max_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_atomic_capture_output(
    raw: &[u8],
    stdout_truncated: bool,
    pre_tag: &str,
    post_tag: &str,
    sep: &str,
    probe: &EndpointProbe,
    pane: &TmuxPane,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
) -> Result<CaptureSnapshot, TmuxError> {
    // The fixed printable-ASCII marker format is our own output, so marker lines are
    // decoded as strict UTF-8: invalid bytes there are a parse error instead of
    // a silent replacement-character pass-through. Only the pane body between
    // the markers is decoded lossily, because terminal output is arbitrary
    // bytes and a read must not be misreported as a format violation.
    let trimmed = raw.strip_suffix(b"\n").unwrap_or(raw);
    let pre_end = trimmed
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or_else(|| {
            TmuxError::new(
                "parse_error",
                "tmux atomic capture output missing pre-capture marker",
            )
        })?;
    let pre_line = marker_line_text(&trimmed[..pre_end], "pre-capture")?;
    let pre = parse_capture_marker(pre_line, pre_tag, sep)?;
    verify_capture_marker_identity(&pre, probe, pane)?;
    let rest = &trimmed[pre_end + 1..];

    let (payload_raw, post_opt) = if stdout_truncated {
        // When stdout hit the hard cap, the trailing POST marker may have been cut off.
        (rest, None)
    } else {
        let (body, post_line) = match rest.iter().rposition(|&byte| byte == b'\n') {
            Some(index) => (&rest[..index], &rest[index + 1..]),
            None => (&rest[..0], rest),
        };
        let post =
            parse_capture_marker(marker_line_text(post_line, "post-capture")?, post_tag, sep)?;
        verify_capture_marker_identity(&post, probe, pane)?;
        (body, Some(post))
    };

    let plain = sanitize_terminal_plain_text(&String::from_utf8_lossy(payload_raw));
    let (bounded, line_truncated, byte_truncated) =
        apply_line_and_byte_bounds(&plain, lines, max_bytes);
    let lines_returned = count_lines(&bounded);
    let bytes_returned = bounded.len();

    let alternate_screen = pre.alternate_on || post_opt.as_ref().is_some_and(|p| p.alternate_on);
    let live_history_size = post_opt
        .as_ref()
        .map(|p| p.history_size)
        .unwrap_or(pre.history_size);
    let live_history_limit = post_opt
        .as_ref()
        .map(|p| p.history_limit)
        .unwrap_or(pre.history_limit);

    let metadata_drifted = post_opt.as_ref().is_some_and(|post| {
        post.alternate_on != pre.alternate_on
            || post.history_size != pre.history_size
            || post.history_limit != pre.history_limit
            || post.pane_height != pre.pane_height
    });

    // Evaluate completion strictly from this capture's own live markers.
    // Precedence:
    // 1. Alternate screen active (including mid-capture flip) on `history` -> `unavailable`
    // 2. Any truncation (stdout cap, line/byte cap, omitted history, full ring buffer) -> `truncated`
    // 3. Metadata drift (`alternate_on`, `history_size`, `history_limit`, `pane_height`) or missing POST -> `unknown`
    // 4. Otherwise -> `complete`
    if source == ReadSource::History && alternate_screen {
        let snapshot_id = compute_snapshot_id(
            &pane.object_generation(&probe.endpoint_generation),
            "visible_alternate_only",
            &bounded,
        );
        return Ok(CaptureSnapshot {
            text: bounded,
            status: "unavailable",
            complete: false,
            truncated: true,
            metadata_drifted,
            degraded: true,
            degraded_reason: Some("alternate_screen_history_unavailable"),
            alternate_screen: true,
            history_size: live_history_size,
            history_limit: live_history_limit,
            requested_source: source,
            captured_source: "visible_alternate_only",
            lines_returned,
            bytes_returned,
            omitted_history_lines: live_history_size,
            snapshot_id,
        });
    }

    let captured_source = source.as_str();

    let omitted_history_lines = match source {
        ReadSource::Visible => 0,
        ReadSource::History => live_history_size.saturating_sub(lines),
    };
    let ring_buffer_full = source == ReadSource::History
        && live_history_limit > 0
        && live_history_size >= live_history_limit;

    let any_truncation = stdout_truncated
        || line_truncated
        || byte_truncated
        || omitted_history_lines > 0
        || ring_buffer_full;

    let (status, complete, truncated) = if any_truncation {
        ("truncated", false, true)
    } else if metadata_drifted || post_opt.is_none() {
        ("unknown", false, false)
    } else {
        ("complete", true, false)
    };

    let snapshot_id = compute_snapshot_id(
        &pane.object_generation(&probe.endpoint_generation),
        captured_source,
        &bounded,
    );

    Ok(CaptureSnapshot {
        text: bounded,
        status,
        complete,
        truncated,
        metadata_drifted,
        degraded: false,
        degraded_reason: None,
        alternate_screen,
        history_size: live_history_size,
        history_limit: live_history_limit,
        requested_source: source,
        captured_source,
        lines_returned,
        bytes_returned,
        omitted_history_lines,
        snapshot_id,
    })
}

/// Only a stdout cap can have cut the POST marker, but
/// `BoundedOutput::truncated` flags stdout OR stderr. Classify the capture from
/// the stdout boundary explicitly so a stderr-only overflow never downgrades a
/// complete read to `truncated`.
fn stdout_capture_truncated(bounded_output_truncated: bool, stdout_len: usize) -> bool {
    bounded_output_truncated && stdout_len >= CAPTURE_STDOUT_HARD_CAP_BYTES
}

/// Decode one marker line strictly. Non-UTF-8 bytes here mean the fixed
/// printable-ASCII marker format is not what this slice produced, so the line fails
/// closed as a parse error instead of being substituted through
/// `from_utf8_lossy`.
fn marker_line_text<'a>(line: &'a [u8], which: &str) -> Result<&'a str, TmuxError> {
    std::str::from_utf8(line).map_err(|_| {
        TmuxError::new(
            "parse_error",
            format!("tmux atomic capture {which} marker is not valid UTF-8"),
        )
    })
}

fn parse_capture_marker(
    line: &str,
    expected_tag: &str,
    sep: &str,
) -> Result<CaptureMarker, TmuxError> {
    let fields: Vec<&str> = line.split(sep).collect();
    if fields.len() != CAPTURE_MARKER_FIELD_COUNT || fields[0] != expected_tag {
        return Err(TmuxError::new(
            "ambiguous_format",
            "tmux atomic capture marker did not match expected format",
        ));
    }
    Ok(CaptureMarker {
        server_pid: parse_u64_field(fields[1], "server_pid")?,
        server_start_time: parse_u64_field(fields[2], "server_start_time")?,
        pane_id: validate_prefixed_id(fields[3], '%', "pane_id")?,
        pane_pid: parse_u64_field(fields[4], "pane_pid")?,
        alternate_on: parse_bool_flag(fields[5], "alternate_on")?,
        history_size: usize::try_from(parse_u64_field(fields[6], "history_size")?)
            .map_err(|_| TmuxError::new("parse_error", "history_size out of range"))?,
        history_limit: usize::try_from(parse_u64_field(fields[7], "history_limit")?)
            .map_err(|_| TmuxError::new("parse_error", "history_limit out of range"))?,
        pane_height: parse_u64_field(fields[8], "pane_height")?,
    })
}

fn verify_capture_marker_identity(
    marker: &CaptureMarker,
    probe: &EndpointProbe,
    pane: &TmuxPane,
) -> Result<(), TmuxError> {
    if marker.server_pid != probe.server_pid
        || marker.server_start_time != probe.server_start_time
        || marker.pane_id != pane.pane_id
        || marker.pane_pid != pane.pane_pid
    {
        return Err(TmuxError::new(
            "stale_target",
            "tmux server or pane identity changed during capture-pane",
        ));
    }
    Ok(())
}

fn run_tmux_readonly(
    tmux_bin: &Path,
    socket_path: &Path,
    subcommand_args: &[&str],
    stdout_cap_bytes: usize,
    deadline: Instant,
) -> Result<child_process::BoundedOutput, TmuxError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(TmuxError::retryable(
            "deadline_exceeded",
            "overall tmux read-only request deadline exceeded",
        ));
    }
    let timeout = TMUX_CLI_TIMEOUT.min(remaining);

    let mut command = Command::new(tmux_bin);
    // Clean minimal environment: never inherit TMUX/TMUX_PANE from caller shell.
    command.env_clear();
    for key in [
        "PATH", "HOME", "USER", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR",
    ] {
        if let Ok(value) = env::var(key) {
            command.env(key, value);
        }
    }
    // `-N` prevents tmux from starting a server when the socket is absent or dead.
    command.arg("-N").arg("-S").arg(socket_path);
    command.args(subcommand_args);

    let output = child_process::run_bounded_output(&mut command, timeout, stdout_cap_bytes)
        .map_err(|error| {
            TmuxError::new(
                "tmux_exec_failed",
                format!("failed to execute tmux: {error}"),
            )
        })?
        .ok_or_else(|| {
            if Instant::now() >= deadline {
                TmuxError::retryable(
                    "deadline_exceeded",
                    "overall tmux read-only request deadline exceeded",
                )
            } else {
                TmuxError::retryable(
                    "tmux_timeout",
                    format!(
                        "tmux read-only command timed out after {}s",
                        TMUX_CLI_TIMEOUT.as_secs()
                    ),
                )
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("no server running")
            || lower.contains("no such file or directory")
            || lower.contains("connection refused")
        {
            return Err(TmuxError::new(
                "tmux_server_unavailable",
                "tmux server is not running on the registered socket",
            ));
        }
        return Err(TmuxError::new(
            "tmux_command_failed",
            format!(
                "tmux read-only command exited with status {}",
                output.status.code().unwrap_or(-1)
            ),
        ));
    }
    Ok(output)
}

pub(crate) fn resolve_tmux_binary() -> Result<PathBuf, TmuxError> {
    #[cfg(not(unix))]
    {
        Err(TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        ))
    }
    #[cfg(unix)]
    {
        if let Some(path_env) = env::var_os("PATH") {
            for dir in env::split_paths(&path_env) {
                if !dir.is_absolute() {
                    continue;
                }
                let candidate = dir.join("tmux");
                if is_executable_file(&candidate) {
                    return Ok(candidate);
                }
            }
        }
        for fallback in [
            "/opt/homebrew/bin/tmux",
            "/usr/local/bin/tmux",
            "/usr/bin/tmux",
        ] {
            let candidate = PathBuf::from(fallback);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
        Err(TmuxError::new(
            "tmux_not_installed",
            "tmux executable not found in PATH or standard system directories",
        ))
    }
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub(crate) fn endpoint_identity_for_socket(socket_path: &str) -> String {
    let digest = Sha256::digest(socket_path.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("tmux_ep_{hex}")
}

fn compute_snapshot_id(object_generation: &str, captured_source: &str, text: &str) -> String {
    // The `\x1f` domain separator below never crosses the tmux CLI boundary: it only
    // separates the hashed components locally, so it stays C0 to keep every
    // previously emitted `snapshot_id` byte-identical.
    let mut hasher = Sha256::new();
    hasher.update(object_generation.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(captured_source.as_bytes());
    hasher.update(b"\x1f");
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("tmux_snap_{hex}")
}

fn parse_probe_output(raw: &str, sep: &str) -> Result<(u64, u64, String), TmuxError> {
    if raw.contains('\0') {
        return Err(TmuxError::new(
            "ambiguous_format",
            "tmux probe output contained NUL byte",
        ));
    }
    // Strip exactly one trailing newline, like `parse_list_panes_output` and
    // `parse_atomic_capture_output` do. Stripping every trailing LF would accept a
    // multi-line probe (`...3.4\n\n`) as a single record instead of failing closed.
    let line = raw.strip_suffix('\n').unwrap_or(raw);
    if line.contains('\n') || line.contains('\r') {
        return Err(TmuxError::new(
            "ambiguous_format",
            "tmux probe output contained unexpected line breaks",
        ));
    }
    // A printable-ASCII delimiter must never reach this parser with a control byte in
    // the output (tmux versions below 3.5 escape or sanitize them).
    if line.chars().any(char::is_control) {
        return Err(TmuxError::new(
            "ambiguous_format",
            "tmux probe output contained control characters",
        ));
    }
    let parts: Vec<&str> = line.split(sep).collect();
    if parts.len() != 3 {
        return Err(TmuxError::new(
            "ambiguous_format",
            format!("tmux probe expected 3 fields, got {}", parts.len()),
        ));
    }
    let pid = parts[0]
        .parse::<u64>()
        .map_err(|_| TmuxError::new("parse_error", "invalid tmux server pid"))?;
    let start_time = parts[1]
        .parse::<u64>()
        .map_err(|_| TmuxError::new("parse_error", "invalid tmux server start_time"))?;
    let version = parts[2].trim();
    if version.is_empty() || version.chars().any(char::is_control) {
        return Err(TmuxError::new("parse_error", "invalid tmux server version"));
    }
    Ok((pid, start_time, version.to_owned()))
}

pub(crate) fn parse_tmux_version(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    let version_part = trimmed.strip_prefix("next-").unwrap_or(trimmed);
    let (major_str, rest) = version_part.split_once('.')?;
    let major = major_str.parse::<u32>().ok()?;
    let minor_digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if minor_digits.is_empty() {
        return None;
    }
    let minor = minor_digits.parse::<u32>().ok()?;
    Some((major, minor))
}

fn parse_list_panes_output(raw: &str, sep: &str) -> Result<Vec<RawTmuxPaneRow>, TmuxError> {
    if raw.contains('\0') {
        return Err(TmuxError::new(
            "ambiguous_format",
            "tmux list-panes output contained NUL byte",
        ));
    }
    let trimmed = raw.strip_suffix('\n').unwrap_or(raw);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for line in trimmed.split('\n') {
        if line.contains('\r') {
            return Err(TmuxError::new(
                "ambiguous_format",
                "tmux list-panes record contained carriage return",
            ));
        }
        let fields: Vec<&str> = line.split(sep).collect();
        if fields.len() != LIST_PANES_FIELD_COUNT {
            return Err(TmuxError::new(
                "ambiguous_format",
                format!(
                    "tmux list-panes record expected {LIST_PANES_FIELD_COUNT} fields, got {} (possible reserved separator in pane metadata)",
                    fields.len()
                ),
            ));
        }
        let session_id = validate_prefixed_id(fields[0], '$', "session_id")?;
        let session_name = validate_control_free_field(fields[1], "session_name")?;
        let window_id = validate_prefixed_id(fields[2], '@', "window_id")?;
        let window_index = parse_u64_field(fields[3], "window_index")?;
        let window_name = validate_control_free_field(fields[4], "window_name")?;
        let window_linked = parse_bool_flag(fields[5], "window_linked")?;
        let pane_id = validate_prefixed_id(fields[6], '%', "pane_id")?;
        let pane_index = parse_u64_field(fields[7], "pane_index")?;
        let pane_pid = parse_u64_field(fields[8], "pane_pid")?;
        let pane_dead = parse_bool_flag(fields[9], "pane_dead")?;
        let pane_dead_status = if fields[10].is_empty() {
            None
        } else {
            Some(fields[10].parse::<i32>().map_err(|_| {
                TmuxError::new("parse_error", "invalid pane_dead_status in tmux output")
            })?)
        };
        let pane_width = parse_u64_field(fields[11], "pane_width")?;
        let pane_height = parse_u64_field(fields[12], "pane_height")?;
        let pane_current_command = validate_control_free_field(fields[13], "pane_current_command")?;
        let pane_current_path = validate_control_free_field(fields[14], "pane_current_path")?;
        let pane_title = validate_control_free_field(fields[15], "pane_title")?;
        let alternate_on = parse_bool_flag(fields[16], "alternate_on")?;
        let history_size = usize::try_from(parse_u64_field(fields[17], "history_size")?)
            .map_err(|_| TmuxError::new("parse_error", "history_size out of range"))?;
        let history_limit = usize::try_from(parse_u64_field(fields[18], "history_limit")?)
            .map_err(|_| TmuxError::new("parse_error", "history_limit out of range"))?;

        rows.push(RawTmuxPaneRow {
            session_id,
            session_name,
            window_id,
            window_index,
            window_name,
            window_linked,
            pane_id,
            pane_index,
            pane_pid,
            pane_dead,
            pane_dead_status,
            pane_width,
            pane_height,
            pane_current_command,
            pane_current_path,
            pane_title,
            alternate_on,
            history_size,
            history_limit,
        });
    }
    Ok(rows)
}

fn deduplicate_panes(rows: Vec<RawTmuxPaneRow>) -> Result<Vec<TmuxPane>, TmuxError> {
    let mut by_pane_num: BTreeMap<u64, TmuxPane> = BTreeMap::new();
    for row in rows {
        let pane_num = row.pane_id[1..]
            .parse::<u64>()
            .map_err(|_| TmuxError::new("parse_error", "invalid numeric pane_id"))?;
        let location = TmuxPaneLocation {
            session_id: row.session_id,
            session_name: row.session_name,
            window_id: row.window_id,
            window_index: row.window_index,
            window_name: row.window_name,
            window_linked: row.window_linked,
            pane_index: row.pane_index,
        };
        if let Some(existing) = by_pane_num.get_mut(&pane_num) {
            if existing.pane_pid != row.pane_pid {
                return Err(TmuxError::new(
                    "ambiguous_format",
                    format!(
                        "conflicting pane_pid for duplicate pane_id '{}'",
                        row.pane_id
                    ),
                ));
            }
            if !existing.locations.contains(&location) {
                existing.locations.push(location);
            }
        } else {
            by_pane_num.insert(
                pane_num,
                TmuxPane {
                    pane_id: row.pane_id,
                    pane_pid: row.pane_pid,
                    pane_dead: row.pane_dead,
                    pane_dead_status: row.pane_dead_status,
                    pane_width: row.pane_width,
                    pane_height: row.pane_height,
                    pane_current_command: row.pane_current_command,
                    pane_current_path: row.pane_current_path,
                    pane_title: row.pane_title,
                    alternate_on: row.alternate_on,
                    history_size: row.history_size,
                    history_limit: row.history_limit,
                    locations: vec![location],
                },
            );
        }
    }

    let mut panes: Vec<TmuxPane> = by_pane_num.into_values().collect();
    for pane in &mut panes {
        pane.locations.sort_by(|a, b| {
            let a_sid = a.session_id[1..].parse::<u64>().unwrap_or(u64::MAX);
            let b_sid = b.session_id[1..].parse::<u64>().unwrap_or(u64::MAX);
            (a_sid, a.window_index, a.pane_index).cmp(&(b_sid, b.window_index, b.pane_index))
        });
    }
    Ok(panes)
}

fn validate_prefixed_id(value: &str, prefix: char, label: &str) -> Result<String, TmuxError> {
    let Some(rest) = value.strip_prefix(prefix) else {
        return Err(TmuxError::new(
            "ambiguous_format",
            format!("tmux {label} must start with '{prefix}'"),
        ));
    };
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TmuxError::new(
            "ambiguous_format",
            format!("tmux {label} must be '{prefix}<digits>'"),
        ));
    }
    Ok(value.to_owned())
}

fn validate_control_free_field(value: &str, label: &str) -> Result<String, TmuxError> {
    if value.chars().any(char::is_control) {
        return Err(TmuxError::new(
            "ambiguous_format",
            format!("tmux field '{label}' contained reserved control characters"),
        ));
    }
    Ok(value.to_owned())
}

fn parse_u64_field(value: &str, label: &str) -> Result<u64, TmuxError> {
    value
        .parse::<u64>()
        .map_err(|_| TmuxError::new("parse_error", format!("invalid tmux {label} '{value}'")))
}

fn parse_bool_flag(value: &str, label: &str) -> Result<bool, TmuxError> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(TmuxError::new(
            "ambiguous_format",
            format!("invalid tmux boolean flag {label} '{value}'"),
        )),
    }
}

fn is_valid_selector_session_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(ch, ':' | '.' | '%' | '$' | '@' | '/' | '|')
        })
}

pub(crate) fn parse_tmux_target(raw: &str) -> Result<TmuxTargetSelector, TmuxError> {
    if raw.chars().any(char::is_control) {
        return Err(TmuxError::new(
            "invalid_target",
            "target must not contain control characters",
        ));
    }
    let Some(rest) = raw.strip_prefix("tmux:") else {
        return Err(TmuxError::new(
            "invalid_target",
            "target must start with 'tmux:' (e.g. 'tmux:%0' or 'tmux:<session>:<window>.<pane>')",
        ));
    };
    if let Some(digits) = rest.strip_prefix('%') {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(TmuxError::new(
                "invalid_target",
                "canonical tmux pane target must have the form 'tmux:%<digits>'",
            ));
        }
        return Ok(TmuxTargetSelector::PaneId(rest.to_owned()));
    }
    let Some((session_name, window_pane)) = rest.split_once(':') else {
        return Err(TmuxError::new(
            "invalid_target",
            "human tmux selector must have the form 'tmux:<session>:<window_index>.<pane_index>'",
        ));
    };
    if !is_valid_selector_session_name(session_name) {
        return Err(TmuxError::new(
            "invalid_target",
            "session name in selector contains reserved characters; use canonical 'tmux:%<pane_id>' or 'terminal_ref'",
        ));
    }
    let Some((window_str, pane_str)) = window_pane.split_once('.') else {
        return Err(TmuxError::new(
            "invalid_target",
            "human tmux selector must specify '<window_index>.<pane_index>'",
        ));
    };
    if window_str.is_empty()
        || pane_str.is_empty()
        || !window_str.bytes().all(|b| b.is_ascii_digit())
        || !pane_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(TmuxError::new(
            "invalid_target",
            "window_index and pane_index in tmux selector must be non-negative integers",
        ));
    }
    let window_index = window_str
        .parse::<u64>()
        .map_err(|_| TmuxError::new("invalid_target", "window_index out of range"))?;
    let pane_index = pane_str
        .parse::<u64>()
        .map_err(|_| TmuxError::new("invalid_target", "pane_index out of range"))?;
    Ok(TmuxTargetSelector::SessionWindowPane {
        session_name: session_name.to_owned(),
        window_index,
        pane_index,
    })
}

pub(crate) fn parse_terminal_ref(raw: &str) -> Result<ParsedTerminalRef, TmuxError> {
    if raw.chars().any(char::is_control) {
        return Err(TmuxError::new(
            "invalid_target",
            "terminal_ref must not contain control characters",
        ));
    }
    let parts: Vec<&str> = raw.split('|').collect();
    if parts.len() != 6 || parts[0] != "tmux_ref_v1" {
        return Err(TmuxError::new(
            "invalid_target",
            "malformed tmux terminal_ref",
        ));
    }
    validate_terminal_endpoint_alias(parts[1], "terminals.tmux")
        .map_err(|msg| TmuxError::new("invalid_target", msg))?;
    if !parts[2].starts_with("tmux_ep_") || parts[2].len() <= "tmux_ep_".len() {
        return Err(TmuxError::new(
            "invalid_target",
            "malformed endpoint_identity in terminal_ref",
        ));
    }
    if !parts[3].starts_with("tmuxgen_") || parts[3].len() <= "tmuxgen_".len() {
        return Err(TmuxError::new(
            "invalid_target",
            "malformed endpoint_generation in terminal_ref",
        ));
    }
    let pane_id = validate_prefixed_id(parts[4], '%', "pane_id")
        .map_err(|_| TmuxError::new("invalid_target", "malformed pane_id in terminal_ref"))?;
    let pane_pid = parts[5]
        .parse::<u64>()
        .map_err(|_| TmuxError::new("invalid_target", "malformed pane_pid in terminal_ref"))?;
    Ok(ParsedTerminalRef {
        backend_instance: parts[1].to_owned(),
        endpoint_identity: parts[2].to_owned(),
        endpoint_generation: parts[3].to_owned(),
        pane_id,
        pane_pid,
    })
}

/// Strip ANSI CSI/OSC/DCS/ESC sequences and non-whitespace control chars over
/// `Vec<char>` so multi-byte UTF-8 characters following ESC never slice mid-character.
pub(crate) fn sanitize_terminal_plain_text(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\x1b' {
            i += 1;
            if i >= chars.len() {
                break;
            }
            match chars[i] {
                '[' => {
                    // CSI: ESC [ params intermediates final('@'..='~')
                    i += 1;
                    while i < chars.len() && !('@'..='~').contains(&chars[i]) {
                        i += 1;
                    }
                    if i < chars.len() {
                        i += 1;
                    }
                }
                ']' => {
                    // OSC: ESC ] ... (BEL | ESC \)
                    i += 1;
                    while i < chars.len() {
                        if chars[i] == '\x07' {
                            i += 1;
                            break;
                        }
                        if chars[i] == '\x1b' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                'P' | 'X' | '^' | '_' => {
                    // DCS / SOS / PM / APC terminated by ST (ESC \)
                    i += 1;
                    while i < chars.len() {
                        if chars[i] == '\x1b' && i + 1 < chars.len() && chars[i + 1] == '\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                next => {
                    // Two-char escape sequence: drop ASCII final byte, preserve non-ASCII
                    // text if an ESC was stray before a multi-byte UTF-8 character.
                    if next.is_ascii() {
                        i += 1;
                    }
                }
            }
            continue;
        }
        if ch == '\r' {
            i += 1;
            continue;
        }
        if ch == '\n' || ch == '\t' {
            out.push(ch);
            i += 1;
            continue;
        }
        if !ch.is_control() {
            out.push(ch);
        }
        i += 1;
    }
    out
}

fn apply_line_and_byte_bounds(
    plain: &str,
    max_lines: usize,
    max_bytes: usize,
) -> (String, bool, bool) {
    let trimmed = plain.strip_suffix('\n').unwrap_or(plain);
    let mut line_truncated = false;
    let line_bounded = if trimmed.is_empty() {
        String::new()
    } else {
        let all_lines: Vec<&str> = trimmed.split('\n').collect();
        if all_lines.len() > max_lines {
            line_truncated = true;
            all_lines[all_lines.len() - max_lines..].join("\n")
        } else {
            trimmed.to_owned()
        }
    };

    if line_bounded.len() <= max_bytes {
        return (line_bounded, line_truncated, false);
    }

    let start = line_bounded.len() - max_bytes;
    let mut boundary = start;
    while boundary < line_bounded.len() && !line_bounded.is_char_boundary(boundary) {
        boundary += 1;
    }
    (line_bounded[boundary..].to_owned(), line_truncated, true)
}

fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.split('\n').count()
    }
}

pub(crate) fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

pub(crate) struct LiteralMatch {
    pub(crate) line_number: usize,
    pub(crate) column: usize,
    pub(crate) line: String,
}

pub(crate) fn search_literal_lines(
    text: &str,
    query: &str,
    case_sensitive: bool,
) -> Vec<LiteralMatch> {
    if text.is_empty() || query.is_empty() {
        return Vec::new();
    }
    let needle_folded = if case_sensitive {
        None
    } else {
        Some(query.to_lowercase())
    };
    let mut results = Vec::new();
    for (idx, line) in text.split('\n').enumerate() {
        let column = if let Some(needle) = needle_folded.as_deref() {
            line.to_lowercase().find(needle)
        } else {
            line.find(query)
        };
        if let Some(column) = column {
            results.push(LiteralMatch {
                line_number: idx + 1,
                column,
                line: line.to_owned(),
            });
        }
    }
    results
}

pub(crate) fn validate_params_object<'a>(
    params: &'a Value,
    allowed_keys: &[&str],
) -> Result<&'a Map<String, Value>, TmuxError> {
    let Some(object) = params.as_object() else {
        return Err(TmuxError::new(
            "invalid_params",
            "params must be a JSON object",
        ));
    };
    for key in object.keys() {
        if !allowed_keys.contains(&key.as_str()) {
            return Err(TmuxError::new(
                "invalid_params",
                format!("unknown parameter '{key}'"),
            ));
        }
    }
    Ok(object)
}

pub(crate) fn reject_cross_machine(object: &Map<String, Value>) -> Result<(), TmuxError> {
    match object.get("machine") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(()),
        Some(Value::String(_)) => Err(TmuxError::new(
            "cross_machine_unsupported",
            "tmux read-only slice 1 only supports local registered sockets; cross-machine routing is rejected",
        )),
        Some(_) => Err(TmuxError::new(
            "invalid_params",
            "'machine' must be a string or null",
        )),
    }
}

pub(crate) fn optional_endpoint_alias(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Option<String>, TmuxError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(TmuxError::new(
                    "invalid_params",
                    format!("'{field}' must not be empty"),
                ));
            }
            validate_terminal_endpoint_alias(trimmed, "terminals.tmux")
                .map_err(|msg| TmuxError::new("invalid_params", msg))?;
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(TmuxError::new(
            "invalid_params",
            format!("'{field}' must be a string"),
        )),
    }
}

pub(crate) fn optional_non_empty_string(
    object: &Map<String, Value>,
    field: &str,
    max_len: usize,
) -> Result<Option<String>, TmuxError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            if value.is_empty() || value.len() > max_len || value.chars().any(char::is_control) {
                return Err(TmuxError::new(
                    "invalid_params",
                    format!(
                        "'{field}' must be a non-empty control-free string (max {max_len} bytes)"
                    ),
                ));
            }
            Ok(Some(value.clone()))
        }
        Some(_) => Err(TmuxError::new(
            "invalid_params",
            format!("'{field}' must be a string"),
        )),
    }
}

pub(crate) fn required_search_query(object: &Map<String, Value>) -> Result<String, TmuxError> {
    match object.get("query") {
        Some(Value::String(value)) => {
            if value.is_empty() || value.len() > SEARCH_MAX_QUERY_BYTES || value.contains('\0') {
                return Err(TmuxError::new(
                    "invalid_params",
                    format!(
                        "'query' must be a non-empty NUL-free string (max {SEARCH_MAX_QUERY_BYTES} bytes)"
                    ),
                ));
            }
            Ok(value.clone())
        }
        _ => Err(TmuxError::new(
            "invalid_params",
            "'query' is required and must be a non-empty string",
        )),
    }
}

pub(crate) fn optional_bool(
    object: &Map<String, Value>,
    field: &str,
    default: bool,
) -> Result<bool, TmuxError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(TmuxError::new(
            "invalid_params",
            format!("'{field}' must be a boolean"),
        )),
    }
}

pub(crate) fn optional_read_source(object: &Map<String, Value>) -> Result<ReadSource, TmuxError> {
    match object.get("source") {
        None | Some(Value::Null) => Ok(ReadSource::Visible),
        Some(Value::String(value)) => match value.as_str() {
            "visible" => Ok(ReadSource::Visible),
            "history" => Ok(ReadSource::History),
            _ => Err(TmuxError::new(
                "invalid_params",
                "'source' must be 'visible' or 'history'",
            )),
        },
        Some(_) => Err(TmuxError::new(
            "invalid_params",
            "'source' must be 'visible' or 'history'",
        )),
    }
}

pub(crate) fn optional_usize_in_range(
    object: &Map<String, Value>,
    field: &str,
    min: usize,
    max: usize,
    default: usize,
) -> Result<usize, TmuxError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(TmuxError::new(
                "invalid_params",
                format!("'{field}' must be an integer in {min}..={max}"),
            )),
        },
    }
}

// ---------------------------------------------------------------------------
// Managed tmux write path (slice B7: receipt-gated run / send / keys / kill)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub(crate) struct TmuxCreationReceipt {
    pub(crate) schema_version: u32,
    pub(crate) op_id: String,
    pub(crate) source: String,
    pub(crate) backend_instance: String,
    pub(crate) endpoint_identity: String,
    pub(crate) endpoint_generation: String,
    pub(crate) server_pid: u64,
    pub(crate) server_start_time: u64,
    pub(crate) socket_dev: u64,
    pub(crate) socket_ino: u64,
    pub(crate) session_id: String,
    pub(crate) window_id: String,
    pub(crate) pane_id: String,
    pub(crate) pane_pid: u64,
    pub(crate) created_session: bool,
    pub(crate) cwd: String,
    pub(crate) recorded_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq)]
struct TmuxSpawnGapRecord {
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

#[derive(Debug, Clone, Eq, PartialEq)]
struct CreatedTmuxPane {
    server_pid: u64,
    server_start_time: u64,
    session_id: String,
    window_id: String,
    pane_id: String,
    pane_pid: u64,
    pane_dead: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum AtomicWriteOutcome {
    Delivered,
    TargetChanged,
    Unknown,
}

#[cfg(unix)]
struct ResolvedOwnedTmuxPane {
    probe: EndpointProbe,
    pane: TmuxPane,
    receipt: TmuxCreationReceipt,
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

fn generate_tmux_run_op_id() -> Result<String, TmuxError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| {
        TmuxError::new(
            "rng_failed",
            format!("failed to generate tmux creation op_id: {error}"),
        )
    })?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("tmux_run_{hex}"))
}

fn tmux_receipt_row_id(op_id: &str) -> String {
    format!("tmux_receipt:{op_id}")
}

fn tmux_gap_row_id(op_id: &str) -> String {
    format!("tmux_run_gap:{op_id}")
}

fn find_active_creation_receipts_for_pane(
    store: &StateStore,
    endpoint_identity: &str,
    pane_id: &str,
) -> Result<Vec<TmuxCreationReceipt>, String> {
    let rows = store.operation_ledgers_by_phase(TMUX_CREATION_RECEIPT_KIND, "active")?;
    let mut matched = Vec::new();
    for row in rows {
        let Some(raw) = row.result_json.as_deref() else {
            continue;
        };
        let Ok(receipt) = serde_json::from_str::<TmuxCreationReceipt>(raw) else {
            continue;
        };
        if receipt.endpoint_identity == endpoint_identity && receipt.pane_id == pane_id {
            matched.push(receipt);
        }
    }
    Ok(matched)
}

fn mark_creation_receipt_reclaimed(
    store: &mut StateStore,
    receipt: &TmuxCreationReceipt,
) -> Result<(), String> {
    let encoded = serde_json::to_string(receipt)
        .map_err(|error| format!("cannot encode reclaimed tmux creation receipt: {error}"))?;
    let row_id = tmux_receipt_row_id(&receipt.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: TMUX_CREATION_RECEIPT_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "reclaimed",
        state: "reclaimed",
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn reserve_tmux_run_gap(store: &mut StateStore, gap: &TmuxSpawnGapRecord) -> Result<(), String> {
    let encoded = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode tmux launch reservation: {error}"))?;
    let row_id = tmux_gap_row_id(&gap.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: TMUX_SPAWN_GAP_KIND,
        idempotency_key: None,
        request_hash: None,
        phase: "pending",
        state: "reserved",
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn update_tmux_run_gap(
    store: &mut StateStore,
    gap: &TmuxSpawnGapRecord,
    phase: &str,
    state: &str,
) -> Result<(), String> {
    let encoded = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode tmux launch reservation update: {error}"))?;
    let row_id = tmux_gap_row_id(&gap.op_id);
    store.put_operation_ledger(OperationLedgerInput {
        op_id: &row_id,
        kind: TMUX_SPAWN_GAP_KIND,
        idempotency_key: None,
        request_hash: None,
        phase,
        state,
        result_json: &encoded,
        now_ms: now_epoch_ms_i64(),
        expires_at: None,
    })
}

fn commit_tmux_run_receipt_atomic(
    store: &mut StateStore,
    receipt: &TmuxCreationReceipt,
    gap: &TmuxSpawnGapRecord,
) -> Result<(), String> {
    let receipt_json = serde_json::to_string(receipt)
        .map_err(|error| format!("cannot encode tmux creation receipt: {error}"))?;
    let gap_json = serde_json::to_string(gap)
        .map_err(|error| format!("cannot encode tmux launch reservation update: {error}"))?;
    let receipt_id = tmux_receipt_row_id(&receipt.op_id);
    let gap_id = tmux_gap_row_id(&gap.op_id);
    let now = now_epoch_ms_i64();
    store.put_operation_ledgers_atomic(&[
        OperationLedgerInput {
            op_id: &receipt_id,
            kind: TMUX_CREATION_RECEIPT_KIND,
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
            kind: TMUX_SPAWN_GAP_KIND,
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

fn check_readonly_guard(action: &str) -> Result<(), TmuxError> {
    crate::mutation::check_global(action).map_err(|refusal| {
        TmuxError::new(
            "readonly_mode",
            refusal
                .get("hint")
                .and_then(Value::as_str)
                .unwrap_or("all mutating operations are disabled"),
        )
    })
}

fn validate_write_allowed_keys(
    object: &Map<String, Value>,
    allowed: &[&str],
    method: &str,
) -> Result<(), TmuxError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(TmuxError::new(
                "invalid_params",
                format!("{method} does not accept parameter '{key}' for tmux"),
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
) -> Result<(), TmuxError> {
    match object.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(()),
        Some(Value::Bool(true)) => Err(TmuxError::new("invalid_params", true_message)),
        Some(_) => Err(TmuxError::new(
            "invalid_params",
            format!("{method} '{key}' must be false or omitted"),
        )),
    }
}

fn validate_tmux_run_argv(object: &Map<String, Value>) -> Result<Vec<String>, TmuxError> {
    let Some(items) = object.get("argv").and_then(Value::as_array) else {
        return Err(TmuxError::new(
            "invalid_params",
            "herdr_mcp.terminal.run requires a non-empty 'argv' string array",
        ));
    };
    if items.is_empty() || items.len() > TMUX_RUN_MAX_ARGV_ITEMS {
        return Err(TmuxError::new(
            "invalid_params",
            format!("herdr_mcp.terminal.run 'argv' must have 1..={TMUX_RUN_MAX_ARGV_ITEMS} items"),
        ));
    }
    let mut argv = Vec::with_capacity(items.len());
    let mut total_bytes = 0usize;
    for (idx, item) in items.iter().enumerate() {
        let Some(arg) = item.as_str() else {
            return Err(TmuxError::new(
                "invalid_params",
                "every 'argv' entry must be a string",
            ));
        };
        if idx == 0 && arg.trim().is_empty() {
            return Err(TmuxError::new(
                "invalid_params",
                "'argv[0]' must be a non-empty executable",
            ));
        }
        if arg.contains('\0') {
            return Err(TmuxError::new(
                "invalid_params",
                "'argv' entries must not contain NUL bytes",
            ));
        }
        if arg.len() > TMUX_RUN_MAX_ARG_BYTES {
            return Err(TmuxError::new(
                "invalid_params",
                format!("'argv' entry exceeds {TMUX_RUN_MAX_ARG_BYTES} bytes"),
            ));
        }
        total_bytes = total_bytes.saturating_add(arg.len());
        if total_bytes > TMUX_RUN_MAX_TOTAL_ARGV_BYTES {
            return Err(TmuxError::new(
                "invalid_params",
                format!("total 'argv' size exceeds {TMUX_RUN_MAX_TOTAL_ARGV_BYTES} bytes"),
            ));
        }
        argv.push(arg.to_owned());
    }
    // Single-argument `tmux new-session/new-window` passes the string to `/bin/sh -c`,
    // so we wrap 1-arg commands with `/usr/bin/env -- <argv[0]>`. Reject `=` here so
    // BSD/macOS `env` can never treat `argv[0]` as an environment assignment.
    if argv.len() == 1 && argv[0].contains('=') {
        return Err(TmuxError::new(
            "invalid_params",
            "single-element 'argv[0]' must not contain '='",
        ));
    }
    Ok(argv)
}

/// Builds the argument vector passed after `--` to `tmux new-session`/`new-window`.
///
/// tmux passes a 1-element command to `/bin/sh -c` and uses `execvp` directly only
/// when 2+ arguments are given. Wrapping a 1-element argv in `["/usr/bin/env", "--", argv[0]]`
/// forces direct `execvp` with zero shell interpretation while keeping `pane_pid` identical.
fn build_tmux_run_exec_argv(argv: &[String]) -> Vec<&str> {
    if argv.len() == 1 {
        vec!["/usr/bin/env", "--", argv[0].as_str()]
    } else {
        argv.iter().map(String::as_str).collect()
    }
}

fn validate_tmux_run_name(raw: &str) -> Result<String, TmuxError> {
    if raw.is_empty()
        || raw.len() > TMUX_RUN_MAX_NAME_BYTES
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(TmuxError::new(
            "invalid_params",
            format!(
                "herdr_mcp.terminal.run 'name' must match [A-Za-z0-9_-]{{1,{TMUX_RUN_MAX_NAME_BYTES}}}"
            ),
        ));
    }
    Ok(raw.to_owned())
}

fn validate_tmux_send_text(raw: &str) -> Result<(), TmuxError> {
    if raw.is_empty() {
        return Err(TmuxError::new(
            "invalid_params",
            "herdr_mcp.terminal.send 'text' must not be empty",
        ));
    }
    if raw.len() > TMUX_SEND_MAX_BYTES {
        return Err(TmuxError::new(
            "invalid_params",
            format!(
                "herdr_mcp.terminal.send 'text' exceeds tmux single-command limit of {TMUX_SEND_MAX_BYTES} bytes"
            ),
        ));
    }
    if raw.contains('\0') {
        return Err(TmuxError::new(
            "invalid_params",
            "herdr_mcp.terminal.send 'text' must not contain NUL bytes",
        ));
    }
    // Reject CR/LF and all other control characters (except horizontal tab) so literal
    // text send can never smuggle an implicit Enter/submit or terminal escape sequence.
    if raw.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err(TmuxError::new(
            "invalid_params",
            "herdr_mcp.terminal.send on tmux accepts literal text without control or newline characters; use herdr_mcp.terminal.keys with allow_submit=true for Enter",
        ));
    }
    Ok(())
}

/// Single-quotes a literal string for tmux's `cmd-parse` command parser inside `if-shell -F`.
fn tmux_single_quote(raw: &str) -> String {
    let mut quoted = String::with_capacity(raw.len() + 2);
    quoted.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn map_tmux_named_key(lower: &str) -> Option<&'static str> {
    match lower {
        "enter" | "return" => Some("Enter"),
        "kp_enter" => Some("KPEnter"),
        "esc" | "escape" => Some("Escape"),
        "tab" => Some("Tab"),
        "backtab" => Some("BTab"),
        "space" => Some("Space"),
        "backspace" | "bs" => Some("BSpace"),
        "delete" | "del" => Some("DC"),
        "insert" | "ins" => Some("IC"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "pageup" | "pgup" => Some("PPage"),
        "pagedown" | "pgdn" => Some("NPage"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "f1" => Some("F1"),
        "f2" => Some("F2"),
        "f3" => Some("F3"),
        "f4" => Some("F4"),
        "f5" => Some("F5"),
        "f6" => Some("F6"),
        "f7" => Some("F7"),
        "f8" => Some("F8"),
        "f9" => Some("F9"),
        "f10" => Some("F10"),
        "f11" => Some("F11"),
        "f12" => Some("F12"),
        _ => None,
    }
}

fn is_single_printable_ascii(token: &str) -> bool {
    let mut chars = token.chars();
    let Some(ch) = chars.next() else {
        return false;
    };
    chars.next().is_none() && ch.is_ascii_graphic()
}

fn is_submit_key_token(raw: &str) -> bool {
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

fn is_interrupt_key_token(raw: &str) -> bool {
    matches!(
        raw.to_ascii_lowercase().as_str(),
        "ctrl+c" | "ctrl+d" | "ctrl+z" | "ctrl+\\"
    )
}

fn map_key_token_to_tmux(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > TMUX_KEYS_MAX_TOKEN_BYTES
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    if is_single_printable_ascii(raw) {
        return Some(raw.to_owned());
    }
    let lower = raw.to_ascii_lowercase();
    if let Some(named) = map_tmux_named_key(&lower) {
        return Some(named.to_owned());
    }
    let (prefix, base) = lower.rsplit_once('+')?;
    let tmux_base = if let Some(named) = map_tmux_named_key(base) {
        named.to_owned()
    } else if is_single_printable_ascii(base) {
        base.to_owned()
    } else {
        return None;
    };
    let mut seen = HashSet::new();
    let mut has_ctrl = false;
    let mut has_meta = false;
    let mut has_shift = false;
    for modifier in prefix.split('+') {
        let canonical = match modifier {
            "ctrl" => {
                has_ctrl = true;
                "ctrl"
            }
            "alt" | "meta" => {
                has_meta = true;
                "meta"
            }
            "shift" => {
                has_shift = true;
                "shift"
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
    let mut out = String::new();
    if has_ctrl {
        out.push_str("C-");
    }
    if has_meta {
        out.push_str("M-");
    }
    if has_shift {
        out.push_str("S-");
    }
    out.push_str(&tmux_base);
    Some(out)
}

fn validate_and_map_tmux_keys(
    object: &Map<String, Value>,
    allow_submit: bool,
    allow_interrupt: bool,
) -> Result<Vec<String>, TmuxError> {
    let Some(items) = object.get("keys").and_then(Value::as_array) else {
        return Err(TmuxError::new(
            "invalid_params",
            "herdr_mcp.terminal.keys requires a non-empty 'keys' string array",
        ));
    };
    if items.is_empty() || items.len() > TMUX_KEYS_MAX_ITEMS {
        return Err(TmuxError::new(
            "invalid_params",
            format!("herdr_mcp.terminal.keys 'keys' must have 1..={TMUX_KEYS_MAX_ITEMS} entries"),
        ));
    }
    let mut mapped = Vec::with_capacity(items.len());
    for item in items {
        let Some(token) = item.as_str() else {
            return Err(TmuxError::new(
                "invalid_params",
                "every entry in 'keys' must be a string",
            ));
        };
        let Some(tmux_key) = map_key_token_to_tmux(token) else {
            return Err(TmuxError::new(
                "invalid_params",
                format!("unsupported or malformed tmux key token '{token}'"),
            ));
        };
        if is_submit_key_token(token) && !allow_submit {
            return Err(TmuxError::new(
                "submit_key_authorization_required",
                format!(
                    "submit key '{token}' requires explicit allow_submit=true on herdr_mcp.terminal.keys"
                ),
            ));
        }
        if is_interrupt_key_token(token) && !allow_interrupt {
            return Err(TmuxError::new(
                "interrupt_key_authorization_required",
                format!(
                    "interrupt key '{token}' requires explicit allow_interrupt=true on herdr_mcp.terminal.keys"
                ),
            ));
        }
        mapped.push(tmux_key);
    }
    Ok(mapped)
}

fn parse_run_created_output(raw: &str, sep: &str) -> Result<CreatedTmuxPane, TmuxError> {
    if raw.contains('\0') {
        return Err(TmuxError::unknown(
            "ambiguous_format",
            "tmux run output contained NUL byte; delivery is unknown",
        ));
    }
    let line = raw.strip_suffix('\n').unwrap_or(raw);
    if line.is_empty() || line.contains('\n') || line.contains('\r') {
        return Err(TmuxError::unknown(
            "ambiguous_format",
            "tmux run output contained unexpected line breaks; delivery is unknown",
        ));
    }
    if line.chars().any(char::is_control) {
        return Err(TmuxError::unknown(
            "ambiguous_format",
            "tmux run output contained control characters; delivery is unknown",
        ));
    }
    let parts: Vec<&str> = line.split(sep).collect();
    if parts.len() != RUN_CREATED_FIELD_COUNT {
        return Err(TmuxError::unknown(
            "ambiguous_format",
            format!(
                "tmux run expected {RUN_CREATED_FIELD_COUNT} fields, got {}; delivery is unknown",
                parts.len()
            ),
        ));
    }
    let parse_unknown =
        |res: Result<u64, TmuxError>| res.map_err(|err| TmuxError::unknown(err.code, err.message));
    let validate_id_unknown = |val: &str, prefix: char, label: &str| {
        validate_prefixed_id(val, prefix, label)
            .map_err(|err| TmuxError::unknown(err.code, err.message))
    };
    Ok(CreatedTmuxPane {
        server_pid: parse_unknown(parse_u64_field(parts[0], "server_pid"))?,
        server_start_time: parse_unknown(parse_u64_field(parts[1], "server_start_time"))?,
        session_id: validate_id_unknown(parts[2], '$', "session_id")?,
        window_id: validate_id_unknown(parts[3], '@', "window_id")?,
        pane_id: validate_id_unknown(parts[4], '%', "pane_id")?,
        pane_pid: parse_unknown(parse_u64_field(parts[5], "pane_pid"))?,
        pane_dead: parse_bool_flag(parts[6], "pane_dead")
            .map_err(|err| TmuxError::unknown(err.code, err.message))?,
    })
}

/// Builds the tmux format condition evaluated atomically inside `if-shell -F` in
/// the server's own command queue immediately before `send-keys` or `kill-pane`.
fn build_atomic_guard_condition(
    probe: &EndpointProbe,
    pane: &TmuxPane,
    require_alive: bool,
) -> String {
    if require_alive {
        format!(
            "#{{==:#{{pid}}_#{{start_time}}_#{{pane_id}}_#{{pane_pid}}_#{{pane_dead}},{}_{}_{}_{}_0}}",
            probe.server_pid, probe.server_start_time, pane.pane_id, pane.pane_pid
        )
    } else {
        format!(
            "#{{==:#{{pid}}_#{{start_time}}_#{{pane_id}}_#{{pane_pid}},{}_{}_{}_{}}}",
            probe.server_pid, probe.server_start_time, pane.pane_id, pane.pane_pid
        )
    }
}

fn parse_atomic_write_outcome(raw: &[u8], ok_tag: &str, mismatch_tag: &str) -> AtomicWriteOutcome {
    let Ok(text) = std::str::from_utf8(raw) else {
        return AtomicWriteOutcome::Unknown;
    };
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed == ok_tag {
        AtomicWriteOutcome::Delivered
    } else if trimmed == mismatch_tag {
        AtomicWriteOutcome::TargetChanged
    } else {
        AtomicWriteOutcome::Unknown
    }
}

#[cfg(unix)]
fn run_tmux_write(
    tmux_bin: &Path,
    socket_path: &Path,
    subcommand_args: &[&str],
    stdout_cap_bytes: usize,
    deadline: Instant,
) -> Result<child_process::BoundedOutput, TmuxError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(TmuxError::new(
            "deadline_exceeded",
            "overall tmux write request deadline exceeded before invoking tmux",
        ));
    }
    let timeout = TMUX_CLI_TIMEOUT.min(remaining);

    let mut command = Command::new(tmux_bin);
    command.env_clear();
    for key in [
        "PATH", "HOME", "USER", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR",
    ] {
        if let Ok(value) = env::var(key) {
            command.env(key, value);
        }
    }
    // `-N` guarantees tmux NEVER starts a server when the socket is absent or dead.
    command.arg("-N").arg("-S").arg(socket_path);
    command.args(subcommand_args);

    let output = match child_process::run_bounded_output(&mut command, timeout, stdout_cap_bytes) {
        Ok(Some(output)) => output,
        Ok(None) => {
            let code = if Instant::now() >= deadline {
                "deadline_exceeded"
            } else {
                "tmux_timeout"
            };
            return Err(TmuxError::unknown(
                code,
                "tmux write command timed out; delivery is unknown (never resend blindly)",
            ));
        }
        Err(error) => {
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) {
                return Err(TmuxError::new(
                    "tmux_exec_failed",
                    format!("failed to spawn tmux executable: {error}"),
                ));
            }
            return Err(TmuxError::unknown(
                "tmux_exec_failed",
                format!("failed during tmux write execution: {error}; delivery is unknown"),
            ));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("no server running")
            || lower.contains("no such file or directory")
            || lower.contains("connection refused")
        {
            return Err(TmuxError::new(
                "tmux_server_unavailable",
                "tmux server is not running on the registered socket",
            ));
        }
        if lower.contains("duplicate session") {
            return Err(TmuxError::new(
                "duplicate_session",
                "tmux session with the requested name already exists",
            ));
        }
        if lower.contains("can't find session") {
            return Err(TmuxError::new(
                "target_not_found",
                "requested tmux session does not exist on the registered socket",
            ));
        }
        if lower.contains("can't find pane") {
            return Err(TmuxError::new(
                "stale_target",
                "managed tmux pane no longer exists on the registered socket",
            ));
        }
        if lower.contains("command too long") {
            return Err(TmuxError::new(
                "invalid_params",
                "tmux write command exceeded IPC message size limit",
            ));
        }
        return Err(TmuxError::unknown(
            "tmux_command_failed",
            format!(
                "tmux write command exited with status {}; delivery is unknown",
                output.status.code().unwrap_or(-1)
            ),
        ));
    }

    Ok(output)
}

#[cfg(unix)]
fn verify_session_exists(
    tmux_bin: &Path,
    socket_path: &Path,
    alias: &str,
    session_id: &str,
    deadline: Instant,
) -> Result<(), TmuxError> {
    let sessions_out = run_tmux_readonly(
        tmux_bin,
        socket_path,
        &["list-sessions", "-F", "#{session_id}"],
        HOOKS_STDOUT_CAP_BYTES,
        deadline,
    )?;
    if sessions_out.truncated {
        return Err(TmuxError::new(
            "output_limit_exceeded",
            "tmux list-sessions output exceeded bounded read limit",
        ));
    }
    let text = String::from_utf8(sessions_out.stdout).map_err(|_| {
        TmuxError::new(
            "parse_error",
            "tmux list-sessions returned non-UTF-8 output",
        )
    })?;
    let found = text
        .strip_suffix('\n')
        .unwrap_or(&text)
        .split('\n')
        .any(|line| line == session_id);
    if !found {
        return Err(TmuxError::new(
            "target_not_found",
            format!("tmux session '{session_id}' not found on endpoint '{alias}'"),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn resolve_owned_pane_for_write(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
    require_alive: bool,
) -> Result<ResolvedOwnedTmuxPane, TmuxError> {
    let explicit_alias = optional_endpoint_alias(object, "backend_instance")?;
    let expected_generation = optional_non_empty_string(object, "expected_generation", 256)?;
    let raw_terminal_ref = optional_non_empty_string(object, "terminal_ref", 512)?;
    let raw_target = optional_non_empty_string(object, "target", 256)?;

    if raw_terminal_ref.is_none() && raw_target.is_none() {
        return Err(TmuxError::new(
            "invalid_params",
            "requires canonical 'target' ('tmux:%<pane_id>') or 'terminal_ref'",
        ));
    }

    let parsed_ref = match raw_terminal_ref.as_deref() {
        Some(value) => Some(parse_terminal_ref(value)?),
        None => None,
    };
    let target_pane_id = match raw_target.as_deref() {
        Some(value) => match parse_tmux_target(value)? {
            TmuxTargetSelector::PaneId(pane_id) => Some(pane_id),
            TmuxTargetSelector::SessionWindowPane { .. } => {
                return Err(TmuxError::new(
                    "invalid_target",
                    "human tmux selectors are discovery-only and refused for writes; use canonical 'tmux:%<pane_id>' or 'terminal_ref'",
                ));
            }
        },
        None => None,
    };

    let alias: &str = match (&parsed_ref, explicit_alias.as_deref()) {
        (Some(tref), Some(alias)) => {
            if tref.backend_instance != alias {
                return Err(TmuxError::new(
                    "invalid_params",
                    "backend_instance conflicts with terminal_ref endpoint",
                ));
            }
            alias
        }
        (Some(tref), None) => tref.backend_instance.as_str(),
        (None, Some(alias)) => alias,
        (None, None) => match terminals.tmux.len() {
            0 => {
                return Err(TmuxError::new(
                    "endpoint_not_registered",
                    "no tmux endpoints are registered in config.terminals.tmux",
                ));
            }
            1 => terminals
                .tmux
                .keys()
                .next()
                .map(String::as_str)
                .unwrap_or_default(),
            _ => {
                return Err(TmuxError::new(
                    "ambiguous_endpoint",
                    "multiple tmux endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                ));
            }
        },
    };

    let Some(socket_path) = terminals.tmux.get(alias) else {
        return Err(TmuxError::new(
            "endpoint_not_registered",
            format!("tmux endpoint '{alias}' is not registered in config.terminals.tmux"),
        ));
    };

    let configured_identity = endpoint_identity_for_socket(socket_path);
    if let Some(tref) = parsed_ref.as_ref() {
        if tref.endpoint_identity != configured_identity {
            return Err(TmuxError::new(
                "stale_target",
                "terminal_ref endpoint_identity no longer matches registered endpoint",
            ));
        }
        if let Some(pid) = target_pane_id.as_deref()
            && pid != tref.pane_id
        {
            return Err(TmuxError::new(
                "invalid_params",
                "target conflicts with terminal_ref pane_id",
            ));
        }
    }

    let pane_id = parsed_ref
        .as_ref()
        .map(|tref| tref.pane_id.as_str())
        .or(target_pane_id.as_deref())
        .expect("pane_id resolved from terminal_ref or target");

    // Check durable creation receipts BEFORE touching tmux so existing user panes
    // fail closed offline with `creation_receipt_missing`.
    let active_receipts =
        find_active_creation_receipts_for_pane(store, &configured_identity, pane_id).map_err(
            |error| {
                TmuxError::new(
                    "state_store_unavailable",
                    format!("cannot verify tmux creation receipt: {error}"),
                )
            },
        )?;
    if active_receipts.is_empty() {
        return Err(TmuxError::new(
            "creation_receipt_missing",
            format!(
                "refusing write to tmux pane '{pane_id}' on endpoint '{alias}': no active runtime creation receipt for ({configured_identity}, {pane_id}); user panes are read-only"
            ),
        ));
    }

    let (probe, panes) = probe_and_list_endpoint_for_write(tmux_bin, alias, socket_path, deadline)?;

    if let Some(tref) = parsed_ref.as_ref()
        && probe.endpoint_generation != tref.endpoint_generation
    {
        return Err(TmuxError::new(
            "stale_target",
            "tmux server generation changed since terminal_ref was issued (server restarted or recreated)",
        ));
    }

    let receipt = active_receipts
        .into_iter()
        .find(|candidate| {
            candidate.endpoint_generation == probe.endpoint_generation
                && candidate.server_pid == probe.server_pid
                && candidate.server_start_time == probe.server_start_time
                && candidate.socket_dev == probe.socket_dev
                && candidate.socket_ino == probe.socket_ino
        })
        .ok_or_else(|| {
            TmuxError::new(
                "stale_target",
                format!(
                    "tmux endpoint '{alias}' generation changed since pane '{pane_id}' was created (server restarted or recreated)"
                ),
            )
        })?;

    let pane = panes
        .into_iter()
        .find(|pane| pane.pane_id == pane_id)
        .ok_or_else(|| {
            TmuxError::new(
                "stale_target",
                format!("managed tmux pane '{pane_id}' no longer exists on endpoint '{alias}'"),
            )
        })?;

    if pane.pane_pid != receipt.pane_pid {
        return Err(TmuxError::new(
            "stale_target",
            format!(
                "managed tmux pane '{pane_id}' process identity was replaced (expected pid {}, observed {})",
                receipt.pane_pid, pane.pane_pid
            ),
        ));
    }
    if let Some(tref) = parsed_ref.as_ref()
        && pane.pane_pid != tref.pane_pid
    {
        return Err(TmuxError::new(
            "stale_target",
            "pane process identity changed since terminal_ref was issued",
        ));
    }

    if let Some(expected) = expected_generation.as_deref() {
        let object_gen = pane.object_generation(&probe.endpoint_generation);
        if expected != probe.endpoint_generation && expected != object_gen {
            return Err(TmuxError::new(
                "stale_target",
                "expected_generation does not match the live tmux endpoint/pane generation",
            ));
        }
    }

    if require_alive && pane.pane_dead {
        return Err(TmuxError::new(
            "pane_dead",
            format!("managed tmux pane '{pane_id}' is dead; refusing write"),
        ));
    }

    Ok(ResolvedOwnedTmuxPane {
        probe,
        pane,
        receipt,
    })
}

#[cfg(unix)]
fn execute_atomic_guarded_tmux_command(
    tmux_bin: &Path,
    owned: &ResolvedOwnedTmuxPane,
    require_alive: bool,
    true_cmd: &str,
    ok_tag: &str,
    mismatch_tag: &str,
    deadline: Instant,
) -> Result<(), TmuxError> {
    if true_cmd.len() > TMUX_IF_SHELL_CMD_MAX_BYTES {
        return Err(TmuxError::new(
            "invalid_params",
            format!(
                "encoded tmux command exceeds single-invocation limit ({TMUX_IF_SHELL_CMD_MAX_BYTES} bytes)"
            ),
        ));
    }

    // Re-verify socket (dev, ino) immediately before invoking tmux.
    let (pre_dev, pre_ino) = stat_socket_dev_ino(&owned.probe.socket_path, &owned.probe.alias)?;
    if pre_dev != owned.probe.socket_dev || pre_ino != owned.probe.socket_ino {
        return Err(TmuxError::new(
            "stale_target",
            "tmux socket inode changed before write (server restarted or recreated)",
        ));
    }

    let cond = build_atomic_guard_condition(&owned.probe, &owned.pane, require_alive);
    let false_cmd = format!("display-message -p {}", tmux_single_quote(mismatch_tag));
    let output = run_tmux_write(
        tmux_bin,
        &owned.probe.socket_path,
        &[
            "if-shell",
            "-t",
            owned.pane.pane_id.as_str(),
            "-F",
            cond.as_str(),
            true_cmd,
            false_cmd.as_str(),
        ],
        WRITE_STDOUT_CAP_BYTES,
        deadline,
    )?;
    if output.truncated {
        return Err(TmuxError::unknown(
            "ambiguous_format",
            "tmux guarded write output exceeded bounded cap; delivery is unknown",
        ));
    }
    match parse_atomic_write_outcome(&output.stdout, ok_tag, mismatch_tag) {
        AtomicWriteOutcome::Delivered => Ok(()),
        AtomicWriteOutcome::TargetChanged => Err(TmuxError::new(
            "stale_target",
            format!(
                "managed tmux pane '{}' changed, died, or server restarted before write ran",
                owned.pane.pane_id
            ),
        )),
        AtomicWriteOutcome::Unknown => Err(TmuxError::unknown(
            "ambiguous_format",
            "tmux guarded write did not return an expected delivery marker; delivery is unknown",
        )),
    }
}

#[cfg(unix)]
fn generate_atomic_outcome_tags() -> Result<(String, String), TmuxError> {
    let mut nonce_bytes = [0u8; 16];
    getrandom::fill(&mut nonce_bytes).map_err(|error| {
        TmuxError::new(
            "rng_failed",
            format!("failed to generate random tmux write outcome nonce: {error}"),
        )
    })?;
    let hex: String = nonce_bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok((format!("__HM_OK_{hex}__"), format!("__HM_MM_{hex}__")))
}

/// Handles `herdr_mcp.terminal.run` on a registered local tmux socket (slice B7).
pub(crate) fn handle_run(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_RUN_METHOD;
    if let Err(err) = validate_write_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "argv",
            "cwd",
            "name",
            "session_id",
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
    if let Err(err) = reject_cross_machine(object) {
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
        "keep=true is unsupported on herdr_mcp.terminal.run for tmux",
    ) {
        return err.into_json(method);
    }

    let managed_shell = match crate::terminal_ops::parse_managed_shell_flag(object) {
        Ok(v) => v,
        Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
    };
    let agent_kind = match crate::terminal_ops::parse_and_validate_agent_kind(object) {
        Ok(v) => v,
        Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
    };
    if managed_shell && agent_kind.is_some() {
        return TmuxError::new(
            "invalid_params",
            "managed_shell=true and agent_kind cannot be combined",
        )
        .into_json(method);
    }
    let Some(raw_cwd) = object.get("cwd").and_then(Value::as_str) else {
        return TmuxError::new(
            "invalid_params",
            "herdr_mcp.terminal.run requires a non-empty directory path 'cwd'",
        )
        .into_json(method);
    };
    let canonical_cwd = match validate_core_spawn_cwd(raw_cwd) {
        Ok(path) => path,
        Err(refusal) => {
            let code = match refusal.get("code").and_then(Value::as_str) {
                Some("protected_path") => "protected_path",
                Some("path_outside_allowed_roots") => "path_outside_allowed_roots",
                _ => "invalid_params",
            };
            let message = refusal
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("invalid cwd for herdr_mcp.terminal.run");
            return TmuxError::new(code, message).into_json(method);
        }
    };
    let mut managed_spec: Option<crate::terminal_ops::ManagedShellSpec> = None;
    let argv = if managed_shell {
        if object.get("argv").is_some_and(|v| !v.is_null()) {
            return TmuxError::new(
                "invalid_params",
                "argv must be omitted when managed_shell=true",
            )
            .into_json(method);
        }
        let spec = match crate::terminal_ops::prepare_managed_shell(&canonical_cwd) {
            Ok(spec) => spec,
            Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
        };
        let argv = spec.argv.clone();
        managed_spec = Some(spec);
        argv
    } else {
        match validate_tmux_run_argv(object) {
            Ok(argv) => argv,
            Err(err) => return err.into_json(method),
        }
    };
    let name = match optional_non_empty_string(object, "name", TMUX_RUN_MAX_NAME_BYTES) {
        Ok(Some(raw)) => match validate_tmux_run_name(&raw) {
            Ok(valid) => Some(valid),
            Err(err) => return err.into_json(method),
        },
        Ok(None) => None,
        Err(err) => return err.into_json(method),
    };
    let session_id = match optional_non_empty_string(object, "session_id", 64) {
        Ok(Some(raw)) => match validate_prefixed_id(&raw, '$', "session_id") {
            Ok(valid) => Some(valid),
            Err(_) => {
                return TmuxError::new(
                    "invalid_params",
                    "tmux 'session_id' must have the canonical form '$<digits>'",
                )
                .into_json(method);
            }
        },
        Ok(None) => None,
        Err(err) => return err.into_json(method),
    };
    let expected_generation = match optional_non_empty_string(object, "expected_generation", 256) {
        Ok(val) => val,
        Err(err) => return err.into_json(method),
    };

    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (
            tmux_bin,
            alias,
            socket_path,
            store,
            argv,
            canonical_cwd,
            name,
            session_id,
            expected_generation,
            deadline,
            managed_shell,
            managed_spec,
            agent_kind,
        );
        TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let probe = match probe_endpoint_for_write(tmux_bin, alias, socket_path, deadline) {
            Ok(probe) => probe,
            Err(err) => return err.into_json(method),
        };
        if let Some(expected) = expected_generation.as_deref()
            && expected != probe.endpoint_generation
        {
            return TmuxError::new(
                "stale_target",
                "expected_generation does not match the live tmux endpoint generation",
            )
            .into_json(method);
        }
        if let Some(sid) = session_id.as_deref()
            && let Err(err) =
                verify_session_exists(tmux_bin, &probe.socket_path, alias, sid, deadline)
        {
            return err.into_json(method);
        }
        let (pre_dev, pre_ino) = match stat_socket_dev_ino(&probe.socket_path, alias) {
            Ok(pair) => pair,
            Err(err) => return err.into_json(method),
        };
        if pre_dev != probe.socket_dev || pre_ino != probe.socket_ino {
            return TmuxError::new(
                "stale_target",
                "tmux socket inode changed before terminal.run (server restarted or recreated)",
            )
            .into_json(method);
        }

        let op_id = match generate_tmux_run_op_id() {
            Ok(id) => id,
            Err(err) => return err.into_json(method),
        };
        let cwd_string = canonical_cwd.to_string_lossy().into_owned();
        let gap = TmuxSpawnGapRecord {
            schema_version: 1,
            op_id: op_id.clone(),
            backend_instance: probe.alias.clone(),
            endpoint_identity: probe.endpoint_identity.clone(),
            endpoint_generation: probe.endpoint_generation.clone(),
            session_id: session_id.clone(),
            cwd: cwd_string.clone(),
            since_ms: now_epoch_ms_u64(),
        };
        if let Err(error) = reserve_tmux_run_gap(store, &gap) {
            return TmuxError::new(
                "state_store_unavailable",
                format!("cannot persist tmux launch reservation before terminal.run: {error}"),
            )
            .into_json(method);
        }

        let field_sep = match generate_field_separator() {
            Ok(sep) => sep,
            Err(err) => {
                let _ = update_tmux_run_gap(store, &gap, "cleared", "not_delivered");
                return err.into_json(method);
            }
        };
        let run_format = build_run_created_format(&field_sep);
        let exec_argv = build_tmux_run_exec_argv(&argv);
        let created_session = session_id.is_none();

        let mut args: Vec<&str> = Vec::with_capacity(12 + exec_argv.len());
        if let Some(sid) = session_id.as_deref() {
            args.extend_from_slice(&[
                "new-window",
                "-d",
                "-P",
                "-F",
                run_format.as_str(),
                "-t",
                sid,
                "-c",
                cwd_string.as_str(),
            ]);
            if let Some(window_name) = name.as_deref() {
                args.push("-n");
                args.push(window_name);
            }
        } else {
            args.extend_from_slice(&[
                "new-session",
                "-d",
                "-P",
                "-F",
                run_format.as_str(),
                "-c",
                cwd_string.as_str(),
            ]);
            if let Some(session_name) = name.as_deref() {
                args.push("-s");
                args.push(session_name);
            }
        }
        args.push("--");
        args.extend(exec_argv);

        let output = match run_tmux_write(
            tmux_bin,
            &probe.socket_path,
            &args,
            WRITE_STDOUT_CAP_BYTES,
            deadline,
        ) {
            Ok(output) => output,
            Err(err) => {
                if err.delivery_state == "not_delivered" {
                    let _ = update_tmux_run_gap(store, &gap, "cleared", "not_delivered");
                    return err.into_json(method);
                }
                let _ = update_tmux_run_gap(store, &gap, "pending", "receipt_lost");
                let mut payload = err.into_json(method);
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("op_id".to_owned(), json!(op_id));
                    obj.insert("receipt_recorded".to_owned(), json!(false));
                }
                return payload;
            }
        };

        let receipt_lost = |store: &mut StateStore, err: TmuxError| -> Value {
            let _ = update_tmux_run_gap(store, &gap, "pending", "receipt_lost");
            let mut payload = err.into_json(method);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("op_id".to_owned(), json!(op_id));
                obj.insert("receipt_recorded".to_owned(), json!(false));
            }
            payload
        };

        if output.truncated {
            return receipt_lost(
                store,
                TmuxError::unknown(
                    "ambiguous_format",
                    "tmux run output exceeded bounded cap; pane is not claimed",
                ),
            );
        }
        let stdout = match String::from_utf8(output.stdout) {
            Ok(stdout) => stdout,
            Err(_) => {
                return receipt_lost(
                    store,
                    TmuxError::unknown(
                        "parse_error",
                        "tmux run returned non-UTF-8 output; pane is not claimed",
                    ),
                );
            }
        };
        let created = match parse_run_created_output(&stdout, &field_sep) {
            Ok(created) => created,
            Err(err) => return receipt_lost(store, err),
        };

        let post_stat = stat_socket_dev_ino(&probe.socket_path, alias);
        let generation_matches = matches!(post_stat, Ok((d, i)) if d == probe.socket_dev && i == probe.socket_ino)
            && created.server_pid == probe.server_pid
            && created.server_start_time == probe.server_start_time;
        if !generation_matches {
            return receipt_lost(
                store,
                TmuxError::unknown(
                    "stale_target",
                    "tmux server generation changed during terminal.run; pane is not claimed",
                ),
            );
        }

        let receipt = TmuxCreationReceipt {
            schema_version: 1,
            op_id: op_id.clone(),
            source: "terminal_run".to_owned(),
            backend_instance: probe.alias.clone(),
            endpoint_identity: probe.endpoint_identity.clone(),
            endpoint_generation: probe.endpoint_generation.clone(),
            server_pid: probe.server_pid,
            server_start_time: probe.server_start_time,
            socket_dev: probe.socket_dev,
            socket_ino: probe.socket_ino,
            session_id: created.session_id.clone(),
            window_id: created.window_id.clone(),
            pane_id: created.pane_id.clone(),
            pane_pid: created.pane_pid,
            created_session,
            cwd: cwd_string.clone(),
            recorded_at_ms: now_epoch_ms_u64(),
        };
        if let Err(error) = commit_tmux_run_receipt_atomic(store, &receipt, &gap) {
            return receipt_lost(
                store,
                TmuxError::unknown(
                    "creation_receipt_persist_failed",
                    format!(
                        "pane '{}' started on tmux endpoint '{}', but persisting creation receipt failed: {error}; pane is not claimed",
                        created.pane_id, probe.alias
                    ),
                ),
            );
        }

        let agent_binding = if let Some(ref kind) = agent_kind {
            match crate::terminal_ops::prepare_agent_binding(kind) {
                Ok(spec) => Some(spec),
                Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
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
            return TmuxError::unknown(
                "state_store_unavailable",
                format!(
                    "pane '{}' started on tmux, but managed shell metadata failed to persist: {error}",
                    created.pane_id
                ),
            )
            .into_json(method);
        }
        if let Some(binding) = agent_binding.as_ref()
            && let Err(error) =
                crate::terminal_ops::persist_agent_binding(store, &receipt.op_id, binding)
        {
            return TmuxError::unknown(
                "state_store_unavailable",
                format!(
                    "pane '{}' started on tmux, but agent binding metadata failed to persist: {error}",
                    created.pane_id
                ),
            )
            .into_json(method);
        }

        let object_generation = format!(
            "{}:{}:{}",
            probe.endpoint_generation, created.pane_id, created.pane_pid
        );
        let terminal_ref = format!(
            "tmux_ref_v1|{}|{}|{}|{}|{}",
            probe.alias,
            probe.endpoint_identity,
            probe.endpoint_generation,
            created.pane_id,
            created.pane_pid
        );
        let mut resp = json!({
            "ok": true,
            "runtime": "tmux",
            "backend_kind": "tmux",
            "backend_instance": probe.alias,
            "delivery_state": "delivered",
            "fallback_allowed": false,
            "op_id": op_id,
            "receipt_recorded": true,
            "creation_receipt": {
                "op_id": receipt.op_id,
                "endpoint_identity": receipt.endpoint_identity,
                "endpoint_generation": receipt.endpoint_generation,
                "session_id": receipt.session_id,
                "window_id": receipt.window_id,
                "pane_id": receipt.pane_id,
                "pane_pid": receipt.pane_pid,
                "recorded_at_ms": receipt.recorded_at_ms,
            },
            "endpoint_identity": probe.endpoint_identity,
            "endpoint_generation": probe.endpoint_generation,
            "session_id": created.session_id,
            "window_id": created.window_id,
            "pane_id": created.pane_id,
            "pane_pid": created.pane_pid,
            "pane_dead": created.pane_dead,
            "target": format!("tmux:{}", created.pane_id),
            "terminal_ref": terminal_ref,
            "cwd": cwd_string,
            "created_session": created_session,
            "identity": {
                "backend_kind": "tmux",
                "backend_instance": probe.alias,
                "endpoint_identity": probe.endpoint_identity,
                "endpoint_generation": probe.endpoint_generation,
                "object_id": created.pane_id,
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

/// Handles `herdr_mcp.terminal.send` (literal text via `send-keys -l`, no implicit
/// Enter) on a runtime-created tmux pane verified by durable creation receipt.
pub(crate) fn handle_send(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_SEND_METHOD;
    if let Err(err) = validate_write_allowed_keys(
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
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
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
        return TmuxError::new(
            "unsupported",
            "herdr_mcp.terminal.send 'if' conditional status check is unsupported on tmux",
        )
        .into_json(method);
    }
    let Some(text) = object.get("text").and_then(Value::as_str) else {
        return TmuxError::new(
            "invalid_params",
            "herdr_mcp.terminal.send requires a non-empty string 'text'",
        )
        .into_json(method);
    };
    if let Err(err) = validate_tmux_send_text(text) {
        return err.into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (terminals, tmux_bin, store, deadline);
        TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let owned = match resolve_owned_pane_for_write(
            terminals, tmux_bin, store, object, deadline, true,
        ) {
            Ok(owned) => owned,
            Err(err) => return err.into_json(method),
        };
        let (ok_tag, mismatch_tag) = match generate_atomic_outcome_tags() {
            Ok(tags) => tags,
            Err(err) => return err.into_json(method),
        };
        let true_cmd = format!(
            "send-keys -l -t {} -- {} ; display-message -p {}",
            owned.pane.pane_id,
            tmux_single_quote(text),
            tmux_single_quote(&ok_tag),
        );
        if let Err(err) = execute_atomic_guarded_tmux_command(
            tmux_bin,
            &owned,
            true,
            &true_cmd,
            &ok_tag,
            &mismatch_tag,
            deadline,
        ) {
            return err.into_json(method);
        }

        let terminal_ref = owned.pane.terminal_ref(&owned.probe);
        let object_generation = owned
            .pane
            .object_generation(&owned.probe.endpoint_generation);
        json!({
            "ok": true,
            "runtime": "tmux",
            "backend_kind": "tmux",
            "backend_instance": owned.probe.alias,
            "delivery_state": "delivered",
            "conditional": false,
            "literal": true,
            "fallback_allowed": false,
            "endpoint_identity": owned.probe.endpoint_identity,
            "endpoint_generation": owned.probe.endpoint_generation,
            "pane_id": owned.pane.pane_id,
            "pane_pid": owned.pane.pane_pid,
            "target": format!("tmux:{}", owned.pane.pane_id),
            "terminal_ref": terminal_ref,
            "bytes_sent": text.len(),
            "creation_receipt_op_id": owned.receipt.op_id,
            "identity": {
                "backend_kind": "tmux",
                "backend_instance": owned.probe.alias,
                "endpoint_identity": owned.probe.endpoint_identity,
                "endpoint_generation": owned.probe.endpoint_generation,
                "object_id": owned.pane.pane_id,
                "object_generation": object_generation,
            },
            "capabilities": capabilities_json(),
        })
    }
}

/// Handles `herdr_mcp.terminal.keys` (approved named keys via `send-keys`, with
/// explicit `allow_submit`/`allow_interrupt` gates) on a runtime-created tmux pane.
pub(crate) fn handle_keys(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_KEYS_METHOD;
    if let Err(err) = validate_write_allowed_keys(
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
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let allow_submit = match optional_bool(object, "allow_submit", false) {
        Ok(v) => v,
        Err(err) => return err.into_json(method),
    };
    let allow_interrupt = match optional_bool(object, "allow_interrupt", false) {
        Ok(v) => v,
        Err(err) => return err.into_json(method),
    };
    let mapped_keys = match validate_and_map_tmux_keys(object, allow_submit, allow_interrupt) {
        Ok(keys) => keys,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (terminals, tmux_bin, store, mapped_keys, deadline);
        TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let owned = match resolve_owned_pane_for_write(
            terminals, tmux_bin, store, object, deadline, true,
        ) {
            Ok(owned) => owned,
            Err(err) => return err.into_json(method),
        };
        let (ok_tag, mismatch_tag) = match generate_atomic_outcome_tags() {
            Ok(tags) => tags,
            Err(err) => return err.into_json(method),
        };
        let quoted_keys: Vec<String> = mapped_keys
            .iter()
            .map(|key| tmux_single_quote(key))
            .collect();
        let true_cmd = format!(
            "send-keys -t {} -- {} ; display-message -p {}",
            owned.pane.pane_id,
            quoted_keys.join(" "),
            tmux_single_quote(&ok_tag),
        );
        if let Err(err) = execute_atomic_guarded_tmux_command(
            tmux_bin,
            &owned,
            true,
            &true_cmd,
            &ok_tag,
            &mismatch_tag,
            deadline,
        ) {
            return err.into_json(method);
        }

        let terminal_ref = owned.pane.terminal_ref(&owned.probe);
        let object_generation = owned
            .pane
            .object_generation(&owned.probe.endpoint_generation);
        json!({
            "ok": true,
            "runtime": "tmux",
            "backend_kind": "tmux",
            "backend_instance": owned.probe.alias,
            "delivery_state": "delivered",
            "fallback_allowed": false,
            "endpoint_identity": owned.probe.endpoint_identity,
            "endpoint_generation": owned.probe.endpoint_generation,
            "pane_id": owned.pane.pane_id,
            "pane_pid": owned.pane.pane_pid,
            "target": format!("tmux:{}", owned.pane.pane_id),
            "terminal_ref": terminal_ref,
            "keys_sent": mapped_keys.len(),
            "creation_receipt_op_id": owned.receipt.op_id,
            "identity": {
                "backend_kind": "tmux",
                "backend_instance": owned.probe.alias,
                "endpoint_identity": owned.probe.endpoint_identity,
                "endpoint_generation": owned.probe.endpoint_generation,
                "object_id": owned.pane.pane_id,
                "object_generation": object_generation,
            },
            "capabilities": capabilities_json(),
        })
    }
}

/// Handles `herdr_mcp.terminal.kill` (cleanup of a runtime-created tmux pane
/// verified by durable creation receipt; never touches user panes).
pub(crate) fn handle_kill(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_KILL_METHOD;
    if let Err(err) = validate_write_allowed_keys(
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
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (terminals, tmux_bin, store, deadline);
        TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let owned =
            match resolve_owned_pane_for_write(terminals, tmux_bin, store, object, deadline, false)
            {
                Ok(owned) => owned,
                Err(err) => return err.into_json(method),
            };
        let (ok_tag, mismatch_tag) = match generate_atomic_outcome_tags() {
            Ok(tags) => tags,
            Err(err) => return err.into_json(method),
        };
        // Emit the outcome marker before `kill-pane` so killing the last pane on a
        // server still reports clean delivery when `kill-pane` exits 0; if `kill-pane`
        // fails, `run_tmux_write` rejects the non-zero status.
        let true_cmd = format!(
            "display-message -p {} ; kill-pane -t {}",
            tmux_single_quote(&ok_tag),
            owned.pane.pane_id,
        );
        if let Err(err) = execute_atomic_guarded_tmux_command(
            tmux_bin,
            &owned,
            false,
            &true_cmd,
            &ok_tag,
            &mismatch_tag,
            deadline,
        ) {
            return err.into_json(method);
        }

        let receipt_reclaimed = mark_creation_receipt_reclaimed(store, &owned.receipt).is_ok();
        let terminal_ref = owned.pane.terminal_ref(&owned.probe);
        let object_generation = owned
            .pane
            .object_generation(&owned.probe.endpoint_generation);
        json!({
            "ok": true,
            "runtime": "tmux",
            "backend_kind": "tmux",
            "backend_instance": owned.probe.alias,
            "delivery_state": "delivered",
            "fallback_allowed": false,
            "killed": true,
            "receipt_reclaimed": receipt_reclaimed,
            "endpoint_identity": owned.probe.endpoint_identity,
            "endpoint_generation": owned.probe.endpoint_generation,
            "pane_id": owned.pane.pane_id,
            "pane_pid": owned.pane.pane_pid,
            "target": format!("tmux:{}", owned.pane.pane_id),
            "terminal_ref": terminal_ref,
            "creation_receipt_op_id": owned.receipt.op_id,
            "identity": {
                "backend_kind": "tmux",
                "backend_instance": owned.probe.alias,
                "endpoint_identity": owned.probe.endpoint_identity,
                "endpoint_generation": owned.probe.endpoint_generation,
                "object_id": owned.pane.pane_id,
                "object_generation": object_generation,
            },
            "capabilities": capabilities_json(),
        })
    }
}

/// Handles `herdr_mcp.terminal.label` on a runtime-owned tmux pane. The label
/// is herdr-side managed metadata only: it never renames the native tmux
/// window/pane title and never authorizes any write. Writing the durable
/// metadata projection is the entire effect, so a successful write settles
/// `delivered`.
pub(crate) fn handle_label(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = crate::progressive_skills::TERMINAL_LABEL_METHOD;
    if let Err(err) = validate_write_allowed_keys(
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
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }
    let label = match crate::terminal_metadata::validate_label_arg(object) {
        Ok(label) => label,
        Err(message) => return TmuxError::new("invalid_params", message).into_json(method),
    };

    #[cfg(not(unix))]
    {
        let _ = (terminals, tmux_bin, store, label, deadline);
        TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method)
    }

    #[cfg(unix)]
    {
        let owned =
            match resolve_owned_pane_for_write(terminals, tmux_bin, store, object, deadline, false)
            {
                Ok(owned) => owned,
                Err(err) => return err.into_json(method),
            };
        let mut projected = owned.pane.to_json(&owned.probe);
        if let Some(obj) = projected.as_object_mut() {
            obj.insert(
                "object_generation".to_owned(),
                json!(
                    owned
                        .pane
                        .object_generation(&owned.probe.endpoint_generation)
                ),
            );
        }
        let Some(key) = crate::terminal_metadata::TerminalObjectKey::from_terminal_json(&projected)
        else {
            return TmuxError::new("internal_error", "tmux metadata identity is incomplete")
                .into_json(method);
        };
        if let Err(error) = crate::terminal_metadata::write_label(
            store,
            &key,
            label.clone(),
            &owned.receipt.op_id,
            now_epoch_ms_i64(),
        ) {
            return TmuxError::new("state_store_unavailable", error).into_json(method);
        }
        projected["ok"] = json!(true);
        projected["method"] = json!(method);
        projected["fallback_allowed"] = json!(false);
        projected["delivery_state"] = json!("delivered");
        projected["label"] = label.map_or(Value::Null, |text| json!(text));
        projected["creation_receipt_op_id"] = json!(owned.receipt.op_id);
        projected
    }
}

/// Receipt-gated `herdr_mcp.terminal.put` for a runtime-created tmux pane.
/// Stages the file into a receipt-scoped private inbox inside the verified
/// pane's authorized working directory without overwriting or following symlinks.
pub(crate) fn handle_put(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_PUT_METHOD;
    if let Err(err) = validate_write_allowed_keys(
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
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }

    #[cfg(not(unix))]
    {
        let _ = (terminals, tmux_bin, store, deadline);
        return TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method);
    }

    #[cfg(unix)]
    {
        let owned = match resolve_owned_pane_for_write(
            terminals, tmux_bin, store, object, deadline, true,
        ) {
            Ok(owned) => owned,
            Err(err) => return err.into_json(method),
        };
        let payload = match crate::terminal_ops::extract_and_validate_put_payload(object) {
            Ok(payload) => payload,
            Err(err) => {
                let mut e = TmuxError::new(err.code, err.message);
                if err.delivery_state == "unknown" {
                    e.delivery_state = "unknown";
                }
                return e.into_json(method);
            }
        };
        let published = match crate::terminal_ops::publish_put_to_receipt_inbox(
            &owned.receipt.cwd,
            &owned.receipt.op_id,
            &payload,
        ) {
            Ok(path) => path,
            Err(err) => {
                let mut e = TmuxError::new(err.code, err.message);
                if err.delivery_state == "unknown" {
                    e.delivery_state = "unknown";
                }
                return e.into_json(method);
            }
        };
        let mut projected = owned.pane.to_json(&owned.probe);
        if let Some(obj) = projected.as_object_mut() {
            obj.insert(
                "object_generation".to_owned(),
                json!(
                    owned
                        .pane
                        .object_generation(&owned.probe.endpoint_generation)
                ),
            );
        }
        projected["ok"] = json!(true);
        projected["method"] = json!(method);
        projected["fallback_allowed"] = json!(false);
        projected["delivery_state"] = json!("delivered");
        projected["creation_receipt_op_id"] = json!(owned.receipt.op_id);
        projected["name"] = json!(payload.name);
        projected["path"] = json!(published.to_string_lossy());
        projected["bytes"] = json!(payload.bytes.len());
        projected["sha256"] = json!(payload.sha256);
        projected["source_root"] = payload
            .source_root
            .as_ref()
            .map_or(Value::Null, |p| json!(p.to_string_lossy()));
        projected
    }
}

/// Receipt-gated `herdr_mcp.terminal.exec` for a runtime-created tmux pane
/// started with `managed_shell=true`. Verifies shell readiness before atomic
/// `if-shell -F` + `send-keys` injection, then confirms launch via handshake.
pub(crate) fn handle_exec(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_EXEC_METHOD;
    if let Err(err) = validate_write_allowed_keys(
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
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }
    let argv = match crate::terminal_ops::validate_exec_argv(object) {
        Ok(argv) => argv,
        Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
    };
    let confirm_timeout = match crate::terminal_ops::parse_exec_confirm_timeout(object) {
        Ok(t) => t,
        Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
    };

    #[cfg(not(unix))]
    {
        let _ = (terminals, tmux_bin, store, argv, confirm_timeout, deadline);
        return TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method);
    }

    #[cfg(unix)]
    {
        let owned = match resolve_owned_pane_for_write(
            terminals, tmux_bin, store, object, deadline, true,
        ) {
            Ok(owned) => owned,
            Err(err) => return err.into_json(method),
        };
        let shell =
            match crate::terminal_ops::verify_managed_shell_ready(store, &owned.receipt.op_id) {
                Ok(shell) => shell,
                Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
            };
        let exec_cwd = match crate::terminal_ops::resolve_exec_cwd(object, Some(&owned.receipt.cwd))
        {
            Ok(cwd) => cwd,
            Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
        };
        let job = match crate::terminal_ops::stage_exec_job(&shell, &argv, &exec_cwd) {
            Ok(job) => job,
            Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
        };

        let (ok_tag, mismatch_tag) = match generate_atomic_outcome_tags() {
            Ok(tags) => tags,
            Err(err) => {
                job.cleanup_before_send();
                return err.into_json(method);
            }
        };
        let send_text = job.launch_line.trim_end_matches('\n');
        let true_cmd = format!(
            "send-keys -l -t {} -- {} ; send-keys -t {} Enter ; display-message -p {}",
            owned.pane.pane_id,
            tmux_single_quote(send_text),
            owned.pane.pane_id,
            tmux_single_quote(&ok_tag),
        );
        if let Err(err) = execute_atomic_guarded_tmux_command(
            tmux_bin,
            &owned,
            true,
            &true_cmd,
            &ok_tag,
            &mismatch_tag,
            deadline,
        ) {
            if err.delivery_state == "not_delivered" {
                job.cleanup_before_send();
            }
            return err.into_json(method);
        }

        let conf =
            crate::terminal_ops::await_exec_start_confirmation(&job, confirm_timeout, deadline);
        let terminal_ref = owned.pane.terminal_ref(&owned.probe);
        let object_generation = owned
            .pane
            .object_generation(&owned.probe.endpoint_generation);
        let mut response = json!({
            "ok": true,
            "method": method,
            "runtime": "tmux",
            "backend_kind": "tmux",
            "backend_instance": owned.probe.alias,
            "fallback_allowed": false,
            "creation_receipt_op_id": owned.receipt.op_id,
            "endpoint_identity": owned.probe.endpoint_identity,
            "endpoint_generation": owned.probe.endpoint_generation,
            "pane_id": owned.pane.pane_id,
            "pane_pid": owned.pane.pane_pid,
            "target": format!("tmux:{}", owned.pane.pane_id),
            "terminal_ref": terminal_ref,
            "cwd": exec_cwd.to_string_lossy(),
            "identity": {
                "backend_kind": "tmux",
                "backend_instance": owned.probe.alias,
                "endpoint_identity": owned.probe.endpoint_identity,
                "endpoint_generation": owned.probe.endpoint_generation,
                "object_id": owned.pane.pane_id,
                "object_generation": object_generation,
            },
            "capabilities": capabilities_json(),
        });
        crate::terminal_ops::apply_exec_confirmation(&mut response, &job, conf);
        response
    }
}

/// Receipt-gated `herdr_mcp.terminal.dispatch_agent` for a runtime-created tmux
/// pane bound to a supported agent kind. Byte-level `send-keys` ACK settles as
/// `accepted` (never `delivered`), with `task_terminal_state: null` separate
/// from delivery grade, and refuses human-approval/blocked or busy states.
pub(crate) fn handle_dispatch_agent(
    terminals: &TerminalsConfig,
    tmux_bin: &Path,
    store: &mut StateStore,
    object: &Map<String, Value>,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_DISPATCH_AGENT_METHOD;
    if let Err(err) = validate_write_allowed_keys(
        object,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "prompt",
            "agent_kind",
            "parent_session_ref",
        ],
        method,
    ) {
        return err.into_json(method);
    }
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    if let Err(err) = check_readonly_guard(method) {
        return err.into_json(method);
    }
    let prompt = match crate::terminal_ops::validate_dispatch_prompt(object) {
        Ok(p) => p,
        Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
    };
    if let Err(err) = validate_tmux_send_text(&prompt) {
        return err.into_json(method);
    }
    let requested_kind = match crate::terminal_ops::parse_and_validate_agent_kind(object) {
        Ok(k) => k,
        Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
    };
    let parent_session_ref = match crate::terminal_ops::optional_parent_session_ref(object) {
        Ok(p) => p,
        Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
    };

    #[cfg(not(unix))]
    {
        let _ = (
            terminals,
            tmux_bin,
            store,
            requested_kind,
            parent_session_ref,
            deadline,
        );
        return TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        )
        .into_json(method);
    }

    #[cfg(unix)]
    {
        let owned = match resolve_owned_pane_for_write(
            terminals, tmux_bin, store, object, deadline, true,
        ) {
            Ok(owned) => owned,
            Err(err) => return err.into_json(method),
        };
        let binding = match crate::terminal_ops::load_and_verify_agent_binding(
            store,
            &owned.receipt.op_id,
            requested_kind.as_deref(),
        ) {
            Ok(b) => b,
            Err(err) => return TmuxError::new(err.code, err.message).into_json(method),
        };
        if let Err(err) = crate::terminal_ops::verify_agent_state_file_ready(&binding) {
            return TmuxError::new(err.code, err.message).into_json(method);
        }
        let (ok_tag, mismatch_tag) = match generate_atomic_outcome_tags() {
            Ok(tags) => tags,
            Err(err) => return err.into_json(method),
        };
        let true_cmd = format!(
            "send-keys -l -t {} -- {} ; send-keys -t {} Enter ; display-message -p {}",
            owned.pane.pane_id,
            tmux_single_quote(&prompt),
            owned.pane.pane_id,
            tmux_single_quote(&ok_tag),
        );
        if let Err(err) = execute_atomic_guarded_tmux_command(
            tmux_bin,
            &owned,
            true,
            &true_cmd,
            &ok_tag,
            &mismatch_tag,
            deadline,
        ) {
            return err.into_json(method);
        }

        let target = format!("tmux:{}", owned.pane.pane_id);
        let dispatch_id = match crate::terminal_ops::record_agent_dispatch(
            store,
            crate::terminal_ops::AgentDispatchRecordInput {
                receipt_op_id: &owned.receipt.op_id,
                backend_kind: "tmux",
                backend_instance: &owned.probe.alias,
                target: &target,
                agent_kind: &binding.agent_kind,
                parent_session_ref: parent_session_ref.as_deref(),
                delivery_state: "accepted",
                task_state: "accepted",
            },
        ) {
            Ok(id) => id,
            Err(err) => {
                return TmuxError::unknown(
                    "state_store_unavailable",
                    format!("tmux dispatch sent, but task ledger persist failed: {err}"),
                )
                .into_json(method);
            }
        };

        let terminal_ref = owned.pane.terminal_ref(&owned.probe);
        let object_generation = owned
            .pane
            .object_generation(&owned.probe.endpoint_generation);
        json!({
            "ok": false,
            "code": "delivery_accepted",
            "method": method,
            "runtime": "tmux",
            "backend_kind": "tmux",
            "backend_instance": owned.probe.alias,
            "delivery_state": "accepted",
            "retryable": false,
            "fallback_allowed": false,
            "creation_receipt_op_id": owned.receipt.op_id,
            "dispatch_id": dispatch_id,
            "agent_kind": binding.agent_kind,
            "parent_session_ref": parent_session_ref,
            "task_state": "accepted",
            "task_terminal_state": Value::Null,
            "task_completed": false,
            "endpoint_identity": owned.probe.endpoint_identity,
            "endpoint_generation": owned.probe.endpoint_generation,
            "pane_id": owned.pane.pane_id,
            "pane_pid": owned.pane.pane_pid,
            "target": target,
            "terminal_ref": terminal_ref,
            "identity": {
                "backend_kind": "tmux",
                "backend_instance": owned.probe.alias,
                "endpoint_identity": owned.probe.endpoint_identity,
                "endpoint_generation": owned.probe.endpoint_generation,
                "object_id": owned.pane.pane_id,
                "object_generation": object_generation,
            },
            "capabilities": capabilities_json(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_probe_and_pane() -> (EndpointProbe, TmuxPane) {
        let probe = EndpointProbe {
            alias: "dev".to_owned(),
            socket_path: PathBuf::from("/tmp/dev.sock"),
            endpoint_identity: endpoint_identity_for_socket("/tmp/dev.sock"),
            endpoint_generation: "tmuxgen_100_1700000000_1_2".to_owned(),
            server_pid: 100,
            server_start_time: 1_700_000_000,
            socket_dev: 1,
            socket_ino: 2,
            tmux_version: "3.6b".to_owned(),
        };
        let pane = TmuxPane {
            pane_id: "%0".to_owned(),
            pane_pid: 200,
            pane_dead: false,
            pane_dead_status: None,
            pane_width: 80,
            pane_height: 24,
            pane_current_command: "zsh".to_owned(),
            pane_current_path: "/tmp".to_owned(),
            pane_title: "main".to_owned(),
            alternate_on: false,
            history_size: 0,
            history_limit: 2000,
            locations: vec![TmuxPaneLocation {
                session_id: "$0".to_owned(),
                session_name: "dev".to_owned(),
                window_id: "@0".to_owned(),
                window_index: 0,
                window_name: "main".to_owned(),
                window_linked: false,
                pane_index: 0,
            }],
        };
        (probe, pane)
    }

    #[test]
    fn strict_format_parser_rejects_reserved_separator_and_control_chars() {
        let sep = generate_field_separator().unwrap();
        let s = sep.as_str();
        let valid = format!(
            "$0{s}dev{s}@0{s}0{s}main{s}0{s}%0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}title{s}0{s}10{s}2000\n"
        );
        let rows = parse_list_panes_output(&valid, s).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pane_id, "%0");
        assert_eq!(rows[0].session_name, "dev");

        // A second copy of the reserved separator inside pane_title -> field count rejected.
        let injected_sep = format!(
            "$0{s}dev{s}@0{s}0{s}main{s}0{s}%0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}bad{s}title{s}0{s}10{s}2000\n"
        );
        let err = parse_list_panes_output(&injected_sep, s).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");

        // Control char inside session_name -> rejected.
        let injected_ctrl = format!(
            "$0{s}dev\x07bell{s}@0{s}0{s}main{s}0{s}%0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}title{s}0{s}10{s}2000\n"
        );
        let err = parse_list_panes_output(&injected_ctrl, s).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");

        // A C0 byte where the printable separator is expected is never accepted.
        let control_sep = "$0\x1fdev\x1f@0\x1f0\x1fmain\x1f0\x1f%0\x1f0\x1f1234\x1f0\x1f\x1f80\x1f24\x1fzsh\x1f/tmp\x1ftitle\x1f0\x1f10\x1f2000\n";
        let err = parse_list_panes_output(control_sep, s).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");

        // Invalid pane_id prefix -> rejected.
        let bad_pane = format!(
            "$0{s}dev{s}@0{s}0{s}main{s}0{s}p0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}title{s}0{s}10{s}2000\n"
        );
        let err = parse_list_panes_output(&bad_pane, s).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");
    }

    #[test]
    fn field_separator_and_tmux_formats_are_printable_7bit_ascii_only() {
        // Regression for tmux 3.4 (Ubuntu 24.04): a C0 delimiter such as \x1f is escaped or
        // dropped by `display-message -p` / `list-panes -F`, collapsing every field into one
        // ("tmux probe expected 3 fields, got 1"). Non-ASCII is equally unusable under LC_ALL=C.
        fn assert_printable_ascii(value: &str, label: &str) {
            for byte in value.bytes() {
                assert!(
                    (0x20..=0x7e).contains(&byte),
                    "{label} must stay printable 7-bit ASCII, found byte 0x{byte:02x} in {value:?}"
                );
            }
        }

        let sep = generate_field_separator().unwrap();
        assert_printable_ascii(&sep, "field separator");
        assert!(sep.starts_with(FIELD_SEP_PREFIX), "{sep}");
        assert!(sep.ends_with(FIELD_SEP_SUFFIX), "{sep}");
        // No tmux format metacharacter and no shell metacharacter may appear in the separator.
        for forbidden in [
            '#', '{', '}', ',', ':', ';', '$', '\\', '"', '\'', '`', '|', '&', '<', '>', '(', ')',
            '*', '?', '[', ']', '~', '!', '^', ' ',
        ] {
            assert!(
                !sep.contains(forbidden),
                "separator {sep} contains {forbidden:?}"
            );
        }

        // Uniqueness: every call must mint a fresh sentinel, so a value that happens to
        // contain an earlier separator can never be re-parsed as a field boundary.
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..16 {
            assert!(seen.insert(generate_field_separator().unwrap()));
        }

        // All four tmux format strings, built from a real separator, stay printable ASCII.
        assert_printable_ascii(&build_probe_format(&sep), "probe format");
        assert_printable_ascii(&build_list_panes_format(&sep), "list-panes format");
        assert_printable_ascii(&build_hook_panes_format(&sep), "hook list-panes format");
        assert_printable_ascii(
            &build_capture_marker_format("__HM_PRE_00__", &sep),
            "capture marker format",
        );

        // Field counts stay in lockstep with the parsers.
        assert_eq!(build_probe_format(&sep).split(&sep).count(), 3);
        assert_eq!(
            build_list_panes_format(&sep).split(&sep).count(),
            LIST_PANES_FIELD_COUNT
        );
        assert_eq!(build_hook_panes_format(&sep).split(&sep).count(), 2);
        assert_eq!(
            build_capture_marker_format("__TAG__", &sep)
                .split(&sep)
                .count(),
            CAPTURE_MARKER_FIELD_COUNT
        );
    }

    #[test]
    fn probe_parser_accepts_valid_output_and_fails_closed_on_malformed_output() {
        let sep = generate_field_separator().unwrap();
        let valid = format!("4242{sep}1700000000{sep}3.4\n");
        assert_eq!(
            parse_probe_output(&valid, &sep).unwrap(),
            (4242, 1_700_000_000, "3.4".to_owned())
        );

        // Missing separator -> one field.
        let err = parse_probe_output("4242 1700000000 3.4\n", &sep).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");
        assert_eq!(err.message, "tmux probe expected 3 fields, got 1");

        // Extra separator -> four fields.
        let err = parse_probe_output(&format!("4242{sep}1{sep}3.4{sep}x\n"), &sep).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");
        assert_eq!(err.message, "tmux probe expected 3 fields, got 4");

        // NUL byte.
        let err = parse_probe_output(&format!("4242{sep}1{sep}3.\0\n"), &sep).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");
        assert!(err.message.contains("NUL"), "{}", err.message);

        // Unexpected line break / carriage return, including a doubled trailing LF
        // that a multi-line probe would produce (exactly one trailing LF is allowed).
        for broken in [
            format!("4242{sep}1{sep}3.4\nextra\n"),
            format!("4242{sep}1{sep}3.4\r\n"),
            format!("4242{sep}1{sep}3.4\n\n"),
        ] {
            let err = parse_probe_output(&broken, &sep).unwrap_err();
            assert_eq!(err.code, "ambiguous_format");
            assert!(err.message.contains("line breaks"), "{}", err.message);
        }

        // Any other control byte in the output fails closed instead of being trimmed away.
        let err = parse_probe_output(&format!("4242{sep}1{sep}3.\x07\n"), &sep).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");
        assert!(
            err.message.contains("control characters"),
            "{}",
            err.message
        );
    }

    #[test]
    fn target_parser_enforces_explicit_syntax_and_rejects_reserved_chars() {
        assert_eq!(
            parse_tmux_target("tmux:%42").unwrap(),
            TmuxTargetSelector::PaneId("%42".to_owned())
        );
        assert_eq!(
            parse_tmux_target("tmux:dev:2.1").unwrap(),
            TmuxTargetSelector::SessionWindowPane {
                session_name: "dev".to_owned(),
                window_index: 2,
                pane_index: 1,
            }
        );
        for invalid in [
            "%42",
            "tui:w1:p1",
            "core:t1",
            "tmux:%abc",
            "tmux:dev",
            "tmux:dev:1",
            "tmux:bad.name:0.0",
            "tmux:bad:name:0.0",
            "tmux:bad name:0.0",
        ] {
            assert!(
                parse_tmux_target(invalid).is_err(),
                "expected invalid target: {invalid}"
            );
        }
    }

    #[test]
    fn plain_text_sanitizer_handles_ansi_osc_and_multibyte_utf8_after_esc_without_panicking() {
        let raw =
            "\x1b[31mhello\x1b[0m \x1b]7501;{\"state\":\"idle\"}\x07world\r\nline2\x00\x07\tok";
        let clean = sanitize_terminal_plain_text(raw);
        assert_eq!(clean, "hello world\nline2\tok");
        assert!(!clean.contains('\x1b'));
        assert!(!clean.contains('\0'));

        // Regression for UTF-8 boundary panic: ESC immediately followed by multi-byte CJK/emoji.
        let esc_multibyte = "\x1b中文\x1b🚀\x1b[32m你好\x1b[0m\x1b]7501;状态\x07完成\x1b";
        let clean_mb = sanitize_terminal_plain_text(esc_multibyte);
        assert_eq!(clean_mb, "中文🚀你好完成");
        assert!(!clean_mb.contains('\x1b'));

        // Unterminated CSI / OSC / DCS sequences terminate cleanly without panic.
        assert_eq!(sanitize_terminal_plain_text("ok\x1b[12;34"), "ok");
        assert_eq!(
            sanitize_terminal_plain_text("ok\x1b]7501;unterminated"),
            "ok"
        );
        assert_eq!(sanitize_terminal_plain_text("ok\x1bPdcs"), "ok");
    }

    #[test]
    fn atomic_capture_parser_detects_generation_drift_mid_capture_and_ring_buffer_truncation() {
        let (probe, pane) = sample_probe_and_pane();
        let pre_tag = "__PRE__";
        let post_tag = "__POST__";
        let separator = generate_field_separator().unwrap();
        let s = separator.as_str();

        // 1. Server PID changes between PRE and POST -> stale_target.
        let drifted_server = format!(
            "{pre_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}5{s}2000{s}10\nhello\n{post_tag}{s}101{s}1700000001{s}%0{s}200{s}0{s}5{s}2000{s}10\n"
        );
        let err = parse_atomic_capture_output(
            drifted_server.as_bytes(),
            false,
            pre_tag,
            post_tag,
            s,
            &probe,
            &pane,
            ReadSource::Visible,
            120,
            32768,
        )
        .unwrap_err();
        assert_eq!(err.code, "stale_target");

        // 2. history_size changes mid-capture -> never marked complete (status="unknown").
        let mid_change = format!(
            "{pre_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}5{s}2000{s}10\nhello\n{post_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}8{s}2000{s}10\n"
        );
        let snap = parse_atomic_capture_output(
            mid_change.as_bytes(),
            false,
            pre_tag,
            post_tag,
            s,
            &probe,
            &pane,
            ReadSource::History,
            120,
            32768,
        )
        .unwrap();
        assert_eq!(snap.status, "unknown");
        assert!(!snap.complete);

        // 3. history_size == history_limit (ring buffer full) -> never marked complete.
        let full_ring = format!(
            "{pre_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}50{s}50{s}10\nhello\n{post_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}50{s}50{s}10\n"
        );
        let snap = parse_atomic_capture_output(
            full_ring.as_bytes(),
            false,
            pre_tag,
            post_tag,
            s,
            &probe,
            &pane,
            ReadSource::History,
            120,
            32768,
        )
        .unwrap();
        assert_eq!(snap.status, "truncated");
        assert!(!snap.complete);
        assert!(snap.truncated);

        // 4. history_limit changes mid-capture -> metadata_drifted=true, status="unknown".
        let limit_drift = format!(
            "{pre_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}5{s}2000{s}10\nhello\n{post_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}5{s}4000{s}10\n"
        );
        let snap = parse_atomic_capture_output(
            limit_drift.as_bytes(),
            false,
            pre_tag,
            post_tag,
            s,
            &probe,
            &pane,
            ReadSource::History,
            120,
            32768,
        )
        .unwrap();
        assert_eq!(snap.status, "unknown");
        assert!(!snap.complete);
        assert!(snap.metadata_drifted);

        // 5. alternate_on flips mid-capture on history -> unavailable takes precedence.
        let alt_flip = format!(
            "{pre_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}5{s}2000{s}10\nhello\n{post_tag}{s}100{s}1700000000{s}%0{s}200{s}1{s}5{s}2000{s}10\n"
        );
        let snap = parse_atomic_capture_output(
            alt_flip.as_bytes(),
            false,
            pre_tag,
            post_tag,
            s,
            &probe,
            &pane,
            ReadSource::History,
            120,
            32768,
        )
        .unwrap();
        assert_eq!(snap.status, "unavailable");
        assert!(!snap.complete);
        assert!(snap.metadata_drifted);
        assert!(snap.degraded);

        // 6. Non-UTF-8 bytes in a marker line fail closed as a parse error; the
        //    same bytes inside the pane body are only decoded lossily.
        let mut bad_marker: Vec<u8> = format!("{pre_tag}{s}100{s}").into_bytes();
        bad_marker.extend_from_slice(&[0xff, 0xfe]);
        bad_marker.extend_from_slice(
            format!("{s}%0{s}200{s}0{s}5{s}2000{s}10\nhello\n{post_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}5{s}2000{s}10\n")
                .as_bytes(),
        );
        let err = parse_atomic_capture_output(
            &bad_marker,
            false,
            pre_tag,
            post_tag,
            s,
            &probe,
            &pane,
            ReadSource::Visible,
            120,
            32768,
        )
        .unwrap_err();
        assert_eq!(err.code, "parse_error");
        assert!(
            err.message.contains("not valid UTF-8"),
            "marker UTF-8 gate must fire before field parsing: {}",
            err.message
        );

        let mut binary_body: Vec<u8> =
            format!("{pre_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}0{s}2000{s}10\n").into_bytes();
        binary_body.extend_from_slice(&[b'o', b'k', 0xff, b'\n']);
        binary_body.extend_from_slice(
            format!("{post_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}0{s}2000{s}10\n").as_bytes(),
        );
        let snap = parse_atomic_capture_output(
            &binary_body,
            false,
            pre_tag,
            post_tag,
            s,
            &probe,
            &pane,
            ReadSource::Visible,
            120,
            32768,
        )
        .unwrap();
        assert_eq!(snap.status, "complete");
        assert!(snap.text.starts_with("ok"));
    }

    #[test]
    fn hook_parser_detects_forbidden_after_hooks_and_fails_closed_on_unrecognized_lines() {
        let clean_global = "\
after-bind-key
after-capture-pane
after-display-message
after-list-panes
after-list-sessions
after-list-windows
after-show-options
pane-focus-in[0] display-message ok
";
        assert!(matches!(
            scan_configured_hooks(clean_global),
            HookScan::Clean
        ));

        for forbidden in FORBIDDEN_AFTER_HOOKS {
            let indexed = format!("{forbidden}[0] run-shell 'echo hi'\n");
            assert!(
                matches!(
                    scan_configured_hooks(&indexed),
                    HookScan::Forbidden(hook) if hook == *forbidden
                ),
                "indexed hook must be detected: {forbidden}"
            );
            let legacy = format!("{forbidden} \"display-message hi\"\n");
            assert!(
                matches!(
                    scan_configured_hooks(&legacy),
                    HookScan::Forbidden(hook) if hook == *forbidden
                ),
                "unindexed hook must be detected: {forbidden}"
            );
        }

        // A line the parser cannot interpret is never read as "no hook".
        for unrecognized in [
            "after-list-panes[abc] run-shell x\n",
            "after-list-panes[0 run-shell x\n",
            "after-list-panes\u{1f}run-shell x\n",
            "after-list-panes[0]x run-shell x\n",
        ] {
            assert!(
                matches!(scan_configured_hooks(unrecognized), HookScan::Unrecognized),
                "expected fail-closed scan: {unrecognized:?}"
            );
        }
    }

    #[test]
    fn capture_truncation_uses_the_stdout_boundary_not_a_stderr_overflow() {
        // stdout reached the hard cap and something overflowed -> the POST marker
        // may have been cut, so the capture is honestly truncated.
        assert!(stdout_capture_truncated(
            true,
            CAPTURE_STDOUT_HARD_CAP_BYTES
        ));
        // Only stderr overflowed (stdout shorter than the cap) -> stdout was
        // never cut, so the capture must not be downgraded.
        assert!(!stdout_capture_truncated(
            true,
            CAPTURE_STDOUT_HARD_CAP_BYTES - 1
        ));
        // No overflow at all.
        assert!(!stdout_capture_truncated(false, 0));
    }

    #[test]
    fn timeout_flags_distinguish_per_command_timeout_from_overall_deadline() {
        assert_eq!(timeout_flags("tmux_timeout"), (true, false));
        assert_eq!(timeout_flags("deadline_exceeded"), (true, true));
        assert_eq!(timeout_flags("parse_error"), (false, false));

        // Per-command timeout: incomplete, but the overall budget is intact.
        let per_command =
            TmuxError::retryable("tmux_timeout", "cli timed out").into_json(TERMINAL_READ_METHOD);
        assert_eq!(per_command["incomplete"], json!(true));
        assert_eq!(per_command["deadline_exceeded"], json!(false));

        // Overall deadline: both flags, same pair for single-target responses.
        let overall = TmuxError::retryable("deadline_exceeded", "budget expired")
            .into_json(TERMINAL_SEARCH_METHOD);
        assert_eq!(overall["incomplete"], json!(true));
        assert_eq!(overall["deadline_exceeded"], json!(true));

        // Non-timeout failures carry neither flag.
        let other = TmuxError::new("parse_error", "bad format").into_json(TERMINAL_LIST_METHOD);
        assert!(other.get("incomplete").is_none(), "{other}");
        assert!(other.get("deadline_exceeded").is_none(), "{other}");

        // Aggregate single-endpoint failure uses the same classification as a
        // single-target response: per-command timeout is not a spent deadline.
        let mut aggregate = json!({"ok": false, "code": "tmux_timeout"});
        apply_timeout_flags(&mut aggregate, "tmux_timeout", false);
        assert_eq!(aggregate["incomplete"], json!(true));
        assert_eq!(aggregate["deadline_exceeded"], json!(false));
        let mut aggregate_deadline = json!({"ok": false, "code": "tmux_timeout"});
        apply_timeout_flags(&mut aggregate_deadline, "tmux_timeout", true);
        assert_eq!(aggregate_deadline["incomplete"], json!(true));
        assert_eq!(aggregate_deadline["deadline_exceeded"], json!(true));
    }

    #[test]
    fn version_parser_checks_minimum_supported_tmux() {
        assert_eq!(parse_tmux_version("3.6b"), Some((3, 6)));
        assert_eq!(parse_tmux_version("3.3a"), Some((3, 3)));
        assert_eq!(parse_tmux_version("next-3.5"), Some((3, 5)));
        assert!(parse_tmux_version("3.2a").unwrap() < TMUX_MIN_VERSION);
        assert!(parse_tmux_version("3.3").unwrap() >= TMUX_MIN_VERSION);
    }

    #[test]
    fn managed_write_parsing_and_gates_enforce_literal_text_keys_hooks_and_atomic_markers() {
        // 1. argv validation & single-arg shell-fallback prevention.
        let single_argv =
            validate_tmux_run_argv(json!({"argv": ["/bin/sh"]}).as_object().unwrap()).unwrap();
        assert_eq!(
            build_tmux_run_exec_argv(&single_argv),
            vec!["/usr/bin/env", "--", "/bin/sh"]
        );
        let multi_argv = validate_tmux_run_argv(
            json!({"argv": ["/bin/sh", "-c", "exec cat"]})
                .as_object()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            build_tmux_run_exec_argv(&multi_argv),
            vec!["/bin/sh", "-c", "exec cat"]
        );
        assert_eq!(
            validate_tmux_run_argv(json!({"argv": ["FOO=bar"]}).as_object().unwrap())
                .unwrap_err()
                .code,
            "invalid_params"
        );
        assert_eq!(
            validate_tmux_run_argv(json!({"argv": ["a\0b"]}).as_object().unwrap())
                .unwrap_err()
                .code,
            "invalid_params"
        );

        // 2. Literal text validation: no implicit Enter/CR/LF or escape sequences.
        assert!(validate_tmux_send_text("hello 'world' ; #(id) \\ \t ok").is_ok());
        for bad in ["", "line1\nline2", "line1\r", "\x1b[2J", "a\0b", "\x03"] {
            assert_eq!(
                validate_tmux_send_text(bad).unwrap_err().code,
                "invalid_params",
                "expected invalid_params for {bad:?}"
            );
        }
        assert_eq!(tmux_single_quote("a'b\\c"), "'a'\\''b\\c'");

        // 3. Key mapping and submit/interrupt authorization gates.
        let submit_denied = validate_and_map_tmux_keys(
            json!({"keys": ["enter"]}).as_object().unwrap(),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(submit_denied.code, "submit_key_authorization_required");
        assert_eq!(submit_denied.delivery_state, "not_delivered");

        let interrupt_denied = validate_and_map_tmux_keys(
            json!({"keys": ["ctrl+c"]}).as_object().unwrap(),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(
            interrupt_denied.code,
            "interrupt_key_authorization_required"
        );
        assert_eq!(interrupt_denied.delivery_state, "not_delivered");

        let mapped = validate_and_map_tmux_keys(
            json!({"keys": ["a", "enter", "ctrl+c", "alt+x", "shift+tab", "bs", "f1", ";"]})
                .as_object()
                .unwrap(),
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            mapped,
            vec!["a", "Enter", "C-c", "M-x", "S-Tab", "BSpace", "F1", ";"]
        );
        assert_eq!(
            validate_and_map_tmux_keys(
                json!({"keys": ["super+a"]}).as_object().unwrap(),
                true,
                true,
            )
            .unwrap_err()
            .code,
            "invalid_params"
        );

        // 4. Run output parser and atomic write guard / outcome markers.
        let sep = generate_field_separator().unwrap();
        let created = parse_run_created_output(
            &format!("100{sep}1700000000{sep}$1{sep}@2{sep}%3{sep}456{sep}0\n"),
            &sep,
        )
        .unwrap();
        assert_eq!(created.pane_id, "%3");
        assert_eq!(created.pane_pid, 456);
        assert!(!created.pane_dead);

        let bad_run = parse_run_created_output("malformed\n", &sep).unwrap_err();
        assert_eq!(bad_run.delivery_state, "unknown");
        assert!(!bad_run.retryable);

        let (probe, pane) = sample_probe_and_pane();
        assert_eq!(
            build_atomic_guard_condition(&probe, &pane, true),
            "#{==:#{pid}_#{start_time}_#{pane_id}_#{pane_pid}_#{pane_dead},100_1700000000_%0_200_0}"
        );
        assert_eq!(
            build_atomic_guard_condition(&probe, &pane, false),
            "#{==:#{pid}_#{start_time}_#{pane_id}_#{pane_pid},100_1700000000_%0_200}"
        );
        assert_eq!(
            parse_atomic_write_outcome(b"__OK__\n", "__OK__", "__MM__"),
            AtomicWriteOutcome::Delivered
        );
        assert_eq!(
            parse_atomic_write_outcome(b"__MM__\n", "__OK__", "__MM__"),
            AtomicWriteOutcome::TargetChanged
        );
        assert_eq!(
            parse_atomic_write_outcome(b"unexpected\n", "__OK__", "__MM__"),
            AtomicWriteOutcome::Unknown
        );
        assert_eq!(
            parse_atomic_write_outcome(&[0xff, 0xfe], "__OK__", "__MM__"),
            AtomicWriteOutcome::Unknown
        );

        // 5. Write-side after-* hooks are caught fail-closed.
        for hook in [
            "after-new-session",
            "after-new-window",
            "after-send-keys",
            "after-kill-pane",
            "after-if-shell",
        ] {
            let line = format!("{hook}[0] run-shell 'echo hi'\n");
            assert!(
                matches!(
                    scan_configured_hooks_against(&line, FORBIDDEN_WRITE_AFTER_HOOKS),
                    HookScan::Forbidden(found) if found == hook
                ),
                "write hook must be rejected: {hook}"
            );
        }
    }
}
