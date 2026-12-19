use super::*;
use crate::instance::InstanceId;
use crate::local_signing_identity::app_bundle::{
    APP_BUNDLE_NAME, APP_EXECUTABLE_NAME, validate_app_bundle_layout,
};
use crate::paths::RuntimePaths;
use crate::state_store::{
    GenerationTransitionRecord, RuntimeGenerationRecord, ServiceRollbackRecord, StateStore,
};
use crate::user_cli;
use plist::{Dictionary, Value as PlistValue};
use semver::Version;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod app_tx;
pub(super) use app_tx::precheck_orphan_before_lease;
mod migrate;
pub(crate) use app_tx::{
    HostStartRecoveryAction, PrecommitHostDisposition, PrecommitPollOutcome, StagedHostAppUpdate,
    ensure_no_conflicting_app_transaction, poll_precommit_candidate_status,
    precheck_app_journal_before_host_reap_disposition, precheck_standalone_candidate,
};
pub(crate) use migrate::run_host_migrate;

#[cfg(test)]
const SERVICE_LABEL: &str = crate::instance::DEFAULT_SERVICE_LABEL;
const WATCHDOG_LABEL: &str = crate::instance::DEFAULT_WATCHDOG_LABEL;
#[cfg(test)]
const HEALTH_WATCHDOG_LABEL: &str = crate::instance::DEFAULT_HEALTH_WATCHDOG_LABEL;
const SERVICE_IMPL: &str = "rust-v1";
#[cfg(test)]
const DEFAULT_PORT: u16 = crate::instance::DEFAULT_RUNTIME_PORT;
const HEALTH_BUDGET: Duration = Duration::from_secs(10);
const LAUNCHD_THROTTLE_SECONDS: u64 = 10;
// `launchctl bootstrap` can succeed before launchd actually starts a job
// that was just booted out under the same label. Give launchd its own
// bounded throttle-aware start phase; runtime health gets a separate
// HEALTH_BUDGET only after the new process has a PID.
const LAUNCHD_START_BUDGET: Duration = Duration::from_secs(LAUNCHD_THROTTLE_SECONDS + 2);
const LAUNCHD_ABSENT_BUDGET: Duration = Duration::from_secs(2);
const LAUNCHD_BOOTOUT_BUDGET: Duration = Duration::from_secs(10);
const LAUNCHD_RECOVERY_BUDGET: Duration = Duration::from_secs(15);
const GUARDIAN_HANDSHAKE_BUDGET: Duration = Duration::from_secs(5);
const GUARDIAN_EXIT_BUDGET: Duration = Duration::from_secs(2);
const GUARDIAN_MAX_LIFETIME: Duration = Duration::from_secs(300);
const GUARDIAN_PARENT_FD: i32 = 198;
const GUARDIAN_LOCK_FD: i32 = 199;
const BOOTSTRAP_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];

#[derive(Debug, Clone)]
struct ServicePaths {
    instance: InstanceId,
    home: PathBuf,
    config_dir: PathBuf,
    /// The binary whose bytes become the installed runtime generation. For a
    /// normal install this is the executing `current_exe`; for an internal
    /// dev-rollback install from a pinned older PROD payload it is that
    /// payload. Generation preparation, no-op comparison, and expected
    /// health generation all derive from this identity.
    source_binary: PathBuf,
    /// The binary that owns this service transaction and its guardian child.
    /// Always the executing current orchestrator (never the install payload),
    /// so guardian recovery and lifecycle code stay on the current runtime
    /// even when the installed generation is older.
    orchestrator_binary: PathBuf,
    /// Compatibility identity for an explicitly supplied pre-v0.4.3
    /// payload whose `/health` response predates `runtime_generation`.
    /// Normal installs always keep this `None` and require exact generation
    /// proof. Only the internal rollback payload path may populate it.
    legacy_health_version: Option<String>,
    runtime_root: PathBuf,
    generations_dir: PathBuf,
    current_link: PathBuf,
    current_binary: PathBuf,
    applications_dir: PathBuf,
    stable_app_bundle: PathBuf,
    stable_app_executable: PathBuf,
    service_label: String,
    watchdog_label: String,
    health_watchdog_label: String,
    port: u16,
    plist: PathBuf,
    watchdog_plist: PathBuf,
    health_watchdog_plist: PathBuf,
    backups_dir: PathBuf,
    guardians_dir: PathBuf,
    extension_socket: PathBuf,
    herdr_socket: PathBuf,
    log_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceKind {
    Missing,
    Rust,
    Node,
    Other,
}

fn service_kind_name(kind: &ServiceKind) -> &'static str {
    match kind {
        ServiceKind::Missing => "missing",
        ServiceKind::Rust => "rust",
        ServiceKind::Node => "node",
        ServiceKind::Other => "other",
    }
}

#[derive(Debug, Clone)]
struct ServiceDescriptor {
    kind: ServiceKind,
    env: BTreeMap<String, String>,
    /// Versioned layout resolved from `ProgramArguments` plus (when present)
    /// the plist layout marker. `None` means the plist is not a supported
    /// herdr-mcp Rust service shape.
    layout: Option<ServiceLayout>,
}

#[derive(Debug, Clone)]
struct PreparedGeneration {
    generation_id: String,
    sha256: String,
    binary: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GenerationGcReport {
    retained: Vec<String>,
    pruned: Vec<String>,
}

#[derive(Debug)]
struct RollbackState {
    server_plist: Option<Vec<u8>>,
    server_was_loaded: bool,
    watchdog_plist: Option<Vec<u8>>,
    watchdog_was_loaded: bool,
    previous_current: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardianMode {
    Install,
    Rollback,
}

impl GuardianMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Rollback => "rollback",
        }
    }

    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "install" => Ok(Self::Install),
            "rollback" => Ok(Self::Rollback),
            _ => Err(format!("invalid guardian mode {value}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GuardianRecord {
    transaction_id: String,
    mode: GuardianMode,
    state: String,
    parent_pid: u32,
    created_at: i64,
    rollback_id: Option<String>,
    candidate_generation_id: Option<String>,
    server_plist_backup: Option<String>,
    watchdog_plist_backup: Option<String>,
    previous_current_target: Option<String>,
    server_was_loaded: bool,
    watchdog_was_loaded: bool,
    detail: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum GuardianDecision {
    Exit(&'static str),
    Recover,
    Refuse(String),
}

struct GuardianHandle {
    paths: ServicePaths,
    transaction_id: String,
    signal: Option<File>,
    child: Child,
}

pub(super) fn acquire_mutation_lock() -> Result<ServiceMutationLease, String> {
    let paths = ServicePaths::discover()?;
    ServiceMutationLease::acquire(&paths.config_dir)
}

pub(super) fn run(command: ServiceCommand) -> Result<ExitCode, String> {
    run_with_optional_mutation_lock(command, None)
}

pub(super) fn run_with_mutation_lock(
    command: ServiceCommand,
    mutation_lock: &ServiceMutationLease,
) -> Result<ExitCode, String> {
    run_with_optional_mutation_lock(command, Some(mutation_lock))
}

fn run_with_optional_mutation_lock(
    command: ServiceCommand,
    external_mutation_lock: Option<&ServiceMutationLease>,
) -> Result<ExitCode, String> {
    if service_command_requires_independent_process(&command)
        && env::var_os("HERDR_MCP_EXEC_ID").is_some()
    {
        return Err(
            "service mutations cannot run inside a managed herdr_exec session; run the command from an independent terminal so restarting dev.herdr-mcp.server cannot terminate its own upgrade transaction"
                .to_owned(),
        );
    }
    let paths = ServicePaths::discover()?;
    let owned_mutation_lock =
        if service_command_requires_mutation_lock(&command) && external_mutation_lock.is_none() {
            Some(ServiceMutationLease::acquire(&paths.config_dir)?)
        } else {
            None
        };
    let mutation_lock = external_mutation_lock.or(owned_mutation_lock.as_ref());
    if let Some(lease) = mutation_lock {
        app_tx::recover_unfinished_app_transaction_if_needed(
            &paths,
            lease,
            &app_tx::RealAppTransactionOps,
        )?;
    }
    let result = match command {
        ServiceCommand::Install { adopt_node } => install_with_post_commit(
            &paths,
            adopt_node,
            mutation_lock
                .as_ref()
                .expect("install must hold the service mutation lock"),
        )?,
        ServiceCommand::Status => status(&paths)?,
        ServiceCommand::Start => start(&paths)?,
        ServiceCommand::Stop => stop(&paths)?,
        ServiceCommand::Restart => restart(&paths)?,
        ServiceCommand::Rollback => rollback(
            &paths,
            mutation_lock
                .as_ref()
                .expect("rollback must hold the service mutation lock"),
        )?,
        ServiceCommand::Uninstall => {
            crate::update_scheduler::arm_service_uninstall_fence()?;
            let scheduler = crate::update_scheduler::remove_before_service_uninstall_checked()?;
            let mut result = uninstall(&paths)?;
            if let Some(object) = result.as_object_mut() {
                object.insert("auto_update_scheduler".to_owned(), scheduler);
            }
            result
        }
        ServiceCommand::Guardian {
            transaction_id,
            parent_pid,
        } => guardian(&paths, &transaction_id, parent_pid)?,
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&result)
            .map_err(|error| format!("cannot encode service result: {error}"))?
    );
    Ok(if result.get("ok").and_then(Value::as_bool) == Some(true) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// Run one install command against an already-discovered paths set and
/// return the raw result value without printing it. This is the single
/// shared install implementation for the public `service install` path and
/// the internal dev-rollback install-from-payload path: preflight fences,
/// identity capture, the service commit, and the fail-fast post-commit
/// sequence (product identity persistence, update-uninstall fence clearing,
/// checked auto-update scheduler setup) with rollback/uninstall compensation
/// and integration restore all stay here, in current orchestrator code.
fn install_with_post_commit(
    paths: &ServicePaths,
    adopt_node: bool,
    mutation_lock: &ServiceMutationLease,
) -> Result<Value, String> {
    app_tx::recover_unfinished_app_transaction_if_needed(
        paths,
        mutation_lock,
        &app_tx::RealAppTransactionOps,
    )?;
    let trigger = crate::qualification::generation_trigger("service_install");
    crate::qualification::ensure_generation_change_allowed_in(&paths.config_dir, &trigger)?;
    crate::update_scheduler::preflight_service_install_fence()?;
    crate::product_lifecycle::preflight_installation_identity()?;
    // Capture the exact prior integration state (identity marker,
    // service-uninstall fence, auto-update scheduler) before the
    // service commit so a failed post-commit step can restore it.
    let identity_prior = crate::product_lifecycle::capture_installation_identity()?;
    let integration_prior = crate::update_scheduler::InstallIntegrationSnapshot::capture()?;
    let mut result = install(paths, adopt_node, mutation_lock)?;
    if result.get("ok").and_then(Value::as_bool) != Some(true) {
        // Defensive parity with the historical result shape: a
        // failed install reports one aggregated failure instead of
        // running post-commit steps against an uncommitted service.
        if let Some(object) = result.as_object_mut() {
            object.insert(
                "product_installation_identity".to_owned(),
                json!({ "ok": false, "skipped": "service_install_failed" }),
            );
        }
        return Ok(result);
    }
    // Post-commit steps are fail-fast: product identity persistence,
    // update-uninstall fence clearing, then checked auto-update
    // scheduler setup. Any failure is propagated (never silently
    // swallowed) and, when the install actually changed the service,
    // the committed service change is compensated via rollback or
    // uninstall before the original error is returned, then the
    // pre-install integration state is restored.
    let scheduler = install_post_commit(
        &result,
        crate::product_lifecycle::record_installation_identity,
        crate::update_scheduler::clear_service_uninstall_fence,
        || {
            let value = crate::update_scheduler::reconcile_after_service_install();
            if value.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(value)
            } else {
                Err(value
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("auto-update scheduler setup failed")
                    .to_owned())
            }
        },
        || {
            let code = rollback(paths, mutation_lock)?;
            if code.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err("service rollback returned failure".to_owned())
            }
        },
        || {
            let code = uninstall(paths)?;
            if code.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err("service uninstall returned failure".to_owned())
            }
        },
        || {
            integration_prior.restore(|| {
                crate::product_lifecycle::restore_installation_identity(identity_prior.as_deref())
            })
        },
    )?;
    if let Some(object) = result.as_object_mut() {
        object.insert(
            "product_installation_identity".to_owned(),
            json!({"ok": true, "recorded": true}),
        );
        object.insert("auto_update_scheduler".to_owned(), scheduler);
    }
    Ok(result)
}

/// Internal install-from-payload seam used by `dev rollback`: the current
/// orchestrator owns the whole service lifecycle transaction while the
/// installed generation bytes come from an explicit pinned payload path.
/// The independent-process fence is mirrored here so this internal path can
/// never run from a managed herdr_exec session, and no service result JSON
/// is printed so the dev command's stdout stays a single dev JSON document.
pub(super) fn run_install_from_payload(
    adopt_node: bool,
    payload_binary: &Path,
    mutation_lock: &ServiceMutationLease,
) -> Result<ExitCode, String> {
    if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
        return Err(
            "service mutations cannot run inside a managed herdr_exec session; run the command from an independent terminal so restarting dev.herdr-mcp.server cannot terminate its own upgrade transaction"
                .to_owned(),
        );
    }
    let paths = ServicePaths::discover_with_payload(payload_binary)?;
    let result = install_with_post_commit(&paths, adopt_node, mutation_lock)?;
    Ok(if result.get("ok").and_then(Value::as_bool) == Some(true) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn service_command_requires_independent_process(command: &ServiceCommand) -> bool {
    !matches!(command, ServiceCommand::Status)
}

fn service_command_requires_mutation_lock(command: &ServiceCommand) -> bool {
    !matches!(
        command,
        ServiceCommand::Status | ServiceCommand::Guardian { .. }
    )
}

fn resolved_current_executable() -> Result<PathBuf, String> {
    let executable = env::current_exe()
        .map_err(|error| format!("cannot locate current herdr-mcp binary: {error}"))?;
    resolve_executable_path(&executable)
}

fn resolve_executable_path(executable: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(executable).map_err(|error| {
        format!(
            "cannot resolve current herdr-mcp executable {}: {error}",
            executable.display()
        )
    })
}

pub(crate) use app_tx::first_grant::{
    grant_first_app, pending_first_app_bundle, should_pause_auto_update_for_pending_first_app,
};

impl ServicePaths {
    fn discover() -> Result<Self, String> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "cannot determine user home directory".to_owned())?;
        let runtime = RuntimePaths::discover()?;
        let source_binary = resolved_current_executable()?;
        let herdr_socket = runtime
            .herdr_socket
            .ok_or_else(|| "service manager requires a Herdr Unix socket path".to_owned())?;
        Ok(Self::for_values(
            runtime.instance,
            home,
            runtime.config_dir,
            source_binary.clone(),
            source_binary,
            herdr_socket,
        ))
    }

    fn discover_for_app_recovery() -> Result<Self, String> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "cannot determine user home directory".to_owned())?;
        let runtime = RuntimePaths::discover()?;
        let source_binary = resolved_current_executable()?;
        let herdr_socket = runtime
            .herdr_socket
            .unwrap_or_else(|| runtime.config_dir.join("herdr.sock"));
        Ok(Self::for_values(
            runtime.instance,
            home,
            runtime.config_dir,
            source_binary.clone(),
            source_binary,
            herdr_socket,
        ))
    }

    /// Discover paths with an explicit install payload distinct from the
    /// executing orchestrator. The orchestrator (guardian/lifecycle owner)
    /// stays the current executable; `source_binary` becomes the supplied
    /// payload whose bytes are installed as the new generation.
    fn discover_with_payload(payload_binary: &Path) -> Result<Self, String> {
        let metadata = fs::symlink_metadata(payload_binary).map_err(|error| {
            format!(
                "cannot inspect install payload {}: {error}",
                payload_binary.display()
            )
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "install payload must be a regular non-symlink file: {}",
                payload_binary.display()
            ));
        }
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(format!(
                "install payload is not executable: {}",
                payload_binary.display()
            ));
        }
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "cannot determine user home directory".to_owned())?;
        let runtime = RuntimePaths::discover()?;
        let orchestrator_binary = resolved_current_executable()?;
        let legacy_health_version = legacy_health_version_for_payload(payload_binary)?;
        let herdr_socket = runtime
            .herdr_socket
            .ok_or_else(|| "service manager requires a Herdr Unix socket path".to_owned())?;
        let mut paths = Self::for_values(
            runtime.instance,
            home,
            runtime.config_dir,
            payload_binary.to_path_buf(),
            orchestrator_binary,
            herdr_socket,
        );
        paths.legacy_health_version = legacy_health_version;
        Ok(paths)
    }

    #[allow(clippy::too_many_arguments)]
    fn for_values(
        instance: InstanceId,
        home: PathBuf,
        config_dir: PathBuf,
        source_binary: PathBuf,
        orchestrator_binary: PathBuf,
        herdr_socket: PathBuf,
    ) -> Self {
        let runtime_root = config_dir.join("runtime");
        let generations_dir = runtime_root.join("generations");
        let current_link = runtime_root.join("current");
        let current_binary = current_link.join("herdr-mcp");
        let applications_dir = home.join("Applications");
        let stable_app_bundle = applications_dir.join(APP_BUNDLE_NAME);
        let stable_app_executable = stable_app_bundle
            .join("Contents")
            .join("MacOS")
            .join(APP_EXECUTABLE_NAME);
        let service_label = instance.service_label();
        let watchdog_label = instance.watchdog_label();
        let health_watchdog_label = instance.health_watchdog_label();
        let port = instance.default_port();
        Self {
            plist: home
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{service_label}.plist")),
            watchdog_plist: home
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{watchdog_label}.plist")),
            health_watchdog_plist: home
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{health_watchdog_label}.plist")),
            backups_dir: config_dir.join("backups"),
            guardians_dir: config_dir.join("guardians"),
            extension_socket: config_dir.join("extension.sock"),
            log_path: config_dir.join("server.log"),
            instance,
            home,
            config_dir,
            source_binary,
            orchestrator_binary,
            legacy_health_version: None,
            runtime_root,
            generations_dir,
            current_link,
            current_binary,
            applications_dir,
            stable_app_bundle,
            stable_app_executable,
            service_label,
            watchdog_label,
            health_watchdog_label,
            port,
            herdr_socket,
        }
    }

    fn generation_dir(&self, generation_id: &str) -> PathBuf {
        self.generations_dir.join(generation_id)
    }

    fn generation_app_bundle(&self, generation_id: &str) -> PathBuf {
        self.generation_dir(generation_id).join(APP_BUNDLE_NAME)
    }

    fn generation_app_executable(&self, generation_id: &str) -> PathBuf {
        self.generation_app_bundle(generation_id)
            .join("Contents")
            .join("MacOS")
            .join(APP_EXECUTABLE_NAME)
    }
}

impl GuardianHandle {
    fn finish(&mut self, state: &str, detail: &str) -> Result<(), String> {
        if !transition_guardian_state(
            &self.paths,
            &self.transaction_id,
            &["watching"],
            state,
            Some(detail),
        )? {
            return Err(format!(
                "guardian transaction {} was no longer watching during settlement",
                self.transaction_id
            ));
        }
        self.signal.take();
        let deadline = Instant::now() + GUARDIAN_EXIT_BUDGET;
        loop {
            if self
                .child
                .try_wait()
                .map_err(|error| format!("cannot inspect guardian child: {error}"))?
                .is_some()
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                terminate_guardian_child(&mut self.child)?;
                return Err(
                    "guardian child required forced termination after transaction settlement"
                        .to_owned(),
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn valid_guardian_transaction_id(value: &str) -> bool {
    (12..=96).contains(&value.len())
        && value.starts_with("gtx-")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn new_guardian_transaction_id() -> Result<String, String> {
    let random = secure_token_hex()?;
    Ok(format!(
        "gtx-{}-{}-{}",
        now_ms_i64(),
        std::process::id(),
        &random[..12]
    ))
}

fn guardian_dir(paths: &ServicePaths, transaction_id: &str) -> Result<PathBuf, String> {
    if !valid_guardian_transaction_id(transaction_id) {
        return Err("invalid guardian transaction id".to_owned());
    }
    Ok(paths.guardians_dir.join(transaction_id))
}

fn guardian_record_path(paths: &ServicePaths, transaction_id: &str) -> Result<PathBuf, String> {
    Ok(guardian_dir(paths, transaction_id)?.join("transaction.json"))
}

fn guardian_binary_path(paths: &ServicePaths, transaction_id: &str) -> Result<PathBuf, String> {
    Ok(guardian_dir(paths, transaction_id)?.join("guardian-herdr-mcp"))
}

fn guardian_log_path(paths: &ServicePaths, transaction_id: &str) -> Result<PathBuf, String> {
    Ok(guardian_dir(paths, transaction_id)?.join("guardian.log"))
}

fn guardian_state_lock_path(paths: &ServicePaths, transaction_id: &str) -> Result<PathBuf, String> {
    Ok(guardian_dir(paths, transaction_id)?.join("transaction.lock"))
}

fn guardian_record_value(record: &GuardianRecord) -> Value {
    json!({
        "schema_version": 1,
        "transaction_id": record.transaction_id,
        "mode": record.mode.as_str(),
        "state": record.state,
        "parent_pid": record.parent_pid,
        "created_at": record.created_at,
        "rollback_id": record.rollback_id,
        "candidate_generation_id": record.candidate_generation_id,
        "server_plist_backup": record.server_plist_backup,
        "watchdog_plist_backup": record.watchdog_plist_backup,
        "previous_current_target": record.previous_current_target,
        "server_was_loaded": record.server_was_loaded,
        "watchdog_was_loaded": record.watchdog_was_loaded,
        "detail": record.detail,
    })
}

fn decode_guardian_record(value: &Value) -> Result<GuardianRecord, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "guardian transaction must be a JSON object".to_owned())?;
    let allowed = [
        "schema_version",
        "transaction_id",
        "mode",
        "state",
        "parent_pid",
        "created_at",
        "rollback_id",
        "candidate_generation_id",
        "server_plist_backup",
        "watchdog_plist_backup",
        "previous_current_target",
        "server_was_loaded",
        "watchdog_was_loaded",
        "detail",
    ];
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("guardian transaction contains unknown field {key}"));
    }
    if object.get("schema_version").and_then(Value::as_u64) != Some(1) {
        return Err("guardian transaction schema_version must be 1".to_owned());
    }
    let required_string = |key: &str| -> Result<String, String> {
        let value = object
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("guardian transaction {key} must be a string"))?;
        if value.len() > 4096 {
            return Err(format!("guardian transaction {key} is too long"));
        }
        Ok(value.to_owned())
    };
    let optional_string = |key: &str| -> Result<Option<String>, String> {
        match object.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) if value.len() <= 4096 => Ok(Some(value.clone())),
            _ => Err(format!(
                "guardian transaction {key} must be null or a bounded string"
            )),
        }
    };
    let transaction_id = required_string("transaction_id")?;
    if !valid_guardian_transaction_id(&transaction_id) {
        return Err("guardian transaction id is invalid".to_owned());
    }
    let mode = GuardianMode::parse(&required_string("mode")?)?;
    let state = required_string("state")?;
    if !matches!(
        state.as_str(),
        "armed"
            | "watching"
            | "committed"
            | "parent_recovered"
            | "aborted"
            | "recovering"
            | "recovered"
            | "recovery_failed"
            | "expired_parent_alive"
            | "observed_committed"
            | "observed_parent_recovered"
    ) {
        return Err(format!("guardian transaction state {state} is invalid"));
    }
    let parent_pid = object
        .get("parent_pid")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| "guardian transaction parent_pid is invalid".to_owned())?;
    let created_at = object
        .get("created_at")
        .and_then(Value::as_i64)
        .ok_or_else(|| "guardian transaction created_at is invalid".to_owned())?;
    let server_was_loaded = object
        .get("server_was_loaded")
        .and_then(Value::as_bool)
        .ok_or_else(|| "guardian transaction server_was_loaded is invalid".to_owned())?;
    let watchdog_was_loaded = object
        .get("watchdog_was_loaded")
        .and_then(Value::as_bool)
        .ok_or_else(|| "guardian transaction watchdog_was_loaded is invalid".to_owned())?;
    Ok(GuardianRecord {
        transaction_id,
        mode,
        state,
        parent_pid,
        created_at,
        rollback_id: optional_string("rollback_id")?,
        candidate_generation_id: optional_string("candidate_generation_id")?,
        server_plist_backup: optional_string("server_plist_backup")?,
        watchdog_plist_backup: optional_string("watchdog_plist_backup")?,
        previous_current_target: optional_string("previous_current_target")?,
        server_was_loaded,
        watchdog_was_loaded,
        detail: optional_string("detail")?,
    })
}

fn write_guardian_record(paths: &ServicePaths, record: &GuardianRecord) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(&guardian_record_value(record))
        .map_err(|error| format!("cannot encode guardian transaction: {error}"))?;
    atomic_write_fsynced(
        &guardian_record_path(paths, &record.transaction_id)?,
        &bytes,
        0o600,
    )
}

fn read_guardian_record(
    paths: &ServicePaths,
    transaction_id: &str,
) -> Result<GuardianRecord, String> {
    let bytes = read_optional_bounded(&guardian_record_path(paths, transaction_id)?, 64 * 1024)?
        .ok_or_else(|| format!("guardian transaction {transaction_id} is missing"))?;
    let value = serde_json::from_slice::<Value>(&bytes)
        .map_err(|error| format!("cannot parse guardian transaction: {error}"))?;
    decode_guardian_record(&value)
}

fn with_guardian_state_lock<T, F>(
    paths: &ServicePaths,
    transaction_id: &str,
    operation: F,
) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    let lock_path = guardian_state_lock_path(paths, transaction_id)?;
    if let Ok(metadata) = fs::symlink_metadata(&lock_path)
        && metadata.file_type().is_symlink()
    {
        return Err("guardian transaction lock must not be a symlink".to_owned());
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|error| format!("cannot open guardian transaction lock: {error}"))?;
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot secure guardian transaction lock: {error}"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!(
            "cannot lock guardian transaction: {}",
            std::io::Error::last_os_error()
        ));
    }
    let result = operation();
    let unlock = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
    if unlock != 0 && result.is_ok() {
        return Err(format!(
            "cannot unlock guardian transaction: {}",
            std::io::Error::last_os_error()
        ));
    }
    result
}

fn transition_guardian_state(
    paths: &ServicePaths,
    transaction_id: &str,
    expected: &[&str],
    state: &str,
    detail: Option<&str>,
) -> Result<bool, String> {
    with_guardian_state_lock(paths, transaction_id, || {
        let mut record = read_guardian_record(paths, transaction_id)?;
        if !expected.contains(&record.state.as_str()) {
            return Ok(false);
        }
        record.state = state.to_owned();
        record.detail = detail.map(|value| value.chars().take(512).collect());
        write_guardian_record(paths, &record)?;
        Ok(true)
    })
}

fn update_guardian_state(
    paths: &ServicePaths,
    transaction_id: &str,
    state: &str,
    detail: Option<&str>,
) -> Result<(), String> {
    with_guardian_state_lock(paths, transaction_id, || {
        let mut record = read_guardian_record(paths, transaction_id)?;
        record.state = state.to_owned();
        record.detail = detail.map(|value| value.chars().take(512).collect());
        write_guardian_record(paths, &record)
    })
}

fn terminate_guardian_child(child: &mut Child) -> Result<(), String> {
    if child
        .try_wait()
        .map_err(|error| format!("cannot inspect guardian child: {error}"))?
        .is_some()
    {
        return Ok(());
    }
    if let Err(error) = child.kill() {
        if child
            .try_wait()
            .map_err(|wait_error| {
                format!(
                    "cannot terminate guardian child: {error}; cannot inspect raced exit: {wait_error}"
                )
            })?
            .is_some()
        {
            return Ok(());
        }
        return Err(format!("cannot terminate guardian child: {error}"));
    }
    child
        .wait()
        .map_err(|error| format!("cannot reap terminated guardian child: {error}"))?;
    Ok(())
}

fn abort_guardian_startup(
    paths: &ServicePaths,
    transaction_id: &str,
    child: &mut Child,
    write_signal: &mut Option<File>,
    detail: &str,
) -> Result<(), String> {
    let state_fence = match transition_guardian_state(
        paths,
        transaction_id,
        &["armed", "watching"],
        "aborted",
        Some(detail),
    ) {
        Ok(true) => Ok(()),
        Ok(false) => match read_guardian_record(paths, transaction_id) {
            Ok(current) if current.state == "aborted" => Ok(()),
            Ok(current) => Err(format!(
                "guardian startup abort found unexpected transaction state {}",
                current.state
            )),
            Err(error) => Err(format!(
                "guardian startup abort could not read transaction after lost state race: {error}"
            )),
        },
        Err(error) => Err(format!(
            "guardian startup abort could not fence transaction state: {error}"
        )),
    };
    let child_termination = terminate_guardian_child(child);
    if child_termination.is_ok() {
        write_signal.take();
    } else if let Some(signal) = write_signal.take() {
        // Do not deliver POLLHUP while a child that could not be reaped may
        // still be running. The CLI error path exits shortly afterward.
        std::mem::forget(signal);
    }
    match (state_fence, child_termination) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(state_error), Ok(())) => Err(state_error),
        (Ok(()), Err(child_error)) => Err(child_error),
        (Err(state_error), Err(child_error)) => Err(format!(
            "{state_error}; guardian child termination also failed: {child_error}"
        )),
    }
}

fn guardian_pipe() -> Result<(File, File), String> {
    let mut fds = [0_i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(format!(
            "cannot create guardian parent pipe: {}",
            std::io::Error::last_os_error()
        ));
    }
    let read = unsafe { File::from_raw_fd(fds[0]) };
    let write = unsafe { File::from_raw_fd(fds[1]) };
    Ok((read, write))
}

fn arm_guardian(
    paths: &ServicePaths,
    mutation_lock: &ServiceMutationLease,
    mut record: GuardianRecord,
) -> Result<GuardianHandle, String> {
    ensure_secure_dir(&paths.guardians_dir)?;
    let directory = guardian_dir(paths, &record.transaction_id)?;
    fs::create_dir(&directory).map_err(|error| {
        format!(
            "cannot create guardian transaction directory {}: {error}",
            directory.display()
        )
    })?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("cannot secure guardian transaction directory: {error}"))?;
    record.state = "armed".to_owned();
    record.detail = Some("guardian snapshot persisted before service mutation".to_owned());
    write_guardian_record(paths, &record)?;

    let binary = guardian_binary_path(paths, &record.transaction_id)?;
    atomic_copy_executable(&paths.orchestrator_binary, &binary)?;
    let log_path = guardian_log_path(paths, &record.transaction_id)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .map_err(|error| format!("cannot open guardian log: {error}"))?;
    fs::set_permissions(&log_path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot secure guardian log: {error}"))?;
    let stderr = log
        .try_clone()
        .map_err(|error| format!("cannot clone guardian log handle: {error}"))?;
    let (read_signal, write_signal) = guardian_pipe()?;
    let read_fd = read_signal.as_raw_fd();
    let write_fd = write_signal.as_raw_fd();
    let lock_fd = mutation_lock.fd();
    if [read_fd, write_fd, lock_fd]
        .iter()
        .any(|fd| matches!(*fd, GUARDIAN_PARENT_FD | GUARDIAN_LOCK_FD))
    {
        return Err("guardian reserved file descriptor collision".to_owned());
    }

    let mut command = Command::new(&binary);
    command
        .args([
            "service",
            "__guardian",
            "--transaction",
            &record.transaction_id,
            "--parent-pid",
            &record.parent_pid.to_string(),
        ])
        .env_clear()
        .env("HOME", &paths.home)
        .env("HERDR_MCP_CONFIG_DIR", &paths.config_dir)
        .env("HERDR_SOCKET_PATH", &paths.herdr_socket)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    if let Some(name) = paths.instance.name() {
        command.env("HERDR_MCP_INSTANCE", name);
    }
    if let Some(path) = env::var_os("PATH") {
        command.env("PATH", path);
    }
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(read_fd, GUARDIAN_PARENT_FD) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::dup2(lock_fd, GUARDIAN_LOCK_FD) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(write_fd);
            libc::close(read_fd);
            libc::close(lock_fd);
            Ok(())
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = transition_guardian_state(
                paths,
                &record.transaction_id,
                &["armed"],
                "aborted",
                Some("guardian child could not start"),
            );
            return Err(format!("cannot start service guardian: {error}"));
        }
    };
    drop(read_signal);

    let mut write_signal = Some(write_signal);
    let deadline = Instant::now() + GUARDIAN_HANDSHAKE_BUDGET;
    loop {
        let current = match read_guardian_record(paths, &record.transaction_id) {
            Ok(current) => current,
            Err(error) => {
                let cleanup = abort_guardian_startup(
                    paths,
                    &record.transaction_id,
                    &mut child,
                    &mut write_signal,
                    "guardian transaction became unreadable during handshake",
                );
                return Err(match cleanup {
                    Ok(()) => format!("cannot read guardian handshake state: {error}"),
                    Err(cleanup_error) => format!(
                        "cannot read guardian handshake state: {error}; startup cleanup failed: {cleanup_error}"
                    ),
                });
            }
        };
        if current.state == "watching" {
            return Ok(GuardianHandle {
                paths: paths.clone(),
                transaction_id: record.transaction_id,
                signal: write_signal.take(),
                child,
            });
        }
        let child_status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => {
                let cleanup = abort_guardian_startup(
                    paths,
                    &record.transaction_id,
                    &mut child,
                    &mut write_signal,
                    "guardian child status became unreadable during handshake",
                );
                return Err(match cleanup {
                    Ok(()) => format!("cannot inspect guardian startup: {error}"),
                    Err(cleanup_error) => format!(
                        "cannot inspect guardian startup: {error}; startup cleanup failed: {cleanup_error}"
                    ),
                });
            }
        };
        if let Some(status) = child_status {
            let cleanup = abort_guardian_startup(
                paths,
                &record.transaction_id,
                &mut child,
                &mut write_signal,
                "guardian child exited before handshake",
            );
            return Err(match cleanup {
                Ok(()) => format!("service guardian exited before handshake with {status}"),
                Err(cleanup_error) => format!(
                    "service guardian exited before handshake with {status}; startup cleanup failed: {cleanup_error}"
                ),
            });
        }
        if Instant::now() >= deadline {
            let cleanup = abort_guardian_startup(
                paths,
                &record.transaction_id,
                &mut child,
                &mut write_signal,
                "guardian child handshake timed out",
            );
            return Err(match cleanup {
                Ok(()) => format!(
                    "service guardian did not confirm watching state within {GUARDIAN_HANDSHAKE_BUDGET:?}"
                ),
                Err(cleanup_error) => format!(
                    "service guardian did not confirm watching state within {GUARDIAN_HANDSHAKE_BUDGET:?}; startup cleanup failed: {cleanup_error}"
                ),
            });
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn guardian_fd_is_open(fd: i32) -> bool {
    (unsafe { libc::fcntl(fd, libc::F_GETFD) }) != -1
}

fn set_guardian_fd_cloexec(fd: i32) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(format!(
            "cannot read guardian fd {fd} flags: {}",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(format!(
            "cannot mark guardian fd {fd} close-on-exec: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn wait_for_guardian_parent_signal(fd: i32, budget: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + budget;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        let remaining = deadline.saturating_duration_since(now);
        let timeout = remaining.min(Duration::from_millis(250)).as_millis() as i32;
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        let result = unsafe { libc::poll(&mut pollfd, 1, timeout) };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("guardian parent pipe poll failed: {error}"));
        }
        if result == 0 {
            continue;
        }
        if pollfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            return Ok(true);
        }
        if pollfd.revents & libc::POLLIN != 0 {
            let mut byte = [0_u8; 1];
            let read = unsafe { libc::read(fd, byte.as_mut_ptr().cast(), 1) };
            if read == 0 {
                return Ok(true);
            }
            if read < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(format!("guardian parent pipe read failed: {error}"));
                }
            }
        }
    }
}

fn guardian_decision(
    record: &GuardianRecord,
    rollback: Option<&ServiceRollbackRecord>,
    active: Option<&RuntimeGenerationRecord>,
) -> GuardianDecision {
    match record.state.as_str() {
        "committed" | "observed_committed" => return GuardianDecision::Exit("committed"),
        "parent_recovered" | "observed_parent_recovered" | "recovered" => {
            return GuardianDecision::Exit("parent_recovered");
        }
        "aborted" => return GuardianDecision::Exit("aborted"),
        "armed" | "watching" => {}
        other => {
            return GuardianDecision::Refuse(format!(
                "guardian refuses parent-exit recovery from transaction state {other}"
            ));
        }
    }
    match record.mode {
        GuardianMode::Install => {
            let candidate_active = active.map(|generation| generation.generation_id.as_str())
                == record.candidate_generation_id.as_deref();
            if let Some(rollback_id) = record.rollback_id.as_deref() {
                let Some(rollback) = rollback else {
                    return GuardianDecision::Refuse(format!(
                        "guardian install rollback {rollback_id} is missing"
                    ));
                };
                if rollback.rollback_id != rollback_id {
                    return GuardianDecision::Refuse(
                        "guardian install rollback identity mismatch".to_owned(),
                    );
                }
                match rollback.state.as_str() {
                    "ready" if candidate_active => GuardianDecision::Exit("committed"),
                    "ready" => GuardianDecision::Refuse(
                        "guardian install found ready rollback without active candidate generation"
                            .to_owned(),
                    ),
                    "auto_rolled_back" | "aborted" if !candidate_active => {
                        GuardianDecision::Exit("parent_recovered")
                    }
                    "auto_rolled_back" | "aborted" => GuardianDecision::Refuse(
                        "guardian install found recovered rollback while candidate is still active"
                            .to_owned(),
                    ),
                    "prepared" | "rollback_failed" if !candidate_active => {
                        GuardianDecision::Recover
                    }
                    "prepared" | "rollback_failed" => GuardianDecision::Refuse(
                        "guardian install found uncommitted rollback state with active candidate generation"
                            .to_owned(),
                    ),
                    other => GuardianDecision::Refuse(format!(
                        "guardian install refuses rollback state {other}"
                    )),
                }
            } else if candidate_active {
                GuardianDecision::Exit("committed")
            } else {
                GuardianDecision::Recover
            }
        }
        GuardianMode::Rollback => {
            let Some(rollback_id) = record.rollback_id.as_deref() else {
                return GuardianDecision::Refuse(
                    "guardian rollback transaction is missing rollback identity".to_owned(),
                );
            };
            let Some(rollback) = rollback else {
                return GuardianDecision::Refuse(format!(
                    "guardian rollback {rollback_id} is missing"
                ));
            };
            if rollback.rollback_id != rollback_id {
                return GuardianDecision::Refuse("guardian rollback identity mismatch".to_owned());
            }
            let candidate_active = active.map(|generation| generation.generation_id.as_str())
                == record.candidate_generation_id.as_deref();
            match rollback.state.as_str() {
                "consumed" => {
                    let committed_active = if rollback.source_kind == "rust" {
                        let expected = rollback
                            .previous_current_target
                            .as_deref()
                            .and_then(|target| generation_id_from_target(Path::new(target)));
                        active.map(|generation| generation.generation_id.as_str()) == expected
                    } else {
                        active.is_none()
                    };
                    if committed_active {
                        GuardianDecision::Exit("committed")
                    } else {
                        GuardianDecision::Refuse(
                            "guardian rollback found consumed ledger with unexpected active generation"
                                .to_owned(),
                        )
                    }
                }
                "ready" if candidate_active => GuardianDecision::Exit("parent_recovered"),
                "ready" => GuardianDecision::Refuse(
                    "guardian rollback found ready ledger without the original active generation"
                        .to_owned(),
                ),
                "consuming" | "rollback_failed" if candidate_active => GuardianDecision::Recover,
                "consuming" | "rollback_failed" => GuardianDecision::Refuse(
                    "guardian rollback found unfinished ledger after active generation changed"
                        .to_owned(),
                ),
                other => GuardianDecision::Refuse(format!(
                    "guardian rollback refuses ledger state {other}"
                )),
            }
        }
    }
}

fn guardian_quiesce_label(label: &str) -> Result<(), String> {
    guardian_quiesce_with(
        || is_loaded(label),
        || wait_launchd_absent(label, LAUNCHD_RECOVERY_BUDGET),
        || request_bootout(label),
    )
}

fn guardian_quiesce_with<Loaded, Wait, Stop>(
    mut loaded: Loaded,
    mut wait: Wait,
    mut stop: Stop,
) -> Result<(), String>
where
    Loaded: FnMut() -> bool,
    Wait: FnMut() -> Result<(), String>,
    Stop: FnMut() -> Result<bool, String>,
{
    if !loaded() {
        return Ok(());
    }
    if wait().is_ok() {
        return Ok(());
    }
    if stop()? {
        wait()?;
    }
    Ok(())
}

fn guardian_restore_known_good(
    paths: &ServicePaths,
    record: &GuardianRecord,
) -> Result<(), String> {
    let server_bytes = record
        .server_plist_backup
        .as_deref()
        .map(|path| read_owned_backup(paths, path))
        .transpose()?;
    let server = describe_service(server_bytes.as_deref(), paths)?;
    if server_bytes.is_some() && !matches!(server.kind, ServiceKind::Rust | ServiceKind::Node) {
        return Err("guardian server backup is not an owned Rust/Node service".to_owned());
    }
    if record.server_was_loaded && server_bytes.is_none() {
        return Err("guardian expected a loaded server but has no server backup".to_owned());
    }
    let watchdog_bytes = record
        .watchdog_plist_backup
        .as_deref()
        .map(|path| read_owned_backup(paths, path))
        .transpose()?;
    if watchdog_bytes.is_some() && !watchdog_is_legacy_owned(watchdog_bytes.as_deref())? {
        return Err("guardian watchdog backup is not legacy herdr-mcp watchdog".to_owned());
    }
    if record.watchdog_was_loaded && watchdog_bytes.is_none() {
        return Err("guardian expected a loaded watchdog but has no watchdog backup".to_owned());
    }
    let previous_target = record.previous_current_target.as_deref().map(PathBuf::from);
    if previous_target
        .as_deref()
        .is_some_and(|target| !is_owned_generation_target(target))
    {
        return Err("guardian previous runtime/current target is not managed".to_owned());
    }

    guardian_quiesce_label(&paths.watchdog_label)?;
    guardian_quiesce_label(&paths.service_label)?;
    match server_bytes.as_deref() {
        Some(bytes) => atomic_write_fsynced(&paths.plist, bytes, 0o600)?,
        None => remove_regular_file(&paths.plist)?,
    }
    restore_current(paths, previous_target.as_deref())?;
    match watchdog_bytes.as_deref() {
        Some(bytes) => atomic_write_fsynced(&paths.watchdog_plist, bytes, 0o600)?,
        None => remove_regular_file(&paths.watchdog_plist)?,
    }
    if record.server_was_loaded {
        bootstrap_with_retry(&paths.plist, &paths.service_label)?;
        wait_for_service_health(&server, paths.port, &paths.service_label)?;
    }
    if record.watchdog_was_loaded {
        bootstrap_with_retry(&paths.watchdog_plist, &paths.watchdog_label)?;
    }
    Ok(())
}

fn guardian_after_parent_exit(paths: &ServicePaths, transaction_id: &str) -> Result<Value, String> {
    let record = read_guardian_record(paths, transaction_id)?;
    let store = StateStore::open_in_dir(&paths.config_dir, "state")?;
    let rollback = record
        .rollback_id
        .as_deref()
        .map(|id| store.service_rollback_by_id(id))
        .transpose()?
        .flatten();
    let active = store.active_runtime_generation()?;
    match guardian_decision(&record, rollback.as_ref(), active.as_ref()) {
        GuardianDecision::Exit(reason) => {
            let state = if reason == "committed" {
                "observed_committed"
            } else if reason == "parent_recovered" {
                "observed_parent_recovered"
            } else {
                "aborted"
            };
            update_guardian_state(paths, transaction_id, state, Some(reason))?;
            Ok(json!({"ok": true, "guardian": state, "transaction_id": transaction_id}))
        }
        GuardianDecision::Refuse(reason) => Err(reason),
        GuardianDecision::Recover => {
            update_guardian_state(
                paths,
                transaction_id,
                "recovering",
                Some("parent signal closed before transaction settlement"),
            )?;
            guardian_restore_known_good(paths, &record)?;
            if let Some(rollback_id) = record.rollback_id.as_deref() {
                store.recover_service_rollback_after_guardian(
                    rollback_id,
                    record.mode.as_str(),
                    now_ms_i64(),
                )?;
            }
            store.record_service_event(
                "guardian",
                "recovered",
                record.candidate_generation_id.as_deref(),
                now_ms_i64(),
                Some(record.mode.as_str()),
            )?;
            update_guardian_state(
                paths,
                transaction_id,
                "recovered",
                Some("known-good service snapshot restored"),
            )?;
            Ok(json!({"ok": true, "guardian": "recovered", "transaction_id": transaction_id}))
        }
    }
}

fn guardian(paths: &ServicePaths, transaction_id: &str, parent_pid: u32) -> Result<Value, String> {
    if !guardian_fd_is_open(GUARDIAN_PARENT_FD) || !guardian_fd_is_open(GUARDIAN_LOCK_FD) {
        return Err(
            "guardian requires inherited parent-signal and mutation-lock descriptors".to_owned(),
        );
    }
    set_guardian_fd_cloexec(GUARDIAN_PARENT_FD)?;
    set_guardian_fd_cloexec(GUARDIAN_LOCK_FD)?;
    let record = read_guardian_record(paths, transaction_id)?;
    if record.transaction_id != transaction_id || record.parent_pid != parent_pid {
        return Err("guardian transaction identity does not match invocation".to_owned());
    }
    if record.state == "aborted" {
        return Ok(json!({"ok": true, "guardian": "aborted", "transaction_id": transaction_id}));
    }
    if record.state != "armed" {
        return Err(format!(
            "guardian expected armed transaction, found {}",
            record.state
        ));
    }
    if !transition_guardian_state(
        paths,
        transaction_id,
        &["armed"],
        "watching",
        Some("guardian handshake complete; waiting for parent settlement"),
    )? {
        let current = read_guardian_record(paths, transaction_id)?;
        if current.state == "aborted" {
            return Ok(json!({
                "ok": true,
                "guardian": "aborted",
                "transaction_id": transaction_id
            }));
        }
        return Err(format!(
            "guardian could not transition transaction from armed to watching; state is {}",
            current.state
        ));
    }
    let parent_closed = wait_for_guardian_parent_signal(GUARDIAN_PARENT_FD, GUARDIAN_MAX_LIFETIME)?;
    let result = if parent_closed {
        guardian_after_parent_exit(paths, transaction_id)
    } else {
        let _ = update_guardian_state(
            paths,
            transaction_id,
            "expired_parent_alive",
            Some(
                "guardian lifetime expired while parent signal remained open; no recovery attempted",
            ),
        );
        let _ = StateStore::open_in_dir(&paths.config_dir, "state").and_then(|store| {
            store.record_service_event(
                "guardian",
                "expired_parent_alive",
                record.candidate_generation_id.as_deref(),
                now_ms_i64(),
                Some(record.mode.as_str()),
            )
        });
        Ok(json!({
            "ok": true,
            "guardian": "expired_parent_alive",
            "transaction_id": transaction_id
        }))
    };
    if let Err(error) = &result {
        let _ = update_guardian_state(paths, transaction_id, "recovery_failed", Some(error));
        let _ = StateStore::open_in_dir(&paths.config_dir, "state").and_then(|store| {
            store.record_service_event(
                "guardian",
                "recovery_failed",
                record.candidate_generation_id.as_deref(),
                now_ms_i64(),
                Some(error),
            )
        });
    }
    let _ = remove_regular_file(&guardian_binary_path(paths, transaction_id)?);
    result
}

fn install(
    paths: &ServicePaths,
    adopt_node: bool,
    mutation_lock: &ServiceMutationLease,
) -> Result<Value, String> {
    crate::macos_permissions::preserve_or_install_broker(&paths.config_dir)?;
    let source_sha = file_sha256(&paths.source_binary)?;
    let expected_generation = format!("rust-{}", &source_sha[..16]);
    install_with_noop_checks(
        paths,
        adopt_node,
        mutation_lock,
        || is_loaded(&paths.service_label),
        || {
            health_once_for_identity(
                paths.port,
                Some(&expected_generation),
                paths.legacy_health_version.as_deref(),
                &paths.service_label,
            )
        },
    )
}

pub(crate) fn recover_app_transaction_on_host_start() -> Result<HostStartRecoveryAction, String> {
    let runtime = RuntimePaths::discover()?;
    let action = recover_app_transaction_on_host_start_for(&runtime.config_dir)?;
    if action == HostStartRecoveryAction::Proceed {
        let state_dir = runtime.effective_candidate_state_dir();
        if state_dir != runtime.config_dir {
            crate::updater::precheck_bridge_owner_takeover_paths(&runtime.config_dir, &state_dir)?;
        }
    }
    Ok(action)
}

fn recover_app_transaction_on_host_start_for(
    config_dir: &Path,
) -> Result<HostStartRecoveryAction, String> {
    let action = if !app_tx::has_active_app_transaction_file(config_dir)? {
        HostStartRecoveryAction::Proceed
    } else {
        let paths = ServicePaths::discover_for_app_recovery()?;
        let env_gen = env::var("HERDR_MCP_RUNTIME_GENERATION").ok();
        app_tx::recover_app_transaction_on_host_start_in(
            &paths,
            &app_tx::RealAppTransactionOps,
            u64::from(std::process::id()),
            env_gen.as_deref(),
        )?
    };
    if action == HostStartRecoveryAction::Proceed {
        crate::updater::precheck_bridge_owner_takeover_paths(config_dir, config_dir)?;
    }
    Ok(action)
}

pub(crate) fn stage_host_app_update(
    payload: &Path,
    version: &str,
) -> Result<StagedHostAppUpdate, String> {
    if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
        return Err("host updates require an independent process".to_owned());
    }
    let paths = ServicePaths::discover()?;
    crate::qualification::ensure_generation_change_allowed_in(
        &paths.config_dir,
        &crate::qualification::generation_trigger("service_install"),
    )?;
    app_tx::stage_app_bundle_update(&paths, payload, version, &app_tx::RealAppTransactionOps)
}

pub(crate) fn activate_staged_host_app_update(
    staged: StagedHostAppUpdate,
    mutation_lock: &ServiceMutationLease,
) -> Result<ExitCode, String> {
    if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
        staged.cleanup();
        return Err("host updates require an independent process".to_owned());
    }
    let paths = match ServicePaths::discover() {
        Ok(paths) => paths,
        Err(error) => {
            staged.cleanup();
            return Err(error);
        }
    };
    if let Err(error) = crate::qualification::ensure_generation_change_allowed_in(
        &paths.config_dir,
        &crate::qualification::generation_trigger("service_install"),
    ) {
        staged.cleanup();
        return Err(error);
    }
    app_tx::commit_staged_app_bundle_update(
        &paths,
        mutation_lock,
        staged,
        &app_tx::RealAppTransactionOps,
    )?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn activate_single_host_dev_payload(
    payload: &Path,
    payload_version: &str,
    expected_source_commit: Option<&str>,
    trigger: &str,
    mutation_lock: &ServiceMutationLease,
) -> Result<Value, String> {
    let mut paths = ServicePaths::discover()?;
    paths.source_binary = payload.to_path_buf();
    activate_single_host_dev_payload_with_ops(
        &paths,
        payload,
        payload_version,
        expected_source_commit,
        trigger,
        mutation_lock,
        &app_tx::RealAppTransactionOps,
    )
}

#[cfg_attr(not(test), allow(dead_code))]
fn activate_single_host_dev_payload_in(
    paths: &ServicePaths,
    payload: &Path,
    payload_version: &str,
    expected_source_commit: Option<&str>,
    trigger: &str,
    mutation_lock: &ServiceMutationLease,
) -> Result<Value, String> {
    activate_single_host_dev_payload_with_ops(
        paths,
        payload,
        payload_version,
        expected_source_commit,
        trigger,
        mutation_lock,
        &app_tx::RealAppTransactionOps,
    )
}

fn activate_single_host_dev_payload_with_ops(
    paths: &ServicePaths,
    payload: &Path,
    payload_version: &str,
    expected_source_commit: Option<&str>,
    trigger: &str,
    mutation_lock: &ServiceMutationLease,
    ops: &dyn app_tx::AppTransactionOps,
) -> Result<Value, String> {
    if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
        return Err(
            "service mutations cannot run inside a managed herdr_exec session; run the command from an independent terminal so restarting dev.herdr-mcp.server cannot terminate its own upgrade transaction"
                .to_owned(),
        );
    }
    if !matches!(trigger, "dev_sync" | "dev_rollback") {
        return Err(format!(
            "invalid single-host DEV activation trigger '{trigger}' (expected dev_sync or dev_rollback)"
        ));
    }
    app_tx::recover_unfinished_app_transaction_if_needed(paths, mutation_lock, ops)?;
    crate::qualification::ensure_generation_change_allowed_in(&paths.config_dir, trigger)?;

    let existing_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?
        .ok_or_else(|| "single-host service plist is missing".to_owned())?;
    let existing = describe_service(Some(&existing_bytes), paths)?;
    if existing.kind != ServiceKind::Rust {
        return Err("single-host dev activation requires an owned Rust service".to_owned());
    }
    let mut paths = paths.clone();
    paths.source_binary = payload.to_path_buf();

    let mut result = match existing.layout {
        Some(ServiceLayout::SingleHostV1) => install_transaction_with_options(
            &paths,
            false,
            mutation_lock,
            || false,
            || false,
            HostUpdateOptions {
                host_update: true,
                ensure_user_cli: true,
                explicit_source_commit: expected_source_commit,
                trigger_override: Some(trigger),
            },
        )?,
        Some(ServiceLayout::SingleHostAppV1) => {
            let mut value = app_tx::run_app_bundle_update_with_metadata(
                &paths,
                mutation_lock,
                payload,
                None,
                payload_version,
                expected_source_commit,
                trigger,
                ops,
            )?;
            if !paths.instance.is_named() {
                let _ = maybe_ensure_user_cli(&paths)?;
            }
            if let Some(obj) = value.as_object_mut() {
                insert_user_cli_fields(obj, &paths)?;
            }
            value
        }
        Some(ServiceLayout::SplitCandidateV1) | None => {
            return Err(
                "single-host dev activation requires an installed single_host_v1 or single_host_app_v1 service"
                    .to_owned(),
            );
        }
    };

    let native_host_sync = if paths.instance.is_named() {
        false
    } else {
        crate::native_host_install::sync_owned_runtime_from_active()
            .map(|value| value.get("synced").and_then(Value::as_bool) == Some(true))
            .unwrap_or(false)
    };
    if let Some(object) = result.as_object_mut() {
        object.insert(
            "native_host_runtime_synced".to_owned(),
            json!(native_host_sync),
        );
    }
    Ok(result)
}

pub(crate) fn activate_host_update(
    payload: &Path,
    mutation_lock: &ServiceMutationLease,
) -> Result<ExitCode, String> {
    if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
        return Err("host updates require an independent process".to_owned());
    }
    let mut paths = ServicePaths::discover()?;
    app_tx::recover_unfinished_app_transaction_if_needed(
        &paths,
        mutation_lock,
        &app_tx::RealAppTransactionOps,
    )?;
    paths.source_binary = payload.to_path_buf();
    crate::qualification::ensure_generation_change_allowed_in(
        &paths.config_dir,
        &crate::qualification::generation_trigger("service_install"),
    )?;
    let existing_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?;
    let existing = describe_service(existing_bytes.as_deref(), &paths)?;
    let use_app_bundle = existing.layout == Some(ServiceLayout::SingleHostAppV1)
        || paths
            .config_dir
            .join("local-signing-identity.json")
            .exists();
    if use_app_bundle {
        app_tx::run_app_bundle_update(
            &paths,
            mutation_lock,
            payload,
            env!("CARGO_PKG_VERSION"),
            &app_tx::RealAppTransactionOps,
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    install_transaction(&paths, false, mutation_lock, || false, || false, true)?;
    Ok(ExitCode::SUCCESS)
}

fn single_owner_excluded_sidecars_in(
    paths: &ServicePaths,
    include_health_watchdog: bool,
) -> Vec<&str> {
    let mut excluded = vec![paths.watchdog_label.as_str()];
    if include_health_watchdog {
        excluded.push(paths.health_watchdog_label.as_str());
    }
    if !paths.instance.is_named() {
        excluded.extend([
            crate::link::ownership::LINK_LABEL,
            crate::link::ownership::LINK_PROD_LABEL,
            crate::herdr_supervisor::LABEL,
        ]);
    }
    excluded
}

fn verify_single_owner_sidecar_labels_absent(labels: &[&str]) -> Result<(), String> {
    for &label in labels {
        if crate::link::ownership::launchd_label_loaded_state(label) != Some(false) {
            return Err(format!(
                "single-host update cannot prove sidecar {label} is absent"
            ));
        }
    }
    Ok(())
}

fn verify_single_owner_sidecars_absent_in(paths: &ServicePaths) -> Result<(), String> {
    verify_single_owner_sidecar_labels_absent(&single_owner_excluded_sidecars_in(paths, true))
}

fn verify_non_health_watchdog_sidecars_absent_in(paths: &ServicePaths) -> Result<(), String> {
    verify_single_owner_sidecar_labels_absent(&single_owner_excluded_sidecars_in(paths, false))
}

#[derive(Clone, Copy)]
struct HostUpdateOptions<'a> {
    host_update: bool,
    ensure_user_cli: bool,
    explicit_source_commit: Option<&'a str>,
    trigger_override: Option<&'a str>,
}

impl Default for HostUpdateOptions<'_> {
    fn default() -> Self {
        Self {
            host_update: false,
            ensure_user_cli: true,
            explicit_source_commit: None,
            trigger_override: None,
        }
    }
}

fn install_with_noop_checks<Loaded, Healthy>(
    paths: &ServicePaths,
    adopt_node: bool,
    mutation_lock: &ServiceMutationLease,
    loaded: Loaded,
    healthy: Healthy,
) -> Result<Value, String>
where
    Loaded: FnOnce() -> bool,
    Healthy: FnOnce() -> bool,
{
    install_transaction_with_options(
        paths,
        adopt_node,
        mutation_lock,
        loaded,
        healthy,
        HostUpdateOptions::default(),
    )
}

fn install_transaction<Loaded, Healthy>(
    paths: &ServicePaths,
    adopt_node: bool,
    mutation_lock: &ServiceMutationLease,
    loaded: Loaded,
    healthy: Healthy,
    host_update: bool,
) -> Result<Value, String>
where
    Loaded: FnOnce() -> bool,
    Healthy: FnOnce() -> bool,
{
    install_transaction_with_options(
        paths,
        adopt_node,
        mutation_lock,
        loaded,
        healthy,
        HostUpdateOptions {
            host_update,
            ensure_user_cli: !host_update,
            explicit_source_commit: None,
            trigger_override: None,
        },
    )
}

fn install_transaction_with_options<Loaded, Healthy>(
    paths: &ServicePaths,
    adopt_node: bool,
    mutation_lock: &ServiceMutationLease,
    loaded: Loaded,
    healthy: Healthy,
    options: HostUpdateOptions<'_>,
) -> Result<Value, String>
where
    Loaded: FnOnce() -> bool,
    Healthy: FnOnce() -> bool,
{
    let host_update = options.host_update;
    if paths.instance.is_named() && adopt_node {
        return Err(
            "service install --adopt-node is only valid for the default production instance"
                .to_owned(),
        );
    }
    let existing_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?;
    let existing = describe_service(existing_bytes.as_deref(), paths)?;
    let existing_host = existing.layout.is_some_and(ServiceLayout::is_single_host);
    if existing_host && !host_update {
        return Err(
            "installed service is the single-host layout; service install must not rewrite it to the split candidate layout (returning to the four-process topology requires an explicit reverse migration)"
                .to_owned(),
        );
    }
    if host_update && !existing_host {
        return Err("host update requires an existing single-host service".to_owned());
    }
    match existing.kind {
        ServiceKind::Missing | ServiceKind::Rust => {}
        ServiceKind::Node if adopt_node => {}
        ServiceKind::Node => {
            return Err(
                "existing Node herdr-mcp service detected; rerun with service install --adopt-node"
                    .to_owned(),
            );
        }
        ServiceKind::Other => {
            return Err("existing service plist is not owned by herdr-mcp Rust/Node".to_owned());
        }
    }

    let watchdog_bytes = read_optional_bounded(&paths.watchdog_plist, 256 * 1024)?;
    if host_update {
        verify_single_owner_sidecars_absent_in(paths)?;
    }
    if watchdog_bytes.is_some() && !watchdog_is_legacy_owned(watchdog_bytes.as_deref())? {
        return Err("existing watchdog plist is not the legacy herdr-mcp watchdog".to_owned());
    }
    if watchdog_bytes.is_some() && existing.kind != ServiceKind::Node {
        return Err(
            "legacy watchdog is still installed; only explicit Node adoption may retire it"
                .to_owned(),
        );
    }

    if let Some(mut result) = same_active_install_noop_with(paths, &existing, loaded, healthy)? {
        annotate_generation_gc(&mut result, prune_obsolete_generations(paths));
        if let Some(object) = result.as_object_mut() {
            insert_user_cli_fields(object, paths)?;
        }
        crate::macos_permissions::annotate_service_result(&mut result, &paths.config_dir);
        return Ok(result);
    }

    // Bound on-disk generations before creating a new candidate. This is a
    // fail-closed precondition for mutation: a healthy current generation,
    // rollback-safe previous generation, and the new candidate are the only
    // generations normally needed during an install transaction.
    let previous_current = current_target(paths)?;
    let host_pid = if host_update {
        let previous = previous_current
            .as_deref()
            .and_then(generation_id_from_target)
            .filter(|id| crate::single_host::is_valid_managed_generation(id))
            .ok_or("single-host update requires a managed source generation")?;
        let pid = launchd_service_pid(&paths.service_label)
            .ok_or("single-host update requires a running managed host")?;
        if existing
            .env
            .get("HERDR_MCP_RUNTIME_GENERATION")
            .map(String::as_str)
            != Some(previous)
            || !fetch_health_payload(paths.port)
                .is_some_and(|health| host_health_matches(&health, previous, pid))
        {
            return Err("running single host, generation pointer, and plist do not agree".into());
        }
        Some(pid)
    } else {
        None
    };
    let now = now_ms_i64();
    let mut store = StateStore::open_in_dir(&paths.config_dir, "state")?;
    let previous_generation = store
        .active_runtime_generation()?
        .map(|record| record.generation_id);
    if host_update
        && previous_current
            .as_deref()
            .and_then(generation_id_from_target)
            != previous_generation.as_deref()
    {
        return Err("single-host generation ledger does not match runtime/current".into());
    }
    let pre_install_gc = prune_obsolete_generations(paths)?;
    let generation = prepare_generation(paths)?;
    if host_update && previous_generation.as_deref() == Some(&generation.generation_id) {
        return Ok(json!({"ok": true, "generation": generation.generation_id, "unchanged": true}));
    }
    let previous_source_commit = running_source_commit(paths.port);
    let new_source_commit = options
        .explicit_source_commit
        .map(str::to_owned)
        .or_else(|| {
            if paths.source_binary == paths.orchestrator_binary {
                crate::runtime_meta::compiled_source_commit().map(str::to_owned)
            } else {
                None
            }
        });
    let transition_trigger = options
        .trigger_override
        .map(str::to_owned)
        .unwrap_or_else(|| crate::qualification::generation_trigger("service_install"));
    store.stage_runtime_generation(
        &generation.generation_id,
        &generation.binary.to_string_lossy(),
        &generation.sha256,
        if existing.kind == ServiceKind::Node {
            "node-adoption"
        } else {
            "service-install"
        },
        now,
    )?;

    let new_plist = if host_update {
        update_host_plist(
            existing_bytes.as_deref().unwrap(),
            &generation.generation_id,
        )?
    } else {
        let env = service_environment(paths, &existing.env, &generation)?;
        encode_service_plist(paths, &env)?
    };
    let rollback = RollbackState {
        server_plist: existing_bytes.clone(),
        server_was_loaded: host_update || is_loaded(&paths.service_label),
        watchdog_plist: watchdog_bytes.clone(),
        watchdog_was_loaded: is_loaded(&paths.watchdog_label),
        previous_current,
    };

    let source_kind = match existing.kind {
        ServiceKind::Node => Some("node"),
        ServiceKind::Rust => Some("rust"),
        ServiceKind::Missing => None,
        ServiceKind::Other => unreachable!("unowned services were rejected above"),
    };
    let mut backups = Vec::new();
    let server_backup = match (source_kind, existing_bytes.as_deref()) {
        (Some(kind), Some(bytes)) => {
            let path = backup_bytes(paths, &format!("{kind}-server"), bytes)?;
            backups.push(path.clone());
            Some(path)
        }
        _ => None,
    };
    let watchdog_backup = match watchdog_bytes.as_deref() {
        Some(bytes) => {
            let path = backup_bytes(paths, "node-watchdog", bytes)?;
            backups.push(path.clone());
            Some(path)
        }
        None => None,
    };
    let rollback_id = source_kind.map(|kind| {
        format!(
            "rb-{}-{kind}-{}",
            now,
            generation.sha256.get(..8).unwrap_or("generation")
        )
    });
    if let (Some(rollback_id), Some(source_kind)) = (rollback_id.as_deref(), source_kind) {
        store.prepare_service_rollback(&ServiceRollbackRecord {
            rollback_id: rollback_id.to_owned(),
            source_kind: source_kind.to_owned(),
            activated_generation_id: generation.generation_id.clone(),
            server_plist_backup: server_backup.clone(),
            watchdog_plist_backup: watchdog_backup.clone(),
            previous_current_target: rollback
                .previous_current
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            server_was_loaded: rollback.server_was_loaded,
            watchdog_was_loaded: rollback.watchdog_was_loaded,
            created_at: now,
            state: "prepared".to_owned(),
        })?;
    }

    let transaction_id = new_guardian_transaction_id()?;
    let mut guardian = match arm_guardian(
        paths,
        mutation_lock,
        GuardianRecord {
            transaction_id: transaction_id.clone(),
            mode: GuardianMode::Install,
            state: "armed".to_owned(),
            parent_pid: std::process::id(),
            created_at: now_ms_i64(),
            rollback_id: rollback_id.clone(),
            candidate_generation_id: Some(generation.generation_id.clone()),
            server_plist_backup: server_backup.clone(),
            watchdog_plist_backup: watchdog_backup.clone(),
            previous_current_target: rollback
                .previous_current
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            server_was_loaded: rollback.server_was_loaded,
            watchdog_was_loaded: rollback.watchdog_was_loaded,
            detail: None,
        },
    ) {
        Ok(guardian) => guardian,
        Err(error) => {
            if let Some(rollback_id) = rollback_id.as_deref() {
                let _ = store.mark_prepared_service_rollback(rollback_id, "aborted", now_ms_i64());
            }
            return Err(format!(
                "service guardian could not arm before install mutation: {error}"
            ));
        }
    };

    let mut server_bootout_pending = false;
    let mut candidate_bootstrapped = false;
    let mut user_cli_link: Option<UserCliReport> = None;
    let activation = (|| -> Result<(), String> {
        if rollback.watchdog_was_loaded {
            bootout(WATCHDOG_LABEL)?;
        }
        if rollback.watchdog_plist.is_some() {
            remove_regular_file(&paths.watchdog_plist)?;
        }
        if let Some(pid) = host_pid {
            if !request_bootout(&paths.service_label)? {
                return Err("single host disappeared before bootout".to_owned());
            }
            server_bootout_pending = true;
            wait_host_stopped(&paths.service_label, pid)?;
            server_bootout_pending = false;
        } else if rollback.server_was_loaded {
            server_bootout_pending = request_bootout(&paths.service_label)?;
            if server_bootout_pending {
                wait_launchd_absent(&paths.service_label, LAUNCHD_BOOTOUT_BUDGET)?;
                server_bootout_pending = false;
            }
        }
        atomic_write_fsynced(&paths.plist, &new_plist, 0o600)?;
        switch_current(paths, &generation)?;
        // Point PATH entry at runtime/current before bootstrap so a failed
        // link rolls back with the rest of activation. The link always
        // resolves through `current`, so generation rollback stays valid.
        user_cli_link = Some(if !options.ensure_user_cli {
            UserCliReport {
                path: None,
                target: None,
                changed: false,
                skipped: true,
            }
        } else {
            maybe_ensure_user_cli(paths)?
        });
        bootstrap_with_retry(&paths.plist, &paths.service_label)?;
        candidate_bootstrapped = true;
        if host_update {
            wait_for_service_health(
                &describe_service(Some(&new_plist), paths)?,
                paths.port,
                &paths.service_label,
            )?;
        } else {
            wait_for_generation_health(
                paths.port,
                &generation.generation_id,
                paths.legacy_health_version.as_deref(),
                &paths.service_label,
            )?;
        }
        let effective_new_source_commit = new_source_commit
            .clone()
            .or_else(|| running_source_commit(paths.port));
        let transition = GenerationTransitionRecord {
            timestamp_ms: now_ms_i64(),
            previous_generation: previous_generation.clone(),
            new_generation: Some(generation.generation_id.clone()),
            previous_source_commit: previous_source_commit.clone(),
            new_source_commit: effective_new_source_commit,
            trigger: transition_trigger.clone(),
        };
        store.activate_runtime_generation_with_transition(
            &generation.generation_id,
            rollback_id.as_deref(),
            transition.timestamp_ms,
            &transition,
        )?;
        Ok(())
    })();

    if let Err(error) = activation {
        let rollback_error = (|| {
            if host_update {
                if server_bootout_pending && let Some(pid) = host_pid {
                    wait_host_stopped(&paths.service_label, pid)?;
                }
                if candidate_bootstrapped
                    && let Some(pid) = launchd_service_pid(&paths.service_label)
                {
                    request_bootout(&paths.service_label)?;
                    wait_host_stopped(&paths.service_label, pid)?;
                }
            }
            rollback_install(paths, &rollback, server_bootout_pending)?;
            if host_update {
                wait_for_service_health(&existing, paths.port, &paths.service_label)?;
            }
            Ok::<_, String>(())
        })()
        .err();
        if let Some(rollback_id) = rollback_id.as_deref() {
            let _ = store.mark_prepared_service_rollback(
                rollback_id,
                if rollback_error.is_some() {
                    "rollback_failed"
                } else {
                    "auto_rolled_back"
                },
                now_ms_i64(),
            );
        }
        let _ = store.record_service_event(
            "install",
            "rolled_back",
            Some(&generation.generation_id),
            now_ms_i64(),
            Some(&error),
        );
        if rollback_error.is_none() {
            let _ = guardian.finish(
                "parent_recovered",
                "service manager synchronous rollback restored the pre-install service",
            );
        }
        return Err(match rollback_error {
            Some(rollback_error) => format!(
                "Rust service activation failed: {error}; rollback also failed: {rollback_error}; one-shot guardian remains armed for known-good recovery"
            ),
            None => format!("Rust service activation failed and was rolled back: {error}"),
        });
    }

    let evidence_recorded = store
        .record_service_event(
            "install",
            "ok",
            Some(&generation.generation_id),
            now_ms_i64(),
            Some(if existing.kind == ServiceKind::Node {
                "adopted-node"
            } else {
                "rust-service"
            }),
        )
        .is_ok();

    let guardian_settled = guardian
        .finish(
            "committed",
            "service generation activation and health gate committed",
        )
        .is_ok();

    let post_install_gc = if guardian_settled {
        Some(prune_obsolete_generations(paths))
    } else {
        None
    };

    let user_cli = user_cli_link
        .ok_or_else(|| "user CLI link missing after successful service activation".to_owned())?;

    let mut result = json!({
        "ok": true,
        "implementation": "rust",
        "label": paths.service_label,
        "generation": generation.generation_id,
        "sha256": generation.sha256,
        "runtime_binary": generation.binary,
        "current_binary": paths.current_binary,
        "user_cli": user_cli.path,
        "user_cli_target": user_cli.target,
        "user_cli_changed": user_cli.changed,
        "user_cli_skipped": user_cli.skipped,
        "plist": paths.plist,
        "extension_socket": paths.extension_socket,
        "adopted_node": existing.kind == ServiceKind::Node,
        "retired_legacy_watchdog": rollback.watchdog_plist.is_some(),
        "backups": backups,
        "rollback_id": rollback_id,
        "rollback_ready": rollback_id.is_some(),
        "guardian_transaction": transaction_id,
        "guardian_settled": guardian_settled,
        "evidence_recorded": evidence_recorded,
        "generation_transition_recorded": true,
        "generation_gc_pre_pruned": pre_install_gc.pruned,
    });
    match post_install_gc {
        Some(report) => annotate_generation_gc(&mut result, report),
        None => {
            if let Some(object) = result.as_object_mut() {
                object.insert("generation_gc_ok".to_owned(), json!(false));
                object.insert(
                    "generation_gc_detail".to_owned(),
                    json!("post-install generation GC skipped because guardian settlement was not confirmed"),
                );
            }
        }
    }
    crate::macos_permissions::annotate_service_result(&mut result, &paths.config_dir);
    Ok(result)
}

fn inspect_managed_dir(path: &Path, label: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(format!("{label} must not be a symlink: {}", path.display()))
        }
        Ok(metadata) if !metadata.is_dir() => {
            Err(format!("{label} is not a directory: {}", path.display()))
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect {label} {}: {error}",
            path.display()
        )),
    }
}

fn inspect_installed_generation_binary(
    paths: &ServicePaths,
    generation_id: &str,
) -> Result<Option<(PathBuf, String)>, String> {
    if !inspect_managed_dir(&paths.runtime_root, "runtime root")?
        || !inspect_managed_dir(&paths.generations_dir, "runtime generations root")?
    {
        return Ok(None);
    }

    // Verify the generation directory itself is a real directory, not a
    // symlink; a symlinked generation dir is an unsafe path and must fail
    // closed. A missing generation dir falls through to repair like a
    // missing binary.
    let generation_dir = paths.generations_dir.join(generation_id);
    if !inspect_managed_dir(&generation_dir, "installed generation directory")? {
        return Ok(None);
    }

    // Verify the installed generation binary is a regular non-symlink file.
    // Missing binaries fall through to repair; symlink/unsafe paths fail closed.
    let installed_binary = generation_dir.join("herdr-mcp");
    let installed_sha = match fs::symlink_metadata(&installed_binary) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "installed generation binary must not be a symlink: {}",
                installed_binary.display()
            ));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(format!(
                "installed generation binary is not a regular file: {}",
                installed_binary.display()
            ));
        }
        Ok(_) => file_sha256(&installed_binary)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect installed generation binary {}: {}",
                installed_binary.display(),
                error
            ));
        }
    };
    Ok(Some((installed_binary, installed_sha)))
}

fn verify_active_managed_generation(
    paths: &ServicePaths,
    existing: &ServiceDescriptor,
) -> Result<(PathBuf, RuntimeGenerationRecord), String> {
    let previous_current = current_target(paths)?
        .ok_or_else(|| "single-host runtime/current pointer is missing".to_owned())?;
    if !is_owned_generation_target(&previous_current) {
        return Err("single-host runtime/current pointer is not managed".to_owned());
    }
    let previous_generation = generation_id_from_target(&previous_current)
        .filter(|id| crate::single_host::is_valid_managed_generation(id))
        .ok_or_else(|| "single-host update requires a managed source generation".to_owned())?
        .to_owned();
    if existing
        .env
        .get("HERDR_MCP_RUNTIME_GENERATION")
        .map(String::as_str)
        != Some(previous_generation.as_str())
    {
        return Err("service plist generation does not match runtime/current".to_owned());
    }
    let active_gen =
        crate::state_store::read_existing_service_preflight(&paths.config_dir, |tx| {
            crate::state_store::read_active_runtime_generation_in(tx)
        })?;
    let Some(record) = active_gen.filter(|rec| rec.generation_id == previous_generation) else {
        return Err("single-host generation ledger does not match runtime/current".to_owned());
    };
    Ok((previous_current, record))
}

fn same_active_install_noop_with<Loaded, Healthy>(
    paths: &ServicePaths,
    existing: &ServiceDescriptor,
    loaded: Loaded,
    healthy: Healthy,
) -> Result<Option<Value>, String>
where
    Loaded: FnOnce() -> bool,
    Healthy: FnOnce() -> bool,
{
    if existing.kind != ServiceKind::Rust {
        return Ok(None);
    }

    let sha256 = file_sha256(&paths.source_binary)?;
    let generation_id = format!("rust-{}", &sha256[..16]);

    // Resolve the active generation; propagate errors rather than swallowing
    // them so a malformed or non-symlink runtime/current fails closed.
    let Some(target) = current_target(paths)? else {
        return Ok(None);
    };
    if !is_owned_generation_target(&target) {
        return Err(format!(
            "runtime/current points outside managed generations: {}",
            target.display()
        ));
    }
    let Some(current_generation) = generation_id_from_target(&target) else {
        return Err("runtime/current target is not a managed generation".to_owned());
    };
    if current_generation != generation_id {
        return Ok(None);
    }

    let Some((_, installed_sha)) = inspect_installed_generation_binary(paths, &generation_id)?
    else {
        return Ok(None);
    };
    if installed_sha != sha256 {
        return Ok(None);
    }

    // The service plist descriptor must name the active generation.
    if existing
        .env
        .get("HERDR_MCP_RUNTIME_GENERATION")
        .map(String::as_str)
        != Some(generation_id.as_str())
    {
        return Ok(None);
    }
    if existing.env.get("HERDR_MCP_TCC_BROKER").map(String::as_str) != Some("1") {
        return Ok(None);
    }
    if !loaded() || !healthy() {
        return Ok(None);
    }

    Ok(Some(json!({
        "ok": true,
        "implementation": "rust",
        "label": paths.service_label,
        "already_active": true,
        "changed": false,
        "generation": generation_id,
        "sha256": sha256,
        "runtime_binary": paths.generations_dir.join(&generation_id).join("herdr-mcp"),
        "current_binary": paths.current_binary,
        "plist": paths.plist,
        "extension_socket": paths.extension_socket,
        "adopted_node": false,
        "retired_legacy_watchdog": false,
        "backups": [],
        "rollback_id": Value::Null,
        "rollback_ready": false,
        "guardian_transaction": Value::Null,
        "guardian_settled": Value::Null,
        "evidence_recorded": false,
    })))
}

pub(super) fn doctor_status() -> Result<Value, String> {
    let paths = ServicePaths::discover()?;
    status(&paths)
}

pub(crate) fn single_host_supervisor_ready(service_status: &Value) -> Result<bool, String> {
    let paths = ServicePaths::discover()?;
    Ok(single_host_supervisor_ready_with(
        &paths.service_label,
        paths.port,
        service_status,
        launchd_service_pid,
        fetch_health_payload,
    ))
}

fn single_host_supervisor_ready_with<Pid, FetchHealth>(
    service_label: &str,
    port: u16,
    service_status: &Value,
    service_pid: Pid,
    fetch_health: FetchHealth,
) -> bool
where
    Pid: FnOnce(&str) -> Option<u64>,
    FetchHealth: FnOnce(u16) -> Option<Value>,
{
    if service_status.get("ok").and_then(Value::as_bool) != Some(true)
        || service_status.get("loaded").and_then(Value::as_bool) != Some(true)
        || service_status.get("healthy").and_then(Value::as_bool) != Some(true)
    {
        return false;
    }
    if !service_status
        .get("layout")
        .and_then(Value::as_str)
        .and_then(ServiceLayout::parse)
        .is_some_and(ServiceLayout::is_single_host)
    {
        return false;
    }
    if service_status.get("label").and_then(Value::as_str) != Some(service_label) {
        return false;
    }
    let Some(generation) = service_status
        .get("generation")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let Some(pid) = service_pid(service_label) else {
        return false;
    };
    let Some(health) = fetch_health(port) else {
        return false;
    };
    single_host_supervisor_health_matches(&health, generation, pid)
}

pub(super) fn inspect_service_artifacts(
    home: &Path,
    config_dir: &Path,
    instance: &InstanceId,
) -> ServiceArtifactSnapshot {
    let placeholder_bin = config_dir.join("runtime/current/herdr-mcp");
    let placeholder_socket = config_dir.join("herdr.sock");
    let paths = ServicePaths::for_values(
        instance.clone(),
        home.to_path_buf(),
        config_dir.to_path_buf(),
        placeholder_bin.clone(),
        placeholder_bin,
        placeholder_socket,
    );
    let (current_generation, current_target_present, current_target_error) =
        match current_target(&paths) {
            Ok(Some(target)) => (
                generation_id_from_target(&target).map(str::to_owned),
                true,
                None,
            ),
            Ok(None) => (None, false, None),
            Err(error) => (None, true, Some(error)),
        };
    match read_optional_bounded(&paths.plist, 256 * 1024)
        .and_then(|bytes| describe_service(bytes.as_deref(), &paths))
    {
        Ok(descriptor) => ServiceArtifactSnapshot {
            label: paths.service_label,
            implementation: service_kind_name(&descriptor.kind),
            service_layout: descriptor.layout,
            plist_generation: descriptor.env.get("HERDR_MCP_RUNTIME_GENERATION").cloned(),
            current_generation,
            current_target_present,
            current_target_error,
            plist_error: None,
            platform_unsupported_reason: None,
        },
        Err(error) => ServiceArtifactSnapshot {
            label: paths.service_label,
            implementation: "unknown",
            service_layout: None,
            plist_generation: None,
            current_generation,
            current_target_present,
            current_target_error,
            plist_error: Some(error),
            platform_unsupported_reason: None,
        },
    }
}

/// Read-only layout of the installed managed service plist.
pub(super) fn installed_service_layout(
    home: &Path,
    config_dir: &Path,
    instance: &InstanceId,
) -> Option<ServiceLayout> {
    installed_service_descriptor(home, config_dir, instance)?.layout
}

fn installed_service_descriptor(
    home: &Path,
    config_dir: &Path,
    instance: &InstanceId,
) -> Option<ServiceDescriptor> {
    let placeholder = config_dir.join("runtime/current/herdr-mcp");
    let paths = ServicePaths::for_values(
        instance.clone(),
        home.to_path_buf(),
        config_dir.to_path_buf(),
        placeholder.clone(),
        placeholder,
        config_dir.join("herdr.sock"),
    );
    let bytes = read_optional_bounded(&paths.plist, 256 * 1024).ok()??;
    describe_service(Some(&bytes), &paths).ok()
}

/// Read only the Link identity overrides from the same plist that proved the layout.
pub(crate) fn single_host_link_overrides(
    home: &Path,
    paths: &RuntimePaths,
) -> Option<BTreeMap<String, String>> {
    let mut service = installed_service_descriptor(home, &paths.config_dir, &paths.instance)?;
    if !service.layout?.is_single_host() {
        return None;
    }
    service.env.retain(|key, _| {
        matches!(
            key.as_str(),
            "HERDR_WORKSTATION_ID"
                | "HERDR_LINK_KEYCHAIN_SERVICE"
                | "HERDR_PUBLIC_ORIGIN"
                | "HERDR_LINK_UPSTREAM_ORIGIN"
                | "HERDR_EDGE_URL"
        )
    });
    Some(service.env)
}

pub(super) fn doctor_runtime_token() -> Result<Option<String>, String> {
    let paths = ServicePaths::discover()?;
    let bytes = read_optional_bounded(&paths.plist, 256 * 1024)?;
    let descriptor = describe_service(bytes.as_deref(), &paths)?;
    Ok(descriptor
        .env
        .get("HERDR_MCP_TOKEN")
        .cloned()
        .filter(|value| !value.trim().is_empty()))
}

fn status(paths: &ServicePaths) -> Result<Value, String> {
    status_with(
        paths,
        || is_loaded(&paths.service_label),
        || is_loaded(&paths.watchdog_label),
        || is_loaded(&paths.health_watchdog_label),
        |descriptor, loaded| {
            if descriptor.kind == ServiceKind::Rust && loaded {
                health_once_for_generation(
                    paths.port,
                    descriptor
                        .env
                        .get("HERDR_MCP_RUNTIME_GENERATION")
                        .map(String::as_str),
                )
            } else {
                false
            }
        },
    )
}

fn status_with<ServiceLoaded, LegacyLoaded, HealthLoaded, Healthy>(
    paths: &ServicePaths,
    service_loaded: ServiceLoaded,
    legacy_watchdog_loaded: LegacyLoaded,
    health_watchdog_loaded: HealthLoaded,
    healthy: Healthy,
) -> Result<Value, String>
where
    ServiceLoaded: FnOnce() -> bool,
    LegacyLoaded: FnOnce() -> bool,
    HealthLoaded: FnOnce() -> bool,
    Healthy: FnOnce(&ServiceDescriptor, bool) -> bool,
{
    let bytes = read_optional_bounded(&paths.plist, 256 * 1024)?;
    let descriptor = describe_service(bytes.as_deref(), paths)?;
    let loaded = service_loaded();
    let health = healthy(&descriptor, loaded);
    let generation = descriptor.env.get("HERDR_MCP_RUNTIME_GENERATION").cloned();
    let implementation = match descriptor.kind {
        ServiceKind::Missing => "missing",
        ServiceKind::Rust => "rust",
        ServiceKind::Node => "node",
        ServiceKind::Other => "other",
    };
    let app_transaction = app_tx::inspect_app_transaction_status(paths);
    let ok = descriptor.kind == ServiceKind::Rust && loaded && health && app_transaction.is_none();
    let mut payload = json!({
        "ok": ok,
        "label": paths.service_label,
        "implementation": implementation,
        "layout": descriptor.layout.map(ServiceLayout::as_str),
        "loaded": loaded,
        "healthy": health,
        "generation": generation,
        "current_target": current_target(paths)?.map(|path| path.to_string_lossy().into_owned()),
        "plist": paths.plist,
        "extension_socket": paths.extension_socket,
        "legacy_watchdog_present": paths.watchdog_plist.exists(),
        "legacy_watchdog_loaded": legacy_watchdog_loaded(),
        "health_watchdog_label": paths.health_watchdog_label,
        "health_watchdog_present": paths.health_watchdog_plist.exists(),
        "health_watchdog_loaded": health_watchdog_loaded(),
    });
    if let Some(app_transaction) = app_transaction
        && let Some(object) = payload.as_object_mut()
    {
        object.insert("app_transaction".to_owned(), app_transaction);
    }
    if descriptor.layout == Some(ServiceLayout::SingleHostAppV1)
        && let Some(object) = payload.as_object_mut()
    {
        let (bare_ready, bare_gen) = app_tx::inspect_pre_app_bare_restore_status(paths);
        object.insert("pre_app_bare_restore_ready".to_owned(), json!(bare_ready));
        if let Some(gen_id) = bare_gen {
            object.insert("pre_app_bare_generation".to_owned(), json!(gen_id));
        }
    }
    Ok(payload)
}

fn start(paths: &ServicePaths) -> Result<Value, String> {
    let descriptor = require_rust_service(paths)?;
    if is_loaded(&paths.service_label) {
        kickstart(&paths.service_label)?;
    } else {
        bootstrap_with_retry(&paths.plist, &paths.service_label)?;
    }
    wait_for_service_health(&descriptor, paths.port, &paths.service_label)?;
    let evidence_recorded = record_action(paths, "start", "ok", &descriptor, None);
    Ok(json!({
        "ok": true,
        "action": "start",
        "label": paths.service_label,
        "evidence_recorded": evidence_recorded,
    }))
}

fn stop(paths: &ServicePaths) -> Result<Value, String> {
    let descriptor = require_rust_service(paths)?;
    if is_loaded(&paths.service_label) {
        bootout(&paths.service_label)?;
    }
    let evidence_recorded = record_action(paths, "stop", "ok", &descriptor, None);
    Ok(json!({
        "ok": true,
        "action": "stop",
        "label": paths.service_label,
        "evidence_recorded": evidence_recorded,
    }))
}

fn restart(paths: &ServicePaths) -> Result<Value, String> {
    let descriptor = require_rust_service(paths)?;
    if is_loaded(&paths.service_label) {
        kickstart(&paths.service_label)?;
    } else {
        bootstrap_with_retry(&paths.plist, &paths.service_label)?;
    }
    wait_for_service_health(&descriptor, paths.port, &paths.service_label)?;
    let evidence_recorded = record_action(paths, "restart", "ok", &descriptor, None);
    Ok(json!({
        "ok": true,
        "action": "restart",
        "label": paths.service_label,
        "evidence_recorded": evidence_recorded,
    }))
}

pub(super) fn rollback_target_runtime_binary() -> Result<Option<PathBuf>, String> {
    let paths = ServicePaths::discover()?;
    let store = StateStore::open_in_dir(&paths.config_dir, "state")?;
    let Some(rollback) = store.latest_ready_service_rollback()? else {
        return Ok(None);
    };
    if rollback.source_kind != "rust" {
        return Ok(None);
    }
    let target = rollback
        .previous_current_target
        .as_deref()
        .map(PathBuf::from)
        .ok_or_else(|| "Rust rollback source has no previous runtime/current target".to_owned())?;
    if !is_owned_generation_target(&target) {
        return Err("rollback previous runtime/current target is not managed".to_owned());
    }
    let generation_id = generation_id_from_target(&target).ok_or_else(|| {
        "Rust rollback source has no managed previous generation target".to_owned()
    })?;
    let app_exec = paths.generation_app_executable(generation_id);
    if app_exec.is_file() {
        return Ok(Some(app_exec));
    }
    let binary = paths.generations_dir.join(generation_id).join("herdr-mcp");
    if !binary.is_file() {
        return Err(format!(
            "rollback target runtime binary is missing: {}",
            binary.display()
        ));
    }
    Ok(Some(binary))
}

fn rollback(paths: &ServicePaths, mutation_lock: &ServiceMutationLease) -> Result<Value, String> {
    let transition_trigger = crate::qualification::generation_trigger("service_rollback");
    if env::var_os("HERDR_MCP_INTERNAL_GENERATION_RECOVERY").is_none() {
        crate::qualification::ensure_generation_change_allowed_in(
            &paths.config_dir,
            &transition_trigger,
        )?;
    }
    let current_source_commit = running_source_commit(paths.port);
    let current_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?
        .ok_or_else(|| "Rust service plist is missing".to_owned())?;
    let current = require_rust_service(paths)?;
    if current.layout == Some(ServiceLayout::SingleHostAppV1) {
        let mut result =
            app_tx::rollback_app_bundle(paths, mutation_lock, &app_tx::RealAppTransactionOps)?;
        let native_host_sync = if paths.instance.is_named() {
            false
        } else {
            crate::native_host_install::sync_owned_runtime_from_active()
                .map(|value| value.get("synced").and_then(Value::as_bool) == Some(true))
                .unwrap_or(false)
        };
        if let Some(object) = result.as_object_mut() {
            object.insert(
                "native_host_runtime_synced".to_owned(),
                json!(native_host_sync),
            );
        }
        return Ok(result);
    }
    let current_generation = current
        .env
        .get("HERDR_MCP_RUNTIME_GENERATION")
        .cloned()
        .ok_or_else(|| "Rust service generation identity is missing".to_owned())?;
    let current_target = current_target(paths)?
        .ok_or_else(|| "Rust service runtime/current pointer is missing".to_owned())?;
    if !is_owned_generation_target(&current_target) {
        return Err("Rust service runtime/current pointer is not managed".to_owned());
    }
    let current_was_loaded = is_loaded(&paths.service_label);
    let current_host_pid =
        if current_was_loaded && current.layout.is_some_and(ServiceLayout::is_single_host) {
            Some(
                launchd_service_pid(&paths.service_label)
                    .ok_or("cannot verify the running host PID for rollback")?,
            )
        } else {
            None
        };

    let mut store = StateStore::open_in_dir(&paths.config_dir, "state")?;
    let rollback = store
        .latest_ready_service_rollback()?
        .ok_or_else(|| "no ready service rollback is available".to_owned())?;

    let reject_ready = |reason: String| -> Result<Value, String> { Err(reason) };

    if rollback.activated_generation_id != current_generation {
        return reject_ready(format!(
            "ready rollback {} targets generation {}, but current service is {}",
            rollback.rollback_id, rollback.activated_generation_id, current_generation
        ));
    }
    let active_generation = store.active_runtime_generation()?;
    if active_generation
        .as_ref()
        .map(|generation| generation.generation_id.as_str())
        != Some(current_generation.as_str())
    {
        return reject_ready(format!(
            "runtime generation ledger is not aligned with current service generation {current_generation}"
        ));
    }

    let Some(server_backup) = rollback.server_plist_backup.as_deref() else {
        return reject_ready(format!(
            "rollback {} has no server plist backup",
            rollback.rollback_id
        ));
    };
    let source_bytes = match read_owned_backup(paths, server_backup) {
        Ok(bytes) => bytes,
        Err(error) => return reject_ready(error),
    };
    let source = match describe_service(Some(&source_bytes), paths) {
        Ok(source) => source,
        Err(error) => return reject_ready(error),
    };
    if current.layout.is_some_and(ServiceLayout::is_single_host) && source.layout != current.layout
    {
        return reject_ready(
            "returning from single host to split requires an explicit reverse migration".to_owned(),
        );
    }
    let source_kind = service_kind_name(&source.kind);
    if source_kind != rollback.source_kind {
        return reject_ready(format!(
            "rollback source mismatch: ledger={}, backup={source_kind}",
            rollback.source_kind
        ));
    }
    if !matches!(source.kind, ServiceKind::Node | ServiceKind::Rust) {
        return reject_ready("rollback server backup is not an owned Node/Rust service".to_owned());
    }

    let watchdog_bytes = match rollback.watchdog_plist_backup.as_deref() {
        Some(path) => match read_owned_backup(paths, path) {
            Ok(bytes) => {
                if !watchdog_is_legacy_owned(Some(&bytes))? {
                    return reject_ready(
                        "rollback watchdog backup is not legacy herdr-mcp watchdog".to_owned(),
                    );
                }
                Some(bytes)
            }
            Err(error) => return reject_ready(error),
        },
        None => None,
    };
    if rollback.watchdog_was_loaded && watchdog_bytes.is_none() {
        return reject_ready(
            "rollback requires a loaded watchdog but has no watchdog backup".to_owned(),
        );
    }

    let previous_target = rollback
        .previous_current_target
        .as_deref()
        .map(PathBuf::from);
    if previous_target
        .as_deref()
        .is_some_and(|target| !is_owned_generation_target(target))
    {
        return reject_ready("rollback previous runtime/current target is not managed".to_owned());
    }
    let previous_generation_id = if source.kind == ServiceKind::Rust {
        previous_target
            .as_deref()
            .and_then(generation_id_from_target)
            .map(str::to_owned)
            .ok_or_else(|| {
                "Rust rollback source has no managed previous generation target".to_owned()
            })?
            .into()
    } else {
        None
    };

    let current_backup = match backup_bytes(paths, "guardian-current-server", &current_bytes) {
        Ok(path) => path,
        Err(error) => return reject_ready(error),
    };
    let transaction_id = new_guardian_transaction_id()?;
    let mut guardian = match arm_guardian(
        paths,
        mutation_lock,
        GuardianRecord {
            transaction_id: transaction_id.clone(),
            mode: GuardianMode::Rollback,
            state: "armed".to_owned(),
            parent_pid: std::process::id(),
            created_at: now_ms_i64(),
            rollback_id: Some(rollback.rollback_id.clone()),
            candidate_generation_id: Some(current_generation.clone()),
            server_plist_backup: Some(current_backup),
            watchdog_plist_backup: None,
            previous_current_target: Some(current_target.to_string_lossy().into_owned()),
            server_was_loaded: current_was_loaded,
            watchdog_was_loaded: false,
            detail: None,
        },
    ) {
        Ok(guardian) => guardian,
        Err(error) => {
            return Err(format!(
                "service guardian could not arm before rollback mutation: {error}"
            ));
        }
    };

    let rollback_snapshot = rollback.clone();
    let rollback = match store.claim_service_rollback(&rollback.rollback_id) {
        Ok(claimed) => claimed,
        Err(error) => {
            let settlement = guardian.finish(
                "parent_recovered",
                "rollback claim was not acquired; current service remained unchanged",
            );
            return Err(match settlement {
                Ok(()) => format!(
                    "service rollback could not be claimed after guardian handshake: {error}"
                ),
                Err(settlement_error) => format!(
                    "service rollback could not be claimed after guardian handshake: {error}; guardian settlement also failed: {settlement_error}"
                ),
            });
        }
    };
    let mut expected_claimed = rollback_snapshot;
    expected_claimed.state = "consuming".to_owned();
    if rollback != expected_claimed {
        let release = store.finish_service_rollback(&rollback.rollback_id, "ready", now_ms_i64());
        let settlement = guardian.finish(
            "parent_recovered",
            "rollback ledger changed after preflight; current service remained unchanged",
        );
        return Err(match (release, settlement) {
            (Ok(()), Ok(())) => {
                "service rollback ledger changed between preflight and claim".to_owned()
            }
            (Err(release_error), Ok(())) => format!(
                "service rollback ledger changed between preflight and claim; rollback claim could not be released: {release_error}"
            ),
            (Ok(()), Err(settlement_error)) => format!(
                "service rollback ledger changed between preflight and claim; guardian settlement also failed: {settlement_error}"
            ),
            (Err(release_error), Err(settlement_error)) => format!(
                "service rollback ledger changed between preflight and claim; rollback claim could not be released: {release_error}; guardian settlement also failed: {settlement_error}"
            ),
        });
    }

    let mut current_bootout_pending = false;
    let apply = (|| -> Result<(), String> {
        if current_was_loaded {
            current_bootout_pending = request_bootout(&paths.service_label)?;
            if current_bootout_pending {
                if let Some(pid) = current_host_pid {
                    wait_host_stopped(&paths.service_label, pid)?;
                } else {
                    wait_launchd_absent(&paths.service_label, LAUNCHD_BOOTOUT_BUDGET)?;
                }
                current_bootout_pending = false;
            }
        }
        atomic_write_fsynced(&paths.plist, &source_bytes, 0o600)?;
        restore_current(paths, previous_target.as_deref())?;
        if let Some(bytes) = watchdog_bytes.as_deref() {
            atomic_write_fsynced(&paths.watchdog_plist, bytes, 0o600)?;
        }
        if rollback.server_was_loaded {
            bootstrap_with_retry(&paths.plist, &paths.service_label)?;
            wait_for_service_health(&source, paths.port, &paths.service_label)?;
        }
        if rollback.watchdog_was_loaded {
            bootstrap_with_retry(&paths.watchdog_plist, &paths.watchdog_label)?;
        }
        store.complete_service_rollback(
            &rollback.rollback_id,
            &rollback.activated_generation_id,
            previous_generation_id.as_deref(),
            now_ms_i64(),
        )?;
        Ok(())
    })();

    if let Err(error) = apply {
        let restore_error = restore_current_rust_after_failed_rollback(
            paths,
            &current_bytes,
            &current_target,
            current_was_loaded,
            current_bootout_pending,
        )
        .err();
        let state = if restore_error.is_some() {
            "rollback_failed"
        } else {
            "ready"
        };
        let _ = store.finish_service_rollback(&rollback.rollback_id, state, now_ms_i64());
        if restore_error.is_none() {
            let _ = guardian.finish(
                "parent_recovered",
                "service manager restored the current Rust service after rollback failure",
            );
        }
        return Err(match restore_error {
            Some(restore_error) => format!(
                "service rollback failed: {error}; restoring current Rust service also failed: {restore_error}; one-shot guardian remains armed for known-good recovery"
            ),
            None => {
                format!("service rollback failed but current Rust service was restored: {error}")
            }
        });
    }

    let transition = GenerationTransitionRecord {
        timestamp_ms: now_ms_i64(),
        previous_generation: Some(current_generation.clone()),
        new_generation: previous_generation_id.clone(),
        previous_source_commit: current_source_commit,
        new_source_commit: running_source_commit(paths.port),
        trigger: transition_trigger,
    };
    store.record_generation_transition(&transition)?;
    let transition_evidence_recorded = true;
    let evidence_recorded = store
        .record_service_event(
            "rollback",
            "ok",
            Some(&rollback.activated_generation_id),
            now_ms_i64(),
            Some(&format!("restored-{}", rollback.source_kind)),
        )
        .is_ok();
    let guardian_settled = guardian
        .finish(
            "committed",
            "service rollback committed and previous implementation passed its health gate",
        )
        .is_ok();
    let native_host_sync = if paths.instance.is_named() {
        false
    } else {
        crate::native_host_install::sync_owned_runtime_from_active()
            .map(|value| value.get("synced").and_then(Value::as_bool) == Some(true))
            .unwrap_or(false)
    };
    Ok(json!({
        "ok": true,
        "action": "rollback",
        "rollback_id": rollback.rollback_id,
        "from_generation": rollback.activated_generation_id,
        "restored_implementation": rollback.source_kind,
        "restored_loaded": rollback.server_was_loaded,
        "restored_watchdog": rollback.watchdog_was_loaded,
        "guardian_transaction": transaction_id,
        "guardian_settled": guardian_settled,
        "evidence_recorded": evidence_recorded,
        "generation_transition_recorded": transition_evidence_recorded,
        "native_host_runtime_synced": native_host_sync,
    }))
}

fn uninstall(paths: &ServicePaths) -> Result<Value, String> {
    let descriptor = require_rust_service(paths)?;
    if is_loaded(&paths.service_label) {
        bootout(&paths.service_label)?;
    }
    remove_regular_file(&paths.plist)?;
    let user_cli_removed = maybe_remove_user_cli(paths)?;
    remove_current_if_owned(paths)?;
    let evidence_recorded = record_action(paths, "uninstall", "ok", &descriptor, None);
    let broker_removed = crate::tcc_broker::uninstall_broker(&paths.config_dir)?;
    Ok(json!({
        "ok": true,
        "action": "uninstall",
        "label": paths.service_label,
        "generations_preserved": true,
        "user_cli_removed": user_cli_removed,
        "broker_removed": broker_removed,
        "evidence_recorded": evidence_recorded,
    }))
}

fn require_rust_service(paths: &ServicePaths) -> Result<ServiceDescriptor, String> {
    let bytes = read_optional_bounded(&paths.plist, 256 * 1024)?;
    let descriptor = describe_service(bytes.as_deref(), paths)?;
    if descriptor.kind != ServiceKind::Rust {
        return Err("service is not installed as an owned Rust service".to_owned());
    }
    if paths.watchdog_plist.exists() || is_loaded(&paths.watchdog_label) {
        return Err("legacy watchdog is present; refusing dual supervisor ownership".to_owned());
    }
    Ok(descriptor)
}

fn record_action(
    paths: &ServicePaths,
    action: &str,
    outcome: &str,
    descriptor: &ServiceDescriptor,
    detail: Option<&str>,
) -> bool {
    StateStore::open_in_dir(&paths.config_dir, "state")
        .and_then(|store| {
            store.record_service_event(
                action,
                outcome,
                descriptor
                    .env
                    .get("HERDR_MCP_RUNTIME_GENERATION")
                    .map(String::as_str),
                now_ms_i64(),
                detail,
            )
        })
        .is_ok()
}

#[derive(Debug, Clone)]
struct UserCliReport {
    path: Option<PathBuf>,
    target: Option<PathBuf>,
    changed: bool,
    skipped: bool,
}

fn maybe_ensure_user_cli(paths: &ServicePaths) -> Result<UserCliReport, String> {
    if paths.instance.is_named() {
        return Ok(UserCliReport {
            path: None,
            target: None,
            changed: false,
            skipped: true,
        });
    }
    let link = user_cli::ensure_link(&paths.home, &paths.current_binary)?;
    Ok(UserCliReport {
        path: Some(link.path),
        target: Some(link.target),
        changed: link.changed,
        skipped: false,
    })
}

fn maybe_remove_user_cli(paths: &ServicePaths) -> Result<bool, String> {
    if paths.instance.is_named() {
        return Ok(false);
    }
    user_cli::remove_link_if_owned(&paths.home, &paths.current_binary)
}

fn insert_user_cli_fields(
    object: &mut serde_json::Map<String, Value>,
    paths: &ServicePaths,
) -> Result<(), String> {
    let report = maybe_ensure_user_cli(paths)?;
    if report.skipped {
        object.insert("user_cli_skipped".to_owned(), json!(true));
        object.insert(
            "user_cli_skip_reason".to_owned(),
            json!("named_instance_keeps_default_user_cli"),
        );
    } else {
        object.insert(
            "user_cli".to_owned(),
            json!(
                report
                    .path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            ),
        );
        object.insert(
            "user_cli_target".to_owned(),
            json!(
                report
                    .target
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            ),
        );
        object.insert("user_cli_changed".to_owned(), json!(report.changed));
    }
    Ok(())
}

fn service_environment(
    paths: &ServicePaths,
    inherited: &BTreeMap<String, String>,
    generation: &PreparedGeneration,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let preserve = ["HERDR_MCP_BASE_URL", "HERDR_SOCKET_PATH", "PATH"];
    for key in preserve {
        if let Some(value) = inherited.get(key).filter(|value| !value.is_empty()) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    // D11A: the plist no longer manufactures `HERDR_MCP_CONTRACT_PROFILE=epoch2`
    // or `HERDR_SKILL_NETWORK=1`; the runtime already reports
    // `contract_profile: "current"` and allows the skill network when the
    // variable is absent (`skill.rs`). An explicit operator value is still
    // carried over, but not the retired manufacturer defaults, so a stale pin
    // cannot outlive the default it came from on every regenerated plist.
    //
    // The only signal available for "operator wrote this" is the value itself,
    // so a hand-written `HERDR_MCP_CONTRACT_PROFILE=epoch2` is indistinguishable
    // from the old installer default and is dropped the same way (the runtime
    // falls back to `current`); a plist is only rewritten when the generation
    // changes, so an unchanged install keeps its current environment.
    for (key, retired) in [
        ("HERDR_MCP_CONTRACT_PROFILE", "epoch2"),
        ("HERDR_SKILL_NETWORK", "1"),
    ] {
        if let Some(value) = inherited
            .get(key)
            .filter(|value| !value.is_empty() && value.as_str() != retired)
        {
            out.insert(key.to_owned(), value.clone());
        }
    }
    let token = inherited
        .get("HERDR_MCP_TOKEN")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or(secure_token_hex()?);
    out.insert("HERDR_MCP_TOKEN".to_owned(), token);
    out.insert("HERDR_MCP_HOST".to_owned(), "127.0.0.1".to_owned());
    out.insert("HERDR_MCP_PORT".to_owned(), paths.port.to_string());
    out.insert(
        "HERDR_SOCKET_PATH".to_owned(),
        out.get("HERDR_SOCKET_PATH")
            .cloned()
            .unwrap_or_else(|| paths.herdr_socket.to_string_lossy().into_owned()),
    );
    out.insert(
        "PATH".to_owned(),
        out.get("PATH").cloned().unwrap_or_else(|| {
            format!(
                "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                paths.home.display()
            )
        }),
    );
    out.insert("HOME".to_owned(), paths.home.to_string_lossy().into_owned());
    out.insert(
        "HERDR_MCP_STATE_DIR".to_owned(),
        paths.config_dir.to_string_lossy().into_owned(),
    );
    out.insert(
        "HERDR_MCP_CONFIG_DIR".to_owned(),
        paths.config_dir.to_string_lossy().into_owned(),
    );
    out.insert("HERDR_MCP_CHILD_REGISTRY".to_owned(), "1".to_owned());
    out.insert("HERDR_MCP_TCC_BROKER".to_owned(), "1".to_owned());
    if let Some(name) = paths.instance.name() {
        out.insert("HERDR_MCP_INSTANCE".to_owned(), name.to_owned());
    }
    out.insert(
        "HERDR_EXTENSION_IPC_SOCKET".to_owned(),
        paths.extension_socket.to_string_lossy().into_owned(),
    );
    out.insert(
        "HERDR_MCP_RUNTIME_GENERATION".to_owned(),
        generation.generation_id.clone(),
    );
    out.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
    Ok(out)
}

fn encode_service_plist(
    paths: &ServicePaths,
    env: &BTreeMap<String, String>,
) -> Result<Vec<u8>, String> {
    encode_service_plist_for_layout(paths, env, ServiceLayout::SplitCandidateV1)
}

fn update_host_plist(bytes: &[u8], generation: &str) -> Result<Vec<u8>, String> {
    let mut plist = PlistValue::from_reader(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let env = plist
        .as_dictionary_mut()
        .and_then(|root| root.get_mut("EnvironmentVariables"))
        .and_then(PlistValue::as_dictionary_mut)
        .ok_or("single-host service environment is missing")?;
    env.insert(
        "HERDR_MCP_RUNTIME_GENERATION".to_owned(),
        PlistValue::String(generation.to_owned()),
    );
    let mut updated = Vec::new();
    plist
        .to_writer_xml(&mut updated)
        .map_err(|e| e.to_string())?;
    Ok(updated)
}

const SYSTEM_TEMP_PREFIXES: [&str; 6] = [
    "/tmp",
    "/private/tmp",
    "/var/tmp",
    "/private/var/tmp",
    "/var/folders",
    "/private/var/folders",
];

fn is_normalized_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
}

fn is_bare_system_temp_root(path: &Path) -> bool {
    SYSTEM_TEMP_PREFIXES
        .iter()
        .any(|prefix| path == Path::new(prefix))
}

fn is_system_temp_path(path: &Path) -> bool {
    SYSTEM_TEMP_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn validate_stable_app_program(program: &str, paths: &ServicePaths) -> bool {
    let program_path = Path::new(program);
    if !is_normalized_absolute(program_path) || is_bare_system_temp_root(&paths.home) {
        return false;
    }
    if program_path != paths.stable_app_executable {
        return false;
    }
    let expected_rel_bundle = PathBuf::from("Applications").join(APP_BUNDLE_NAME);
    if paths.stable_app_bundle.strip_prefix(&paths.home).ok() != Some(expected_rel_bundle.as_path())
    {
        return false;
    }
    let Ok(apps_meta) = fs::symlink_metadata(&paths.applications_dir) else {
        return false;
    };
    if apps_meta.file_type().is_symlink() || !apps_meta.is_dir() {
        return false;
    }
    if validate_app_bundle_layout(&paths.stable_app_bundle).is_err() {
        return false;
    }
    let (Ok(canonical_home), Ok(canonical_bundle), Ok(canonical_exec)) = (
        fs::canonicalize(&paths.home),
        fs::canonicalize(&paths.stable_app_bundle),
        fs::canonicalize(&paths.stable_app_executable),
    ) else {
        return false;
    };
    let expected_rel_exec = PathBuf::from("Contents")
        .join("MacOS")
        .join(APP_EXECUTABLE_NAME);
    if canonical_exec.strip_prefix(&canonical_bundle).ok() != Some(expected_rel_exec.as_path()) {
        return false;
    }
    if canonical_bundle.strip_prefix(&canonical_home).ok() != Some(expected_rel_bundle.as_path()) {
        return false;
    }
    if !is_system_temp_path(&paths.home) && is_system_temp_path(&canonical_exec) {
        return false;
    }
    true
}

/// Encode a managed plist for an explicit layout. Split output is byte-identical
/// to the historical production plist; the host shape is only reachable through
/// this internal option until a migration slice activates it.
fn encode_service_plist_for_layout(
    paths: &ServicePaths,
    env: &BTreeMap<String, String>,
    layout: ServiceLayout,
) -> Result<Vec<u8>, String> {
    let port = paths.port.to_string();
    let (program, arguments) = match layout {
        ServiceLayout::SplitCandidateV1 => (
            &paths.current_binary,
            vec!["candidate", "--port", port.as_str()],
        ),
        ServiceLayout::SingleHostV1 => (
            &paths.current_binary,
            vec!["host", "run", "--port", port.as_str()],
        ),
        ServiceLayout::SingleHostAppV1 => {
            if is_bare_system_temp_root(&paths.home)
                || !is_normalized_absolute(&paths.stable_app_executable)
            {
                return Err(
                    "stable app executable path is not valid for single_host_app_v1".to_owned(),
                );
            }
            (
                &paths.stable_app_executable,
                vec!["host", "run", "--port", port.as_str()],
            )
        }
    };
    let mut env = env.clone();
    if layout.is_single_host() {
        // The host owns TCC in-process; never persist the external broker mode
        // or broker expectation into a single-host plist.
        env.remove("HERDR_MCP_TCC_BROKER");
        env.insert(
            SERVICE_LAYOUT_ENV_KEY.to_owned(),
            layout.as_str().to_owned(),
        );
    }
    let mut root = Dictionary::new();
    root.insert(
        "Label".to_owned(),
        PlistValue::String(paths.service_label.clone()),
    );
    root.insert(
        "ProgramArguments".to_owned(),
        PlistValue::Array(
            std::iter::once(program.to_string_lossy().into_owned())
                .chain(arguments.iter().map(|value| (*value).to_owned()))
                .map(PlistValue::String)
                .collect(),
        ),
    );
    root.insert(
        "WorkingDirectory".to_owned(),
        PlistValue::String(paths.config_dir.to_string_lossy().into_owned()),
    );
    let mut env_dict = Dictionary::new();
    for (key, value) in env {
        env_dict.insert(key.clone(), PlistValue::String(value.clone()));
    }
    root.insert(
        "EnvironmentVariables".to_owned(),
        PlistValue::Dictionary(env_dict),
    );
    root.insert("RunAtLoad".to_owned(), PlistValue::Boolean(true));
    root.insert("KeepAlive".to_owned(), PlistValue::Boolean(true));
    // launchd already owns crash supervision. Throttle a fail-fast candidate
    // so Herdr/cache readiness failures cannot turn KeepAlive into a tight
    // respawn loop while the health watchdog is also collecting evidence.
    root.insert(
        "ThrottleInterval".to_owned(),
        PlistValue::Integer((LAUNCHD_THROTTLE_SECONDS as i64).into()),
    );
    root.insert(
        "ProcessType".to_owned(),
        PlistValue::String("Interactive".to_owned()),
    );
    root.insert(
        "StandardOutPath".to_owned(),
        PlistValue::String(paths.log_path.to_string_lossy().into_owned()),
    );
    root.insert(
        "StandardErrorPath".to_owned(),
        PlistValue::String(paths.log_path.to_string_lossy().into_owned()),
    );
    let mut bytes = Vec::new();
    PlistValue::Dictionary(root)
        .to_writer_xml(&mut bytes)
        .map_err(|error| format!("cannot encode launchd plist: {error}"))?;
    Ok(bytes)
}

fn describe_service(
    bytes: Option<&[u8]>,
    paths: &ServicePaths,
) -> Result<ServiceDescriptor, String> {
    let Some(bytes) = bytes else {
        return Ok(ServiceDescriptor {
            kind: ServiceKind::Missing,
            env: BTreeMap::new(),
            layout: None,
        });
    };
    let value = PlistValue::from_reader(Cursor::new(bytes))
        .map_err(|error| format!("cannot parse service plist: {error}"))?;
    let dict = value
        .as_dictionary()
        .ok_or_else(|| "service plist root is not a dictionary".to_owned())?;
    let label = dict.get("Label").and_then(PlistValue::as_string);
    let program_arguments = dict
        .get("ProgramArguments")
        .and_then(PlistValue::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(PlistValue::as_string)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let env = dict
        .get("EnvironmentVariables")
        .and_then(PlistValue::as_dictionary)
        .map(|values| {
            values
                .iter()
                .filter_map(|(key, value)| {
                    value
                        .as_string()
                        .map(|value| (key.clone(), value.to_owned()))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let header_owned = label == Some(paths.service_label.as_str())
        && env.get("HERDR_MCP_SERVICE_IMPL").map(String::as_str) == Some(SERVICE_IMPL);
    let program = program_arguments.first().map(String::as_str);
    let current_binary = paths.current_binary.to_string_lossy();
    let arg1 = program_arguments.get(1).map(String::as_str);
    let arg2 = program_arguments.get(2).map(String::as_str);
    let raw_layout = env.get(SERVICE_LAYOUT_ENV_KEY).map(String::as_str);
    let declared_layout = raw_layout.and_then(ServiceLayout::parse);
    // A declared marker must agree with the command shape and binary path. A
    // missing marker is accepted only for the split shape, which predates the
    // marker; host shapes are always explicit so a hand-edited plist cannot
    // promote itself.
    let layout = if !header_owned || (raw_layout.is_some() && declared_layout.is_none()) {
        None
    } else {
        match (declared_layout, program, arg1, arg2) {
            (None | Some(ServiceLayout::SplitCandidateV1), Some(prog), Some("candidate"), _)
                if prog == current_binary.as_ref() =>
            {
                Some(ServiceLayout::SplitCandidateV1)
            }
            (Some(ServiceLayout::SingleHostV1), Some(prog), Some("host"), Some("run"))
                if prog == current_binary.as_ref() =>
            {
                Some(ServiceLayout::SingleHostV1)
            }
            (Some(ServiceLayout::SingleHostAppV1), Some(prog), Some("host"), Some("run"))
                if validate_stable_app_program(prog, paths) =>
            {
                Some(ServiceLayout::SingleHostAppV1)
            }
            _ => None,
        }
    };
    let rust_owned = layout.is_some();
    let node_owned = label == Some(paths.service_label.as_str())
        && program_arguments
            .first()
            .and_then(|value| Path::new(value).file_name())
            .is_some_and(|value| value == OsStr::new("node"))
        && program_arguments
            .get(1)
            .is_some_and(|value| value.ends_with("/dist/server.js"))
        && env
            .get("HERDR_MCP_TOKEN")
            .is_some_and(|value| !value.is_empty());
    Ok(ServiceDescriptor {
        kind: if rust_owned {
            ServiceKind::Rust
        } else if node_owned {
            ServiceKind::Node
        } else {
            ServiceKind::Other
        },
        layout: if rust_owned { layout } else { None },
        env,
    })
}

fn watchdog_is_legacy_owned(bytes: Option<&[u8]>) -> Result<bool, String> {
    let Some(bytes) = bytes else {
        return Ok(false);
    };
    let value = PlistValue::from_reader(Cursor::new(bytes))
        .map_err(|error| format!("cannot parse watchdog plist: {error}"))?;
    let Some(dict) = value.as_dictionary() else {
        return Ok(false);
    };
    if dict.get("Label").and_then(PlistValue::as_string) != Some(WATCHDOG_LABEL) {
        return Ok(false);
    }
    let args = dict
        .get("ProgramArguments")
        .and_then(PlistValue::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(PlistValue::as_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // Basename must be exactly `watchdog.sh`. A trailing `ends_with("watchdog.sh")`
    // would also match the Rust-era `health-watchdog.sh` sidecar and falsely
    // treat it as the legacy Node supervisor reserved for adoption/rollback.
    let runs_legacy_script = args.iter().any(|value| {
        Path::new(value)
            .file_name()
            .is_some_and(|name| name == OsStr::new("watchdog.sh"))
    });
    Ok(runs_legacy_script && args.contains(&"once"))
}

fn health_watchdog_is_owned(bytes: Option<&[u8]>, expected_label: &str) -> Result<bool, String> {
    let Some(bytes) = bytes else {
        return Ok(false);
    };
    let value = PlistValue::from_reader(Cursor::new(bytes))
        .map_err(|error| format!("cannot parse health watchdog plist: {error}"))?;
    let Some(dict) = value.as_dictionary() else {
        return Ok(false);
    };
    if dict.get("Label").and_then(PlistValue::as_string) != Some(expected_label) {
        return Ok(false);
    }
    let args = dict
        .get("ProgramArguments")
        .and_then(PlistValue::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(PlistValue::as_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let runs_watchdog_script = args.iter().any(|value| {
        Path::new(value)
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| matches!(name, "health-watchdog.sh" | "watchdog.sh"))
    });
    Ok(runs_watchdog_script && args.contains(&"once"))
}

fn annotate_generation_gc(result: &mut Value, report: Result<GenerationGcReport, String>) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    match report {
        Ok(report) => {
            object.insert("generation_gc_ok".to_owned(), json!(true));
            object.insert("generation_gc_retained".to_owned(), json!(report.retained));
            object.insert("generation_gc_pruned".to_owned(), json!(report.pruned));
        }
        Err(error) => {
            object.insert("generation_gc_ok".to_owned(), json!(false));
            object.insert("generation_gc_detail".to_owned(), json!(error));
        }
    }
}

fn protect_generation_target(target: &str, protected: &mut BTreeSet<String>) {
    if let Some(generation_id) = generation_id_from_target(Path::new(target)) {
        protected.insert(generation_id.to_owned());
    }
}

fn prune_obsolete_generations(paths: &ServicePaths) -> Result<GenerationGcReport, String> {
    let mut protected = BTreeSet::new();
    use crate::migration_journal::ResumeOutcome;
    let migration = crate::migration_journal::inspect_resume_state(&paths.config_dir);
    match migration.outcome {
        ResumeOutcome::None | ResumeOutcome::RolledBack => {}
        ResumeOutcome::AlreadyCommitted => {
            let journal = migration
                .journal
                .ok_or("cannot prune generations with an unreadable committed migration journal")?
                .journal;
            protected.insert(journal.rollback.previous_generation);
        }
        _ => {
            let journal = migration
                .journal
                .ok_or("cannot prune generations with an unreadable migration journal")?
                .journal;
            protected.insert(journal.rollback.previous_generation);
            protected.insert(journal.target_generation);
        }
    }
    if let Some(forward) =
        crate::migration_journal::executor::latest_macos_forward_cutover(&paths.config_dir)?
    {
        protected.insert(forward.journal.rollback.previous_generation);
    }
    if let Some(channel_bytes) =
        read_optional_bounded(&paths.runtime_root.join("channel.json"), 64 * 1024)?
    {
        let channel_val: Value = serde_json::from_slice(&channel_bytes)
            .map_err(|error| format!("cannot parse runtime/channel.json during GC: {error}"))?;
        if channel_val.get("schema_version").and_then(Value::as_u64) != Some(1) {
            return Err("runtime/channel.json has unsupported schema version during GC".to_owned());
        }
        let channel = channel_val
            .get("channel")
            .and_then(Value::as_str)
            .ok_or_else(|| "runtime/channel.json is missing channel during GC".to_owned())?;
        match channel {
            "dev" => {
                let prod_gen = channel_val
                    .get("prod_generation")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        "runtime/channel.json has DEV channel without prod_generation; refusing GC"
                            .to_owned()
                    })?;
                if !crate::single_host::is_valid_managed_generation(prod_gen) {
                    return Err(format!(
                        "runtime/channel.json has invalid prod_generation '{prod_gen}'; refusing GC"
                    ));
                }
                protected.insert(prod_gen.to_owned());
            }
            "prod" => {}
            other => {
                return Err(format!(
                    "runtime/channel.json has invalid channel '{other}' during GC"
                ));
            }
        }
    }
    if let Some(target) = current_target(paths)? {
        let generation_id = generation_id_from_target(&target).ok_or_else(|| {
            format!(
                "runtime/current points outside managed generations: {}",
                target.display()
            )
        })?;
        protected.insert(generation_id.to_owned());
    }

    let store = StateStore::open_in_dir(&paths.config_dir, "state")?;
    for rollback in store.protected_service_rollbacks()? {
        protected.insert(rollback.activated_generation_id);
        if let Some(target) = rollback.previous_current_target.as_deref() {
            protect_generation_target(target, &mut protected);
        }
    }
    protected.extend(app_tx::protected_app_transaction_generations(paths)?);

    match fs::symlink_metadata(&paths.guardians_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "guardian root is not a managed directory: {}",
                    paths.guardians_dir.display()
                ));
            }
            for entry in fs::read_dir(&paths.guardians_dir)
                .map_err(|error| format!("cannot list guardian transactions: {error}"))?
            {
                let entry = entry
                    .map_err(|error| format!("cannot inspect guardian transaction: {error}"))?;
                let entry_type = entry
                    .file_type()
                    .map_err(|error| format!("cannot inspect guardian entry type: {error}"))?;
                if entry_type.is_symlink() {
                    return Err(format!(
                        "guardian transaction must not be a symlink: {}",
                        entry.path().display()
                    ));
                }
                if !entry_type.is_dir() {
                    continue;
                }
                let transaction_id = entry.file_name().to_string_lossy().into_owned();
                if !valid_guardian_transaction_id(&transaction_id) {
                    continue;
                }
                let guardian = read_guardian_record(paths, &transaction_id)?;
                if matches!(
                    guardian.state.as_str(),
                    "armed" | "watching" | "recovering" | "expired_parent_alive"
                ) {
                    if let Some(generation_id) = guardian.candidate_generation_id {
                        protected.insert(generation_id);
                    }
                    if let Some(target) = guardian.previous_current_target.as_deref() {
                        protect_generation_target(target, &mut protected);
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "cannot inspect guardian root {}: {error}",
                paths.guardians_dir.display()
            ));
        }
    }

    match fs::symlink_metadata(&paths.generations_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "runtime generations root is not a managed directory: {}",
                    paths.generations_dir.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(GenerationGcReport {
                retained: Vec::new(),
                pruned: Vec::new(),
            });
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect runtime generations root {}: {error}",
                paths.generations_dir.display()
            ));
        }
    }

    let mut retained = Vec::new();
    let mut obsolete = Vec::new();
    for entry in fs::read_dir(&paths.generations_dir)
        .map_err(|error| format!("cannot list runtime generations: {error}"))?
    {
        let entry = entry.map_err(|error| format!("cannot inspect runtime generation: {error}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("rust-") {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|error| format!("cannot inspect runtime generation type: {error}"))?;
        if file_type.is_symlink() {
            return Err(format!(
                "runtime generation must not be a symlink: {}",
                entry.path().display()
            ));
        }
        if !file_type.is_dir() {
            continue;
        }
        if protected.contains(&name) {
            retained.push(name);
        } else {
            obsolete.push((name, entry.path()));
        }
    }

    retained.sort();
    obsolete.sort_by(|left, right| left.0.cmp(&right.0));
    let mut pruned = Vec::with_capacity(obsolete.len());
    for (generation_id, path) in obsolete {
        fs::remove_dir_all(&path).map_err(|error| {
            format!(
                "cannot prune obsolete runtime generation {}: {error}",
                path.display()
            )
        })?;
        pruned.push(generation_id);
    }
    Ok(GenerationGcReport { retained, pruned })
}

fn prepare_generation(paths: &ServicePaths) -> Result<PreparedGeneration, String> {
    ensure_secure_dir(&paths.config_dir)?;
    ensure_secure_dir(&paths.runtime_root)?;
    ensure_secure_dir(&paths.generations_dir)?;
    let sha256 = file_sha256(&paths.source_binary)?;
    let generation_id = format!("rust-{}", &sha256[..16]);
    let generation_dir = paths.generations_dir.join(&generation_id);
    ensure_secure_dir(&generation_dir)?;
    let binary = generation_dir.join("herdr-mcp");
    if matches!(fs::symlink_metadata(&binary), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        atomic_copy_executable(&paths.source_binary, &binary)?;
    }
    let copied = file_sha256(&binary)?;
    if copied != sha256 {
        return Err("runtime generation checksum mismatch after copy".to_owned());
    }
    Ok(PreparedGeneration {
        generation_id,
        sha256,
        binary,
    })
}

fn switch_current(paths: &ServicePaths, generation: &PreparedGeneration) -> Result<(), String> {
    switch_current_generation_id(paths, &generation.generation_id)
}

fn switch_current_generation_id(paths: &ServicePaths, generation_id: &str) -> Result<(), String> {
    let target = PathBuf::from("generations").join(generation_id);
    if let Some(existing) = current_target(paths)?
        && !is_owned_generation_target(&existing)
    {
        return Err(format!(
            "runtime/current points outside managed generations: {}",
            existing.display()
        ));
    }
    let temp = paths
        .runtime_root
        .join(format!(".current-{}-{}", std::process::id(), now_ms_i64()));
    if temp.exists() {
        return Err(format!(
            "temporary generation link already exists: {}",
            temp.display()
        ));
    }
    symlink(&target, &temp)
        .map_err(|error| format!("cannot create generation symlink: {error}"))?;
    fs::rename(&temp, &paths.current_link)
        .map_err(|error| format!("cannot activate generation symlink: {error}"))?;
    Ok(())
}

fn current_target(paths: &ServicePaths) -> Result<Option<PathBuf>, String> {
    match fs::symlink_metadata(&paths.current_link) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::read_link(&paths.current_link)
                .map_err(|error| format!("cannot read runtime/current symlink: {error}"))?;
            Ok(Some(target))
        }
        Ok(_) => Err("runtime/current exists but is not a symlink".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot inspect runtime/current: {error}")),
    }
}

fn is_owned_generation_target(target: &Path) -> bool {
    let mut components = target.components();
    matches!(components.next(), Some(Component::Normal(value)) if value == OsStr::new("generations"))
        && matches!(components.next(), Some(Component::Normal(value)) if value.to_string_lossy().starts_with("rust-"))
        && components.next().is_none()
}

fn generation_id_from_target(target: &Path) -> Option<&str> {
    let mut components = target.components();
    if !matches!(components.next(), Some(Component::Normal(value)) if value == OsStr::new("generations"))
    {
        return None;
    }
    let id = match components.next() {
        Some(Component::Normal(value)) => value.to_str()?,
        _ => return None,
    };
    (id.starts_with("rust-") && components.next().is_none()).then_some(id)
}

fn restore_current(paths: &ServicePaths, previous: Option<&Path>) -> Result<(), String> {
    match previous {
        Some(previous) => {
            if !is_owned_generation_target(previous) {
                return Err("refusing to restore unmanaged runtime/current target".to_owned());
            }
            let temp = paths.runtime_root.join(format!(
                ".rollback-current-{}-{}",
                std::process::id(),
                now_ms_i64()
            ));
            symlink(previous, &temp)
                .map_err(|error| format!("cannot create rollback generation symlink: {error}"))?;
            fs::rename(&temp, &paths.current_link)
                .map_err(|error| format!("cannot restore runtime/current: {error}"))
        }
        None => {
            if paths.current_link.exists() || fs::symlink_metadata(&paths.current_link).is_ok() {
                fs::remove_file(&paths.current_link)
                    .map_err(|error| format!("cannot remove runtime/current: {error}"))?;
            }
            Ok(())
        }
    }
}

fn remove_current_if_owned(paths: &ServicePaths) -> Result<(), String> {
    let Some(target) = current_target(paths)? else {
        return Ok(());
    };
    if !is_owned_generation_target(&target) {
        return Err("refusing to remove unmanaged runtime/current target".to_owned());
    }
    fs::remove_file(&paths.current_link)
        .map_err(|error| format!("cannot remove runtime/current: {error}"))
}

fn rollback_install(
    paths: &ServicePaths,
    rollback: &RollbackState,
    server_bootout_pending: bool,
) -> Result<(), String> {
    settle_service_for_restore(&paths.service_label, server_bootout_pending)?;
    match rollback.server_plist.as_deref() {
        Some(bytes) => atomic_write_fsynced(&paths.plist, bytes, 0o600)?,
        None => remove_regular_file(&paths.plist)?,
    }
    restore_current(paths, rollback.previous_current.as_deref())?;
    if let Some(bytes) = rollback.watchdog_plist.as_deref() {
        atomic_write_fsynced(&paths.watchdog_plist, bytes, 0o600)?;
    }
    if rollback.server_was_loaded && rollback.server_plist.is_some() {
        bootstrap_with_retry(&paths.plist, &paths.service_label)?;
    }
    if rollback.watchdog_was_loaded && rollback.watchdog_plist.is_some() {
        bootstrap_with_retry(&paths.watchdog_plist, &paths.watchdog_label)?;
    }
    Ok(())
}

fn backup_bytes(paths: &ServicePaths, kind: &str, bytes: &[u8]) -> Result<String, String> {
    ensure_secure_dir(&paths.backups_dir)?;
    let path = paths.backups_dir.join(format!(
        "{}.{kind}.{}.plist",
        paths.service_label,
        now_ms_i64()
    ));
    atomic_write_fsynced(&path, bytes, 0o600)?;
    Ok(path.to_string_lossy().into_owned())
}

fn read_owned_backup(paths: &ServicePaths, value: &str) -> Result<Vec<u8>, String> {
    let path = PathBuf::from(value);
    if path.parent() != Some(paths.backups_dir.as_path()) {
        return Err(format!(
            "rollback backup is outside managed backup directory: {}",
            path.display()
        ));
    }
    read_optional_bounded(&path, 256 * 1024)?
        .ok_or_else(|| format!("rollback backup is missing: {}", path.display()))
}

fn restore_current_rust_after_failed_rollback(
    paths: &ServicePaths,
    current_plist: &[u8],
    current_target: &Path,
    current_was_loaded: bool,
    current_bootout_pending: bool,
) -> Result<(), String> {
    if is_loaded(&paths.watchdog_label) {
        bootout(WATCHDOG_LABEL)?;
    }
    remove_regular_file(&paths.watchdog_plist)?;
    settle_service_for_restore(&paths.service_label, current_bootout_pending)?;
    let current_descriptor = describe_service(Some(current_plist), paths)?;
    atomic_write_fsynced(&paths.plist, current_plist, 0o600)?;
    restore_current(paths, Some(current_target))?;
    if current_was_loaded {
        bootstrap_with_retry(&paths.plist, &paths.service_label)?;
        wait_for_service_health(&current_descriptor, paths.port, &paths.service_label)?;
    }
    Ok(())
}

fn read_optional_bounded(path: &Path, max: usize) -> Result<Option<Vec<u8>>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if metadata.len() > max as u64 {
        return Err(format!("{} exceeds {} bytes", path.display(), max));
    }
    fs::read(path)
        .map(Some)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))
}

fn remove_regular_file(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            fs::remove_file(path)
                .map_err(|error| format!("cannot remove {}: {error}", path.display()))
        }
        Ok(_) => Err(format!(
            "refusing to remove non-regular path {}",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

fn atomic_copy_executable(source: &Path, target: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "runtime binary has no parent directory".to_owned())?;
    ensure_secure_dir(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(target)
        && metadata.file_type().is_symlink()
    {
        return Err(format!(
            "runtime binary {} must not be a symlink",
            target.display()
        ));
    }
    let bytes = fs::read(source)
        .map_err(|error| format!("cannot read source runtime {}: {error}", source.display()))?;
    atomic_write_fsynced(target, &bytes, 0o700)
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    let mut file =
        File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("cannot hash {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn secure_token_hex() -> Result<String, String> {
    let mut bytes = [0_u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|error| format!("cannot read secure random token: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn now_ms_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn target(label: &str) -> String {
    format!("{}/{}", domain(), label)
}

fn is_loaded(label: &str) -> bool {
    Command::new("/bin/launchctl")
        .args(["print", &target(label)])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn wait_launchd_absent(label: &str, budget: Duration) -> Result<(), String> {
    let deadline = Instant::now() + budget;
    loop {
        if !is_loaded(label) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "launchd service {label} remained loaded for {}ms after bootout",
                budget.as_millis()
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_host_stopped(label: &str, pid: u64) -> Result<(), String> {
    let pid = i32::try_from(pid).map_err(|_| "invalid managed host PID")?;
    let deadline = Instant::now() + LAUNCHD_BOOTOUT_BUDGET;
    loop {
        let exited = unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if exited && crate::link::ownership::launchd_label_loaded_state(label) == Some(false) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "could not prove host {pid} and launchd job {label} stopped"
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn request_bootout(label: &str) -> Result<bool, String> {
    if !is_loaded(label) {
        return Ok(false);
    }
    run_launchctl([OsStr::new("bootout"), OsStr::new(&target(label))])?;
    Ok(true)
}

fn settle_service_for_restore(label: &str, bootout_pending: bool) -> Result<(), String> {
    settle_service_for_restore_with(
        bootout_pending,
        || is_loaded(label),
        || {
            if request_bootout(label)? {
                wait_launchd_absent(label, LAUNCHD_RECOVERY_BUDGET)?;
            }
            Ok(())
        },
        || wait_launchd_absent(label, LAUNCHD_RECOVERY_BUDGET),
    )
}

fn settle_service_for_restore_with<Loaded, Stop, AwaitPending>(
    bootout_pending: bool,
    mut is_loaded: Loaded,
    mut stop: Stop,
    mut await_pending: AwaitPending,
) -> Result<(), String>
where
    Loaded: FnMut() -> bool,
    Stop: FnMut() -> Result<(), String>,
    AwaitPending: FnMut() -> Result<(), String>,
{
    if bootout_pending {
        return await_pending();
    }
    if is_loaded() {
        stop()?;
    }
    Ok(())
}

fn bootstrap_with_retry(plist: &Path, label: &str) -> Result<(), String> {
    bootstrap_retry_with(
        &BOOTSTRAP_RETRY_DELAYS,
        || wait_launchd_absent(label, LAUNCHD_ABSENT_BUDGET),
        || {
            run_launchctl([
                OsStr::new("bootstrap"),
                OsStr::new(&domain()),
                plist.as_os_str(),
            ])
            .map(|_| ())
        },
        thread::sleep,
    )
    .map(|_| ())
}

fn bootstrap_retry_with<Absent, Bootstrap, Sleep>(
    delays: &[Duration],
    mut wait_absent: Absent,
    mut bootstrap: Bootstrap,
    mut sleep: Sleep,
) -> Result<usize, String>
where
    Absent: FnMut() -> Result<(), String>,
    Bootstrap: FnMut() -> Result<(), String>,
    Sleep: FnMut(Duration),
{
    let mut last_error = "launchctl bootstrap did not run".to_owned();
    for attempt in 0..=delays.len() {
        match wait_absent().and_then(|_| bootstrap()) {
            Ok(()) => return Ok(attempt + 1),
            Err(error) => last_error = error,
        }
        if let Some(delay) = delays.get(attempt).copied() {
            sleep(delay);
        }
    }
    Err(format!(
        "launchctl bootstrap failed after {} attempts: {last_error}",
        delays.len() + 1
    ))
}

fn bootout(label: &str) -> Result<(), String> {
    if request_bootout(label)? {
        wait_launchd_absent(label, LAUNCHD_BOOTOUT_BUDGET)?;
    }
    Ok(())
}

fn kickstart(label: &str) -> Result<(), String> {
    run_launchctl([
        OsStr::new("kickstart"),
        OsStr::new("-k"),
        OsStr::new(&target(label)),
    ])
    .map(|_| ())
}

fn run_launchctl<I, S>(args: I) -> Result<Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new("/bin/launchctl")
        .args(args)
        .output()
        .map_err(|error| format!("cannot execute launchctl: {error}"))?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim().chars().take(400).collect::<String>();
    Err(format!("launchctl failed: {detail}"))
}

fn legacy_health_version_for_payload(payload_binary: &Path) -> Result<Option<String>, String> {
    let output = Command::new(payload_binary)
        .arg("version")
        .output()
        .map_err(|error| {
            format!(
                "cannot probe install payload version {}: {error}",
                payload_binary.display()
            )
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr)
            .trim()
            .chars()
            .take(400)
            .collect::<String>();
        return Err(format!(
            "install payload version probe failed for {}: {detail}",
            payload_binary.display()
        ));
    }
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    let version = first
        .strip_prefix("herdr-mcp ")
        .ok_or_else(|| format!("unexpected install payload version output: {first}"))?;
    legacy_health_version_from_version(version)
}

fn legacy_health_version_from_version(version: &str) -> Result<Option<String>, String> {
    let parsed = Version::parse(version)
        .map_err(|error| format!("invalid install payload version {version}: {error}"))?;
    if (parsed.major, parsed.minor, parsed.patch) >= (0, 4, 3) {
        return Ok(None);
    }
    if parsed == Version::new(0, 4, 2) {
        return Ok(Some(version.to_owned()));
    }
    Err(format!(
        "install payload version {version} predates the qualified v0.4.2 rollback health contract"
    ))
}

fn parse_launchd_service_pid(output: &str) -> Option<u64> {
    output.lines().find_map(|line| {
        let line = line.trim();
        let value = line.strip_prefix("pid = ")?;
        value.parse::<u64>().ok().filter(|pid| *pid > 0)
    })
}

fn launchd_service_pid(label: &str) -> Option<u64> {
    let output = Command::new("/bin/launchctl")
        .args(["print", &target(label)])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_launchd_service_pid(&String::from_utf8_lossy(&output.stdout))
}

fn wait_for_launchd_started(service_label: &str) -> Result<(), String> {
    let deadline = Instant::now() + LAUNCHD_START_BUDGET;
    while Instant::now() < deadline {
        if launchd_service_pid(service_label).is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!(
        "launchd service {service_label} did not start within {}s",
        LAUNCHD_START_BUDGET.as_secs()
    ))
}

fn fetch_health_payload(port: u16) -> Option<Value> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
        .ok()?;
    client
        .get(format!("http://127.0.0.1:{port}/health"))
        .send()
        .ok()
        .filter(|response| response.status().is_success())
        .and_then(|response| response.text().ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
}

fn running_source_commit(port: u16) -> Option<String> {
    let health = fetch_health_payload(port)?;
    let build = health.get("build")?;
    build
        .get("source_commit")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            build
                .get("commit")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty() && *value != "unknown")
                .map(str::to_owned)
        })
}

fn health_once_for_generation(port: u16, expected_generation: Option<&str>) -> bool {
    fetch_health_payload(port)
        .is_some_and(|value| health_payload_matches_generation(&value, expected_generation))
}

fn health_payload_matches_generation(value: &Value, expected_generation: Option<&str>) -> bool {
    value.get("ok").and_then(Value::as_bool) == Some(true)
        && expected_generation.is_none_or(|expected| {
            value.get("runtime_generation").and_then(Value::as_str) == Some(expected)
        })
}

fn health_payload_matches_legacy(value: &Value, expected_version: &str, expected_pid: u64) -> bool {
    value.get("ok").and_then(Value::as_bool) == Some(true)
        && value.get("runtime_generation").is_none()
        && value.get("version").and_then(Value::as_str) == Some(expected_version)
        && value
            .get("build")
            .and_then(|build| build.get("pid"))
            .and_then(Value::as_u64)
            == Some(expected_pid)
}

fn health_once_for_identity(
    port: u16,
    expected_generation: Option<&str>,
    legacy_health_version: Option<&str>,
    service_label: &str,
) -> bool {
    let Some(value) = fetch_health_payload(port) else {
        return false;
    };
    if value.get("runtime_generation").is_some() || legacy_health_version.is_none() {
        return health_payload_matches_generation(&value, expected_generation);
    }
    let Some(expected_pid) = launchd_service_pid(service_label) else {
        return false;
    };
    health_payload_matches_legacy(
        &value,
        legacy_health_version.expect("legacy version checked above"),
        expected_pid,
    )
}

fn mcp_discover_once(descriptor: &ServiceDescriptor, port: u16) -> bool {
    let Some(token) = descriptor
        .env
        .get("HERDR_MCP_TOKEN")
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(900))
        .build()
    {
        Ok(client) => client,
        Err(_) => return false,
    };
    client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":"service-health","method":"server/discover","params":{}}"#)
        .send()
        .ok()
        .filter(|response| response.status().is_success())
        .and_then(|response| response.text().ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|value| value.get("result").is_some())
}

fn wait_for_service_health(
    descriptor: &ServiceDescriptor,
    port: u16,
    service_label: &str,
) -> Result<(), String> {
    wait_for_launchd_started(service_label)?;
    let deadline = Instant::now() + HEALTH_BUDGET;
    while Instant::now() < deadline {
        let healthy = match descriptor.kind {
            ServiceKind::Rust if descriptor.layout.is_some_and(ServiceLayout::is_single_host) => {
                descriptor
                    .env
                    .get("HERDR_MCP_RUNTIME_GENERATION")
                    .zip(launchd_service_pid(service_label))
                    .is_some_and(|(generation, pid)| {
                        fetch_health_payload(port)
                            .is_some_and(|health| host_health_matches(&health, generation, pid))
                    })
            }
            ServiceKind::Rust => health_once_for_generation(
                port,
                descriptor
                    .env
                    .get("HERDR_MCP_RUNTIME_GENERATION")
                    .map(String::as_str),
            ),
            ServiceKind::Node => mcp_discover_once(descriptor, port),
            _ => false,
        };
        if healthy {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(150));
    }
    Err(format!(
        "restored {} service did not become healthy on 127.0.0.1:{port} within {}s",
        service_kind_name(&descriptor.kind),
        HEALTH_BUDGET.as_secs()
    ))
}

fn wait_for_precommit_candidate_health(
    port: u16,
    service_label: &str,
    expected_generation: &str,
    tx_id: &str,
) -> Result<u64, String> {
    wait_for_launchd_started(service_label)?;
    let deadline = Instant::now() + HEALTH_BUDGET;
    while Instant::now() < deadline {
        if let Some(pid) = launchd_service_pid(service_label)
            && fetch_health_payload(port).is_some_and(|health| {
                host_precommit_health_matches(&health, expected_generation, pid, tx_id)
            })
        {
            return Ok(pid);
        }
        thread::sleep(Duration::from_millis(150));
    }
    Err(format!(
        "precommit candidate host for transaction {tx_id} (generation {expected_generation}) did not become health-ready on 127.0.0.1:{port} within {}s",
        HEALTH_BUDGET.as_secs()
    ))
}

pub(crate) fn host_precommit_health_matches(
    health: &Value,
    generation: &str,
    pid: u64,
    tx_id: &str,
) -> bool {
    let host = &health["single_host"];
    let precommit = &health["precommit"];
    health_payload_matches_generation(health, Some(generation))
        && host["mode"] == "single_host"
        && host["pid"].as_u64() == Some(pid)
        && host["precommit_health_only"] == true
        && host["business_admitted"] == false
        && host["supervision"]["crash_loop"] == false
        && host["subsystems"]["mcp"]["state"] == "precommit_health_only"
        && host["subsystems"]["mcp"]["running"] == false
        && host["subsystems"]["supervisor"]["state"] == "absent"
        && host["subsystems"]["link"]["state"] == "absent"
        && host["subsystems"]["tcc"]["running"] == true
        && precommit["mode"] == "health_only"
        && precommit["transaction_id"] == tx_id
        && precommit["generation_id"] == generation
        && precommit["pid"].as_u64() == Some(pid)
        && precommit["business_admitted"] == false
}

fn host_health_matches(health: &Value, generation: &str, pid: u64) -> bool {
    let host = &health["single_host"];
    let subsystems = &host["subsystems"];
    let link = &subsystems["link"];
    health_payload_matches_generation(health, Some(generation))
        && host["mode"] == "single_host"
        && host["pid"].as_u64() == Some(pid)
        && host["supervision"]["crash_loop"] == false
        && subsystems["mcp"]["state"] == "ready"
        && matches!(
            subsystems["supervisor"]["state"].as_str(),
            Some("ready" | "absent")
        )
        && subsystems["tcc"]["running"] == true
        && match link["configured"].as_bool() {
            Some(true) => link["state"] == "ready" && link["transport_state"] == "online",
            Some(false) => link["state"] == "absent",
            None => false,
        }
}

fn single_host_supervisor_health_matches(health: &Value, generation: &str, pid: u64) -> bool {
    let supervisor = &health["single_host"]["subsystems"]["supervisor"];
    host_health_matches(health, generation, pid)
        && supervisor["running"].as_bool() == Some(true)
        && supervisor["state"].as_str() == Some("ready")
        && supervisor["crash_loop"].as_bool() != Some(true)
}

fn wait_for_generation_health(
    port: u16,
    generation: &str,
    legacy_health_version: Option<&str>,
    service_label: &str,
) -> Result<(), String> {
    wait_for_launchd_started(service_label)?;
    let deadline = Instant::now() + HEALTH_BUDGET;
    while Instant::now() < deadline {
        if health_once_for_identity(port, Some(generation), legacy_health_version, service_label) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(150));
    }
    Err(format!(
        "Rust service generation {generation} did not become healthy on 127.0.0.1:{port} within {}s",
        HEALTH_BUDGET.as_secs()
    ))
}

pub(super) fn project_lifecycle(
    req: super::lifecycle_probe::LifecycleRequest<'_>,
    home: &Path,
    config: &Path,
    instance: &InstanceId,
    executable: &Path,
    caller_state: Option<&Path>,
    default_candidate: &Path,
) -> super::lifecycle_probe::LifecycleIntent {
    let p = ServicePaths::for_values(
        instance.clone(),
        home.into(),
        config.into(),
        executable.into(),
        executable.into(),
        config.join("herdr.sock"),
    );
    app_tx::lifecycle_intent::project_with_roots(&p, req, caller_state, default_candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn user_updates_host_with_one_link_and_recovers_exact_previous_service() {
        use crate::updater_store::{UpdateJobRecord, UpdateStore};

        if crate::service_lifecycle::probe_gui_domain_active().map(|(active, _)| active) != Ok(true)
        {
            eprintln!("SKIP single-host update: user launchd GUI domain is unavailable");
            return;
        }
        let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/herdr-mcp");
        let binary = env::var_os("HERDR_TEST_UPDATE_BINARY")
            .map(PathBuf::from)
            .unwrap_or(binary);
        assert!(
            binary.is_file(),
            "build the runtime binary before running this test"
        );
        let root = root("p14d");
        let home = root.join("home");
        let config = root.join("config");
        let instance = InstanceId::parse(&format!("p14d-{}", std::process::id())).unwrap();
        let source = root.join("source");
        let mut paths = ServicePaths::for_values(
            instance.clone(),
            home.clone(),
            config.clone(),
            source.clone(),
            binary.clone(),
            root.join("herdr.sock"),
        );
        assert_eq!(
            crate::link::ownership::launchd_label_loaded_state(&paths.service_label),
            Some(false)
        );
        struct Cleanup<'a>(&'a Path, &'a str);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                if let Some(pid) = launchd_service_pid(self.1) {
                    let _ = request_bootout(self.1);
                    let _ = wait_host_stopped(self.1, pid);
                } else {
                    let _ = request_bootout(self.1);
                }
                let _ = fs::remove_dir_all(self.0);
            }
        }
        let cleanup_label = paths.service_label.clone();
        let _cleanup = Cleanup(&root, &cleanup_label);
        fs::create_dir_all(&root).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (edge_addr, edge, _edge_server) =
            runtime.block_on(crate::host::tests::spawn_counted_fake_edge());
        let sign = |path: &Path, identifier: &str| {
            assert!(
                Command::new("/usr/bin/codesign")
                    .args(["--force", "--sign", "-", "--identifier", identifier])
                    .arg(path)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        fs::copy(&binary, &source).unwrap();
        assert!(
            Command::new("/usr/bin/strip")
                .arg(&source)
                .output()
                .unwrap()
                .status
                .success()
        );
        sign(&source, "isolated.p14d.source");
        let initial = prepare_generation(&paths).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        let mut host_env = service_environment(&paths, &BTreeMap::new(), &initial).unwrap();
        host_env.remove("HERDR_EXTENSION_IPC_SOCKET");
        host_env.extend([
            ("HERDR_MCP_RUNTIME_BACKEND".into(), "none".into()),
            ("HERDR_EDGE_URL".into(), format!("ws://{edge_addr}/ws")),
            (
                "HERDR_WORKSTATION_ID".into(),
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            ),
            ("HERDR_LINK_TOKEN".into(), "isolated-link-token".into()),
            ("NO_PROXY".into(), "127.0.0.1,localhost,::1".into()),
        ]);
        let plist = encode_service_plist_for_layout(&paths, &host_env, ServiceLayout::SingleHostV1)
            .unwrap();
        atomic_write_fsynced(&paths.plist, &plist, 0o600).unwrap();
        switch_current(&paths, &initial).unwrap();
        {
            let mut state = StateStore::open_in_dir(&config, "state").unwrap();
            state
                .stage_runtime_generation(
                    &initial.generation_id,
                    initial.binary.to_str().unwrap(),
                    &initial.sha256,
                    "isolated",
                    1,
                )
                .unwrap();
            state
                .activate_runtime_generation(&initial.generation_id, 2)
                .unwrap();
        }
        bootstrap_with_retry(&paths.plist, &paths.service_label).unwrap();
        wait_for_service_health(
            &describe_service(Some(&plist), &paths).unwrap(),
            paths.port,
            &paths.service_label,
        )
        .unwrap_or_else(|error| {
            panic!(
                "{error}; {:?}",
                fetch_health_payload(paths.port).map(|health| health["single_host"].clone())
            )
        });

        let runtime_paths = RuntimePaths {
            instance: instance.clone(),
            config_dir: config.clone(),
            config_file: config.join("config.json"),
            dev_state_dir: root.join("dev"),
            herdr_socket: Some(paths.herdr_socket.clone()),
        };
        let store = UpdateStore::open(&runtime_paths).unwrap();
        let run_update = |id: &str, payload: &Path, detail: &str| {
            let job_folder = config.join("update/jobs").join(id);
            fs::create_dir_all(&job_folder).unwrap();
            let staged = job_folder.join("herdr-mcp");
            fs::copy(payload, &staged).unwrap();
            store
                .create_update_job(&UpdateJobRecord {
                    job_id: id.into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    target: "isolated".into(),
                    asset_name: "herdr-mcp".into(),
                    sha256: file_sha256(&staged).unwrap(),
                    binary_path: staged.to_str().unwrap().into(),
                    state_schema_source: crate::state_store::SCHEMA_VERSION,
                    state_schema_target: crate::state_store::SCHEMA_VERSION,
                    state: "queued".into(),
                    detail: Some(detail.into()),
                    worker_pid: None,
                    created_at: now_ms_i64(),
                    updated_at: now_ms_i64(),
                })
                .unwrap();
            let mut command = Command::new(&binary);
            command
                .args(["update", "worker", "--job", id])
                .env_clear()
                .env("HOME", &home)
                .env("HERDR_MCP_CONFIG_DIR", &config)
                .env("HERDR_MCP_STATE_DIR", &config)
                .env("HERDR_MCP_INSTANCE", instance.name().unwrap())
                .env("HERDR_SOCKET_PATH", &paths.herdr_socket)
                .env("PATH", "/usr/bin:/bin")
                .env("NO_PROXY", "127.0.0.1,localhost,::1")
                .env("TMPDIR", std::env::temp_dir());
            crate::child_process::run_bounded_output(
                &mut command,
                Duration::from_secs(85),
                64 * 1024,
            )
            .unwrap()
            .unwrap()
        };

        let target = root.join("target");
        fs::copy(&source, &target).unwrap();
        sign(&target, "isolated.p14d.target");
        let previous_pid = launchd_service_pid(&paths.service_label).unwrap();
        let pause = run_update("upd-p14d-pause", &source, "verified candidate staged");
        assert_eq!(
            pause.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&pause.stderr)
        );
        assert_eq!(
            launchd_service_pid(&paths.service_label),
            Some(previous_pid)
        );
        assert_eq!(fs::read(&paths.plist).unwrap(), plist);
        let paused = crate::tcc_auth::persisted_tcc_update_pause(&config).unwrap();
        assert_eq!(
            paused.authorization_state,
            crate::single_host::TccAuthorizationState::Unknown
        );
        assert_eq!(
            current_target(&paths).unwrap().unwrap(),
            PathBuf::from("generations").join(&initial.generation_id)
        );
        let output = run_update(
            "upd-p14d-apply",
            &target,
            crate::updater::STAGED_FORCED_UPDATE,
        );
        assert!(
            output.status.success(),
            "update failed: {}",
            store
                .update_job("upd-p14d-apply")
                .unwrap()
                .unwrap()
                .detail
                .unwrap()
        );
        let committed_plist = fs::read(&paths.plist).unwrap();
        let committed_target = current_target(&paths).unwrap().unwrap();
        assert_ne!(committed_plist, plist);
        assert_ne!(
            launchd_service_pid(&paths.service_label),
            Some(previous_pid)
        );
        let ready = StateStore::open_in_dir(&config, "state")
            .unwrap()
            .latest_ready_service_rollback()
            .unwrap()
            .unwrap();
        assert_eq!(
            ready.previous_current_target.as_deref(),
            Some(format!("generations/{}", initial.generation_id).as_str())
        );
        assert_eq!(fs::read(ready.server_plist_backup.unwrap()).unwrap(), plist);
        assert!(initial.binary.is_file());
        assert_eq!(edge.max_live.load(Ordering::SeqCst), 1);
        assert_eq!(edge.sessions.load(Ordering::SeqCst), 2);
        assert!(
            store
                .update_job("upd-p14d-apply")
                .unwrap()
                .unwrap()
                .detail
                .unwrap()
                .contains("explicit update apply --force")
        );
        assert!(crate::tcc_auth::persisted_tcc_update_pause(&config).is_none());

        use crate::migration_journal::{executor, tests::synthetic_valid_inventory};
        let lease = ServiceMutationLease::acquire(&config).unwrap();
        let journal_target = "rust-0000000000000001";
        let journal_source = "rust-0000000000000002";
        executor::open_planned(
            &config,
            &lease,
            journal_target,
            &synthetic_valid_inventory(journal_source),
            crate::tcc_auth::unix_now_ms(),
        )
        .unwrap();
        for generation in [journal_source, journal_target] {
            create_generation_dir(&paths, generation);
        }
        let report = prune_obsolete_generations(&paths).unwrap();
        assert!(
            report
                .retained
                .iter()
                .any(|generation| generation == journal_source)
        );
        assert!(
            report
                .retained
                .iter()
                .any(|generation| generation == journal_target)
        );
        drop(lease);

        let broken = root.join("broken");
        let version = Command::new(&binary).arg("version").output().unwrap();
        fs::write(
            &broken,
            format!(
                "#!/bin/sh\nif [ \"$1\" = version ]; then cat <<'EOF'\n{}EOF\nelse exit 1; fi\n",
                String::from_utf8(version.stdout).unwrap()
            ),
        )
        .unwrap();
        fs::set_permissions(&broken, fs::Permissions::from_mode(0o700)).unwrap();
        paths.source_binary = broken.clone();
        let output = run_update(
            "upd-p14d-failure",
            &broken,
            crate::updater::STAGED_FORCED_UPDATE,
        );
        assert!(!output.status.success());
        assert!(
            store
                .update_job("upd-p14d-failure")
                .unwrap()
                .unwrap()
                .detail
                .unwrap()
                .contains("was rolled back")
        );
        assert_eq!(fs::read(&paths.plist).unwrap(), committed_plist);
        assert_eq!(current_target(&paths).unwrap(), Some(committed_target));
        assert_eq!(edge.max_live.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn health_generation_gate_rejects_a_healthy_old_listener() {
        let old = json!({ "ok": true, "runtime_generation": "rust-old" });
        let new = json!({ "ok": true, "runtime_generation": "rust-new" });
        assert!(health_payload_matches_generation(&old, None));
        assert!(!health_payload_matches_generation(&old, Some("rust-new")));
        assert!(health_payload_matches_generation(&new, Some("rust-new")));
        assert!(!health_payload_matches_generation(
            &json!({ "ok": true }),
            Some("rust-new")
        ));
    }

    #[test]
    fn legacy_health_gate_requires_version_pid_and_absent_generation() {
        let legacy = json!({
            "ok": true,
            "version": "0.4.2",
            "build": {"pid": 4242}
        });
        assert!(health_payload_matches_legacy(&legacy, "0.4.2", 4242));
        assert!(!health_payload_matches_legacy(&legacy, "0.4.1", 4242));
        assert!(!health_payload_matches_legacy(&legacy, "0.4.2", 4343));
        assert!(!health_payload_matches_legacy(
            &json!({"ok": true, "version": "0.4.2"}),
            "0.4.2",
            4242
        ));
        assert!(!health_payload_matches_legacy(
            &json!({
                "ok": true,
                "version": "0.4.2",
                "runtime_generation": "rust-stale",
                "build": {"pid": 4242}
            }),
            "0.4.2",
            4242
        ));
    }

    #[test]
    fn legacy_payload_version_gate_is_exactly_v042() {
        assert_eq!(
            legacy_health_version_from_version("0.4.2").unwrap(),
            Some("0.4.2".to_owned())
        );
        assert_eq!(legacy_health_version_from_version("0.4.3").unwrap(), None);
        assert_eq!(
            legacy_health_version_from_version("0.4.3-dev").unwrap(),
            None
        );
        assert!(legacy_health_version_from_version("0.4.1").is_err());
        assert!(legacy_health_version_from_version("not-a-version").is_err());
    }

    #[test]
    fn launchd_pid_parser_uses_positive_job_pid() {
        let output = "gui/501/dev.herdr-mcp.server = {\n\tstate = running\n\tpid = 75834\n}";
        assert_eq!(parse_launchd_service_pid(output), Some(75834));
        assert_eq!(parse_launchd_service_pid("pid = 0"), None);
        assert_eq!(parse_launchd_service_pid("state = running"), None);
    }

    #[test]
    fn launchd_start_budget_exceeds_the_configured_throttle() {
        assert!(
            LAUNCHD_START_BUDGET > Duration::from_secs(LAUNCHD_THROTTLE_SECONDS),
            "launchd must get a bounded start phase before runtime health timing begins"
        );
    }

    #[test]
    fn named_instance_never_writes_default_plist_or_port() {
        let root = root("instance-a");
        let home = root.join("home");
        let config_a = home.join(".config/herdr-mcp-uat");
        let config_b = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config_a).unwrap();
        fs::create_dir_all(&config_b).unwrap();
        let source = root.join("herdr-mcp-source");
        fs::write(&source, b"rust-binary-fixture").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = home.join(".config/herdr/herdr.sock");
        let a = ServicePaths::for_values(
            InstanceId::parse("uat").unwrap(),
            home.clone(),
            config_a,
            source.clone(),
            source.clone(),
            socket.clone(),
        );
        let b = ServicePaths::for_values(
            InstanceId::default_instance(),
            home,
            config_b,
            source.clone(),
            source,
            socket,
        );
        assert_ne!(a.plist, b.plist);
        assert_ne!(a.service_label, b.service_label);
        assert_ne!(a.port, b.port);
        assert_eq!(b.service_label, SERVICE_LABEL);
        assert_eq!(b.port, DEFAULT_PORT);
        assert_ne!(a.port, 8772);
        assert!(
            a.plist
                .to_string_lossy()
                .contains("dev.herdr-mcp.uat.server")
        );
        assert_ne!(a.plist.file_name(), b.plist.file_name());
        let generation = prepare_generation(&a).unwrap();
        let env = service_environment(&a, &BTreeMap::new(), &generation).unwrap();
        assert_eq!(
            env.get("HERDR_MCP_TCC_BROKER").map(String::as_str),
            Some("1")
        );
        let plist = encode_service_plist(&a, &env).unwrap();
        let value = PlistValue::from_reader(Cursor::new(&plist)).unwrap();
        let dict = value.as_dictionary().unwrap();
        assert_eq!(
            dict.get("Label").and_then(PlistValue::as_string),
            Some(a.service_label.as_str())
        );
        assert_ne!(
            dict.get("Label").and_then(PlistValue::as_string),
            Some(SERVICE_LABEL)
        );
        assert_eq!(
            dict.get("KeepAlive").and_then(PlistValue::as_boolean),
            Some(true)
        );
        assert_eq!(
            dict.get("ThrottleInterval")
                .and_then(PlistValue::as_unsigned_integer),
            Some(10)
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn explicit_payload_keeps_orchestrator_identity_separate() {
        let root = root("payload-orchestrator-split");
        let home = root.join("home");
        let config = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config).unwrap();
        let payload = root.join("prod-payload");
        let orchestrator = root.join("current-orchestrator");
        fs::write(&payload, b"old-prod-payload").unwrap();
        fs::write(&orchestrator, b"new-v043-orchestrator").unwrap();
        fs::set_permissions(&payload, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&orchestrator, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = ServicePaths::for_values(
            InstanceId::default_instance(),
            home.clone(),
            config,
            payload.clone(),
            orchestrator.clone(),
            home.join(".config/herdr/herdr.sock"),
        );

        let prepared = prepare_generation(&paths).unwrap();
        assert_eq!(fs::read(&prepared.binary).unwrap(), b"old-prod-payload");
        assert_eq!(paths.source_binary, payload);
        assert_eq!(paths.orchestrator_binary, orchestrator);
        assert_ne!(paths.source_binary, paths.orchestrator_binary);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_status_is_the_only_command_safe_inside_managed_exec() {
        assert!(!service_command_requires_independent_process(
            &ServiceCommand::Status
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Install { adopt_node: false }
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Install { adopt_node: true }
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Start
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Stop
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Restart
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Rollback
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Uninstall
        ));
        assert!(service_command_requires_independent_process(
            &ServiceCommand::Guardian {
                transaction_id: "gtx-1234-guardian".to_owned(),
                parent_pid: 1234,
            }
        ));
        assert!(!service_command_requires_mutation_lock(
            &ServiceCommand::Status
        ));
        assert!(!service_command_requires_mutation_lock(
            &ServiceCommand::Guardian {
                transaction_id: "gtx-1234-guardian".to_owned(),
                parent_pid: 1234,
            }
        ));
        assert!(service_command_requires_mutation_lock(
            &ServiceCommand::Install { adopt_node: false }
        ));
        assert!(service_command_requires_mutation_lock(
            &ServiceCommand::Install { adopt_node: true }
        ));
        assert!(service_command_requires_mutation_lock(
            &ServiceCommand::Start
        ));
        assert!(service_command_requires_mutation_lock(
            &ServiceCommand::Stop
        ));
        assert!(service_command_requires_mutation_lock(
            &ServiceCommand::Restart
        ));
        assert!(service_command_requires_mutation_lock(
            &ServiceCommand::Rollback
        ));
        assert!(service_command_requires_mutation_lock(
            &ServiceCommand::Uninstall
        ));
    }

    pub(super) fn root(label: &str) -> PathBuf {
        env::temp_dir().join(format!(
            "herdr-mcp-service-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn fixture() -> (PathBuf, ServicePaths) {
        let root = root("fixture");
        let home = root.join("home");
        let config = home.join(".config/herdr-mcp");
        fs::create_dir_all(&config).unwrap();
        let source = root.join("herdr-mcp-source");
        fs::write(&source, b"rust-binary-fixture").unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = ServicePaths::for_values(
            InstanceId::default_instance(),
            home.clone(),
            config,
            source.clone(),
            source,
            home.join(".config/herdr/herdr.sock"),
        );
        (root, paths)
    }

    /// D11A: a regenerated plist no longer manufactures
    /// `HERDR_MCP_CONTRACT_PROFILE=epoch2` / `HERDR_SKILL_NETWORK=1`. The runtime
    /// defaults (`contract_profile: "current"`, skill network enabled) apply
    /// when the variables are absent, while a deliberate operator value for the
    /// same keys is still carried over.
    #[test]
    fn service_environment_drops_manufactured_defaults_but_keeps_explicit_overrides() {
        let (_root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();

        let fresh = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();
        assert!(
            !fresh.contains_key("HERDR_MCP_CONTRACT_PROFILE"),
            "{fresh:?}"
        );
        assert!(!fresh.contains_key("HERDR_SKILL_NETWORK"), "{fresh:?}");

        // A plist written by an older installer keeps the retired defaults only
        // until the next regeneration, which must drop them.
        let retired = BTreeMap::from([
            ("HERDR_MCP_CONTRACT_PROFILE".to_owned(), "epoch2".to_owned()),
            ("HERDR_SKILL_NETWORK".to_owned(), "1".to_owned()),
        ]);
        let regenerated = service_environment(&paths, &retired, &generation).unwrap();
        assert!(
            !regenerated.contains_key("HERDR_MCP_CONTRACT_PROFILE"),
            "{regenerated:?}"
        );
        assert!(!regenerated.contains_key("HERDR_SKILL_NETWORK"));

        let explicit = BTreeMap::from([
            (
                "HERDR_MCP_CONTRACT_PROFILE".to_owned(),
                "current".to_owned(),
            ),
            ("HERDR_SKILL_NETWORK".to_owned(), "0".to_owned()),
        ]);
        let kept = service_environment(&paths, &explicit, &generation).unwrap();
        assert_eq!(
            kept.get("HERDR_MCP_CONTRACT_PROFILE").map(String::as_str),
            Some("current")
        );
        assert_eq!(
            kept.get("HERDR_SKILL_NETWORK").map(String::as_str),
            Some("0")
        );
    }

    #[cfg(unix)]
    #[test]
    fn executable_resolution_accepts_managed_symlink_but_returns_real_file() {
        let root = root("current-exe-symlink");
        fs::create_dir_all(&root).unwrap();
        let target = root.join("runtime-current-herdr-mcp");
        fs::write(&target, b"managed-runtime").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        let cli = root.join("herdr-mcp");
        symlink(&target, &cli).unwrap();

        let resolved = resolve_executable_path(&cli).unwrap();
        assert_eq!(resolved, fs::canonicalize(&target).unwrap());
        let metadata = fs::symlink_metadata(&resolved).unwrap();
        assert!(metadata.is_file());
        assert!(!metadata.file_type().is_symlink());

        let _ = fs::remove_dir_all(root);
    }

    fn create_generation_dir(paths: &ServicePaths, generation_id: &str) -> PathBuf {
        fs::create_dir_all(&paths.generations_dir).unwrap();
        let generation = paths.generations_dir.join(generation_id);
        fs::create_dir_all(&generation).unwrap();
        fs::write(generation.join("herdr-mcp"), generation_id.as_bytes()).unwrap();
        generation
    }

    fn point_current(paths: &ServicePaths, generation_id: &str) {
        fs::create_dir_all(&paths.runtime_root).unwrap();
        symlink(
            PathBuf::from("generations").join(generation_id),
            &paths.current_link,
        )
        .unwrap();
    }

    #[test]
    fn generation_gc_retains_current_and_ready_rollback_previous() {
        let (root, paths) = fixture();
        for generation in ["rust-current", "rust-previous", "rust-old-a", "rust-old-b"] {
            create_generation_dir(&paths, generation);
        }
        point_current(&paths, "rust-current");

        let mut store = StateStore::open_in_dir(&paths.config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                "rust-previous",
                "/runtime/previous",
                "sha-previous",
                "install",
                10,
            )
            .unwrap();
        store
            .stage_runtime_generation(
                "rust-current",
                "/runtime/current",
                "sha-current",
                "update",
                20,
            )
            .unwrap();
        store
            .activate_runtime_generation("rust-previous", 30)
            .unwrap();
        store
            .prepare_service_rollback(&ServiceRollbackRecord {
                rollback_id: "rb-generation-gc".to_owned(),
                source_kind: "rust".to_owned(),
                activated_generation_id: "rust-current".to_owned(),
                server_plist_backup: None,
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-previous".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                created_at: 35,
                state: "prepared".to_owned(),
            })
            .unwrap();
        store
            .activate_runtime_generation_with_rollback("rust-current", Some("rb-generation-gc"), 40)
            .unwrap();
        drop(store);

        let report = prune_obsolete_generations(&paths).unwrap();
        assert_eq!(
            report.retained,
            vec!["rust-current".to_owned(), "rust-previous".to_owned()]
        );
        assert_eq!(report.pruned.len(), 2);
        assert!(paths.generations_dir.join("rust-current").is_dir());
        assert!(paths.generations_dir.join("rust-previous").is_dir());
        assert!(!paths.generations_dir.join("rust-old-a").exists());
        assert!(!paths.generations_dir.join("rust-old-b").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_gc_retains_armed_guardian_candidate_during_transaction() {
        let (root, paths) = fixture();
        for generation in [
            "rust-current",
            "rust-previous",
            "rust-candidate",
            "rust-old",
        ] {
            create_generation_dir(&paths, generation);
        }
        point_current(&paths, "rust-current");
        ensure_secure_dir(&paths.guardians_dir).unwrap();
        let transaction_id = "gtx-123456-generation-gc";
        ensure_secure_dir(&guardian_dir(&paths, transaction_id).unwrap()).unwrap();
        write_guardian_record(
            &paths,
            &GuardianRecord {
                transaction_id: transaction_id.to_owned(),
                mode: GuardianMode::Install,
                state: "armed".to_owned(),
                parent_pid: std::process::id(),
                created_at: 10,
                rollback_id: None,
                candidate_generation_id: Some("rust-candidate".to_owned()),
                server_plist_backup: None,
                watchdog_plist_backup: None,
                previous_current_target: Some("generations/rust-previous".to_owned()),
                server_was_loaded: true,
                watchdog_was_loaded: false,
                detail: None,
            },
        )
        .unwrap();

        let report = prune_obsolete_generations(&paths).unwrap();
        assert_eq!(report.retained.len(), 3);
        assert!(report.retained.contains(&"rust-current".to_owned()));
        assert!(report.retained.contains(&"rust-previous".to_owned()));
        assert!(report.retained.contains(&"rust-candidate".to_owned()));
        assert_eq!(report.pruned, vec!["rust-old".to_owned()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_gc_fails_closed_before_deleting_when_generation_is_symlink() {
        let (root, paths) = fixture();
        create_generation_dir(&paths, "rust-current");
        create_generation_dir(&paths, "rust-old");
        point_current(&paths, "rust-current");
        let external = root.join("external-generation");
        fs::create_dir_all(&external).unwrap();
        symlink(&external, paths.generations_dir.join("rust-unsafe")).unwrap();

        let error = prune_obsolete_generations(&paths).unwrap_err();
        assert!(error.contains("must not be a symlink"));
        assert!(paths.generations_dir.join("rust-old").is_dir());
        assert!(external.is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    fn node_plist(paths: &ServicePaths) -> Vec<u8> {
        let mut root = Dictionary::new();
        root.insert(
            "Label".to_owned(),
            PlistValue::String(paths.service_label.clone()),
        );
        root.insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![
                PlistValue::String("/usr/local/bin/node".to_owned()),
                PlistValue::String("/tmp/herdr/dist/server.js".to_owned()),
            ]),
        );
        let mut env = Dictionary::new();
        env.insert(
            "HERDR_MCP_TOKEN".to_owned(),
            PlistValue::String("old-token".to_owned()),
        );
        env.insert(
            "HERDR_MCP_BASE_URL".to_owned(),
            PlistValue::String("https://edge.example".to_owned()),
        );
        env.insert(
            "HERDR_SOCKET_PATH".to_owned(),
            PlistValue::String(paths.herdr_socket.to_string_lossy().into_owned()),
        );
        root.insert(
            "EnvironmentVariables".to_owned(),
            PlistValue::Dictionary(env),
        );
        let mut bytes = Vec::new();
        PlistValue::Dictionary(root)
            .to_writer_xml(&mut bytes)
            .unwrap();
        bytes
    }

    #[test]
    fn node_adoption_preserves_token_and_edge_but_rust_plist_owns_runtime_paths() {
        let (root, paths) = fixture();
        let descriptor = describe_service(Some(&node_plist(&paths)), &paths).unwrap();
        assert_eq!(descriptor.kind, ServiceKind::Node);
        let generation = prepare_generation(&paths).unwrap();
        let env = service_environment(&paths, &descriptor.env, &generation).unwrap();
        assert_eq!(
            env.get("HERDR_MCP_TOKEN").map(String::as_str),
            Some("old-token")
        );
        assert_eq!(
            env.get("HERDR_MCP_BASE_URL").map(String::as_str),
            Some("https://edge.example")
        );
        assert_eq!(
            env.get("HERDR_EXTENSION_IPC_SOCKET").map(String::as_str),
            Some(paths.extension_socket.to_string_lossy().as_ref())
        );
        let plist = encode_service_plist(&paths, &env).unwrap();
        let rust = describe_service(Some(&plist), &paths).unwrap();
        assert_eq!(rust.kind, ServiceKind::Rust);
        let value = PlistValue::from_reader(Cursor::new(&plist)).unwrap();
        let args = value
            .as_dictionary()
            .unwrap()
            .get("ProgramArguments")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(
            args[0].as_string(),
            Some(paths.current_binary.to_string_lossy().as_ref())
        );
        fs::remove_dir_all(root).unwrap();
    }

    fn plist_arguments_and_env(bytes: &[u8]) -> (Vec<String>, BTreeMap<String, String>) {
        let value = PlistValue::from_reader(Cursor::new(bytes)).unwrap();
        let dict = value.as_dictionary().unwrap();
        let args = dict
            .get("ProgramArguments")
            .and_then(PlistValue::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(PlistValue::as_string)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let env = dict
            .get("EnvironmentVariables")
            .and_then(PlistValue::as_dictionary)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|(key, value)| {
                        value
                            .as_string()
                            .map(|value| (key.clone(), value.to_owned()))
                    })
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        (args, env)
    }

    #[test]
    fn service_layout_shapes_parse_and_split_plist_stays_byte_compatible() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();

        // Split (today's production) shape: `candidate`, no layout marker, broker env kept.
        let split = encode_service_plist(&paths, &env).unwrap();
        let split_descriptor = describe_service(Some(&split), &paths).unwrap();
        assert_eq!(split_descriptor.kind, ServiceKind::Rust);
        assert_eq!(
            split_descriptor.layout,
            Some(ServiceLayout::SplitCandidateV1)
        );
        let (split_args, split_env) = plist_arguments_and_env(&split);
        assert_eq!(
            split_args,
            vec![
                paths.current_binary.to_string_lossy().into_owned(),
                "candidate".to_owned(),
                "--port".to_owned(),
                paths.port.to_string(),
            ]
        );
        assert!(!split_env.contains_key(SERVICE_LAYOUT_ENV_KEY));
        assert_eq!(
            split_env.get("HERDR_MCP_TCC_BROKER").map(String::as_str),
            Some("1")
        );

        // Host shape (internal option): explicit marker, `host run`, no external broker.
        let host =
            encode_service_plist_for_layout(&paths, &env, ServiceLayout::SingleHostV1).unwrap();
        let host_descriptor = describe_service(Some(&host), &paths).unwrap();
        assert_eq!(host_descriptor.kind, ServiceKind::Rust);
        assert_eq!(host_descriptor.layout, Some(ServiceLayout::SingleHostV1));
        let (host_args, host_env) = plist_arguments_and_env(&host);
        assert_eq!(
            host_args,
            vec![
                paths.current_binary.to_string_lossy().into_owned(),
                "host".to_owned(),
                "run".to_owned(),
                "--port".to_owned(),
                paths.port.to_string(),
            ]
        );
        assert_eq!(
            host_env.get(SERVICE_LAYOUT_ENV_KEY).map(String::as_str),
            Some("single_host_v1")
        );
        assert!(!host_env.contains_key("HERDR_MCP_TCC_BROKER"));

        // Sidecar reconciliation belongs to the split layout only.
        assert!(layout_needs_separate_sidecars(None));
        assert!(layout_needs_separate_sidecars(Some(
            ServiceLayout::SplitCandidateV1
        )));
        assert!(!layout_needs_separate_sidecars(Some(
            ServiceLayout::SingleHostV1
        )));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_layout_mismatch_and_split_rewrite_fail_closed() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();

        // A split-shaped plist declaring the single-host layout is a mismatch and
        // must not be classified as an owned host service.
        let mut claimed = env.clone();
        claimed.insert(
            SERVICE_LAYOUT_ENV_KEY.to_owned(),
            ServiceLayout::SingleHostV1.as_str().to_owned(),
        );
        let claimed_plist = encode_service_plist(&paths, &claimed).unwrap();
        let claimed_descriptor = describe_service(Some(&claimed_plist), &paths).unwrap();
        assert_eq!(claimed_descriptor.kind, ServiceKind::Other);
        assert_eq!(claimed_descriptor.layout, None);

        // `service install` must never rewrite an installed host layout back into
        // the split candidate shape; that needs an explicit reverse migration.
        let host =
            encode_service_plist_for_layout(&paths, &env, ServiceLayout::SingleHostV1).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, &host).unwrap();
        let lock = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        let error = install_with_noop_checks(&paths, false, &lock, || false, || false).unwrap_err();
        assert!(error.contains("single-host layout"));
        assert_eq!(fs::read(&paths.plist).unwrap(), host);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn single_host_app_layout_uses_stable_app_bundle_and_keeps_legacy_plists() {
        let (root, paths) = fixture();
        assert_eq!(
            paths.stable_app_bundle,
            paths.home.join("Applications").join("Herdr MCP.app")
        );
        assert_eq!(
            paths.stable_app_executable,
            paths
                .home
                .join("Applications")
                .join("Herdr MCP.app/Contents/MacOS/herdr-mcp")
        );
        assert_eq!(
            paths.generation_app_bundle("rust-abc"),
            paths.generations_dir.join("rust-abc/Herdr MCP.app")
        );
        assert_eq!(
            paths.generation_app_executable("rust-abc"),
            paths
                .generations_dir
                .join("rust-abc/Herdr MCP.app/Contents/MacOS/herdr-mcp")
        );

        let generation = prepare_generation(&paths).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();

        // Build the stable ~/Applications/Herdr MCP.app bundle.
        fs::create_dir_all(&paths.applications_dir).unwrap();
        crate::local_signing_identity::app_bundle::build_app_bundle(
            &paths.source_binary,
            &paths.stable_app_bundle,
            "1.5.0",
        )
        .unwrap();

        let app_plist =
            encode_service_plist_for_layout(&paths, &env, ServiceLayout::SingleHostAppV1).unwrap();
        let app_descriptor = describe_service(Some(&app_plist), &paths).unwrap();
        assert_eq!(app_descriptor.kind, ServiceKind::Rust);
        assert_eq!(app_descriptor.layout, Some(ServiceLayout::SingleHostAppV1));
        let (app_args, app_env) = plist_arguments_and_env(&app_plist);
        assert_eq!(
            app_args,
            vec![
                paths.stable_app_executable.to_string_lossy().into_owned(),
                "host".to_owned(),
                "run".to_owned(),
                "--port".to_owned(),
                paths.port.to_string(),
            ]
        );
        assert_eq!(
            app_env.get(SERVICE_LAYOUT_ENV_KEY).map(String::as_str),
            Some("single_host_app_v1")
        );
        assert!(!app_env.contains_key("HERDR_MCP_TCC_BROKER"));
        assert!(!layout_needs_separate_sidecars(Some(
            ServiceLayout::SingleHostAppV1
        )));

        // Legacy split and current single-host plists remain recognized without rewriting.
        let split = encode_service_plist(&paths, &env).unwrap();
        let split_desc = describe_service(Some(&split), &paths).unwrap();
        assert_eq!(split_desc.kind, ServiceKind::Rust);
        assert_eq!(split_desc.layout, Some(ServiceLayout::SplitCandidateV1));

        let host =
            encode_service_plist_for_layout(&paths, &env, ServiceLayout::SingleHostV1).unwrap();
        let host_desc = describe_service(Some(&host), &paths).unwrap();
        assert_eq!(host_desc.kind, ServiceKind::Rust);
        assert_eq!(host_desc.layout, Some(ServiceLayout::SingleHostV1));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn single_host_app_layout_fails_closed_on_missing_bundle_temp_path_symlink_and_mismatch() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();

        let app_plist =
            encode_service_plist_for_layout(&paths, &env, ServiceLayout::SingleHostAppV1).unwrap();

        // 1. Missing stable bundle on disk fails closed.
        let missing_desc = describe_service(Some(&app_plist), &paths).unwrap();
        assert_eq!(missing_desc.kind, ServiceKind::Other);
        assert_eq!(missing_desc.layout, None);

        // Build valid bundle for subsequent mismatch/path checks.
        fs::create_dir_all(&paths.applications_dir).unwrap();
        crate::local_signing_identity::app_bundle::build_app_bundle(
            &paths.source_binary,
            &paths.stable_app_bundle,
            "1.5.0",
        )
        .unwrap();
        assert_eq!(
            describe_service(Some(&app_plist), &paths).unwrap().layout,
            Some(ServiceLayout::SingleHostAppV1)
        );

        // 2. Marker / ProgramArguments / command shape mismatches fail closed.
        let mut wrong_marker_on_current = env.clone();
        wrong_marker_on_current.insert(
            SERVICE_LAYOUT_ENV_KEY.to_owned(),
            ServiceLayout::SingleHostAppV1.as_str().to_owned(),
        );
        let split_with_app_marker = encode_service_plist(&paths, &wrong_marker_on_current).unwrap();
        assert_eq!(
            describe_service(Some(&split_with_app_marker), &paths)
                .unwrap()
                .kind,
            ServiceKind::Other
        );
        let host_plist =
            encode_service_plist_for_layout(&paths, &env, ServiceLayout::SingleHostV1).unwrap();
        let host_with_app_marker = String::from_utf8(host_plist)
            .unwrap()
            .replace("single_host_v1", "single_host_app_v1");
        let host_with_app_desc =
            describe_service(Some(host_with_app_marker.as_bytes()), &paths).unwrap();
        assert_eq!(host_with_app_desc.kind, ServiceKind::Other);
        assert_eq!(host_with_app_desc.layout, None);
        let app_plist_str = String::from_utf8(app_plist.clone()).unwrap();
        let app_args_with_host_marker =
            app_plist_str.replace("single_host_app_v1", "single_host_v1");
        assert_eq!(
            describe_service(Some(app_args_with_host_marker.as_bytes()), &paths)
                .unwrap()
                .kind,
            ServiceKind::Other
        );
        let mut bad_cmd_plist = PlistValue::from_reader(Cursor::new(&app_plist)).unwrap();
        bad_cmd_plist.as_dictionary_mut().unwrap().insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![
                PlistValue::String(paths.stable_app_executable.to_string_lossy().into_owned()),
                PlistValue::String("candidate".to_owned()),
                PlistValue::String("--port".to_owned()),
                PlistValue::String(paths.port.to_string()),
            ]),
        );
        let mut app_args_with_candidate = Vec::new();
        bad_cmd_plist
            .to_writer_xml(&mut app_args_with_candidate)
            .unwrap();
        assert_eq!(
            describe_service(Some(&app_args_with_candidate), &paths)
                .unwrap()
                .kind,
            ServiceKind::Other
        );

        // 3. Temporary / staging / generation paths fail closed even when marker matches.
        let stable_exec_str = paths.stable_app_executable.to_string_lossy().into_owned();
        for bad_program in [
            "/tmp/Herdr MCP.app/Contents/MacOS/herdr-mcp".to_owned(),
            paths
                .applications_dir
                .join(".Herdr MCP.app.tx1.new/Contents/MacOS/herdr-mcp")
                .to_string_lossy()
                .into_owned(),
            paths
                .stable_app_bundle
                .join("herdr-mcp")
                .to_string_lossy()
                .into_owned(),
            paths
                .generation_app_executable(&generation.generation_id)
                .to_string_lossy()
                .into_owned(),
        ] {
            let bad_plist = app_plist_str.replace(&stable_exec_str, &bad_program);
            let bad_desc = describe_service(Some(bad_plist.as_bytes()), &paths).unwrap();
            assert_eq!(
                bad_desc.kind,
                ServiceKind::Other,
                "bad program path must fail closed: {bad_program}"
            );
            assert_eq!(bad_desc.layout, None);
        }

        // Bare /tmp home is rejected by both encoder and describe_service.
        let tmp_home_paths = ServicePaths::for_values(
            InstanceId::default_instance(),
            PathBuf::from("/tmp"),
            paths.config_dir.clone(),
            paths.source_binary.clone(),
            paths.orchestrator_binary.clone(),
            paths.herdr_socket.clone(),
        );
        assert!(
            encode_service_plist_for_layout(&tmp_home_paths, &env, ServiceLayout::SingleHostAppV1)
                .is_err()
        );

        // 4. Symlinked executable or symlinked app bundle inside ~/Applications fails closed.
        let exec_path = paths.stable_app_executable.clone();
        fs::remove_file(&exec_path).unwrap();
        std::os::unix::fs::symlink(&paths.source_binary, &exec_path).unwrap();
        assert_eq!(
            describe_service(Some(&app_plist), &paths).unwrap().kind,
            ServiceKind::Other
        );

        fs::remove_dir_all(&paths.stable_app_bundle).unwrap();
        let outside_bundle = root.join("outside.app");
        crate::local_signing_identity::app_bundle::build_app_bundle(
            &paths.source_binary,
            &outside_bundle,
            "1.5.0",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_bundle, &paths.stable_app_bundle).unwrap();
        assert_eq!(
            describe_service(Some(&app_plist), &paths).unwrap().kind,
            ServiceKind::Other
        );

        // 5. `service install` must never silently rewrite an installed single_host_app_v1 plist.
        fs::remove_file(&paths.stable_app_bundle).unwrap();
        crate::local_signing_identity::app_bundle::build_app_bundle(
            &paths.source_binary,
            &paths.stable_app_bundle,
            "1.5.0",
        )
        .unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, &app_plist).unwrap();
        let lock = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        let error = install_with_noop_checks(&paths, false, &lock, || false, || false).unwrap_err();
        assert!(error.contains("single-host layout"));
        assert_eq!(fs::read(&paths.plist).unwrap(), app_plist);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_copy_is_content_addressed_and_current_pointer_is_managed() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        assert!(generation.generation_id.starts_with("rust-"));
        assert_eq!(file_sha256(&generation.binary).unwrap(), generation.sha256);
        switch_current(&paths, &generation).unwrap();
        let target = current_target(&paths).unwrap().unwrap();
        assert!(is_owned_generation_target(&target));
        assert_eq!(
            target,
            PathBuf::from("generations").join(&generation.generation_id)
        );
        remove_current_if_owned(&paths).unwrap();
        assert!(current_target(&paths).unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_active_install_preflight_is_a_true_noop() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        switch_current(&paths, &generation).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();
        let plist = encode_service_plist(&paths, &env).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, &plist).unwrap();

        let lock = ServiceMutationLease::acquire(&paths.config_dir).unwrap();

        let binary_before = fs::read(&generation.binary).unwrap();
        let plist_before = fs::read(&paths.plist).unwrap();
        let current_before = fs::read_link(&paths.current_link).unwrap();
        let backups_before = paths.backups_dir.exists();
        let guardians_before = paths.guardians_dir.exists();
        let broker_path = crate::tcc_broker::broker_path(&paths.config_dir);
        let broker_before = fs::read(&broker_path).ok();

        let result = install_with_noop_checks(&paths, false, &lock, || true, || true).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["already_active"], true);
        assert_eq!(result["changed"], false);
        assert_eq!(result["generation"], generation.generation_id);
        assert_eq!(result["sha256"], generation.sha256);
        assert_eq!(fs::read(&generation.binary).unwrap(), binary_before);
        assert_eq!(fs::read(&paths.plist).unwrap(), plist_before);
        assert_eq!(fs::read_link(&paths.current_link).unwrap(), current_before);
        assert_eq!(paths.backups_dir.exists(), backups_before);
        assert_eq!(paths.guardians_dir.exists(), guardians_before);
        if let Some(bytes) = broker_before {
            assert_eq!(fs::read(&broker_path).unwrap(), bytes);
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn rust_descriptor(generation_id: &str) -> ServiceDescriptor {
        ServiceDescriptor {
            kind: ServiceKind::Rust,
            env: BTreeMap::from([(
                "HERDR_MCP_RUNTIME_GENERATION".to_owned(),
                generation_id.to_owned(),
            )]),
            layout: Some(ServiceLayout::SplitCandidateV1),
        }
    }

    #[test]
    fn same_active_install_preflight_falls_through_when_any_gate_fails() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        switch_current(&paths, &generation).unwrap();
        let matching = rust_descriptor(&generation.generation_id);

        // Non-Rust service kind is never a no-op.
        assert!(
            same_active_install_noop_with(
                &paths,
                &ServiceDescriptor {
                    kind: ServiceKind::Node,
                    env: BTreeMap::new(),
                    layout: None,
                },
                || true,
                || true,
            )
            .unwrap()
            .is_none()
        );

        // Missing runtime/current falls through.
        fs::remove_file(&paths.current_link).unwrap();
        assert!(
            same_active_install_noop_with(&paths, &matching, || true, || true,)
                .unwrap()
                .is_none()
        );
        switch_current(&paths, &generation).unwrap();

        // Non-symlink runtime/current fails closed.
        fs::remove_file(&paths.current_link).unwrap();
        fs::write(&paths.current_link, b"not-a-symlink").unwrap();
        assert!(same_active_install_noop_with(&paths, &matching, || true, || true,).is_err());
        fs::remove_file(&paths.current_link).unwrap();
        switch_current(&paths, &generation).unwrap();

        // Unowned runtime/current target fails closed.
        fs::remove_file(&paths.current_link).unwrap();
        symlink("generations/other", &paths.current_link).unwrap();
        assert!(same_active_install_noop_with(&paths, &matching, || true, || true,).is_err());
        fs::remove_file(&paths.current_link).unwrap();
        switch_current(&paths, &generation).unwrap();

        // Mismatched generation id falls through.
        fs::remove_file(&paths.current_link).unwrap();
        symlink("generations/rust-other", &paths.current_link).unwrap();
        let mut loaded_called = false;
        assert!(
            same_active_install_noop_with(
                &paths,
                &matching,
                || {
                    loaded_called = true;
                    true
                },
                || true,
            )
            .unwrap()
            .is_none()
        );
        assert!(
            !loaded_called,
            "launchd probe must not run for a mismatched generation"
        );
        fs::remove_file(&paths.current_link).unwrap();
        switch_current(&paths, &generation).unwrap();

        // Missing installed generation binary falls through.
        fs::remove_file(&generation.binary).unwrap();
        assert!(
            same_active_install_noop_with(&paths, &matching, || true, || true,)
                .unwrap()
                .is_none()
        );
        fs::write(&generation.binary, b"rust-binary-fixture").unwrap();
        fs::set_permissions(&generation.binary, fs::Permissions::from_mode(0o700)).unwrap();

        // Installed generation binary hash mismatch falls through.
        fs::write(&generation.binary, b"tampered-binary").unwrap();
        fs::set_permissions(&generation.binary, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            same_active_install_noop_with(&paths, &matching, || true, || true,)
                .unwrap()
                .is_none()
        );
        fs::write(&generation.binary, b"rust-binary-fixture").unwrap();
        fs::set_permissions(&generation.binary, fs::Permissions::from_mode(0o700)).unwrap();

        // Installed generation binary symlink fails closed.
        fs::remove_file(&generation.binary).unwrap();
        symlink("../../herdr-mcp-source", &generation.binary).unwrap();
        assert!(same_active_install_noop_with(&paths, &matching, || true, || true,).is_err());
        fs::remove_file(&generation.binary).unwrap();
        fs::write(&generation.binary, b"rust-binary-fixture").unwrap();
        fs::set_permissions(&generation.binary, fs::Permissions::from_mode(0o700)).unwrap();

        // Installed generation directory symlink fails closed.
        let generation_dir = paths.generations_dir.join(&generation.generation_id);
        fs::remove_dir_all(&generation_dir).unwrap();
        symlink("outside", &generation_dir).unwrap();
        assert!(same_active_install_noop_with(&paths, &matching, || true, || true,).is_err());
        fs::remove_file(&generation_dir).unwrap();
        fs::create_dir_all(&generation_dir).unwrap();
        fs::write(&generation.binary, b"rust-binary-fixture").unwrap();
        fs::set_permissions(&generation.binary, fs::Permissions::from_mode(0o700)).unwrap();

        // Plist generation env mismatch falls through.
        let mismatched = rust_descriptor("rust-other");
        assert!(
            same_active_install_noop_with(&paths, &mismatched, || true, || true,)
                .unwrap()
                .is_none()
        );

        // Unloaded service falls through; health must not run.
        let mut health_called = false;
        assert!(
            same_active_install_noop_with(
                &paths,
                &matching,
                || false,
                || {
                    health_called = true;
                    true
                },
            )
            .unwrap()
            .is_none()
        );
        assert!(
            !health_called,
            "health must not run for an unloaded service"
        );

        // Loaded but unhealthy service falls through.
        assert!(
            same_active_install_noop_with(&paths, &matching, || true, || false,)
                .unwrap()
                .is_none()
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_active_install_noops_even_with_adopt_node_when_rust_owned() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        switch_current(&paths, &generation).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();
        let plist = encode_service_plist(&paths, &env).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, &plist).unwrap();

        let lock = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        let result = install_with_noop_checks(&paths, true, &lock, || true, || true).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["already_active"], true);
        assert_eq!(result["changed"], false);
        assert_eq!(result["generation"], generation.generation_id);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_active_install_full_path_fails_closed_on_non_symlink_current_without_side_effects() {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        switch_current(&paths, &generation).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();
        let plist = encode_service_plist(&paths, &env).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, &plist).unwrap();

        let lock = ServiceMutationLease::acquire(&paths.config_dir).unwrap();

        // Replace runtime/current with a regular file so the full preflight
        // fails closed before any mutation. Take the baseline only after this
        // intentional fixture mutation, so the regular file itself is pinned.
        fs::remove_file(&paths.current_link).unwrap();
        fs::write(&paths.current_link, b"not-a-symlink").unwrap();

        let binary_before = fs::read(&generation.binary).unwrap();
        let plist_before = fs::read(&paths.plist).unwrap();
        let current_before = fs::read(&paths.current_link).unwrap();
        let current_kind_before = fs::symlink_metadata(&paths.current_link)
            .unwrap()
            .file_type()
            .is_symlink();
        let backups_before = paths.backups_dir.exists();
        let guardians_before = paths.guardians_dir.exists();
        let mut config_entries_before = fs::read_dir(&paths.config_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        config_entries_before.sort();

        assert!(install_with_noop_checks(&paths, false, &lock, || true, || true).is_err());

        assert_eq!(fs::read(&generation.binary).unwrap(), binary_before);
        assert_eq!(fs::read(&paths.plist).unwrap(), plist_before);
        assert_eq!(fs::read(&paths.current_link).unwrap(), current_before);
        assert_eq!(
            fs::symlink_metadata(&paths.current_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            current_kind_before
        );
        assert_eq!(paths.backups_dir.exists(), backups_before);
        assert_eq!(paths.guardians_dir.exists(), guardians_before);
        let mut config_entries_after = fs::read_dir(&paths.config_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        config_entries_after.sort();
        assert_eq!(config_entries_after, config_entries_before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn same_active_install_full_path_fails_closed_on_symlinked_generation_dir_without_side_effects()
    {
        let (root, paths) = fixture();
        let generation = prepare_generation(&paths).unwrap();
        switch_current(&paths, &generation).unwrap();
        let env = service_environment(&paths, &BTreeMap::new(), &generation).unwrap();
        let plist = encode_service_plist(&paths, &env).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, &plist).unwrap();

        let lock = ServiceMutationLease::acquire(&paths.config_dir).unwrap();

        // Replace the generation directory with a symlink so the full
        // preflight fails closed before any mutation. Take the baseline only
        // after this intentional fixture mutation.
        let generation_dir = paths.generations_dir.join(&generation.generation_id);
        fs::remove_dir_all(&generation_dir).unwrap();
        symlink("outside", &generation_dir).unwrap();

        let plist_before = fs::read(&paths.plist).unwrap();
        let current_before = fs::read_link(&paths.current_link).unwrap();
        let generation_dir_kind_before = fs::symlink_metadata(&generation_dir)
            .unwrap()
            .file_type()
            .is_symlink();
        let backups_before = paths.backups_dir.exists();
        let guardians_before = paths.guardians_dir.exists();
        let mut config_entries_before = fs::read_dir(&paths.config_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        config_entries_before.sort();

        assert!(install_with_noop_checks(&paths, false, &lock, || true, || true).is_err());

        assert_eq!(fs::read(&paths.plist).unwrap(), plist_before);
        assert_eq!(fs::read_link(&paths.current_link).unwrap(), current_before);
        assert_eq!(
            fs::symlink_metadata(&generation_dir)
                .unwrap()
                .file_type()
                .is_symlink(),
            generation_dir_kind_before
        );
        assert_eq!(paths.backups_dir.exists(), backups_before);
        assert_eq!(paths.guardians_dir.exists(), guardians_before);
        let mut config_entries_after = fs::read_dir(&paths.config_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        config_entries_after.sort();
        assert_eq!(config_entries_after, config_entries_before);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unrelated_service_and_watchdog_shapes_are_rejected() {
        let (root, paths) = fixture();
        let mut other = Dictionary::new();
        other.insert(
            "Label".to_owned(),
            PlistValue::String(paths.service_label.clone()),
        );
        other.insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![PlistValue::String("/bin/echo".to_owned())]),
        );
        let mut bytes = Vec::new();
        PlistValue::Dictionary(other)
            .to_writer_xml(&mut bytes)
            .unwrap();
        assert_eq!(
            describe_service(Some(&bytes), &paths).unwrap().kind,
            ServiceKind::Other
        );
        assert!(!watchdog_is_legacy_owned(Some(&bytes)).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    pub(super) fn watchdog_plist_bytes(label: &str, script: &str) -> Vec<u8> {
        let mut root = Dictionary::new();
        root.insert("Label".to_owned(), PlistValue::String(label.to_owned()));
        root.insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![
                PlistValue::String("/bin/bash".to_owned()),
                PlistValue::String(script.to_owned()),
                PlistValue::String("once".to_owned()),
            ]),
        );
        let mut bytes = Vec::new();
        PlistValue::Dictionary(root)
            .to_writer_xml(&mut bytes)
            .unwrap();
        bytes
    }

    #[test]
    fn legacy_watchdog_identity_rejects_health_watchdog_script_basename() {
        let legacy = watchdog_plist_bytes(
            WATCHDOG_LABEL,
            "/Users/example/.config/herdr-mcp/watchdog.sh",
        );
        assert!(watchdog_is_legacy_owned(Some(&legacy)).unwrap());

        let health_under_legacy_label = watchdog_plist_bytes(
            WATCHDOG_LABEL,
            "/Users/example/.config/herdr-mcp/health-watchdog.sh",
        );
        assert!(
            !watchdog_is_legacy_owned(Some(&health_under_legacy_label)).unwrap(),
            "health-watchdog.sh must not satisfy the legacy watchdog.sh basename gate"
        );

        let health_label = watchdog_plist_bytes(
            HEALTH_WATCHDOG_LABEL,
            "/Users/example/.config/herdr-mcp/health-watchdog.sh",
        );
        assert!(!watchdog_is_legacy_owned(Some(&health_label)).unwrap());
    }

    #[test]
    fn service_status_reports_health_watchdog_separately_from_legacy() {
        let (root, paths) = fixture();
        assert_eq!(
            paths
                .health_watchdog_plist
                .file_name()
                .and_then(|value| value.to_str()),
            Some("dev.herdr-mcp.health-watchdog.plist")
        );
        assert_eq!(
            paths
                .watchdog_plist
                .file_name()
                .and_then(|value| value.to_str()),
            Some("dev.herdr-mcp.watchdog.plist")
        );
        assert_ne!(paths.health_watchdog_plist, paths.watchdog_plist);

        fs::create_dir_all(paths.health_watchdog_plist.parent().unwrap()).unwrap();
        fs::write(
            &paths.health_watchdog_plist,
            watchdog_plist_bytes(
                HEALTH_WATCHDOG_LABEL,
                paths
                    .config_dir
                    .join("health-watchdog.sh")
                    .to_string_lossy()
                    .as_ref(),
            ),
        )
        .unwrap();

        let status =
            status_with(&paths, || false, || false, || true, |_kind, _loaded| false).unwrap();
        assert_eq!(status["legacy_watchdog_present"], false);
        assert_eq!(status["legacy_watchdog_loaded"], false);
        assert_eq!(status["health_watchdog_label"], HEALTH_WATCHDOG_LABEL);
        assert_eq!(status["health_watchdog_present"], true);
        assert_eq!(status["health_watchdog_loaded"], true);
        assert_eq!(status["implementation"], "missing");
        assert_eq!(status["ok"], false);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn health_watchdog_identity_accepts_owned_plists_and_rejects_foreign_ones() {
        let managed = watchdog_plist_bytes(
            HEALTH_WATCHDOG_LABEL,
            "/Users/example/.config/herdr-mcp/health-watchdog.sh",
        );
        assert!(health_watchdog_is_owned(Some(&managed), HEALTH_WATCHDOG_LABEL).unwrap());

        let legacy_checkout = watchdog_plist_bytes(
            HEALTH_WATCHDOG_LABEL,
            "/Users/example/src/herdr-mcp/bin/watchdog.sh",
        );
        assert!(health_watchdog_is_owned(Some(&legacy_checkout), HEALTH_WATCHDOG_LABEL).unwrap());

        let named_label = "dev.herdr-mcp.uat.health-watchdog";
        let named = watchdog_plist_bytes(
            named_label,
            "/Users/example/.config/herdr-mcp/instances/uat/health-watchdog.sh",
        );
        assert!(health_watchdog_is_owned(Some(&named), named_label).unwrap());
        assert!(!health_watchdog_is_owned(Some(&named), HEALTH_WATCHDOG_LABEL).unwrap());

        let wrong_label = watchdog_plist_bytes(
            WATCHDOG_LABEL,
            "/Users/example/.config/herdr-mcp/health-watchdog.sh",
        );
        assert!(!health_watchdog_is_owned(Some(&wrong_label), HEALTH_WATCHDOG_LABEL).unwrap());

        let foreign_script = watchdog_plist_bytes(
            HEALTH_WATCHDOG_LABEL,
            "/Users/example/bin/custom-watchdog.sh",
        );
        assert!(!health_watchdog_is_owned(Some(&foreign_script), HEALTH_WATCHDOG_LABEL).unwrap());

        let mut missing_once = Dictionary::new();
        missing_once.insert(
            "Label".to_owned(),
            PlistValue::String(HEALTH_WATCHDOG_LABEL.to_owned()),
        );
        missing_once.insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![
                PlistValue::String("/bin/bash".to_owned()),
                PlistValue::String(
                    "/Users/example/.config/herdr-mcp/health-watchdog.sh".to_owned(),
                ),
            ]),
        );
        let mut missing_once_bytes = Vec::new();
        PlistValue::Dictionary(missing_once)
            .to_writer_xml(&mut missing_once_bytes)
            .unwrap();
        assert!(
            !health_watchdog_is_owned(Some(&missing_once_bytes), HEALTH_WATCHDOG_LABEL).unwrap()
        );
        assert!(!health_watchdog_is_owned(None, HEALTH_WATCHDOG_LABEL).unwrap());
    }

    #[test]
    fn single_owner_sidecar_lists_keep_all_non_health_labels() {
        let (root, paths) = fixture();
        let all = single_owner_excluded_sidecars_in(&paths, true);
        let without_health = single_owner_excluded_sidecars_in(&paths, false);
        assert!(all.contains(&paths.watchdog_label.as_str()));
        assert!(all.contains(&paths.health_watchdog_label.as_str()));
        assert!(!without_health.contains(&paths.health_watchdog_label.as_str()));
        assert!(without_health.contains(&paths.watchdog_label.as_str()));
        assert_eq!(all.len(), without_health.len() + 1);

        let default_paths = ServicePaths::for_values(
            InstanceId::default_instance(),
            root.join("home-default"),
            root.join("cfg-default"),
            root.join("src"),
            root.join("orch"),
            root.join("herdr.sock"),
        );
        let default_all = single_owner_excluded_sidecars_in(&default_paths, true);
        let default_without_health = single_owner_excluded_sidecars_in(&default_paths, false);
        assert_eq!(
            default_all,
            vec![
                default_paths.watchdog_label.as_str(),
                default_paths.health_watchdog_label.as_str(),
                crate::link::ownership::LINK_LABEL,
                crate::link::ownership::LINK_PROD_LABEL,
                crate::herdr_supervisor::LABEL,
            ]
        );
        assert_eq!(
            default_without_health,
            vec![
                default_paths.watchdog_label.as_str(),
                crate::link::ownership::LINK_LABEL,
                crate::link::ownership::LINK_PROD_LABEL,
                crate::herdr_supervisor::LABEL,
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rollback_backup_reader_is_confined_and_rejects_symlinks() {
        let (root, paths) = fixture();
        let backup = backup_bytes(&paths, "node-server", b"owned-backup").unwrap();
        assert_eq!(read_owned_backup(&paths, &backup).unwrap(), b"owned-backup");

        let outside = root.join("outside.plist");
        fs::write(&outside, b"outside").unwrap();
        assert!(
            read_owned_backup(&paths, outside.to_string_lossy().as_ref()).is_err(),
            "rollback must not read arbitrary paths"
        );

        ensure_secure_dir(&paths.backups_dir).unwrap();
        let link = paths.backups_dir.join("linked.plist");
        symlink(&outside, &link).unwrap();
        assert!(
            read_owned_backup(&paths, link.to_string_lossy().as_ref()).is_err(),
            "rollback must not follow backup symlinks"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bootstrap_retry_absorbs_transient_launchd_io_errors() {
        let delays = [
            Duration::from_millis(1),
            Duration::from_millis(2),
            Duration::from_millis(3),
        ];
        let mut attempts = 0_usize;
        let mut absent_checks = 0_usize;
        let mut sleeps = Vec::new();
        let result = bootstrap_retry_with(
            &delays,
            || {
                absent_checks += 1;
                Ok(())
            },
            || {
                attempts += 1;
                if attempts < 3 {
                    Err("launchctl failed: Bootstrap failed: 5: Input/output error".to_owned())
                } else {
                    Ok(())
                }
            },
            |delay| sleeps.push(delay),
        )
        .unwrap();
        assert_eq!(result, 3);
        assert_eq!(attempts, 3);
        assert_eq!(absent_checks, 3);
        assert_eq!(sleeps, delays[..2]);
    }

    #[test]
    fn bootstrap_retry_fails_closed_after_bounded_attempts() {
        let delays = [Duration::from_millis(1), Duration::from_millis(2)];
        let mut attempts = 0_usize;
        let mut sleeps = Vec::new();
        let error = bootstrap_retry_with(
            &delays,
            || Ok(()),
            || {
                attempts += 1;
                Err(format!("bootstrap-{attempts}"))
            },
            |delay| sleeps.push(delay),
        )
        .unwrap_err();
        assert_eq!(attempts, 3);
        assert_eq!(sleeps, delays);
        assert!(error.contains("failed after 3 attempts"));
        assert!(error.contains("bootstrap-3"));
    }

    #[test]
    fn rollback_waits_for_an_inflight_bootout_without_sending_a_second_stop() {
        let mut loaded_checks = 0_usize;
        let mut stops = 0_usize;
        let mut waits = 0_usize;
        settle_service_for_restore_with(
            true,
            || {
                loaded_checks += 1;
                true
            },
            || {
                stops += 1;
                Ok(())
            },
            || {
                waits += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(loaded_checks, 0);
        assert_eq!(stops, 0, "rollback must not issue a second bootout");
        assert_eq!(waits, 1);
    }

    #[test]
    fn rollback_stops_a_loaded_service_when_no_bootout_is_inflight() {
        let mut loaded_checks = 0_usize;
        let mut stops = 0_usize;
        let mut waits = 0_usize;
        settle_service_for_restore_with(
            false,
            || {
                loaded_checks += 1;
                true
            },
            || {
                stops += 1;
                Ok(())
            },
            || {
                waits += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(loaded_checks, 1);
        assert_eq!(stops, 1);
        assert_eq!(waits, 0);
    }

    #[test]
    fn rollback_leaves_an_already_absent_service_alone() {
        let mut stops = 0_usize;
        let mut waits = 0_usize;
        settle_service_for_restore_with(
            false,
            || false,
            || {
                stops += 1;
                Ok(())
            },
            || {
                waits += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(stops, 0);
        assert_eq!(waits, 0);
    }

    fn guardian_record(mode: GuardianMode, rollback_id: Option<&str>) -> GuardianRecord {
        GuardianRecord {
            transaction_id: "gtx-12345678-guardian".to_owned(),
            mode,
            state: "watching".to_owned(),
            parent_pid: 1234,
            created_at: 1,
            rollback_id: rollback_id.map(str::to_owned),
            candidate_generation_id: Some("rust-candidate".to_owned()),
            server_plist_backup: Some("/backups/server.plist".to_owned()),
            watchdog_plist_backup: None,
            previous_current_target: Some("generations/rust-known-good".to_owned()),
            server_was_loaded: true,
            watchdog_was_loaded: false,
            detail: None,
        }
    }

    fn guardian_rollback(rollback_id: &str, state: &str) -> ServiceRollbackRecord {
        ServiceRollbackRecord {
            rollback_id: rollback_id.to_owned(),
            source_kind: "rust".to_owned(),
            activated_generation_id: "rust-candidate".to_owned(),
            server_plist_backup: Some("/backups/server.plist".to_owned()),
            watchdog_plist_backup: None,
            previous_current_target: Some("generations/rust-known-good".to_owned()),
            server_was_loaded: true,
            watchdog_was_loaded: false,
            created_at: 1,
            state: state.to_owned(),
        }
    }

    fn active_generation(id: &str) -> RuntimeGenerationRecord {
        RuntimeGenerationRecord {
            generation_id: id.to_owned(),
            runtime_path: format!("/runtime/{id}"),
            sha256: "sha".to_owned(),
            source: "service-install".to_owned(),
            state: "active".to_owned(),
            installed_at: 1,
            activated_at: Some(2),
            deactivated_at: None,
        }
    }

    #[test]
    fn guardian_transaction_ids_and_records_are_strict_and_round_trip() {
        assert!(valid_guardian_transaction_id("gtx-12345678-guardian"));
        assert!(!valid_guardian_transaction_id("../guardian"));
        assert!(!valid_guardian_transaction_id("gtx-bad/slash"));

        let record = guardian_record(GuardianMode::Install, Some("rb-1"));
        let decoded = decode_guardian_record(&guardian_record_value(&record)).unwrap();
        assert_eq!(decoded, record);
        let mut invalid = guardian_record_value(&record);
        invalid
            .as_object_mut()
            .unwrap()
            .insert("unexpected".to_owned(), json!(true));
        assert!(decode_guardian_record(&invalid).is_err());
    }

    #[test]
    fn guardian_decision_never_rolls_back_a_durably_committed_transaction() {
        let install = guardian_record(GuardianMode::Install, Some("rb-1"));
        let ready = guardian_rollback("rb-1", "ready");
        let candidate = active_generation("rust-candidate");
        assert_eq!(
            guardian_decision(&install, Some(&ready), Some(&candidate)),
            GuardianDecision::Exit("committed")
        );
        let prepared = guardian_rollback("rb-1", "prepared");
        let old = active_generation("rust-old");
        assert_eq!(
            guardian_decision(&install, Some(&prepared), Some(&old)),
            GuardianDecision::Recover
        );
        let auto = guardian_rollback("rb-1", "auto_rolled_back");
        assert_eq!(
            guardian_decision(&install, Some(&auto), Some(&old)),
            GuardianDecision::Exit("parent_recovered")
        );

        let fresh_install = guardian_record(GuardianMode::Install, None);
        assert_eq!(
            guardian_decision(&fresh_install, None, Some(&candidate)),
            GuardianDecision::Exit("committed")
        );
        assert_eq!(
            guardian_decision(&fresh_install, None, Some(&old)),
            GuardianDecision::Recover
        );

        let rollback = guardian_record(GuardianMode::Rollback, Some("rb-2"));
        assert_eq!(
            guardian_decision(
                &rollback,
                Some(&guardian_rollback("rb-2", "consumed")),
                Some(&active_generation("rust-known-good"))
            ),
            GuardianDecision::Exit("committed")
        );
        assert_eq!(
            guardian_decision(
                &rollback,
                Some(&guardian_rollback("rb-2", "ready")),
                Some(&candidate)
            ),
            GuardianDecision::Exit("parent_recovered")
        );
        assert_eq!(
            guardian_decision(
                &rollback,
                Some(&guardian_rollback("rb-2", "consuming")),
                Some(&candidate)
            ),
            GuardianDecision::Recover
        );
        assert!(matches!(
            guardian_decision(&install, Some(&ready), Some(&old)),
            GuardianDecision::Refuse(_)
        ));
    }

    #[test]
    fn guardian_quiesce_absorbs_inflight_bootout_before_sending_one_stop() {
        let mut waits = 0_usize;
        let mut stops = 0_usize;
        guardian_quiesce_with(
            || true,
            || {
                waits += 1;
                if waits == 1 {
                    Err("still loaded".to_owned())
                } else {
                    Ok(())
                }
            },
            || {
                stops += 1;
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(waits, 2);
        assert_eq!(stops, 1);

        let mut immediate_waits = 0_usize;
        let mut immediate_stops = 0_usize;
        guardian_quiesce_with(
            || true,
            || {
                immediate_waits += 1;
                Ok(())
            },
            || {
                immediate_stops += 1;
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(immediate_waits, 1);
        assert_eq!(immediate_stops, 0);
    }

    fn append_guardian_test_marker(path: &Path, marker: &str) {
        use std::io::Write;

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .unwrap();
        writeln!(file, "{marker}").unwrap();
        file.sync_all().unwrap();
    }

    fn wait_for_guardian_test_marker(path: &Path, marker: &str, budget: Duration) {
        let complete = format!("{marker}\n");
        let deadline = Instant::now() + budget;
        loop {
            let text = fs::read_to_string(path).unwrap_or_default();
            // Only a newline-terminated complete record counts. str::lines()
            // would treat a trailing partial "READY" (newline not yet
            // written by the watcher) as a full marker, letting the parent
            // start its mutation while the watcher is still finishing the
            // READY write; the interleaved appends then merge into a line
            // like "READYMUTATION". Inspect only segments that end in the
            // newline so the observed record is complete.
            if text
                .split_inclusive('\n')
                .any(|segment| segment == complete)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "guardian subprocess did not emit {marker}; observed: {text:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn guardian_test_lock(path: &Path) -> File {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        file
    }

    fn spawn_guardian_test_watcher(
        result_path: &Path,
        read_signal: &File,
        write_signal: &File,
        lock: &File,
        mode: &str,
    ) -> Child {
        let read_fd = read_signal.as_raw_fd();
        let write_fd = write_signal.as_raw_fd();
        let lock_fd = lock.as_raw_fd();
        assert!(
            [read_fd, write_fd, lock_fd]
                .iter()
                .all(|fd| !matches!(*fd, GUARDIAN_PARENT_FD | GUARDIAN_LOCK_FD))
        );
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "service_manager::macos::tests::guardian_subprocess_helper",
                "--nocapture",
            ])
            .env("HERDR_MCP_GUARDIAN_TEST_HELPER", mode)
            .env("HERDR_MCP_GUARDIAN_TEST_RESULT", result_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(read_fd, GUARDIAN_PARENT_FD) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(lock_fd, GUARDIAN_LOCK_FD) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::close(write_fd);
                libc::close(read_fd);
                libc::close(lock_fd);
                Ok(())
            });
        }
        command.spawn().unwrap()
    }

    fn assert_guardian_test_child_exits(child: &mut Child, budget: Duration) {
        let deadline = Instant::now() + budget;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "guardian subprocess failed with {status}");
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("guardian subprocess did not exit within {budget:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn guardian_subprocess_helper() {
        let Ok(mode) = env::var("HERDR_MCP_GUARDIAN_TEST_HELPER") else {
            return;
        };
        let result_path = PathBuf::from(
            env::var_os("HERDR_MCP_GUARDIAN_TEST_RESULT").expect("guardian helper result path"),
        );
        match mode.as_str() {
            "watcher" | "silent-watcher" => {
                assert!(guardian_fd_is_open(GUARDIAN_PARENT_FD));
                assert!(guardian_fd_is_open(GUARDIAN_LOCK_FD));
                set_guardian_fd_cloexec(GUARDIAN_PARENT_FD).unwrap();
                set_guardian_fd_cloexec(GUARDIAN_LOCK_FD).unwrap();
                if mode == "watcher" {
                    append_guardian_test_marker(&result_path, "READY");
                }
                let closed =
                    wait_for_guardian_parent_signal(GUARDIAN_PARENT_FD, Duration::from_secs(5))
                        .unwrap();
                assert!(closed, "guardian helper never observed parent POLLHUP");
                append_guardian_test_marker(&result_path, "HUP");
            }
            "parent-exit" => {
                let lock = guardian_test_lock(&result_path.with_extension("lock"));
                let (read_signal, write_signal) = guardian_pipe().unwrap();
                let _watcher = spawn_guardian_test_watcher(
                    &result_path,
                    &read_signal,
                    &write_signal,
                    &lock,
                    "watcher",
                );
                drop(read_signal);
                wait_for_guardian_test_marker(&result_path, "READY", Duration::from_secs(3));
                // Keep the writer open until the OS tears down this process.
                // The orphaned watcher must observe POLLHUP from process exit,
                // not from an explicit close in the helper.
                std::mem::forget(write_signal);
                std::mem::forget(lock);
                std::process::exit(0);
            }
            other => panic!("unknown guardian subprocess helper mode {other}"),
        }
    }

    #[test]
    fn guardian_subprocess_handshake_precedes_mutation_and_finish_delivers_hup() {
        let root = root("guardian-subprocess-finish");
        fs::create_dir_all(&root).unwrap();
        let result_path = root.join("events.txt");
        let lock = guardian_test_lock(&root.join("mutation.lock"));
        let (read_signal, write_signal) = guardian_pipe().unwrap();
        let mut child = spawn_guardian_test_watcher(
            &result_path,
            &read_signal,
            &write_signal,
            &lock,
            "watcher",
        );
        drop(read_signal);

        wait_for_guardian_test_marker(&result_path, "READY", Duration::from_secs(3));
        append_guardian_test_marker(&result_path, "MUTATION");
        drop(write_signal);
        assert_guardian_test_child_exits(&mut child, Duration::from_secs(3));

        let events = fs::read_to_string(&result_path).unwrap();
        assert_eq!(
            events.lines().collect::<Vec<_>>(),
            vec!["READY", "MUTATION", "HUP"],
            "mutation must start only after handshake and parent close must not leave a writer inherited in the guardian"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn guardian_subprocess_parent_exit_delivers_hup_without_pid_liveness_polling() {
        let root = root("guardian-subprocess-parent-exit");
        fs::create_dir_all(&root).unwrap();
        let result_path = root.join("events.txt");
        let mut parent = Command::new(std::env::current_exe().unwrap());
        parent
            .args([
                "--exact",
                "service_manager::macos::tests::guardian_subprocess_helper",
                "--nocapture",
            ])
            .env("HERDR_MCP_GUARDIAN_TEST_HELPER", "parent-exit")
            .env("HERDR_MCP_GUARDIAN_TEST_RESULT", &result_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut parent = parent.spawn().unwrap();
        assert_guardian_test_child_exits(&mut parent, Duration::from_secs(4));
        wait_for_guardian_test_marker(&result_path, "HUP", Duration::from_secs(4));
        let events = fs::read_to_string(&result_path).unwrap();
        assert_eq!(events.lines().collect::<Vec<_>>(), vec!["READY", "HUP"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn guardian_startup_timeout_aborts_and_reaps_before_parent_signal_closes() {
        let (root, paths) = fixture();
        ensure_secure_dir(&paths.guardians_dir).unwrap();
        let transaction_id = "gtx-12345678-timeout";
        let directory = guardian_dir(&paths, transaction_id).unwrap();
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let mut record = guardian_record(GuardianMode::Rollback, Some("rb-timeout"));
        record.transaction_id = transaction_id.to_owned();
        record.state = "armed".to_owned();
        write_guardian_record(&paths, &record).unwrap();

        let result_path = root.join("timeout-events.txt");
        let lock = guardian_test_lock(&root.join("timeout-mutation.lock"));
        let (read_signal, write_signal) = guardian_pipe().unwrap();
        let mut child = spawn_guardian_test_watcher(
            &result_path,
            &read_signal,
            &write_signal,
            &lock,
            "silent-watcher",
        );
        drop(read_signal);
        let mut write_signal = Some(write_signal);

        abort_guardian_startup(
            &paths,
            transaction_id,
            &mut child,
            &mut write_signal,
            "fault-injected handshake timeout",
        )
        .unwrap();
        assert!(write_signal.is_none());
        assert!(
            child.try_wait().unwrap().is_some(),
            "guardian child must be reaped"
        );
        let aborted = read_guardian_record(&paths, transaction_id).unwrap();
        assert_eq!(aborted.state, "aborted");
        assert_eq!(
            guardian_decision(&aborted, None, None),
            GuardianDecision::Exit("aborted"),
            "startup timeout must never enter recovery"
        );
        assert!(
            !fs::read_to_string(&result_path)
                .unwrap_or_default()
                .lines()
                .any(|line| line == "HUP"),
            "the child must be killed before the parent-signal writer is closed"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn guardian_startup_state_fence_failure_still_reaps_before_parent_signal_closes() {
        let (root, paths) = fixture();
        ensure_secure_dir(&paths.guardians_dir).unwrap();
        let transaction_id = "gtx-12345678-fence-failure";
        let directory = guardian_dir(&paths, transaction_id).unwrap();
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let mut record = guardian_record(GuardianMode::Rollback, Some("rb-fence"));
        record.transaction_id = transaction_id.to_owned();
        record.state = "armed".to_owned();
        write_guardian_record(&paths, &record).unwrap();

        let outside_lock = root.join("outside-transaction.lock");
        fs::write(&outside_lock, b"outside").unwrap();
        symlink(
            &outside_lock,
            guardian_state_lock_path(&paths, transaction_id).unwrap(),
        )
        .unwrap();

        let result_path = root.join("fence-events.txt");
        let lock = guardian_test_lock(&root.join("fence-mutation.lock"));
        let (read_signal, write_signal) = guardian_pipe().unwrap();
        let mut child = spawn_guardian_test_watcher(
            &result_path,
            &read_signal,
            &write_signal,
            &lock,
            "silent-watcher",
        );
        drop(read_signal);
        let mut write_signal = Some(write_signal);

        let error = abort_guardian_startup(
            &paths,
            transaction_id,
            &mut child,
            &mut write_signal,
            "fault-injected transaction-lock failure",
        )
        .unwrap_err();
        assert!(error.contains("must not be a symlink"));
        assert!(write_signal.is_none());
        assert!(
            child.try_wait().unwrap().is_some(),
            "guardian child must be reaped"
        );
        assert_eq!(
            read_guardian_record(&paths, transaction_id).unwrap().state,
            "armed"
        );
        assert!(
            !fs::read_to_string(&result_path)
                .unwrap_or_default()
                .lines()
                .any(|line| line == "HUP"),
            "state-fence failure must still kill the child before the signal writer closes"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn service_mutation_lock_is_single_writer_and_released_on_close() {
        let (root, paths) = fixture();
        let first = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        assert!(ServiceMutationLease::acquire(&paths.config_dir).is_err());
        drop(first);
        // On macOS flock state follows the open file description across fork(2).
        // Parallel tests can therefore inherit this unique fixture lock for the
        // short fork-to-exec window even after the parent File has been dropped.
        // Wait only for that bounded CLOEXEC handoff; a persistent lock leak must
        // still fail this test.
        let deadline = Instant::now() + Duration::from_secs(1);
        let second = loop {
            match ServiceMutationLease::acquire(&paths.config_dir) {
                Ok(lock) => break lock,
                Err(error)
                    if error.starts_with("another service mutation is in progress:")
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("service mutation lock was not released: {error}"),
            }
        };
        drop(second);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn single_host_supervisor_ready_checks_both_layouts_and_rejects_unhealthy() {
        let base_health = |pid: u64, generation: &str| {
            json!({
                "ok": true,
                "runtime_generation": generation,
                "single_host": {
                    "mode": "single_host",
                    "pid": pid,
                    "supervision": { "crash_loop": false },
                    "subsystems": {
                        "mcp": { "state": "ready" },
                        "supervisor": {
                            "state": "ready",
                            "running": true,
                            "crash_loop": false
                        },
                        "tcc": { "running": true },
                        "link": { "configured": false, "state": "absent" }
                    }
                }
            })
        };

        for layout in ["single_host_v1", "single_host_app_v1"] {
            let status = json!({
                "ok": true,
                "loaded": true,
                "healthy": true,
                "label": SERVICE_LABEL,
                "layout": layout,
                "generation": "gen-1",
            });
            assert!(single_host_supervisor_ready_with(
                SERVICE_LABEL,
                DEFAULT_PORT,
                &status,
                |_| Some(4242),
                |_| Some(base_health(4242, "gen-1")),
            ));
        }

        let valid_status = json!({
            "ok": true,
            "loaded": true,
            "healthy": true,
            "label": SERVICE_LABEL,
            "layout": "single_host_v1",
            "generation": "gen-1",
        });

        for bad_status in [
            json!({
                "ok": true, "loaded": true, "healthy": true,
                "label": SERVICE_LABEL, "layout": "split_candidate_v1", "generation": "gen-1",
            }),
            json!({
                "ok": true, "loaded": true, "healthy": true,
                "label": SERVICE_LABEL, "generation": "gen-1",
            }),
            json!({
                "ok": true, "loaded": true, "healthy": true,
                "label": "dev.herdr-mcp.other", "layout": "single_host_v1", "generation": "gen-1",
            }),
            json!({
                "ok": true, "loaded": true, "healthy": true,
                "label": SERVICE_LABEL, "layout": "single_host_v1",
            }),
            json!({
                "ok": true, "loaded": true, "healthy": true,
                "label": SERVICE_LABEL, "layout": "single_host_v1", "generation": "",
            }),
            json!({
                "ok": false, "loaded": true, "healthy": true,
                "label": SERVICE_LABEL, "layout": "single_host_v1", "generation": "gen-1",
            }),
        ] {
            assert!(!single_host_supervisor_ready_with(
                SERVICE_LABEL,
                DEFAULT_PORT,
                &bad_status,
                |_| Some(4242),
                |_| Some(base_health(4242, "gen-1")),
            ));
        }

        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| None,
            |_| Some(base_health(4242, "gen-1")),
        ));
        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| Some(4242),
            |_| None,
        ));
        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| Some(4242),
            |_| Some(base_health(9999, "gen-1")),
        ));
        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| Some(4242),
            |_| Some(base_health(4242, "gen-other")),
        ));

        let mut crash_loop = base_health(4242, "gen-1");
        crash_loop["single_host"]["supervision"]["crash_loop"] = json!(true);
        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| Some(4242),
            |_| Some(crash_loop),
        ));

        let mut mcp_degraded = base_health(4242, "gen-1");
        mcp_degraded["single_host"]["subsystems"]["mcp"]["state"] = json!("degraded");
        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| Some(4242),
            |_| Some(mcp_degraded),
        ));

        let mut sup_not_running = base_health(4242, "gen-1");
        sup_not_running["single_host"]["subsystems"]["supervisor"]["running"] = json!(false);
        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| Some(4242),
            |_| Some(sup_not_running),
        ));

        for bad_state in ["absent", "degraded"] {
            let mut sup_bad_state = base_health(4242, "gen-1");
            sup_bad_state["single_host"]["subsystems"]["supervisor"]["state"] = json!(bad_state);
            assert!(!single_host_supervisor_ready_with(
                SERVICE_LABEL,
                DEFAULT_PORT,
                &valid_status,
                |_| Some(4242),
                |_| Some(sup_bad_state),
            ));
        }

        let mut sup_crash_loop = base_health(4242, "gen-1");
        sup_crash_loop["single_host"]["subsystems"]["supervisor"]["crash_loop"] = json!(true);
        assert!(!single_host_supervisor_ready_with(
            SERVICE_LABEL,
            DEFAULT_PORT,
            &valid_status,
            |_| Some(4242),
            |_| Some(sup_crash_loop),
        ));
    }

    #[test]
    fn single_host_dev_activation_preserves_bare_layout_even_when_signing_identity_exists() {
        let (root, mut paths) = fixture();
        let bare_old = "rust-1111111111111111";
        let bare_dir = create_generation_dir(&paths, bare_old);
        fs::write(bare_dir.join("herdr-mcp"), b"old-bare-bin").unwrap();
        point_current(&paths, bare_old);
        let payload = root.join("dev-payload");
        fs::write(&payload, b"new-bare-bin").unwrap();
        paths.source_binary = payload.clone();

        let mut env_map = BTreeMap::new();
        env_map.insert("HERDR_MCP_SERVICE_IMPL".to_owned(), SERVICE_IMPL.to_owned());
        env_map.insert("HERDR_MCP_TCC_BROKER".to_owned(), "1".to_owned());
        env_map.insert(
            "HERDR_MCP_RUNTIME_GENERATION".to_owned(),
            bare_old.to_owned(),
        );
        env_map.insert("HERDR_MCP_TOKEN".to_owned(), "tok".to_owned());
        let bare_plist =
            encode_service_plist_for_layout(&paths, &env_map, ServiceLayout::SingleHostV1).unwrap();
        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        fs::write(&paths.plist, &bare_plist).unwrap();
        // Presence of local-signing-identity.json must NEVER cause bare single_host_v1
        // DEV activation to auto-promote to SingleHostAppV1.
        fs::write(
            paths.config_dir.join("local-signing-identity.json"),
            b"{\"certificate_fingerprint\":\"aa\"}",
        )
        .unwrap();

        let lease = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        let err = activate_single_host_dev_payload_in(
            &paths,
            &payload,
            "1.5.1-dev",
            Some("deadbeef"),
            "dev_sync",
            &lease,
        )
        .unwrap_err();
        // Must not fail with missing/invalid signing identity or App-promotion errors;
        // in isolated fixture without launchd it reaches host PID/health check on bare path.
        assert!(
            err.contains("single-host update requires a running managed host")
                || err.contains("running single host, generation pointer, and plist do not agree")
                || err.contains("sidecar")
                || err.contains("does not match"),
            "unexpected error (should take bare single_host_v1 path): {err}"
        );
        assert!(!paths.stable_app_bundle.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn single_host_dev_activation_enforces_qualification_lock_and_independent_process() {
        let (root, paths) = fixture();
        let payload = root.join("dev-payload");
        fs::write(&payload, b"new-bare-bin").unwrap();
        let lease = ServiceMutationLease::acquire(&paths.config_dir).unwrap();

        let _exec_guard = crate::test_env::lock();
        unsafe { std::env::set_var("HERDR_MCP_EXEC_ID", "exec-test-123") };
        let exec_err = activate_single_host_dev_payload_in(
            &paths,
            &payload,
            "1.5.1-dev",
            None,
            "dev_sync",
            &lease,
        )
        .unwrap_err();
        unsafe { std::env::remove_var("HERDR_MCP_EXEC_ID") };
        assert!(
            exec_err.contains("herdr_exec") || exec_err.contains("independent"),
            "unexpected exec guard error: {exec_err}"
        );

        let qual_dir = paths.config_dir.join("qualification");
        fs::create_dir_all(&qual_dir).unwrap();
        fs::write(
            qual_dir.join("lock.json"),
            r#"{"schema_version":1,"locked":true,"reason":"freeze","locked_at_ms":1}"#,
        )
        .unwrap();
        let qual_err = activate_single_host_dev_payload_in(
            &paths,
            &payload,
            "1.5.1-dev",
            None,
            "dev_sync",
            &lease,
        )
        .unwrap_err();
        assert!(
            qual_err.contains("qualification") || qual_err.contains("locked"),
            "unexpected qualification lock error: {qual_err}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_gc_protects_committed_forward_migration_previous_generation() {
        use crate::migration_journal::{executor, tests::synthetic_valid_inventory};
        use crate::single_host::MigrationStepKind;
        let (root, paths) = fixture();
        let current_gen = "rust-current00000001";
        let committed_split_prev = "rust-splitprev000001";
        let obsolete = "rust-obsolete0000001";
        for gen_id in [current_gen, committed_split_prev, obsolete] {
            create_generation_dir(&paths, gen_id);
        }
        point_current(&paths, current_gen);

        let lease = ServiceMutationLease::acquire(&paths.config_dir).unwrap();
        let opened = executor::open_planned(
            &paths.config_dir,
            &lease,
            current_gen,
            &synthetic_valid_inventory(committed_split_prev),
            100,
        )
        .unwrap();
        let mig_id = opened.journal.migration_id;
        for step in [
            MigrationStepKind::Inventory,
            MigrationStepKind::StageGeneration,
            MigrationStepKind::StageHostService,
            MigrationStepKind::VerifyTccAuthorization,
            MigrationStepKind::CutoverServices,
            MigrationStepKind::VerifyPostCutover,
        ] {
            executor::begin_step(&paths.config_dir, &lease, &mig_id, step, None, 101).unwrap();
            executor::complete_step(&paths.config_dir, &lease, &mig_id, step, None, 102).unwrap();
        }
        drop(lease);

        let report = prune_obsolete_generations(&paths).unwrap();
        assert!(report.retained.contains(&current_gen.to_owned()));
        assert!(report.retained.contains(&committed_split_prev.to_owned()));
        assert_eq!(report.pruned, vec![obsolete.to_owned()]);
        assert!(paths.generations_dir.join(committed_split_prev).is_dir());
        assert!(!paths.generations_dir.join(obsolete).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_gc_protects_pinned_pre_app_bare_and_previous_bare_generations() {
        let (root, paths) = fixture();
        let current_app = "rust-app000000000002";
        let pre_app_bare = "rust-baredev00000001";
        let prod_bare = "rust-bareprod0000001";
        let obsolete = "rust-obsolete0000002";
        for gen_id in [current_app, pre_app_bare, prod_bare, obsolete] {
            create_generation_dir(&paths, gen_id);
        }
        point_current(&paths, current_app);

        fs::write(
            paths.runtime_root.join("pre-app-bare-restore.json"),
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "recorded_at_ms": 100,
                "source_transaction_id": "aptx-1234567890",
                "source_rollback_id": "rb-app-1",
                "bare_generation_id": pre_app_bare,
                "bare_binary_sha256": "aa",
                "bare_plist_backup": "dev.herdr-mcp.server.rust-server.1.plist",
                "bare_plist_sha256": "bb",
                "bare_previous_generation_id": prod_bare
            }))
            .unwrap(),
        )
        .unwrap();

        let report = prune_obsolete_generations(&paths).unwrap();
        assert!(report.retained.contains(&current_app.to_owned()));
        assert!(report.retained.contains(&pre_app_bare.to_owned()));
        assert!(report.retained.contains(&prod_bare.to_owned()));
        assert_eq!(report.pruned, vec![obsolete.to_owned()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_gc_protects_dev_channel_prod_generation() {
        let (root, paths) = fixture();
        let dev_gen = "rust-dev000000000001";
        let prod_gen = "rust-prod00000000001";
        let obsolete = "rust-obsolete0000003";
        for gen_id in [dev_gen, prod_gen, obsolete] {
            create_generation_dir(&paths, gen_id);
        }
        point_current(&paths, dev_gen);
        fs::write(
            paths.runtime_root.join("channel.json"),
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "channel": "dev",
                "target_version": "1.5.1-dev",
                "source_dirty": false,
                "prod_generation": prod_gen,
                "prod_version": "1.5.1",
                "prod_snapshot_binary": "/tmp/prod",
                "prod_snapshot_sha256": "00",
                "updated_at_ms": 1
            }))
            .unwrap(),
        )
        .unwrap();

        let report = prune_obsolete_generations(&paths).unwrap();
        assert!(report.retained.contains(&dev_gen.to_owned()));
        assert!(report.retained.contains(&prod_gen.to_owned()));
        assert_eq!(report.pruned, vec![obsolete.to_owned()]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_gc_fails_closed_on_dev_channel_with_invalid_prod_generation() {
        let (root, paths) = fixture();
        let dev_gen = "rust-dev000000000001";
        let obsolete = "rust-obsolete0000004";
        for gen_id in [dev_gen, obsolete] {
            create_generation_dir(&paths, gen_id);
        }
        point_current(&paths, dev_gen);
        fs::write(
            paths.runtime_root.join("channel.json"),
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "channel": "dev",
                "target_version": "1.5.1-dev",
                "source_dirty": false,
                "prod_generation": "invalid-gen",
                "prod_version": "1.5.1",
                "prod_snapshot_binary": "/tmp/prod",
                "prod_snapshot_sha256": "00",
                "updated_at_ms": 1
            }))
            .unwrap(),
        )
        .unwrap();

        let err = prune_obsolete_generations(&paths).unwrap_err();
        assert!(
            err.contains("prod_generation") || err.contains("channel.json"),
            "{err}"
        );
        assert!(paths.generations_dir.join(obsolete).is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_gc_fails_closed_on_corrupt_or_symlinked_pre_app_bare_anchor() {
        let (root, paths) = fixture();
        let current_gen = "rust-current00000002";
        let obsolete = "rust-obsolete0000005";
        for gen_id in [current_gen, obsolete] {
            create_generation_dir(&paths, gen_id);
        }
        point_current(&paths, current_gen);

        let anchor = paths.runtime_root.join("pre-app-bare-restore.json");
        fs::write(&anchor, b"{not valid json").unwrap();
        assert!(prune_obsolete_generations(&paths).is_err());
        assert!(paths.generations_dir.join(obsolete).is_dir());

        fs::remove_file(&anchor).unwrap();
        let target = root.join("outside.json");
        fs::write(&target, b"{}").unwrap();
        symlink(&target, &anchor).unwrap();
        assert!(prune_obsolete_generations(&paths).is_err());
        assert!(paths.generations_dir.join(obsolete).is_dir());
        fs::remove_dir_all(root).unwrap();
    }
}
