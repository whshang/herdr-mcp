//! Unified read-only terminal router (`herdr_mcp.terminal.{list,read,search}`, issue #1120 slices B+C).
//!
//! One public contract fans out over every registered read-only terminal backend:
//! tmux (`config.terminals.tmux`, slice A) and Rex (`config.terminals.rex`, slice C).
//!
//! Contract invariants:
//! - **Backends are strictly read-only.** This module never routes write-shaped verbs;
//!   `write_refusal` shapes explicit refusals for callers probing mutation methods.
//! - **Unified identity.** tmux canonical targets `tmux:%<pane>` / `tmux:<session>:<window>.<pane>`
//!   and rex canonical targets `rex:<session>/<block>` are both parseable; opaque generation-bound
//!   references `tmux_ref_v1:*` / `rex_ref_v1:*` pin endpoint identity, endpoint generation and
//!   object identity. `endpoint_identity` is always the hashed form (`tmux_ep_*` / `rex_ep_*`);
//!   raw socket paths never appear in output. `expected_generation` matches the endpoint generation
//!   string or the object generation string of the resolved object.
//! - **Aggregate fan-out.** `list`/`search` without a single target fan out over all registered
//!   endpoints of all backends under one shared 15s deadline. A single endpoint failure degrades to
//!   a partial result (other endpoints still answer); a single explicitly selected endpoint fails
//!   closed. Rex fan-out runs one single-threaded runtime per endpoint on a bounded blocking pool so
//!   the synchronous MCP dispatcher is never blocked by rex waits.
//! - **Local machine only.** Any non-empty `machine` is rejected (`cross_machine_unsupported`)
//!   before any endpoint is touched. Cross-machine routing is issue #1122 scope, not this slice.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::config::{Config, TerminalsConfig};
use crate::paths::RuntimePaths;
use crate::progressive_skills::{
    TERMINAL_LIST_METHOD, TERMINAL_READ_METHOD, TERMINAL_SEARCH_METHOD,
};
use crate::rex_terminal::{self, RexEndpoint};
use crate::runtime_adapter::AdmittedBackendConfig;
use crate::tmux_terminal::{
    self, EndpointProbe, TmuxError, TmuxPane, apply_timeout_flags, capture_pane_snapshot,
    endpoint_identity_for_socket, optional_bool, optional_endpoint_alias,
    optional_non_empty_string, optional_read_source, optional_usize_in_range,
    probe_and_list_endpoint, reject_cross_machine, required_search_query, resolve_single_pane,
    resolve_tmux_binary, search_literal_lines, truncate_utf8_prefix, validate_params_object,
};

/// Shared overall deadline for one routed call, identical to the tmux slice.
pub(crate) const TERMINAL_OVERALL_DEADLINE: Duration = Duration::from_secs(15);

const LIST_DEFAULT_LIMIT: usize = 100;
const LIST_MAX_LIMIT: usize = 200;
const READ_DEFAULT_LINES: usize = 120;
const READ_MAX_LINES: usize = 2000;
const READ_MAX_BYTES: usize = 256 * 1024;
const READ_DEFAULT_MAX_BYTES: usize = 32 * 1024;
const SEARCH_MAX_MATCHES: usize = 200;
const SEARCH_DEFAULT_MAX_MATCHES: usize = 50;
const SEARCH_MAX_PANES: usize = 50;
const SEARCH_DEFAULT_MAX_PANES: usize = 25;
const SEARCH_LINE_EXCERPT_MAX_BYTES: usize = 512;
/// Bounded pool for rex endpoint fan-out: parallel enough for realistic
/// registries, small enough to never pressure a 16GB developer machine.
const REX_FANOUT_MAX_THREADS: usize = 8;

fn capabilities_json() -> Value {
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

/// Runtime tag for a routed response: the backend that actually answered, or
/// "terminal" when the answer aggregates or rejects before any backend is chosen.
fn runtime_tag(terminals: &TerminalsConfig) -> &'static str {
    match (terminals.tmux.is_empty(), terminals.rex.is_empty()) {
        (false, true) => "tmux",
        (true, false) => "rex",
        (true, true) => "tmux",
        (false, false) => "terminal",
    }
}

/// Router-level parameter error. Shape matches the tmux slice errors, with the
/// neutral runtime tag since no backend has been chosen yet.
fn router_error_json(method: &str, code: &'static str, message: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "code": code,
        "method": method,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": message.into(),
    })
}

fn rex_error_json(method: &str, err: &rex_terminal::RexError) -> Value {
    let mut obj = json!({
        "ok": false,
        "code": err.kind,
        "method": method,
        "runtime": "rex",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": err.retryable,
        "message": err.message,
    });
    apply_timeout_flags(&mut obj, err.kind, false);
    obj
}

/// Explicit refusal for remote/Edge/relay callers. The terminal read-only
/// contract is local-loopback-only in this slice; cross-machine admission is
/// #1122 scope. Backend-neutral runtime tag: no backend is ever chosen.
pub fn terminal_remote_caller_refusal(method: &str) -> Value {
    json!({
        "ok": false,
        "code": "local_loopback_required",
        "method": method,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": "herdr_mcp.terminal.* read-only endpoints are restricted to local loopback callers; remote and Edge/relay callers are refused",
        "incomplete": false,
        "deadline_exceeded": false,
    })
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

/// Entrypoint wired from `herdr_call` in `mcp.rs`.
pub fn terminal_readonly_call(
    admitted_config: Option<&AdmittedBackendConfig>,
    method: &str,
    params: &Value,
) -> Value {
    let terminals = match load_terminals_config(admitted_config) {
        Ok(terminals) => terminals,
        Err(error) => return router_error_json(method, "config_load_failed", error),
    };
    terminal_readonly_call_with_config(&terminals, method, params)
}

/// Namespace entrypoint used by `herdr_call` dispatch: the three read methods
/// route to backends; every other verb in the `herdr_mcp.terminal.*` namespace
/// — write-shaped or unknown — is an explicit structured refusal shaped BEFORE
/// any backend process or socket is ever touched. The backends are strictly
/// read-only: writes, input, resize, attach-mutation, split/kill, data channels
/// and CLI capture are all out of contract.
pub fn terminal_namespace_call(
    admitted_config: Option<&AdmittedBackendConfig>,
    method: &str,
    params: &Value,
) -> Value {
    if crate::progressive_skills::is_terminal_readonly_method(method) {
        return terminal_readonly_call(admitted_config, method, params);
    }
    terminal_write_refusal(method)
}

/// Explicit refusal for write-shaped and unknown verbs in the terminal
/// namespace. Never routed, never partial: the operation is refused in full
/// before any backend interaction.
pub fn terminal_write_refusal(method: &str) -> Value {
    // The method string is caller-controlled input echoed back in the error:
    // control characters and unbounded length must never be replayed raw.
    let sanitized: String = method
        .chars()
        .filter(|c| !c.is_control())
        .take(96)
        .collect();
    json!({
        "ok": false,
        "code": "write_refused",
        "method": sanitized,
        "runtime": "terminal",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": format!("terminal backends are strictly read-only in this slice; refusing '{sanitized}'. Writes, input, resize, attach-mutation, data channels and CLI capture are out of contract"),
        "incomplete": false,
        "deadline_exceeded": false,
        "capabilities": capabilities_json(),
    })
}

/// Pure config-injected entrypoint (also used directly by unit/integration tests).
pub(crate) fn terminal_readonly_call_with_config(
    terminals: &TerminalsConfig,
    method: &str,
    params: &Value,
) -> Value {
    terminal_readonly_call_with_deadline(
        terminals,
        method,
        params,
        Instant::now() + TERMINAL_OVERALL_DEADLINE,
    )
}

pub(crate) fn terminal_readonly_call_with_deadline(
    terminals: &TerminalsConfig,
    method: &str,
    params: &Value,
    deadline: Instant,
) -> Value {
    match method {
        TERMINAL_LIST_METHOD => handle_list(terminals, params, deadline),
        TERMINAL_READ_METHOD => handle_read(terminals, params, deadline),
        TERMINAL_SEARCH_METHOD => handle_search(terminals, params, deadline),
        _ => router_error_json(
            method,
            "unknown_terminal_method",
            format!("unsupported terminal method '{method}'"),
        ),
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

// ---------------------------------------------------------------------------
// Endpoint selection and backend discrimination
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Backend {
    Tmux,
    Rex,
}

/// Unified endpoint selection across both registries. `backend_instance` names
/// exactly one registered endpoint of exactly one backend; collision across
/// backends is impossible by config validation but is still refused here.
fn select_endpoints<'a>(
    terminals: &'a TerminalsConfig,
    backend_instance: Option<&'a str>,
) -> Result<Vec<(Backend, &'a str, &'a str)>, TmuxError> {
    if let Some(alias) = backend_instance {
        let in_tmux = terminals.tmux.contains_key(alias);
        let in_rex = terminals.rex.contains_key(alias);
        match (in_tmux, in_rex) {
            (true, false) => {
                let socket = terminals.tmux.get(alias).expect("checked above");
                return Ok(vec![(Backend::Tmux, alias, socket.as_str())]);
            }
            (false, true) => {
                let socket = terminals.rex.get(alias).expect("checked above");
                return Ok(vec![(Backend::Rex, alias, socket.as_str())]);
            }
            (true, true) => {
                return Err(TmuxError::new(
                    "ambiguous_endpoint",
                    format!("endpoint alias '{alias}' is registered for multiple backends"),
                ));
            }
            (false, false) => {
                return Err(TmuxError::new(
                    "endpoint_not_registered",
                    format!(
                        "endpoint '{alias}' is not registered in config.terminals.tmux or config.terminals.rex"
                    ),
                ));
            }
        }
    }
    let mut selected = Vec::new();
    for (alias, socket) in &terminals.tmux {
        selected.push((Backend::Tmux, alias.as_str(), socket.as_str()));
    }
    for (alias, socket) in &terminals.rex {
        selected.push((Backend::Rex, alias.as_str(), socket.as_str()));
    }
    Ok(selected)
}

/// Which backend a single-target read/search resolves to.
enum SingleRoute {
    Tmux,
    Rex(String),
}

/// Discriminates the backend for a single-target read/search before touching
/// any endpoint, using (in priority order) target prefix, terminal_ref scheme,
/// backend_instance registration and expected_generation prefix. Conflicting
/// hints are invalid; absence of every hint defers to endpoint-count
/// disambiguation.
fn discriminate_single_route(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
) -> Result<SingleRoute, TmuxError> {
    fn invalid_target_error(message: String) -> TmuxError {
        TmuxError::new("invalid_target", message)
    }

    let explicit_alias = optional_endpoint_alias(object, "backend_instance")?;
    let raw_ref = optional_non_empty_string(object, "terminal_ref", 512)?;
    let raw_target = optional_non_empty_string(object, "target", 256)?;
    let expected_generation = optional_non_empty_string(object, "expected_generation", 256)?;

    if raw_ref.is_none() && raw_target.is_none() {
        return Err(TmuxError::new(
            "invalid_params",
            "requires 'target' (e.g. 'tmux:%0', 'rex:<session>/<block>') or 'terminal_ref'",
        ));
    }

    let mut votes: Vec<Backend> = Vec::new();
    if let Some(target) = raw_target.as_deref() {
        if target.starts_with("tmux:") {
            votes.push(Backend::Tmux);
        } else if target.starts_with("rex:") {
            votes.push(Backend::Rex);
        } else {
            return Err(invalid_target_error(format!(
                "target '{target}' is neither a tmux canonical target ('tmux:...') nor a rex canonical target ('rex:...')"
            )));
        }
    }
    if let Some(reference) = raw_ref.as_deref() {
        if reference.starts_with("tmux_ref_v1|") {
            votes.push(Backend::Tmux);
        } else if reference.starts_with("rex_ref_v1|") {
            votes.push(Backend::Rex);
        }
        // Unknown opaque refs do not vote: the backend parser rejects them itself.
    }
    if let Some(alias) = explicit_alias.as_deref() {
        let in_tmux = terminals.tmux.contains_key(alias);
        let in_rex = terminals.rex.contains_key(alias);
        if in_tmux && in_rex {
            return Err(TmuxError::new(
                "ambiguous_endpoint",
                format!("endpoint alias '{alias}' is registered for multiple backends"),
            ));
        }
        if in_tmux {
            votes.push(Backend::Tmux);
        }
        if in_rex {
            votes.push(Backend::Rex);
        }
        // Unregistered alias: the backend resolver reports endpoint_not_registered.
    }
    if let Some(generation) = expected_generation.as_deref() {
        if generation.starts_with("tmuxgen_") {
            votes.push(Backend::Tmux);
        } else if generation.starts_with("rexgen_") {
            votes.push(Backend::Rex);
        }
    }

    let backend = if votes.contains(&Backend::Tmux) && votes.contains(&Backend::Rex) {
        return Err(invalid_target_error(
            "conflicting target hints: target/terminal_ref/backend_instance/expected_generation name different backends"
                .to_owned(),
        ));
    } else if let Some(vote) = votes.first() {
        *vote
    } else {
        // No usable hint: disambiguate by the number of registered endpoints.
        match (terminals.tmux.len(), terminals.rex.len()) {
            (0, 0) => {
                return Err(TmuxError::new(
                    "endpoint_not_registered",
                    "no terminal endpoints are registered in config.terminals.tmux or config.terminals.rex",
                ));
            }
            (1, 0) => Backend::Tmux,
            (0, 1) => Backend::Rex,
            _ => {
                return Err(TmuxError::new(
                    "ambiguous_endpoint",
                    "multiple terminal endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                ));
            }
        }
    };

    let alias = match explicit_alias.as_deref() {
        Some(alias) => Some(alias.to_owned()),
        None => {
            let registry = match backend {
                Backend::Tmux => &terminals.tmux,
                Backend::Rex => &terminals.rex,
            };
            match registry.len() {
                0 => {
                    return Err(TmuxError::new(
                        "endpoint_not_registered",
                        format!(
                            "no {} endpoints are registered",
                            if backend == Backend::Tmux {
                                "tmux"
                            } else {
                                "rex"
                            }
                        ),
                    ));
                }
                1 => registry.keys().next().cloned(),
                _ => {
                    // tmux terminal_ref embeds its endpoint alias; rex refs carry
                    // theirs too, so a ref-read is never ambiguous — the backend
                    // resolver validates it against the registry. Only bare
                    // targets need explicit disambiguation here.
                    if raw_ref.is_none() {
                        return Err(TmuxError::new(
                            "ambiguous_endpoint",
                            format!(
                                "multiple {} endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
                                if backend == Backend::Tmux {
                                    "tmux"
                                } else {
                                    "rex"
                                }
                            ),
                        ));
                    }
                    None
                }
            }
        }
    };
    Ok(match backend {
        Backend::Tmux => SingleRoute::Tmux,
        Backend::Rex => SingleRoute::Rex(alias.unwrap_or_default()),
    })
}

// ---------------------------------------------------------------------------
// Rex bridging: bounded blocking pool, one single-threaded runtime per endpoint
// ---------------------------------------------------------------------------

/// One rex endpoint job outcome inside the fanout bridge.
enum RexOutcome {
    /// The rex adapter answered with a typed error.
    Adapter(rex_terminal::RexError),
    /// The adapter never finished within the shared deadline plus grace.
    Stuck,
}

/// Runs one rex operation on the endpoint, inside the thread's own
/// single-threaded Tokio runtime. The MCP dispatcher is synchronous and there
/// is no ambient runtime in this process, so each rex endpoint operation gets
/// exactly one confined runtime per call — never a shared runtime that a stuck
/// endpoint could poison.
#[cfg(unix)]
fn run_rex_thread(
    endpoint: RexEndpoint,
    operation: &'static str,
    params: Value,
    budget: Duration,
) -> Result<Value, rex_terminal::RexError> {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            return Err(rex_terminal::RexError::new(
                "internal_error",
                format!("failed to start the rex endpoint runtime: {error}"),
            ));
        }
    };
    runtime.block_on(rex_terminal::rex_terminal_call_result(
        &endpoint, operation, params, budget,
    ))
}

/// Spawns rex fan-out jobs: one thread per endpoint, at most
/// `REX_FANOUT_MAX_THREADS` per chunk. Returns the spawned handles in order.
#[cfg(unix)]
fn spawn_rex_jobs(
    jobs: &[(String, String, Option<Value>)],
    operation: &'static str,
    params: &Value,
    deadline: Instant,
) -> Vec<std::thread::JoinHandle<Result<Value, rex_terminal::RexError>>> {
    let mut handles = Vec::with_capacity(jobs.len());
    for (alias, socket_path, params_override) in jobs {
        let alias = alias.clone();
        let socket_path = socket_path.clone();
        let params = params_override.clone().unwrap_or_else(|| params.clone());
        let budget = deadline.saturating_duration_since(Instant::now());
        handles.push(std::thread::spawn(move || {
            let endpoint = match RexEndpoint::new(&alias, std::path::PathBuf::from(&socket_path)) {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    return Err(rex_terminal::RexError::new("invalid_endpoint", err.message));
                }
            };
            run_rex_thread(endpoint, operation, params, budget)
        }));
    }
    handles
}

/// Joins rex fan-out handles with the shared deadline. Each finished handle is
/// joined exactly once; a handle still running past `deadline` + grace is
/// reported `Stuck` and abandoned (its runtime and socket state are confined to
/// that thread and drop when the operation unwinds).
#[cfg(unix)]
fn join_rex_jobs(
    jobs: &[(String, String, Option<Value>)],
    handles: Vec<std::thread::JoinHandle<Result<Value, rex_terminal::RexError>>>,
    deadline: Instant,
) -> Vec<(String, Result<Value, RexOutcome>)> {
    let grace = deadline + Duration::from_secs(2);
    let mut pending: Vec<(String, _)> = jobs
        .iter()
        .map(|(alias, _, _)| alias.clone())
        .zip(handles)
        .collect();
    let mut done: Vec<(String, Result<Value, RexOutcome>)> = Vec::new();
    while !pending.is_empty() {
        let mut still_pending = Vec::new();
        for (alias, handle) in pending {
            if handle.is_finished() {
                let outcome = match handle.join() {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(err)) => Err(RexOutcome::Adapter(err)),
                    Err(_) => Err(RexOutcome::Adapter(rex_terminal::RexError::new(
                        "internal_error",
                        "rex endpoint operation panicked inside its isolated runtime",
                    ))),
                };
                done.push((alias, outcome));
            } else if Instant::now() >= grace {
                done.push((alias, Err(RexOutcome::Stuck)));
            } else {
                still_pending.push((alias, handle));
            }
        }
        pending = still_pending;
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    done
}

#[cfg(not(unix))]
fn rex_unsupported_json() -> Value {
    json!({
        "ok": false,
        "code": "rex_unsupported_platform",
        "runtime": "rex",
        "fallback_allowed": false,
        "delivery_state": "not_delivered",
        "retryable": false,
        "message": "local rex Unix sockets are only supported on Unix platforms",
    })
}

/// Single rex read/search entry: synchronous bridge over the one-endpoint fanout.
fn run_rex_single(
    method: &str,
    endpoint: RexEndpoint,
    operation: &'static str,
    params: Value,
    budget: Duration,
) -> Value {
    #[cfg(not(unix))]
    {
        let _ = (endpoint, operation, params, budget, method);
        return rex_unsupported_json();
    }
    #[cfg(unix)]
    {
        let alias = endpoint.alias.clone();
        let socket_path = endpoint.socket_path.display().to_string();
        let jobs = vec![(alias.clone(), socket_path, None)];
        let deadline = Instant::now() + budget;
        let handles = spawn_rex_jobs(&jobs, operation, &params, deadline);
        // Drop the pre-constructed endpoint — validation happens inside the job.
        drop(endpoint);
        let mut results = join_rex_jobs(&jobs, handles, deadline);
        let (_, outcome) = results.pop().expect("one job, one outcome");
        match outcome {
            Ok(value) => value,
            Err(RexOutcome::Adapter(err)) => rex_error_json(method, &err),
            Err(RexOutcome::Stuck) => json!({
                "ok": false,
                "code": "deadline_exceeded",
                "runtime": "rex",
                "fallback_allowed": false,
                "delivery_state": "not_delivered",
                "retryable": true,
                "message": format!("rex endpoint '{alias}' did not finish within its deadline budget"),
                "incomplete": true,
                "deadline_exceeded": true,
            }),
        }
    }
}

fn rex_endpoint_for(alias: &str, socket_path: &str) -> Result<RexEndpoint, TmuxError> {
    RexEndpoint::new(alias, std::path::PathBuf::from(socket_path)).map_err(|err| {
        TmuxError::new(
            "invalid_endpoint",
            format!(
                "registered rex endpoint '{alias}' is invalid: {}",
                err.message
            ),
        )
    })
}

fn remaining_budget(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn params_without_machine(object: &Map<String, Value>) -> Value {
    let mut clone = object.clone();
    clone.remove("machine");
    Value::Object(clone)
}

/// Flattens one rex `list` response (sessions nesting blocks) into unified
/// terminal entries aligned with the tmux entry shape. Non-terminal blocks
/// are inventoried too (they are real objects on the endpoint) but flagged
/// `is_terminal: false`; identity keys mirror the tmux contract.
#[cfg(unix)]
fn flatten_rex_list_entries(value: &mut Value, alias: &str, socket_path: &str) -> Vec<Value> {
    let hashed_identity = rex_terminal::hashed_endpoint_identity(socket_path);
    let endpoint_generation = value["endpoint_generation_string"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let mut entries = Vec::new();
    let Some(sessions) = value.get_mut("sessions").and_then(Value::as_array_mut) else {
        return entries;
    };
    for session in sessions {
        let session_id = session["session_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let session_label = session.get("label").cloned().unwrap_or(Value::Null);
        let Some(blocks) = session.get_mut("blocks").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in std::mem::take(blocks) {
            let block_id = block["block_id"].as_str().unwrap_or_default().to_owned();
            let canonical = block["canonical"].as_str().unwrap_or_default().to_owned();
            // Same construction as rex object_generation_string: endpoint
            // generation + immutable object ids (content binding is the
            // snapshot id's job, not the generation's).
            let object_generation = format!("{endpoint_generation}:{session_id}:{block_id}");
            entries.push(json!({
                "runtime": "rex",
                "backend_kind": "rex",
                "backend_instance": alias,
                "endpoint_identity": hashed_identity,
                "endpoint_generation": endpoint_generation,
                "pane_id": block_id,
                "session_label": session_label,
                "block_label": block.get("label").cloned().unwrap_or(Value::Null),
                "canonical": canonical,
                "target": canonical,
                "terminal_ref": block["terminal_ref"],
                "object_generation": object_generation,
                "is_terminal": block["is_terminal"],
                "creator_name": block.get("creator_name").cloned().unwrap_or(Value::Null),
                "nesting": block["nesting"],
                "capabilities": capabilities_json(),
            }));
        }
    }
    entries
}

// ---------------------------------------------------------------------------
// terminal.list
// ---------------------------------------------------------------------------

fn handle_list(terminals: &TerminalsConfig, params: &Value, deadline: Instant) -> Value {
    handle_list_with_resolver(terminals, params, deadline, resolve_tmux_binary)
}

fn handle_list_with_resolver(
    terminals: &TerminalsConfig,
    params: &Value,
    deadline: Instant,
    tmux_bin_resolver: fn() -> Result<std::path::PathBuf, TmuxError>,
) -> Value {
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

    let runtime = runtime_tag(terminals);
    let selected_endpoints = match select_endpoints(terminals, backend_instance.as_deref()) {
        Ok(endpoints) => endpoints,
        Err(err) => return err.into_json(method),
    };
    if selected_endpoints.is_empty() {
        return json!({
            "ok": true,
            "runtime": runtime,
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
            "capabilities": capabilities_json(),
        });
    }

    let tmux_bin_needed = selected_endpoints
        .iter()
        .any(|(backend, _, _)| *backend == Backend::Tmux);
    let rex_selected = selected_endpoints
        .iter()
        .any(|(backend, _, _)| *backend == Backend::Rex);
    // A missing tmux executable must not starve rex endpoints: when both
    // backends are registered the tmux failure degrades into per-endpoint
    // failure summaries instead of a whole-answer error. With tmux-only
    // selection the original fail-closed behavior is kept.
    let tmux_bin = if tmux_bin_needed {
        match tmux_bin_resolver() {
            Ok(bin) => Some(Ok(bin)),
            Err(err) => {
                if rex_selected {
                    Some(Err(err))
                } else {
                    return err.into_json(method);
                }
            }
        }
    } else {
        None
    };

    // Split fan-out: tmux endpoints run inline on this thread; rex endpoints
    // each run on their own runtime thread, joined within the shared deadline.
    let mut endpoint_summaries: Vec<Value> = Vec::with_capacity(selected_endpoints.len());
    let mut all_panes: Vec<Value> = Vec::new();
    let mut partial_failures = 0usize;
    let mut deadline_exceeded = false;

    struct RexJob {
        alias: String,
        socket_path: String,
    }
    let mut rex_jobs: Vec<RexJob> = Vec::new();
    let rex_params = params_without_machine(object);

    for (backend, alias, socket_path) in &selected_endpoints {
        match backend {
            Backend::Tmux => {
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    partial_failures += 1;
                    endpoint_summaries.push(json!({
                        "ok": false,
                        "backend_kind": "tmux",
                        "backend_instance": alias,
                        "endpoint_identity": endpoint_identity_for_socket(socket_path),
                        "code": "deadline_exceeded",
                        "retryable": true,
                        "message": "overall terminal.list deadline exceeded before probing this endpoint",
                    }));
                    continue;
                }
                let tmux_bin = match tmux_bin
                    .as_ref()
                    .expect("tmux resolution recorded when needed")
                {
                    Ok(bin) => bin,
                    Err(err) => {
                        partial_failures += 1;
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "tmux",
                            "backend_instance": alias,
                            "endpoint_identity": endpoint_identity_for_socket(socket_path),
                            "code": err.code,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                        continue;
                    }
                };
                match probe_and_list_endpoint(tmux_bin, alias, socket_path, deadline) {
                    Ok((probe, panes)) => {
                        endpoint_summaries.push(json!({
                            "ok": true,
                            "backend_kind": "tmux",
                            "backend_instance": probe.alias,
                            "endpoint_identity": probe.endpoint_identity,
                            "endpoint_generation": probe.endpoint_generation,
                            "tmux_version": probe.tmux_version,
                            "pane_count": panes.len(),
                            "capabilities": capabilities_json(),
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
                            "backend_kind": "tmux",
                            "backend_instance": alias,
                            "endpoint_identity": endpoint_identity_for_socket(socket_path),
                            "code": err.code,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                    }
                }
            }
            Backend::Rex => {
                rex_jobs.push(RexJob {
                    alias: (*alias).to_owned(),
                    socket_path: (*socket_path).to_owned(),
                });
            }
        }
    }

    // Run rex endpoint fan-out: one confined runtime thread per endpoint.
    #[cfg(unix)]
    {
        let mut remaining: Vec<(String, String)> = rex_jobs
            .iter()
            .map(|job| (job.alias.clone(), job.socket_path.clone()))
            .collect();
        for chunk in remaining.chunks(REX_FANOUT_MAX_THREADS).map(|c| c.to_vec()) {
            if Instant::now() >= deadline {
                deadline_exceeded = true;
                partial_failures += chunk.len();
                for (alias, socket_path) in &chunk {
                    endpoint_summaries.push(json!({
                        "ok": false,
                        "backend_kind": "rex",
                        "backend_instance": alias,
                        "endpoint_identity": rex_terminal::hashed_endpoint_identity(socket_path),
                        "code": "deadline_exceeded",
                        "retryable": true,
                        "message": "overall terminal.list deadline exceeded before querying this endpoint",
                    }));
                }
                continue;
            }
            let chunk_jobs: Vec<(String, String, Option<Value>)> = chunk
                .iter()
                .map(|(alias, socket)| (alias.clone(), socket.clone(), None))
                .collect();
            let handles = spawn_rex_jobs(&chunk_jobs, "list", &rex_params, deadline);
            for (alias, outcome) in join_rex_jobs(&chunk_jobs, handles, deadline) {
                let socket_path = chunk
                    .iter()
                    .find(|(a, _)| a == &alias)
                    .map(|(_, s)| s.clone())
                    .unwrap_or_default();
                match outcome {
                    Ok(mut value) => {
                        let entries = flatten_rex_list_entries(&mut value, &alias, &socket_path);
                        endpoint_summaries.push(json!({
                            "ok": true,
                            "backend_kind": "rex",
                            "backend_instance": alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                            "endpoint_generation": value["endpoint_generation_string"],
                            "block_count": entries.len(),
                            "capabilities": value["capabilities"],
                        }));
                        all_panes.extend(entries);
                    }
                    Err(RexOutcome::Adapter(err)) => {
                        if err.kind == "deadline_exceeded" {
                            deadline_exceeded = true;
                        }
                        partial_failures += 1;
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "rex",
                            "backend_instance": alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                            "code": err.kind,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                    }
                    Err(RexOutcome::Stuck) => {
                        deadline_exceeded = true;
                        partial_failures += 1;
                        endpoint_summaries.push(json!({
                            "ok": false,
                            "backend_kind": "rex",
                            "backend_instance": alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                            "code": "deadline_exceeded",
                            "retryable": true,
                            "message": "rex endpoint list did not finish within its deadline budget",
                        }));
                    }
                }
            }
        }
        remaining.clear();
    }
    #[cfg(not(unix))]
    for job in &rex_jobs {
        partial_failures += 1;
        endpoint_summaries.push(json!({
            "ok": false,
            "backend_kind": "rex",
            "backend_instance": job.alias,
            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
            "code": "rex_unsupported_platform",
            "retryable": false,
            "message": "local rex Unix sockets are only supported on Unix platforms",
        }));
    }

    // If a single explicit endpoint was requested and failed, fail closed at the top level.
    if backend_instance.is_some() && partial_failures == endpoint_summaries.len() {
        let first = &endpoint_summaries[0];
        let mut response = json!({
            "ok": false,
            "code": first["code"],
            "method": method,
            "runtime": if first["backend_kind"] == json!("rex") { "rex" } else { runtime },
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
        "runtime": runtime,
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

// ---------------------------------------------------------------------------
// terminal.read
// ---------------------------------------------------------------------------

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

    let route = match discriminate_single_route(terminals, object) {
        Ok(route) => route,
        Err(err) => return err.into_json(method),
    };

    match route {
        SingleRoute::Tmux => {
            let tmux_bin = match resolve_tmux_binary() {
                Ok(bin) => bin,
                Err(err) => return err.into_json(method),
            };
            let (probe, pane) = match resolve_single_pane(terminals, &tmux_bin, object, deadline) {
                Ok(resolved) => resolved,
                Err(err) => return err.into_json(method),
            };
            let snapshot = match capture_pane_snapshot(
                &tmux_bin, &probe, &pane, source, lines, max_bytes, deadline,
            ) {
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
        SingleRoute::Rex(alias) => {
            let rex_object = rewrite_rex_target_params(terminals, object, &alias);
            let socket = match resolve_rex_socket(terminals, object, &alias) {
                Ok(socket) => socket,
                Err(err) => return err.into_json(method),
            };
            let endpoint = match rex_endpoint_for(&rex_object.0, &socket) {
                Ok(endpoint) => endpoint,
                Err(err) => return err.into_json(method),
            };
            let budget = remaining_budget(deadline);
            if budget.is_zero() {
                let mut response = rex_error_json(
                    method,
                    &rex_terminal::RexError::new(
                        "deadline_exceeded",
                        "overall terminal.read deadline exceeded before contacting the rex endpoint",
                    )
                    .retryable(),
                );
                response["incomplete"] = json!(true);
                response["deadline_exceeded"] = json!(true);
                return response;
            }
            run_rex_single(method, endpoint, "read", rex_object.1, budget)
        }
    }
}

/// Resolves the registered socket path and effective alias for a rex single
/// target. `terminal_ref` carries its own alias which must be registered;
/// bare targets use the explicit or single registered endpoint.
fn resolve_rex_socket(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    alias_hint: &str,
) -> Result<String, TmuxError> {
    // terminal_ref parsing validates the alias itself inside the rex adapter,
    // but the socket must come from the registry — never from the caller.
    let alias: Option<String> = if alias_hint.is_empty() {
        // Derive the alias from the terminal_ref when present.
        object
            .get("terminal_ref")
            .and_then(Value::as_str)
            .and_then(|reference| {
                rex_terminal::parse_terminal_ref(reference)
                    .ok()
                    .map(|parsed| parsed.backend_instance)
            })
    } else {
        Some(alias_hint.to_owned())
    };
    let Some(alias) = alias else {
        return Err(TmuxError::new(
            "ambiguous_endpoint",
            "multiple rex endpoints are registered; specify 'backend_instance' or pass 'terminal_ref'",
        ));
    };
    terminals.rex.get(&alias).cloned().ok_or_else(|| {
        TmuxError::new(
            "endpoint_not_registered",
            format!("rex endpoint '{alias}' is not registered in config.terminals.rex"),
        )
    })
}

/// Rewrites a rex-bound param object: drops `machine`, injects the resolved
/// `backend_instance` alias so the adapter validates consistency itself.
fn rewrite_rex_target_params(
    _terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    alias_hint: &str,
) -> (String, Value) {
    let mut clone = object.clone();
    clone.remove("machine");
    let alias = if alias_hint.is_empty() {
        object
            .get("terminal_ref")
            .and_then(Value::as_str)
            .and_then(|reference| {
                rex_terminal::parse_terminal_ref(reference)
                    .ok()
                    .map(|parsed| parsed.backend_instance)
            })
            .unwrap_or_default()
    } else {
        alias_hint.to_owned()
    };
    if !alias.is_empty() {
        clone.insert("backend_instance".to_owned(), json!(alias));
    }
    (alias, Value::Object(clone))
}

// ---------------------------------------------------------------------------
// terminal.search
// ---------------------------------------------------------------------------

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

    let has_single_target = object
        .get("target")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
        || object
            .get("terminal_ref")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty());

    if has_single_target {
        return handle_search_single(
            terminals,
            object,
            &query,
            case_sensitive,
            source,
            lines,
            max_bytes,
            max_matches,
            deadline,
        );
    }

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

    handle_search_aggregate(
        terminals,
        object,
        &query,
        case_sensitive,
        source,
        lines,
        max_bytes,
        max_matches,
        max_panes,
        deadline,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_search_single(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    deadline: Instant,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let route = match discriminate_single_route(terminals, object) {
        Ok(route) => route,
        Err(err) => return err.into_json(method),
    };

    match route {
        SingleRoute::Tmux => {
            let tmux_bin = match resolve_tmux_binary() {
                Ok(bin) => bin,
                Err(err) => return err.into_json(method),
            };
            let (probe, pane) = match resolve_single_pane(terminals, &tmux_bin, object, deadline) {
                Ok(resolved) => resolved,
                Err(err) => return err.into_json(method),
            };
            let mut errors: Vec<Value> = Vec::new();
            let mut deadline_exceeded = false;
            let mut matches: Vec<Value> = Vec::new();
            let mut truncated_panes = 0usize;
            let searched_panes;
            match capture_pane_snapshot(
                &tmux_bin, &probe, &pane, source, lines, max_bytes, deadline,
            ) {
                Ok(snapshot) => {
                    searched_panes = 1usize;
                    if !snapshot.complete {
                        truncated_panes += 1;
                    }
                    for hit in search_literal_lines(&snapshot.text, query, case_sensitive) {
                        if matches.len() >= max_matches {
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
                }
                Err(err) => {
                    searched_panes = 0usize;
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
            let matches_truncated = matches.len() >= max_matches;
            let incomplete =
                deadline_exceeded || matches_truncated || truncated_panes > 0 || !errors.is_empty();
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
                "panes_truncated": false,
                "truncated_panes": truncated_panes,
                "incomplete": incomplete,
                "deadline_exceeded": deadline_exceeded,
                "errors": errors,
                "search_scope_note": "literal match over bounded pane snapshots only; no matches indicates absence within the captured range",
            })
        }
        SingleRoute::Rex(alias) => {
            let socket = match resolve_rex_socket(terminals, object, &alias) {
                Ok(socket) => socket,
                Err(err) => return err.into_json(method),
            };
            let rex_object = rewrite_rex_target_params(terminals, object, &alias);
            let endpoint = match rex_endpoint_for(&rex_object.0, &socket) {
                Ok(endpoint) => endpoint,
                Err(err) => return err.into_json(method),
            };
            let budget = remaining_budget(deadline);
            if budget.is_zero() {
                let mut response = rex_error_json(
                    method,
                    &rex_terminal::RexError::new(
                        "deadline_exceeded",
                        "overall terminal.search deadline exceeded before contacting the rex endpoint",
                    )
                    .retryable(),
                );
                response["incomplete"] = json!(true);
                response["deadline_exceeded"] = json!(true);
                return response;
            }
            run_rex_single(method, endpoint, "search", rex_object.1, budget)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_search_aggregate(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    max_panes: usize,
    deadline: Instant,
) -> Value {
    handle_search_aggregate_with_resolver(
        terminals,
        object,
        query,
        case_sensitive,
        source,
        lines,
        max_bytes,
        max_matches,
        max_panes,
        deadline,
        resolve_tmux_binary,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_search_aggregate_with_resolver(
    terminals: &TerminalsConfig,
    object: &Map<String, Value>,
    query: &str,
    case_sensitive: bool,
    source: tmux_terminal::ReadSource,
    lines: usize,
    max_bytes: usize,
    max_matches: usize,
    max_panes: usize,
    deadline: Instant,
    tmux_bin_resolver: fn() -> Result<std::path::PathBuf, TmuxError>,
) -> Value {
    let method = TERMINAL_SEARCH_METHOD;
    let runtime = runtime_tag(terminals);
    let backend_instance = match optional_endpoint_alias(object, "backend_instance") {
        Ok(alias) => alias,
        Err(err) => return err.into_json(method),
    };
    let selected_endpoints = match select_endpoints(terminals, backend_instance.as_deref()) {
        Ok(endpoints) => endpoints,
        Err(err) => return err.into_json(method),
    };

    let tmux_bin_needed = selected_endpoints
        .iter()
        .any(|(backend, _, _)| *backend == Backend::Tmux);
    let rex_selected = selected_endpoints
        .iter()
        .any(|(backend, _, _)| *backend == Backend::Rex);
    let tmux_bin = if tmux_bin_needed {
        match tmux_bin_resolver() {
            Ok(bin) => Some(Ok(bin)),
            Err(err) => {
                if rex_selected {
                    Some(Err(err))
                } else {
                    return err.into_json(method);
                }
            }
        }
    } else {
        None
    };

    let mut targets: Vec<(EndpointProbe, TmuxPane)> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut panes_truncated = false;
    let mut deadline_exceeded = false;

    struct RexSearchJob {
        alias: String,
        socket_path: String,
    }
    let mut rex_jobs: Vec<RexSearchJob> = Vec::new();

    for (backend, alias, socket_path) in &selected_endpoints {
        match backend {
            Backend::Tmux => {
                if panes_truncated || targets.len() >= max_panes {
                    // The pane budget is already filled by earlier endpoints:
                    // skip probing further tmux servers, but keep iterating so
                    // every selected rex endpoint is still collected below and
                    // honestly reported as unsearched. The skipped tmux endpoint
                    // itself is recorded too — symmetric with the rex path.
                    panes_truncated = true;
                    let (code, retryable, message) = if deadline_exceeded {
                        (
                            "deadline_exceeded",
                            true,
                            "overall terminal.search deadline exceeded before listing this endpoint",
                        )
                    } else {
                        (
                            "pane_budget_exhausted",
                            false,
                            "pane budget exhausted before this endpoint was listed; raise max_panes or narrow backend_instance",
                        )
                    };
                    errors.push(json!({
                        "backend_instance": alias,
                        "endpoint_identity": endpoint_identity_for_socket(socket_path),
                        "code": code,
                        "retryable": retryable,
                        "message": message,
                    }));
                    continue;
                }
                if Instant::now() >= deadline {
                    deadline_exceeded = true;
                    errors.push(json!({
                        "backend_instance": alias,
                        "endpoint_identity": endpoint_identity_for_socket(socket_path),
                        "code": "deadline_exceeded",
                        "message": "overall terminal.search deadline exceeded before listing endpoint",
                    }));
                    panes_truncated = true;
                    continue;
                }
                let tmux_bin = match tmux_bin
                    .as_ref()
                    .expect("tmux resolution recorded when needed")
                {
                    Ok(bin) => bin,
                    Err(err) => {
                        errors.push(json!({
                            "backend_instance": alias,
                            "endpoint_identity": endpoint_identity_for_socket(socket_path),
                            "code": err.code,
                            "retryable": err.retryable,
                            "message": err.message,
                        }));
                        continue;
                    }
                };
                match probe_and_list_endpoint(tmux_bin, alias, socket_path, deadline) {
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
            }
            Backend::Rex => {
                rex_jobs.push(RexSearchJob {
                    alias: (*alias).to_owned(),
                    socket_path: (*socket_path).to_owned(),
                });
            }
        }
    }

    // Capture tmux pane snapshots first (synchronous, inline).
    let mut matches: Vec<Value> = Vec::new();
    let mut matches_truncated = false;
    let mut searched_panes = 0usize;
    let mut truncated_panes = 0usize;
    let mut seen_pane_keys: BTreeSet<(String, String)> = BTreeSet::new();

    let mut tmux_consumed_panes = 0usize;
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
            panes_truncated = true;
            break;
        }
        searched_panes += 1;
        tmux_consumed_panes += 1;
        let tmux_bin = match tmux_bin
            .as_ref()
            .expect("tmux resolution recorded when needed")
        {
            Ok(bin) => bin,
            Err(_) => unreachable!("no tmux targets are collected when the binary is missing"),
        };
        match capture_pane_snapshot(tmux_bin, &probe, &pane, source, lines, max_bytes, deadline) {
            Ok(snapshot) => {
                if !snapshot.complete {
                    truncated_panes += 1;
                }
                let pane_matches = search_literal_lines(&snapshot.text, query, case_sensitive);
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

    // Rex fan-out: endpoint-wide aggregate searches, one runtime thread per
    // endpoint. The pane budget is global across every backend: after the
    // tmux capture phase consumed its share, the remaining budget is
    // pre-allocated across rex endpoints (endpoints within one parallel
    // chunk cannot coordinate). An endpoint whose allocation is zero is
    // reported unsearched instead of silently exceeding the caller's cap.
    #[cfg(unix)]
    {
        let rex_endpoint_count = rex_jobs.len();
        let unsearched_budget_message = "pane budget exhausted before this endpoint was queried; raise max_panes or narrow backend_instance";
        if rex_endpoint_count > 0 && matches_truncated {
            // The tmux capture phase already hit max_matches: no rex endpoint
            // is queried at all. They must not vanish from the answer — every
            // one is reported, and because coverage is observably partial the
            // truncation flags reflect it.
            panes_truncated = true;
            let remaining_budget_panes = max_panes.saturating_sub(tmux_consumed_panes);
            for job in &rex_jobs {
                let (code, message) = if remaining_budget_panes == 0 {
                    (
                        "pane_budget_exhausted",
                        unsearched_budget_message.to_owned(),
                    )
                } else {
                    (
                        "match_budget_exhausted",
                        "match budget (max_matches) exhausted during the tmux capture phase before this endpoint was queried".to_owned(),
                    )
                };
                errors.push(json!({
                    "backend_instance": job.alias,
                    "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
                    "code": code,
                    "retryable": false,
                    "message": message,
                }));
            }
        }
        if rex_endpoint_count > 0 && !matches_truncated {
            let mut remaining_budget_panes = max_panes.saturating_sub(tmux_consumed_panes);
            if remaining_budget_panes == 0 {
                panes_truncated = true;
                for job in &rex_jobs {
                    errors.push(json!({
                        "backend_instance": job.alias,
                        "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
                        "code": "pane_budget_exhausted",
                        "retryable": false,
                        "message": unsearched_budget_message,
                    }));
                }
            } else {
                // Pre-allocate per endpoint: the first `remaining` endpoints
                // (in deterministic registry order) receive an even share,
                // the rest are reported unsearched.
                let funded = rex_endpoint_count.min(remaining_budget_panes);
                let mut allocations: Vec<usize> = Vec::with_capacity(rex_endpoint_count);
                for index in 0..rex_endpoint_count {
                    if index >= funded {
                        allocations.push(0);
                        continue;
                    }
                    let endpoints_left = funded - index;
                    let share = remaining_budget_panes / endpoints_left;
                    allocations.push(share);
                    remaining_budget_panes = remaining_budget_panes.saturating_sub(share);
                }
                let jobs: Vec<(String, String, Option<Value>)> = rex_jobs
                    .iter()
                    .zip(allocations.iter())
                    .map(|(job, allocation)| {
                        if *allocation == 0 {
                            (job.alias.clone(), job.socket_path.clone(), None)
                        } else {
                            let mut per_endpoint = object.clone();
                            per_endpoint.remove("machine");
                            per_endpoint.insert(
                                "max_panes".to_owned(),
                                Value::Number((*allocation as u64).into()),
                            );
                            (
                                job.alias.clone(),
                                job.socket_path.clone(),
                                Some(Value::Object(per_endpoint)),
                            )
                        }
                    })
                    .collect();
                for (job, allocation) in rex_jobs.iter().zip(allocations.iter()) {
                    if *allocation == 0 {
                        panes_truncated = true;
                        errors.push(json!({
                            "backend_instance": job.alias,
                            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
                            "code": "pane_budget_exhausted",
                            "retryable": false,
                            "message": unsearched_budget_message,
                        }));
                    }
                }
                let funded_jobs: Vec<(String, String, Option<Value>)> = jobs
                    .into_iter()
                    .filter(|(_, _, params)| params.is_some())
                    .collect();
                let base_params = {
                    let mut base = object.clone();
                    base.remove("machine");
                    Value::Object(base)
                };
                for chunk in funded_jobs
                    .chunks(REX_FANOUT_MAX_THREADS)
                    .map(|c| c.to_vec())
                {
                    if Instant::now() >= deadline {
                        deadline_exceeded = true;
                        for (alias, socket_path, _) in &chunk {
                            errors.push(json!({
                                "backend_instance": alias,
                                "endpoint_identity": rex_terminal::hashed_endpoint_identity(socket_path),
                                "code": "deadline_exceeded",
                                "message": "overall terminal.search deadline exceeded before querying this endpoint",
                            }));
                        }
                        continue;
                    }
                    let handles = spawn_rex_jobs(&chunk, "search", &base_params, deadline);
                    for (alias, outcome) in join_rex_jobs(&chunk, handles, deadline) {
                        let socket_path = chunk
                            .iter()
                            .find(|(a, _, _)| a == &alias)
                            .map(|(_, s, _)| s.clone())
                            .unwrap_or_default();
                        match outcome {
                            Ok(value) => {
                                searched_panes +=
                                    value["searched_panes"].as_u64().unwrap_or(0) as usize;
                                truncated_panes +=
                                    value["truncated_panes"].as_u64().unwrap_or(0) as usize;
                                if value["panes_truncated"].as_bool().unwrap_or(false) {
                                    panes_truncated = true;
                                }
                                if value["matches_truncated"].as_bool().unwrap_or(false) {
                                    matches_truncated = true;
                                }
                                if let Some(rex_matches) = value["matches"].as_array() {
                                    for entry in rex_matches {
                                        if matches.len() >= max_matches {
                                            matches_truncated = true;
                                            break;
                                        }
                                        matches.push(entry.clone());
                                    }
                                }
                            }
                            Err(RexOutcome::Adapter(err)) => {
                                if err.kind == "deadline_exceeded" {
                                    deadline_exceeded = true;
                                }
                                errors.push(json!({
                                    "backend_instance": alias,
                                    "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                                    "code": err.kind,
                                    "retryable": err.retryable,
                                    "message": err.message,
                                }));
                            }
                            Err(RexOutcome::Stuck) => {
                                deadline_exceeded = true;
                                errors.push(json!({
                                    "backend_instance": alias,
                                    "endpoint_identity": rex_terminal::hashed_endpoint_identity(&socket_path),
                                    "code": "deadline_exceeded",
                                    "retryable": true,
                                    "message": "rex endpoint search did not finish within its deadline budget",
                                }));
                            }
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    for job in &rex_jobs {
        errors.push(json!({
            "backend_instance": job.alias,
            "endpoint_identity": rex_terminal::hashed_endpoint_identity(&job.socket_path),
            "code": "rex_unsupported_platform",
            "retryable": false,
            "message": "local rex Unix sockets are only supported on Unix platforms",
        }));
    }

    // Explicit single-endpoint aggregate failure fails closed at the top level.
    if backend_instance.is_some() && matches.is_empty() && !errors.is_empty() && searched_panes == 0
    {
        let first = &errors[0];
        let first_code = first["code"].as_str().unwrap_or_default();
        let mut response = json!({
            "ok": false,
            "code": first["code"],
            "method": method,
            "runtime": runtime,
            "fallback_allowed": false,
            "delivery_state": "not_delivered",
            "retryable": first["retryable"],
            "message": first["message"],
            "errors": errors,
        });
        apply_timeout_flags(&mut response, first_code, deadline_exceeded);
        return response;
    }

    let incomplete = deadline_exceeded
        || panes_truncated
        || matches_truncated
        || truncated_panes > 0
        || !errors.is_empty();

    json!({
        "ok": true,
        "runtime": runtime,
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

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmux_terminal::TmuxError;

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
        use crate::child_process;
        use std::env;
        use std::fs;
        use std::path::{Path, PathBuf};
        use std::process::Command;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::thread;

        static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        const TEST_TMUX_CMD_TIMEOUT: Duration = Duration::from_secs(5);

        pub(super) struct TestTmuxServer {
            tmux_bin: PathBuf,
            dir: PathBuf,
            socket: PathBuf,
        }

        impl TestTmuxServer {
            pub(super) fn new(tmux_bin: &Path, tag: &str) -> Self {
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

            pub(super) fn socket_str(&self) -> String {
                self.socket.to_string_lossy().into_owned()
            }

            pub(super) fn run(&self, args: &[&str]) {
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

        use crate::tmux_terminal::{TMUX_MIN_VERSION, parse_tmux_version};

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

    // -- Slice B unified routing over mock rex endpoints -------------------

    /// Starts one full-behavior mock rex server on a multi-threaded runtime
    /// and returns it together with its registered socket path string.
    #[cfg(all(test, unix))]
    async fn start_mock_rex(
        content: &'static str,
    ) -> (crate::rex_terminal::mock::MockServer, String) {
        use crate::rex_terminal::mock::{MockServer, full_behavior};
        let server = MockServer::start(full_behavior(content)).await;
        let socket = server.socket_path.to_string_lossy().into_owned();
        (server, socket)
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_list_fans_out_to_rex_and_merges_entries() {
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket.clone());

        let result =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        assert_eq!(result["fallback_allowed"], json!(false));
        assert_eq!(result["partial_failures"], json!(0));
        // The flattened entries carry the unified identity contract.
        let entries = result["terminals"].as_array().expect("terminals array");
        assert!(
            !entries.is_empty(),
            "mock inventory must list blocks: {result}"
        );
        let first = &entries[0];
        assert_eq!(first["backend_kind"], json!("rex"));
        assert_eq!(first["backend_instance"], json!("work"));
        assert!(
            first["endpoint_identity"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ep_"),
            "endpoint identity must be hashed: {first}"
        );
        assert!(
            first["terminal_ref"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ref_v1|"),
            "terminal_ref must be generation-bound: {first}"
        );
        assert_eq!(first["nesting"]["state"], json!("unknown"));
        assert_eq!(first["capabilities"]["send_keys"], json!("unsupported"));
        // Raw socket path never leaks into the output.
        let serialized = serde_json::to_string(&result).expect("serialize");
        assert!(
            !serialized.contains(&socket),
            "socket path must not leak: {serialized}"
        );
        // Endpoint summary carries backend_kind.
        let endpoints = result["endpoints"].as_array().expect("endpoints");
        assert_eq!(endpoints[0]["backend_kind"], json!("rex"));
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_list_merges_tmux_and_rex_with_partial_failure_tolerance() {
        // One live rex endpoint plus one absent rex socket: partial failure
        // must degrade, never fail the aggregate.
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("live".to_owned(), socket);
        terminals.rex.insert(
            "ghost".to_owned(),
            "/tmp/definitely-absent-rex-socket.sock".to_owned(),
        );

        let result =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        assert_eq!(result["partial_failures"], json!(1), "{result}");
        assert_eq!(result["incomplete"], json!(true));
        let endpoints = result["endpoints"].as_array().expect("endpoints");
        let failed: Vec<&Value> = endpoints
            .iter()
            .filter(|e| e["ok"] == json!(false))
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["backend_instance"], json!("ghost"));
        assert!(
            entries_has_entries(&result),
            "the live endpoint still answers: {result}"
        );
        // The failure summary must name the alias or the hashed identity —
        // never the raw filesystem socket path.
        let serialized = serde_json::to_string(&result).expect("serialize");
        assert!(
            !serialized.contains("/tmp/definitely-absent-rex-socket.sock"),
            "raw socket path must not leak into failure output: {serialized}"
        );
        drop(server);

        fn entries_has_entries(result: &Value) -> bool {
            !result["terminals"]
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(true)
        }
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn single_target_read_routes_to_rex_by_canonical_target() {
        use crate::rex_terminal::mock::{BLOCK_ID, SESSION_ID};
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        let target = format!("rex:{SESSION_ID}/{BLOCK_ID}");
        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": target}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        assert!(
            result["content"]
                .as_str()
                .unwrap_or_default()
                .contains("marker-here"),
            "read returns the block content: {result}"
        );
        assert!(
            result["terminal_ref"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ref_v1|")
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn single_target_read_by_terminal_ref_and_expected_generation() {
        use crate::rex_terminal::mock::{BLOCK_ID, SESSION_ID};
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        // First list to obtain a valid generation-bound terminal_ref.
        let listed =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        let entries = listed["terminals"].as_array().expect("terminals");
        let terminal_ref = entries[0]["terminal_ref"].as_str().expect("ref").to_owned();
        let object_generation = entries[0]["object_generation"]
            .as_str()
            .expect("object generation")
            .to_owned();

        // terminal_ref alone routes and disambiguates.
        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": terminal_ref}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");

        // Correct object generation passes; wrong generation is a stale_target conflict.
        let pinned = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"terminal_ref": terminal_ref, "expected_generation": object_generation}),
        );
        assert_eq!(pinned["ok"], json!(true), "{pinned}");

        let target = format!("rex:{SESSION_ID}/{BLOCK_ID}");
        let stale = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": target, "expected_generation": "rexgen_deadbeef_0_0_0"}),
        );
        assert_eq!(stale["ok"], json!(false), "{stale}");
        assert_eq!(stale["code"], json!("stale_target"), "{stale}");
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cross_backend_hints_fail_closed_without_fallback() {
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);
        terminals
            .tmux
            .insert("dev".to_owned(), "/tmp/absent-tmux.sock".to_owned());

        // tmux target prefix + rex-only backend_instance conflict.
        let conflict = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": "tmux:%1", "backend_instance": "work"}),
        );
        assert_eq!(conflict["ok"], json!(false), "{conflict}");
        assert!(
            matches!(
                conflict["code"].as_str().unwrap_or_default(),
                "invalid_target" | "invalid_params"
            ),
            "conflicting hints refuse: {conflict}"
        );

        // Unknown target prefix fails closed.
        let unknown = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": "zellij:%1"}),
        );
        assert_eq!(unknown["ok"], json!(false));
        assert_eq!(unknown["code"], json!("invalid_target"), "{unknown}");

        // Unregistered backend_instance fails closed at selection.
        let ghost = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_READ_METHOD,
            &json!({"target": "rex:session:x/block:y", "backend_instance": "ghost"}),
        );
        assert_eq!(ghost["ok"], json!(false));
        assert_eq!(ghost["code"], json!("endpoint_not_registered"), "{ghost}");
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_search_fans_out_to_rex_endpoints() {
        let (server_a, socket_a) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let (server_b, socket_b) = start_mock_rex("nothing interesting here").await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("one".to_owned(), socket_a);
        terminals.rex.insert("two".to_owned(), socket_b);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here"}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["runtime"], json!("rex"));
        let matches = result["matches"].as_array().expect("matches");
        assert!(
            !matches.is_empty(),
            "the canned marker must match: {result}"
        );
        assert_eq!(matches[0]["backend_instance"], json!("one"));
        assert!(
            matches[0]["terminal_ref"]
                .as_str()
                .unwrap_or_default()
                .starts_with("rex_ref_v1|")
        );
        // Both endpoints searched: searched_panes counts blocks across endpoints.
        assert!(
            result["searched_panes"].as_u64().unwrap_or(0) >= 2,
            "both endpoints searched: {result}"
        );
        // Literal query semantics: regex metacharacters match literally.
        let regex_probe = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker.*"}),
        );
        assert!(
            regex_probe["matches"]
                .as_array()
                .map(|m| m.is_empty())
                .unwrap_or(true),
            "regex metacharacters must not act as regex: {regex_probe}"
        );
        drop(server_a);
        drop(server_b);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn write_verbs_are_explicitly_refused_before_any_backend() {
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        for verb in [
            "herdr_mcp.terminal.write",
            "herdr_mcp.terminal.send_keys",
            "herdr_mcp.terminal.input",
            "herdr_mcp.terminal.run",
            "herdr_mcp.terminal.exec",
            "herdr_mcp.terminal.resize",
            "herdr_mcp.terminal.close",
            "herdr_mcp.terminal.kill",
            "herdr_mcp.terminal.attach",
        ] {
            let result = terminal_namespace_call(None, verb, &json!({}));
            assert_eq!(result["ok"], json!(false), "{verb}: {result}");
            assert_eq!(result["code"], json!("write_refused"), "{verb}: {result}");
            assert_eq!(result["fallback_allowed"], json!(false));
            assert_eq!(result["delivery_state"], json!("not_delivered"));
        }
        // A write refusal never touches the mock server at all.
        let received = server.received.lock().expect("received lock").len();
        assert_eq!(
            received, 0,
            "write refusals must reach no backend: {received} frames"
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn mixed_tmux_and_rex_aggregate_list_and_search_merge_both_backends() {
        use crate::rex_terminal::mock::{CANNED_SCREEN, MockServer, full_behavior};
        use crate::tmux_terminal::resolve_tmux_binary;

        let Some(tmux_bin) = resolve_tmux_binary().ok() else {
            eprintln!("skip: no tmux binary");
            return;
        };

        // Isolated tmux server with one pane printing a unique marker.
        let tag = format!("mix-{}", std::process::id());
        let base = if std::path::Path::new("/private/tmp").is_dir() {
            std::path::PathBuf::from("/private/tmp")
        } else {
            std::env::temp_dir()
        };
        let dir = base.join(format!("hm-mix-{}", tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        let run_tmux = |args: &[&str]| {
            let mut cmd = std::process::Command::new(&tmux_bin);
            cmd.env_remove("TMUX").env_remove("TMUX_PANE");
            cmd.arg("-f")
                .arg("/dev/null")
                .arg("-S")
                .arg(&socket)
                .args(args);
            let out = cmd.output().expect("tmux command");
            assert!(
                out.status.success(),
                "tmux {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_tmux(&[
            "new-session",
            "-d",
            "-x",
            "200",
            "-y",
            "50",
            "-s",
            "mixs",
            "sh",
        ]);
        run_tmux(&[
            "send-keys",
            "-t",
            "mixs",
            "echo TMUX_MIX_MARKER; sleep 60",
            "Enter",
        ]);
        struct TmuxGuard {
            tmux_bin: std::path::PathBuf,
            socket: std::path::PathBuf,
            dir: std::path::PathBuf,
        }
        impl Drop for TmuxGuard {
            fn drop(&mut self) {
                let mut cmd = std::process::Command::new(&self.tmux_bin);
                cmd.env_remove("TMUX").env_remove("TMUX_PANE");
                let _ = cmd
                    .arg("-N")
                    .arg("-S")
                    .arg(&self.socket)
                    .arg("kill-server")
                    .output();
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }
        let _guard = TmuxGuard {
            tmux_bin: tmux_bin.clone(),
            socket: socket.clone(),
            dir: dir.clone(),
        };

        // Mock rex endpoint.
        let server = MockServer::start(full_behavior(CANNED_SCREEN)).await;
        let rex_socket = server.socket_path.to_string_lossy().into_owned();

        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("dev".to_owned(), socket.to_string_lossy().into_owned());
        terminals.rex.insert("work".to_owned(), rex_socket);

        // Give the tmux pane a moment to print.
        std::thread::sleep(std::time::Duration::from_millis(1200));

        // 1. Aggregate list merges both backends.
        let listed =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(
            listed["runtime"],
            json!("terminal"),
            "mixed registry is terminal-tagged: {listed}"
        );
        assert_eq!(listed["partial_failures"], json!(0), "{listed}");
        let entries = listed["terminals"].as_array().expect("terminals");
        let kinds: std::collections::BTreeSet<&str> = entries
            .iter()
            .filter_map(|e| e["backend_kind"].as_str())
            .collect();
        assert!(kinds.contains("tmux"), "tmux entries present: {listed}");
        assert!(kinds.contains("rex"), "rex entries present: {listed}");

        // 2. Aggregate search over tmux content finds the tmux marker.
        let tmux_hit = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "TMUX_MIX_MARKER"}),
        );
        assert_eq!(tmux_hit["ok"], json!(true), "{tmux_hit}");
        let matches = tmux_hit["matches"].as_array().expect("matches");
        assert!(
            matches
                .iter()
                .any(|m| m["backend_instance"] == json!("dev")),
            "tmux match present: {tmux_hit}"
        );

        // 3. Aggregate search over rex content finds the rex marker from the same call surface.
        let rex_hit = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here"}),
        );
        assert_eq!(rex_hit["ok"], json!(true), "{rex_hit}");
        let matches = rex_hit["matches"].as_array().expect("matches");
        assert!(
            matches
                .iter()
                .any(|m| m["backend_instance"] == json!("work")),
            "rex match present: {rex_hit}"
        );

        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rex_block_env_never_upgrades_nesting() {
        // REX_BLOCK env leftovers are explicitly banned as nesting evidence:
        // with or without it, nesting stays unknown.
        unsafe { std::env::set_var("REX_BLOCK", "block:whatever") };
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);
        let result =
            terminal_readonly_call_with_config(&terminals, TERMINAL_LIST_METHOD, &json!({}));
        let entries = result["terminals"].as_array().expect("terminals");
        for entry in entries {
            assert_eq!(
                entry["nesting"]["state"],
                json!("unknown"),
                "REX_BLOCK must not escalate: {entry}"
            );
        }
        unsafe { std::env::remove_var("REX_BLOCK") };
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_search_enforces_global_pane_budget_across_rex_endpoints() {
        // Three rex endpoints, one block each, max_panes=1: the first endpoint
        // in registry order is funded with allocation [1, 0, 0], the other two
        // must be reported unsearched — and the pre-allocation loop must never
        // underflow when endpoints outnumber the remaining budget.
        let (server_a, socket_a) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let (server_b, socket_b) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let (server_c, socket_c) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("aaa".to_owned(), socket_a);
        terminals.rex.insert("mmm".to_owned(), socket_b);
        terminals.rex.insert("zzz".to_owned(), socket_c);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here", "max_panes": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(
            result["searched_panes"],
            json!(1),
            "the global pane budget caps total coverage: {result}"
        );
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        assert_eq!(result["incomplete"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        let budget_errors: Vec<&Value> = errors
            .iter()
            .filter(|e| e["code"] == json!("pane_budget_exhausted"))
            .collect();
        assert_eq!(
            budget_errors.len(),
            2,
            "both unfunded endpoints are reported: {result}"
        );
        let unfunded: Vec<&str> = budget_errors
            .iter()
            .map(|e| e["backend_instance"].as_str().unwrap_or_default())
            .collect();
        assert!(unfunded.contains(&"mmm"), "{unfunded:?}");
        assert!(unfunded.contains(&"zzz"), "{unfunded:?}");
        drop(server_a);
        drop(server_b);
        drop(server_c);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn aggregate_search_truncates_long_match_lines_to_excerpt_cap() {
        // A matched line longer than 512 bytes must be excerpted, never
        // replayed whole into the aggregate response.
        let long_line = format!("{}marker-here{}", "x".repeat(400), "y".repeat(400));
        let content: &'static str = Box::leak(long_line.into_boxed_str());
        let (server, socket) = start_mock_rex(content).await;
        let mut terminals = TerminalsConfig::default();
        terminals.rex.insert("work".to_owned(), socket);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "marker-here"}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        let matches = result["matches"].as_array().expect("matches");
        assert_eq!(matches.len(), 1, "{result}");
        let line = matches[0]["line"].as_str().expect("line excerpt");
        assert!(
            line.len() <= 512,
            "excerpt must be capped at 512 bytes, got {}: {result}",
            line.len()
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    fn missing_tmux_binary() -> Result<std::path::PathBuf, TmuxError> {
        Err(TmuxError::new(
            "tmux_not_installed",
            "tmux executable not found in PATH or standard system directories",
        ))
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn missing_tmux_binary_degrades_tmux_endpoints_but_rex_still_answers() {
        // Mixed registry + missing tmux executable: the tmux endpoint degrades
        // into a failure summary while the rex endpoint still answers — in
        // both list and aggregate search.
        use crate::rex_terminal::mock::{MockServer, full_behavior};
        let server =
            MockServer::start(full_behavior(crate::rex_terminal::mock::CANNED_SCREEN)).await;
        let socket = server.socket_path.to_string_lossy().into_owned();
        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("dev".to_owned(), "/tmp/unused-missing-tmux.sock".to_owned());
        terminals.rex.insert("work".to_owned(), socket);

        let deadline = Instant::now() + Duration::from_secs(15);
        let listed =
            handle_list_with_resolver(&terminals, &json!({}), deadline, missing_tmux_binary);
        assert_eq!(listed["ok"], json!(true), "{listed}");
        assert_eq!(listed["partial_failures"], json!(1), "{listed}");
        let endpoints = listed["endpoints"].as_array().expect("endpoints");
        let tmux_summary = endpoints
            .iter()
            .find(|e| e["backend_kind"] == json!("tmux"))
            .expect("tmux summary");
        assert_eq!(tmux_summary["ok"], json!(false));
        assert_eq!(tmux_summary["code"], json!("tmux_not_installed"));
        let rex_entries = listed["terminals"]
            .as_array()
            .expect("terminals")
            .iter()
            .filter(|e| e["backend_kind"] == json!("rex"))
            .count();
        assert!(rex_entries > 0, "rex entries still merge: {listed}");

        let searched = handle_search_aggregate_with_resolver(
            &terminals,
            &json!({"query": "marker-here"})
                .as_object()
                .expect("object")
                .clone(),
            "marker-here",
            true,
            tmux_terminal::ReadSource::Visible,
            120,
            32 * 1024,
            50,
            25,
            Instant::now() + Duration::from_secs(15),
            missing_tmux_binary,
        );
        assert_eq!(searched["ok"], json!(true), "{searched}");
        let search_errors = searched["errors"].as_array().expect("errors");
        assert!(
            search_errors
                .iter()
                .any(|e| e["code"] == json!("tmux_not_installed")),
            "tmux degradation recorded: {searched}"
        );
        assert!(
            !searched["matches"].as_array().expect("matches").is_empty(),
            "rex matches still merge: {searched}"
        );
        drop(server);

        // tmux-only registry: the original fail-closed behavior is kept.
        let mut tmux_only = TerminalsConfig::default();
        tmux_only
            .tmux
            .insert("dev".to_owned(), "/tmp/unused-missing-tmux.sock".to_owned());
        let refused = handle_list_with_resolver(
            &tmux_only,
            &json!({}),
            Instant::now() + Duration::from_secs(15),
            missing_tmux_binary,
        );
        assert_eq!(refused["ok"], json!(false), "{refused}");
        assert_eq!(refused["code"], json!("tmux_not_installed"));
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rex_endpoint_reported_unsearched_when_tmux_fills_pane_budget() {
        // Mixed registry, max_panes=1 and the tmux pane consumes the whole
        // budget: the rex endpoint must still be collected and reported as
        // pane_budget_exhausted instead of vanishing from the answer.
        let tmux_bin = match resolve_tmux_binary() {
            Ok(bin) => bin,
            Err(_) => {
                eprintln!("SKIPPED: tmux executable not available");
                return;
            }
        };
        let server_fixture = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "budget");
        server_fixture.run(&[
            "new-session",
            "-d",
            "-s",
            "b",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo TMUX_FILLER; sleep 30'",
        ]);
        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("adev".to_owned(), server_fixture.socket_str());
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        terminals.rex.insert("zrex".to_owned(), socket);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "anything-at-all", "max_panes": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        assert!(
            errors
                .iter()
                .any(|e| e["code"] == json!("pane_budget_exhausted")
                    && e["backend_instance"] == json!("zrex")),
            "the rex endpoint is reported unsearched: {result}"
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rex_endpoint_reported_when_tmux_hits_match_budget_first() {
        // max_panes=1, max_matches=1 and the tmux pane yields >=2 matches:
        // the rex endpoint is never queried, yet it must appear in errors[]
        // and the truncation flags must reflect partial coverage.
        let tmux_bin = match resolve_tmux_binary() {
            Ok(bin) => bin,
            Err(_) => {
                eprintln!("SKIPPED: tmux executable not available");
                return;
            }
        };
        let server_fixture = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "matchcap");
        server_fixture.run(&[
            "new-session",
            "-d",
            "-s",
            "m",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo NEEDLE-one; echo NEEDLE-two; sleep 30'",
        ]);
        let mut terminals = TerminalsConfig::default();
        terminals
            .tmux
            .insert("adev".to_owned(), server_fixture.socket_str());
        let (server, socket) = start_mock_rex(crate::rex_terminal::mock::CANNED_SCREEN).await;
        terminals.rex.insert("zrex".to_owned(), socket);

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "NEEDLE", "max_panes": 1, "max_matches": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["matches_truncated"], json!(true), "{result}");
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        assert_eq!(result["incomplete"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        assert!(
            errors
                .iter()
                .any(|e| e["backend_instance"] == json!("zrex")),
            "the rex endpoint must be reported: {result}"
        );
        drop(server);
    }

    #[cfg(all(test, unix))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn skipped_tmux_endpoint_is_recorded_when_pane_budget_fills() {
        // Two tmux endpoints + max_panes=1: the second endpoint is never
        // probed, yet it must appear in errors[] as pane_budget_exhausted.
        let tmux_bin = match resolve_tmux_binary() {
            Ok(bin) => bin,
            Err(_) => {
                eprintln!("SKIPPED: tmux executable not available");
                return;
            }
        };
        let first = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "skipa");
        first.run(&[
            "new-session",
            "-d",
            "-s",
            "a",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo FIRST_PANE; sleep 30'",
        ]);
        let second = live_tmux_tests::TestTmuxServer::new(&tmux_bin, "skipb");
        second.run(&[
            "new-session",
            "-d",
            "-s",
            "b",
            "-x",
            "80",
            "-y",
            "10",
            "sh -c 'echo SECOND_PANE; sleep 30'",
        ]);
        let mut terminals = TerminalsConfig::default();
        terminals.tmux.insert("aaa".to_owned(), first.socket_str());
        terminals.tmux.insert("zzz".to_owned(), second.socket_str());

        let result = terminal_readonly_call_with_config(
            &terminals,
            TERMINAL_SEARCH_METHOD,
            &json!({"query": "PANE", "max_panes": 1}),
        );
        assert_eq!(result["ok"], json!(true), "{result}");
        assert_eq!(result["panes_truncated"], json!(true), "{result}");
        let errors = result["errors"].as_array().expect("errors");
        assert!(
            errors
                .iter()
                .any(|e| e["code"] == json!("pane_budget_exhausted")
                    && e["backend_instance"] == json!("zzz")),
            "the skipped tmux endpoint must be recorded: {result}"
        );
    }

    #[test]
    fn write_refusal_sanitizes_control_characters_and_caps_length() {
        let hostile = format!(
            "herdr_mcp.terminal.write\u{0007}\u{001b}[2J{}",
            "x".repeat(200)
        );
        let result = terminal_write_refusal(&hostile);
        assert_eq!(result["ok"], json!(false));
        assert_eq!(result["code"], json!("write_refused"));
        let echoed = result["method"].as_str().expect("method echo");
        assert!(
            echoed.len() <= 96,
            "echo must be capped at 96 chars, got {}",
            echoed.len()
        );
        assert!(
            !echoed.chars().any(|c| c.is_control()),
            "control characters must be stripped: {echoed:?}"
        );
        let message = result["message"].as_str().expect("message");
        assert!(
            !message.chars().any(|c| c.is_control() && c != '\n'),
            "message must not echo control characters: {message:?}"
        );
    }
}
