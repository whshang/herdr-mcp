use crate::exec_sessions::{ExecRegistry, render_exec_argv};
use crate::fs_security;
use crate::herdr::HerdrClient;
use crate::mutation;
use crate::projects;
use crate::utility_exec;
use serde_json::{Value, json};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const MAX_TYPED_ARGS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
enum StartInvocation {
    Command(String),
    Program { program: String, args: Vec<String> },
}

impl StartInvocation {
    fn rendered(&self) -> String {
        match self {
            Self::Command(command) => command.clone(),
            Self::Program { program, args } => render_exec_argv(program, args),
        }
    }
}

/// Pre-launch refusal when a Core `herdr_exec_start` request targets a macOS
/// TCC-protected root. Never launches a session or calls `terminal.run`.
pub fn core_protected_root_refusal(args: &Value) -> Option<Value> {
    let root = args
        .get("root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    if !crate::macos_permissions::project_path_needs_protected_transport(Path::new(root)) {
        return None;
    }
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .or_else(|| args.get("program").and_then(Value::as_str))
        .unwrap_or_default();
    Some(core_protected_root_start_error(Path::new(root), command))
}

fn core_protected_root_start_error(root: &Path, command: &str) -> Value {
    let mut result = json!({
        "ok": false,
        "code": "core_protected_root_exec_unsupported",
        "operation": "herdr_exec_start",
        "runtime_backend": "herdr-core",
        "root": root.to_string_lossy(),
        "command": command,
        "delivery_state": "not_delivered",
        "fallback_allowed": false,
        "retryable": false,
        "message": "protected (macOS TCC) root exec sessions are refused under herdr-core; no session or terminal.run was started",
    });
    if let Some(object) = result.as_object_mut() {
        crate::exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

/// Pre-launch refusal when a `none`-backend exec request targets a macOS
/// TCC-protected root. Never launches a session/command or touches TCC.
pub(crate) fn none_protected_root_refusal_for(
    operation: &str,
    root_keys: &[&str],
    include_workspace: bool,
    args: &Value,
) -> Option<Value> {
    let root = root_keys
        .iter()
        .find_map(|key| args.get(*key).and_then(Value::as_str).map(str::trim))
        .filter(|path| !path.is_empty())?;
    if !crate::macos_permissions::project_path_needs_protected_transport(Path::new(root)) {
        return None;
    }
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .or_else(|| args.get("program").and_then(Value::as_str))
        .unwrap_or_default();
    let workspace = include_workspace.then(|| {
        args.get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("none")
    });
    Some(none_protected_root_error(
        operation,
        workspace,
        Path::new(root),
        command,
    ))
}

pub(crate) fn none_protected_root_error(
    operation: &str,
    workspace: Option<&str>,
    root: &Path,
    command: &str,
) -> Value {
    let message = if workspace.is_some() {
        "protected (macOS TCC) root execution is refused under runtime.backend=none; no command was started"
    } else {
        "protected (macOS TCC) root exec sessions are refused under runtime.backend=none; no session was started"
    };
    let mut result = json!({
        "ok": false,
        "code": "none_protected_root_exec_unsupported",
        "operation": operation,
        "runtime_backend": "none",
        "command": command,
        "delivery_state": "not_delivered",
        "fallback_allowed": false,
        "retryable": false,
        "message": message,
    });
    if let Some(object) = result.as_object_mut() {
        if let Some(workspace) = workspace {
            object.insert("workspace".to_owned(), json!(workspace));
            object.insert("project_root".to_owned(), json!(root.to_string_lossy()));
        } else {
            object.insert("root".to_owned(), json!(root.to_string_lossy()));
        }
        crate::exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

fn single_host_protected_root_start_error(root: &Path, command: &str) -> Value {
    let mut result = json!({
        "ok": false,
        "code": "single_host_protected_root_exec_refused",
        "operation": "herdr_exec_start",
        "root": root.to_string_lossy(),
        "command": command,
        "delivery_state": "not_delivered",
        "fallback_allowed": false,
        "retryable": false,
        "message": "protected (macOS TCC) root exec sessions remain refused in single-host candidate mode; no session was started",
    });
    if let Some(object) = result.as_object_mut() {
        crate::exec_evidence::insert_control_plane_rejection(object);
    }
    result
}

pub fn start(
    client: &HerdrClient,
    snapshot: &Value,
    registry: &ExecRegistry,
    args: &Value,
) -> Value {
    start_with_mode_and_topology(
        crate::config::RuntimeBackend::Tui,
        Some(client),
        snapshot,
        None,
        registry,
        args,
    )
}

/// Core-mode `herdr_exec_start`: validates the root against Core's proven
/// local topology and runs exclusively through native `ExecRegistry`. Protected
/// (macOS TCC) roots are refused pre-launch; TUI pane transport and `hc`
/// `terminal.run` are never reachable.
pub fn start_core(snapshot: &Value, registry: &ExecRegistry, args: &Value) -> Value {
    start_with_mode_and_topology(
        crate::config::RuntimeBackend::HerdrCore,
        None,
        snapshot,
        None,
        registry,
        args,
    )
}

/// `none`-backend `herdr_exec_start`: validates the root against the configured
/// `workspace_roots` topology and runs exclusively through native
/// `ExecRegistry`. Protected (macOS TCC) roots are refused pre-launch.
pub fn start_none(
    topology: &projects::ProjectTopology,
    registry: &ExecRegistry,
    args: &Value,
) -> Value {
    start_with_mode_and_topology(
        crate::config::RuntimeBackend::None,
        None,
        &json!({}),
        Some(topology),
        registry,
        args,
    )
}

fn protected_start_error_for_backend(
    backend: crate::config::RuntimeBackend,
    root: &Path,
    command: &str,
) -> Value {
    match backend {
        crate::config::RuntimeBackend::HerdrCore => core_protected_root_start_error(root, command),
        crate::config::RuntimeBackend::None => {
            none_protected_root_error("herdr_exec_start", None, root, command)
        }
        crate::config::RuntimeBackend::Tui => single_host_protected_root_start_error(root, command),
    }
}

fn start_with_mode_and_topology(
    backend: crate::config::RuntimeBackend,
    client: Option<&HerdrClient>,
    snapshot: &Value,
    topology_override: Option<&projects::ProjectTopology>,
    registry: &ExecRegistry,
    args: &Value,
) -> Value {
    let root = match required_str(args, "root") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let invocation = match resolve_start_invocation(args) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let confirm_busy = match optional_bool(args, "confirm_busy") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => return error,
    };
    let rendered = invocation.rendered();
    let managed_host_tcc = crate::tcc_auth::is_managed_host_tcc_active();
    let protected_root =
        crate::macos_permissions::project_path_needs_protected_transport(Path::new(root));
    if protected_root {
        if managed_host_tcc {
            if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                "herdr_exec_start",
                None,
                Path::new(root),
                &rendered,
            ) {
                return refusal;
            }
        } else if client.is_none() {
            return protected_start_error_for_backend(backend, Path::new(root), &rendered);
        }
    }
    let cached_topology;
    let topology = match topology_override {
        Some(topology) => {
            cached_topology = None;
            topology
        }
        None => {
            let cached = projects::derive_routing_cached_with_meta(snapshot);
            cached_topology = Some(cached);
            cached_topology
                .as_ref()
                .expect("cached topology set")
                .topology
                .as_ref()
        }
    };
    let managed = match if protected_root && !managed_host_tcc {
        match cached_topology.as_ref() {
            Some(cached) => fs_security::validate_exact_validated_root_with_cached(cached, root),
            None => fs_security::validate_exact_validated_root_with_topology(topology, root),
        }
    } else {
        match cached_topology.as_ref() {
            Some(cached) => fs_security::validate_existing_validated_with_cached(cached, root),
            None => fs_security::validate_existing_validated_with_topology(topology, root),
        }
    } {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !protected_root || managed_host_tcc {
        if !managed.real.is_dir() {
            return json!({"ok": false, "reason": "not_a_directory", "root": managed.resolved.to_string_lossy()});
        }
        let expected = match fs_security::resolve_bounded(&managed.root) {
            fs_security::ResolvedPath::Verified(real) => real,
            fs_security::ResolvedPath::NotFound
            | fs_security::ResolvedPath::Denied
            | fs_security::ResolvedPath::TimedOut => {
                let mut refusal = json!({
                    "ok": false,
                    "reason": "root_not_project_root",
                    "root": managed.resolved.to_string_lossy(),
                    "project_root": managed.root.to_string_lossy(),
                    "delivery_state": "not_delivered",
                });
                if let Some(object) = refusal.as_object_mut() {
                    crate::exec_evidence::insert_control_plane_rejection(object);
                }
                return refusal;
            }
        };
        if managed.real != expected {
            return json!({
                "ok": false,
                "reason": "root_not_project_root",
                "root": managed.resolved.to_string_lossy(),
                "project_root": managed.root.to_string_lossy(),
            });
        }
        if (client.is_none() || managed_host_tcc)
            && (crate::macos_permissions::project_path_needs_protected_transport(&managed.real)
                || crate::macos_permissions::project_path_needs_protected_transport(&managed.root))
        {
            if managed_host_tcc {
                if let Err(refusal) = crate::tcc_auth::verify_managed_host_protected_root_exec(
                    "herdr_exec_start",
                    None,
                    &managed.root,
                    &rendered,
                ) {
                    return refusal;
                }
            } else {
                return protected_start_error_for_backend(backend, &managed.root, &rendered);
            }
        }
    }
    let working =
        match mutation::check_with_topology(snapshot, topology, &managed.root, confirm_busy) {
            Ok(value) => value,
            Err(error) => return error,
        };
    let workspace_id = projects::workspaces_for_root(topology, &managed.root)
        .into_iter()
        .next();
    let mut result = if protected_root && !managed_host_tcc {
        let Some(client) = client else {
            return protected_start_error_for_backend(backend, &managed.root, &rendered);
        };
        let Some(workspace_id) = workspace_id.as_deref() else {
            return json!({
                "ok": false,
                "reason": "workspace_required_for_protected_exec",
                "root": managed.root.to_string_lossy(),
                "delivery_state": "not_delivered",
            });
        };
        utility_exec::start_private_pane_session(
            client,
            registry,
            workspace_id,
            &managed.real,
            &rendered,
            crate::exec_sessions::MAX_STREAM_BUFFER_PER_STREAM,
        )
    } else {
        let started = match &invocation {
            StartInvocation::Command(command) => registry.start_native(&managed.real, command),
            StartInvocation::Program { program, args } => {
                registry.start_native_program(&managed.real, program, args)
            }
        };
        match started {
            Ok(value) => value,
            Err(message) => {
                let mut result = serde_json::Map::new();
                result.insert("ok".to_owned(), json!(false));
                result.insert("reason".to_owned(), json!("exec_start_failed"));
                result.insert("message".to_owned(), json!(message));
                result.insert("backend".to_owned(), json!("native"));
                result.insert("root".to_owned(), json!(managed.root.to_string_lossy()));
                result.insert("command".to_owned(), json!(rendered));
                result.insert("delivery_state".to_owned(), json!("unknown"));
                crate::exec_evidence::insert_uncertain_start(&mut result);
                return Value::Object(result);
            }
        }
    };
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        return result;
    }
    let Some(object) = result.as_object_mut() else {
        return result;
    };
    object.insert("root".to_owned(), json!(managed.root.to_string_lossy()));
    object.insert(
        "hint".to_owned(),
        json!(
            "for long sessions, prefer private herdr_mcp.exec.wait via herdr_call with a 10-20s bounded wait when advertised; use herdr_exec_read for immediate/delta output or when exec.wait is unavailable; herdr_exec_kill when done"
        ),
    );
    if !working.is_empty() {
        object.insert("warnings".to_owned(), json!({"working": working}));
    }
    result
}

fn resolve_start_invocation(args: &Value) -> Result<StartInvocation, Value> {
    let command = strict_optional_str(args, "command")?;
    let program = strict_optional_str(args, "program")?;
    let raw_args = args.get("args");

    if command.is_some() && (program.is_some() || raw_args.is_some()) {
        return Err(invalid(
            "command and program/args modes are mutually exclusive",
        ));
    }
    if let Some(command) = command {
        if command.is_empty() {
            return Err(invalid("command must not be empty"));
        }
        return Ok(StartInvocation::Command(command.to_owned()));
    }

    if let Some(program) = program {
        if program.is_empty() || program.contains('\0') {
            return Err(invalid("program must be non-empty and contain no NUL"));
        }
        let args = parse_typed_args(raw_args)?;
        return Ok(StartInvocation::Program {
            program: program.to_owned(),
            args,
        });
    }

    if raw_args.is_some() {
        return Err(invalid("program is required when args is provided"));
    }
    Err(invalid("exactly one of command or program is required"))
}

fn parse_typed_args(value: Option<&Value>) -> Result<Vec<String>, Value> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(values) = value.as_array() else {
        return Err(invalid("args must be an array of strings"));
    };
    if values.len() > MAX_TYPED_ARGS {
        return Err(invalid(&format!(
            "args must contain at most {MAX_TYPED_ARGS} strings"
        )));
    }
    let mut args = Vec::with_capacity(values.len());
    for value in values {
        let Some(value) = value.as_str() else {
            return Err(invalid("args must be an array of strings"));
        };
        if value.contains('\0') {
            return Err(invalid("args must contain only NUL-free strings"));
        }
        args.push(value.to_owned());
    }
    Ok(args)
}

fn strict_optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Value> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(invalid(&format!("{key} must be a string"))),
    }
}

pub fn read(registry: &ExecRegistry, args: &Value) -> Value {
    let id = match required_str(args, "session_id") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let stream = match optional_str(args, "stream") {
        Ok(value) => value.unwrap_or("both"),
        Err(error) => return error,
    };
    let offset = match optional_usize(args, "offset", 0, 9_007_199_254_740_991usize) {
        Ok(value) => value.unwrap_or(0),
        Err(error) => return error,
    };
    let limit = match optional_usize(args, "limit", 1, 262_144) {
        Ok(value) => value.unwrap_or(65_536),
        Err(error) => return error,
    };
    registry.read(id, stream, offset, limit)
}

const EXEC_WAIT_DEFAULT_TIMEOUT_MS: usize = 10_000;
const EXEC_WAIT_MAX_TIMEOUT_MS: usize = 20_000;
/// Front-loaded micro-backoff for `exec.wait` polling: sessions that finish
/// within the first few hundred milliseconds surface on the early steps
/// instead of always paying the fixed 200ms poll, while long-running sessions
/// settle at the same 5 Hz steady-state cadence as before.
const EXEC_WAIT_POLL_BACKOFF_MS: [u64; 5] = [10, 20, 50, 100, 200];

/// Sleep duration for the Nth `exec.wait` poll (0-based). The caller still
/// truncates it to the remaining timeout, so timeout semantics are unchanged.
fn exec_wait_poll_delay(attempt: usize) -> Duration {
    Duration::from_millis(
        EXEC_WAIT_POLL_BACKOFF_MS[attempt.min(EXEC_WAIT_POLL_BACKOFF_MS.len() - 1)],
    )
}

pub fn wait(registry: &ExecRegistry, args: &Value) -> Value {
    wait_with_clock(
        args,
        Instant::now,
        thread::sleep,
        |id, stream, offset, limit| registry.read(id, stream, offset, limit),
    )
}

/// `wait` with clock, sleep, and session-view primitives injectable so tests
/// can observe the requested backoff cadence and deadline clamping without
/// depending on wall-clock timing or real process startup latency.
fn wait_with_clock(
    args: &Value,
    mut now: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
    mut read: impl FnMut(&str, &str, usize, usize) -> Value,
) -> Value {
    let id = match required_str(args, "session_id") {
        Ok(value) => value,
        Err(error) => return error,
    };
    let stream = match optional_str(args, "stream") {
        Ok(value) => value.unwrap_or("both"),
        Err(error) => return error,
    };
    let offset = match optional_usize(args, "offset", 0, 9_007_199_254_740_991usize) {
        Ok(value) => value.unwrap_or(0),
        Err(error) => return error,
    };
    let limit = match optional_usize(args, "limit", 1, 262_144) {
        Ok(value) => value.unwrap_or(65_536),
        Err(error) => return error,
    };
    let timeout_ms = match optional_usize(args, "timeout_ms", 1, EXEC_WAIT_MAX_TIMEOUT_MS) {
        Ok(value) => value.unwrap_or(EXEC_WAIT_DEFAULT_TIMEOUT_MS),
        Err(error) => return error,
    };
    let started = now();
    let timeout = Duration::from_millis(timeout_ms as u64);
    let mut attempt = 0usize;

    loop {
        let mut view = read(id, stream, offset, limit);
        if wait_view_ready(&view, offset) {
            annotate_wait(&mut view, now().saturating_duration_since(started), false);
            return view;
        }
        let elapsed = now().saturating_duration_since(started);
        if elapsed >= timeout {
            annotate_wait(&mut view, elapsed, true);
            return view;
        }
        sleep(exec_wait_poll_delay(attempt).min(timeout - elapsed));
        attempt = attempt.saturating_add(1);
    }
}

fn wait_view_ready(view: &Value, offset: usize) -> bool {
    if view.get("ok").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if view.get("running").and_then(Value::as_bool) == Some(false)
        || view.get("phase").and_then(Value::as_str) == Some("completed")
    {
        return true;
    }
    view.get("next_offset")
        .and_then(Value::as_u64)
        .is_some_and(|next| next > offset as u64)
}

fn annotate_wait(view: &mut Value, elapsed: Duration, timed_out: bool) {
    if let Some(object) = view.as_object_mut() {
        object.insert(
            "waited_ms".to_owned(),
            json!(u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
        );
        object.insert("wait_timed_out".to_owned(), json!(timed_out));
    }
}

pub fn kill(registry: &ExecRegistry, args: &Value) -> Value {
    let id = match required_str(args, "session_id") {
        Ok(value) => value,
        Err(error) => return error,
    };
    registry.kill(id)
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

fn optional_usize(args: &Value, key: &str, min: usize, max: usize) -> Result<Option<usize>, Value> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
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
    use super::{
        StartInvocation, exec_wait_poll_delay, resolve_start_invocation, start, wait,
        wait_view_ready,
    };
    use crate::exec_sessions::ExecRegistry;
    use crate::herdr::HerdrClient;
    use serde_json::json;
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    struct DirGuard(PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct KillSessionGuard<'a>(&'a ExecRegistry, String);
    impl Drop for KillSessionGuard<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill(&self.1);
        }
    }

    static NEXT_SUFFIX: AtomicU64 = AtomicU64::new(0);

    fn unique_suffix() -> String {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_SUFFIX.fetch_add(1, Ordering::Relaxed);
        format!("{unique}-{sequence}")
    }

    fn registry(name: &str) -> ExecRegistry {
        ExecRegistry::new(std::env::temp_dir().join(format!(
            "herdr-mcp-exec-{name}-{}-{}",
            std::process::id(),
            unique_suffix()
        )))
        .unwrap()
    }

    /// `herdr_exec` must run in the exact live vcs-less cwd instead of
    /// borrowing an unrelated managed Git root.
    #[test]
    #[cfg_attr(
        windows,
        ignore = "test command fixtures use POSIX sh syntax (printf/awk/sleep/pwd) incompatible with Windows PowerShell (follow-up: add PowerShell fixture variants)"
    )]
    fn exec_start_accepts_an_exact_vcs_less_operational_root() {
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-exec-operational-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let snapshot = json!({
            "panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}],
            "agents": []
        });
        let registry = registry("operational");
        // The client is only used by the macOS protected-path branch; a
        // vcs-less temp root takes the native branch.
        let client = HerdrClient::new(PathBuf::from("/nonexistent-herdr.sock"));

        let started = start(
            &client,
            &snapshot,
            &registry,
            &json!({"root": root, "program": "pwd"}),
        );
        assert_eq!(started["ok"], true, "{started}");
        assert_eq!(started["root"], json!(root.to_string_lossy()));

        let session_id = started["session_id"].as_str().unwrap().to_owned();
        let view = wait(
            &registry,
            &json!({"session_id": session_id, "stream": "stdout", "timeout_ms": 10_000}),
        );
        let stdout = view["text"]
            .as_str()
            .or_else(|| view["stdout"].as_str())
            .unwrap_or_default();
        assert!(
            stdout.contains(root.file_name().unwrap().to_str().unwrap()),
            "exec must run in the operational root, saw: {view}"
        );

        // A sibling directory is still refused.
        let sibling = std::env::temp_dir().join(format!(
            "herdr-mcp-exec-sibling-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&sibling).unwrap();
        let refused = start(
            &client,
            &snapshot,
            &registry,
            &json!({"root": sibling, "program": "pwd"}),
        );
        assert_eq!(refused["reason"], "outside_managed_roots");

        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&sibling).unwrap();
    }

    #[test]
    fn exec_start_keeps_legacy_command_and_defaults_typed_args() {
        assert_eq!(
            resolve_start_invocation(&json!({"command": "printf legacy"})).unwrap(),
            StartInvocation::Command("printf legacy".to_owned())
        );
        let typed = resolve_start_invocation(&json!({"program": "printf"})).unwrap();
        assert_eq!(
            typed,
            StartInvocation::Program {
                program: "printf".to_owned(),
                args: Vec::new(),
            }
        );
        assert_eq!(typed.rendered(), "'printf'");
    }

    #[test]
    fn exec_start_typed_mode_is_literal_and_mutually_exclusive() {
        let typed = resolve_start_invocation(&json!({
            "program": "printf",
            "args": ["%s\\n", "a; $(uname) *", "it's literal"]
        }))
        .unwrap();
        assert_eq!(
            typed.rendered(),
            "'printf' '%s\\n' 'a; $(uname) *' 'it'\\''s literal'"
        );

        for invalid_args in [
            json!({"command": "printf legacy", "program": "printf"}),
            json!({"command": "printf legacy", "args": []}),
            json!({"args": ["orphan"]}),
            json!({"program": "printf", "args": "not-an-array"}),
        ] {
            assert_eq!(
                resolve_start_invocation(&invalid_args).unwrap_err()["code"],
                "invalid_params"
            );
        }
    }

    #[test]
    fn exec_wait_poll_backoff_ramps_then_caps_at_200ms() {
        use std::time::Duration;
        let steps: Vec<Duration> = (0..8).map(exec_wait_poll_delay).collect();
        assert_eq!(
            steps,
            [
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(200),
                Duration::from_millis(200),
                Duration::from_millis(200),
            ]
        );
    }

    #[test]
    fn exec_wait_requests_the_backoff_ladder_until_ready() {
        // Readiness comes from a fake session view: a real process start can
        // take tens of seconds on a loaded Windows runner, which made the
        // "wait until ready" assertion depend on an arbitrary wall-clock cap.
        let fake_now = Cell::new(Instant::now());
        let mut requested = Vec::new();
        let mut polls = 0usize;
        let view = super::wait_with_clock(
            &json!({"session_id": "fake-ready-session", "timeout_ms": 10_000}),
            || fake_now.get(),
            |delay| {
                requested.push(delay);
                fake_now.set(fake_now.get() + delay);
            },
            |_id, _stream, _offset, _limit| {
                polls += 1;
                if polls >= 8 {
                    json!({
                        "ok": true,
                        "running": false,
                        "phase": "completed",
                        "next_offset": 0,
                        "text": "done",
                    })
                } else {
                    json!({
                        "ok": true,
                        "running": true,
                        "phase": "running",
                        "next_offset": 0,
                    })
                }
            },
        );
        assert_eq!(view["ok"], true, "{view}");
        assert_eq!(view["wait_timed_out"], false, "{view}");
        assert_eq!(view["waited_ms"], 780, "{view}");
        assert!(
            !requested.is_empty(),
            "a session that is not ready must take at least one poll: {view}"
        );
        let ramp: Vec<Duration> = [10, 20, 50, 100]
            .iter()
            .map(|ms| Duration::from_millis(*ms))
            .collect();
        let prefix_len = requested.len().min(ramp.len());
        assert_eq!(
            requested[..prefix_len],
            ramp[..prefix_len],
            "requested delays must follow the ramp: {requested:?}"
        );
        let after_ramp = &requested[4.min(requested.len())..];
        let cap = Duration::from_millis(200);
        assert!(
            after_ramp.iter().all(|delay| *delay <= cap),
            "delays past the ramp must never exceed 200ms: {requested:?}"
        );
        let clamp_start = after_ramp
            .iter()
            .position(|delay| *delay < cap)
            .unwrap_or(after_ramp.len());
        assert!(
            after_ramp[..clamp_start].iter().all(|delay| *delay == cap)
                && after_ramp[clamp_start..]
                    .windows(2)
                    .all(|pair| pair[1] <= pair[0]),
            "delays past the ramp must stay at 200ms except for a monotonic deadline clamp: {requested:?}"
        );
    }

    #[test]
    fn exec_wait_clamps_final_backoff_delay_to_remaining_timeout() {
        let root = std::env::temp_dir().join(format!(
            "herdr-mcp-exec-wait-clamp-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let _root_guard = DirGuard(root.clone());

        #[cfg(windows)]
        let command = "Start-Sleep -Seconds 30";
        #[cfg(not(windows))]
        let command = "sleep 30";

        let registry = registry("wait-clamp");
        let started = start(
            &HerdrClient::new(PathBuf::from("/nonexistent-herdr.sock")),
            &json!({"panes": [{"pane_id": "w1:p1", "workspace_id": "w1", "cwd": root}], "agents": []}),
            &registry,
            &json!({"root": root, "command": command}),
        );
        assert_eq!(started["ok"], true, "{started}");
        let session_id = started["session_id"].as_str().unwrap().to_owned();
        let _kill_guard = KillSessionGuard(&registry, session_id.clone());

        let fake_now = Cell::new(Instant::now());
        let mut requested = Vec::new();
        let view = super::wait_with_clock(
            &json!({"session_id": session_id, "timeout_ms": 450}),
            || fake_now.get(),
            |delay| {
                requested.push(delay);
                fake_now.set(fake_now.get() + delay);
            },
            |id, stream, offset, limit| registry.read(id, stream, offset, limit),
        );
        assert_eq!(view["ok"], true, "{view}");
        assert_eq!(view["wait_timed_out"], true, "{view}");
        assert_eq!(view["waited_ms"], 450, "{view}");
        assert_eq!(
            requested,
            vec![
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(50),
                Duration::from_millis(100),
                Duration::from_millis(200),
                Duration::from_millis(70),
            ]
        );
    }

    #[test]
    fn exec_wait_stops_only_for_output_completion_or_error() {
        assert!(!wait_view_ready(
            &json!({"ok": true, "running": true, "phase": "running", "next_offset": 10}),
            10,
        ));
        assert!(wait_view_ready(
            &json!({"ok": true, "running": true, "phase": "running", "next_offset": 11}),
            10,
        ));
        assert!(wait_view_ready(
            &json!({"ok": true, "running": false, "phase": "completed", "next_offset": 10}),
            10,
        ));
        assert!(wait_view_ready(
            &json!({"ok": false, "code": "missing_session"}),
            10
        ));
    }

    /// user starts a Core exec session when bounded root verification times
    /// out | Given a managed Git root and an injected `ResolvedPath::TimedOut`
    /// fault on `root` | When `start_core` runs under the fault and after
    /// clearing it | Then the timeout refuses with `root_not_project_root`,
    /// `delivery_state: "not_delivered"`, `execution.started: false`, and zero
    /// spawns, and clearing the fault allows `start_core` to succeed.
    #[cfg(unix)]
    #[test]
    fn user_exec_start_refuses_when_root_resolution_times_out_with_zero_spawns() {
        use std::process::Command;

        let base = std::env::temp_dir().join(format!(
            "herdr-exec-start-timeout-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = std::fs::canonicalize(&repo).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "README.md"])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "user.name=Test",
                    "commit",
                    "-q",
                    "-m",
                    "init",
                ])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );

        let marker = base.join("should-not-spawn");
        let snapshot = json!({
            "panes": [{"pane_id": "core:t1", "workspace_id": "w1", "cwd": repo}],
            "agents": []
        });
        let reg = registry("timeout-refusal");

        struct ResolutionFaultGuard;
        impl Drop for ResolutionFaultGuard {
            fn drop(&mut self) {
                crate::fs_security::clear_resolution_faults();
            }
        }
        let _fault_guard = ResolutionFaultGuard;
        crate::fs_security::clear_resolution_faults();
        crate::fs_security::inject_resolution_fault(
            &repo,
            0,
            crate::fs_security::ResolvedPath::TimedOut,
        );
        let refused = super::start_core(
            &snapshot,
            &reg,
            &json!({
                "root": repo,
                "command": format!("touch '{}'", marker.display()),
            }),
        );
        drop(_fault_guard);

        assert_eq!(refused["ok"], false, "{refused}");
        assert_eq!(refused["reason"], "root_not_project_root", "{refused}");
        assert_eq!(refused["delivery_state"], "not_delivered", "{refused}");
        assert_eq!(refused["execution"]["started"], false, "{refused}");
        assert!(
            !marker.exists(),
            "timed-out root verification must not spawn the exec session"
        );

        let started = super::start_core(
            &snapshot,
            &reg,
            &json!({
                "root": repo,
                "program": "pwd",
            }),
        );
        assert_eq!(started["ok"], true, "{started}");
        let session_id = started["session_id"].as_str().unwrap().to_owned();
        let _kill_guard = KillSessionGuard(&reg, session_id.clone());
        let _view = wait(
            &reg,
            &json!({"session_id": session_id, "stream": "stdout", "timeout_ms": 5_000}),
        );
        drop(_kill_guard);
        drop(reg);
        let _ = std::fs::remove_dir_all(&base);
    }
}
