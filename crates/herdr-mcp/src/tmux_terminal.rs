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
//!   `\x1f`-delimited and parsed strictly, and every run is bounded by both a per-command timeout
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
use crate::config::{Config, TerminalsConfig, validate_tmux_endpoint_alias};
use crate::paths::RuntimePaths;
use crate::progressive_skills::{
    TERMINAL_LIST_METHOD, TERMINAL_READ_METHOD, TERMINAL_SEARCH_METHOD,
};
use crate::runtime_adapter::AdmittedBackendConfig;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

const FIELD_SEP: char = '\x1f';
const TMUX_CLI_TIMEOUT: Duration = Duration::from_secs(5);
const TMUX_OVERALL_DEADLINE: Duration = Duration::from_secs(15);
const TMUX_MIN_VERSION: (u32, u32) = (3, 3);

const LIST_DEFAULT_LIMIT: usize = 100;
const LIST_MAX_LIMIT: usize = 200;
const LIST_STDOUT_CAP_BYTES: usize = 512 * 1024;
const PROBE_STDOUT_CAP_BYTES: usize = 16 * 1024;
const HOOKS_STDOUT_CAP_BYTES: usize = 128 * 1024;

const READ_DEFAULT_LINES: usize = 120;
const READ_MAX_LINES: usize = 2000;
const READ_DEFAULT_MAX_BYTES: usize = 32 * 1024;
const READ_MAX_BYTES: usize = 256 * 1024;
const CAPTURE_STDOUT_HARD_CAP_BYTES: usize = 512 * 1024;

const SEARCH_MAX_QUERY_BYTES: usize = 512;
const SEARCH_DEFAULT_MAX_MATCHES: usize = 50;
const SEARCH_MAX_MATCHES: usize = 200;
const SEARCH_DEFAULT_MAX_PANES: usize = 25;
const SEARCH_MAX_PANES: usize = 50;
const SEARCH_LINE_EXCERPT_MAX_BYTES: usize = 512;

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

const PROBE_FORMAT: &str = "#{pid}\x1f#{start_time}\x1f#{version}";
const LIST_PANES_FORMAT: &str = concat!(
    "#{session_id}\x1f",
    "#{session_name}\x1f",
    "#{window_id}\x1f",
    "#{window_index}\x1f",
    "#{window_name}\x1f",
    "#{window_linked}\x1f",
    "#{pane_id}\x1f",
    "#{pane_index}\x1f",
    "#{pane_pid}\x1f",
    "#{pane_dead}\x1f",
    "#{pane_dead_status}\x1f",
    "#{pane_width}\x1f",
    "#{pane_height}\x1f",
    "#{pane_current_command}\x1f",
    "#{pane_current_path}\x1f",
    "#{pane_title}\x1f",
    "#{alternate_on}\x1f",
    "#{history_size}\x1f",
    "#{history_limit}"
);
const LIST_PANES_FIELD_COUNT: usize = 19;
const CAPTURE_MARKER_FIELD_COUNT: usize = 9;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum ReadSource {
    Visible,
    History,
}

impl ReadSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::History => "history",
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct TmuxError {
    code: &'static str,
    message: String,
    retryable: bool,
}

impl TmuxError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }

    fn retryable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: true,
        }
    }

    fn into_json(self, method: &str) -> Value {
        let mut obj = json!({
            "ok": false,
            "code": self.code,
            "method": method,
            "runtime": "tmux",
            "fallback_allowed": false,
            "delivery_state": "not_delivered",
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
fn timeout_flags(code: &str) -> (bool, bool) {
    match code {
        "deadline_exceeded" => (true, true),
        "tmux_timeout" => (true, false),
        _ => (false, false),
    }
}

/// Aggregate (`list`/`search`) and single-target responses report the same
/// `incomplete`/`deadline_exceeded` pair for the same cause. `deadline_exceeded`
/// passed in is the aggregate's own overall-budget flag, which can be set by an
/// earlier endpoint even when the reported `code` is something else.
fn apply_timeout_flags(response: &mut Value, code: &str, deadline_exceeded: bool) {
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
pub fn terminal_remote_caller_refusal(method: &str) -> Value {
    TmuxError::new(
        "local_loopback_required",
        "herdr_mcp.terminal.* read-only slice 1 is restricted to local loopback callers; remote and Edge/relay callers are refused",
    )
    .into_json(method)
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct EndpointProbe {
    alias: String,
    socket_path: PathBuf,
    endpoint_identity: String,
    endpoint_generation: String,
    server_pid: u64,
    server_start_time: u64,
    socket_dev: u64,
    socket_ino: u64,
    tmux_version: String,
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
struct TmuxPaneLocation {
    session_id: String,
    session_name: String,
    window_id: String,
    window_index: u64,
    window_name: String,
    window_linked: bool,
    pane_index: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct TmuxPane {
    pane_id: String,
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
    locations: Vec<TmuxPaneLocation>,
}

impl TmuxPane {
    fn object_generation(&self, endpoint_generation: &str) -> String {
        format!("{endpoint_generation}:{}:{}", self.pane_id, self.pane_pid)
    }

    fn terminal_ref(&self, probe: &EndpointProbe) -> String {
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

    fn to_json(&self, probe: &EndpointProbe) -> Value {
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
            "backend_instance": probe.alias,
            "endpoint_identity": probe.endpoint_identity,
            "endpoint_generation": probe.endpoint_generation,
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
enum TmuxTargetSelector {
    PaneId(String),
    SessionWindowPane {
        session_name: String,
        window_index: u64,
        pane_index: u64,
    },
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct ParsedTerminalRef {
    backend_instance: String,
    endpoint_identity: String,
    endpoint_generation: String,
    pane_id: String,
    pane_pid: u64,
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
struct CaptureSnapshot {
    text: String,
    status: &'static str,
    complete: bool,
    truncated: bool,
    metadata_drifted: bool,
    degraded: bool,
    degraded_reason: Option<&'static str>,
    alternate_screen: bool,
    history_size: usize,
    history_limit: usize,
    requested_source: ReadSource,
    captured_source: &'static str,
    lines_returned: usize,
    bytes_returned: usize,
    omitted_history_lines: usize,
    snapshot_id: String,
}

/// Entrypoint wired from `herdr_call` in `mcp.rs`.
pub fn terminal_readonly_call(
    admitted_config: Option<&AdmittedBackendConfig>,
    method: &str,
    params: &Value,
) -> Value {
    let terminals = match load_terminals_config(admitted_config) {
        Ok(terminals) => terminals,
        Err(error) => return TmuxError::new("config_load_failed", error).into_json(method),
    };
    terminal_readonly_call_with_config(&terminals, method, params)
}

/// Pure config-injected entrypoint (also used directly by unit/integration tests).
pub fn terminal_readonly_call_with_config(
    terminals: &TerminalsConfig,
    method: &str,
    params: &Value,
) -> Value {
    terminal_readonly_call_with_deadline(
        terminals,
        method,
        params,
        Instant::now() + TMUX_OVERALL_DEADLINE,
    )
}

fn terminal_readonly_call_with_deadline(
    terminals: &TerminalsConfig,
    method: &str,
    params: &Value,
    deadline: Instant,
) -> Value {
    match method {
        TERMINAL_LIST_METHOD => handle_list(terminals, params, deadline),
        TERMINAL_READ_METHOD => handle_read(terminals, params, deadline),
        TERMINAL_SEARCH_METHOD => handle_search(terminals, params, deadline),
        _ => TmuxError::new(
            "unknown_terminal_method",
            format!("unsupported terminal method '{method}'"),
        )
        .into_json(method),
    }
}

fn load_terminals_config(
    admitted_config: Option<&AdmittedBackendConfig>,
) -> Result<TerminalsConfig, String> {
    if let Some(admitted) = admitted_config {
        return admitted.read_only_config().map(|cfg| cfg.terminals);
    }
    let paths = RuntimePaths::discover()?;
    Config::read_only_for_instance(&paths.config_file, &paths.instance)
        .map(|(cfg, _)| cfg.terminals)
}

fn handle_list(terminals: &TerminalsConfig, params: &Value, deadline: Instant) -> Value {
    let method = TERMINAL_LIST_METHOD;
    let object = match validate_params_object(params, &["machine", "backend_instance", "limit"]) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let backend_instance = match optional_endpoint_alias(object, "backend_instance") {
        Ok(alias) => alias,
        Err(err) => return err.into_json(method),
    };
    let limit =
        match optional_usize_in_range(object, "limit", 1, LIST_MAX_LIMIT, LIST_DEFAULT_LIMIT) {
            Ok(limit) => limit,
            Err(err) => return err.into_json(method),
        };

    let selected_endpoints = match select_endpoints_for_list(terminals, backend_instance.as_deref())
    {
        Ok(endpoints) => endpoints,
        Err(err) => return err.into_json(method),
    };
    if selected_endpoints.is_empty() {
        return json!({
            "ok": true,
            "runtime": "tmux",
            "fallback_allowed": false,
            "endpoints": [],
            "partial_failures": 0,
            "incomplete": false,
            "deadline_exceeded": false,
            "terminals": [],
            "returned_count": 0,
            "total_count": 0,
            "limit": limit,
            "truncated": false,
            "capabilities": {
                "list": "supported",
                "read": "supported",
                "search": "supported",
                "send_keys": "unsupported",
                "send_text": "unsupported",
                "run": "unsupported",
                "exec": "unsupported",
            },
        });
    }

    let tmux_bin = match resolve_tmux_binary() {
        Ok(bin) => bin,
        Err(err) => return err.into_json(method),
    };

    let mut endpoint_summaries = Vec::with_capacity(selected_endpoints.len());
    let mut all_panes = Vec::new();
    let mut partial_failures = 0usize;
    let mut deadline_exceeded = false;

    for (alias, socket_path) in selected_endpoints {
        if Instant::now() >= deadline {
            deadline_exceeded = true;
            partial_failures += 1;
            endpoint_summaries.push(json!({
                "ok": false,
                "backend_instance": alias,
                "endpoint_identity": endpoint_identity_for_socket(socket_path),
                "code": "deadline_exceeded",
                "retryable": true,
                "message": "overall terminal.list deadline exceeded before probing this endpoint",
            }));
            continue;
        }
        match probe_and_list_endpoint(&tmux_bin, alias, socket_path, deadline) {
            Ok((probe, panes)) => {
                endpoint_summaries.push(json!({
                    "ok": true,
                    "backend_instance": probe.alias,
                    "endpoint_identity": probe.endpoint_identity,
                    "endpoint_generation": probe.endpoint_generation,
                    "tmux_version": probe.tmux_version,
                    "pane_count": panes.len(),
                    "capabilities": {
                        "list": "supported",
                        "read": "supported",
                        "search": "supported",
                        "send_keys": "unsupported",
                        "send_text": "unsupported",
                        "run": "unsupported",
                        "exec": "unsupported",
                    },
                }));
                for pane in panes {
                    all_panes.push(pane.to_json(&probe));
                }
            }
            Err(err) => {
                if err.code == "deadline_exceeded" {
                    deadline_exceeded = true;
                }
                partial_failures += 1;
                endpoint_summaries.push(json!({
                    "ok": false,
                    "backend_instance": alias,
                    "endpoint_identity": endpoint_identity_for_socket(socket_path),
                    "code": err.code,
                    "retryable": err.retryable,
                    "message": err.message,
                }));
            }
        }
    }

    // If a single explicit endpoint was requested and failed, fail closed at the top level.
    if backend_instance.is_some() && partial_failures == endpoint_summaries.len() {
        let first = &endpoint_summaries[0];
        let mut response = json!({
            "ok": false,
            "code": first["code"],
            "method": method,
            "runtime": "tmux",
            "fallback_allowed": false,
            "delivery_state": "not_delivered",
            "retryable": first["retryable"],
            "message": first["message"],
            "endpoints": endpoint_summaries,
        });
        apply_timeout_flags(
            &mut response,
            first["code"].as_str().unwrap_or_default(),
            deadline_exceeded,
        );
        return response;
    }

    let total_count = all_panes.len();
    let truncated = total_count > limit;
    let returned: Vec<Value> = all_panes.into_iter().take(limit).collect();
    let returned_count = returned.len();
    let incomplete = deadline_exceeded || partial_failures > 0 || truncated;

    json!({
        "ok": true,
        "runtime": "tmux",
        "fallback_allowed": false,
        "endpoints": endpoint_summaries,
        "partial_failures": partial_failures,
        "incomplete": incomplete,
        "deadline_exceeded": deadline_exceeded,
        "terminals": returned,
        "returned_count": returned_count,
        "total_count": total_count,
        "limit": limit,
        "truncated": truncated,
    })
}

fn handle_read(terminals: &TerminalsConfig, params: &Value, deadline: Instant) -> Value {
    let method = TERMINAL_READ_METHOD;
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "source",
            "lines",
            "max_bytes",
        ],
    ) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let source = match optional_read_source(object) {
        Ok(source) => source,
        Err(err) => return err.into_json(method),
    };
    let lines =
        match optional_usize_in_range(object, "lines", 1, READ_MAX_LINES, READ_DEFAULT_LINES) {
            Ok(lines) => lines,
            Err(err) => return err.into_json(method),
        };
    let max_bytes = match optional_usize_in_range(
        object,
        "max_bytes",
        1,
        READ_MAX_BYTES,
        READ_DEFAULT_MAX_BYTES,
    ) {
        Ok(max_bytes) => max_bytes,
        Err(err) => return err.into_json(method),
    };

    let tmux_bin = match resolve_tmux_binary() {
        Ok(bin) => bin,
        Err(err) => return err.into_json(method),
    };

    let (probe, pane) = match resolve_single_pane(terminals, &tmux_bin, object, deadline) {
        Ok(resolved) => resolved,
        Err(err) => return err.into_json(method),
    };

    let snapshot =
        match capture_pane_snapshot(&tmux_bin, &probe, &pane, source, lines, max_bytes, deadline) {
            Ok(snapshot) => snapshot,
            Err(err) => return err.into_json(method),
        };

    json!({
        "ok": true,
        "runtime": "tmux",
        "fallback_allowed": false,
        "backend_instance": probe.alias,
        "endpoint_identity": probe.endpoint_identity,
        "endpoint_generation": probe.endpoint_generation,
        "pane_id": pane.pane_id,
        "target": format!("tmux:{}", pane.pane_id),
        "terminal_ref": pane.terminal_ref(&probe),
        "identity": {
            "backend_kind": "tmux",
            "backend_instance": probe.alias,
            "endpoint_identity": probe.endpoint_identity,
            "endpoint_generation": probe.endpoint_generation,
            "object_id": pane.pane_id,
            "object_generation": pane.object_generation(&probe.endpoint_generation),
        },
        "requested_source": snapshot.requested_source.as_str(),
        "captured_source": snapshot.captured_source,
        "status": snapshot.status,
        "complete": snapshot.complete,
        "truncated": snapshot.truncated,
        "metadata_drifted": snapshot.metadata_drifted,
        "degraded": snapshot.degraded,
        "degraded_reason": snapshot.degraded_reason,
        "alternate_screen": snapshot.alternate_screen,
        "lines_requested": lines,
        "lines_returned": snapshot.lines_returned,
        "max_bytes": max_bytes,
        "bytes_returned": snapshot.bytes_returned,
        "history_size": snapshot.history_size,
        "history_limit": snapshot.history_limit,
        "omitted_history_lines": snapshot.omitted_history_lines,
        "snapshot_id": snapshot.snapshot_id,
        "plain_text": true,
        "text": snapshot.text,
    })
}

fn handle_search(terminals: &TerminalsConfig, params: &Value, deadline: Instant) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let object = match validate_params_object(
        params,
        &[
            "machine",
            "backend_instance",
            "target",
            "terminal_ref",
            "expected_generation",
            "query",
            "case_sensitive",
            "source",
            "lines",
            "max_bytes",
            "max_matches",
            "max_panes",
        ],
    ) {
        Ok(obj) => obj,
        Err(err) => return err.into_json(method),
    };
    if let Err(err) = reject_cross_machine(object) {
        return err.into_json(method);
    }
    let query = match required_search_query(object) {
        Ok(query) => query,
        Err(err) => return err.into_json(method),
    };
    let case_sensitive = match optional_bool(object, "case_sensitive", true) {
        Ok(value) => value,
        Err(err) => return err.into_json(method),
    };
    let source = match optional_read_source(object) {
        Ok(source) => source,
        Err(err) => return err.into_json(method),
    };
    let lines =
        match optional_usize_in_range(object, "lines", 1, READ_MAX_LINES, READ_DEFAULT_LINES) {
            Ok(lines) => lines,
            Err(err) => return err.into_json(method),
        };
    let max_bytes = match optional_usize_in_range(
        object,
        "max_bytes",
        1,
        READ_MAX_BYTES,
        READ_DEFAULT_MAX_BYTES,
    ) {
        Ok(max_bytes) => max_bytes,
        Err(err) => return err.into_json(method),
    };
    let max_matches = match optional_usize_in_range(
        object,
        "max_matches",
        1,
        SEARCH_MAX_MATCHES,
        SEARCH_DEFAULT_MAX_MATCHES,
    ) {
        Ok(limit) => limit,
        Err(err) => return err.into_json(method),
    };
    let max_panes = match optional_usize_in_range(
        object,
        "max_panes",
        1,
        SEARCH_MAX_PANES,
        SEARCH_DEFAULT_MAX_PANES,
    ) {
        Ok(limit) => limit,
        Err(err) => return err.into_json(method),
    };

    let has_single_target = object.get("target").is_some_and(|v| !v.is_null())
        || object.get("terminal_ref").is_some_and(|v| !v.is_null());

    let tmux_bin = match resolve_tmux_binary() {
        Ok(bin) => bin,
        Err(err) => return err.into_json(method),
    };

    let mut targets: Vec<(EndpointProbe, TmuxPane)> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut panes_truncated = false;
    let mut deadline_exceeded = false;

    if has_single_target {
        match resolve_single_pane(terminals, &tmux_bin, object, deadline) {
            Ok(resolved) => targets.push(resolved),
            Err(err) => return err.into_json(method),
        }
    } else {
        if object
            .get("expected_generation")
            .is_some_and(|v| !v.is_null())
        {
            return TmuxError::new(
                "invalid_params",
                "expected_generation requires a single target or terminal_ref",
            )
            .into_json(method);
        }
        let backend_instance = match optional_endpoint_alias(object, "backend_instance") {
            Ok(alias) => alias,
            Err(err) => return err.into_json(method),
        };
        let selected_endpoints =
            match select_endpoints_for_list(terminals, backend_instance.as_deref()) {
                Ok(endpoints) => endpoints,
                Err(err) => return err.into_json(method),
            };
        for (alias, socket_path) in selected_endpoints {
            if Instant::now() >= deadline {
                deadline_exceeded = true;
                errors.push(json!({
                    "backend_instance": alias,
                    "endpoint_identity": endpoint_identity_for_socket(socket_path),
                    "code": "deadline_exceeded",
                    "message": "overall terminal.search deadline exceeded before listing endpoint",
                }));
                break;
            }
            match probe_and_list_endpoint(&tmux_bin, alias, socket_path, deadline) {
                Ok((probe, panes)) => {
                    for pane in panes {
                        if targets.len() >= max_panes {
                            panes_truncated = true;
                            break;
                        }
                        targets.push((probe.clone(), pane));
                    }
                }
                Err(err) => {
                    if err.code == "deadline_exceeded" {
                        deadline_exceeded = true;
                    }
                    errors.push(json!({
                        "backend_instance": alias,
                        "endpoint_identity": endpoint_identity_for_socket(socket_path),
                        "code": err.code,
                        "retryable": err.retryable,
                        "message": err.message,
                    }));
                }
            }
            if panes_truncated {
                break;
            }
        }
        if backend_instance.is_some() && targets.is_empty() && !errors.is_empty() {
            let first = &errors[0];
            let first_code = first["code"].as_str().unwrap_or_default();
            let mut response = json!({
                "ok": false,
                "code": first["code"],
                "method": method,
                "runtime": "tmux",
                "fallback_allowed": false,
                "delivery_state": "not_delivered",
                "retryable": first["retryable"],
                "message": first["message"],
                "errors": errors,
            });
            apply_timeout_flags(&mut response, first_code, deadline_exceeded);
            return response;
        }
    }

    let mut matches: Vec<Value> = Vec::new();
    let mut matches_truncated = false;
    let mut searched_panes = 0usize;
    let mut truncated_panes = 0usize;
    let mut seen_pane_keys: BTreeSet<(String, String)> = BTreeSet::new();

    for (probe, pane) in targets {
        // Extra guard: never search the same real (endpoint_identity, %pane_id) twice.
        if !seen_pane_keys.insert((probe.endpoint_identity.clone(), pane.pane_id.clone())) {
            continue;
        }
        if Instant::now() >= deadline {
            deadline_exceeded = true;
            errors.push(json!({
                "backend_instance": probe.alias,
                "endpoint_identity": probe.endpoint_identity,
                "pane_id": pane.pane_id,
                "code": "deadline_exceeded",
                "message": "overall terminal.search deadline exceeded before capturing remaining panes",
            }));
            break;
        }
        searched_panes += 1;
        match capture_pane_snapshot(&tmux_bin, &probe, &pane, source, lines, max_bytes, deadline) {
            Ok(snapshot) => {
                if !snapshot.complete {
                    truncated_panes += 1;
                }
                let pane_matches = search_literal_lines(&snapshot.text, &query, case_sensitive);
                for hit in pane_matches {
                    if matches.len() >= max_matches {
                        matches_truncated = true;
                        break;
                    }
                    matches.push(json!({
                        "backend_instance": probe.alias,
                        "endpoint_identity": probe.endpoint_identity,
                        "endpoint_generation": probe.endpoint_generation,
                        "pane_id": pane.pane_id,
                        "target": format!("tmux:{}", pane.pane_id),
                        "terminal_ref": pane.terminal_ref(&probe),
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
                    "backend_instance": probe.alias,
                    "endpoint_identity": probe.endpoint_identity,
                    "pane_id": pane.pane_id,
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
        "runtime": "tmux",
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
        "search_scope_note": "literal match over bounded pane snapshots only; no matches indicates absence within the captured range",
    })
}

fn select_endpoints_for_list<'a>(
    terminals: &'a TerminalsConfig,
    backend_instance: Option<&str>,
) -> Result<Vec<(&'a str, &'a str)>, TmuxError> {
    if let Some(alias) = backend_instance {
        let Some((key, socket)) = terminals.tmux.get_key_value(alias) else {
            return Err(TmuxError::new(
                "endpoint_not_registered",
                format!("tmux endpoint '{alias}' is not registered in config.terminals.tmux"),
            ));
        };
        return Ok(vec![(key.as_str(), socket.as_str())]);
    }
    Ok(terminals
        .tmux
        .iter()
        .map(|(alias, socket)| (alias.as_str(), socket.as_str()))
        .collect())
}

fn resolve_single_pane(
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
        let found = panes
            .into_iter()
            .find(|pane| pane.pane_id == tref.pane_id)
            .ok_or_else(|| {
                TmuxError::new(
                    "stale_target",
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
fn probe_and_list_endpoint(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    deadline: Instant,
) -> Result<(EndpointProbe, Vec<TmuxPane>), TmuxError> {
    let probe_before = probe_endpoint(tmux_bin, alias, socket_path, deadline)?;
    let output = run_tmux_readonly(
        tmux_bin,
        &probe_before.socket_path,
        &["list-panes", "-a", "-F", LIST_PANES_FORMAT],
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
    let rows = parse_list_panes_output(&stdout)?;
    let panes = deduplicate_panes(rows)?;

    // Re-verify endpoint generation after list-panes so a server restart mid-list
    // never binds panes from a new server to an older generation.
    let probe_after = probe_endpoint(tmux_bin, alias, socket_path, deadline)?;
    if probe_before.endpoint_generation != probe_after.endpoint_generation {
        return Err(TmuxError::retryable(
            "stale_target",
            "tmux server generation changed while listing panes",
        ));
    }

    Ok((probe_after, panes))
}

#[cfg(not(unix))]
fn probe_and_list_endpoint(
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
fn probe_endpoint(
    tmux_bin: &Path,
    alias: &str,
    socket_path: &str,
    deadline: Instant,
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
    )?;

    let output = run_tmux_readonly(
        tmux_bin,
        &path,
        &["display-message", "-p", PROBE_FORMAT],
        PROBE_STDOUT_CAP_BYTES,
        deadline,
    )?;
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| TmuxError::new("parse_error", "tmux probe returned non-UTF-8 output"))?;
    let (server_pid, server_start_time, tmux_version) = parse_probe_output(&stdout)?;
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
    verify_session_and_window_hooks_clean(tmux_bin, &path, alias, deadline)?;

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
        )?;
    }

    let panes_out = run_tmux_readonly(
        tmux_bin,
        socket_path,
        &["list-panes", "-a", "-F", "#{window_id}\x1f#{pane_id}"],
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
        let (raw_window, raw_pane) = line.split_once(FIELD_SEP).ok_or_else(|| {
            TmuxError::new(
                "tmux_hook_check_failed",
                format!(
                    "tmux endpoint '{alias}' returned an unparseable list-panes row during hook check"
                ),
            )
        })?;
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
        )?;
        verify_scope_hooks_clean(
            tmux_bin,
            socket_path,
            alias,
            &format!("window-table:{wid}"),
            &["show-hooks", "-w", "-t", &wid],
            deadline,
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
    match scan_configured_hooks(&text) {
        HookScan::Clean => Ok(()),
        HookScan::Forbidden(hook_name) => Err(TmuxError::new(
            "tmux_hooks_present",
            format!(
                "tmux endpoint '{alias}' has configured '{hook_name}' hook at {scope} scope; read-only slice 1 refuses endpoints with after-* hooks on read/probe commands"
            ),
        )),
        HookScan::Unrecognized => Err(TmuxError::new(
            "tmux_hook_check_failed",
            format!(
                "tmux endpoint '{alias}' show-hooks ({scope}) returned a line this slice cannot interpret; refusing the endpoint fail-closed rather than assuming no hook is configured"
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

fn scan_configured_hooks(show_hooks_output: &str) -> HookScan {
    for line in show_hooks_output.split('\n') {
        match classify_hook_line(line) {
            HookLine::Blank | HookLine::Unconfigured(_) => {}
            HookLine::Configured(names) => {
                if let Some(&matched) = FORBIDDEN_AFTER_HOOKS.iter().find(|&&h| h == names) {
                    return HookScan::Forbidden(matched);
                }
            }
            HookLine::Unrecognized => return HookScan::Unrecognized,
        }
    }
    HookScan::Clean
}

fn capture_pane_snapshot(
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
    let pre_fmt = format!(
        "{pre_tag}\x1f#{{pid}}\x1f#{{start_time}}\x1f#{{pane_id}}\x1f#{{pane_pid}}\x1f#{{alternate_on}}\x1f#{{history_size}}\x1f#{{history_limit}}\x1f#{{pane_height}}"
    );
    let post_fmt = format!(
        "{post_tag}\x1f#{{pid}}\x1f#{{start_time}}\x1f#{{pane_id}}\x1f#{{pane_pid}}\x1f#{{alternate_on}}\x1f#{{history_size}}\x1f#{{history_limit}}\x1f#{{pane_height}}"
    );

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
    probe: &EndpointProbe,
    pane: &TmuxPane,
    source: ReadSource,
    lines: usize,
    max_bytes: usize,
) -> Result<CaptureSnapshot, TmuxError> {
    // The fixed `\x1f` marker format is our own output, so marker lines are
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
    let pre = parse_capture_marker(pre_line, pre_tag)?;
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
        let post = parse_capture_marker(marker_line_text(post_line, "post-capture")?, post_tag)?;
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
/// `\x1f` marker format is not what this slice produced, so the line fails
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

fn parse_capture_marker(line: &str, expected_tag: &str) -> Result<CaptureMarker, TmuxError> {
    let fields: Vec<&str> = line.split(FIELD_SEP).collect();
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

fn resolve_tmux_binary() -> Result<PathBuf, TmuxError> {
    #[cfg(not(unix))]
    {
        return Err(TmuxError::new(
            "tmux_unsupported_platform",
            "local tmux Unix sockets are only supported on Unix platforms",
        ));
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

fn endpoint_identity_for_socket(socket_path: &str) -> String {
    let digest = Sha256::digest(socket_path.as_bytes());
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("tmux_ep_{hex}")
}

fn compute_snapshot_id(object_generation: &str, captured_source: &str, text: &str) -> String {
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

fn parse_probe_output(raw: &str) -> Result<(u64, u64, String), TmuxError> {
    if raw.contains('\0') {
        return Err(TmuxError::new(
            "ambiguous_format",
            "tmux probe output contained NUL byte",
        ));
    }
    let line = raw.trim_end_matches('\n');
    if line.contains('\n') || line.contains('\r') {
        return Err(TmuxError::new(
            "ambiguous_format",
            "tmux probe output contained unexpected line breaks",
        ));
    }
    let parts: Vec<&str> = line.split(FIELD_SEP).collect();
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

fn parse_tmux_version(raw: &str) -> Option<(u32, u32)> {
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

fn parse_list_panes_output(raw: &str) -> Result<Vec<RawTmuxPaneRow>, TmuxError> {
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
        let fields: Vec<&str> = line.split(FIELD_SEP).collect();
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

fn parse_tmux_target(raw: &str) -> Result<TmuxTargetSelector, TmuxError> {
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

fn parse_terminal_ref(raw: &str) -> Result<ParsedTerminalRef, TmuxError> {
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
    validate_tmux_endpoint_alias(parts[1]).map_err(|msg| TmuxError::new("invalid_target", msg))?;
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
fn sanitize_terminal_plain_text(raw: &str) -> String {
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

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

struct LiteralMatch {
    line_number: usize,
    column: usize,
    line: String,
}

fn search_literal_lines(text: &str, query: &str, case_sensitive: bool) -> Vec<LiteralMatch> {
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

fn validate_params_object<'a>(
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

fn reject_cross_machine(object: &Map<String, Value>) -> Result<(), TmuxError> {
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

fn optional_endpoint_alias(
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
            validate_tmux_endpoint_alias(trimmed)
                .map_err(|msg| TmuxError::new("invalid_params", msg))?;
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(TmuxError::new(
            "invalid_params",
            format!("'{field}' must be a string"),
        )),
    }
}

fn optional_non_empty_string(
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

fn required_search_query(object: &Map<String, Value>) -> Result<String, TmuxError> {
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

fn optional_bool(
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

fn optional_read_source(object: &Map<String, Value>) -> Result<ReadSource, TmuxError> {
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

fn optional_usize_in_range(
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
        let valid = format!(
            "$0{s}dev{s}@0{s}0{s}main{s}0{s}%0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}title{s}0{s}10{s}2000\n",
            s = FIELD_SEP
        );
        let rows = parse_list_panes_output(&valid).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pane_id, "%0");
        assert_eq!(rows[0].session_name, "dev");

        // Extra \x1f injected into pane_title -> field count mismatch rejected.
        let injected_sep = format!(
            "$0{s}dev{s}@0{s}0{s}main{s}0{s}%0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}bad{s}title{s}0{s}10{s}2000\n",
            s = FIELD_SEP
        );
        let err = parse_list_panes_output(&injected_sep).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");

        // Control char inside session_name -> rejected.
        let injected_ctrl = format!(
            "$0{s}dev\x07bell{s}@0{s}0{s}main{s}0{s}%0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}title{s}0{s}10{s}2000\n",
            s = FIELD_SEP
        );
        let err = parse_list_panes_output(&injected_ctrl).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");

        // Invalid pane_id prefix -> rejected.
        let bad_pane = format!(
            "$0{s}dev{s}@0{s}0{s}main{s}0{s}p0{s}0{s}1234{s}0{s}{s}80{s}24{s}zsh{s}/tmp{s}title{s}0{s}10{s}2000\n",
            s = FIELD_SEP
        );
        let err = parse_list_panes_output(&bad_pane).unwrap_err();
        assert_eq!(err.code, "ambiguous_format");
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
        let s = FIELD_SEP;

        // 1. Server PID changes between PRE and POST -> stale_target.
        let drifted_server = format!(
            "{pre_tag}{s}100{s}1700000000{s}%0{s}200{s}0{s}5{s}2000{s}10\nhello\n{post_tag}{s}101{s}1700000001{s}%0{s}200{s}0{s}5{s}2000{s}10\n"
        );
        let err = parse_atomic_capture_output(
            drifted_server.as_bytes(),
            false,
            pre_tag,
            post_tag,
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
    fn unregistered_and_cross_machine_requests_fail_closed_with_tmux_metadata() {
        let empty = TerminalsConfig::default();

        // Empty registry lists nothing without error.
        let list_res = terminal_readonly_call_with_config(&empty, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(list_res["ok"], json!(true));
        assert_eq!(list_res["runtime"], json!("tmux"));
        assert_eq!(list_res["fallback_allowed"], json!(false));
        assert_eq!(list_res["returned_count"], json!(0));
        assert_eq!(list_res["incomplete"], json!(false));

        // Expired overall deadline returns partial/incomplete without spawning tmux.
        let mut reg = TerminalsConfig::default();
        reg.tmux
            .insert("a".to_owned(), "/tmp/nonexistent-a.sock".to_owned());
        reg.tmux
            .insert("b".to_owned(), "/tmp/nonexistent-b.sock".to_owned());
        let expired_list = terminal_readonly_call_with_deadline(
            &reg,
            TERMINAL_LIST_METHOD,
            &json!({}),
            Instant::now() - Duration::from_secs(1),
        );
        assert_eq!(expired_list["ok"], json!(true));
        assert_eq!(expired_list["incomplete"], json!(true));
        assert_eq!(expired_list["deadline_exceeded"], json!(true));
        assert_eq!(expired_list["runtime"], json!("tmux"));
        assert_eq!(expired_list["fallback_allowed"], json!(false));

        // Explicit single-endpoint list failure on expired deadline also carries both flags.
        let expired_explicit_list = terminal_readonly_call_with_deadline(
            &reg,
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "a"}),
            Instant::now() - Duration::from_secs(1),
        );
        assert_eq!(expired_explicit_list["ok"], json!(false));
        assert_eq!(expired_explicit_list["code"], json!("deadline_exceeded"));
        assert_eq!(expired_explicit_list["incomplete"], json!(true));
        assert_eq!(expired_explicit_list["deadline_exceeded"], json!(true));

        // TmuxError::into_json carries both flags for the overall deadline and
        // only `incomplete` for a per-command timeout.
        let read_timeout_json = TmuxError::retryable("deadline_exceeded", "budget expired")
            .into_json(TERMINAL_READ_METHOD);
        assert_eq!(read_timeout_json["incomplete"], json!(true));
        assert_eq!(read_timeout_json["deadline_exceeded"], json!(true));
        let search_timeout_json =
            TmuxError::retryable("tmux_timeout", "cli timed out").into_json(TERMINAL_SEARCH_METHOD);
        assert_eq!(search_timeout_json["incomplete"], json!(true));
        assert_eq!(search_timeout_json["deadline_exceeded"], json!(false));

        // Unregistered explicit endpoint fails closed.
        let unreg = terminal_readonly_call_with_config(
            &empty,
            TERMINAL_LIST_METHOD,
            &json!({"backend_instance": "ghost"}),
        );
        assert_eq!(unreg["ok"], json!(false));
        assert_eq!(unreg["code"], json!("endpoint_not_registered"));
        assert_eq!(unreg["runtime"], json!("tmux"));
        assert_eq!(unreg["fallback_allowed"], json!(false));

        // Cross-machine is rejected on all three methods.
        for method in [
            TERMINAL_LIST_METHOD,
            TERMINAL_READ_METHOD,
            TERMINAL_SEARCH_METHOD,
        ] {
            let res = terminal_readonly_call_with_config(
                &empty,
                method,
                &json!({"machine": "macbookair"}),
            );
            assert_eq!(res["ok"], json!(false), "{method}: {res}");
            assert_eq!(
                res["code"],
                json!("cross_machine_unsupported"),
                "{method}: {res}"
            );
            assert_eq!(res["runtime"], json!("tmux"));
            assert_eq!(res["fallback_allowed"], json!(false));
        }

        // Unknown raw socket parameter is rejected.
        let raw_sock = terminal_readonly_call_with_config(
            &empty,
            TERMINAL_LIST_METHOD,
            &json!({"socket_path": "/tmp/evil.sock"}),
        );
        assert_eq!(raw_sock["ok"], json!(false));
        assert_eq!(raw_sock["code"], json!("invalid_params"));
        assert_eq!(raw_sock["runtime"], json!("tmux"));
        assert_eq!(raw_sock["fallback_allowed"], json!(false));
    }

    #[cfg(unix)]
    mod live_tmux_tests {
        use super::*;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;

        static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        const TEST_TMUX_CMD_TIMEOUT: Duration = Duration::from_secs(5);

        struct TestTmuxServer {
            tmux_bin: PathBuf,
            dir: PathBuf,
            socket: PathBuf,
        }

        impl TestTmuxServer {
            fn new(tmux_bin: &Path, tag: &str) -> Self {
                let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
                let base = if Path::new("/private/tmp").is_dir() {
                    PathBuf::from("/private/tmp")
                } else {
                    env::temp_dir()
                };
                let dir = base.join(format!("hm-tm-{}-{}-{}", std::process::id(), tag, seq));
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir).unwrap();
                let socket = dir.join("s.sock");
                Self {
                    tmux_bin: tmux_bin.to_path_buf(),
                    dir,
                    socket,
                }
            }

            fn socket_str(&self) -> String {
                self.socket.to_string_lossy().into_owned()
            }

            fn run(&self, args: &[&str]) {
                let mut cmd = Command::new(&self.tmux_bin);
                cmd.env_remove("TMUX").env_remove("TMUX_PANE");
                // `-f /dev/null` isolates test servers from user ~/.tmux.conf and hooks.
                cmd.arg("-f")
                    .arg("/dev/null")
                    .arg("-S")
                    .arg(&self.socket)
                    .args(args);
                let out =
                    child_process::run_bounded_output(&mut cmd, TEST_TMUX_CMD_TIMEOUT, 64 * 1024)
                        .expect("spawn tmux test command")
                        .unwrap_or_else(|| {
                            panic!(
                                "tmux {:?} timed out after {}s",
                                args,
                                TEST_TMUX_CMD_TIMEOUT.as_secs()
                            )
                        });
                assert!(
                    out.status.success(),
                    "tmux {:?} failed: stdout={} stderr={}",
                    args,
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }

            fn kill_server(&self) -> Result<(), String> {
                if !self.socket.exists() {
                    return Ok(());
                }
                let mut cmd = Command::new(&self.tmux_bin);
                cmd.env_remove("TMUX").env_remove("TMUX_PANE");
                cmd.arg("-N").arg("-S").arg(&self.socket).arg("kill-server");
                let out =
                    child_process::run_bounded_output(&mut cmd, TEST_TMUX_CMD_TIMEOUT, 16 * 1024)
                        .map_err(|e| format!("spawn kill-server failed: {e}"))?
                        .ok_or_else(|| {
                            format!(
                                "tmux kill-server timed out after {}s",
                                TEST_TMUX_CMD_TIMEOUT.as_secs()
                            )
                        })?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let lower = stderr.to_ascii_lowercase();
                    if !lower.contains("no server running")
                        && !lower.contains("no such file or directory")
                    {
                        return Err(format!("tmux kill-server failed: {stderr}"));
                    }
                }
                // tmux does not always unlink the socket path on exit; verify the server
                // actually stopped accepting connections before removing the socket file.
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match std::os::unix::net::UnixStream::connect(&self.socket) {
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::NotFound
                                    | std::io::ErrorKind::ConnectionRefused
                            ) =>
                        {
                            let _ = fs::remove_file(&self.socket);
                            return Ok(());
                        }
                        Ok(_) | Err(_) => {
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "tmux server on {} still accepting connections after kill-server wait",
                                    self.socket.display()
                                ));
                            }
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }
            }
        }

        impl Drop for TestTmuxServer {
            fn drop(&mut self) {
                match self.kill_server() {
                    Ok(()) => {
                        let _ = fs::remove_dir_all(&self.dir);
                    }
                    Err(err) => {
                        eprintln!(
                            "TestTmuxServer cleanup warning ({}): {err}",
                            self.dir.display()
                        );
                    }
                }
            }
        }

        fn require_live_tmux() -> Option<PathBuf> {
            let Ok(bin) = resolve_tmux_binary() else {
                eprintln!("SKIPPED: tmux executable not available in this environment");
                return None;
            };
            let mut cmd = Command::new(&bin);
            cmd.arg("-V");
            let Ok(Some(out)) =
                child_process::run_bounded_output(&mut cmd, TEST_TMUX_CMD_TIMEOUT, 4096)
            else {
                eprintln!("SKIPPED: failed or timed out probing tmux -V");
                return None;
            };
            if !out.status.success() {
                eprintln!("SKIPPED: tmux -V returned non-zero");
                return None;
            }
            let ver_text = String::from_utf8_lossy(&out.stdout);
            let ver_token = ver_text
                .trim()
                .strip_prefix("tmux ")
                .unwrap_or(ver_text.trim());
            match parse_tmux_version(ver_token) {
                Some(v) if v >= TMUX_MIN_VERSION => Some(bin),
                _ => {
                    eprintln!(
                        "SKIPPED: tmux version '{}' is below minimum {}.{}",
                        ver_text.trim(),
                        TMUX_MIN_VERSION.0,
                        TMUX_MIN_VERSION.1
                    );
                    None
                }
            }
        }

        fn wait_for_pane_text(cfg: &TerminalsConfig, alias: &str, target: &str, needle: &str) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let res = terminal_readonly_call_with_config(
                    cfg,
                    TERMINAL_READ_METHOD,
                    &json!({
                        "backend_instance": alias,
                        "target": target,
                        "source": "visible",
                    }),
                );
                if res["ok"] == json!(true)
                    && res["text"]
                        .as_str()
                        .is_some_and(|text| text.contains(needle))
                {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            panic!("timed out waiting for '{needle}' in {alias}/{target}");
        }

        #[test]
        fn two_sockets_pane_id_collision_and_absent_socket_no_autostart() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let alpha = TestTmuxServer::new(&tmux_bin, "alpha");
            let beta = TestTmuxServer::new(&tmux_bin, "beta");
            let absent_dir = alpha.dir.join("absent");
            let absent_sock = absent_dir.join("never-created.sock");

            alpha.run(&[
                "new-session",
                "-d",
                "-s",
                "work",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo ALPHA_UNIQUE_MARKER; sleep 30'",
            ]);
            beta.run(&[
                "new-session",
                "-d",
                "-s",
                "work",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo BETA_UNIQUE_MARKER; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("alpha".to_owned(), alpha.socket_str());
            cfg.tmux.insert("beta".to_owned(), beta.socket_str());
            cfg.tmux.insert(
                "absent".to_owned(),
                absent_sock.to_string_lossy().into_owned(),
            );

            wait_for_pane_text(&cfg, "alpha", "tmux:%0", "ALPHA_UNIQUE_MARKER");
            wait_for_pane_text(&cfg, "beta", "tmux:%0", "BETA_UNIQUE_MARKER");

            // 1. List across all registered endpoints: both %0 panes appear with distinct identities,
            //    and the absent endpoint fails partially WITHOUT creating its socket.
            let listed = terminal_readonly_call_with_config(&cfg, TERMINAL_LIST_METHOD, &json!({}));
            assert_eq!(listed["ok"], json!(true), "{listed}");
            assert_eq!(listed["runtime"], json!("tmux"));
            assert_eq!(listed["fallback_allowed"], json!(false));
            assert_eq!(listed["partial_failures"], json!(1));
            assert!(!absent_sock.exists(), "absent socket must never be created");

            let terminals = listed["terminals"].as_array().unwrap();
            assert_eq!(terminals.len(), 2, "{listed}");
            let a_pane = terminals
                .iter()
                .find(|t| t["backend_instance"] == "alpha")
                .unwrap();
            let b_pane = terminals
                .iter()
                .find(|t| t["backend_instance"] == "beta")
                .unwrap();
            assert_eq!(a_pane["pane_id"], json!("%0"));
            assert_eq!(b_pane["pane_id"], json!("%0"));
            assert_ne!(a_pane["endpoint_identity"], b_pane["endpoint_identity"]);
            assert_ne!(a_pane["endpoint_generation"], b_pane["endpoint_generation"]);
            assert_ne!(a_pane["terminal_ref"], b_pane["terminal_ref"]);

            // 2. Reading %0 without backend_instance is rejected as ambiguous.
            let ambig = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"target": "tmux:%0"}),
            );
            assert_eq!(ambig["ok"], json!(false));
            assert_eq!(ambig["code"], json!("ambiguous_endpoint"));
            assert_eq!(ambig["runtime"], json!("tmux"));
            assert_eq!(ambig["fallback_allowed"], json!(false));

            // 3. Reading by terminal_ref disambiguates colliding %0 cleanly.
            let read_a = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": a_pane["terminal_ref"]}),
            );
            assert_eq!(read_a["ok"], json!(true), "{read_a}");
            assert!(
                read_a["text"]
                    .as_str()
                    .unwrap()
                    .contains("ALPHA_UNIQUE_MARKER")
            );
            assert!(
                !read_a["text"]
                    .as_str()
                    .unwrap()
                    .contains("BETA_UNIQUE_MARKER")
            );

            let read_b = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": b_pane["terminal_ref"]}),
            );
            assert_eq!(read_b["ok"], json!(true), "{read_b}");
            assert!(
                read_b["text"]
                    .as_str()
                    .unwrap()
                    .contains("BETA_UNIQUE_MARKER")
            );
            assert!(
                !read_b["text"]
                    .as_str()
                    .unwrap()
                    .contains("ALPHA_UNIQUE_MARKER")
            );

            // 4. Direct list/read/search against absent endpoint fails closed & never starts tmux.
            let absent_list = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "absent"}),
            );
            assert_eq!(absent_list["ok"], json!(false));
            assert_eq!(absent_list["code"], json!("socket_not_found"));
            assert_eq!(absent_list["runtime"], json!("tmux"));
            assert_eq!(absent_list["fallback_allowed"], json!(false));
            assert!(!absent_sock.exists(), "absent socket must never be created");
        }

        #[test]
        fn linked_window_deduplicates_pane_and_preserves_all_locations() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "linked");
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "s1",
                "-n",
                "shared",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo LINKED_PANE_NEEDLE; sleep 30'",
            ]);
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "s2",
                "-n",
                "other",
                "sh -c 'echo OTHER_PANE_TEXT; sleep 30'",
            ]);
            srv.run(&["link-window", "-s", "s1:0", "-t", "s2:1"]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("main".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "main", "tmux:%0", "LINKED_PANE_NEEDLE");

            let listed = terminal_readonly_call_with_config(&cfg, TERMINAL_LIST_METHOD, &json!({}));
            assert_eq!(listed["ok"], json!(true), "{listed}");
            let terminals = listed["terminals"].as_array().unwrap();
            // 2 real panes (%0 linked in s1 & s2, %1 only in s2) -> NOT 3.
            assert_eq!(terminals.len(), 2, "{listed}");
            let linked = terminals.iter().find(|t| t["pane_id"] == "%0").unwrap();
            assert_eq!(linked["linked_locations_count"], json!(2));
            let locs = linked["locations"].as_array().unwrap();
            assert_eq!(locs.len(), 2);
            let session_names: Vec<&str> = locs
                .iter()
                .map(|loc| loc["session_name"].as_str().unwrap())
                .collect();
            assert!(session_names.contains(&"s1"));
            assert!(session_names.contains(&"s2"));

            // Search finds the linked pane's needle exactly once.
            let searched = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_SEARCH_METHOD,
                &json!({"query": "LINKED_PANE_NEEDLE"}),
            );
            assert_eq!(searched["ok"], json!(true), "{searched}");
            assert_eq!(searched["runtime"], json!("tmux"));
            assert_eq!(searched["fallback_allowed"], json!(false));
            assert_eq!(searched["match_count"], json!(1), "{searched}");
            assert_eq!(searched["searched_panes"], json!(2));
        }

        #[test]
        fn rename_invalidates_human_selector_conflict_rejected_and_restart_invalidates_terminal_ref()
         {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "gen");
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "orig",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo GEN_ONE_MARKER; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("dev".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "dev", "tmux:%0", "GEN_ONE_MARKER");

            let listed = terminal_readonly_call_with_config(&cfg, TERMINAL_LIST_METHOD, &json!({}));
            let pane = &listed["terminals"][0];
            let old_ref = pane["terminal_ref"].as_str().unwrap().to_owned();
            let old_gen = pane["endpoint_generation"].as_str().unwrap().to_owned();

            // Exact human selector works before rename.
            let read_sel = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"target": "tmux:orig:0.0"}),
            );
            assert_eq!(read_sel["ok"], json!(true), "{read_sel}");

            // Conflicting selector + terminal_ref fails with invalid_params (not silently ignored).
            let conflict_sel = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "terminal_ref": &old_ref,
                    "target": "tmux:other_session:0.0",
                }),
            );
            assert_eq!(conflict_sel["ok"], json!(false), "{conflict_sel}");
            assert_eq!(conflict_sel["code"], json!("invalid_params"));

            let conflict_pid = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "terminal_ref": &old_ref,
                    "target": "tmux:%99",
                }),
            );
            assert_eq!(conflict_pid["ok"], json!(false), "{conflict_pid}");
            assert_eq!(conflict_pid["code"], json!("invalid_params"));

            // Rename session: old human selector fails closed, stable terminal_ref still works.
            srv.run(&["rename-session", "-t", "orig", "renamed"]);
            let stale_sel = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"target": "tmux:orig:0.0"}),
            );
            assert_eq!(stale_sel["ok"], json!(false));
            assert_eq!(stale_sel["code"], json!("target_not_found"));
            assert_eq!(stale_sel["runtime"], json!("tmux"));
            assert_eq!(stale_sel["fallback_allowed"], json!(false));

            let still_valid = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": &old_ref}),
            );
            assert_eq!(still_valid["ok"], json!(true), "{still_valid}");

            // Restart tmux server on the SAME socket path: old terminal_ref & expected_generation
            // must fail closed with stale_target.
            srv.kill_server().unwrap();
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "renamed",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo GEN_TWO_MARKER; sleep 30'",
            ]);
            wait_for_pane_text(&cfg, "dev", "tmux:%0", "GEN_TWO_MARKER");

            let stale_ref = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"terminal_ref": &old_ref}),
            );
            assert_eq!(stale_ref["ok"], json!(false), "{stale_ref}");
            assert_eq!(stale_ref["code"], json!("stale_target"));
            assert_eq!(stale_ref["runtime"], json!("tmux"));
            assert_eq!(stale_ref["fallback_allowed"], json!(false));

            let stale_gen = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "dev",
                    "target": "tmux:%0",
                    "expected_generation": &old_gen,
                }),
            );
            assert_eq!(stale_gen["ok"], json!(false), "{stale_gen}");
            assert_eq!(stale_gen["code"], json!("stale_target"));
        }

        #[test]
        fn alternate_screen_and_history_truncation_report_honest_bounds() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "trunc");
            // Pane 0: 30 numbered lines in a 5-row pane -> history_size > 20.
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "hist",
                "-x",
                "80",
                "-y",
                "5",
                "sh -c 'i=1; while [ $i -le 30 ]; do printf \"\\033[32mhist-line-%02d\\033[0m\\n\" $i; i=$((i+1)); done; sleep 30'",
            ]);
            // Pane 1: alternate screen active.
            srv.run(&[
                "new-window",
                "-t",
                "hist",
                "-n",
                "alt",
                "sh -c 'printf \"\\033[?1049h\\033[31mALT_SCREEN_MARKER\\033[0m\\n\"; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("t".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "t", "tmux:hist:0.0", "hist-line-30");
            wait_for_pane_text(&cfg, "t", "tmux:hist:1.0", "ALT_SCREEN_MARKER");

            // History read with tight line limit -> truncated=true, complete=false, plain text only.
            let hist_trunc = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "t",
                    "target": "tmux:hist:0.0",
                    "source": "history",
                    "lines": 8,
                }),
            );
            assert_eq!(hist_trunc["ok"], json!(true), "{hist_trunc}");
            assert_eq!(hist_trunc["status"], json!("truncated"));
            assert_eq!(hist_trunc["complete"], json!(false));
            assert_eq!(hist_trunc["truncated"], json!(true));
            assert_eq!(hist_trunc["plain_text"], json!(true));
            assert!(hist_trunc["omitted_history_lines"].as_u64().unwrap() > 0);
            let hist_text = hist_trunc["text"].as_str().unwrap();
            assert!(hist_text.contains("hist-line-30"));
            assert!(!hist_text.contains('\x1b'));

            // Tight byte cap -> truncated=true and bytes_returned <= max_bytes.
            let byte_trunc = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "t",
                    "target": "tmux:hist:0.0",
                    "source": "visible",
                    "max_bytes": 16,
                }),
            );
            assert_eq!(byte_trunc["ok"], json!(true), "{byte_trunc}");
            assert_eq!(byte_trunc["status"], json!("truncated"));
            assert_eq!(byte_trunc["truncated"], json!(true));
            assert!(byte_trunc["bytes_returned"].as_u64().unwrap() <= 16);

            // Alternate screen with source="history" -> status="unavailable", degraded=true,
            // without switching screens or emitting ANSI.
            let alt_hist = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({
                    "backend_instance": "t",
                    "target": "tmux:hist:1.0",
                    "source": "history",
                }),
            );
            assert_eq!(alt_hist["ok"], json!(true), "{alt_hist}");
            assert_eq!(alt_hist["alternate_screen"], json!(true));
            assert_eq!(alt_hist["status"], json!("unavailable"));
            assert_eq!(alt_hist["complete"], json!(false));
            assert_eq!(alt_hist["degraded"], json!(true));
            assert_eq!(
                alt_hist["degraded_reason"],
                json!("alternate_screen_history_unavailable")
            );
            assert_eq!(alt_hist["captured_source"], json!("visible_alternate_only"));
            let alt_text = alt_hist["text"].as_str().unwrap();
            assert!(alt_text.contains("ALT_SCREEN_MARKER"));
            assert!(!alt_text.contains('\x1b'));
        }

        #[test]
        fn configured_after_hooks_are_rejected_across_global_session_window_and_pane_scopes() {
            let Some(tmux_bin) = require_live_tmux() else {
                return;
            };
            let srv = TestTmuxServer::new(&tmux_bin, "hooks");
            srv.run(&[
                "new-session",
                "-d",
                "-s",
                "h1",
                "-x",
                "80",
                "-y",
                "10",
                "sh -c 'echo HOOK_TEST_MARKER; sleep 30'",
            ]);
            srv.run(&[
                "new-window",
                "-t",
                "h1:1",
                "sh -c 'echo SECOND_PANE; sleep 30'",
            ]);

            let mut cfg = TerminalsConfig::default();
            cfg.tmux.insert("hooked".to_owned(), srv.socket_str());
            wait_for_pane_text(&cfg, "hooked", "tmux:%0", "HOOK_TEST_MARKER");

            // 1. Session-level after-capture-pane hook -> rejected fail-closed.
            srv.run(&[
                "set-hook",
                "-t",
                "h1",
                "after-capture-pane",
                "display-message -p hook",
            ]);
            let session_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(session_hook_err["ok"], json!(false), "{session_hook_err}");
            assert_eq!(session_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(session_hook_err["runtime"], json!("tmux"));
            assert_eq!(session_hook_err["fallback_allowed"], json!(false));

            // Remove session hook -> clean again.
            srv.run(&["set-hook", "-u", "-t", "h1", "after-capture-pane"]);
            let clean_again = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(clean_again["ok"], json!(true), "{clean_again}");

            // 2. Window-scope hooks that cannot fire on slice-1 read commands
            //    (`pane-mode-changed`) live only in the explicit window table. The
            //    window layer must classify them without refusing the endpoint, which
            //    also proves that layer is actually queried.
            srv.run(&[
                "set-hook",
                "-w",
                "-t",
                "@0",
                "pane-mode-changed",
                "display-message -p mode",
            ]);
            // 3. Pane-scope hooks (`pane-died`) live only in the explicit pane table;
            //    same classification-only expectation.
            srv.run(&[
                "set-hook",
                "-p",
                "-t",
                "%1",
                "pane-died",
                "display-message -p died",
            ]);
            let non_read_hooks = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(non_read_hooks["ok"], json!(true), "{non_read_hooks}");
            srv.run(&["set-hook", "-u", "-w", "-t", "@0", "pane-mode-changed"]);
            srv.run(&["set-hook", "-u", "-p", "-t", "%1", "pane-died"]);

            // 4. Window-level after-capture-pane hook (`set-hook -w`) -> rejected.
            //    tmux fixes a hook's scope by its name, so this write lands in the
            //    session table and only the target-resolved window view reports it;
            //    `show-hooks -w` alone returns nothing (the defect this covers).
            srv.run(&[
                "set-hook",
                "-w",
                "-t",
                "@1",
                "after-capture-pane",
                "display-message -p window-hook",
            ]);
            let window_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_LIST_METHOD,
                &json!({"backend_instance": "hooked"}),
            );
            assert_eq!(window_hook_err["ok"], json!(false), "{window_hook_err}");
            assert_eq!(window_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(window_hook_err["runtime"], json!("tmux"));
            assert_eq!(window_hook_err["fallback_allowed"], json!(false));
            srv.run(&["set-hook", "-u", "-w", "-t", "@1", "after-capture-pane"]);

            // 5. Pane-level after-capture-pane hook (`set-hook -p -t <pane>`) -> rejected.
            srv.run(&[
                "set-hook",
                "-p",
                "-t",
                "%1",
                "after-capture-pane",
                "display-message -p pane-hook",
            ]);
            let pane_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"backend_instance": "hooked", "target": "tmux:%1"}),
            );
            assert_eq!(pane_hook_err["ok"], json!(false), "{pane_hook_err}");
            assert_eq!(pane_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(pane_hook_err["runtime"], json!("tmux"));
            assert_eq!(pane_hook_err["fallback_allowed"], json!(false));
            srv.run(&["set-hook", "-u", "-p", "-t", "%1", "after-capture-pane"]);

            // 6. Global-level after-list-panes hook -> rejected fail-closed.
            srv.run(&[
                "set-hook",
                "-g",
                "after-list-panes",
                "display-message -p global-hook",
            ]);
            let global_hook_err = terminal_readonly_call_with_config(
                &cfg,
                TERMINAL_READ_METHOD,
                &json!({"backend_instance": "hooked", "target": "tmux:%0"}),
            );
            assert_eq!(global_hook_err["ok"], json!(false), "{global_hook_err}");
            assert_eq!(global_hook_err["code"], json!("tmux_hooks_present"));
            assert_eq!(global_hook_err["runtime"], json!("tmux"));
            assert_eq!(global_hook_err["fallback_allowed"], json!(false));
        }
    }
}
