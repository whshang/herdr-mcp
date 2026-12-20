#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use crate::exec_evidence;
use crate::exec_sessions::ExecRegistry;
use crate::herdr::{HerdrClient, HerdrError};
use crate::mutation;
use crate::projects;
use crate::state_store::{OperationReservation, StateStore};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const UTILITY_LABEL: &str = "herdr-mcp:utility";
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Default synchronous read window for a `herdr_exec` completion/timeout
/// result (the head of the merged output buffer). `max_output_bytes` overrides
/// it per call, capped at [`EXEC_MAX_OUTPUT_BYTES_CAP`].
const EXEC_OUTPUT_READ_DEFAULT: usize = 65_536;
/// Hard cap for a caller-supplied `herdr_exec.max_output_bytes`.
const EXEC_MAX_OUTPUT_BYTES_CAP: u64 = 4 * 1024 * 1024;

/// Per-stream retained-output cap for the exec session serving this request.
/// A larger `max_output_bytes` widens the session's own stream buffer (up to
/// the contract's 4 MiB) so the advertised read window is serviceable; the
/// default stays at the registry's `MAX_STREAM_BUFFER_PER_STREAM`.
fn stream_buffer_cap(max_output_bytes: usize) -> usize {
    max_output_bytes.max(crate::exec_sessions::MAX_STREAM_BUFFER_PER_STREAM)
}
const MAX_TIMEOUT_MS: u64 = 60_000;
const PRE_SEND_TIMEOUT: Duration = Duration::from_secs(5);
const SPLIT_TIMEOUT: Duration = Duration::from_secs(10);
const UTILITY_OWNED_POLL: Duration = Duration::from_millis(100);
const STALE_SCRIPT_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_STRUCTURED_STEPS: usize = 16;
const MAX_STRUCTURED_ARGS: usize = 128;
const MAX_IDEMPOTENCY_KEY_CHARS: usize = 256;
/// Durable retention for one `herdr_exec` idempotency record. It must be at
/// least the exec-session retention (`exec_sessions::SESSION_TTL_MS`, 60
/// minutes): an `exec_timeout` child can still be running as the returned
/// session_id after the row would otherwise expire, and a shorter window would
/// let the same key launch a duplicate of that live process.
const EXEC_RECORD_TTL_MS: u64 = 60 * 60_000;
/// Replay payload bound. It must cover a `max_output_bytes` completion at the
/// contract cap (4 MiB of output plus envelope overhead); an oversized result
/// is still persisted with a shortened output window rather than leaving the
/// reservation permanently Pending (see `replayable_exec_result`).
const MAX_EXEC_REPLAY_JSON_BYTES: usize = EXEC_MAX_OUTPUT_BYTES_CAP as usize + 1024 * 1024;
/// Durable operations-ledger kind for `herdr_exec` idempotency.
const EXEC_OPERATION_KIND: &str = "herdr_exec";
#[cfg(unix)]
static UTILITY_SUBMISSION_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
static UTILITY_PANE_IDS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

#[derive(Debug, Clone)]
struct WorkspaceRecord {
    id: String,
    protected_member_present: bool,
    unresolved_protected_member_present: bool,
}

#[derive(Debug, Clone)]
struct PaneRecord {
    id: String,
    label: Option<String>,
}

#[derive(Debug, Clone)]
struct PaneReadiness {
    ready: bool,
    shell_pid: Option<u64>,
    foreground_process_group_id: Option<u64>,
    foreground: Vec<Value>,
}

#[derive(Debug)]
enum PrepareError {
    ControlPlane(String),
    Other { code: String, message: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct StructuredExecStep {
    program: String,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Debug, Clone)]
enum ExecInvocation {
    Command(String),
    Steps(Vec<StructuredExecStep>),
}

impl ExecInvocation {
    fn rendered(&self) -> String {
        match self {
            Self::Command(command) => command.clone(),
            Self::Steps(steps) => steps
                .iter()
                .map(|step| {
                    std::iter::once(step.program.as_str())
                        .chain(step.args.iter().map(String::as_str))
                        .map(shell_quote)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join(" && "),
        }
    }
}

fn pre_start_rejection(mut result: Value) -> Value {
    if let Some(object) = result.as_object_mut() {
        object
            .entry("delivery_state".to_owned())
            .or_insert_with(|| json!("not_delivered"));
        exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

/// Declared effect of an opt-in durable `herdr_exec` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecIntent {
    ReadOnly,
    IdempotentWrite,
    NonIdempotentWrite,
}

impl ExecIntent {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "read_only" => Some(Self::ReadOnly),
            "idempotent_write" => Some(Self::IdempotentWrite),
            "non_idempotent_write" => Some(Self::NonIdempotentWrite),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::IdempotentWrite => "idempotent_write",
            Self::NonIdempotentWrite => "non_idempotent_write",
        }
    }
}

/// Opt-in durability request parsed from `herdr_exec` arguments.
///
/// No fields is the legacy path and reserves nothing. A declared intent is
/// always accepted: a write intent needs a key, `read_only` may omit one. A
/// supplied key always needs an intent.
#[derive(Debug, Clone, Copy)]
struct ExecRequest<'a> {
    intent: Option<ExecIntent>,
    key: Option<&'a str>,
}

impl<'a> ExecRequest<'a> {
    fn parse(args: &'a Value) -> Result<Self, Value> {
        let intent = match optional_str(args, "intent")? {
            None => None,
            Some("") => return Err(invalid("intent must not be empty")),
            Some(value) => Some(ExecIntent::parse(value).ok_or_else(|| {
                invalid("intent must be one of read_only, idempotent_write, non_idempotent_write")
            })?),
        };
        let key = match optional_str(args, "idempotency_key")? {
            Some("") => return Err(invalid("idempotency_key must not be empty")),
            Some(key) if key.chars().count() > MAX_IDEMPOTENCY_KEY_CHARS => {
                return Err(invalid(&format!(
                    "idempotency_key must be at most {MAX_IDEMPOTENCY_KEY_CHARS} characters"
                )));
            }
            other => other,
        };
        match (intent, key) {
            (None, None) => Ok(Self {
                intent: None,
                key: None,
            }),
            (None, Some(_)) => Err(invalid(
                "idempotency_key requires an explicit intent (read_only, idempotent_write, or non_idempotent_write)",
            )),
            (Some(_), None) if intent != Some(ExecIntent::ReadOnly) => Err(invalid(
                "a write intent requires idempotency_key so the request can be replayed durably",
            )),
            (intent, key) => Ok(Self { intent, key }),
        }
    }
}

fn exec_key_hash(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"herdr_exec/idempotency");
    hasher.update(key.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn exec_now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}

/// Canonical identity of the resolved invocation including its execution mode.
/// A freeform command and a structured step list can render identically while
/// using different paths, and a structured argument may contain any separator
/// other than NUL, so JSON field boundaries rather than a delimiter join keep
/// distinct requests distinct. Never echoed in results.
fn invocation_identity(invocation: &ExecInvocation) -> String {
    match invocation {
        ExecInvocation::Command(command) => json!({"mode": "command", "command": command}),
        ExecInvocation::Steps(steps) => json!({
            "mode": "steps",
            "steps": steps
                .iter()
                .map(|step| json!({"program": step.program, "args": step.args}))
                .collect::<Vec<_>>(),
        }),
    }
    .to_string()
}

/// Binds the resolved workspace/root, the invocation and its mode, the intent
/// and the busy/timeout gates, so a key can only replay an identical request.
fn exec_request_fingerprint(
    workspace_id: &str,
    effective_root: &Path,
    invocation: &ExecInvocation,
    intent: Option<ExecIntent>,
    confirm_busy: bool,
    timeout_ms: u64,
    max_output_bytes: usize,
) -> String {
    let mut hasher = Sha256::new();
    for part in [
        workspace_id,
        &effective_root.to_string_lossy(),
        &invocation_identity(invocation),
        intent.map(ExecIntent::as_str).unwrap_or("legacy"),
        if confirm_busy { "1" } else { "0" },
        &timeout_ms.to_string(),
        &max_output_bytes.to_string(),
    ] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Fit a completed exec result under `MAX_EXEC_REPLAY_JSON_BYTES` for replay
/// persistence. Output-heavy results (escaped bytes near the 4 MiB contract
/// cap) get their `output`/`partial_output` windows shortened on UTF-8
/// boundaries; `bytes_total` and `truncated` keep reporting the real stream so
/// a replay still directs callers to the durable read path for the remainder.
/// The result the caller sees is untouched — this only shapes what is stored
/// for replay.
fn replayable_exec_result(result: &Value) -> Value {
    // Timeout/durable completions carry captured text under `partial_output`
    // rather than `output`; both share the same replay bound, so each round
    // halves whichever retained-output field is currently largest.
    const OUTPUT_FIELDS: [&str; 2] = ["output", "partial_output"];
    let fits = |value: &Value| {
        serde_json::to_string(value)
            .map(|encoded| encoded.len() <= MAX_EXEC_REPLAY_JSON_BYTES)
            .unwrap_or(false)
    };
    if fits(result) {
        return result.clone();
    }
    let mut shrunk = result.clone();
    for _ in 0..64 {
        let Some(field) = OUTPUT_FIELDS
            .into_iter()
            .filter(|field| {
                shrunk
                    .get(*field)
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
            })
            .max_by_key(|field| {
                shrunk
                    .get(*field)
                    .and_then(Value::as_str)
                    .map_or(0, str::len)
            })
        else {
            return shrunk;
        };
        let replacement = {
            let text = shrunk[field].as_str().unwrap();
            let mut keep = text.len() / 2;
            while keep > 0 && !text.is_char_boundary(keep) {
                keep -= 1;
            }
            json!(&text[..keep])
        };
        if let Some(object) = shrunk.as_object_mut() {
            object.insert(field.to_owned(), replacement);
            object.insert("truncated".to_owned(), json!(true));
        }
        if fits(&shrunk) {
            return shrunk;
        }
    }
    shrunk
}

fn idempotency_error(code: &str, message: impl Into<String>) -> Value {
    pre_start_rejection(json!({
        "ok": false,
        "code": code,
        "message": message.into(),
        "retryable": false,
    }))
}

/// Reserve `(herdr_exec, idempotency_key)` before any delivery. `Ok(None)`
/// means this key is reserved for this request; `Ok(Some(replay))` returns the
/// recorded synchronous result of an already-settled key. A same-key/different
/// request and a still-pending row both fail closed without executing.
fn reserve_durable_exec(
    store: &Arc<Mutex<StateStore>>,
    key: &str,
    fingerprint: &str,
    intent: Option<ExecIntent>,
) -> Result<Option<Value>, Value> {
    let now = exec_now_ms();
    let key_hash = exec_key_hash(key);
    let op_id = format!("op:exec:{}", &key_hash[..32]);
    let unavailable = |message: String| {
        idempotency_error(
            "idempotency_store_unavailable",
            format!("{message}; the command was not executed"),
        )
    };
    let mut store = store
        .lock()
        .map_err(|_| unavailable("durable idempotency store lock is unavailable".to_owned()))?;
    let reservation = store
        .reserve_operation(
            EXEC_OPERATION_KIND,
            &key_hash,
            fingerprint,
            &op_id,
            now,
            // A reservation that may already have been delivered must never be
            // pruned by time alone, so the ownership claim carries no expiry.
            None,
        )
        .map_err(|error| unavailable(format!("durable idempotency reservation failed: {error}")))?;
    let record = match reservation {
        OperationReservation::Reserved => return Ok(None),
        OperationReservation::Existing(record) => record,
        // Capacity admission is scoped to browser_page.action; this kind is
        // never capped.
        OperationReservation::CapacityExhausted => {
            unreachable!("capacity admission is scoped to browser_page.action")
        }
    };
    if record.request_hash != fingerprint {
        return Err(pre_start_rejection(json!({
            "ok": false,
            "code": "idempotency_key_conflict",
            "message": "idempotency_key is already bound to a different herdr_exec request",
            "retryable": false,
            "op_id": record.op_id,
            "delivery_state": "not_delivered",
        })));
    }
    match record.state.as_deref() {
        // Pending stays fail-closed; herdr_exec reservations do not expire by time.
        Some("pending") => {
            let mut result = json!({
                "ok": false,
                "code": "idempotency_in_flight",
                "message": "a herdr_exec request with this idempotency_key is reserved and may already have been delivered",
                "delivery_state": "unknown",
                "retryable": false,
                "op_id": record.op_id,
                "hint": "A durable reservation exists without a settled outcome. Inspect existing exec sessions before another delivery; a runtime restart does not clear the reservation.",
            });
            if let Some(object) = result.as_object_mut() {
                exec_evidence::insert_uncertain_start(object);
            }
            Err(result)
        }
        Some("complete") => {
            let corrupt =
                |message: String| idempotency_error("idempotency_record_corrupt", message);
            let result_json = record.result_json.ok_or_else(|| {
                corrupt("completed idempotency record has no replay payload".into())
            })?;
            let mut replay: Value = serde_json::from_str(&result_json).map_err(|error| {
                corrupt(format!(
                    "completed idempotency replay payload is invalid: {error}"
                ))
            })?;
            let object = replay.as_object_mut().ok_or_else(|| {
                corrupt("completed idempotency replay payload is not an object".into())
            })?;
            if let Some(intent) = intent {
                object.insert("intent".to_owned(), json!(intent.as_str()));
            }
            object.insert("idempotent_replay".to_owned(), json!(true));
            object.insert("idempotency_persisted".to_owned(), json!(true));
            // The stored synchronous result keeps its own op_id/session_id;
            // the replay adds metadata only and never rewrites identity.
            // A settled row that is not a completed process must never imply a
            // blind retry; the caller resumes through the recorded session_id.
            let retry_mode = if object.get("phase").and_then(Value::as_str) == Some("completed") {
                "none"
            } else {
                "inspect_before_retry"
            };
            object.insert("safe_retry_mode".to_owned(), json!(retry_mode));
            Ok(Some(replay))
        }
        other => Err(idempotency_error(
            "idempotency_record_corrupt",
            format!("idempotency record has unsupported state {other:?}"),
        )),
    }
}

/// Release a reservation this request just inserted after the pre-delivery
/// mutation gate rejected it. It deletes exactly the row created for this
/// key/fingerprint/derived op_id, so a later identical request is not blocked
/// by a pending reservation that never delivered anything. Any mismatch is
/// surfaced to the caller as a fail-closed store error.
fn release_durable_exec(
    store: &Arc<Mutex<StateStore>>,
    key: &str,
    fingerprint: &str,
) -> Result<(), String> {
    let key_hash = exec_key_hash(key);
    let op_id = format!("op:exec:{}", &key_hash[..32]);
    let mut store = store
        .lock()
        .map_err(|_| "durable idempotency store lock is unavailable".to_owned())?;
    store.release_operation_reservation(EXEC_OPERATION_KIND, &key_hash, fingerprint, &op_id)
}

/// Persist the first synchronous submission result. A failure here is reported
/// on the real execution result rather than pretending the command did not run.
///
/// A result with explicit terminal evidence is bounded by the record TTL. Any
/// other shape — notably a bounded-wait timeout whose child may still be
/// running — is stored without an expiry so time alone can never release the
/// ownership claim and allow a duplicate delivery.
fn complete_durable_exec(
    store: &Arc<Mutex<StateStore>>,
    key: &str,
    fingerprint: &str,
    result: &Value,
) -> Result<(), String> {
    let result = replayable_exec_result(result);
    let result_json = serde_json::to_string(&result)
        .map_err(|error| format!("cannot encode herdr_exec replay payload: {error}"))?;
    if result_json.len() > MAX_EXEC_REPLAY_JSON_BYTES {
        return Err(format!(
            "herdr_exec replay payload exceeds {MAX_EXEC_REPLAY_JSON_BYTES} bytes"
        ));
    }
    let now = exec_now_ms();
    let mut store = store
        .lock()
        .map_err(|_| "durable idempotency store lock is unavailable".to_owned())?;
    store
        .complete_operation(
            EXEC_OPERATION_KIND,
            &exec_key_hash(key),
            fingerprint,
            &result_json,
            now,
            exec_completion_expiry(&result, now),
        )
        .map_err(|error| format!("durable idempotency completion failed: {error}"))
}

/// Terminal evidence for a recorded synchronous `herdr_exec` submission.
/// `execution.started == false` is terminal because the command was proven not
/// delivered; `execution.completed == true` and `phase == "completed"` are the
/// completed shapes. Everything else is treated as still uncertain.
fn exec_completion_expiry(result: &Value, now: i64) -> Option<i64> {
    let execution = result.get("execution");
    let terminal = result.get("phase").and_then(Value::as_str) == Some("completed")
        || execution
            .and_then(|value| value.get("completed"))
            .and_then(Value::as_bool)
            == Some(true)
        || execution
            .and_then(|value| value.get("started"))
            .and_then(Value::as_bool)
            == Some(false);
    terminal.then(|| now.saturating_add(EXEC_RECORD_TTL_MS as i64))
}

/// Attach the bounded durability metadata a declared request always exposes.
/// `persisted` is false for a declared intent that reserved nothing.
fn annotate_durable_result(
    mut result: Value,
    intent: Option<ExecIntent>,
    persisted: bool,
) -> Value {
    let settled = persisted && result.get("phase").and_then(Value::as_str) == Some("completed");
    if let Some(object) = result.as_object_mut() {
        if let Some(intent) = intent {
            object.insert("intent".to_owned(), json!(intent.as_str()));
        }
        object.insert("idempotency_persisted".to_owned(), json!(persisted));
        object.insert("idempotent_replay".to_owned(), json!(false));
        object.insert(
            "safe_retry_mode".to_owned(),
            json!(if settled {
                "none"
            } else {
                "inspect_before_retry"
            }),
        );
    }
    result
}

/// Pre-launch refusal when a Core `herdr_exec` request explicitly targets a
/// macOS TCC-protected root. Never launches a command or calls `terminal.run`.
pub fn core_protected_root_refusal(args: &Value) -> Option<Value> {
    let requested_root = ["project_root", "root", "cwd"]
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str).map(str::trim))
        .filter(|path| !path.is_empty())?;
    if !crate::macos_permissions::project_path_needs_protected_transport(Path::new(requested_root))
    {
        return None;
    }
    let workspace = args
        .get("workspace")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(core_protected_root_exec_error(
        workspace,
        Path::new(requested_root),
        command,
    ))
}

fn core_protected_root_exec_error(workspace: &str, root: &Path, command: &str) -> Value {
    pre_start_rejection(json!({
        "ok": false,
        "code": "core_protected_root_exec_unsupported",
        "operation": "herdr_exec",
        "runtime_backend": "herdr-core",
        "workspace": workspace,
        "project_root": root.to_string_lossy(),
        "command": command,
        "delivery_state": "not_delivered",
        "fallback_allowed": false,
        "retryable": false,
        "message": "protected (macOS TCC) root execution is refused by default under herdr-core; no command or terminal.run was started",
    }))
}

pub fn run_durable(
    client: &HerdrClient,
    snapshot: &Value,
    registry: &ExecRegistry,
    store: &Arc<Mutex<StateStore>>,
    args: &Value,
) -> Value {
    run_durable_inner(Some(client), snapshot, registry, store, args)
}

/// Core-mode `herdr_exec`: reuses the exact root selection, durable request
/// ledger, readonly/busy gates, timeouts, and `run_native_durable` execution
/// path without any TUI `HerdrClient` or `hc` `terminal.run` fallback.
/// Protected (macOS TCC) roots are refused pre-launch.
pub fn run_durable_for_core(
    snapshot: &Value,
    registry: &ExecRegistry,
    store: &Arc<Mutex<StateStore>>,
    args: &Value,
) -> Value {
    run_durable_inner(None, snapshot, registry, store, args)
}

/// `none`-backend `herdr_exec`: validates `project_root` against configured
/// `workspace_roots` topology and executes through `run_native_durable` with
/// durable idempotency, readonly, `HERDR_MCP_WRITE_ROOTS`, and TCC guards.
pub fn run_durable_for_none(
    topology: &projects::ProjectTopology,
    registry: &ExecRegistry,
    store: &Arc<Mutex<StateStore>>,
    args: &Value,
) -> Value {
    let request = match ExecRequest::parse(args) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let workspace_label = match optional_str(args, "workspace") {
        Ok(Some(value)) if !value.trim().is_empty() => value.trim(),
        Ok(_) => "none",
        Err(error) => return error,
    };
    let invocation = match resolve_exec_invocation(args) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let command = invocation.rendered();
    let project_root = match optional_str(args, "project_root") {
        Ok(Some(value)) => Some(value),
        Ok(None) => match optional_str(args, "root") {
            Ok(value) => value,
            Err(error) => return error,
        },
        Err(error) => return error,
    };
    if let Some(requested_root) = project_root
        && crate::macos_permissions::project_path_needs_protected_transport(Path::new(
            requested_root,
        ))
    {
        if crate::tcc_auth::is_managed_host_tcc_active() {
            if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                "herdr_exec",
                Some(workspace_label),
                Path::new(requested_root),
                &command,
            ) {
                return refusal;
            }
        } else {
            return crate::exec_tools::none_protected_root_error(
                "herdr_exec",
                Some(workspace_label),
                Path::new(requested_root),
                &command,
            );
        }
    }
    let timeout_ms = match optional_u64(args, "timeout_ms", 1, MAX_TIMEOUT_MS) {
        Ok(value) => value.unwrap_or(DEFAULT_TIMEOUT_MS),
        Err(error) => return error,
    };
    let confirm_busy = match optional_bool(args, "confirm_busy") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => return error,
    };
    let max_output_bytes =
        match optional_u64(args, "max_output_bytes", 1, EXEC_MAX_OUTPUT_BYTES_CAP) {
            Ok(value) => usize::try_from(value.unwrap_or(EXEC_OUTPUT_READ_DEFAULT as u64))
                .unwrap_or(EXEC_OUTPUT_READ_DEFAULT),
            Err(error) => return error,
        };

    let roots = crate::fs_security::validated_roots_from(topology);
    let effective_root = match select_project_root(project_root, &roots) {
        Ok(Some(root)) => root,
        Ok(None) => {
            return pre_start_rejection(json!({
                "ok": false,
                "reason": "project_root_required",
                "workspace": workspace_label,
                "candidates": roots.iter().map(|root| root.to_string_lossy()).collect::<Vec<_>>(),
                "hint": if roots.is_empty() {
                    "No workspace_roots are configured for runtime.backend=none; configure workspace_roots in config.json."
                } else {
                    "Multiple workspace_roots are configured; pass project_root matching one of the returned candidates."
                },
            }));
        }
        Err(wanted) => {
            return pre_start_rejection(json!({
                "ok": false,
                "reason": "outside_managed_roots",
                "workspace": workspace_label,
                "project_root": wanted.to_string_lossy(),
                "candidates": roots.iter().map(|root| root.to_string_lossy()).collect::<Vec<_>>(),
                "hint": "project_root must match one of the configured workspace_roots.",
            }));
        }
    };
    if crate::macos_permissions::project_path_needs_protected_transport(&effective_root) {
        if crate::tcc_auth::is_managed_host_tcc_active() {
            if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                "herdr_exec",
                Some(workspace_label),
                &effective_root,
                &command,
            ) {
                return refusal;
            }
        } else {
            return crate::exec_tools::none_protected_root_error(
                "herdr_exec",
                Some(workspace_label),
                &effective_root,
                &command,
            );
        }
    }

    let empty_snapshot = json!({});
    let (reservation, working) = match reserve_and_check_mutation(
        store,
        (&empty_snapshot, topology),
        (workspace_label, &effective_root),
        &request,
        &invocation,
        (confirm_busy, timeout_ms, max_output_bytes),
    ) {
        Ok(value) => value,
        Err(error) => return error,
    };

    let run = run_native_durable(
        registry,
        (workspace_label, &effective_root),
        &invocation,
        &command,
        timeout_ms,
        max_output_bytes,
        &working,
    );
    projects::invalidate_git_status_cache_for_path(&effective_root);
    finish_durable(store, reservation, request.intent, run)
}

type ReservedMutation<'a> = (Option<(&'a str, String)>, Vec<Value>);

fn reserve_and_check_mutation<'a>(
    store: &Arc<Mutex<StateStore>>,
    context: (&Value, &projects::ProjectTopology),
    target: (&str, &Path),
    request: &ExecRequest<'a>,
    invocation: &ExecInvocation,
    options: (bool, u64, usize),
) -> Result<ReservedMutation<'a>, Value> {
    let (snapshot, topology) = context;
    let (workspace_id, effective_root) = target;
    let (confirm_busy, timeout_ms, max_output_bytes) = options;
    let mut reservation: Option<(&str, String)> = None;
    if let Some(key) = request.key {
        let fingerprint = exec_request_fingerprint(
            workspace_id,
            effective_root,
            invocation,
            request.intent,
            confirm_busy,
            timeout_ms,
            max_output_bytes,
        );
        match reserve_durable_exec(store, key, &fingerprint, request.intent) {
            Ok(Some(replay)) => return Err(replay),
            Ok(None) => reservation = Some((key, fingerprint)),
            Err(error) => return Err(error),
        }
    }

    let working = match mutation::check_with_topology(
        snapshot,
        topology,
        effective_root,
        confirm_busy,
    ) {
        Ok(working) => working,
        Err(error) => {
            // A newly inserted reservation never delivered anything, so it
            // must be released rather than left pending to block a later
            // identical request. A failed release is reported as an
            // explicit fail-closed outcome, not a misleading busy response.
            if let Some((key, fingerprint)) = reservation.as_ref()
                && let Err(release_error) = release_durable_exec(store, key, fingerprint)
            {
                return Err(idempotency_error(
                    "idempotency_store_unavailable",
                    format!(
                        "the pre-delivery mutation gate rejected the request and its pending reservation could not be released ({release_error}); the command was not delivered"
                    ),
                ));
            }
            return Err(pre_start_rejection(error));
        }
    };
    Ok((reservation, working))
}

fn run_durable_inner(
    client: Option<&HerdrClient>,
    snapshot: &Value,
    registry: &ExecRegistry,
    store: &Arc<Mutex<StateStore>>,
    args: &Value,
) -> Value {
    let request = match ExecRequest::parse(args) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let workspace_target = match required_str(args, "workspace") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let invocation = match resolve_exec_invocation(args) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let command = invocation.rendered();
    let project_root = match optional_str(args, "project_root") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let managed_host_tcc = crate::tcc_auth::is_managed_host_tcc_active();
    if (client.is_none() || managed_host_tcc)
        && let Some(requested_root) = project_root
        && crate::macos_permissions::project_path_needs_protected_transport(Path::new(
            requested_root,
        ))
    {
        if managed_host_tcc {
            if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                "herdr_exec",
                Some(workspace_target),
                Path::new(requested_root),
                &command,
            ) {
                return refusal;
            }
        } else {
            return core_protected_root_exec_error(
                workspace_target,
                Path::new(requested_root),
                &command,
            );
        }
    }
    let timeout_ms = match optional_u64(args, "timeout_ms", 1, MAX_TIMEOUT_MS) {
        Ok(value) => value.unwrap_or(DEFAULT_TIMEOUT_MS),
        Err(error) => return error,
    };
    let confirm_busy = match optional_bool(args, "confirm_busy") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => return error,
    };
    let max_output_bytes =
        match optional_u64(args, "max_output_bytes", 1, EXEC_MAX_OUTPUT_BYTES_CAP) {
            Ok(value) => usize::try_from(value.unwrap_or(EXEC_OUTPUT_READ_DEFAULT as u64))
                .unwrap_or(EXEC_OUTPUT_READ_DEFAULT),
            Err(error) => return error,
        };
    let Some(workspace) = resolve_workspace(snapshot, workspace_target) else {
        return pre_start_rejection(json!({
            "ok": false,
            "reason": "workspace_not_found",
            "workspace": workspace_target,
        }));
    };
    let topology = projects::derive_routing_cached(snapshot);
    let current_projects = projects::projects_for_workspace(&topology, &workspace.id);
    let roots = current_projects
        .iter()
        .map(|project| project.root.clone())
        .collect::<Vec<_>>();
    let unresolved_protected_ambiguity = project_root.is_none()
        && client.is_none()
        && !roots.is_empty()
        && workspace.unresolved_protected_member_present;
    let effective_root = match if unresolved_protected_ambiguity {
        Ok(None)
    } else {
        select_project_root(project_root, &roots)
    } {
        Ok(Some(root)) => root,
        Ok(None) if roots.is_empty() && client.is_none() && workspace.protected_member_present => {
            if managed_host_tcc {
                if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                    "herdr_exec",
                    Some(&workspace.id),
                    Path::new(""),
                    &command,
                ) {
                    return refusal;
                }
                return pre_start_rejection(json!({
                    "ok": false,
                    "reason": "project_root_required",
                    "workspace": workspace.id,
                    "candidates": [],
                    "current_projects": detailed_project_views(snapshot, &workspace.id),
                    "hint": "This workspace has no current project root; project_root requires a current attached project.",
                }));
            }
            return core_protected_root_exec_error(&workspace.id, Path::new(""), &command);
        }
        Ok(None) if roots.is_empty() => {
            return pre_start_rejection(json!({
                "ok": false,
                "reason": "project_root_required",
                "workspace": workspace.id,
                "candidates": [],
                "current_projects": detailed_project_views(snapshot, &workspace.id),
                "hint": "This workspace has no current project root; project_root requires a current attached project.",
            }));
        }
        Ok(None) => {
            return pre_start_rejection(json!({
                "ok": false,
                "reason": "project_root_required",
                "workspace": workspace.id,
                "candidates": roots.iter().map(|root| root.to_string_lossy()).collect::<Vec<_>>(),
                "current_projects": detailed_project_views(snapshot, &workspace.id),
                "hint": "This workspace has multiple project roots; project_root must match one of the returned candidates.",
            }));
        }
        Err(wanted) => {
            return pre_start_rejection(json!({
                "ok": false,
                "reason": "project_root_not_in_workspace",
                "workspace": workspace.id,
                "project_root": wanted.to_string_lossy(),
                "candidates": roots.iter().map(|root| root.to_string_lossy()).collect::<Vec<_>>(),
                "current_projects": detailed_project_views(snapshot, &workspace.id),
                "hint": "project_root must match one of this workspace's returned project-root candidates.",
            }));
        }
    };
    if (client.is_none() || managed_host_tcc)
        && crate::macos_permissions::project_path_needs_protected_transport(&effective_root)
    {
        if managed_host_tcc {
            if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                "herdr_exec",
                Some(&workspace.id),
                &effective_root,
                &command,
            ) {
                return refusal;
            }
        } else {
            return core_protected_root_exec_error(&workspace.id, &effective_root, &command);
        }
    }
    // Opt-in durable idempotency, resolved and reserved before the live busy
    // gate. An already-settled replay and an existing pending/conflict outcome
    // both deliver no command, so they must return regardless of later busy
    // state. A newly Reserved key still has to pass the pre-delivery mutation
    // gate below before anything is delivered. A declared intent with no key
    // (`read_only`) reserves nothing and is served as an ordinary request that
    // merely reports its intent.
    let (reservation, working) = match reserve_and_check_mutation(
        store,
        (snapshot, &topology),
        (&workspace.id, &effective_root),
        &request,
        &invocation,
        (confirm_busy, timeout_ms, max_output_bytes),
    ) {
        Ok(value) => value,
        Err(error) => return error,
    };

    // Ordinary, non-interactive execution reuses the durable native
    // `ExecRegistry` backend as start + bounded synchronous wait + result. The
    // visible utility pane is retained only for macOS protected user paths on
    // TUI, where the rotating runtime must not become the TCC responsible
    // client. Under Core (`client.is_none()`), protected paths are refused
    // before launch above and never fall through here.
    if crate::macos_permissions::project_path_needs_protected_transport(&effective_root) {
        if managed_host_tcc {
            if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                "herdr_exec",
                Some(&workspace.id),
                &effective_root,
                &command,
            ) {
                if let Some((key, fingerprint)) = reservation.as_ref()
                    && let Err(release_error) = release_durable_exec(store, key, fingerprint)
                {
                    return idempotency_error(
                        "idempotency_store_unavailable",
                        format!(
                            "protected-root refusal could not release its pending reservation ({release_error}); the command was not delivered"
                        ),
                    );
                }
                return refusal;
            }
        } else if client.is_none() {
            if let Some((key, fingerprint)) = reservation.as_ref()
                && let Err(release_error) = release_durable_exec(store, key, fingerprint)
            {
                return idempotency_error(
                    "idempotency_store_unavailable",
                    format!(
                        "protected-root refusal could not release its pending reservation ({release_error}); the command was not delivered"
                    ),
                );
            }
            return core_protected_root_exec_error(&workspace.id, &effective_root, &command);
        } else {
            let client = client.expect("client checked above");
            #[cfg(unix)]
            {
                let _ = cleanup_stale_scripts();
                // #332 slice C: an independently declared read-only command must not
                // queue behind (or hold) the shared utility pane. It runs in its own
                // one-shot pane instead, so two parallel read-only executions never
                // contend; the pane is reclaimed on completion, failure and timeout.
                // Default/write/protected-path executions keep the existing utility
                // pane, so interactive foreground contention still refuses exactly
                // as before.
                let run = if request.intent == Some(ExecIntent::ReadOnly) {
                    run_oneshot_readonly(
                        client,
                        registry,
                        (&workspace.id, &effective_root),
                        &command,
                        timeout_ms,
                        max_output_bytes,
                        &working,
                    )
                } else {
                    run_unix_durable(
                        client,
                        snapshot,
                        registry,
                        (&workspace.id, &effective_root),
                        &command,
                        timeout_ms,
                        max_output_bytes,
                        &working,
                    )
                };
                projects::invalidate_git_status_cache_for_path(&effective_root);
                return finish_durable(store, reservation, request.intent, run);
            }
            #[cfg(not(unix))]
            {
                let _ = client;
                return finish_durable(
                    store,
                    reservation,
                    request.intent,
                    pre_start_rejection(json!({
                        "ok": false,
                        "code": "unsupported_platform",
                        "message": "protected-path execution requires the macOS utility-pane transport",
                        "workspace": workspace.id,
                        "command": command,
                        "effective_cwd": effective_root.to_string_lossy(),
                        "project_root": effective_root.to_string_lossy(),
                    })),
                );
            }
        }
    }

    #[cfg(not(unix))]
    let _ = (client, snapshot);

    let run = run_native_durable(
        registry,
        (&workspace.id, &effective_root),
        &invocation,
        &command,
        timeout_ms,
        max_output_bytes,
        &working,
    );
    projects::invalidate_git_status_cache_for_path(&effective_root);
    finish_durable(store, reservation, request.intent, run)
}

/// Persist the first synchronous submission result for a reserved key.
///
/// The row records that the synchronous `herdr_exec` submission result was
/// captured, not that a timed-out child process later exited. A persistence
/// failure after execution is reported on the real result instead of implying a
/// blind retry. A declared intent that reserved nothing reports its intent with
/// no durable record claimed.
fn finish_durable(
    store: &Arc<Mutex<StateStore>>,
    reservation: Option<(&str, String)>,
    intent: Option<ExecIntent>,
    result: Value,
) -> Value {
    let Some((key, fingerprint)) = reservation else {
        return match intent {
            Some(intent) => annotate_durable_result(result, Some(intent), false),
            None => result,
        };
    };
    let result = annotate_durable_result(result, intent, true);
    match complete_durable_exec(store, key, &fingerprint, &result) {
        Ok(()) => result,
        Err(error) => annotate_completion_failure(result, error),
    }
}

/// The command already ran, so the real execution result stays truthful and the
/// missing replay record is reported as metadata. The reservation usually stays
/// pending/in-flight, which itself blocks a duplicate delivery, so a blind retry
/// is never implied.
fn annotate_completion_failure(mut result: Value, error: String) -> Value {
    if let Some(object) = result.as_object_mut() {
        object.insert("idempotency_persisted".to_owned(), json!(false));
        object.insert("safe_retry_mode".to_owned(), json!("inspect_before_retry"));
        object.insert(
            "idempotency_warning".to_owned(),
            json!(format!(
                "{error}; the completion result was not persisted and the durable reservation may still be pending/in-flight. Inspect the session/process state before retrying, and do not retry blindly."
            )),
        );
    }
    result
}

fn resolve_exec_invocation(args: &Value) -> Result<ExecInvocation, Value> {
    let command = optional_str(args, "command")?;
    let steps = args.get("steps");
    match (command, steps) {
        (Some(""), _) => Err(invalid("command must not be empty")),
        (Some(_), Some(_)) => Err(invalid("exactly one of command or steps is allowed")),
        (Some(command), None) => Ok(ExecInvocation::Command(command.to_owned())),
        (None, Some(steps)) => structured_steps(steps).map(ExecInvocation::Steps),
        (None, None) => Err(invalid("exactly one of command or steps is required")),
    }
}

fn structured_steps(value: &Value) -> Result<Vec<StructuredExecStep>, Value> {
    let steps: Vec<StructuredExecStep> = serde_json::from_value(value.clone())
        .map_err(|_| invalid("steps must be an array of {program,args} objects"))?;
    if steps.is_empty() || steps.len() > MAX_STRUCTURED_STEPS {
        return Err(invalid(&format!(
            "steps must contain 1..={MAX_STRUCTURED_STEPS} items"
        )));
    }
    for (index, step) in steps.iter().enumerate() {
        if step.program.is_empty() || step.program.contains('\0') {
            return Err(invalid(&format!(
                "steps[{index}].program must be non-empty and contain no NUL"
            )));
        }
        if step.args.len() > MAX_STRUCTURED_ARGS || step.args.iter().any(|arg| arg.contains('\0')) {
            return Err(invalid(&format!(
                "steps[{index}].args must contain at most {MAX_STRUCTURED_ARGS} NUL-free strings"
            )));
        }
    }
    Ok(steps)
}

pub(crate) fn start_private_pane_session(
    client: &HerdrClient,
    registry: &ExecRegistry,
    workspace_id: &str,
    effective_root: &Path,
    command: &str,
    stream_cap: usize,
) -> Value {
    #[cfg(windows)]
    {
        let _ = (
            client,
            registry,
            workspace_id,
            effective_root,
            command,
            stream_cap,
        );
        json!({
            "ok": false,
            "code": "unsupported_platform",
            "message": "private pane execution requires the Windows Herdr named-pipe transport, which is still pending",
        })
    }

    #[cfg(unix)]
    {
        let pane = match client.call_with_timeout(
            "pane.split",
            json!({
                "workspace_id": workspace_id,
                "direction": "right",
                "cwd": effective_root.to_string_lossy(),
                "focus": false,
            }),
            SPLIT_TIMEOUT,
        ) {
            Ok(value) => value,
            Err(error) => {
                return private_pane_control_plane_error(
                    workspace_id,
                    command,
                    format!("cannot create private exec pane: {}", error.message),
                );
            }
        };
        let Some(pane_id) = extract_pane_id(&pane) else {
            // The split may have created a pane whose id the response does not
            // expose; without an id nothing can be closed or tracked, so the
            // result must say so instead of claiming a clean start.
            let mut result = private_pane_control_plane_error(
                workspace_id,
                command,
                "pane.split returned no pane id; the created pane is unaddressable and may remain open".to_owned(),
            );
            if let Some(object) = result.as_object_mut() {
                object.insert("created_exec_pane".to_owned(), json!(true));
                object.insert("pane_reclaimed".to_owned(), json!(false));
            }
            return result;
        };
        let pane_renamed = client
            .call_with_timeout(
                "pane.rename",
                json!({"pane_id": pane_id, "label": "herdr-mcp:exec"}),
                PRE_SEND_TIMEOUT,
            )
            .is_ok();
        if let Err(error) = client.call_with_timeout(
            "pane.wait_for_output",
            json!({
                "pane_id": pane_id,
                "source": "recent_unwrapped",
                "match": {"type": "regex", "value": "[%#$>❯] ?$"},
                "timeout_ms": 5_000,
            }),
            Duration::from_secs(6),
        ) {
            let pane_reclaimed = client
                .call_with_timeout("pane.close", json!({"pane_id": pane_id}), PRE_SEND_TIMEOUT)
                .is_ok();
            let mut result = private_pane_control_plane_error(
                workspace_id,
                command,
                format!(
                    "private exec pane shell did not become ready: {}",
                    error.message
                ),
            );
            if let Some(object) = result.as_object_mut() {
                object.insert("created_exec_pane".to_owned(), json!(true));
                object.insert("pane_id".to_owned(), json!(pane_id));
                object.insert("pane_reclaimed".to_owned(), json!(pane_reclaimed));
            }
            return result;
        }

        match registry.start_in_private_pane_with_cap(effective_root, command, &pane_id, stream_cap)
        {
            Ok(mut value) => {
                if let Some(object) = value.as_object_mut() {
                    object.insert("workspace".to_owned(), json!(workspace_id));
                    object.insert("created_exec_pane".to_owned(), json!(true));
                    object.insert("pane_renamed".to_owned(), json!(pane_renamed));
                }
                value
            }
            Err(error) => {
                if error.stage.proves_nothing_delivered() {
                    let pane_reclaimed = client
                        .call_with_timeout(
                            "pane.close",
                            json!({"pane_id": pane_id}),
                            PRE_SEND_TIMEOUT,
                        )
                        .is_ok();
                    return private_pane_start_failure(
                        workspace_id,
                        &pane_id,
                        command,
                        error.with_pane_reclaimed(pane_reclaimed),
                    );
                }
                private_pane_start_failure(workspace_id, &pane_id, command, error)
            }
        }
    }
}

/// One-shot read-only execution (#332 slice C).
///
/// Creates a task-owned private pane, starts the command there, waits bounded,
/// and reclaims the pane on completion, failure and timeout. It never touches
/// the remembered utility pane or the utility submission lock, so independent
/// read-only commands cannot return `utility_pane_not_ready` to each other. No
/// queue, scheduler or session retention is introduced: a timed-out read-only
/// command is terminated with its pane because it declared no side effect.
#[cfg(unix)]
fn run_oneshot_readonly(
    client: &HerdrClient,
    registry: &ExecRegistry,
    target: (&str, &Path),
    command: &str,
    timeout_ms: u64,
    max_output_bytes: usize,
    working: &[Value],
) -> Value {
    let (workspace_id, effective_root) = target;
    let started = Instant::now();
    let start = start_private_pane_session(
        client,
        registry,
        workspace_id,
        effective_root,
        command,
        stream_buffer_cap(max_output_bytes),
    );
    let pane_id = start
        .get("pane_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if start.get("ok").and_then(Value::as_bool) != Some(true) {
        // The private-pane start path already closes the pane when the failure
        // proves nothing was delivered; keep its fail-closed result.
        return start;
    }
    let (Some(pane_id), Some(session_id)) = (
        pane_id,
        start
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
    ) else {
        if let Some(pane_id) = start.get("pane_id").and_then(Value::as_str) {
            let _ = client.call_with_timeout(
                "pane.close",
                json!({"pane_id": pane_id}),
                PRE_SEND_TIMEOUT,
            );
        }
        return json!({"ok": false, "code": "exec_start_failed", "message": "one-shot read-only exec start returned no session_id"});
    };
    let deadline = Duration::from_millis(timeout_ms);
    loop {
        let read = registry.read(&session_id, "both", 0, max_output_bytes);
        if read.get("phase").and_then(Value::as_str) == Some("completed") {
            let exit_code = read.get("exit_code").cloned().unwrap_or(Value::Null);
            let ok = exit_code.as_i64() == Some(0);
            let mut result = Map::new();
            result.insert("ok".to_owned(), json!(ok));
            result.insert("backend".to_owned(), json!("private_pane"));
            result.insert("workspace".to_owned(), json!(workspace_id));
            result.insert("pane_id".to_owned(), json!(pane_id));
            result.insert("created_exec_pane".to_owned(), json!(true));
            result.insert("one_shot_pane".to_owned(), json!(true));

            if let Some(pane_renamed) = start.get("pane_renamed") {
                result.insert("pane_renamed".to_owned(), pane_renamed.clone());
            }
            result.insert("command".to_owned(), json!(command));
            result.insert("session_id".to_owned(), json!(session_id));
            result.insert("op_id".to_owned(), json!(session_id));
            result.insert("phase".to_owned(), json!("completed"));
            result.insert("exit_code".to_owned(), exit_code);
            result.insert(
                "output".to_owned(),
                read.get("text").cloned().unwrap_or_else(|| json!("")),
            );
            result.insert(
                "effective_cwd".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            result.insert(
                "project_root".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            for key in [
                "progress",
                "truncated",
                "compacted",
                "counts",
                "bytes_total",
                "pane_reclaimed",
                "pane_reclaim_error",
            ] {
                if let Some(value) = read.get(key) {
                    result.insert(key.to_owned(), value.clone());
                }
            }
            let observed_exit_code = result.get("exit_code").and_then(Value::as_i64);
            exec_evidence::insert_completed_evidence(&mut result, observed_exit_code);
            project_structured_output(&mut result, registry, &session_id);
            add_working_warning(&mut result, working);
            return Value::Object(result);
        }
        if started.elapsed() >= deadline {
            // Terminate and reclaim the one-shot pane: the caller declared no
            // side effect, so the command is stopped rather than left running
            // in a pane no later call will address. The pane-close outcome is
            // reported verbatim; a control-plane failure must not be folded
            // into "reclaimed".
            let killed = registry.kill(&session_id);
            let kill_closed_pane =
                killed.get("pane_reclaimed").and_then(Value::as_bool) == Some(true);
            let reclaim_attempted = killed.get("pane_reclaimed").and_then(Value::as_bool)
                == Some(false)
                || killed.get("ok").and_then(Value::as_bool) != Some(true);
            // Kill only leaves the pane closed when its own pane.close
            // succeeded; any other kill outcome gets one direct pane.close
            // fallback, and the response reports the final observed state.
            let fallback_close_error = (!kill_closed_pane && reclaim_attempted)
                .then(|| {
                    client
                        .call_with_timeout(
                            "pane.close",
                            json!({"pane_id": pane_id}),
                            PRE_SEND_TIMEOUT,
                        )
                        .err()
                        .map(|error| error.message)
                })
                .flatten();
            let pane_reclaimed =
                kill_closed_pane || (reclaim_attempted && fallback_close_error.is_none());
            let mut result = Map::new();
            result.insert("ok".to_owned(), json!(false));
            result.insert("code".to_owned(), json!("exec_timeout"));
            result.insert("backend".to_owned(), json!("private_pane"));
            result.insert("workspace".to_owned(), json!(workspace_id));
            result.insert("pane_id".to_owned(), json!(pane_id));
            result.insert("created_exec_pane".to_owned(), json!(true));
            result.insert("one_shot_pane".to_owned(), json!(true));
            if let Some(pane_renamed) = start.get("pane_renamed") {
                result.insert("pane_renamed".to_owned(), pane_renamed.clone());
            }
            result.insert("pane_reclaimed".to_owned(), json!(pane_reclaimed));
            if let Some(error) = fallback_close_error {
                result.insert("pane_reclaim_error".to_owned(), json!(error));
            } else if !pane_reclaimed && let Some(error) = killed.get("pane_reclaim_error") {
                result.insert("pane_reclaim_error".to_owned(), error.clone());
            }
            result.insert("command".to_owned(), json!(command));
            result.insert("session_id".to_owned(), json!(session_id));
            result.insert("op_id".to_owned(), json!(session_id));
            result.insert("phase".to_owned(), json!("running"));
            result.insert(
                "partial_output".to_owned(),
                read.get("text").cloned().unwrap_or_else(|| json!("")),
            );
            result.insert(
                "effective_cwd".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            result.insert(
                "project_root".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            exec_evidence::insert_timeout_evidence(&mut result);
            add_working_warning(&mut result, working);
            result.insert(
                "hint".to_owned(),
                if pane_reclaimed {
                    json!("the declared read-only command exceeded timeout_ms; its one-shot pane was terminated and reclaimed (no retained session). Re-run a bounded read-only command instead of reading this session.")
                } else {
                    json!("the declared read-only command exceeded timeout_ms and was terminated, but the one-shot pane could not be reclaimed; it may remain open. Inspect and close it via the returned pane_id before re-running.")
                },
            );
            return Value::Object(result);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn utility_submission_lock(workspace_id: &str) -> Arc<Mutex<()>> {
    let mut locks = UTILITY_SUBMISSION_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Holders and waiters both keep an Arc. Reclaim other idle buckets.
    locks.retain(|id, lock| id == workspace_id || Arc::strong_count(lock) > 1);
    Arc::clone(locks.entry(workspace_id.to_owned()).or_default())
}

#[cfg(unix)]
fn utility_owned_wait_budget(timeout_ms: u64) -> Duration {
    Duration::from_millis((timeout_ms / 2).clamp(2_000, 8_000))
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn run_unix_durable(
    client: &HerdrClient,
    snapshot: &Value,
    registry: &ExecRegistry,
    target: (&str, &Path),
    command: &str,
    timeout_ms: u64,
    max_output_bytes: usize,
    working: &[Value],
) -> Value {
    let (workspace_id, effective_root) = target;
    let started = Instant::now();
    let submission_lock = utility_submission_lock(workspace_id);
    let submission_guard = submission_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let (pane_id, created) =
        match prepare_utility_pane(client, snapshot, workspace_id, effective_root) {
            Ok(value) => value,
            Err(PrepareError::ControlPlane(message)) => {
                return utility_pane_control_plane_error(workspace_id, command, message);
            }
            Err(PrepareError::Other { code, message }) => {
                let mut result = Map::new();
                result.insert("ok".to_owned(), json!(false));
                result.insert("code".to_owned(), json!(code));
                result.insert("message".to_owned(), json!(message));
                result.insert("backend".to_owned(), json!("utility_pane"));
                result.insert("workspace".to_owned(), json!(workspace_id));
                result.insert("command".to_owned(), json!(command));
                result.insert("delivery_state".to_owned(), json!("not_delivered"));
                result.insert(
                    "hint".to_owned(),
                    json!("failed to prepare utility pane before command delivery"),
                );
                exec_evidence::insert_control_plane_rejection(&mut result);
                return Value::Object(result);
            }
        };

    if let Err(result) = ensure_utility_pane_ready(
        client,
        registry,
        workspace_id,
        &pane_id,
        command,
        utility_owned_wait_budget(timeout_ms),
    ) {
        return result;
    }

    let start = match registry.start_in_existing_pane_with_cap(
        effective_root,
        command,
        &pane_id,
        stream_buffer_cap(max_output_bytes),
    ) {
        Ok(value) => value,
        Err(message) => {
            return utility_pane_start_failure(workspace_id, &pane_id, command, message);
        }
    };
    let Some(session_id) = start.get("session_id").and_then(Value::as_str) else {
        return json!({"ok": false, "code": "exec_start_failed", "message": "durable exec start returned no session_id"});
    };
    // Submission ownership has transferred to the durable session. The
    // synchronous wait below must not serialize unrelated later submissions.
    drop(submission_guard);
    drop(submission_lock);
    let deadline = Duration::from_millis(timeout_ms);
    loop {
        let read = registry.read(session_id, "both", 0, max_output_bytes);
        let completed = read.get("phase").and_then(Value::as_str) == Some("completed");
        if completed {
            let exit_code = read.get("exit_code").cloned().unwrap_or(Value::Null);
            let ok = exit_code.as_i64() == Some(0);
            let output = read.get("text").cloned().unwrap_or_else(|| json!(""));
            let mut result = Map::new();
            result.insert("ok".to_owned(), json!(ok));
            result.insert("backend".to_owned(), json!("utility_pane"));
            result.insert("workspace".to_owned(), json!(workspace_id));
            result.insert("pane_id".to_owned(), json!(pane_id));
            result.insert("created_utility_pane".to_owned(), json!(created));
            result.insert("command".to_owned(), json!(command));
            result.insert("session_id".to_owned(), json!(session_id));
            result.insert("op_id".to_owned(), json!(session_id));
            result.insert("phase".to_owned(), json!("completed"));
            result.insert("exit_code".to_owned(), exit_code);
            result.insert("output".to_owned(), output);
            result.insert(
                "effective_cwd".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            result.insert(
                "project_root".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            if let Some(progress) = read.get("progress") {
                result.insert("progress".to_owned(), progress.clone());
            }
            if let Some(truncated) = read.get("truncated") {
                result.insert("truncated".to_owned(), truncated.clone());
            }
            if let Some(bytes_total) = read.get("bytes_total") {
                result.insert("bytes_total".to_owned(), bytes_total.clone());
            }
            if let Some(compacted) = read.get("compacted") {
                result.insert("compacted".to_owned(), compacted.clone());
            }
            if let Some(counts) = read.get("counts") {
                result.insert("counts".to_owned(), counts.clone());
            }
            let observed_exit_code = result.get("exit_code").and_then(Value::as_i64);
            exec_evidence::insert_completed_evidence(&mut result, observed_exit_code);
            project_structured_output(&mut result, registry, session_id);
            add_working_warning(&mut result, working);
            return Value::Object(result);
        }
        if started.elapsed() >= deadline {
            let partial = read.get("text").cloned().unwrap_or_else(|| json!(""));
            let mut result = Map::new();
            result.insert("ok".to_owned(), json!(false));
            result.insert("code".to_owned(), json!("exec_timeout"));
            result.insert("backend".to_owned(), json!("utility_pane"));
            result.insert("workspace".to_owned(), json!(workspace_id));
            result.insert("pane_id".to_owned(), json!(pane_id));
            result.insert("created_utility_pane".to_owned(), json!(created));
            result.insert("command".to_owned(), json!(command));
            result.insert("session_id".to_owned(), json!(session_id));
            result.insert("op_id".to_owned(), json!(session_id));
            result.insert("phase".to_owned(), json!("running"));
            result.insert("partial_output".to_owned(), partial);
            result.insert(
                "effective_cwd".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            result.insert(
                "project_root".to_owned(),
                json!(effective_root.to_string_lossy()),
            );
            if let Some(progress) = read.get("progress") {
                result.insert("progress".to_owned(), progress.clone());
            }
            exec_evidence::insert_timeout_evidence(&mut result);
            add_working_warning(&mut result, working);
            result.insert(
                "hint".to_owned(),
                json!("command is still tracked; call herdr_exec_read with this session_id for final status/output and do not re-send it"),
            );
            return Value::Object(result);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Native-default synchronous execution: start one durable native session, then
/// wait a bounded time for it. A single structured step uses literal argv via
/// `start_native_program`; a multi-step sequence reuses the shell-quoted
/// `&&` chain so it stays sequential, stops on the first non-zero exit, and
/// shares one bounded timeout. No second executor, queue, or scheduler is
/// introduced.
fn run_native_durable(
    registry: &ExecRegistry,
    target: (&str, &Path),
    invocation: &ExecInvocation,
    command: &str,
    timeout_ms: u64,
    max_output_bytes: usize,
    working: &[Value],
) -> Value {
    let (workspace_id, effective_root) = target;
    let started = Instant::now();
    let started_result = match invocation {
        ExecInvocation::Command(command) => registry.start_native_with_cap(
            effective_root,
            command,
            stream_buffer_cap(max_output_bytes),
        ),
        ExecInvocation::Steps(steps) => match steps.as_slice() {
            [step] => registry.start_native_program_with_cap(
                effective_root,
                &step.program,
                &step.args,
                stream_buffer_cap(max_output_bytes),
            ),
            _ => registry.start_native_with_cap(
                effective_root,
                &invocation.rendered(),
                stream_buffer_cap(max_output_bytes),
            ),
        },
    };
    let start = match started_result {
        Ok(value) => value,
        Err(message) => {
            let mut result = Map::new();
            result.insert("ok".to_owned(), json!(false));
            result.insert("code".to_owned(), json!("exec_start_failed"));
            result.insert("message".to_owned(), json!(message));
            result.insert("backend".to_owned(), json!("native"));
            result.insert("workspace".to_owned(), json!(workspace_id));
            result.insert("command".to_owned(), json!(command));
            result.insert("delivery_state".to_owned(), json!("unknown"));
            exec_evidence::insert_uncertain_start(&mut result);
            result.insert(
                "hint".to_owned(),
                json!("Native command start outcome is uncertain; existing session/process state determines whether another start is safe."),
            );
            return Value::Object(result);
        }
    };
    let Some(session_id) = start.get("session_id").and_then(Value::as_str) else {
        let mut result = Map::new();
        result.insert("ok".to_owned(), json!(false));
        result.insert("code".to_owned(), json!("exec_start_failed"));
        result.insert(
            "message".to_owned(),
            json!("native exec start returned no session_id"),
        );
        result.insert("backend".to_owned(), json!("native"));
        result.insert("workspace".to_owned(), json!(workspace_id));
        result.insert("command".to_owned(), json!(command));
        result.insert("delivery_state".to_owned(), json!("unknown"));
        exec_evidence::insert_uncertain_start(&mut result);
        return Value::Object(result);
    };
    let session_id = session_id.to_owned();
    let deadline = Duration::from_millis(timeout_ms);
    loop {
        let read = registry.read(&session_id, "both", 0, max_output_bytes);
        if read.get("phase").and_then(Value::as_str) == Some("completed") {
            return native_completed_result(
                registry,
                workspace_id,
                effective_root,
                command,
                &session_id,
                &read,
                working,
            );
        }
        if started.elapsed() >= deadline {
            return native_timeout_result(
                workspace_id,
                effective_root,
                command,
                &session_id,
                &read,
                working,
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn native_completed_result(
    registry: &ExecRegistry,
    workspace_id: &str,
    effective_root: &Path,
    command: &str,
    session_id: &str,
    read: &Value,
    working: &[Value],
) -> Value {
    let exit_code = read.get("exit_code").cloned().unwrap_or(Value::Null);
    let ok = exit_code.as_i64() == Some(0);
    let output = read.get("text").cloned().unwrap_or_else(|| json!(""));
    let mut result = Map::new();
    result.insert("ok".to_owned(), json!(ok));
    result.insert("backend".to_owned(), json!("native"));
    result.insert("workspace".to_owned(), json!(workspace_id));
    result.insert("command".to_owned(), json!(command));
    result.insert("session_id".to_owned(), json!(session_id));
    result.insert("op_id".to_owned(), json!(session_id));
    result.insert("phase".to_owned(), json!("completed"));
    result.insert("exit_code".to_owned(), exit_code);
    result.insert("output".to_owned(), output);
    result.insert(
        "effective_cwd".to_owned(),
        json!(effective_root.to_string_lossy()),
    );
    result.insert(
        "project_root".to_owned(),
        json!(effective_root.to_string_lossy()),
    );
    for key in [
        "progress",
        "truncated",
        "compacted",
        "counts",
        "bytes_total",
        "signal",
    ] {
        if let Some(value) = read.get(key) {
            result.insert(key.to_owned(), value.clone());
        }
    }
    let observed_exit_code = result.get("exit_code").and_then(Value::as_i64);
    exec_evidence::insert_completed_evidence(&mut result, observed_exit_code);
    project_structured_output(&mut result, registry, session_id);
    add_working_warning(&mut result, working);
    Value::Object(result)
}

fn native_timeout_result(
    workspace_id: &str,
    effective_root: &Path,
    command: &str,
    session_id: &str,
    read: &Value,
    working: &[Value],
) -> Value {
    let partial = read.get("text").cloned().unwrap_or_else(|| json!(""));
    let mut result = Map::new();
    result.insert("ok".to_owned(), json!(false));
    result.insert("code".to_owned(), json!("exec_timeout"));
    result.insert("backend".to_owned(), json!("native"));
    result.insert("workspace".to_owned(), json!(workspace_id));
    result.insert("command".to_owned(), json!(command));
    result.insert("session_id".to_owned(), json!(session_id));
    result.insert("op_id".to_owned(), json!(session_id));
    result.insert("phase".to_owned(), json!("running"));
    result.insert("partial_output".to_owned(), partial);
    result.insert(
        "effective_cwd".to_owned(),
        json!(effective_root.to_string_lossy()),
    );
    result.insert(
        "project_root".to_owned(),
        json!(effective_root.to_string_lossy()),
    );
    if let Some(progress) = read.get("progress") {
        result.insert("progress".to_owned(), progress.clone());
    }
    exec_evidence::insert_timeout_evidence(&mut result);
    add_working_warning(&mut result, working);
    result.insert(
        "hint".to_owned(),
        json!("command is still tracked; call herdr_exec_read with this session_id for final status/output and do not re-send it"),
    );
    Value::Object(result)
}

/// Complete bounded content of one stream, or `None` when completeness cannot
/// be proven (missing session, dropped bytes, read-window truncation, or an
/// already compacted view). `structured_output` is only projected from proven-
/// complete content.
fn complete_stream_text(registry: &ExecRegistry, session_id: &str, stream: &str) -> Option<String> {
    let view = registry.read(
        session_id,
        stream,
        0,
        exec_evidence::STRUCTURED_OUTPUT_MAX_BYTES,
    );
    if view.get("ok").and_then(Value::as_bool) != Some(true)
        || view.get("truncated").and_then(Value::as_bool) == Some(true)
        || view.get("compacted").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let text = view.get("text").and_then(Value::as_str)?;
    let bytes_total = view.get("bytes_total").and_then(Value::as_u64)?;
    (bytes_total == text.len() as u64).then(|| text.to_owned())
}

/// Project a conservative `structured_output` from the stdout/stderr streams
/// (stdout preferred) while leaving the original `output` untouched.
fn project_structured_output(
    result: &mut Map<String, Value>,
    registry: &ExecRegistry,
    session_id: &str,
) {
    let stdout = complete_stream_text(registry, session_id, "stdout").unwrap_or_default();
    let stderr = complete_stream_text(registry, session_id, "stderr").unwrap_or_default();
    exec_evidence::insert_structured_output(result, &stdout, &stderr);
}

/// Utility-pane start failure. The stage is owned by `exec_sessions`, not
/// guessed from the message: a before-send failure proves the command was never
/// delivered, while an at/after-send failure must not claim that.
fn utility_pane_start_failure(
    workspace_id: &str,
    pane_id: &str,
    command: &str,
    error: crate::exec_sessions::PaneStartError,
) -> Value {
    let mut result = Map::new();
    result.insert("ok".to_owned(), json!(false));
    result.insert("code".to_owned(), json!("exec_start_failed"));
    result.insert("message".to_owned(), json!(error.message));
    result.insert("backend".to_owned(), json!("utility_pane"));
    result.insert("workspace".to_owned(), json!(workspace_id));
    result.insert("pane_id".to_owned(), json!(pane_id));
    result.insert("command".to_owned(), json!(command));
    if error.stage.proves_nothing_delivered() {
        // Preparation failed before the launch line was sent: nothing ran.
        result.insert("delivery_state".to_owned(), json!("not_delivered"));
        result.insert(
            "hint".to_owned(),
            json!("The utility-pane command was not delivered; the pane is unchanged."),
        );
        exec_evidence::insert_control_plane_rejection(&mut result);
    } else {
        // `send_text` may already have reached the pane, so this must never
        // claim `execution.started=false`.
        result.insert("delivery_state".to_owned(), json!("unknown"));
        result.insert(
            "hint".to_owned(),
            json!("Command start outcome is uncertain; existing pane/process state determines whether another start is safe."),
        );
        exec_evidence::insert_uncertain_start(&mut result);
    }
    Value::Object(result)
}

fn private_pane_start_failure(
    workspace_id: &str,
    pane_id: &str,
    command: &str,
    error: crate::exec_sessions::PaneStartError,
) -> Value {
    let mut result = Map::new();
    result.insert("ok".to_owned(), json!(false));
    result.insert("code".to_owned(), json!("exec_start_failed"));
    result.insert("message".to_owned(), json!(error.message));
    result.insert("backend".to_owned(), json!("private_pane"));
    result.insert("workspace".to_owned(), json!(workspace_id));
    result.insert("pane_id".to_owned(), json!(pane_id));
    result.insert("command".to_owned(), json!(command));
    if error.stage.proves_nothing_delivered() {
        result.insert("delivery_state".to_owned(), json!("not_delivered"));
        exec_evidence::insert_control_plane_rejection(&mut result);
    } else {
        result.insert("delivery_state".to_owned(), json!("unknown"));
        exec_evidence::insert_uncertain_start(&mut result);
    }
    if let Some(session_id) = error.tracked_session_id {
        result.insert("session_id".to_owned(), json!(session_id));
        result.insert(
            "hint".to_owned(),
            json!("Command start outcome is uncertain; the one-shot pane is still running under the returned session_id, which herdr_exec_read/herdr_exec_kill can inspect or reclaim."),
        );
    }
    if let Some(pane_reclaimed) = error.pane_reclaimed {
        result.insert("pane_reclaimed".to_owned(), json!(pane_reclaimed));
        if !pane_reclaimed {
            result.insert(
                "pane_reclaim_error".to_owned(),
                json!("pane.close failed; the one-shot pane may remain orphaned"),
            );
        }
    }
    Value::Object(result)
}

fn private_pane_control_plane_error(workspace_id: &str, command: &str, message: String) -> Value {
    let mut result = Map::new();
    result.insert("ok".to_owned(), json!(false));
    result.insert("code".to_owned(), json!("private_pane_unavailable"));
    result.insert("message".to_owned(), json!(message));
    result.insert("backend".to_owned(), json!("private_pane"));
    result.insert("workspace".to_owned(), json!(workspace_id));
    result.insert("command".to_owned(), json!(command));
    result.insert("delivery_state".to_owned(), json!("not_delivered"));
    result.insert(
        "safe_retry_mode".to_owned(),
        json!("retry_after_control_plane_recovery"),
    );
    exec_evidence::insert_control_plane_rejection(&mut result);
    Value::Object(result)
}

fn utility_pane_control_plane_error(workspace_id: &str, command: &str, message: String) -> Value {
    let mut result = Map::new();
    result.insert("ok".to_owned(), json!(false));
    result.insert("code".to_owned(), json!("utility_pane_unavailable"));
    result.insert("message".to_owned(), json!(message));
    result.insert("backend".to_owned(), json!("utility_pane"));
    result.insert("workspace".to_owned(), json!(workspace_id));
    result.insert("command".to_owned(), json!(command));
    result.insert("delivery_state".to_owned(), json!("not_delivered"));
    result.insert(
        "safe_retry_mode".to_owned(),
        json!("retry_after_control_plane_recovery"),
    );
    result.insert(
        "hint".to_owned(),
        json!("failed to prepare canonical utility pane before command delivery"),
    );
    exec_evidence::insert_control_plane_rejection(&mut result);
    Value::Object(result)
}

fn utility_pane_contention_result(
    workspace_id: &str,
    pane_id: &str,
    command: &str,
    readiness: &PaneReadiness,
) -> Value {
    let mut result = json!({
        "ok": false,
        "code": "utility_pane_not_ready",
        "backend": "utility_pane",
        "workspace": workspace_id,
        "pane_id": pane_id,
        "command": command,
        "foreground": readiness.foreground,
        "shell_pid": readiness.shell_pid,
        "foreground_process_group_id": readiness.foreground_process_group_id,
        "conflict_key": format!("workspace:{workspace_id}:utility_pane"),
        "retryable": true,
        "retry_after_ms": 500,
        "delivery_state": "not_delivered",
        "safe_retry_mode": "retry_after_resource_release",
        "hint": "The utility pane is occupied by an interactive program (for example less/git/gh) and becomes available when that program releases it.",
    });
    if let Some(object) = result.as_object_mut() {
        exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

#[cfg(unix)]
fn ensure_utility_pane_ready(
    client: &HerdrClient,
    registry: &ExecRegistry,
    workspace_id: &str,
    pane_id: &str,
    command: &str,
    wait_budget: Duration,
) -> Result<(), Value> {
    let info = client
        .call_with_timeout(
            "pane.process_info",
            json!({"pane_id": pane_id}),
            PRE_SEND_TIMEOUT,
        )
        .map_err(|error| utility_pane_control_plane_error(workspace_id, command, error.message))?;
    let readiness = utility_pane_readiness(&info);
    let owner_session_id = registry.running_pane_session_id(pane_id);
    wait_for_owned_utility_pane(
        client,
        registry,
        (workspace_id, pane_id),
        command,
        readiness,
        owner_session_id.as_deref(),
        wait_budget,
    )
}

#[cfg(unix)]
fn wait_for_owned_utility_pane(
    client: &HerdrClient,
    registry: &ExecRegistry,
    target: (&str, &str),
    command: &str,
    mut readiness: PaneReadiness,
    owner_session_id: Option<&str>,
    wait_budget: Duration,
) -> Result<(), Value> {
    let (workspace_id, pane_id) = target;
    let Some(owner_session_id) = owner_session_id else {
        if readiness.ready {
            return Ok(());
        }
        return Err(utility_pane_contention_result(
            workspace_id,
            pane_id,
            command,
            &readiness,
        ));
    };

    let started = Instant::now();
    loop {
        // Pane readiness alone is not enough while this registry still owns a
        // live session. pane.send_text can acknowledge before the shell has
        // visibly handed foreground to the launched command; allowing another
        // send in that window would duplicate delivery into the same pane.
        if registry.running_pane_session_id(pane_id).is_none() && readiness.ready {
            return Ok(());
        }
        let remaining = wait_budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(UTILITY_OWNED_POLL.min(remaining));
        let remaining = wait_budget.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        let info = client
            .call_with_timeout(
                "pane.process_info",
                json!({"pane_id": pane_id}),
                PRE_SEND_TIMEOUT.min(remaining),
            )
            .map_err(|error| {
                utility_pane_control_plane_error(workspace_id, command, error.message)
            })?;
        readiness = utility_pane_readiness(&info);
    }

    let mut result = utility_pane_contention_result(workspace_id, pane_id, command, &readiness);
    if let Some(object) = result.as_object_mut() {
        object.insert("owner".to_owned(), json!("herdr_exec_session"));
        object.insert("owner_session_id".to_owned(), json!(owner_session_id));
        object.insert(
            "waited_ms".to_owned(),
            json!(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        );
        object.insert(
            "hint".to_owned(),
            json!("The canonical utility pane is still occupied by a Herdr-owned exec session after the bounded wait; observe that session before retrying."),
        );
    }
    Err(result)
}

fn resolve_workspace(snapshot: &Value, target: &str) -> Option<WorkspaceRecord> {
    snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|workspace| {
            let id = workspace
                .get("workspace_id")
                .and_then(Value::as_str)
                .or_else(|| workspace.get("id").and_then(Value::as_str))?;
            let label = workspace.get("label").and_then(Value::as_str);
            let protected_member_present = workspace
                .get("protected_member_present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let unresolved_protected_member_present = workspace
                .get("unresolved_protected_member_present")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (id == target || label == Some(target)).then(|| WorkspaceRecord {
                id: id.to_owned(),
                protected_member_present,
                unresolved_protected_member_present,
            })
        })
}

fn project_view(project: &projects::ProjectInfo) -> Value {
    json!({
        "root": project.root.to_string_lossy(),
        "pane_ids": project.pane_ids,
        "dirty": project.dirty,
        "changed_files": project.changed_files,
        "vcs": project.vcs,
        "managed": project.managed,
    })
}

fn detailed_project_views(snapshot: &Value, workspace_id: &str) -> Vec<Value> {
    let topology = projects::derive(snapshot);
    projects::projects_for_workspace(&topology, workspace_id)
        .iter()
        .map(project_view)
        .collect()
}

fn select_project_root(
    requested: Option<&str>,
    roots: &[PathBuf],
) -> Result<Option<PathBuf>, PathBuf> {
    if let Some(requested) = requested {
        let wanted = absolute_path(Path::new(requested));
        if let Some(root) = roots.iter().find(|root| paths_equivalent(root, &wanted)) {
            return Ok(Some(root.clone()));
        }
        return Err(wanted);
    }
    match roots {
        [single] => Ok(Some(single.clone())),
        _ => Ok(None),
    }
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn paths_equivalent(left: &Path, right: &Path) -> bool {
    paths_equivalent_with_protection(
        left,
        right,
        crate::macos_permissions::is_protected_user_path_lexical(left)
            || crate::macos_permissions::is_protected_user_path_lexical(right)
            || crate::macos_permissions::is_protected_user_path(left)
            || crate::macos_permissions::is_protected_user_path(right),
    )
}

fn resolve_equivalence_path(path: &Path) -> Option<PathBuf> {
    match crate::fs_security::resolve_bounded(path) {
        crate::fs_security::ResolvedPath::Verified(real) => Some(real),
        crate::fs_security::ResolvedPath::NotFound => Some(path.to_path_buf()),
        crate::fs_security::ResolvedPath::Denied | crate::fs_security::ResolvedPath::TimedOut => {
            None
        }
    }
}

/// Testable seam: `protected` is the already-decided protection verdict, so the
/// no-canonicalize branch can be exercised on any platform.
fn paths_equivalent_with_protection(left: &Path, right: &Path, protected: bool) -> bool {
    if protected {
        // Both candidates come from the live Herdr snapshot / explicit tool
        // argument. Do not canonicalize protected folders in the rotating
        // runtime merely to compare two project-root identities.
        return left == right;
    }
    let Some(left) = resolve_equivalence_path(left) else {
        return false;
    };
    let Some(right) = resolve_equivalence_path(right) else {
        return false;
    };
    left == right
}

#[cfg(unix)]
fn prepare_utility_pane(
    client: &HerdrClient,
    snapshot: &Value,
    workspace_id: &str,
    cwd: &Path,
) -> Result<(String, bool), PrepareError> {
    let cached = panes_from_snapshot(snapshot, workspace_id);
    let remembered = utility_pane_id(workspace_id);
    if let Some(pane) = choose_utility_pane(&cached, remembered.as_deref()) {
        remember_utility_pane(workspace_id, &pane.id);
        return Ok((pane.id.clone(), false));
    }

    let mut last_taskgroup = None;
    for attempt in 0..3 {
        let panes = match fresh_panes(client, workspace_id) {
            Ok(panes) => panes,
            Err(error) if is_control_plane_taskgroup(&error.message) => {
                last_taskgroup = Some(error.message);
                thread::sleep(Duration::from_millis(100 + attempt * 200));
                continue;
            }
            Err(error) => {
                return Err(PrepareError::Other {
                    code: error.code,
                    message: error.message,
                });
            }
        };
        if let Some(pane) = choose_utility_pane(&panes, remembered.as_deref()) {
            remember_utility_pane(workspace_id, &pane.id);
            return Ok((pane.id.clone(), false));
        }
        forget_utility_pane(workspace_id, remembered.as_deref());
        let seed = panes
            .first()
            .or_else(|| cached.first())
            .map(|pane| pane.id.as_str());
        match split_utility_pane(client, workspace_id, seed, cwd) {
            Ok(pane_id) => {
                remember_utility_pane(workspace_id, &pane_id);
                return Ok((pane_id, true));
            }
            Err(error) if is_control_plane_taskgroup(&error.message) => {
                last_taskgroup = Some(error.message);
                thread::sleep(Duration::from_millis(100 + attempt * 200));
            }
            Err(error) => {
                return Err(PrepareError::Other {
                    code: error.code,
                    message: error.message,
                });
            }
        }
    }
    Err(PrepareError::ControlPlane(last_taskgroup.unwrap_or_else(
        || "utility pane unavailable before send".to_owned(),
    )))
}

fn choose_utility_pane<'a>(
    panes: &'a [PaneRecord],
    remembered: Option<&str>,
) -> Option<&'a PaneRecord> {
    remembered
        .and_then(|pane_id| panes.iter().find(|pane| pane.id == pane_id))
        .or_else(|| {
            panes
                .iter()
                .find(|pane| pane.label.as_deref() == Some(UTILITY_LABEL))
        })
}

fn utility_pane_id(workspace_id: &str) -> Option<String> {
    UTILITY_PANE_IDS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(workspace_id)
        .cloned()
}

fn remember_utility_pane(workspace_id: &str, pane_id: &str) {
    UTILITY_PANE_IDS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(workspace_id.to_owned(), pane_id.to_owned());
}

fn forget_utility_pane(workspace_id: &str, expected: Option<&str>) {
    let mut cache = UTILITY_PANE_IDS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if expected.is_none() || cache.get(workspace_id).map(String::as_str) == expected {
        cache.remove(workspace_id);
    }
}

#[cfg(unix)]
fn split_utility_pane(
    client: &HerdrClient,
    workspace_id: &str,
    seed: Option<&str>,
    cwd: &Path,
) -> Result<String, HerdrError> {
    let mut params = Map::new();
    params.insert("direction".to_owned(), json!("right"));
    params.insert("cwd".to_owned(), json!(cwd.to_string_lossy()));
    params.insert("focus".to_owned(), json!(false));
    if let Some(seed) = seed {
        params.insert("target_pane_id".to_owned(), json!(seed));
    } else {
        params.insert("workspace_id".to_owned(), json!(workspace_id));
    }
    let result = client.call_with_timeout("pane.split", Value::Object(params), SPLIT_TIMEOUT)?;
    let pane_id = extract_pane_id(&result).ok_or_else(|| {
        HerdrError::after_write("pane_split_failed", "pane.split returned no pane id")
    })?;
    let _ = client.call_with_timeout(
        "pane.rename",
        json!({"pane_id": pane_id, "label": UTILITY_LABEL}),
        PRE_SEND_TIMEOUT,
    );
    let _ = client.call_with_timeout(
        "pane.wait_for_output",
        json!({
            "pane_id": pane_id,
            "source": "recent_unwrapped",
            "match": {"type": "regex", "value": "[%#$>❯] ?$"},
            "timeout_ms": 5_000,
        }),
        Duration::from_secs(6),
    );
    thread::sleep(Duration::from_millis(300));
    Ok(pane_id)
}

fn panes_from_snapshot(snapshot: &Value, workspace_id: &str) -> Vec<PaneRecord> {
    snapshot
        .get("panes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|pane| pane.get("workspace_id").and_then(Value::as_str) == Some(workspace_id))
        .filter_map(pane_record)
        .collect()
}

fn fresh_panes(client: &HerdrClient, workspace_id: &str) -> Result<Vec<PaneRecord>, HerdrError> {
    let result = client.call_with_timeout(
        "pane.list",
        json!({"workspace_id": workspace_id}),
        PRE_SEND_TIMEOUT,
    )?;
    let panes = result
        .get("panes")
        .and_then(Value::as_array)
        .or_else(|| result.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(panes.iter().filter_map(pane_record).collect())
}

fn pane_record(value: &Value) -> Option<PaneRecord> {
    Some(PaneRecord {
        id: value
            .get("pane_id")
            .and_then(Value::as_str)
            .or_else(|| value.get("id").and_then(Value::as_str))?
            .to_owned(),
        label: value
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn extract_pane_id(value: &Value) -> Option<String> {
    let pane = value.get("pane").unwrap_or(value);
    pane.get("pane_id")
        .and_then(Value::as_str)
        .or_else(|| pane.get("id").and_then(Value::as_str))
        .map(str::to_owned)
}

fn utility_pane_readiness(raw: &Value) -> PaneReadiness {
    let info = raw.get("process_info").unwrap_or(raw);
    let shell_pid = finite_pid(info.get("shell_pid"));
    let foreground_process_group_id = finite_pid(info.get("foreground_process_group_id"));
    let foreground = info
        .get("foreground_processes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let shell_owns_foreground = shell_pid.is_some()
        && foreground_process_group_id.is_some()
        && shell_pid == foreground_process_group_id;
    let only_shell_foreground = !foreground.is_empty()
        && foreground
            .iter()
            .all(|process| finite_pid(process.get("pid")) == shell_pid);
    PaneReadiness {
        ready: shell_owns_foreground && only_shell_foreground,
        shell_pid,
        foreground_process_group_id,
        foreground,
    }
}

fn finite_pid(value: Option<&Value>) -> Option<u64> {
    value
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .or_else(|| {
            value
                .and_then(Value::as_i64)
                .and_then(|value| u64::try_from(value).ok())
                .filter(|value| *value > 0)
        })
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn cleanup_stale_scripts() -> usize {
    let base = env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let cutoff = SystemTime::now()
        .checked_sub(STALE_SCRIPT_AGE)
        .unwrap_or(UNIX_EPOCH);
    let Ok(entries) = fs::read_dir(base) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("herdr-mcp-exec-") || !name.ends_with(".sh") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified < cutoff && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn is_control_plane_taskgroup(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("exceptiongroup")
        || lower.contains("unhandled errors in a taskgroup")
        || (lower.contains("taskgroup")
            && (lower.contains("unhandled") || lower.contains("sub-exception")))
}

fn add_working_warning(result: &mut Map<String, Value>, working: &[Value]) {
    if !working.is_empty() {
        result.insert("warnings".to_owned(), json!({"working": working}));
    }
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, Value> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(&format!("{key} must be a string")))
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(invalid(&format!("{key} must be a string"))),
    }
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        _ => Err(invalid(&format!("{key} must be a boolean"))),
    }
}

fn optional_u64(args: &Value, key: &str, min: u64, max: u64) -> Result<Option<u64>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value
            .as_u64()
            .filter(|value| *value >= min && *value <= max)
        {
            Some(value) => Ok(Some(value)),
            None => Err(invalid(&format!(
                "{key} must be an integer in {min}..={max}"
            ))),
        },
    }
}

fn invalid(message: &str) -> Value {
    json!({"ok": false, "code": "invalid_params", "message": message})
}

#[cfg(test)]
mod tests {
    /// user gets a bounded control path | Given two project roots under a macOS
    /// privacy-protected folder | When they are compared | Then the comparison is
    /// lexical and never canonicalizes either path.
    #[test]
    fn protected_project_roots_compare_without_canonicalizing() {
        use super::paths_equivalent_with_protection;
        use std::path::Path;
        let left = Path::new("/Users/example/Documents/a");
        let right = Path::new("/Users/example/Documents/b");
        assert!(paths_equivalent_with_protection(left, left, true));
        assert!(!paths_equivalent_with_protection(left, right, true));

        // Unprotected paths still resolve, so an alias and its target compare
        // equal: the bounded branch is a protection override, not a behaviour
        // change for ordinary roots.
        let root = std::env::temp_dir().join(format!(
            "herdr-paths-equivalent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        let target = root.join("target");
        std::fs::create_dir_all(&target).unwrap();
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(paths_equivalent_with_protection(&link, &target, false));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    use super::*;
    #[cfg(unix)]
    use std::io::Write;
    use std::sync::Arc;

    #[test]
    fn project_root_selection_is_fail_closed() {
        #[cfg(unix)]
        let (a, b, c) = ("/tmp/a", "/tmp/b", "/tmp/c");
        #[cfg(windows)]
        let (a, b, c) = (r"C:\tmp\a", r"C:\tmp\b", r"C:\tmp\c");
        let roots = vec![PathBuf::from(a), PathBuf::from(b)];
        assert_eq!(select_project_root(None, &roots).unwrap(), None);
        assert_eq!(
            select_project_root(Some(a), &roots).unwrap(),
            Some(PathBuf::from(a))
        );
        assert_eq!(
            select_project_root(Some(c), &roots).unwrap_err(),
            PathBuf::from(c)
        );
    }

    #[test]
    fn structured_exec_compiles_literal_argv_into_one_local_sequence() {
        let invocation = resolve_exec_invocation(&json!({
            "workspace": "w1",
            "steps": [
                {"program": "printf", "args": ["%s\\n", "a; b", "$(uname)", "it's literal"]},
                {"program": "/usr/bin/git", "args": ["status", "--short"]}
            ]
        }))
        .unwrap();
        assert!(matches!(invocation, ExecInvocation::Steps(ref steps) if steps.len() == 2));
        assert_eq!(
            invocation.rendered(),
            "'printf' '%s\\n' 'a; b' '$(uname)' 'it'\\''s literal' && '/usr/bin/git' 'status' '--short'"
        );
    }

    #[test]
    fn structured_exec_rejects_mixed_modes_and_unknown_step_fields() {
        let mixed = resolve_exec_invocation(&json!({
            "command": "git status",
            "steps": [{"program": "git", "args": ["status"]}]
        }))
        .unwrap_err();
        assert_eq!(mixed["code"], "invalid_params");

        let unknown = resolve_exec_invocation(&json!({
            "steps": [{"program": "git", "shell": true}]
        }))
        .unwrap_err();
        assert_eq!(unknown["code"], "invalid_params");
    }

    #[test]
    fn structured_exec_single_step_prefers_native_program_rendering() {
        let invocation = resolve_exec_invocation(&json!({
            "steps": [{"program": "printf", "args": ["%s", "a b"]}]
        }))
        .unwrap();
        match &invocation {
            ExecInvocation::Steps(steps) => assert_eq!(steps.len(), 1),
            ExecInvocation::Command(_) => panic!("expected structured steps"),
        }
        assert_eq!(invocation.rendered(), "'printf' '%s' 'a b'");
    }

    #[cfg(unix)]
    #[test]
    fn private_pane_session_never_uses_canonical_utility_and_cancel_reclaims_it() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = crate::test_env::short_socket_base().join(format!(
            "herdr-private-exec-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        ));
        fs::create_dir_all(&base).unwrap();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_methods = Arc::clone(&methods);
        let server = thread::spawn(move || {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let request: Value = serde_json::from_str(
                    &BufReader::new(stream.try_clone().unwrap())
                        .lines()
                        .next()
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                let method = request["method"].as_str().unwrap().to_owned();
                server_methods.lock().unwrap().push(method.clone());
                let result = match method.as_str() {
                    "pane.split" => json!({"pane": {"pane_id": "w1:p9"}}),
                    "pane.rename" | "pane.wait_for_output" | "pane.send_text" | "pane.close" => {
                        json!({"ok": true})
                    }
                    other => panic!("unexpected Herdr method: {other}"),
                };
                writeln!(
                    stream,
                    "{}",
                    json!({"id": request["id"].clone(), "result": result}),
                )
                .unwrap();
            }
        });

        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();
        // A cwd of its own: the session-start invalidation resolves `/tmp` to
        // `/private/tmp` on macOS, whose identity prefix covers every parallel
        // test fixture under TMPDIR (Codex 7333351788 blocking 1).
        let cwd = base.join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        let result = start_private_pane_session(
            &client,
            &registry,
            "w1",
            &cwd,
            "sleep 30",
            crate::exec_sessions::MAX_STREAM_BUFFER_PER_STREAM,
        );
        assert_eq!(result["ok"], true);
        assert_eq!(result["backend"], "private_pane");
        assert_eq!(result["pane_id"], "w1:p9");
        assert_eq!(result["created_exec_pane"], true);

        let session_id = result["session_id"].as_str().unwrap();
        assert_eq!(registry.kill(session_id)["ok"], true);
        server.join().unwrap();
        assert_eq!(
            *methods.lock().unwrap(),
            vec![
                "pane.split",
                "pane.rename",
                "pane.wait_for_output",
                "pane.send_text",
                "pane.close",
            ],
        );
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn remembered_utility_pane_survives_label_propagation_delay() {
        let panes = vec![
            PaneRecord {
                id: "w1:p1".to_owned(),
                label: None,
            },
            PaneRecord {
                id: "w1:p2".to_owned(),
                label: None,
            },
        ];
        let selected = choose_utility_pane(&panes, Some("w1:p2")).unwrap();
        assert_eq!(selected.id, "w1:p2");
    }

    #[test]
    fn readiness_requires_shell_to_own_foreground() {
        let ready = utility_pane_readiness(&json!({
            "process_info": {
                "shell_pid": 42,
                "foreground_process_group_id": 42,
                "foreground_processes": [{"pid": 42, "name": "zsh"}]
            }
        }));
        assert!(ready.ready);
        let blocked = utility_pane_readiness(&json!({
            "process_info": {
                "shell_pid": 42,
                "foreground_process_group_id": 77,
                "foreground_processes": [{"pid": 77, "name": "less"}]
            }
        }));
        assert!(!blocked.ready);
    }

    #[cfg(unix)]
    #[test]
    fn owned_utility_wait_uses_half_the_timeout_with_a_floor_and_ceiling() {
        for (timeout_ms, expected_ms) in [
            (1, 2_000),
            (4_000, 2_000),
            (6_000, 3_000),
            (15_000, 7_500),
            (16_000, 8_000),
            (30_000, 8_000),
        ] {
            assert_eq!(
                utility_owned_wait_budget(timeout_ms),
                Duration::from_millis(expected_ms),
                "timeout_ms={timeout_ms}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn second_workspace_completes_while_first_workspace_waits_for_its_owner() {
        use std::io::{BufRead, BufReader, ErrorKind};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::process::Command;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _socket_guard = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();
        let first = "utility-test-w1";
        let second = "utility-test-w2";
        let first_pane = "utility-test-w1:p1";
        let second_pane = "utility-test-w2:p1";
        let snapshot = json!({"panes": [
            {"workspace_id": first, "pane_id": first_pane, "label": UTILITY_LABEL},
            {"workspace_id": second, "pane_id": second_pane, "label": UTILITY_LABEL}
        ]});

        let receive = |method: &str, pane: &str| -> (UnixStream, Value) {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "waiting for {method} on {pane}");
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("accepting {method} on {pane}: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], method);
            assert_eq!(request["params"]["pane_id"], pane);
            (stream, request)
        };
        let reply = |(mut stream, request): (UnixStream, Value), result: Value| {
            writeln!(stream, "{}", json!({"id": request["id"], "result": result})).unwrap();
        };
        let process_info = |foreground_pid: u64| {
            json!({"process_info": {
                "shell_pid": 42,
                "foreground_process_group_id": foreground_pid,
                "foreground_processes": [{"pid": foreground_pid, "name": "sh"}]
            }})
        };
        let execute = |request: &Value| {
            let launch = request["params"]["text"].as_str().unwrap();
            assert!(
                Command::new("/bin/sh")
                    .args(["-c", launch])
                    .status()
                    .unwrap()
                    .success()
            );
        };
        let run = |workspace_id, command| {
            run_unix_durable(
                &client,
                &snapshot,
                &registry,
                (workspace_id, &base),
                command,
                15_000,
                EXEC_OUTPUT_READ_DEFAULT,
                &[],
            )
        };

        thread::scope(|scope| {
            let owner = scope.spawn(|| {
                registry.start_in_existing_pane_with_cap(
                    &base,
                    ":",
                    first_pane,
                    crate::exec_sessions::MAX_STREAM_BUFFER_PER_STREAM,
                )
            });
            let launch_rpc = receive("pane.send_text", first_pane);
            let owner_launch = launch_rpc.1.clone();
            reply(launch_rpc, json!({"ok": true}));
            let owner = owner.join().unwrap().unwrap();

            let waiting = scope.spawn(|| run(first, "printf first"));
            reply(receive("pane.process_info", first_pane), process_info(77));
            // Withhold the response to an owned-wait poll so the first
            // workspace cannot release its submission lock yet.
            let pending_poll = receive("pane.process_info", first_pane);

            let independent = scope.spawn(|| run(second, "printf second"));
            reply(receive("pane.process_info", second_pane), process_info(42));
            let launch = receive("pane.send_text", second_pane);
            execute(&launch.1);
            reply(launch, json!({"ok": true}));
            let result = independent.join().unwrap();
            assert_eq!(result["output"], "second", "{result}");

            execute(&owner_launch);
            let owner = registry.read(owner["session_id"].as_str().unwrap(), "both", 0, 1);
            assert_eq!(owner["phase"], "completed");
            reply(pending_poll, process_info(42));
            let launch = receive("pane.send_text", first_pane);
            execute(&launch.1);
            reply(launch, json!({"ok": true}));
            let result = waiting.join().unwrap();
            assert_eq!(result["output"], "first", "{result}");
        });
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn herdr_owned_busy_utility_pane_waits_for_shell_before_send() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "pane.process_info");
            writeln!(
                stream,
                "{}",
                json!({
                    "id": request["id"].clone(),
                    "result": {
                        "process_info": {
                            "shell_pid": 42,
                            "foreground_process_group_id": 42,
                            "foreground_processes": [{"pid": 42, "name": "zsh"}],
                        }
                    }
                })
            )
            .unwrap();
        });
        let client = HerdrClient::new(&socket);
        let registry = ExecRegistry::new(base.join("state")).unwrap();
        let busy = PaneReadiness {
            ready: false,
            shell_pid: Some(42),
            foreground_process_group_id: Some(77),
            foreground: vec![json!({"pid": 77, "name": "sleep"})],
        };

        let result = wait_for_owned_utility_pane(
            &client,
            &registry,
            ("w1", "w1:p2"),
            "git status",
            busy,
            Some("es_owned"),
            Duration::from_millis(250),
        );
        assert!(result.is_ok(), "owned pane should become ready: {result:?}");
        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn live_owner_blocks_second_send_even_when_shell_still_looks_ready() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_methods = Arc::clone(&methods);
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let request: Value = serde_json::from_str(
                    &BufReader::new(stream.try_clone().unwrap())
                        .lines()
                        .next()
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                let method = request["method"].as_str().unwrap().to_owned();
                server_methods.lock().unwrap().push(method.clone());
                let result = match method.as_str() {
                    "pane.send_text" | "pane.send_keys" => json!({"ok": true}),
                    "pane.process_info" => json!({
                        "process_info": {
                            "shell_pid": 42,
                            "foreground_process_group_id": 42,
                            "foreground_processes": [{"pid": 42, "name": "zsh"}],
                        }
                    }),
                    other => panic!("unexpected Herdr method: {other}"),
                };
                writeln!(
                    stream,
                    "{}",
                    json!({"id": request["id"].clone(), "result": result}),
                )
                .unwrap();
            }
        });

        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();
        // Isolated cwd; see the private-pane test above (Codex 7333351788
        // blocking 1).
        let cwd = base.join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        let started = registry
            .start_in_existing_pane_with_cap(
                &cwd,
                "sleep 30",
                "w1:p2",
                crate::exec_sessions::MAX_STREAM_BUFFER_PER_STREAM,
            )
            .unwrap();
        let owner = started["session_id"].as_str().unwrap().to_owned();
        let shell_ready = PaneReadiness {
            ready: true,
            shell_pid: Some(42),
            foreground_process_group_id: Some(42),
            foreground: vec![json!({"pid": 42, "name": "zsh"})],
        };

        let blocked = wait_for_owned_utility_pane(
            &client,
            &registry,
            ("w1", "w1:p2"),
            "git status",
            shell_ready,
            Some(&owner),
            Duration::from_millis(60),
        )
        .unwrap_err();
        assert_eq!(blocked["code"], "utility_pane_not_ready");
        assert_eq!(blocked["delivery_state"], "not_delivered");
        assert_eq!(blocked["owner_session_id"], owner);
        assert!(blocked["waited_ms"].as_u64().unwrap() >= 60);

        assert_eq!(registry.kill(&owner)["ok"], true);
        server.join().unwrap();
        assert_eq!(
            *methods.lock().unwrap(),
            vec!["pane.send_text", "pane.send_keys"],
        );
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn foreign_busy_utility_pane_never_enters_owned_wait() {
        let base = native_test_dir();
        let registry = ExecRegistry::new(base.join("state")).unwrap();
        let client = HerdrClient::new(Path::new("/definitely/not/a/socket"));
        let busy = PaneReadiness {
            ready: false,
            shell_pid: Some(42),
            foreground_process_group_id: Some(77),
            foreground: vec![json!({"pid": 77, "name": "less"})],
        };
        let started = Instant::now();
        let result = wait_for_owned_utility_pane(
            &client,
            &registry,
            ("w1", "w1:p2"),
            "git status",
            busy,
            None,
            Duration::from_millis(250),
        )
        .unwrap_err();
        assert_eq!(result["code"], "utility_pane_not_ready");
        assert!(result.get("owner_session_id").is_none());
        assert!(started.elapsed() < Duration::from_millis(100));
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn utility_pane_control_plane_failure_never_falls_back_locally() {
        let result = utility_pane_control_plane_error(
            "w1",
            "git status",
            "control plane unavailable".to_owned(),
        );
        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "utility_pane_unavailable");
        assert_eq!(result["backend"], "utility_pane");
        assert_eq!(result["delivery_state"], "not_delivered");
        assert_eq!(
            result["safe_retry_mode"],
            "retry_after_control_plane_recovery"
        );
        assert_eq!(
            result["execution"],
            json!({"started": false, "completed": false, "exit_code": null})
        );
        assert_eq!(result["failure_origin"], "herdr_control_plane");
    }

    /// #332 slice C: a declared read-only protected execution runs in its own
    /// one-shot pane instead of the shared utility pane, and the pane is
    /// reclaimed when the bounded wait expires.
    #[cfg(target_os = "macos")]
    #[test]
    fn read_only_protected_exec_uses_a_reclaimed_one_shot_pane() {
        // Reads the process-global HOME; other tests point HOME at temp
        // dirs under this lock, so the read must be serialized with them.
        let _env_guard = crate::test_env::lock();
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&methods);
        let server = thread::spawn(move || {
            for pane in ["w1:p9"] {
                for _ in 0..5 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(stream.try_clone().unwrap())
                        .read_line(&mut line)
                        .unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let method = request["method"].as_str().unwrap().to_owned();
                    recorded.lock().unwrap().push(method.clone());
                    let result = match method.as_str() {
                        "pane.split" => json!({"pane": {"pane_id": pane}}),
                        "pane.rename"
                        | "pane.wait_for_output"
                        | "pane.send_text"
                        | "pane.close" => json!({"ok": true}),
                        other => panic!("unexpected Herdr method: {other}"),
                    };
                    writeln!(
                        stream,
                        "{}",
                        json!({"id": request["id"].clone(), "result": result})
                    )
                    .unwrap();
                }
            }
        });
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on macOS"));
        let root = home
            .join("Documents")
            .join(format!("herdr-readonly-oneshot-{}", std::process::id()));
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({
                "workspace": "w1",
                "command": "printf 'read-only\n'",
                "intent": "read_only",
                "timeout_ms": 300,
            }),
        );

        assert_ne!(result["code"], "utility_pane_not_ready", "{result}");
        assert_eq!(result["backend"], "private_pane", "{result}");
        assert_eq!(result["created_exec_pane"], true, "{result}");
        assert_eq!(result["one_shot_pane"], true, "{result}");
        assert_eq!(result["code"], "exec_timeout", "{result}");
        assert!(
            result["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("reclaimed")),
            "{result}"
        );
        let observed = methods.lock().unwrap().clone();
        assert_eq!(observed[0], "pane.split", "{observed:?}");
        assert!(
            observed.contains(&"pane.send_text".to_owned()),
            "{observed:?}"
        );
        assert_eq!(
            observed
                .iter()
                .filter(|method| *method == "pane.close")
                .count(),
            1,
            "the one-shot pane must be reclaimed exactly once: {observed:?}"
        );
        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// #967: when `pane.send_text` fails after bytes may have been delivered,
    /// the one-shot pane is not abandoned: the start error stays
    /// `delivery_state: unknown` and carries a `session_id` that
    /// `herdr_exec_read`/`herdr_exec_kill` can inspect and reclaim.
    #[cfg(target_os = "macos")]
    #[test]
    fn one_shot_send_text_failure_registers_a_trackable_pane_session() {
        // Reads the process-global HOME; other tests point HOME at temp
        // dirs under this lock, so the read must be serialized with them.
        let _env_guard = crate::test_env::lock();
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&methods);
        let server = thread::spawn(move || {
            // split, rename, wait_for_output, send_text (error), then one
            // pane.close from the kill that proves the session is tracked.
            let mut closes = 0;
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let method = request["method"].as_str().unwrap().to_owned();
                recorded.lock().unwrap().push(method.clone());
                match method.as_str() {
                    "pane.split" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "result": {"pane": {"pane_id": "w1:p9"}}})
                        )
                        .unwrap();
                    }
                    "pane.send_text" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "error": {"code": "send_failed", "message": "pane socket closed mid-send"}})
                        )
                        .unwrap();
                    }
                    "pane.close" => {
                        closes += 1;
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "result": {"ok": true}})
                        )
                        .unwrap();
                    }
                    "pane.rename" | "pane.wait_for_output" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "result": {"ok": true}})
                        )
                        .unwrap();
                    }
                    other => panic!("unexpected Herdr method: {other}"),
                }
            }
            assert_eq!(closes, 1);
        });
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on macOS"));
        let root = home
            .join("Documents")
            .join(format!("herdr-readonly-sendfail-{}", std::process::id()));
        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();

        let start = start_private_pane_session(
            &client,
            &registry,
            "w1",
            &root,
            "printf 'read-only\\n'",
            crate::exec_sessions::MAX_STREAM_BUFFER_PER_STREAM,
        );

        assert_eq!(start["ok"], false, "{start}");
        assert_eq!(start["code"], "exec_start_failed", "{start}");
        assert_eq!(start["delivery_state"], "unknown", "{start}");
        let session_id = start["session_id"]
            .as_str()
            .expect("an after-send failure must return a trackable session_id")
            .to_owned();
        // The uncertain-delivery pane is addressable: reads see the session
        // rather than session_not_found, and kill reclaims the owned pane.
        let read = registry.read(&session_id, "both", 0, 65_536);
        assert_eq!(read["ok"], true, "{read}");
        assert_eq!(read["phase"], "running", "{read}");
        let killed = registry.kill(&session_id);
        assert_eq!(killed["ok"], true, "{killed}");
        assert_eq!(killed["pane_reclaimed"], true, "{killed}");
        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// #967: when the timeout kill's own `pane.close` fails and the direct
    /// fallback close also fails, the timeout result reports
    /// `pane_reclaimed: false` instead of claiming the pane was reclaimed.
    #[cfg(target_os = "macos")]
    #[test]
    fn one_shot_timeout_reports_unreclaimed_pane_when_close_fails() {
        // Reads the process-global HOME; other tests point HOME at temp
        // dirs under this lock, so the read must be serialized with them.
        let _env_guard = crate::test_env::lock();
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            // split, rename, wait_for_output, send_text, then two pane.close
            // failures (the kill's own close and the direct fallback).
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let method = request["method"].as_str().unwrap().to_owned();
                match method.as_str() {
                    "pane.split" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "result": {"pane": {"pane_id": "w1:p9"}}})
                        )
                        .unwrap();
                    }
                    "pane.close" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "error": {"code": "close_failed", "message": "pane already gone"}})
                        )
                        .unwrap();
                    }
                    "pane.rename" | "pane.wait_for_output" | "pane.send_text" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "result": {"ok": true}})
                        )
                        .unwrap();
                    }
                    other => panic!("unexpected Herdr method: {other}"),
                }
            }
        });
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on macOS"));
        let root = home
            .join("Documents")
            .join(format!("herdr-readonly-closefail-{}", std::process::id()));
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({
                "workspace": "w1",
                "command": "printf 'read-only\\n'",
                "intent": "read_only",
                "timeout_ms": 300,
            }),
        );

        assert_eq!(result["code"], "exec_timeout", "{result}");
        assert_eq!(result["one_shot_pane"], true, "{result}");
        assert_eq!(result["pane_reclaimed"], false, "{result}");
        assert!(result["pane_reclaim_error"].is_string(), "{result}");
        assert!(
            result["hint"]
                .as_str()
                .is_some_and(|hint| hint.contains("could not be reclaimed")),
            "{result}"
        );
        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// #967: a `pane.split` response without a pane id leaves the new pane
    /// unaddressable; the result must say it could not be reclaimed instead of
    /// pretending the start failed cleanly.
    #[cfg(target_os = "macos")]
    #[test]
    fn one_shot_split_without_pane_id_reports_unreclaimed_pane() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "pane.split");
            writeln!(
                stream,
                "{}",
                json!({"id": request["id"].clone(), "result": {"ok": true}})
            )
            .unwrap();
        });
        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();

        let result = start_private_pane_session(
            &client,
            &registry,
            "w1",
            &base,
            "printf 'read-only\\n'",
            crate::exec_sessions::MAX_STREAM_BUFFER_PER_STREAM,
        );

        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["code"], "private_pane_unavailable", "{result}");
        assert_eq!(result["created_exec_pane"], true, "{result}");
        assert_eq!(result["pane_reclaimed"], false, "{result}");
        assert!(
            result["message"]
                .as_str()
                .is_some_and(|message| message.contains("unaddressable")),
            "{result}"
        );
        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// #967: a failed `pane.rename` stays observable on the result; it must not
    /// fail the start, but it must not be invisible either.
    #[cfg(target_os = "macos")]
    #[test]
    fn one_shot_pane_rename_failure_is_observable_on_timeout() {
        // Reads the process-global HOME; other tests point HOME at temp
        // dirs under this lock, so the read must be serialized with them.
        let _env_guard = crate::test_env::lock();
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            // split, rename (error), wait_for_output, send_text, pane.close.
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let method = request["method"].as_str().unwrap().to_owned();
                match method.as_str() {
                    "pane.split" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "result": {"pane": {"pane_id": "w1:p9"}}})
                        )
                        .unwrap();
                    }
                    "pane.rename" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "error": {"code": "rename_failed", "message": "rename rejected"}})
                        )
                        .unwrap();
                    }
                    "pane.wait_for_output" | "pane.send_text" | "pane.close" => {
                        writeln!(
                            stream,
                            "{}",
                            json!({"id": request["id"].clone(), "result": {"ok": true}})
                        )
                        .unwrap();
                    }
                    other => panic!("unexpected Herdr method: {other}"),
                }
            }
        });
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on macOS"));
        let root = home
            .join("Documents")
            .join(format!("herdr-readonly-rename-{}", std::process::id()));
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({
                "workspace": "w1",
                "command": "printf 'read-only\\n'",
                "intent": "read_only",
                "timeout_ms": 300,
            }),
        );

        assert_eq!(result["code"], "exec_timeout", "{result}");
        assert_eq!(result["pane_renamed"], false, "{result}");
        assert_eq!(result["pane_reclaimed"], true, "{result}");
        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// #332 slice C acceptance: two parallel read-only executions each get their
    /// own pane, so neither returns `utility_pane_not_ready`.
    #[cfg(target_os = "macos")]
    #[test]
    fn parallel_read_only_protected_execs_do_not_contend_for_the_utility_pane() {
        // Reads the process-global HOME; other tests point HOME at temp
        // dirs under this lock, so the read must be serialized with them.
        let _env_guard = crate::test_env::lock();
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let methods = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&methods);
        let server = thread::spawn(move || {
            let mut splits = 0;
            let mut served = 0;
            while served < 10 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let method = request["method"].as_str().unwrap().to_owned();
                recorded.lock().unwrap().push(method.clone());
                let result = match method.as_str() {
                    "pane.split" => {
                        splits += 1;
                        json!({"pane": {"pane_id": format!("w1:p{}", 8 + splits)}})
                    }
                    "pane.rename" | "pane.wait_for_output" | "pane.send_text" | "pane.close" => {
                        json!({"ok": true})
                    }
                    other => panic!("unexpected Herdr method: {other}"),
                };
                served += 1;
                writeln!(
                    stream,
                    "{}",
                    json!({"id": request["id"].clone(), "result": result})
                )
                .unwrap();
            }
        });
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on macOS"));
        let root = home
            .join("Documents")
            .join(format!("herdr-readonly-parallel-{}", std::process::id()));
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(&socket);
        let registry =
            ExecRegistry::new_with_client(base.join("state"), Some(client.clone())).unwrap();

        let mut panes = Vec::new();
        for _ in 0..2 {
            let result = run_durable(
                &client,
                &snapshot,
                &registry,
                &test_store(),
                &json!({
                    "workspace": "w1",
                    "command": "printf 'read-only\n'",
                    "intent": "read_only",
                    "timeout_ms": 300,
                }),
            );
            assert_ne!(result["code"], "utility_pane_not_ready", "{result}");
            assert_eq!(result["backend"], "private_pane", "{result}");
            assert_eq!(result["one_shot_pane"], true, "{result}");
            panes.push(result["pane_id"].as_str().unwrap().to_owned());
        }
        assert_ne!(panes[0], panes[1], "each read-only execution owns its pane");
        server.join().unwrap();
        let observed = methods.lock().unwrap().clone();
        assert_eq!(
            observed
                .iter()
                .filter(|method| *method == "pane.split")
                .count(),
            2,
            "{observed:?}"
        );
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn run_durable_protected_documents_root_uses_utility_path_on_control_plane_failure() {
        // Reads the process-global HOME; other tests point HOME at temp
        // dirs under this lock, so the read must be serialized with them.
        let _env_guard = crate::test_env::lock();
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                writeln!(
                    stream,
                    "{}",
                    json!({
                        "id": request["id"].clone(),
                        "error": {
                            "code": "snapshot_error",
                            "message": "unhandled errors in a TaskGroup (1 sub-exception)"
                        }
                    })
                )
                .unwrap();
            }
        });
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on macOS"));
        let root = home.join("Documents").join(format!(
            "herdr-protected-routing-test-{}",
            std::process::id()
        ));
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(&socket);
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({"workspace": "w1", "command": "printf 'must-not-run-natively\\n'"}),
        );

        assert_eq!(result["ok"], false, "unexpected result: {result}");
        assert_eq!(result["code"], "utility_pane_unavailable");
        assert_eq!(result["backend"], "utility_pane");
        assert_eq!(result["delivery_state"], "not_delivered");
        assert_eq!(result["execution"]["started"], false);
        assert_eq!(result["failure_origin"], "herdr_control_plane");
        assert!(registry.list_views().is_empty());

        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn utility_pane_contention_is_explicitly_retryable_before_delivery() {
        let readiness = PaneReadiness {
            ready: false,
            shell_pid: Some(42),
            foreground_process_group_id: Some(77),
            foreground: vec![json!({"pid": 77, "name": "less"})],
        };
        let result = utility_pane_contention_result("w1", "w1:p2", "git status", &readiness);
        assert_eq!(result["code"], "utility_pane_not_ready");
        assert_eq!(result["conflict_key"], "workspace:w1:utility_pane");
        assert_eq!(result["retryable"], true);
        assert_eq!(result["retry_after_ms"], 500);
        assert_eq!(result["delivery_state"], "not_delivered");
        assert_eq!(result["safe_retry_mode"], "retry_after_resource_release");
        // Machine-decidable pre-start semantics: nothing ran, and the failure
        // belongs to the Herdr control plane rather than to a child process.
        assert_eq!(
            result["execution"],
            json!({"started": false, "completed": false, "exit_code": null})
        );
        assert_eq!(result["failure_origin"], "herdr_control_plane");
        assert!(result.get("structured_output").is_none());
    }

    #[test]
    fn utility_pane_start_failure_stage_owns_the_delivery_claim() {
        use crate::exec_sessions::PaneStartError;

        // Before-send preparation failure: the command never reached the pane.
        let before = utility_pane_start_failure(
            "w1",
            "w1:p2",
            "lark-cli --json",
            PaneStartError::before_send("Herdr pane backend is unavailable"),
        );
        assert_eq!(before["code"], "exec_start_failed");
        assert_eq!(before["delivery_state"], "not_delivered");
        assert_eq!(
            before["execution"],
            json!({"started": false, "completed": false, "exit_code": null})
        );
        assert_eq!(before["failure_origin"], "herdr_control_plane");

        // At/after-send failure: delivery cannot be ruled out.
        let after = utility_pane_start_failure(
            "w1",
            "w1:p2",
            "lark-cli --json",
            PaneStartError::after_send("cannot start utility pane command: send failed"),
        );
        assert_eq!(after["code"], "exec_start_failed");
        assert_eq!(after["delivery_state"], "unknown");
        assert_eq!(after["execution"]["started"], Value::Null);
        assert_ne!(after["execution"]["started"], json!(false));
        assert_eq!(after["failure_origin"], "unknown");
    }

    #[test]
    fn pane_start_stage_is_owned_by_the_exec_backend_not_guessed_from_text() {
        use crate::exec_sessions::{PaneStartError, PaneStartStage};

        assert!(
            PaneStartError::before_send("cannot write pane script")
                .stage
                .proves_nothing_delivered()
        );
        assert!(
            !PaneStartError::after_send("cannot write pane script")
                .stage
                .proves_nothing_delivered()
        );
        assert_eq!(
            PaneStartStage::BeforeSend,
            PaneStartError::before_send("x").stage
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn run_durable_protected_root_reports_pre_start_evidence_on_prepare_failure() {
        // Reads the process-global HOME; other tests point HOME at temp
        // dirs under this lock, so the read must be serialized with them.
        let _env_guard = crate::test_env::lock();
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let base = native_test_dir();
        let socket = base.join("herdr.sock");
        let _sock_guard_socket = crate::test_env::TempUnixSocketGuard::file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            for _ in 0..1 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(stream.try_clone().unwrap())
                    .read_line(&mut line)
                    .unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                writeln!(
                    stream,
                    "{}",
                    json!({
                        "id": request["id"].clone(),
                        "error": {
                            "code": "pane_list_failed",
                            "message": "cannot list panes in this workspace"
                        }
                    })
                )
                .unwrap();
            }
        });
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set on macOS"));
        let root = home.join("Documents").join(format!(
            "herdr-protected-prepare-failure-test-{}",
            std::process::id()
        ));
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(&socket);
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({"workspace": "w1", "command": "printf 'must-not-run-natively\n'"}),
        );

        assert_eq!(result["ok"], false, "unexpected result: {result}");
        assert_eq!(result["code"], "pane_list_failed");
        assert_eq!(result["backend"], "utility_pane");
        assert_eq!(result["delivery_state"], "not_delivered");
        assert_eq!(
            result["execution"],
            json!({"started": false, "completed": false, "exit_code": null})
        );
        assert_eq!(result["failure_origin"], "herdr_control_plane");
        assert!(registry.list_views().is_empty());

        server.join().unwrap();
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn taskgroup_detection_is_narrow() {
        assert!(is_control_plane_taskgroup(
            "unhandled errors in a TaskGroup (1 sub-exception)"
        ));
        assert!(is_control_plane_taskgroup("ExceptionGroup: boom"));
        assert!(!is_control_plane_taskgroup("ordinary command timeout"));
    }

    #[test]
    fn workspace_resolution_accepts_id_or_label() {
        let snapshot = json!({"workspaces": [{"workspace_id": "w1", "label": "demo"}]});
        assert_eq!(resolve_workspace(&snapshot, "w1").unwrap().id, "w1");
        assert_eq!(resolve_workspace(&snapshot, "demo").unwrap().id, "w1");
        assert!(resolve_workspace(&snapshot, "missing").is_none());
    }

    fn native_test_dir() -> PathBuf {
        static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        // macOS `sockaddr_un.sun_path` holds 104 bytes including the NUL, and
        // the default `/var/folders/.../T` prefix already spends 49 of them, so
        // the directory name stays short and hex-encoded. The previous
        // `herdr-native-exec-<pid>-<millis>-<seq>` spelling pushed
        // `missing-herdr.sock` past `SUN_LEN` and turned socket-error assertions
        // into bind failures.
        let base = env::temp_dir().join(format!(
            "hne-{:x}-{:x}-{sequence:x}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                & 0xff_ffff,
        ));
        fs::create_dir_all(&base).unwrap();
        // Fail here instead of deep inside `bind`, where a too-long sun_path is
        // reported as an unrelated socket error.
        for sock in ["herdr.sock", "missing-herdr.sock"] {
            let path = base.join(sock);
            assert!(
                path.as_os_str().len() <= 92,
                "{path:?} does not fit macOS SUN_LEN (104) with a NUL terminator"
            );
        }
        base
    }

    /// In-memory durable store for exec durability tests.
    fn test_store() -> Arc<Mutex<StateStore>> {
        Arc::new(Mutex::new(StateStore::open(":memory:").unwrap()))
    }

    fn native_test_snapshot(root: &Path) -> Value {
        json!({
            "workspaces": [{
                "workspace_id": "w1",
                "worktree": {"checkout_path": root.to_string_lossy()},
            }],
            "panes": [{
                "pane_id": "w1:p1",
                "workspace_id": "w1",
                "cwd": root.to_string_lossy(),
            }],
        })
    }

    #[test]
    fn project_root_mismatch_reports_pre_start_control_plane_evidence() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();
        let outside = base.join("outside");

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({
                "workspace": "w1",
                "project_root": outside.to_string_lossy(),
                "steps": [{"program": "printf", "args": ["must-not-run"]}],
            }),
        );

        assert_eq!(result["ok"], false);
        assert_eq!(result["reason"], "project_root_not_in_workspace");
        assert_eq!(result["delivery_state"], "not_delivered");
        assert_eq!(result["execution"]["started"], false);
        assert_eq!(result["execution"]["completed"], false);
        assert!(result["execution"]["exit_code"].is_null());
        assert_eq!(result["failure_origin"], "herdr_control_plane");
        assert!(registry.list_views().is_empty());

        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn native_default_succeeds_without_a_pane_socket() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let snapshot = native_test_snapshot(&root);
        // Point the client at a socket that does not exist: the default native
        // path must not need the Herdr control plane at all.
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({"workspace": "w1", "command": "printf 'native-default-ok\\n'"}),
        );

        assert_eq!(result["ok"], true, "unexpected result: {result}");
        assert_eq!(result["backend"], "native");
        assert_eq!(result["phase"], "completed");
        assert_eq!(result["exit_code"], 0);
        assert!(result["session_id"].as_str().is_some());
        assert_eq!(result["op_id"], result["session_id"]);
        assert!(result.get("pane_id").is_none());
        assert!(result.get("created_utility_pane").is_none());
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("native-default-ok")
        );
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn native_default_timeout_keeps_the_same_session_and_never_restarts() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({"workspace": "w1", "command": "sleep 30", "timeout_ms": 250}),
        );

        assert_eq!(result["ok"], false);
        assert_eq!(result["code"], "exec_timeout");
        assert_eq!(result["backend"], "native");
        assert_eq!(result["phase"], "running");
        let session_id = result["session_id"]
            .as_str()
            .expect("timeout keeps session_id");
        assert!(result["hint"].as_str().unwrap().contains("do not re-send"));

        // The timed-out command is still the single tracked session; the
        // client can resume it instead of starting a second execution.
        let views = registry.list_views();
        assert_eq!(views.len(), 1, "unexpected sessions: {views:?}");
        assert_eq!(views[0]["session_id"], session_id);
        let read = registry.read(session_id, "both", 0, 65_536);
        assert_eq!(read["ok"], true);
        assert_eq!(read["phase"], "running");
        assert_eq!(registry.kill(session_id)["killed"], true);
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// Regression for the real 1.0 failure: a child CLI exits 2 while printing
    /// exactly one JSON object. The result must prove the child process ran and
    /// ended, attribute the failure to it instead of to the Herdr control
    /// plane, and project the payload without dropping the raw output.
    #[cfg(unix)]
    #[test]
    fn native_child_cli_json_error_exit_two_is_child_process_evidence() {
        use std::os::unix::fs::PermissionsExt;

        const PAYLOAD: &str = r#"{"ok":false,"error":{"type":"validation","subtype":"invalid_argument","message":"flag needs an argument: --json"}}"#;

        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let cli = base.join("fake-lark-cli.sh");
        fs::write(
            &cli,
            format!("#!/bin/sh\nprintf '%s\\n' '{PAYLOAD}'\nexit 2\n"),
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();

        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({
                "workspace": "w1",
                "steps": [{"program": cli.to_string_lossy(), "args": ["--json"]}]
            }),
        );

        assert_eq!(result["ok"], false, "unexpected result: {result}");
        assert_eq!(result["backend"], "native");
        assert_eq!(result["phase"], "completed");
        assert_eq!(result["exit_code"], 2);
        assert_eq!(
            result["execution"],
            json!({"started": true, "completed": true, "exit_code": 2})
        );
        assert_eq!(result["failure_origin"], "child_process");
        // No pre-delivery claim may leak into an executed child result.
        assert!(result.get("delivery_state").is_none());
        // The original output is preserved verbatim…
        let output = result["output"].as_str().expect("raw output kept");
        assert!(
            output.contains("flag needs an argument: --json"),
            "{output}"
        );
        // …and the payload is also projected conservatively.
        assert_eq!(
            result["structured_output"],
            serde_json::from_str::<serde_json::Value>(PAYLOAD).unwrap()
        );
        assert_eq!(result["structured_output"]["ok"], false);
        assert_eq!(
            result["structured_output"]["error"]["subtype"],
            "invalid_argument"
        );
        assert_eq!(result["structured_output_stream"], "stdout");

        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn native_successful_json_object_is_projected_without_failure_origin() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({"workspace": "w1", "command": "printf '{\"task\":\"ok\"}'"}),
        );

        assert_eq!(result["ok"], true, "unexpected result: {result}");
        assert_eq!(
            result["execution"],
            json!({"started": true, "completed": true, "exit_code": 0})
        );
        assert!(result.get("failure_origin").is_none());
        assert_eq!(result["structured_output"], json!({"task": "ok"}));

        // Non-object stdout stays unprojected.
        let array = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({"workspace": "w1", "command": "printf '[1,2,3]'"}),
        );
        assert_eq!(array["ok"], true, "unexpected result: {array}");
        assert!(array.get("structured_output").is_none());

        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn native_timeout_is_not_reported_as_a_child_failure() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({"workspace": "w1", "command": "sleep 30", "timeout_ms": 250}),
        );

        assert_eq!(result["code"], "exec_timeout");
        assert_eq!(
            result["execution"],
            json!({"started": true, "completed": false, "exit_code": null})
        );
        assert_eq!(result["failure_origin"], "timeout");
        assert_ne!(result["failure_origin"], "child_process");
        assert_ne!(result["failure_origin"], "herdr_control_plane");
        assert!(result.get("structured_output").is_none());

        let session_id = result["session_id"].as_str().unwrap();
        assert_eq!(registry.kill(session_id)["killed"], true);
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn native_structured_steps_stop_on_first_non_zero_exit() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({
                "workspace": "w1",
                "steps": [
                    {"program": "printf", "args": ["first-ok"]},
                    {"program": "/bin/sh", "args": ["-c", "exit 7"]},
                    {"program": "printf", "args": ["never-runs"]}
                ]
            }),
        );

        assert_eq!(result["ok"], false, "unexpected result: {result}");
        assert_eq!(result["backend"], "native");
        assert_eq!(result["exit_code"], 7);
        let output = result["output"].as_str().unwrap();
        assert!(
            output.contains("first-ok"),
            "missing first step output: {output}"
        );
        assert!(
            !output.contains("never-runs"),
            "steps must stop on first failure: {output}"
        );
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// A keyed `non_idempotent_write` must deliver the side effect exactly once
    /// and replay the recorded synchronous result — same session_id, same
    /// output — without a second delivery.
    #[cfg(unix)]
    #[test]
    fn keyed_write_executes_once_and_replays_the_recorded_result() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let marker = root.join("side-effect.txt");
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();
        let store = test_store();
        let command = format!("printf x >> {}", marker.to_string_lossy());
        let args = json!({
            "workspace": "w1",
            "command": command,
            "intent": "non_idempotent_write",
            "idempotency_key": "side-effect-once",
        });

        let first = run_durable(&client, &snapshot, &registry, &store, &args);
        assert_eq!(first["ok"], true, "unexpected result: {first}");
        assert_eq!(first["phase"], "completed");
        assert_eq!(first["intent"], "non_idempotent_write");
        assert_eq!(first["idempotency_persisted"], true);
        assert_eq!(first["idempotent_replay"], false);
        assert_eq!(first["safe_retry_mode"], "none");
        let first_session = first["session_id"].clone();
        assert_eq!(fs::read_to_string(&marker).unwrap(), "x");

        let replay = run_durable(&client, &snapshot, &registry, &store, &args);
        assert_eq!(replay["ok"], true, "unexpected replay: {replay}");
        assert_eq!(replay["idempotent_replay"], true);
        assert_eq!(replay["idempotency_persisted"], true);
        assert_eq!(replay["intent"], "non_idempotent_write");
        assert_eq!(replay["session_id"], first_session);
        assert_eq!(replay["output"], first["output"]);
        // The replay preserves the original synchronous result identity; it is
        // never rewritten with the durable ledger's own op_id.
        assert_eq!(replay["op_id"], first["op_id"]);
        // The single side effect proves no second delivery happened.
        assert_eq!(fs::read_to_string(&marker).unwrap(), "x");

        // A completed key must replay identically even when an agent in the
        // same project became busy after the original execution. The replay
        // delivers no command, so it must never be turned into a live
        // agent_working rejection.
        let mut busy_snapshot = snapshot.clone();
        busy_snapshot["agents"] = json!([{
            "agent": "pi",
            "pane_id": "w1:p1",
            "workspace_id": "w1",
            "cwd": root.to_string_lossy(),
            "agent_status": "working",
        }]);
        let busy_replay = run_durable(&client, &busy_snapshot, &registry, &store, &args);
        assert_eq!(
            busy_replay["ok"], true,
            "unexpected busy replay: {busy_replay}"
        );
        assert_eq!(busy_replay["idempotent_replay"], true);
        assert_eq!(busy_replay["idempotency_persisted"], true);
        assert_eq!(busy_replay["session_id"], first_session);
        assert_eq!(busy_replay["op_id"], first["op_id"]);
        assert_eq!(busy_replay["output"], first["output"]);
        assert_eq!(fs::read_to_string(&marker).unwrap(), "x");

        // A brand-new keyed request is still gated by the busy mutation check
        // before any delivery. The rejected reservation is released, so the
        // same key succeeds exactly once after the agent settles instead of
        // staying blocked as an in-flight key.
        let gate_marker = root.join("gate-effect.txt");
        let gate_args = json!({
            "workspace": "w1",
            "command": format!("printf g >> {}", gate_marker.to_string_lossy()),
            "intent": "non_idempotent_write",
            "idempotency_key": "gate-key",
        });
        let busy_new = run_durable(&client, &busy_snapshot, &registry, &store, &gate_args);
        assert_eq!(busy_new["ok"], false, "unexpected busy gate: {busy_new}");
        assert_eq!(busy_new["reason"], "agent_working");
        assert_eq!(busy_new["busy_kind"], "writers");
        assert_eq!(busy_new["delivery_state"], "not_delivered");
        assert!(!gate_marker.exists());
        let after_settle = run_durable(&client, &snapshot, &registry, &store, &gate_args);
        assert_eq!(
            after_settle["ok"], true,
            "unexpected settled run: {after_settle}"
        );
        assert_eq!(after_settle["idempotent_replay"], false);
        assert_eq!(fs::read_to_string(&gate_marker).unwrap(), "g");
        let settled_replay = run_durable(&client, &snapshot, &registry, &store, &gate_args);
        assert_eq!(settled_replay["idempotent_replay"], true);
        assert_eq!(fs::read_to_string(&gate_marker).unwrap(), "g");

        // Legacy calls are untouched: the same command without intent/key runs
        // again and reports no durability metadata at all.
        let legacy = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({"workspace": "w1", "command": command}),
        );
        assert_eq!(legacy["ok"], true, "unexpected legacy: {legacy}");
        assert!(legacy.get("intent").is_none());
        assert!(legacy.get("idempotent_replay").is_none());
        assert!(legacy.get("idempotency_persisted").is_none());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "xx");

        // An explicit read_only without a key stays accepted, reserves nothing,
        // and reports bounded intent metadata without claiming a replay.
        let read_only = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({"workspace": "w1", "command": "printf ro", "intent": "read_only"}),
        );
        assert_eq!(read_only["ok"], true, "unexpected read_only: {read_only}");
        assert_eq!(read_only["intent"], "read_only");
        assert_eq!(read_only["idempotency_persisted"], false);
        assert_eq!(read_only["idempotent_replay"], false);

        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// Reusing a settled key for a different request must fail closed with no
    /// execution, so a conflict can never replay or overwrite another request.
    #[cfg(unix)]
    #[test]
    fn keyed_request_reuse_with_a_different_command_conflicts_without_executing() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let marker = root.join("conflict-effect.txt");
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();
        let store = test_store();

        let first = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({
                "workspace": "w1",
                "steps": [{"program": "printf", "args": ["first"]}],
                "intent": "idempotent_write",
                "idempotency_key": "bound-key",
            }),
        );
        assert_eq!(first["ok"], true, "unexpected first result: {first}");
        assert_eq!(first["idempotent_replay"], false);

        // Same key, different execution mode that renders identically: the
        // structured argv and the freeform command both print "first", but the
        // fingerprint binds the mode, so this is a conflict.
        let conflicting_step = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({
                "workspace": "w1",
                "command": "printf first",
                "intent": "idempotent_write",
                "idempotency_key": "bound-key",
            }),
        );
        assert_eq!(conflicting_step["ok"], false);
        assert_eq!(conflicting_step["code"], "idempotency_key_conflict");
        assert_eq!(conflicting_step["delivery_state"], "not_delivered");
        assert_eq!(conflicting_step["execution"]["started"], false);
        assert!(!marker.exists());

        // Same key, genuinely different command: also refused, and nothing runs.
        let conflicting = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({
                "workspace": "w1",
                "command": format!("printf y > {}", marker.to_string_lossy()),
                "intent": "idempotent_write",
                "idempotency_key": "bound-key",
            }),
        );
        assert_eq!(conflicting["ok"], false);
        assert_eq!(conflicting["code"], "idempotency_key_conflict");
        assert_eq!(conflicting["delivery_state"], "not_delivered");
        assert_eq!(conflicting["execution"]["started"], false);
        assert!(!marker.exists());

        // A key without an intent, and a write intent without a key, are
        // rejected before execution as invalid parameters.
        let keyless_intent = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({"workspace": "w1", "command": "printf no", "idempotency_key": "k"}),
        );
        assert_eq!(keyless_intent["code"], "invalid_params");
        let intentless_key = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({"workspace": "w1", "command": "printf no", "intent": "idempotent_write"}),
        );
        assert_eq!(intentless_key["code"], "invalid_params");
        assert!(!marker.exists());

        // A reservation whose outcome is not yet settled must fail closed. The
        // pending row is the delivery guard: the same key must not run again,
        // and the command's side effect must never be produced.
        let pending_command = format!("printf pending > {}", marker.to_string_lossy());
        let pending_fingerprint = exec_request_fingerprint(
            "w1",
            &root,
            &ExecInvocation::Command(pending_command.clone()),
            Some(ExecIntent::NonIdempotentWrite),
            false,
            DEFAULT_TIMEOUT_MS,
            EXEC_OUTPUT_READ_DEFAULT,
        );
        store
            .lock()
            .unwrap()
            .reserve_operation(
                EXEC_OPERATION_KIND,
                &exec_key_hash("pending-key"),
                &pending_fingerprint,
                "op:exec:pending",
                1,
                None,
            )
            .unwrap();
        let in_flight = run_durable(
            &client,
            &snapshot,
            &registry,
            &store,
            &json!({
                "workspace": "w1",
                "command": pending_command,
                "intent": "non_idempotent_write",
                "idempotency_key": "pending-key",
            }),
        );
        assert_eq!(in_flight["ok"], false, "unexpected in-flight: {in_flight}");
        assert_eq!(in_flight["code"], "idempotency_in_flight");
        assert_eq!(in_flight["delivery_state"], "unknown");
        assert!(in_flight["execution"]["started"].is_null());
        assert_eq!(
            in_flight["failure_origin"],
            exec_evidence::FAILURE_ORIGIN_UNKNOWN
        );
        assert!(
            !marker.exists(),
            "a pending reservation must never deliver the command"
        );

        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    /// user dispatcher | Given a managed git workspace re-inspected while a
    /// gated write is already running | When run_durable completes inside the
    /// 250ms TTL | Then projects::derive probes fresh dirty evidence end to
    /// end — proving the completion-phase invalidation, not the startup one.
    #[cfg(unix)]
    #[test]
    fn run_durable_write_invalidates_cached_git_status_for_next_derive() {
        // Cache-hit assertions: serialize against tests that clear the whole
        // git-status cache (they hold the same guard).
        let _cache_guard = crate::test_env::lock();
        use std::process::Command;

        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "user.name=t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "init"
                ])
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
        let snapshot = native_test_snapshot(&root);
        let registry = Arc::new(ExecRegistry::new(base.join("state")).unwrap());

        // Deterministic interleave for the teardown drain: the monitor thread
        // holds `closed=true` while `persist_closed_evidence` is delayed, so
        // the cleanup below must wait for real evidence commit, not just for
        // `running=false` (P1/pi 7007661604, Codex/droid 7007226865/7007762562).
        // The delay is scoped to this registry, so a panic never leaks it to
        // concurrent tests in the same process.
        registry.set_persist_delay_for_test(Duration::from_millis(200));

        // Interference session on a different cwd: its startup invalidation
        // must NOT satisfy the wait for our session's signal — proving the
        // per-session binding under the default parallel interleave (Codex
        // 7010185316, droid 7007762562 #3).
        let other_root = base.join("other-project");
        fs::create_dir_all(&other_root).unwrap();
        let interference = registry.start(&other_root, "true").unwrap();
        let interference_id = interference["session_id"].as_str().unwrap().to_owned();
        assert!(
            crate::exec_sessions::startup_invalidation_done_for_test(&interference_id),
            "interference session must record its own startup invalidation"
        );

        // File barrier: the child creates `ready` then spin-waits for `gate`
        // before writing. The test re-warms the clean cache only after the
        // child has started — past run_durable's startup invalidation — so
        // the post-write derive can only observe dirty evidence if the
        // completion-phase invalidate_git_status_cache runs (P2-1, review
        // 7005105245). Without the barrier the startup invalidation alone
        // makes this assertion vacuously pass.
        let ready = base.join("child-ready");
        let gate = base.join("release-write");
        let marker = root.join("written-by-exec.txt");
        let command = format!(
            "touch {ready}; i=0; while [ ! -f {gate} ] && [ $i -lt 2000 ]; do i=$((i+1)); sleep 0.01; done; printf dirty > {marker}",
            ready = ready.to_string_lossy(),
            gate = gate.to_string_lossy(),
            marker = marker.to_string_lossy(),
        );
        let runner = {
            let registry = Arc::clone(&registry);
            let snapshot = snapshot.clone();
            thread::spawn(move || {
                run_durable(
                    &HerdrClient::new("/tmp/definitely-missing-herdr.sock"),
                    &snapshot,
                    &registry,
                    &test_store(),
                    &json!({"workspace": "w1", "command": command}),
                )
            })
        };

        // Unwind-safe barrier cleanup: a panic before the explicit join must
        // still release the child's 20-second gate spin, join the runner, and
        // terminate the session so no child or fixture outlives the test
        // (droid 7007762562 #5).
        struct RunnerGuard {
            runner: Option<thread::JoinHandle<Value>>,
            registry: Arc<ExecRegistry>,
            gate: PathBuf,
            session_id: Option<String>,
        }
        impl RunnerGuard {
            fn join(&mut self) -> Value {
                self.runner.take().map_or_else(
                    || panic!("runner already joined"),
                    |handle| handle.join().unwrap(),
                )
            }
        }
        impl Drop for RunnerGuard {
            fn drop(&mut self) {
                let _ = fs::write(&self.gate, b"go");
                if let Some(handle) = self.runner.take() {
                    let _ = handle.join();
                }
                if let Some(session_id) = self.session_id.take() {
                    let _ = self.registry.kill(&session_id);
                }
            }
        }
        let mut runner_guard = RunnerGuard {
            runner: Some(runner),
            registry: Arc::clone(&registry),
            gate: gate.clone(),
            session_id: None,
        };

        // Session-bound barrier: `child-ready` proves the spawned process ran;
        // the startup invalidation entry bound to *this* session id proves the
        // parent already completed exec_sessions'
        // `invalidate_git_status_cache_for_path` for this run — the
        // interference session's entry above must not satisfy it.
        let wait_deadline = Instant::now() + Duration::from_secs(10);
        let session_id = loop {
            assert!(
                Instant::now() < wait_deadline,
                "native session never registered a cwd"
            );
            if let Some(id) = registry.native_session_id_with_cwd_for_test(&root) {
                break id;
            }
            thread::sleep(Duration::from_millis(5));
        };
        runner_guard.session_id = Some(session_id.clone());
        while !(ready.exists()
            && crate::exec_sessions::startup_invalidation_done_for_test(&session_id))
        {
            assert!(
                Instant::now() < wait_deadline,
                "child-ready or this session's startup invalidation never completed"
            );
            thread::sleep(Duration::from_millis(5));
        }
        crate::projects::invalidate_git_status_cache_for_path(&root);
        crate::projects::reset_git_status_probe_count(&root);
        let clean = crate::projects::derive(&snapshot);
        assert!(!clean.projects[&root].dirty, "precondition: repo is clean");
        assert_eq!(
            crate::projects::git_status_probe_count(&root),
            1,
            "the mid-flight inspect must probe once"
        );
        let entries_after_prime = crate::projects::git_status_cache_entry_count_for(&root);
        assert!(
            entries_after_prime >= 1,
            "clean derive must seed a cache entry"
        );
        let cached = crate::projects::derive(&snapshot);
        assert!(!cached.projects[&root].dirty);
        assert_eq!(
            crate::projects::git_status_probe_count(&root),
            1,
            "the second mid-flight inspect must hit the live cache"
        );

        // Release the child's write, wait for run_durable to return, then a
        // derive must see fresh evidence via a new probe. The proof is
        // structural, not wall-clock: `entries == 0` can only mean the
        // completion-phase invalidation dropped the entry, because a merely
        // EXPIRED entry stays in the map until a publish evicts it — no
        // 250ms TTL window to race, regardless of scheduler load (Codex
        // 7010185316, droid 7007762562 #1/#2).
        fs::write(&gate, b"go").unwrap();
        let result = runner_guard.join();
        assert_eq!(result["ok"], true, "unexpected result: {result}");
        assert!(marker.exists());
        assert_eq!(
            crate::projects::git_status_cache_entry_count_for(&root),
            0,
            "the completion phase must drop the mid-flight cache entries; \
             an unexpired survivor proves the invalidation never ran"
        );

        let refreshed = crate::projects::derive(&snapshot);
        let project = &refreshed.projects[&root];
        assert!(project.dirty, "{project:?}");
        assert!(project.changed_files >= 1, "{project:?}");
        assert_eq!(
            crate::projects::git_status_probe_count(&root),
            2,
            "completion must force a new probe, not reuse the mid-flight cache"
        );

        // Evidence-level drain: `running == false` alone cannot prove the
        // monitor thread finished `persist_closed_evidence` (closed is set
        // before the lock-free persist). The persist delay above forces the
        // interleave — the session is closed while its spool/SQLite write is
        // still in flight — and the quiescence check waits for
        // `evidence_persisted` plus drained output readers. Only then may the
        // fixture be removed, with a single strict assertion instead of a
        // retry loop that masks a still-writing monitor.
        assert!(
            registry.wait_for_writes_quiescent_for_test(Duration::from_secs(5)),
            "exec sessions did not finish persisting evidence within 5s"
        );
        drop(runner_guard);
        drop(registry);
        fs::remove_dir_all(&base).unwrap();
    }

    /// user runs Core herdr_exec in a mixed workspace with an unresolved
    /// protected member | Given a Core snapshot containing one ordinary root
    /// and `unresolved_protected_member_present: true` | When `run_durable_for_core`
    /// runs without `project_root` and then with the explicit ordinary
    /// `project_root` | Then omitting `project_root` keeps the ambiguity
    /// refusal (`project_root_required`) with zero spawns while passing the
    /// explicit ordinary `project_root` succeeds.
    #[cfg(unix)]
    #[test]
    fn user_core_exec_refuses_mixed_workspace_with_unresolved_protected_member_and_zero_spawns() {
        // `run_durable_for_core` checks `HOME` via `project_path_needs_protected_transport`.
        let _env_guard = crate::test_env::lock();
        let base = std::env::temp_dir().join(format!(
            "herdr-exec-mixed-unres-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ordinary_root = base.join("ordinary");
        fs::create_dir_all(&ordinary_root).unwrap();
        let ordinary_root = fs::canonicalize(&ordinary_root).unwrap();
        let marker = base.join("should-not-exist");

        let registry = ExecRegistry::new(base.join("exec")).unwrap();
        let store = Arc::new(Mutex::new(
            StateStore::open(base.join("state.sqlite")).unwrap(),
        ));
        let snapshot = json!({
            "panes": [{
                "pane_id": "core:t1",
                "workspace_id": "spMixed",
                "cwd": ordinary_root,
            }],
            "agents": [],
            "workspaces": [{
                "workspace_id": "spMixed",
                "protected_member_present": true,
                "unresolved_protected_member_present": true,
            }],
        });

        let refused = run_durable_for_core(
            &snapshot,
            &registry,
            &store,
            &json!({
                "workspace": "spMixed",
                "command": format!("touch '{}'", marker.display()),
            }),
        );
        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["reason"], "project_root_required", "{refused}");
        assert_eq!(refused["delivery_state"], "not_delivered", "{refused}");
        assert_eq!(refused["execution"]["started"], false, "{refused}");
        assert!(
            !marker.exists(),
            "ambiguity refusal must never spawn the command"
        );

        let allowed = run_durable_for_core(
            &snapshot,
            &registry,
            &store,
            &json!({
                "workspace": "spMixed",
                "project_root": ordinary_root,
                "command": "pwd",
            }),
        );
        assert_eq!(allowed["ok"], true, "{allowed}");
        assert!(
            allowed["output"]
                .as_str()
                .unwrap_or_default()
                .contains("ordinary"),
            "{allowed}"
        );

        drop(registry);
        drop(store);
        let _ = fs::remove_dir_all(&base);
    }

    /// user matches exec project_root aliases under bounded path resolution |
    /// Given a symlink pointing to an ordinary root and an injected
    /// `ResolvedPath::TimedOut` fault | When `paths_equivalent_with_protection`
    /// runs under the fault and after clearing it | Then the timeout fails
    /// closed (`false`) without blocking and recovers (`true`) once cleared.
    #[cfg(unix)]
    #[test]
    fn user_paths_equivalent_fails_closed_when_bounded_resolution_times_out() {
        let base = std::env::temp_dir().join(format!(
            "herdr-equiv-timeout-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = base.join("target");
        let link = base.join("link");
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        struct ResolutionFaultGuard;
        impl Drop for ResolutionFaultGuard {
            fn drop(&mut self) {
                crate::fs_security::clear_resolution_faults();
            }
        }
        let _fault_guard = ResolutionFaultGuard;
        crate::fs_security::clear_resolution_faults();
        crate::fs_security::inject_resolution_fault(
            &link,
            0,
            crate::fs_security::ResolvedPath::TimedOut,
        );
        assert!(
            !paths_equivalent_with_protection(&link, &target, false),
            "bounded timeout must fail closed instead of equating paths"
        );
        drop(_fault_guard);
        assert!(
            paths_equivalent_with_protection(&link, &target, false),
            "cleared resolution must equate the symlink and target"
        );

        let _ = fs::remove_dir_all(&base);
    }

    /// `max_output_bytes` caps only the synchronous output window; `bytes_total`
    /// and `herdr_exec_read` still expose the untruncated buffer.
    #[cfg(unix)]
    #[test]
    fn native_max_output_bytes_caps_the_sync_read_window() {
        let base = native_test_dir();
        let root = base.join("project");
        fs::create_dir_all(&root).unwrap();
        let snapshot = native_test_snapshot(&root);
        let client = HerdrClient::new(base.join("missing-herdr.sock"));
        let registry = ExecRegistry::new(base.join("state")).unwrap();

        let result = run_durable(
            &client,
            &snapshot,
            &registry,
            &test_store(),
            &json!({
                "workspace": "w1",
                "command": "printf '0123456789abcdefghijklmnopqrstuvwxyz'",
                "timeout_ms": 15_000,
                "max_output_bytes": 10,
            }),
        );
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["output"], "0123456789");
        assert_eq!(result["bytes_total"], 36);
        let session_id = result["session_id"].as_str().unwrap();
        let resumed = registry.read(session_id, "both", 0, 65_536);
        assert_eq!(resumed["text"], "0123456789abcdefghijklmnopqrstuvwxyz");

        // None backend also honors max_output_bytes.
        let topology = projects::derive_routing(&snapshot);
        let none_result = run_durable_for_none(
            &topology,
            &registry,
            &test_store(),
            &json!({
                "workspace": "none",
                "project_root": root,
                "command": "printf '0123456789abcdefghijklmnopqrstuvwxyz'",
                "timeout_ms": 15_000,
                "max_output_bytes": 10,
            }),
        );
        assert_eq!(none_result["ok"], true, "{none_result}");
        assert_eq!(none_result["output"], "0123456789");
        assert_eq!(none_result["bytes_total"], 36);

        // Bounds: 0 and over-cap values are invalid_params, non-integers too.
        for args in [
            json!({"workspace": "w1", "command": "true", "max_output_bytes": 0}),
            json!({"workspace": "w1", "command": "true", "max_output_bytes": 4_194_305}),
            json!({"workspace": "w1", "command": "true", "max_output_bytes": "10"}),
        ] {
            let refused = run_durable(&client, &snapshot, &registry, &test_store(), &args);
            assert_eq!(refused["code"], "invalid_params", "{refused}");
        }
        drop(registry);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn oversized_partial_output_replay_still_persists_bounded() {
        // A timeout/durable completion reports captured text under
        // `partial_output`; near the 4 MiB contract cap with escape-heavy
        // content it must still persist a bounded replay instead of failing
        // the write and stranding the reservation Pending forever.
        let store = Arc::new(Mutex::new(StateStore::open(":memory:").unwrap()));
        let key = "oversized-timeout";
        let fingerprint = "fp-oversized-timeout";
        let key_hash = exec_key_hash(key);
        let op_id = format!("op:exec:{}", &key_hash[..32]);
        store
            .lock()
            .unwrap()
            .reserve_operation(EXEC_OPERATION_KIND, &key_hash, fingerprint, &op_id, 1, None)
            .unwrap();

        let oversized = "\n".repeat(EXEC_MAX_OUTPUT_BYTES_CAP as usize);
        let result = json!({
            "ok": false,
            "code": "exec_timeout",
            "partial_output": oversized,
            "bytes_total": oversized.len(),
            "delivery_state": "unknown",
        });
        complete_durable_exec(&store, key, fingerprint, &result)
            .expect("oversized partial_output must still persist");

        let replay = reserve_durable_exec(
            &store,
            key,
            fingerprint,
            Some(ExecIntent::NonIdempotentWrite),
        )
        .expect("replay read")
        .expect("a settled reservation replays");
        assert_eq!(replay["truncated"], true);
        assert_eq!(replay["bytes_total"], oversized.len() as u64);
        assert!(
            replay["partial_output"].as_str().unwrap().len() < oversized.len(),
            "stored replay keeps a shortened partial_output window"
        );
    }

    #[test]
    fn oversized_output_and_partial_output_replay_persists_bounded() {
        // Both retained-output fields may be large at once; the fitter halves
        // whichever is largest each round until the payload fits.
        let output = "x".repeat(EXEC_MAX_OUTPUT_BYTES_CAP as usize);
        let partial = "y".repeat(EXEC_MAX_OUTPUT_BYTES_CAP as usize);
        let shrunk = replayable_exec_result(&json!({
            "ok": false,
            "output": output,
            "partial_output": partial,
            "bytes_total": output.len() + partial.len(),
        }));
        assert_eq!(shrunk["truncated"], true);
        let encoded = serde_json::to_string(&shrunk).unwrap();
        assert!(encoded.len() <= MAX_EXEC_REPLAY_JSON_BYTES);
    }
}
