use crate::cli::HerdrSupervisorCommand;
#[cfg(target_os = "macos")]
use crate::paths::RuntimePaths;
#[cfg(any(target_os = "macos", test))]
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "macos", test))]
use serde_json::Value;
use serde_json::json;
use std::process::ExitCode;

pub(crate) const LABEL: &str = crate::instance::DEFAULT_HERDR_SUPERVISOR_LABEL;

#[cfg(target_os = "macos")]
fn resolve_backend_for_paths(
    paths: &RuntimePaths,
) -> Result<crate::config::RuntimeBackend, String> {
    let (config, _) =
        crate::config::Config::read_only_for_instance(&paths.config_file, &paths.instance)?;
    Ok(crate::runtime_adapter::resolve_backend_selection(&config)?.backend)
}

#[cfg(target_os = "macos")]
fn service_should_manage_supervisor(paths: &RuntimePaths) -> Result<bool, String> {
    if paths.instance.is_named() {
        return Ok(false);
    }
    // A single-host managed service runs the supervisor inside the host process;
    // install/update must never recreate the separate supervisor LaunchAgent.
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from)
        && !crate::service_manager::layout_needs_separate_sidecars(
            crate::service_manager::installed_service_layout(
                &home,
                &paths.config_dir,
                &paths.instance,
            ),
        )
    {
        return Ok(false);
    }
    if resolve_backend_for_paths(paths)? != crate::config::RuntimeBackend::Tui {
        return Ok(false);
    }
    Ok(!platform::shared_owned_supervisor_for_other_config(paths)?)
}

pub(crate) fn ensure_supervisor_cli_backend(
    backend: crate::config::RuntimeBackend,
) -> Result<(), String> {
    match backend {
        crate::config::RuntimeBackend::Tui => Ok(()),
        crate::config::RuntimeBackend::None => Err(
            "herdr-supervisor is unavailable because runtime.backend is none; set runtime.backend=tui in config.json (and install Herdr) to use the Herdr supervisor"
                .to_owned(),
        ),
        crate::config::RuntimeBackend::HerdrCore => Err(
            "herdr-supervisor is only available when runtime.backend is tui (current backend is herdr-core)"
                .to_owned(),
        ),
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct InstallState {
    pub(crate) present: bool,
    pub(crate) loaded: bool,
}

pub(crate) fn run(command: HerdrSupervisorCommand) -> Result<ExitCode, String> {
    let backend = crate::runtime_adapter::resolve_process_backend_selection()?.backend;
    ensure_supervisor_cli_backend(backend)?;
    #[cfg(target_os = "macos")]
    {
        platform::run(command)
    }
    #[cfg(not(target_os = "macos"))]
    {
        match command {
            HerdrSupervisorCommand::Status => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "supported": false,
                        "platform": std::env::consts::OS,
                        "label": LABEL,
                    }))
                    .map_err(|error| error.to_string())?
                );
                Ok(ExitCode::SUCCESS)
            }
            _ => Err("the managed Herdr dependency supervisor is a macOS launchd integration; Linux herdr-mcp service lifecycle does not use this supervisor".to_owned()),
        }
    }
}

pub(crate) fn ensure_installed_for_service() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let paths = RuntimePaths::discover()?;
        if !service_should_manage_supervisor(&paths)? {
            return Ok(());
        }
        platform::ensure_installed()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn ensure_ready_for_service() -> Result<(), String> {
    let paths = RuntimePaths::discover()?;
    if !service_should_manage_supervisor(&paths)? {
        return Ok(());
    }
    platform::ensure_ready()
}

pub(crate) fn capture_install_state_for_service() -> Result<InstallState, String> {
    #[cfg(target_os = "macos")]
    {
        let paths = RuntimePaths::discover()?;
        if !service_should_manage_supervisor(&paths)? {
            return Ok(InstallState::default());
        }
        platform::install_state()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(InstallState::default())
    }
}

pub(crate) fn preflight_install_for_service() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let paths = RuntimePaths::discover()?;
        if !service_should_manage_supervisor(&paths)? {
            return Ok(());
        }
        platform::preflight_install()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

pub(crate) fn restore_install_state_for_service(state: InstallState) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let paths = RuntimePaths::discover()?;
        if !service_should_manage_supervisor(&paths)? {
            return Ok(());
        }
        platform::restore_install_state(state)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = state;
        Ok(())
    }
}

#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn runtime_binary_supports_supervisor(binary: &std::path::Path) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        platform::binary_supports_supervisor(binary)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = binary;
        Ok(false)
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn reconcile_after_service_rollback() -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        let paths = RuntimePaths::discover()?;
        if !service_should_manage_supervisor(&paths)? {
            return Ok(false);
        }
        platform::reconcile_after_service_rollback()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(false)
    }
}

pub(crate) fn doctor_line() -> String {
    #[cfg(target_os = "macos")]
    {
        platform::doctor_line()
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!(
            "LAYER herdr-supervisor not-applicable platform={}",
            std::env::consts::OS
        )
    }
}

/// Read-only snapshot of on-disk Herdr supervisor artifacts (LaunchAgent plist
/// and persisted `herdr-supervisor-state.json`). Never mutates launchd or state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupervisorArtifactSnapshot {
    pub(crate) label: String,
    pub(crate) plist_present: bool,
    pub(crate) plist_owned: Option<bool>,
    pub(crate) plist_error: Option<String>,
    /// Set on platforms where the macOS LaunchAgent supervisor does not apply.
    pub(crate) platform_unsupported_reason: Option<String>,
    pub(crate) health_state: Option<String>,
    pub(crate) desired_running: Option<bool>,
    pub(crate) last_reason: Option<String>,
    pub(crate) state_error: Option<String>,
}

pub(crate) fn live_loaded() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        platform::live_loaded()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Snapshot emitted by the in-process single-host supervisor reconcile loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SupervisorTickSnapshot {
    pub(crate) health_state: String,
    pub(crate) desired_running: bool,
    pub(crate) failure_streak: u32,
    pub(crate) attempts_total: u64,
    pub(crate) last_reason: Option<String>,
}

/// Run the Herdr dependency supervisor reconcile loop cooperatively inside a
/// single-host candidate process (P1-1). Never touches LaunchAgent plists or
/// spawns a separate TCC broker child.
pub(crate) fn run_in_process_loop(
    paths: crate::paths::RuntimePaths,
    allow_spawn_herdr: bool,
    stop_rx: std::sync::mpsc::Receiver<()>,
    on_update: std::sync::Arc<dyn Fn(SupervisorTickSnapshot) + Send + Sync>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        platform::run_in_process_loop(paths, allow_spawn_herdr, stop_rx, on_update)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (paths, allow_spawn_herdr);
        on_update(SupervisorTickSnapshot {
            health_state: "not_applicable".to_owned(),
            desired_running: false,
            failure_streak: 0,
            attempts_total: 0,
            last_reason: Some(format!(
                "supervisor_not_applicable_on_{}",
                std::env::consts::OS
            )),
        });
        let _ = stop_rx.recv();
        Ok(())
    }
}

impl SupervisorArtifactSnapshot {
    #[cfg(any(not(target_os = "macos"), test))]
    pub(crate) fn unsupported_platform(os: &str) -> Self {
        Self {
            label: LABEL.to_owned(),
            plist_present: false,
            plist_owned: None,
            plist_error: None,
            platform_unsupported_reason: Some(format!("supervisor_not_applicable_on_{os}")),
            health_state: None,
            desired_running: None,
            last_reason: None,
            state_error: None,
        }
    }
}

pub(crate) fn inspect_artifacts_for_label(
    home: &std::path::Path,
    config_dir: &std::path::Path,
    label: &str,
) -> SupervisorArtifactSnapshot {
    #[cfg(target_os = "macos")]
    {
        platform::inspect_artifacts_for_label(home, config_dir, label)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (home, config_dir);
        let mut snapshot = SupervisorArtifactSnapshot::unsupported_platform(std::env::consts::OS);
        snapshot.label = label.to_owned();
        snapshot
    }
}

#[cfg(any(target_os = "macos", test))]
fn service_status_layout(service_status: &Value) -> Option<crate::service_manager::ServiceLayout> {
    service_status
        .get("layout")
        .and_then(Value::as_str)
        .and_then(crate::service_manager::ServiceLayout::parse)
}

#[cfg(any(target_os = "macos", test))]
fn connector_ready_with<SingleHostReady, SplitPlistPresent, SplitLoaded, ProbeHerdr>(
    backend: crate::config::RuntimeBackend,
    service_status: &Value,
    single_host_ready: SingleHostReady,
    split_plist_present: SplitPlistPresent,
    split_loaded: SplitLoaded,
    probe_herdr_healthy: ProbeHerdr,
) -> Result<bool, String>
where
    SingleHostReady: FnOnce() -> Result<bool, String>,
    SplitPlistPresent: FnOnce() -> bool,
    SplitLoaded: FnOnce() -> Result<bool, String>,
    ProbeHerdr: FnOnce() -> Result<bool, String>,
{
    if backend != crate::config::RuntimeBackend::Tui {
        return Ok(true);
    }
    if service_status_layout(service_status)
        .is_some_and(crate::service_manager::ServiceLayout::is_single_host)
    {
        if !single_host_ready()? {
            return Ok(false);
        }
        return probe_herdr_healthy();
    }
    if !split_plist_present() || !split_loaded()? {
        return Ok(false);
    }
    probe_herdr_healthy()
}

#[cfg(target_os = "macos")]
pub(crate) fn connector_ready(service_status: &Value) -> Result<bool, String> {
    platform::connector_ready(service_status)
}

pub(crate) fn remove_for_service() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let paths = RuntimePaths::discover()?;
        if !service_should_manage_supervisor(&paths)? {
            return Ok(());
        }
        platform::uninstall(false).map(|_| ())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SupervisorState {
    schema_version: u32,
    desired_running: bool,
    health_state: String,
    last_reason: Option<String>,
    failure_streak: u32,
    attempts_total: u64,
    last_transition_at_ms: u64,
    last_attempt_at_ms: Option<u64>,
    next_attempt_at_ms: Option<u64>,
    owned_pid: Option<u32>,
}

#[cfg(any(target_os = "macos", test))]
impl Default for SupervisorState {
    fn default() -> Self {
        Self {
            schema_version: 1,
            desired_running: true,
            health_state: "unknown".to_owned(),
            last_reason: None,
            failure_streak: 0,
            attempts_total: 0,
            last_transition_at_ms: now_ms(),
            last_attempt_at_ms: None,
            next_attempt_at_ms: None,
            owned_pid: None,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
impl SupervisorState {
    fn changed_from(&self, before: &Self) -> bool {
        self != before
    }

    fn transition(&mut self, state: &str, reason: Option<String>) {
        if self.health_state != state || self.last_reason != reason {
            self.last_transition_at_ms = now_ms();
        }
        self.health_state = state.to_owned();
        self.last_reason = reason;
    }

    #[cfg(target_os = "macos")]
    fn as_json(&self) -> Value {
        json!({
            "schema_version": self.schema_version,
            "desired_running": self.desired_running,
            "health_state": self.health_state,
            "last_reason": self.last_reason,
            "failure_streak": self.failure_streak,
            "attempts_total": self.attempts_total,
            "last_transition_at_ms": self.last_transition_at_ms,
            "last_attempt_at_ms": self.last_attempt_at_ms,
            "next_attempt_at_ms": self.next_attempt_at_ms,
            "owned_pid": self.owned_pid,
        })
    }
}

#[cfg(any(target_os = "macos", test))]
fn recovery_delay_ms(failure_streak: u32) -> u64 {
    const DELAYS: &[u64] = &[1_000, 2_000, 5_000, 15_000, 30_000, 60_000];
    DELAYS[(failure_streak as usize).min(DELAYS.len() - 1)]
}

#[cfg(any(target_os = "macos", test))]
fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(any(target_os = "macos", test))]
const SNAPSHOT_PROBE_INTERVAL_MS: u64 = 12_000;

#[cfg(any(target_os = "macos", test))]
fn snapshot_probe_due(health_state: &str, last_probe_at_ms: Option<u64>, now: u64) -> bool {
    health_state != "healthy"
        || last_probe_at_ms
            .is_none_or(|last| now.saturating_sub(last) >= SNAPSHOT_PROBE_INTERVAL_MS)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use crate::child_process;
    use crate::herdr::HerdrClient;
    use crate::tcc_broker;
    use plist::{Dictionary, Value as PlistValue};
    use std::env;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    const DAEMON_POLL: Duration = Duration::from_secs(1);
    const LAUNCHD_THROTTLE_SECONDS: i64 = 10;
    const RPC_TIMEOUT: Duration = Duration::from_millis(1500);
    const STARTUP_BUDGET: Duration = Duration::from_secs(12);
    const STARTUP_POLL: Duration = Duration::from_millis(250);
    const RESTORE_BLOCKED_COOLDOWN_MS: u64 = 5 * 60 * 1000;
    const OWNED_UNHEALTHY_RECYCLE_THRESHOLD: u32 = 3;

    struct SupervisorPaths {
        runtime: RuntimePaths,
        home: PathBuf,
        plist: PathBuf,
        state: PathBuf,
        lock: PathBuf,
        log: PathBuf,
        herdr_log: PathBuf,
        current_binary: PathBuf,
    }

    impl SupervisorPaths {
        fn discover() -> Result<Self, String> {
            let runtime = RuntimePaths::discover()?;
            if runtime.instance.is_named() {
                return Err(
                    "Herdr dependency supervisor is owned only by the default production instance"
                        .to_owned(),
                );
            }
            Self::for_host(runtime)
        }

        fn for_host(runtime: RuntimePaths) -> Result<Self, String> {
            let home = env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| runtime.config_dir.clone());
            let current_binary = runtime.config_dir.join("runtime/current/herdr-mcp");
            Ok(Self {
                plist: home
                    .join("Library/LaunchAgents")
                    .join(format!("{LABEL}.plist")),
                state: runtime.config_dir.join("herdr-supervisor-state.json"),
                lock: runtime.config_dir.join("herdr-supervisor.lock"),
                log: runtime.config_dir.join("herdr-supervisor.log"),
                herdr_log: runtime.config_dir.join("herdr-supervisor-herdr.log"),
                runtime,
                home,
                current_binary,
            })
        }

        fn socket(&self) -> Result<&Path, String> {
            self.runtime
                .herdr_socket
                .as_deref()
                .ok_or_else(|| "Herdr supervisor requires a local Unix socket".to_owned())
        }
    }

    struct RecoveryLock(File);

    impl RecoveryLock {
        fn acquire(path: &Path) -> Result<Option<Self>, String> {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
                .map_err(|error| format!("cannot open supervisor lock: {error}"))?;
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                Ok(Some(Self(file)))
            } else if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(format!(
                    "cannot lock Herdr supervisor: {}",
                    std::io::Error::last_os_error()
                ))
            }
        }
    }

    impl Drop for RecoveryLock {
        fn drop(&mut self) {
            let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
        }
    }

    #[derive(Debug)]
    struct HealthProbe {
        state: &'static str,
        reason: Option<String>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum InstallDisposition {
        NoopLoaded,
        WritePlist,
    }

    pub(super) fn install_disposition(
        present: bool,
        owned: bool,
        loaded: bool,
        config_matches: bool,
    ) -> Result<InstallDisposition, String> {
        if present && !owned {
            return Err("existing Herdr supervisor plist is not owned by herdr-mcp".to_owned());
        }
        if loaded {
            if !present {
                return Err(
                    "Herdr supervisor is loaded without its owned plist; refusing live replacement"
                        .to_owned(),
                );
            }
            if !config_matches {
                return Err(
                    "loaded Herdr supervisor configuration differs from the requested configuration; refusing bootout because it may own a live Herdr child"
                        .to_owned(),
                );
            }
            return Ok(InstallDisposition::NoopLoaded);
        }
        Ok(InstallDisposition::WritePlist)
    }

    enum ManagedHerdrChild {
        Direct(Child),
        TccBroker(tcc_broker::MacosHerdrHostChild),
    }

    impl ManagedHerdrChild {
        fn id(&self) -> u32 {
            match self {
                Self::Direct(child) => child.id(),
                Self::TccBroker(child) => child.id(),
            }
        }

        fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            match self {
                Self::Direct(child) => child.try_wait(),
                Self::TccBroker(child) => child.try_wait(),
            }
        }

        fn terminate_and_reap(&mut self) {
            match self {
                Self::Direct(child) => child_process::terminate_and_reap(child),
                Self::TccBroker(child) => child.terminate_and_reap(),
            }
        }
    }

    struct ReconcileResult {
        value: Value,
        child: Option<ManagedHerdrChild>,
        state: SupervisorState,
    }

    impl ReconcileResult {
        fn state(state: &SupervisorState) -> Self {
            Self {
                value: state.as_json(),
                child: None,
                state: state.clone(),
            }
        }
    }

    pub(super) fn live_loaded() -> Option<bool> {
        is_loaded().ok()
    }

    pub(super) fn inspect_artifacts_for_label(
        home: &Path,
        config_dir: &Path,
        label: &str,
    ) -> SupervisorArtifactSnapshot {
        let plist_path = home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"));
        let (plist_present, plist_owned, plist_error) = match fs::symlink_metadata(&plist_path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (false, Some(false), None)
            }
            Err(error) => (
                false,
                None,
                Some(format!(
                    "cannot inspect supervisor plist {}: {error}",
                    plist_path.display()
                )),
            ),
            Ok(_) => match PlistValue::from_file(&plist_path) {
                Ok(value) if value.as_dictionary().is_none() => (
                    true,
                    None,
                    Some("supervisor plist root is not a dictionary".to_owned()),
                ),
                Ok(value) => {
                    let owned = owned_config_root_from_plist_for_label(&value, label)
                        .is_some_and(|owner_config| owner_config == config_dir);
                    (true, Some(owned), None)
                }
                Err(error) => (
                    true,
                    None,
                    Some(format!("cannot parse existing supervisor plist: {error}")),
                ),
            },
        };
        let state_path = config_dir.join("herdr-supervisor-state.json");
        let (health_state, desired_running, last_reason, state_error) = match fs::read(&state_path)
        {
            Ok(bytes) => match serde_json::from_slice::<SupervisorState>(&bytes) {
                Ok(state) => (
                    Some(state.health_state),
                    Some(state.desired_running),
                    state.last_reason,
                    None,
                ),
                Err(error) => (
                    None,
                    None,
                    None,
                    Some(format!("cannot parse Herdr supervisor state: {error}")),
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, None, None, None),
            Err(error) => (
                None,
                None,
                None,
                Some(format!("cannot read Herdr supervisor state: {error}")),
            ),
        };
        SupervisorArtifactSnapshot {
            label: label.to_owned(),
            plist_present,
            plist_owned,
            plist_error,
            platform_unsupported_reason: None,
            health_state,
            desired_running,
            last_reason,
            state_error,
        }
    }

    pub(super) fn doctor_line() -> String {
        let paths = match SupervisorPaths::discover() {
            Ok(paths) => paths,
            Err(error) => return format!("LAYER herdr-supervisor unavailable reason={error}"),
        };
        if let Ok(backend) = super::resolve_backend_for_paths(&paths.runtime)
            && backend != crate::config::RuntimeBackend::Tui
        {
            return format!(
                "LAYER herdr-supervisor not-applicable backend={}",
                backend.as_str()
            );
        }
        let present = paths.plist.exists();
        let loaded = is_loaded().unwrap_or(false);
        let state = load_state(&paths).unwrap_or_default();
        format!(
            "LAYER herdr-supervisor owned present={} loaded={} desired_running={} state={} failures={} attempts={}",
            present,
            loaded,
            state.desired_running,
            state.health_state,
            state.failure_streak,
            state.attempts_total
        )
    }

    pub(super) fn connector_ready(service_status: &Value) -> Result<bool, String> {
        let paths = SupervisorPaths::discover()?;
        let backend = super::resolve_backend_for_paths(&paths.runtime)?;
        super::connector_ready_with(
            backend,
            service_status,
            || crate::service_manager::single_host_supervisor_ready(service_status),
            || paths.plist.exists(),
            is_loaded,
            || Ok(probe_herdr(paths.socket()?, true).state == "healthy"),
        )
    }

    pub(super) fn run(command: HerdrSupervisorCommand) -> Result<ExitCode, String> {
        match command {
            HerdrSupervisorCommand::Status => {
                let paths = SupervisorPaths::discover()?;
                let state = load_state(&paths)?;
                let loaded = is_loaded()?;
                let probe = probe_herdr(paths.socket()?, true);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "supported": true,
                        "label": LABEL,
                        "plist": paths.plist,
                        "present": paths.plist.exists(),
                        "loaded": loaded,
                        "socket": paths.socket()?,
                        "state": state.as_json(),
                        "health_probe": {
                            "state": probe.state,
                            "reason": probe.reason,
                        },
                    }))
                    .map_err(|error| error.to_string())?
                );
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::Install => {
                ensure_installed()?;
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::Uninstall => {
                uninstall(true)?;
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::Enable => {
                let paths = SupervisorPaths::discover()?;
                let mut state = load_state(&paths)?;
                state.desired_running = true;
                state.failure_streak = 0;
                state.next_attempt_at_ms = None;
                state.transition("unknown", Some("enabled_by_user".to_owned()));
                save_state(&paths, &state)?;
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::Disable => {
                let paths = SupervisorPaths::discover()?;
                let mut state = load_state(&paths)?;
                state.desired_running = false;
                state.next_attempt_at_ms = None;
                state.transition("user_stopped", Some("disabled_by_user".to_owned()));
                save_state(&paths, &state)?;
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::Start => {
                let paths = SupervisorPaths::discover()?;
                let mut state = load_state(&paths)?;
                state.desired_running = true;
                state.failure_streak = 0;
                state.next_attempt_at_ms = None;
                state.transition("unknown", Some("start_requested_by_user".to_owned()));
                save_state(&paths, &state)?;
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::Stop => {
                if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
                    return Err("Herdr supervisor stop cannot run inside a managed herdr_exec session; run it from an independent terminal so stopping Herdr cannot sever its own control path".to_owned());
                }
                let paths = SupervisorPaths::discover()?;
                let mut state = load_state(&paths)?;
                state.desired_running = false;
                state.next_attempt_at_ms = None;
                state.transition("user_stopped", Some("stop_requested_by_user".to_owned()));
                save_state(&paths, &state)?;
                stop_server_explicit(&paths)?;
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::Run => {
                run_daemon()?;
                Ok(ExitCode::SUCCESS)
            }
            HerdrSupervisorCommand::RunOnce => {
                run_once()?;
                Ok(ExitCode::SUCCESS)
            }
        }
    }

    pub(super) fn ensure_installed() -> Result<(), String> {
        ensure_plist(true)
    }

    pub(super) fn ensure_ready() -> Result<(), String> {
        ensure_installed()?;
        let value = run_once()?;
        if value.get("health_state").and_then(Value::as_str) == Some("healthy") {
            Ok(())
        } else {
            Err(format!(
                "Herdr supervisor did not make the local server ready: {}",
                value
            ))
        }
    }

    pub(super) fn preflight_install() -> Result<(), String> {
        let paths = SupervisorPaths::discover()?;
        let desired = encode_plist(&paths)?;
        let present = paths.plist.exists();
        let owned = !present || owned_plist(&paths)?;
        let loaded = is_loaded()?;
        let config_matches = present
            && fs::read(&paths.plist)
                .map(|bytes| bytes == desired)
                .unwrap_or(false);
        install_disposition(present, owned, loaded, config_matches).map(|_| ())
    }

    pub(super) fn install_state() -> Result<InstallState, String> {
        let paths = SupervisorPaths::discover()?;
        let present = paths.plist.exists();
        let loaded = is_loaded()?;
        if present && !owned_plist(&paths)? {
            return Err(format!(
                "existing {} is not owned by herdr-mcp; refusing lifecycle mutation",
                paths.plist.display()
            ));
        }
        if loaded && !present {
            return Err(
                "Herdr supervisor is loaded without its owned plist; ownership cannot be proven"
                    .to_owned(),
            );
        }
        Ok(InstallState { present, loaded })
    }

    pub(super) fn restore_install_state(state: InstallState) -> Result<(), String> {
        match (state.present, state.loaded) {
            (false, false) => uninstall(false).map(|_| ()),
            (true, false) => ensure_plist(false),
            (true, true) => ensure_plist(true),
            (false, true) => Err(
                "cannot restore an impossible Herdr supervisor state: loaded without plist"
                    .to_owned(),
            ),
        }
    }

    pub(super) fn reconcile_after_service_rollback() -> Result<bool, String> {
        if runtime_supports_supervisor()? {
            ensure_installed()?;
            Ok(true)
        } else {
            uninstall(false)?;
            Ok(false)
        }
    }

    fn ensure_plist(load: bool) -> Result<(), String> {
        let paths = SupervisorPaths::discover()?;
        fs::create_dir_all(&paths.runtime.config_dir)
            .map_err(|error| format!("cannot create supervisor config dir: {error}"))?;
        fs::create_dir_all(
            paths
                .plist
                .parent()
                .ok_or_else(|| "supervisor plist has no parent".to_owned())?,
        )
        .map_err(|error| format!("cannot create LaunchAgents directory: {error}"))?;
        if !paths.current_binary.exists() {
            return Err(format!(
                "cannot install Herdr supervisor before runtime/current exists: {}",
                paths.current_binary.display()
            ));
        }
        let desired = encode_plist(&paths)?;
        let present = paths.plist.exists();
        let owned = !present || owned_plist(&paths)?;
        let loaded = is_loaded()?;
        let config_matches = present
            && fs::read(&paths.plist)
                .map(|bytes| bytes == desired)
                .unwrap_or(false);
        if install_disposition(present, owned, loaded, config_matches)?
            == InstallDisposition::NoopLoaded
        {
            return Ok(());
        }
        if !paths.state.exists() {
            save_state(&paths, &SupervisorState::default())?;
        }
        atomic_write(&paths.plist, &desired, 0o600)?;
        if load {
            launchctl(&[
                "bootstrap",
                &launch_domain(),
                paths
                    .plist
                    .to_str()
                    .ok_or_else(|| "supervisor plist path is not UTF-8".to_owned())?,
            ])?;
        }
        Ok(())
    }

    fn runtime_supports_supervisor() -> Result<bool, String> {
        let paths = SupervisorPaths::discover()?;
        if !paths.current_binary.exists() {
            return Ok(false);
        }
        binary_supports_supervisor(&paths.current_binary)
    }

    pub(super) fn binary_supports_supervisor(binary: &Path) -> Result<bool, String> {
        let mut command = Command::new(binary);
        command.arg("--help");
        let Some(output) =
            child_process::run_bounded_output(&mut command, Duration::from_secs(2), 128 * 1024)
                .map_err(|error| format!("cannot probe runtime capabilities: {error}"))?
        else {
            return Err("runtime capability probe timed out after 2000ms".to_owned());
        };
        if !output.status.success() || output.truncated {
            return Err(format!(
                "runtime capability probe failed with status {}",
                output.status
            ));
        }
        let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&output.stderr));
        Ok(help_declares_supervisor_command(&text))
    }

    pub(super) fn help_declares_supervisor_command(text: &str) -> bool {
        text.lines().any(|line| {
            line.trim_start()
                .starts_with("herdr-mcp herdr-supervisor <")
        })
    }

    pub(super) fn uninstall(user_requested: bool) -> Result<Value, String> {
        let paths = SupervisorPaths::discover()?;
        let present = paths.plist.exists();
        let loaded = is_loaded()?;
        if present && !owned_plist(&paths)? {
            return Err(format!(
                "existing {} is not owned by herdr-mcp; refusing removal",
                paths.plist.display()
            ));
        }
        if loaded && !present {
            return Err(
                "Herdr supervisor is loaded without its owned plist; refusing unverified bootout"
                    .to_owned(),
            );
        }
        if loaded {
            launchctl(&["bootout", &launch_domain_job()])?;
        }
        if paths.plist.exists() {
            fs::remove_file(&paths.plist)
                .map_err(|error| format!("cannot remove supervisor plist: {error}"))?;
        }
        let mut state = load_state(&paths)?;
        if user_requested {
            state.desired_running = false;
            state.transition(
                "user_stopped",
                Some("supervisor_uninstalled_by_user".to_owned()),
            );
            save_state(&paths, &state)?;
        }
        Ok(json!({"ok": true, "label": LABEL, "removed": true}))
    }

    fn run_once() -> Result<Value, String> {
        let paths = SupervisorPaths::discover()?;
        let Some(_lock) = RecoveryLock::acquire(&paths.lock)? else {
            return Ok(json!({"ok": true, "state": "recovery_in_progress"}));
        };
        let state = load_state(&paths)?;
        let result = reconcile_once(&paths, state, true)?;
        Ok(result.value)
    }

    fn run_daemon() -> Result<(), String> {
        let paths = SupervisorPaths::discover()?;
        let mut owned_child: Option<ManagedHerdrChild> = None;
        let mut last_snapshot_probe_at_ms = None;
        loop {
            let mut state = load_state(&paths)?;
            if let Some(child) = owned_child.as_mut()
                && let Some(status) = child
                    .try_wait()
                    .map_err(|error| format!("cannot inspect supervised Herdr child: {error}"))?
            {
                let before = state.clone();
                state.owned_pid = None;
                if status.success() {
                    if state.desired_running {
                        state.desired_running = false;
                        state.next_attempt_at_ms = None;
                        state.transition(
                            "user_stopped",
                            Some("supervised Herdr exited cleanly".to_owned()),
                        );
                    }
                } else if state.desired_running {
                    state.failure_streak = state.failure_streak.saturating_add(1);
                    state.next_attempt_at_ms =
                        Some(now_ms() + recovery_delay_ms(state.failure_streak));
                    state.transition(
                        "server_not_running",
                        Some(format!("supervised Herdr exited unexpectedly: {status}")),
                    );
                }
                save_state_if_changed(&paths, &before, &state)?;
                owned_child = None;
            }

            if !state.desired_running {
                thread::sleep(DAEMON_POLL);
                continue;
            }

            if let Some(_lock) = RecoveryLock::acquire(&paths.lock)? {
                let snapshot_due =
                    snapshot_probe_due(&state.health_state, last_snapshot_probe_at_ms, now_ms());
                let result = reconcile_once(&paths, state, snapshot_due)?;
                if snapshot_due {
                    last_snapshot_probe_at_ms = Some(now_ms());
                }
                if owned_child.is_none() {
                    owned_child = result.child;
                }
                state = result.state;
            }

            if let Some(child) = owned_child.as_mut() {
                let before = state.clone();
                let recycle_owned = state.desired_running
                    && state.failure_streak >= OWNED_UNHEALTHY_RECYCLE_THRESHOLD
                    && matches!(
                        state.health_state.as_str(),
                        "ping_timeout"
                            | "ping_unavailable"
                            | "snapshot_timeout"
                            | "snapshot_unavailable"
                            | "server_not_running"
                    );
                if recycle_owned {
                    let pid = child.id();
                    child.terminate_and_reap();
                    owned_child = None;
                    state.owned_pid = None;
                    state.next_attempt_at_ms =
                        Some(now_ms() + recovery_delay_ms(state.failure_streak));
                    state.transition(
                        "server_not_running",
                        Some(format!(
                            "recycled unhealthy supervisor-owned Herdr pid={pid} after {} failures",
                            state.failure_streak
                        )),
                    );
                    save_state_if_changed(&paths, &before, &state)?;
                }
            }
            thread::sleep(DAEMON_POLL);
        }
    }

    pub(super) fn run_in_process_loop(
        runtime: RuntimePaths,
        allow_spawn_herdr: bool,
        stop_rx: std::sync::mpsc::Receiver<()>,
        on_update: std::sync::Arc<dyn Fn(SupervisorTickSnapshot) + Send + Sync>,
    ) -> Result<(), String> {
        if let Ok(backend) = super::resolve_backend_for_paths(&runtime)
            && backend != crate::config::RuntimeBackend::Tui
        {
            on_update(SupervisorTickSnapshot {
                health_state: "not_applicable".to_owned(),
                desired_running: false,
                failure_streak: 0,
                attempts_total: 0,
                last_reason: Some(format!(
                    "supervisor_not_applicable_for_backend_{}",
                    backend.as_str()
                )),
            });
            let _ = stop_rx.recv();
            return Ok(());
        }
        let paths = SupervisorPaths::for_host(runtime)?;
        let mut owned_child: Option<ManagedHerdrChild> = None;
        let mut last_snapshot_probe_at_ms = None;

        // Recover persisted supervisor state on startup before entering the
        // reconcile loop (P1-design §1).
        let initial_state = load_state(&paths)?;
        on_update(snapshot_from_state(&initial_state));

        loop {
            match stop_rx.try_recv() {
                Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if let Some(child) = owned_child.as_mut() {
                        child.terminate_and_reap();
                    }
                    return Ok(());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }

            let mut state = load_state(&paths)?;
            if let Some(child) = owned_child.as_mut()
                && let Some(status) = child
                    .try_wait()
                    .map_err(|error| format!("cannot inspect supervised Herdr child: {error}"))?
            {
                let before = state.clone();
                state.owned_pid = None;
                if status.success() {
                    if state.desired_running {
                        state.desired_running = false;
                        state.next_attempt_at_ms = None;
                        state.transition(
                            "user_stopped",
                            Some("supervised Herdr exited cleanly".to_owned()),
                        );
                    }
                } else if state.desired_running {
                    state.failure_streak = state.failure_streak.saturating_add(1);
                    state.next_attempt_at_ms =
                        Some(now_ms() + recovery_delay_ms(state.failure_streak));
                    state.transition(
                        "server_not_running",
                        Some(format!("supervised Herdr exited unexpectedly: {status}")),
                    );
                }
                save_state_if_changed(&paths, &before, &state)?;
                owned_child = None;
            }

            if state.desired_running
                && let Some(_lock) = RecoveryLock::acquire(&paths.lock)?
            {
                let snapshot_due =
                    snapshot_probe_due(&state.health_state, last_snapshot_probe_at_ms, now_ms());
                let result = reconcile_once_with_options(
                    &paths,
                    state,
                    snapshot_due,
                    false,
                    allow_spawn_herdr,
                )?;
                if snapshot_due {
                    last_snapshot_probe_at_ms = Some(now_ms());
                }
                if owned_child.is_none() {
                    owned_child = result.child;
                }
                state = result.state;
            }

            if let Some(child) = owned_child.as_mut() {
                let before = state.clone();
                let recycle_owned = state.desired_running
                    && state.failure_streak >= OWNED_UNHEALTHY_RECYCLE_THRESHOLD
                    && matches!(
                        state.health_state.as_str(),
                        "ping_timeout"
                            | "ping_unavailable"
                            | "snapshot_timeout"
                            | "snapshot_unavailable"
                            | "server_not_running"
                    );
                if recycle_owned {
                    let pid = child.id();
                    child.terminate_and_reap();
                    owned_child = None;
                    state.owned_pid = None;
                    state.next_attempt_at_ms =
                        Some(now_ms() + recovery_delay_ms(state.failure_streak));
                    state.transition(
                        "server_not_running",
                        Some(format!(
                            "recycled unhealthy supervisor-owned Herdr pid={pid} after {} failures",
                            state.failure_streak
                        )),
                    );
                    save_state_if_changed(&paths, &before, &state)?;
                }
            }

            on_update(snapshot_from_state(&state));

            match stop_rx.recv_timeout(DAEMON_POLL) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(child) = owned_child.as_mut() {
                        child.terminate_and_reap();
                    }
                    return Ok(());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn snapshot_from_state(state: &SupervisorState) -> SupervisorTickSnapshot {
        SupervisorTickSnapshot {
            health_state: state.health_state.clone(),
            desired_running: state.desired_running,
            failure_streak: state.failure_streak,
            attempts_total: state.attempts_total,
            last_reason: state.last_reason.clone(),
        }
    }

    fn reconcile_once(
        paths: &SupervisorPaths,
        state: SupervisorState,
        force_snapshot: bool,
    ) -> Result<ReconcileResult, String> {
        reconcile_once_with_options(paths, state, force_snapshot, true, true)
    }

    fn reconcile_once_with_options(
        paths: &SupervisorPaths,
        mut state: SupervisorState,
        force_snapshot: bool,
        allow_tcc_broker_wrap: bool,
        allow_spawn_herdr: bool,
    ) -> Result<ReconcileResult, String> {
        let before = state.clone();
        if state.owned_pid.is_some_and(|pid| !process_alive(pid)) {
            state.owned_pid = None;
        }
        let probe = probe_herdr(paths.socket()?, force_snapshot);
        if probe.state == "healthy" {
            state.failure_streak = 0;
            state.next_attempt_at_ms = None;
            state.transition("healthy", None);
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }
        if !state.desired_running {
            state.transition("user_stopped", probe.reason);
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }
        if state.health_state == "session_restore_blocked" {
            state.last_reason = probe.reason;
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }
        let now = now_ms();
        if state
            .next_attempt_at_ms
            .is_some_and(|deadline| now < deadline)
        {
            state.transition("recovery_cooldown", probe.reason);
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }

        if state.owned_pid.is_some_and(process_alive) {
            state.failure_streak = state.failure_streak.saturating_add(1);
            state.next_attempt_at_ms = Some(now + recovery_delay_ms(state.failure_streak));
            state.transition(probe.state, probe.reason);
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }

        if !allow_spawn_herdr {
            state.failure_streak = state.failure_streak.saturating_add(1);
            state.next_attempt_at_ms = Some(now + recovery_delay_ms(state.failure_streak));
            state.transition(probe.state, probe.reason);
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }

        let herdr_bin = match discover_herdr_binary(paths) {
            Ok(bin) => bin,
            Err(error) if !allow_tcc_broker_wrap => {
                state.failure_streak = state.failure_streak.saturating_add(1);
                state.next_attempt_at_ms = Some(now + recovery_delay_ms(state.failure_streak));
                state.transition("herdr_binary_missing", Some(error));
                save_state_if_changed(paths, &before, &state)?;
                return Ok(ReconcileResult::state(&state));
            }
            Err(error) => return Err(error),
        };
        let server_running = server_running_status(&herdr_bin, paths.socket()?)?;
        if matches!(probe.state, "socket_missing" | "server_not_running")
            && server_running == Some(false)
        {
            if probe.state == "server_not_running" {
                remove_stale_socket(paths.socket()?)?;
            }
            return start_server(paths, &herdr_bin, &mut state, allow_tcc_broker_wrap);
        }
        if probe.state == "socket_missing" && server_running == Some(true) {
            state.failure_streak = state.failure_streak.saturating_add(1);
            state.next_attempt_at_ms = Some(now + recovery_delay_ms(state.failure_streak));
            state.transition(
                "socket_missing",
                Some(
                    "Herdr reports running but its socket is not ready; refusing duplicate start"
                        .to_owned(),
                ),
            );
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }
        if probe.state == "socket_missing" && server_running.is_none() {
            state.failure_streak = state.failure_streak.saturating_add(1);
            state.next_attempt_at_ms = Some(now + recovery_delay_ms(state.failure_streak));
            state.transition(
                "server_not_running",
                Some(
                    "Herdr server status is unavailable; refusing an unverified duplicate start"
                        .to_owned(),
                ),
            );
            save_state_if_changed(paths, &before, &state)?;
            return Ok(ReconcileResult::state(&state));
        }

        state.failure_streak = state.failure_streak.saturating_add(1);
        state.next_attempt_at_ms = Some(now + recovery_delay_ms(state.failure_streak));
        state.transition(probe.state, probe.reason);
        save_state_if_changed(paths, &before, &state)?;
        Ok(ReconcileResult::state(&state))
    }

    fn start_server(
        paths: &SupervisorPaths,
        herdr_bin: &Path,
        state: &mut SupervisorState,
        allow_tcc_broker_wrap: bool,
    ) -> Result<ReconcileResult, String> {
        state.attempts_total = state.attempts_total.saturating_add(1);
        state.last_attempt_at_ms = Some(now_ms());
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&paths.herdr_log)
            .map_err(|error| format!("cannot open supervisor Herdr log: {error}"))?;
        let err_log = log
            .try_clone()
            .map_err(|error| format!("cannot clone supervisor Herdr log: {error}"))?;
        let use_tcc_broker = allow_tcc_broker_wrap
            && tcc_broker::herdr_host_can_wrap(&paths.runtime.config_dir, herdr_bin);
        let mut child = if use_tcc_broker {
            ManagedHerdrChild::TccBroker(tcc_broker::spawn_herdr_host(
                &paths.runtime.config_dir,
                &log,
                &err_log,
            )?)
        } else {
            let mut command = Command::new(herdr_bin);
            command
                .arg("server")
                .env("HERDR_SOCKET_PATH", paths.socket()?)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(err_log));
            child_process::configure_process_group(&mut command);
            ManagedHerdrChild::Direct(
                command
                    .spawn()
                    .map_err(|error| format!("cannot start Herdr server: {error}"))?,
            )
        };
        state.owned_pid = Some(child.id());
        state.transition(
            "starting",
            Some(if use_tcc_broker {
                "supervisor_started_herdr_via_stable_tcc_broker".to_owned()
            } else {
                "supervisor_started_herdr_direct".to_owned()
            }),
        );
        save_state(paths, state)?;

        let started = Instant::now();
        let mut last_probe = HealthProbe {
            state: "socket_missing",
            reason: None,
        };
        while started.elapsed() < STARTUP_BUDGET {
            if let Ok(Some(status)) = child.try_wait() {
                state.owned_pid = None;
                state.failure_streak = state.failure_streak.saturating_add(1);
                state.next_attempt_at_ms = Some(now_ms() + recovery_delay_ms(state.failure_streak));
                state.transition(
                    "server_not_running",
                    Some(format!("supervised Herdr exited with {status}")),
                );
                save_state(paths, state)?;
                return Ok(ReconcileResult::state(state));
            }
            last_probe = probe_herdr(paths.socket()?, true);
            if last_probe.state == "healthy" {
                state.failure_streak = 0;
                state.next_attempt_at_ms = None;
                state.transition("healthy", None);
                save_state(paths, state)?;
                return Ok(ReconcileResult {
                    value: state.as_json(),
                    child: Some(child),
                    state: state.clone(),
                });
            }
            thread::sleep(STARTUP_POLL);
        }

        state.failure_streak = state.failure_streak.saturating_add(1);
        if matches!(
            last_probe.state,
            "snapshot_timeout" | "snapshot_unavailable"
        ) {
            state.next_attempt_at_ms = Some(now_ms() + RESTORE_BLOCKED_COOLDOWN_MS);
            state.transition(
                "session_restore_blocked",
                Some(format!(
                    "Herdr started but session snapshot never became ready: {}",
                    last_probe
                        .reason
                        .unwrap_or_else(|| last_probe.state.to_owned())
                )),
            );
        } else {
            state.next_attempt_at_ms = Some(now_ms() + recovery_delay_ms(state.failure_streak));
            state.transition(last_probe.state, last_probe.reason);
        }
        save_state(paths, state)?;
        Ok(ReconcileResult {
            value: state.as_json(),
            child: Some(child),
            state: state.clone(),
        })
    }

    fn stop_server_explicit(paths: &SupervisorPaths) -> Result<(), String> {
        let herdr_bin = discover_herdr_binary(paths)?;
        let mut command = Command::new(herdr_bin);
        command
            .args(["server", "stop"])
            .env("HERDR_SOCKET_PATH", paths.socket()?);
        match child_process::run_bounded_output(&mut command, Duration::from_secs(3), 16 * 1024)
            .map_err(|error| format!("cannot run Herdr server stop: {error}"))?
        {
            Some(output) if output.status.success() => Ok(()),
            Some(output) => Err(format!(
                "Herdr server stop failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            None => Err("Herdr server stop timed out after 3000ms".to_owned()),
        }
    }

    fn probe_herdr(socket: &Path, include_snapshot: bool) -> HealthProbe {
        if !socket.exists() {
            return HealthProbe {
                state: "socket_missing",
                reason: Some(format!("{}: No such file or directory", socket.display())),
            };
        }
        let client = HerdrClient::new(socket);
        if let Err(error) = client.call_with_timeout("ping", json!({}), RPC_TIMEOUT) {
            return HealthProbe {
                state: if error.code == "timeout" {
                    "ping_timeout"
                } else if error.code == "socket_missing" {
                    "socket_missing"
                } else if error.code == "connection_refused" {
                    "server_not_running"
                } else {
                    "ping_unavailable"
                },
                reason: Some(error.to_string()),
            };
        }
        if !include_snapshot {
            return HealthProbe {
                state: "healthy",
                reason: None,
            };
        }
        match client.call_with_timeout("session.snapshot", json!({}), RPC_TIMEOUT) {
            Ok(_) => HealthProbe {
                state: "healthy",
                reason: None,
            },
            Err(error) => HealthProbe {
                state: if error.code == "timeout" {
                    "snapshot_timeout"
                } else {
                    "snapshot_unavailable"
                },
                reason: Some(error.to_string()),
            },
        }
    }

    fn remove_stale_socket(socket: &Path) -> Result<(), String> {
        let metadata = fs::symlink_metadata(socket)
            .map_err(|error| format!("cannot inspect stale Herdr socket: {error}"))?;
        if !metadata.file_type().is_socket() {
            return Err(format!(
                "refusing stale-socket cleanup because {} is not a Unix socket",
                socket.display()
            ));
        }
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(format!(
                "refusing stale-socket cleanup because {} is not owned by the current user",
                socket.display()
            ));
        }
        match std::os::unix::net::UnixStream::connect(socket) {
            Ok(_) => Err(format!(
                "refusing stale-socket cleanup because {} accepted a connection",
                socket.display()
            )),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                if error.kind() == std::io::ErrorKind::NotFound {
                    return Ok(());
                }
                fs::remove_file(socket).map_err(|remove_error| {
                    format!(
                        "cannot remove verified stale Herdr socket {}: {remove_error}",
                        socket.display()
                    )
                })
            }
            Err(error) => Err(format!(
                "refusing stale-socket cleanup for {} after unexpected connect error: {error}",
                socket.display()
            )),
        }
    }

    fn process_alive(pid: u32) -> bool {
        let result = unsafe { libc::kill(pid as i32, 0) };
        if result == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    fn server_running_status(herdr_bin: &Path, socket: &Path) -> Result<Option<bool>, String> {
        let mut command = Command::new(herdr_bin);
        command
            .args(["status", "server", "--json"])
            .env("HERDR_SOCKET_PATH", socket);
        let Some(output) =
            child_process::run_bounded_output(&mut command, Duration::from_secs(2), 32 * 1024)
                .map_err(|error| format!("cannot query Herdr server status: {error}"))?
        else {
            return Ok(None);
        };
        if !output.status.success() || output.truncated {
            return Ok(None);
        }
        let value: Value = match serde_json::from_slice(&output.stdout) {
            Ok(value) => value,
            Err(_) => return Ok(None),
        };
        Ok(value.get("running").and_then(Value::as_bool))
    }

    fn discover_herdr_binary(paths: &SupervisorPaths) -> Result<PathBuf, String> {
        let candidates = [
            env::var_os("HERDR_BIN").map(PathBuf::from),
            Some(paths.home.join(".local/bin/herdr")),
            Some(PathBuf::from("/opt/homebrew/bin/herdr")),
            Some(PathBuf::from("/usr/local/bin/herdr")),
        ];
        candidates
            .into_iter()
            .flatten()
            .find(|path| {
                path.metadata().is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            })
            .ok_or_else(|| {
                "cannot locate executable Herdr binary for dependency recovery".to_owned()
            })
    }

    fn load_state(paths: &SupervisorPaths) -> Result<SupervisorState, String> {
        match fs::read(&paths.state) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| format!("cannot parse Herdr supervisor state: {error}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(SupervisorState::default())
            }
            Err(error) => Err(format!("cannot read Herdr supervisor state: {error}")),
        }
    }

    fn save_state(paths: &SupervisorPaths, state: &SupervisorState) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|error| format!("cannot encode Herdr supervisor state: {error}"))?;
        atomic_write(&paths.state, &bytes, 0o600)
    }

    fn save_state_if_changed(
        paths: &SupervisorPaths,
        before: &SupervisorState,
        state: &SupervisorState,
    ) -> Result<(), String> {
        if state.changed_from(before) {
            save_state(paths, state)?;
        }
        Ok(())
    }

    fn atomic_write(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no parent", path.display()))?;
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let tmp = parent.join(format!(
            ".{}.tmp-{}",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("state"),
            std::process::id()
        ));
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(mode)
            .open(&tmp)
            .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
        file.write_all(bytes)
            .map_err(|error| format!("cannot write {}: {error}", tmp.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", tmp.display()))?;
        fs::rename(&tmp, path)
            .map_err(|error| format!("cannot activate {}: {error}", path.display()))
    }

    fn encode_plist(paths: &SupervisorPaths) -> Result<Vec<u8>, String> {
        let mut dict = Dictionary::new();
        dict.insert("Label".to_owned(), PlistValue::String(LABEL.to_owned()));
        dict.insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![
                PlistValue::String(paths.current_binary.to_string_lossy().into_owned()),
                PlistValue::String("herdr-supervisor".to_owned()),
                PlistValue::String("run".to_owned()),
            ]),
        );
        dict.insert("RunAtLoad".to_owned(), PlistValue::Boolean(true));
        dict.insert("KeepAlive".to_owned(), PlistValue::Boolean(true));
        dict.insert(
            "ThrottleInterval".to_owned(),
            PlistValue::Integer(LAUNCHD_THROTTLE_SECONDS.into()),
        );
        dict.insert(
            "ProcessType".to_owned(),
            PlistValue::String("Background".to_owned()),
        );
        dict.insert(
            "StandardOutPath".to_owned(),
            PlistValue::String(paths.log.to_string_lossy().into_owned()),
        );
        dict.insert(
            "StandardErrorPath".to_owned(),
            PlistValue::String(paths.log.to_string_lossy().into_owned()),
        );
        let mut env_dict = Dictionary::new();
        env_dict.insert(
            "HOME".to_owned(),
            PlistValue::String(paths.home.to_string_lossy().into_owned()),
        );
        env_dict.insert(
            "HERDR_MCP_CONFIG_DIR".to_owned(),
            PlistValue::String(paths.runtime.config_dir.to_string_lossy().into_owned()),
        );
        env_dict.insert(
            "HERDR_SOCKET_PATH".to_owned(),
            PlistValue::String(paths.socket()?.to_string_lossy().into_owned()),
        );
        env_dict.insert(
            "PATH".to_owned(),
            PlistValue::String(format!(
                "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
                paths.home.display()
            )),
        );
        dict.insert(
            "EnvironmentVariables".to_owned(),
            PlistValue::Dictionary(env_dict),
        );
        let mut bytes = Vec::new();
        plist::to_writer_xml(&mut bytes, &PlistValue::Dictionary(dict))
            .map_err(|error| format!("cannot encode Herdr supervisor plist: {error}"))?;
        Ok(bytes)
    }

    pub(super) fn shared_owned_supervisor_for_other_config(
        runtime: &RuntimePaths,
    ) -> Result<bool, String> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "cannot determine HOME for Herdr supervisor".to_owned())?;
        let plist = home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"));
        if !plist.exists() {
            return Ok(false);
        }
        let value = PlistValue::from_file(&plist)
            .map_err(|error| format!("cannot parse existing supervisor plist: {error}"))?;
        let Some(owner_config) = owned_config_root_from_plist(&value) else {
            return Ok(false);
        };
        Ok(owner_config != runtime.config_dir)
    }

    pub(super) fn owned_config_root_from_plist(value: &PlistValue) -> Option<PathBuf> {
        owned_config_root_from_plist_for_label(value, LABEL)
    }

    pub(super) fn owned_config_root_from_plist_for_label(
        value: &PlistValue,
        expected_label: &str,
    ) -> Option<PathBuf> {
        let dict = value.as_dictionary()?;
        if dict.get("Label").and_then(PlistValue::as_string) != Some(expected_label) {
            return None;
        }
        let args = dict.get("ProgramArguments")?.as_array()?;
        let args = args
            .iter()
            .map(PlistValue::as_string)
            .collect::<Option<Vec<_>>>()?;
        if args.len() != 3 || args[1] != "herdr-supervisor" || args[2] != "run" {
            return None;
        }
        let environment = dict.get("EnvironmentVariables")?.as_dictionary()?;
        let owner_config = PathBuf::from(environment.get("HERDR_MCP_CONFIG_DIR")?.as_string()?);
        let expected_binary = owner_config.join("runtime/current/herdr-mcp");
        if Path::new(args[0]) != expected_binary {
            return None;
        }
        Some(owner_config)
    }

    fn owned_plist(paths: &SupervisorPaths) -> Result<bool, String> {
        let value = PlistValue::from_file(&paths.plist)
            .map_err(|error| format!("cannot parse existing supervisor plist: {error}"))?;
        let Some(dict) = value.as_dictionary() else {
            return Ok(false);
        };
        if dict.get("Label").and_then(PlistValue::as_string) != Some(LABEL) {
            return Ok(false);
        }
        let Some(args) = dict.get("ProgramArguments").and_then(PlistValue::as_array) else {
            return Ok(false);
        };
        let args = args
            .iter()
            .filter_map(PlistValue::as_string)
            .collect::<Vec<_>>();
        Ok(args
            == [
                paths.current_binary.to_string_lossy().as_ref(),
                "herdr-supervisor",
                "run",
            ])
    }

    fn launch_domain() -> String {
        format!("gui/{}", unsafe { libc::geteuid() })
    }

    fn launch_domain_job() -> String {
        format!("{}/{}", launch_domain(), LABEL)
    }

    fn is_loaded() -> Result<bool, String> {
        let mut command = Command::new("/bin/launchctl");
        command.args(["print", &launch_domain_job()]);
        match child_process::run_bounded_output(&mut command, Duration::from_secs(2), 16 * 1024)
            .map_err(|error| format!("cannot inspect Herdr supervisor LaunchAgent: {error}"))?
        {
            Some(output) => Ok(output.status.success()),
            None => Err("launchctl print timed out after 2000ms".to_owned()),
        }
    }

    fn launchctl(args: &[&str]) -> Result<(), String> {
        let mut command = Command::new("/bin/launchctl");
        command.args(args);
        match child_process::run_bounded_output(&mut command, Duration::from_secs(5), 32 * 1024)
            .map_err(|error| format!("cannot run launchctl: {error}"))?
        {
            Some(output) if output.status.success() => Ok(()),
            Some(output) => Err(format!(
                "launchctl {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            None => Err(format!("launchctl {} timed out", args.join(" "))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn supervisor_capability_requires_an_explicit_help_command() {
        assert!(platform::help_declares_supervisor_command(
            "Advanced:\n  herdr-mcp herdr-supervisor <install|status>\n"
        ));
        assert!(!platform::help_declares_supervisor_command(
            "This build documents herdr-supervisor recovery but has no command.\n"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn loaded_supervisor_install_is_noop_only_when_configuration_matches() {
        use platform::{InstallDisposition, install_disposition};

        assert_eq!(
            install_disposition(true, true, true, true).unwrap(),
            InstallDisposition::NoopLoaded
        );
        assert!(install_disposition(true, true, true, false).is_err());
        assert!(install_disposition(false, true, true, false).is_err());
        assert!(install_disposition(true, false, false, false).is_err());
        assert_eq!(
            install_disposition(false, true, false, false).unwrap(),
            InstallDisposition::WritePlist
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn shared_supervisor_owner_requires_matching_config_root_and_runtime_argv() {
        use plist::{Dictionary, Value as PlistValue};
        use std::path::PathBuf;

        let owner = PathBuf::from("/tmp/herdr-owned-config");
        let mut environment = Dictionary::new();
        environment.insert(
            "HERDR_MCP_CONFIG_DIR".to_owned(),
            PlistValue::String(owner.to_string_lossy().into_owned()),
        );
        let mut dict = Dictionary::new();
        dict.insert("Label".to_owned(), PlistValue::String(LABEL.to_owned()));
        dict.insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![
                PlistValue::String(
                    owner
                        .join("runtime/current/herdr-mcp")
                        .to_string_lossy()
                        .into_owned(),
                ),
                PlistValue::String("herdr-supervisor".to_owned()),
                PlistValue::String("run".to_owned()),
            ]),
        );
        dict.insert(
            "EnvironmentVariables".to_owned(),
            PlistValue::Dictionary(environment),
        );
        let valid = PlistValue::Dictionary(dict.clone());
        assert_eq!(
            platform::owned_config_root_from_plist(&valid),
            Some(owner.clone())
        );

        dict.insert(
            "ProgramArguments".to_owned(),
            PlistValue::Array(vec![
                PlistValue::String("/tmp/foreign/herdr-mcp".to_owned()),
                PlistValue::String("herdr-supervisor".to_owned()),
                PlistValue::String("run".to_owned()),
            ]),
        );
        assert_eq!(
            platform::owned_config_root_from_plist(&PlistValue::Dictionary(dict)),
            None
        );
    }

    #[test]
    fn recovery_backoff_is_bounded() {
        assert_eq!(recovery_delay_ms(0), 1_000);
        assert_eq!(recovery_delay_ms(1), 2_000);
        assert_eq!(recovery_delay_ms(2), 5_000);
        assert_eq!(recovery_delay_ms(5), 60_000);
        assert_eq!(recovery_delay_ms(100), 60_000);
    }

    #[test]
    fn user_stop_state_is_persistent_and_explicit() {
        let mut state = SupervisorState {
            desired_running: false,
            ..SupervisorState::default()
        };
        state.transition("user_stopped", Some("disabled_by_user".to_owned()));
        let encoded = serde_json::to_vec(&state).unwrap();
        let decoded: SupervisorState = serde_json::from_slice(&encoded).unwrap();
        assert!(!decoded.desired_running);
        assert_eq!(decoded.health_state, "user_stopped");
    }

    #[test]
    fn steady_state_does_not_mark_supervisor_state_dirty() {
        let state = SupervisorState::default();
        assert!(!state.changed_from(&state));

        let mut changed = state.clone();
        changed.health_state = "healthy".to_owned();
        assert!(changed.changed_from(&state));
    }

    #[test]
    fn snapshot_probe_is_periodic_and_immediate_for_unhealthy_recovery() {
        assert!(snapshot_probe_due("unknown", Some(9_999), 10_000));
        assert!(snapshot_probe_due("healthy", None, 0));
        assert!(!snapshot_probe_due("healthy", Some(1_000), 12_999));
        assert!(snapshot_probe_due("healthy", Some(1_000), 13_000));
    }

    #[test]
    fn connector_ready_single_host_layouts_require_host_health_and_herdr_probe_without_sidecar() {
        use crate::config::RuntimeBackend;

        for layout in ["single_host_v1", "single_host_app_v1"] {
            let status = json!({ "layout": layout });
            assert!(
                connector_ready_with(
                    RuntimeBackend::Tui,
                    &status,
                    || Ok(true),
                    || unreachable!("single-host layout must not check split supervisor plist"),
                    || unreachable!("single-host layout must not check split supervisor launchd"),
                    || Ok(true),
                )
                .unwrap()
            );

            assert!(
                !connector_ready_with(
                    RuntimeBackend::Tui,
                    &status,
                    || Ok(false),
                    || unreachable!("unhealthy single-host must not fall back to sidecar plist"),
                    || unreachable!("unhealthy single-host must not fall back to sidecar launchd"),
                    || unreachable!("unhealthy single-host must fail closed before Herdr probe"),
                )
                .unwrap()
            );

            assert!(
                !connector_ready_with(
                    RuntimeBackend::Tui,
                    &status,
                    || Ok(true),
                    || unreachable!("single-host layout must not check split supervisor plist"),
                    || unreachable!("single-host layout must not check split supervisor launchd"),
                    || Ok(false),
                )
                .unwrap()
            );
        }
    }

    #[test]
    fn connector_ready_split_and_non_tui_preserve_existing_behavior() {
        use crate::config::RuntimeBackend;

        for status in [json!({ "layout": "split_candidate_v1" }), json!({})] {
            assert!(
                connector_ready_with(
                    RuntimeBackend::Tui,
                    &status,
                    || unreachable!("split/unknown layout must not use single-host path"),
                    || true,
                    || Ok(true),
                    || Ok(true),
                )
                .unwrap()
            );
            assert!(
                !connector_ready_with(
                    RuntimeBackend::Tui,
                    &status,
                    || unreachable!("split/unknown layout must not use single-host path"),
                    || false,
                    || unreachable!("missing split plist must short-circuit before launchctl"),
                    || unreachable!("missing split plist must short-circuit before Herdr probe"),
                )
                .unwrap()
            );
            assert!(
                !connector_ready_with(
                    RuntimeBackend::Tui,
                    &status,
                    || unreachable!("split/unknown layout must not use single-host path"),
                    || true,
                    || Ok(false),
                    || unreachable!(
                        "unloaded split supervisor must short-circuit before Herdr probe"
                    ),
                )
                .unwrap()
            );
            assert!(
                !connector_ready_with(
                    RuntimeBackend::Tui,
                    &status,
                    || unreachable!("split/unknown layout must not use single-host path"),
                    || true,
                    || Ok(true),
                    || Ok(false),
                )
                .unwrap()
            );
        }

        for backend in [RuntimeBackend::HerdrCore, RuntimeBackend::None] {
            for status in [json!({ "layout": "single_host_v1" }), json!({})] {
                assert!(
                    connector_ready_with(
                        backend,
                        &status,
                        || unreachable!("non-TUI backend must not probe single-host supervisor"),
                        || unreachable!("non-TUI backend must not check split plist"),
                        || unreachable!("non-TUI backend must not check split launchd"),
                        || unreachable!("non-TUI backend must not probe Herdr"),
                    )
                    .unwrap()
                );
            }
        }
    }
}
