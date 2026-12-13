use crate::cli::ServiceCommand;
use crate::config::Config;
use crate::instance::InstanceId;
use crate::link::handover::SplitLinkStopProof;
use crate::migration_journal::{self, executor};
use crate::paths::RuntimePaths;
use crate::service_manager::{SERVICE_LAYOUT_ENV_KEY, ServiceLayout, ServiceMutationLease};
use crate::single_host::{HostOwnerMode, MigrationStepKind};
use crate::state_store::StateStore;
use crate::tcc_auth::unix_now_ms;
use crate::windows_rollback::{
    StagedRollbackRecord, WINDOWS_ROLLBACK_FILE, WINDOWS_ROLLBACK_SCHEMA, WindowsRollbackOps,
    WindowsRollbackRecord, execute_rollback_transaction, file_sha256,
    generation_rollback_available, host_link_configured_for_config, is_activated_generation_record,
    plan_link_recovery, prepare_single_host_install_ledger, restore_artifact_bytes,
    rollback_generation_after_install, sync_ledger_active_generation_for_restore_split,
    sync_split_migration_ledger_for_cutover, valid_sha256_hex,
    valid_windows_generation_id as valid_generation_id, verify_generation_binary_against_ledger,
    verify_split_migration_previous_generation,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, FILETIME,
    GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
    WaitForSingleObject,
};

const IMPLEMENTATION: &str = "rust-windows-process-user";
const RUNTIME_TOKEN_SERVICE: &str = "herdr-mcp-local-runtime";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const PROCESS_RECORD_SCHEMA: u32 = 1;
const PROCESS_RECORD_MAX_BYTES: u64 = 16 * 1024;
const STARTUP_LOG_TAIL_BYTES: u64 = 8 * 1024;
const HEALTH_BUDGET: Duration = Duration::from_secs(12);
const LINK_READY_BUDGET: Duration = Duration::from_secs(15);
const MAX_WINDOWS_BACKUP_BYTES: u64 = 2 * 1024 * 1024;
const PROCESS_STOP_BUDGET_MS: u32 = 5_000;
const HOST_KIND: &str = "host";
const RUNTIME_KIND: &str = "runtime";
const LINK_KIND: &str = "link";

#[derive(Debug, Clone)]
struct WindowsPaths {
    home: PathBuf,
    config_dir: PathBuf,
    generations_dir: PathBuf,
    current_dir: PathBuf,
    current_binary: PathBuf,
    current_generation: PathBuf,
    host_process: PathBuf,
    host_log: PathBuf,
    link_enabled: PathBuf,
    startup_shortcut: PathBuf,
    port: u16,
    herdr_socket: PathBuf,
    run_value_name: String,
    link_label: String,
    instance_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct WindowsMigrationSnapshot {
    current_generation: Option<Vec<u8>>,
    runtime_record: Option<Vec<u8>>,
    link_record: Option<Vec<u8>>,
    link_enabled: Option<Vec<u8>>,
    startup_shortcut: Option<Vec<u8>>,
    #[serde(default)]
    runtime_control: Option<Vec<u8>>,
    #[serde(default)]
    runtime_status: Option<Vec<u8>>,
    #[serde(default)]
    enrolled_device: Option<String>,
}

impl WindowsPaths {
    fn discover() -> Result<Self, String> {
        let runtime = RuntimePaths::discover()?;
        let runtime_root = runtime.config_dir.join("runtime");
        let current_dir = runtime_root.join("current");
        let suffix = runtime
            .instance
            .name()
            .map(|name| format!(" - {name}"))
            .unwrap_or_default();
        let app_data = env::var_os("APPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| "APPDATA is required for Windows user autostart".to_owned())?;
        let home = crate::paths::user_home()
            .ok_or_else(|| "Windows user home directory is required".to_owned())?;
        let startup_shortcut = app_data
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join("Startup")
            .join(format!("Herdr MCP Runtime{suffix}.lnk"));
        Ok(Self {
            home,
            config_dir: runtime.config_dir.clone(),
            generations_dir: runtime_root.join("generations"),
            current_binary: current_dir.join("herdr-mcp.exe"),
            current_generation: current_dir.join("generation"),
            host_process: runtime_root.join("windows-host-process.json"),
            host_log: runtime_root.join("windows-host-startup.log"),
            link_enabled: runtime_root.join("windows-link-enabled"),
            startup_shortcut,
            current_dir,
            port: runtime.instance.default_port(),
            herdr_socket: runtime
                .herdr_socket
                .ok_or_else(|| "Windows Herdr named-pipe path is unavailable".to_owned())?,
            run_value_name: format!("Herdr MCP Runtime{suffix}"),
            link_label: format!("Herdr MCP Link{suffix}"),
            instance_name: runtime.instance.name().map(str::to_owned),
        })
    }

    fn legacy_runtime_process(&self) -> PathBuf {
        self.current_dir
            .parent()
            .unwrap()
            .join("windows-runtime-process.json")
    }

    fn legacy_link_process(&self) -> PathBuf {
        self.current_dir
            .parent()
            .unwrap()
            .join("windows-link-process.json")
    }

    fn legacy_runtime_log(&self) -> PathBuf {
        self.current_dir
            .parent()
            .unwrap()
            .join("windows-runtime-startup.log")
    }

    fn legacy_link_log(&self) -> PathBuf {
        self.current_dir
            .parent()
            .unwrap()
            .join("windows-link-startup.log")
    }

    fn runtime_control_path(&self) -> PathBuf {
        self.config_dir.join("runtime-control.json")
    }

    fn runtime_status_path(&self) -> PathBuf {
        self.config_dir.join("runtime-status.json")
    }

    fn instance_id(&self) -> Result<InstanceId, String> {
        match self.instance_name.as_deref() {
            None => Ok(InstanceId::default_instance()),
            Some(name) => InstanceId::parse(name),
        }
    }

    fn rollback_record(&self) -> PathBuf {
        self.current_dir
            .parent()
            .unwrap()
            .join(WINDOWS_ROLLBACK_FILE)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LinkHealthObservation {
    ready: bool,
    state: Option<String>,
    transport_state: Option<String>,
    reason: Option<String>,
}

struct InstallContext<'a> {
    lease: ServiceMutationLease,
    paths: &'a WindowsPaths,
    generation_binary: &'a Path,
    generation_id: &'a str,
    sha: &'a str,
    previous_generation: Option<&'a str>,
    previous_generation_sha: Option<&'a str>,
    previous_startup_shortcut: bool,
    previous_legacy_run: bool,
    previous_link_enabled: bool,
    migration: Option<(
        WindowsMigrationSnapshot,
        migration_journal::PersistedMigrationJournal,
    )>,
}

trait WindowsLifecycleBoundary {
    fn stop_managed_process(&mut self, path: &Path, kind: &str) -> Result<bool, String>;
    fn managed_process_active(&mut self, path: &Path, kind: &str) -> Result<bool, String>;
    fn spawn_managed_process(
        &mut self,
        paths: &WindowsPaths,
        kind: &str,
        args: &[&str],
        record_path: &Path,
        log_path: &Path,
    ) -> Result<bool, String>;
    fn health_once(&mut self, port: u16) -> bool;
    fn link_required(&self, paths: &WindowsPaths) -> Result<bool, String>;
    fn health_link_status(&mut self, port: u16) -> Result<LinkHealthObservation, String>;
    fn health_budget(&self) -> Duration;
    fn link_ready_budget(&self) -> Duration;
    fn poll_interval(&self) -> Duration;
    fn post_link_spawn_delay(&mut self);
    fn activate_generation(
        &mut self,
        paths: &WindowsPaths,
        generation_binary: &Path,
        generation_id: &str,
        expected_sha: &str,
    ) -> Result<(), String>;
    fn ensure_startup_shortcut(&mut self, paths: &WindowsPaths) -> Result<(), String>;
    fn read_run_value(&self, name: &str) -> Result<Option<String>, String>;
    fn delete_run_value(&mut self, name: &str) -> Result<(), String>;
    fn restore_run_value(&mut self, name: &str, value: Option<&str>) -> Result<(), String>;
    fn reconcile_link(&mut self, paths: &WindowsPaths) -> Result<(), String>;
    fn ensure_herdr_dependency(
        &mut self,
        paths: &WindowsPaths,
        log_path: &Path,
    ) -> Result<(), String>;
    fn stage_rollback_record(
        &mut self,
        path: &Path,
        record: &WindowsRollbackRecord,
    ) -> Result<StagedRollbackRecord, String>;
    fn commit_rollback_record(&mut self, staged: StagedRollbackRecord) -> Result<(), String>;
}

struct RealWindowsBoundary;

impl WindowsLifecycleBoundary for RealWindowsBoundary {
    fn stop_managed_process(&mut self, path: &Path, kind: &str) -> Result<bool, String> {
        stop_managed_process(path, kind)
    }

    fn managed_process_active(&mut self, path: &Path, kind: &str) -> Result<bool, String> {
        managed_process_active(path, kind)
    }

    fn spawn_managed_process(
        &mut self,
        paths: &WindowsPaths,
        kind: &str,
        args: &[&str],
        record_path: &Path,
        log_path: &Path,
    ) -> Result<bool, String> {
        start_managed_process(paths, kind, args, record_path, log_path)
    }

    fn health_once(&mut self, port: u16) -> bool {
        health_once(port)
    }

    fn link_required(&self, paths: &WindowsPaths) -> Result<bool, String> {
        host_link_configured(paths)
    }

    fn health_link_status(&mut self, port: u16) -> Result<LinkHealthObservation, String> {
        inspect_health_link(port)
    }

    fn health_budget(&self) -> Duration {
        HEALTH_BUDGET
    }

    fn link_ready_budget(&self) -> Duration {
        LINK_READY_BUDGET
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_millis(250)
    }

    fn post_link_spawn_delay(&mut self) {
        thread::sleep(Duration::from_millis(250));
    }

    fn activate_generation(
        &mut self,
        paths: &WindowsPaths,
        generation_binary: &Path,
        generation_id: &str,
        expected_sha: &str,
    ) -> Result<(), String> {
        activate_generation(paths, generation_binary, generation_id, expected_sha)
    }

    fn ensure_startup_shortcut(&mut self, paths: &WindowsPaths) -> Result<(), String> {
        ensure_startup_shortcut(paths)
    }

    fn read_run_value(&self, name: &str) -> Result<Option<String>, String> {
        read_run_value(name)
    }

    fn delete_run_value(&mut self, name: &str) -> Result<(), String> {
        delete_run_value(name)
    }

    fn restore_run_value(&mut self, name: &str, value: Option<&str>) -> Result<(), String> {
        restore_run_value(name, value)
    }

    fn reconcile_link(&mut self, _paths: &WindowsPaths) -> Result<(), String> {
        reconcile_link()
    }

    fn ensure_herdr_dependency(
        &mut self,
        paths: &WindowsPaths,
        log_path: &Path,
    ) -> Result<(), String> {
        if crate::runtime_adapter::resolve_process_backend_selection()?.backend
            == crate::config::RuntimeBackend::Tui
            && let Err(error) = ensure_herdr_dependency_running(paths)
        {
            record_herdr_dependency_warning_to(log_path, &error);
        }
        Ok(())
    }

    fn stage_rollback_record(
        &mut self,
        path: &Path,
        record: &WindowsRollbackRecord,
    ) -> Result<StagedRollbackRecord, String> {
        StagedRollbackRecord::stage(path, record)
    }

    fn commit_rollback_record(&mut self, staged: StagedRollbackRecord) -> Result<(), String> {
        staged.commit()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ManagedProcessRecord {
    schema_version: u32,
    kind: String,
    pid: u32,
    creation_time_100ns: u64,
    generation: String,
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct OwnedRegistryKey(HKEY);

impl Drop for OwnedRegistryKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

pub fn run(command: ServiceCommand) -> Result<ExitCode, String> {
    match command {
        ServiceCommand::Install { adopt_node } => {
            if adopt_node {
                return Err("service install --adopt-node is only supported on macOS".to_owned());
            }
            install()?;
        }
        ServiceCommand::Status => print_json(&status_value()?)?,
        ServiceCommand::Start => {
            let paths = WindowsPaths::discover()?;
            let _lease = ServiceMutationLease::acquire(&paths.config_dir)?;
            require_autostart(&paths)?;
            start_runtime(&paths)?;
            print_json(&status_value()?)?;
        }
        ServiceCommand::Stop => {
            let paths = WindowsPaths::discover()?;
            let _lease = ServiceMutationLease::acquire(&paths.config_dir)?;
            stop_managed_process(&paths.host_process, HOST_KIND)?;
            print_json(&status_value()?)?;
        }
        ServiceCommand::Restart => {
            let paths = WindowsPaths::discover()?;
            let _lease = ServiceMutationLease::acquire(&paths.config_dir)?;
            require_autostart(&paths)?;
            stop_managed_process(&paths.host_process, HOST_KIND)?;
            start_runtime(&paths)?;
            print_json(&status_value()?)?;
        }
        ServiceCommand::Uninstall => uninstall()?,
        ServiceCommand::Rollback => {
            let result = rollback()?;
            print_json(&result)?;
        }
        ServiceCommand::RestoreSplit => {
            let result = restore_split()?;
            print_json(&result)?;
        }
        ServiceCommand::Guardian { .. } => {
            return Err("service guardian is a macOS launchd recovery primitive".to_owned());
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn doctor_status() -> Result<Value, String> {
    let paths = WindowsPaths::discover()?;
    let autostart_registered = autostart_registered(&paths)?;
    let loaded = managed_process_active(&paths.host_process, HOST_KIND)?;
    let healthy = health_once(paths.port);
    let link_enabled = link_enabled(&paths)?;
    let link_loaded = loaded && health_link_ready(paths.port);
    let generation = current_generation(&paths);
    let link_healthy = !link_enabled || link_loaded;
    Ok(json!({
        "ok": autostart_registered && loaded && healthy && link_healthy,
        "implementation": IMPLEMENTATION,
        "loaded": loaded,
        "healthy": healthy,
        "label": paths.run_value_name,
        "autostart_registered": autostart_registered,
        "autostart_method": "startup-folder-shortcut",
        "autostart_path": paths.startup_shortcut,
        "legacy_run_registered": legacy_run_registered(&paths)?,
        "generation": generation,
        "current_target": generation,
        "runtime_current": paths.current_binary,
        "link_enabled": link_enabled,
        "link_loaded": link_loaded,
        "link_label": paths.link_label,
        "generation_rollback_available": is_generation_rollback_available(&paths),
        "service_layout": "single_host_v1",
        "owner": "windows-host",
    }))
}

pub fn doctor_runtime_token() -> Result<Option<String>, String> {
    match runtime_token() {
        Ok(token) => Ok(Some(token)),
        Err(error) if error.contains("cannot load Windows device credential") => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn runtime_token_for_link() -> Result<String, String> {
    runtime_token()
}

/// Read-only check of whether a legacy split `link run` process is alive.
/// Returns `None` if the process record or OS handle cannot be verified.
pub(crate) fn legacy_link_process_active(config_dir: &Path) -> Option<bool> {
    let record_path = config_dir.join("runtime").join("windows-link-process.json");
    match read_process_record(&record_path, LINK_KIND) {
        Ok(None) => Some(false),
        Ok(Some(record)) => process_record_active(&record).ok(),
        Err(_) => None,
    }
}

fn enrolled_device_id(paths: &WindowsPaths) -> Result<Option<String>, String> {
    let instance = paths.instance_id()?;
    let (config, _) =
        Config::read_only_for_instance(&paths.config_dir.join("config.json"), &instance)?;
    Ok(config.edge_device_id)
}

fn host_link_configured(paths: &WindowsPaths) -> Result<bool, String> {
    let instance = paths.instance_id()?;
    let (config, _) =
        Config::read_only_for_instance(&paths.config_dir.join("config.json"), &instance)?;
    let env_map: std::collections::HashMap<String, String> = env::vars().collect();
    Ok(host_link_configured_for_config(&config, &env_map))
}

pub fn prepare_candidate_environment(port: u16) -> Result<(), String> {
    if env::var_os("HERDR_MCP_TOKEN").is_some() {
        return Ok(());
    }
    let paths = WindowsPaths::discover()?;
    let token = runtime_token()?;
    let generation = current_generation(&paths)
        .ok_or_else(|| "Windows runtime/current generation marker is missing".to_owned())?;
    unsafe {
        env::set_var("HERDR_MCP_TOKEN", token);
        env::set_var("HERDR_MCP_HOST", "127.0.0.1");
        env::set_var("HERDR_MCP_PORT", port.to_string());
        env::set_var("HERDR_MCP_CONFIG_DIR", &paths.config_dir);
        env::set_var("HERDR_MCP_STATE_DIR", &paths.config_dir);
        // D11A: the candidate inherits the runtime defaults for the contract
        // profile (`current`) and the skill network (enabled) instead of a
        // manufactured `epoch2` / `1` pin.
        env::set_var("HERDR_SOCKET_PATH", &paths.herdr_socket);
        env::set_var("HERDR_MCP_RUNTIME_GENERATION", generation);
        env::set_var("HERDR_MCP_SERVICE_IMPL", IMPLEMENTATION);
    }
    Ok(())
}

pub fn install_link() -> Result<(), String> {
    let runtime = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&runtime.config_file, &runtime.instance)?;
    if config.edge_device_id.is_none() {
        return Err(
            "Windows Link install requires an enrolled edge.device_id; run `herdr-mcp worker connect` first"
                .to_owned(),
        );
    }
    reconcile_link()
}

pub fn uninstall_link() -> Result<(), String> {
    let paths = WindowsPaths::discover()?;
    set_link_enabled(&paths, false)
}

pub fn print_link_status() -> Result<ExitCode, String> {
    let paths = WindowsPaths::discover()?;
    let enabled = link_enabled(&paths)?;
    let loaded = managed_process_active(&paths.host_process, HOST_KIND)?;
    let link_loaded = loaded && health_link_ready(paths.port);
    print_json(&json!({
        "ok": !enabled || link_loaded,
        "implementation": IMPLEMENTATION,
        "loaded": link_loaded,
        "host_loaded": loaded,
        "enabled": enabled,
        "label": paths.link_label,
        "generation": current_generation(&paths),
    }))?;
    Ok(ExitCode::SUCCESS)
}

pub fn reconcile_link() -> Result<(), String> {
    let paths = WindowsPaths::discover()?;
    let runtime = RuntimePaths::discover()?;
    let config = Config::load_for_instance(&runtime.config_file, &runtime.instance)?;
    if config.edge_device_id.is_none() {
        return Ok(());
    }
    if !paths.current_binary.exists() {
        return Err(
            "Windows runtime is not installed; run `herdr-mcp install` before activating the Link"
                .to_owned(),
        );
    }
    let service = config.edge_link_keychain_service().ok_or_else(|| {
        "Windows Link activation cannot derive the device credential key".to_owned()
    })?;
    let account = current_account()?;
    crate::credential_store::load(&service, &account).map_err(|error| {
        format!("Windows Link activation cannot load enrolled device credential: {error}")
    })?;
    runtime_token()?;

    // A Windows service install can atomically move runtime/current while the
    // durable runtime-control document still names the previous generation.
    // Reconcile that document before starting/restarting Link; otherwise Link
    // faithfully re-advertises the stale desired generation to Edge and every
    // reserved request is fenced before dispatch.
    reconcile_runtime_control(&paths, &runtime)?;

    let was_enabled = link_enabled(&paths)?;
    set_link_enabled(&paths, true)?;
    if let Err(error) = start_link(&paths) {
        if !was_enabled {
            set_link_enabled(&paths, false).ok();
        }
        return Err(error);
    }
    Ok(())
}

fn reconcile_runtime_control(paths: &WindowsPaths, runtime: &RuntimePaths) -> Result<(), String> {
    let generation = current_generation(paths)
        .ok_or_else(|| "Windows runtime/current generation marker is missing".to_owned())?;
    crate::link::migrate_runtime_control::reconcile_current_generation_for_runtime_at(
        &runtime.config_dir,
        &paths.current_binary,
        &generation,
        &runtime.config_dir.join("runtime-control.json"),
        &runtime.config_dir.join("runtime-status.json"),
    )
    .map(|_| ())
}

fn unix_now_ms_i64() -> i64 {
    i64::try_from(unix_now_ms()).unwrap_or(i64::MAX)
}

fn activate_ledger_generation(config_dir: &Path, generation_id: &str) -> Result<(), String> {
    let mut store = StateStore::open_in_dir(config_dir, "state")?;
    store.activate_runtime_generation(generation_id, unix_now_ms_i64())
}

fn is_generation_rollback_available(paths: &WindowsPaths) -> bool {
    let has_legacy_split =
        paths.legacy_runtime_process().exists() || paths.legacy_link_process().exists();
    generation_rollback_available(
        &paths.config_dir,
        &paths.rollback_record(),
        current_generation(paths).as_deref(),
        &paths.generations_dir,
        has_legacy_split,
    )
}

fn install() -> Result<(), String> {
    let paths = WindowsPaths::discover()?;
    let lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    fs::create_dir_all(&paths.generations_dir)
        .map_err(|error| format!("cannot create Windows generations directory: {error}"))?;
    fs::create_dir_all(&paths.current_dir)
        .map_err(|error| format!("cannot create Windows runtime/current directory: {error}"))?;

    let source = env::current_exe()
        .map_err(|error| format!("cannot resolve current herdr-mcp binary: {error}"))?;
    let sha = file_sha256(&source)?;
    let generation_id = format!("rust-{}", &sha[..16]);
    let generation_dir = paths.generations_dir.join(&generation_id);
    let generation_binary = generation_dir.join("herdr-mcp.exe");
    if generation_binary.exists() {
        if file_sha256(&generation_binary)? != sha {
            return Err(format!(
                "immutable Windows generation {generation_id} has unexpected content"
            ));
        }
    } else {
        fs::create_dir_all(&generation_dir)
            .map_err(|error| format!("cannot create Windows generation: {error}"))?;
        copy_verified(&source, &generation_binary, &sha)?;
    }

    ensure_runtime_token()?;
    let previous_generation = current_generation(&paths);
    let previous_startup_shortcut = startup_shortcut_owned(&paths)?;
    let previous_run_value = read_run_value(&paths.run_value_name)?;
    let expected_run_value = autostart_command(&paths)?;
    if let Some(existing) = previous_run_value.as_deref()
        && existing != expected_run_value
    {
        return Err(format!(
            "legacy HKCU Run value '{}' exists with an unexpected command; refusing to overwrite it",
            paths.run_value_name
        ));
    }
    let previous_link_enabled = link_enabled(&paths)?;
    let (migration, previous_generation_sha) = prepare_install_with_lease(
        &paths,
        &lease,
        &generation_id,
        &generation_binary,
        &sha,
        previous_generation.as_deref(),
    )?;

    let ctx = InstallContext {
        lease,
        paths: &paths,
        generation_binary: &generation_binary,
        generation_id: &generation_id,
        sha: &sha,
        previous_generation: previous_generation.as_deref(),
        previous_generation_sha: previous_generation_sha.as_deref(),
        previous_startup_shortcut,
        previous_legacy_run: previous_run_value.is_some(),
        previous_link_enabled,
        migration,
    };
    let mut boundary = RealWindowsBoundary;
    install_cutover_with(ctx, &mut boundary)?;

    print_json(&json!({
        "ok": true,
        "action": "service_install",
        "implementation": IMPLEMENTATION,
        "generation": generation_id,
        "runtime_current": paths.current_binary,
        "autostart": paths.startup_shortcut,
        "autostart_method": "startup-folder-shortcut",
        "legacy_run_removed": previous_run_value.is_some(),
        "link_reconciled": health_link_ready(paths.port),
        "runtime_token_printed": false,
        "user_cli": ensure_windows_user_cli(&paths)?,
    }))
}

#[allow(clippy::type_complexity)]
fn prepare_install_with_lease(
    paths: &WindowsPaths,
    lease: &ServiceMutationLease,
    generation_id: &str,
    generation_binary: &Path,
    sha: &str,
    previous_generation: Option<&str>,
) -> Result<
    (
        Option<(
            WindowsMigrationSnapshot,
            migration_journal::PersistedMigrationJournal,
        )>,
        Option<String>,
    ),
    String,
> {
    if let Some(prev) = previous_generation {
        let runtime = read_snapshot_file(&paths.legacy_runtime_process())?;
        let link = read_snapshot_file(&paths.legacy_link_process())?;
        if runtime.is_some() || link.is_some() {
            let prev_sha = verify_split_migration_previous_generation(
                &paths.config_dir,
                &paths.generations_dir,
                &paths.current_binary,
                generation_id,
                sha,
                prev,
            )?;
            let migration = legacy_migration_with_lease(paths, lease, generation_id, Some(prev))?;
            return Ok((migration, Some(prev_sha)));
        }
    }
    let prev_sha = prepare_single_host_install_ledger(
        &paths.config_dir,
        &paths.generations_dir,
        &paths.current_binary,
        generation_id,
        generation_binary,
        sha,
        previous_generation,
        unix_now_ms_i64(),
    )?;
    Ok((None, prev_sha))
}

fn abort_uncommitted_migration_journal(
    config_dir: &Path,
    lease: &ServiceMutationLease,
    migration_id: &str,
    detail: String,
) -> Result<(), String> {
    executor::begin_pre_commit_abort(
        config_dir,
        lease,
        migration_id,
        detail.clone(),
        unix_now_ms(),
    )?;
    executor::complete_pre_commit_abort(config_dir, lease, migration_id, detail, unix_now_ms())?;
    Ok(())
}

fn install_cutover_with(
    ctx: InstallContext<'_>,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    let paths = ctx.paths;
    if file_sha256(ctx.generation_binary)? != ctx.sha {
        let error = format!(
            "Windows target generation {} failed SHA-256 verification",
            ctx.generation_id
        );
        if let Some((_, journal)) = &ctx.migration
            && let Err(abort_error) = abort_uncommitted_migration_journal(
                &paths.config_dir,
                &ctx.lease,
                &journal.journal.migration_id,
                error.clone(),
            )
        {
            return Err(format!(
                "{error}; additionally failed to abort migration journal: {abort_error}"
            ));
        }
        return Err(error);
    }

    let mut staged_rollback = None;
    if ctx.migration.is_none() {
        if let Some(prev) = ctx.previous_generation {
            let (_, ledger_sha) = verify_generation_binary_against_ledger(
                &paths.config_dir,
                &paths.generations_dir,
                prev,
                "current",
            )?;
            if let Some(expected_sha) = ctx.previous_generation_sha
                && expected_sha != ledger_sha
            {
                return Err(format!(
                    "Windows current generation {prev} ledger SHA-256 mismatch"
                ));
            }
        }
        if let Some(previous_generation) =
            rollback_generation_after_install(ctx.previous_generation, ctx.generation_id)
        {
            let record = WindowsRollbackRecord {
                schema_version: WINDOWS_ROLLBACK_SCHEMA,
                previous_generation,
                previous_startup_shortcut: ctx.previous_startup_shortcut,
                previous_legacy_run: ctx.previous_legacy_run,
                previous_link_enabled: ctx.previous_link_enabled,
            };
            staged_rollback =
                Some(boundary.stage_rollback_record(&paths.rollback_record(), &record)?);
        }
    }

    if let Some((_, journal)) = &ctx.migration {
        executor::begin_step(
            &paths.config_dir,
            &ctx.lease,
            &journal.journal.migration_id,
            MigrationStepKind::CutoverServices,
            None,
            unix_now_ms(),
        )?;
    }

    let mut ledger_activated_for_cutover = false;
    let activation = (|| -> Result<(), String> {
        if let Some((_, journal)) = &ctx.migration {
            let captured_link_pid = read_process_record(&paths.legacy_link_process(), LINK_KIND)?
                .map(|record| record.pid);
            boundary.stop_managed_process(&paths.legacy_link_process(), LINK_KIND)?;
            if boundary.managed_process_active(&paths.legacy_link_process(), LINK_KIND)?
                || paths.legacy_link_process().exists()
            {
                return Err("old Windows Link process could not be proven absent".to_owned());
            }
            executor::record_split_link_stop_proof(
                &paths.config_dir,
                &ctx.lease,
                &journal.journal.migration_id,
                SplitLinkStopProof {
                    captured_pid: captured_link_pid,
                    pid_exited: true,
                },
                unix_now_ms(),
            )?;
            boundary.stop_managed_process(&paths.legacy_runtime_process(), RUNTIME_KIND)?;
        } else {
            boundary.stop_managed_process(&paths.host_process, HOST_KIND)?;
        }
        boundary.activate_generation(paths, ctx.generation_binary, ctx.generation_id, ctx.sha)?;
        boundary.ensure_startup_shortcut(paths)?;
        if ctx.previous_legacy_run {
            boundary.delete_run_value(&paths.run_value_name)?;
        }
        start_runtime_with(paths, boundary)?;
        boundary.reconcile_link(paths)?;
        if let Some((_, journal)) = &ctx.migration {
            executor::complete_step(
                &paths.config_dir,
                &ctx.lease,
                &journal.journal.migration_id,
                MigrationStepKind::CutoverServices,
                Some("Windows host owner activated".to_owned()),
                unix_now_ms(),
            )?;
            executor::begin_step(
                &paths.config_dir,
                &ctx.lease,
                &journal.journal.migration_id,
                MigrationStepKind::VerifyPostCutover,
                None,
                unix_now_ms(),
            )?;
            verify_post_cutover_with(paths, boundary)?;
            sync_split_migration_ledger_for_cutover(
                &paths.config_dir,
                &paths.generations_dir,
                ctx.generation_id,
                ctx.generation_binary,
                ctx.sha,
                ctx.previous_generation,
                ctx.previous_generation_sha,
                unix_now_ms_i64(),
            )?;
            ledger_activated_for_cutover = true;
            remove_process_record(&paths.legacy_runtime_process())?;
            remove_process_record(&paths.legacy_link_process())?;
            remove_process_record(&paths.rollback_record())?;
            executor::complete_step(
                &paths.config_dir,
                &ctx.lease,
                &journal.journal.migration_id,
                MigrationStepKind::VerifyPostCutover,
                Some("single host owner and Link verified".to_owned()),
                unix_now_ms(),
            )?;
        } else {
            if boundary.link_required(paths)? {
                verify_post_cutover_with(paths, boundary)?;
            }
            activate_ledger_generation(&paths.config_dir, ctx.generation_id)?;
            if let Some(staged) = staged_rollback {
                boundary.commit_rollback_record(staged)?;
            } else if ctx.previous_generation.is_none() {
                remove_process_record(&paths.rollback_record())?;
            }
        }
        Ok(())
    })();
    if let Err(error) = activation {
        let restore_result = if let Some((snapshot, journal)) = &ctx.migration {
            if migration_journal::inspect_resume_state(&paths.config_dir)
                .journal
                .is_some_and(|persisted| persisted.journal.cutover_committed)
            {
                Err("migration already committed; refusing automatic pre-commit restore".to_owned())
            } else {
                let _ = executor::begin_pre_commit_abort(
                    &paths.config_dir,
                    &ctx.lease,
                    &journal.journal.migration_id,
                    "pre-commit activation failed".to_owned(),
                    unix_now_ms(),
                );
                restore_legacy_topology(&ctx, snapshot, boundary, ledger_activated_for_cutover)
                    .and_then(|()| {
                        executor::complete_pre_commit_abort(
                            &paths.config_dir,
                            &ctx.lease,
                            &journal.journal.migration_id,
                            "legacy Windows topology restored".to_owned(),
                            unix_now_ms(),
                        )
                        .map(|_| ())
                    })
            }
        } else {
            restore_single_host_topology(&ctx, boundary)
        };
        return match restore_result {
            Ok(()) => Err(format!(
                "Windows service install failed and the previous active generation was restored: {error}"
            )),
            Err(restore_error) => Err(format!(
                "Windows service install failed ({error}); failed to restore previous active generation: {restore_error}"
            )),
        };
    }

    Ok(())
}

fn verify_post_cutover_with(
    paths: &WindowsPaths,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    if !boundary.managed_process_active(&paths.host_process, HOST_KIND)? {
        return Err("Windows single-host process is not active after cutover".to_owned());
    }
    if !boundary.health_once(paths.port) {
        return Err(format!(
            "Windows single-host /health check failed on 127.0.0.1:{}",
            paths.port
        ));
    }
    if boundary.managed_process_active(&paths.legacy_link_process(), LINK_KIND)?
        || paths.legacy_link_process().exists()
    {
        return Err(
            "legacy Windows Link process or record is still present after cutover".to_owned(),
        );
    }
    if !boundary.link_required(paths)? {
        return Ok(());
    }
    let deadline = Instant::now() + boundary.link_ready_budget();
    loop {
        if !boundary.managed_process_active(&paths.host_process, HOST_KIND)? {
            return Err("Windows single-host process exited while waiting for Link".to_owned());
        }
        let observation = match boundary.health_link_status(paths.port) {
            Ok(obs) if obs.ready => return Ok(()),
            Ok(obs) => format!(
                "state={}, transport_state={}, reason={}",
                obs.state.as_deref().unwrap_or("unknown"),
                obs.transport_state.as_deref().unwrap_or("unknown"),
                obs.reason.as_deref().unwrap_or("none")
            ),
            Err(error) => error,
        };
        if Instant::now() >= deadline {
            return Err(format!(
                "Windows single-host Link did not become ready on 127.0.0.1:{} ({observation})",
                paths.port
            ));
        }
        thread::sleep(boundary.poll_interval());
    }
}

fn restore_legacy_topology(
    ctx: &InstallContext<'_>,
    snapshot: &WindowsMigrationSnapshot,
    boundary: &mut dyn WindowsLifecycleBoundary,
    ledger_activated_for_cutover: bool,
) -> Result<(), String> {
    let paths = ctx.paths;
    boundary
        .stop_managed_process(&paths.host_process, HOST_KIND)
        .ok();
    remove_process_record(&paths.host_process).ok();
    restore_generation(paths, ctx.previous_generation, ctx.previous_generation_sha)?;
    restore_windows_migration(paths, snapshot)?;
    if ledger_activated_for_cutover && let Some(prev) = ctx.previous_generation {
        activate_ledger_generation(&paths.config_dir, prev)?;
    }
    let expected_run = autostart_command(paths)?;
    boundary.restore_run_value(
        &paths.run_value_name,
        ctx.previous_legacy_run.then_some(expected_run.as_str()),
    )?;
    start_legacy_runtime_with(paths, boundary)?;
    if snapshot.link_enabled.is_some() {
        start_legacy_link_with(paths, boundary)?;
    } else {
        remove_process_record(&paths.legacy_link_process()).ok();
    }
    Ok(())
}

struct SingleHostRestoreTarget<'a> {
    previous_generation: Option<&'a str>,
    expected_sha256: Option<&'a str>,
    previous_startup_shortcut: bool,
    previous_legacy_run: bool,
    previous_link_enabled: bool,
}

impl<'a> SingleHostRestoreTarget<'a> {
    fn from_install_context(ctx: &'a InstallContext<'a>) -> Self {
        Self {
            previous_generation: ctx.previous_generation,
            expected_sha256: ctx.previous_generation_sha,
            previous_startup_shortcut: ctx.previous_startup_shortcut,
            previous_legacy_run: ctx.previous_legacy_run,
            previous_link_enabled: ctx.previous_link_enabled,
        }
    }

    fn from_rollback_record(record: &'a WindowsRollbackRecord, expected_sha256: &'a str) -> Self {
        Self {
            previous_generation: Some(record.previous_generation.as_str()),
            expected_sha256: Some(expected_sha256),
            previous_startup_shortcut: record.previous_startup_shortcut,
            previous_legacy_run: record.previous_legacy_run,
            previous_link_enabled: record.previous_link_enabled,
        }
    }
}

fn restore_single_host_topology(
    ctx: &InstallContext<'_>,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    let target = SingleHostRestoreTarget::from_install_context(ctx);
    restore_single_host_state(ctx.paths, &target, boundary)?;
    if let Some(prev) = ctx.previous_generation {
        activate_ledger_generation(&ctx.paths.config_dir, prev)?;
    }
    Ok(())
}

fn restore_single_host_state(
    paths: &WindowsPaths,
    target: &SingleHostRestoreTarget<'_>,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    if let Err(error) = boundary.stop_managed_process(&paths.host_process, HOST_KIND) {
        if boundary.managed_process_active(&paths.host_process, HOST_KIND)? {
            return Err(error);
        }
        remove_process_record(&paths.host_process)?;
    }
    if boundary.managed_process_active(&paths.host_process, HOST_KIND)? {
        return Err(
            "Windows single-host process is still active before generation switch".to_owned(),
        );
    }
    restore_generation_with(
        paths,
        target.previous_generation,
        target.expected_sha256,
        boundary,
    )?;
    if target.previous_startup_shortcut {
        boundary.ensure_startup_shortcut(paths)?;
    } else {
        remove_startup_shortcut_if_owned(paths)?;
    }
    let expected_run_value = autostart_command(paths)?;
    let existing_run_value = boundary.read_run_value(&paths.run_value_name)?;
    if let Some(existing) = existing_run_value.as_deref()
        && existing != expected_run_value
    {
        return Err(format!(
            "legacy HKCU Run value '{}' is not owned by this installation; refusing to modify it",
            paths.run_value_name
        ));
    }
    if target.previous_legacy_run {
        boundary.restore_run_value(&paths.run_value_name, Some(&expected_run_value))?;
    } else if existing_run_value.is_some() {
        boundary.delete_run_value(&paths.run_value_name)?;
    }
    set_link_enabled(paths, target.previous_link_enabled)?;
    if let Some(expected_gen) = target.previous_generation {
        start_runtime_with(paths, boundary)?;
        let link_plan =
            plan_link_recovery(target.previous_link_enabled, boundary.link_required(paths)?);
        if link_plan.reconcile_link {
            boundary.reconcile_link(paths)?;
        }
        let active_record =
            read_process_record(&paths.host_process, HOST_KIND)?.ok_or_else(|| {
                "restored Windows single-host process record is missing after startup".to_owned()
            })?;
        if active_record.generation != expected_gen {
            return Err(format!(
                "restored Windows single-host process generation {} does not match expected {expected_gen}",
                active_record.generation
            ));
        }
        if link_plan.verify_link_ready {
            verify_post_cutover_with(paths, boundary)?;
        }
    } else {
        remove_process_record(&paths.host_process)?;
    }
    Ok(())
}

fn start_legacy_runtime_with(
    paths: &WindowsPaths,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    let port = paths.port.to_string();
    let record_path = paths.legacy_runtime_process();
    let log_path = paths.legacy_runtime_log();
    let spawned = boundary.spawn_managed_process(
        paths,
        RUNTIME_KIND,
        &["candidate", "--port", &port],
        &record_path,
        &log_path,
    )?;
    if let Err(error) =
        wait_for_health_for_with(paths, &record_path, RUNTIME_KIND, &log_path, boundary)
    {
        if spawned {
            boundary
                .stop_managed_process(&record_path, RUNTIME_KIND)
                .ok();
        }
        return Err(error);
    }
    boundary.ensure_herdr_dependency(paths, &log_path)?;
    Ok(())
}

fn start_legacy_link_with(
    paths: &WindowsPaths,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    if !boundary.health_once(paths.port) {
        return Err("Windows Link activation requires a healthy local runtime".to_owned());
    }
    let record_path = paths.legacy_link_process();
    let log_path = paths.legacy_link_log();
    boundary.spawn_managed_process(paths, LINK_KIND, &["link", "run"], &record_path, &log_path)?;
    boundary.post_link_spawn_delay();
    if boundary.managed_process_active(&record_path, LINK_KIND)? {
        Ok(())
    } else {
        remove_process_record(&record_path).ok();
        Err(format!(
            "Windows Link process exited during startup{}",
            startup_log_diagnostic(&log_path)
        ))
    }
}

fn read_snapshot_file(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(format!(
            "Windows migration artifact is not a regular file: {}",
            path.display()
        )),
        Ok(_) => fs::read(path).map(Some).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
fn legacy_migration(
    paths: &WindowsPaths,
    target_generation: &str,
    previous_generation: Option<&str>,
) -> Result<
    Option<(
        ServiceMutationLease,
        WindowsMigrationSnapshot,
        migration_journal::PersistedMigrationJournal,
    )>,
    String,
> {
    let Some(prev) = previous_generation else {
        return Ok(None);
    };
    let runtime = read_snapshot_file(&paths.legacy_runtime_process())?;
    let link = read_snapshot_file(&paths.legacy_link_process())?;
    if runtime.is_none() && link.is_none() {
        return Ok(None);
    }
    let lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    let Some((snapshot, journal)) =
        legacy_migration_with_lease(paths, &lease, target_generation, Some(prev))?
    else {
        return Ok(None);
    };
    Ok(Some((lease, snapshot, journal)))
}

fn legacy_migration_with_lease(
    paths: &WindowsPaths,
    lease: &ServiceMutationLease,
    target_generation: &str,
    previous_generation: Option<&str>,
) -> Result<
    Option<(
        WindowsMigrationSnapshot,
        migration_journal::PersistedMigrationJournal,
    )>,
    String,
> {
    let Some(previous_generation) = previous_generation else {
        return Ok(None);
    };
    let runtime = read_snapshot_file(&paths.legacy_runtime_process())?;
    let link = read_snapshot_file(&paths.legacy_link_process())?;
    if runtime.is_none() && link.is_none() {
        return Ok(None);
    }
    let snapshot = WindowsMigrationSnapshot {
        current_generation: read_snapshot_file(&paths.current_generation)?,
        runtime_record: runtime,
        link_record: link,
        link_enabled: read_snapshot_file(&paths.link_enabled)?,
        startup_shortcut: read_snapshot_file(&paths.startup_shortcut)?,
        runtime_control: read_snapshot_file(&paths.runtime_control_path())?,
        runtime_status: read_snapshot_file(&paths.runtime_status_path())?,
        enrolled_device: enrolled_device_id(paths)?,
    };
    let encoded_backup = encode_backup_snapshot(&snapshot)?;
    let journal = executor::open_windows(
        lease,
        target_generation,
        previous_generation.to_owned(),
        HostOwnerMode::SeparateWindowsOwners,
    )?;
    let init_result = (|| -> Result<(), String> {
        let backup_digest = write_backup_snapshot_bytes(
            &migration_journal::windows_backup_path(
                &paths.config_dir,
                &journal.journal.migration_id,
            ),
            &encoded_backup,
        )?;
        for (step, detail) in [
            (MigrationStepKind::Inventory, backup_digest),
            (
                MigrationStepKind::StageGeneration,
                "not_applicable_on_windows".to_owned(),
            ),
            (
                MigrationStepKind::StageHostService,
                "not_applicable_on_windows".to_owned(),
            ),
            (
                MigrationStepKind::VerifyTccAuthorization,
                "not_applicable_on_windows".to_owned(),
            ),
        ] {
            executor::begin_step(
                &paths.config_dir,
                lease,
                &journal.journal.migration_id,
                step,
                None,
                unix_now_ms(),
            )?;
            executor::complete_step(
                &paths.config_dir,
                lease,
                &journal.journal.migration_id,
                step,
                Some(detail),
                unix_now_ms(),
            )?;
        }
        Ok(())
    })();
    if let Err(error) = init_result {
        if let Err(abort_error) = abort_uncommitted_migration_journal(
            &paths.config_dir,
            lease,
            &journal.journal.migration_id,
            format!("legacy Windows migration preparation failed: {error}"),
        ) {
            return Err(format!(
                "{error}; additionally failed to abort migration journal: {abort_error}"
            ));
        }
        return Err(error);
    }
    Ok(Some((snapshot, journal)))
}

fn encode_backup_snapshot(snapshot: &WindowsMigrationSnapshot) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec_pretty(snapshot)
        .map_err(|error| format!("cannot encode Windows migration backup: {error}"))?;
    if bytes.len() as u64 > MAX_WINDOWS_BACKUP_BYTES {
        return Err("Windows migration backup exceeds the recovery size limit".to_owned());
    }
    Ok(bytes)
}

fn write_backup_snapshot_bytes(path: &Path, bytes: &[u8]) -> Result<String, String> {
    if bytes.len() as u64 > MAX_WINDOWS_BACKUP_BYTES {
        return Err("Windows migration backup exceeds the recovery size limit".to_owned());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create Windows migration backup dir: {error}"))?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    fs::write(&temp, bytes)
        .map_err(|error| format!("cannot stage Windows migration backup: {error}"))?;
    if path.exists() {
        fs::remove_file(path)
            .map_err(|error| format!("cannot replace Windows migration backup: {error}"))?;
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot persist Windows migration backup: {error}")
    })?;
    Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
}

fn read_backup_snapshot(
    path: &Path,
    journal: &crate::single_host::MigrationJournal,
) -> Result<WindowsMigrationSnapshot, String> {
    let meta = fs::symlink_metadata(path).map_err(|error| {
        format!(
            "cannot inspect Windows migration backup {}: {error}",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_WINDOWS_BACKUP_BYTES {
        return Err(format!(
            "Windows migration backup {} must be a bounded regular file",
            path.display()
        ));
    }
    let bytes = fs::read(path).map_err(|error| {
        format!(
            "cannot read Windows migration backup {}: {error}",
            path.display()
        )
    })?;
    if let Some(expected_digest) = journal
        .steps
        .iter()
        .find(|step| step.step == MigrationStepKind::Inventory)
        .and_then(|step| step.detail.as_deref())
        .filter(|detail| detail.starts_with("sha256:"))
    {
        let actual_digest = format!("sha256:{:x}", Sha256::digest(&bytes));
        if actual_digest != expected_digest {
            return Err("Windows migration backup checksum mismatch".to_owned());
        }
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("cannot parse Windows migration backup: {error}"))
}

struct WindowsServiceRollbackOps<'a> {
    paths: &'a WindowsPaths,
    boundary: &'a mut dyn WindowsLifecycleBoundary,
}

impl WindowsRollbackOps for WindowsServiceRollbackOps<'_> {
    fn capture_current_record(
        &mut self,
        current_generation: &str,
    ) -> Result<WindowsRollbackRecord, String> {
        let expected_run = autostart_command(self.paths)?;
        let existing_run = self.boundary.read_run_value(&self.paths.run_value_name)?;
        if let Some(existing) = existing_run.as_deref()
            && existing != expected_run
        {
            return Err(format!(
                "legacy HKCU Run value '{}' is not owned by this installation; refusing to modify it",
                self.paths.run_value_name
            ));
        }
        Ok(WindowsRollbackRecord {
            schema_version: WINDOWS_ROLLBACK_SCHEMA,
            previous_generation: current_generation.to_owned(),
            previous_startup_shortcut: startup_shortcut_owned(self.paths)?,
            previous_legacy_run: existing_run.is_some(),
            previous_link_enabled: link_enabled(self.paths)?,
        })
    }

    fn stage_record(
        &mut self,
        path: &Path,
        record: &WindowsRollbackRecord,
    ) -> Result<StagedRollbackRecord, String> {
        self.boundary.stage_rollback_record(path, record)
    }

    fn commit_record(&mut self, staged: StagedRollbackRecord) -> Result<(), String> {
        self.boundary.commit_rollback_record(staged)
    }

    fn apply_generation(
        &mut self,
        _generation: &str,
        expected_sha256: &str,
        record: &WindowsRollbackRecord,
    ) -> Result<(), String> {
        let target = SingleHostRestoreTarget::from_rollback_record(record, expected_sha256);
        restore_single_host_state(self.paths, &target, self.boundary)
    }

    fn activate_ledger_generation(&mut self, generation: &str) -> Result<(), String> {
        activate_ledger_generation(&self.paths.config_dir, generation)
    }
}

fn rollback() -> Result<Value, String> {
    let paths = WindowsPaths::discover()?;
    let mut boundary = RealWindowsBoundary;
    rollback_with(&paths, &mut boundary)
}

fn rollback_with(
    paths: &WindowsPaths,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<Value, String> {
    let _lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    let has_legacy_split =
        paths.legacy_runtime_process().exists() || paths.legacy_link_process().exists();
    let has_committed_split = executor::latest_windows_cutover(&paths.config_dir)?
        .is_some_and(|journal| journal.from_mode == HostOwnerMode::SeparateWindowsOwners);
    let current = current_generation(paths);
    let mut ops = WindowsServiceRollbackOps { paths, boundary };
    let plan = execute_rollback_transaction(
        &paths.config_dir,
        &paths.rollback_record(),
        current.as_deref(),
        &paths.generations_dir,
        has_legacy_split,
        has_committed_split,
        &mut ops,
    )?;

    Ok(json!({
        "ok": true,
        "action": "service_rollback",
        "implementation": IMPLEMENTATION,
        "service_layout": "single_host_v1",
        "generation": plan.record.previous_generation,
        "restored_generation": plan.record.previous_generation,
        "previous_generation": plan.current_generation,
    }))
}

fn restore_split() -> Result<Value, String> {
    let paths = WindowsPaths::discover()?;
    let mut boundary = RealWindowsBoundary;
    restore_split_with(&paths, &mut boundary)
}

fn restore_split_with(
    paths: &WindowsPaths,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<Value, String> {
    let lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    if paths.legacy_runtime_process().exists() || paths.legacy_link_process().exists() {
        return Err("reverse migration requires an installed Windows single host".to_owned());
    }
    let forward = executor::latest_windows_cutover(&paths.config_dir)?
        .filter(|journal| journal.from_mode == HostOwnerMode::SeparateWindowsOwners)
        .ok_or_else(|| "no committed Windows split-to-host migration to reverse".to_owned())?;
    let snapshot = read_backup_snapshot(
        &migration_journal::windows_backup_path(&paths.config_dir, &forward.migration_id),
        &forward,
    )?;
    let enrolled = enrolled_device_id(paths)?;
    if snapshot.enrolled_device != enrolled {
        return Err(
            "Windows enrollment changed since cutover; refusing to restore stale split topology"
                .to_owned(),
        );
    }
    let target_generation = forward.rollback.previous_generation.clone();
    if !valid_generation_id(&target_generation) {
        return Err("invalid previous generation in Windows migration journal".to_owned());
    }
    let target_binary = paths
        .generations_dir
        .join(&target_generation)
        .join("herdr-mcp.exe");
    let target_sha = file_sha256(&target_binary)?;
    if let Some(ledger_record) =
        crate::state_store::read_runtime_generation_readonly(&paths.config_dir, &target_generation)?
    {
        if !is_activated_generation_record(&ledger_record) {
            return Err(format!(
                "Windows split restore target {target_generation} has never been activated in generation ledger (state={})",
                ledger_record.state
            ));
        }
        if ledger_record.sha256 != target_sha {
            return Err(format!(
                "Windows split restore target {target_generation} failed SHA-256 verification against generation ledger"
            ));
        }
    } else if target_generation != format!("rust-{}", &target_sha[..16]) {
        return Err(format!(
            "Windows split restore target {target_generation} is missing from generation ledger"
        ));
    }

    let current_gen = current_generation(paths)
        .ok_or_else(|| "Windows runtime/current generation marker is missing".to_owned())?;
    let current_sha = match crate::state_store::read_runtime_generation_readonly(
        &paths.config_dir,
        &current_gen,
    )? {
        Some(record) => record.sha256,
        None => file_sha256(
            &paths
                .generations_dir
                .join(&current_gen)
                .join("herdr-mcp.exe"),
        )?,
    };
    let previous_rollback_record = read_snapshot_file(&paths.rollback_record())?;
    let current_snapshot = WindowsMigrationSnapshot {
        current_generation: read_snapshot_file(&paths.current_generation)?,
        runtime_record: None,
        link_record: None,
        link_enabled: read_snapshot_file(&paths.link_enabled)?,
        startup_shortcut: read_snapshot_file(&paths.startup_shortcut)?,
        runtime_control: read_snapshot_file(&paths.runtime_control_path())?,
        runtime_status: read_snapshot_file(&paths.runtime_status_path())?,
        enrolled_device: enrolled,
    };

    let reverse_journal = executor::open_windows(
        &lease,
        &target_generation,
        current_gen.clone(),
        HostOwnerMode::SingleHost,
    )?;
    let reverse_id = reverse_journal.journal.migration_id.clone();
    for step in [
        MigrationStepKind::Inventory,
        MigrationStepKind::StageGeneration,
        MigrationStepKind::StageHostService,
        MigrationStepKind::VerifyTccAuthorization,
    ] {
        executor::begin_step(
            &paths.config_dir,
            &lease,
            &reverse_id,
            step,
            None,
            unix_now_ms(),
        )?;
        executor::complete_step(
            &paths.config_dir,
            &lease,
            &reverse_id,
            step,
            Some("not_applicable_on_windows".to_owned()),
            unix_now_ms(),
        )?;
    }
    executor::begin_step(
        &paths.config_dir,
        &lease,
        &reverse_id,
        MigrationStepKind::CutoverServices,
        None,
        unix_now_ms(),
    )?;

    let mut ledger_synced_for_reverse = false;
    let mut rollback_record_removed = false;
    let reverse_result = (|| -> Result<(), String> {
        boundary.stop_managed_process(&paths.host_process, HOST_KIND)?;
        remove_process_record(&paths.host_process)?;
        restore_generation(paths, Some(&target_generation), Some(&target_sha))?;
        restore_windows_migration(paths, &snapshot)?;
        start_legacy_runtime_with(paths, boundary)?;
        if snapshot.link_enabled.is_some() {
            start_legacy_link_with(paths, boundary)?;
        } else {
            remove_process_record(&paths.legacy_link_process()).ok();
        }
        executor::complete_step(
            &paths.config_dir,
            &lease,
            &reverse_id,
            MigrationStepKind::CutoverServices,
            Some("legacy Windows split owners activated".to_owned()),
            unix_now_ms(),
        )?;
        executor::begin_step(
            &paths.config_dir,
            &lease,
            &reverse_id,
            MigrationStepKind::VerifyPostCutover,
            None,
            unix_now_ms(),
        )?;
        if boundary.managed_process_active(&paths.host_process, HOST_KIND)?
            || paths.host_process.exists()
        {
            return Err("Windows single-host process is still present after split restore".into());
        }
        if !boundary.managed_process_active(&paths.legacy_runtime_process(), RUNTIME_KIND)?
            || !boundary.health_once(paths.port)
        {
            return Err("restored legacy Windows runtime is not healthy".into());
        }
        if snapshot.link_enabled.is_some()
            && !boundary.managed_process_active(&paths.legacy_link_process(), LINK_KIND)?
        {
            return Err("restored legacy Windows Link process is not active".into());
        }
        sync_ledger_active_generation_for_restore_split(
            &paths.config_dir,
            &target_generation,
            &target_binary,
            &target_sha,
            unix_now_ms_i64(),
        )?;
        ledger_synced_for_reverse = true;
        remove_process_record(&paths.rollback_record())?;
        rollback_record_removed = true;
        executor::complete_step(
            &paths.config_dir,
            &lease,
            &reverse_id,
            MigrationStepKind::VerifyPostCutover,
            Some("legacy Windows split topology verified".to_owned()),
            unix_now_ms(),
        )?;
        Ok(())
    })();

    if let Err(error) = reverse_result {
        let restore_single = if migration_journal::inspect_resume_state(&paths.config_dir)
            .journal
            .is_some_and(|persisted| persisted.journal.cutover_committed)
        {
            Err("reverse migration already committed".to_owned())
        } else {
            let _ = executor::begin_pre_commit_abort(
                &paths.config_dir,
                &lease,
                &reverse_id,
                "pre-commit split restore failed".to_owned(),
                unix_now_ms(),
            );
            boundary
                .stop_managed_process(&paths.legacy_link_process(), LINK_KIND)
                .ok();
            boundary
                .stop_managed_process(&paths.legacy_runtime_process(), RUNTIME_KIND)
                .ok();
            remove_process_record(&paths.legacy_link_process()).ok();
            remove_process_record(&paths.legacy_runtime_process()).ok();
            restore_generation(paths, Some(&current_gen), Some(&current_sha))
                .and_then(|()| restore_windows_migration(paths, &current_snapshot))
                .and_then(|()| {
                    if rollback_record_removed {
                        restore_artifact_bytes([(
                            paths.rollback_record().as_path(),
                            &previous_rollback_record,
                        )])?;
                    }
                    Ok(())
                })
                .and_then(|()| {
                    if ledger_synced_for_reverse {
                        activate_ledger_generation(&paths.config_dir, &current_gen)?;
                    }
                    Ok(())
                })
                .and_then(|()| start_runtime_with(paths, boundary))
                .and_then(|()| {
                    executor::complete_pre_commit_abort(
                        &paths.config_dir,
                        &lease,
                        &reverse_id,
                        "single-host Windows topology restored".to_owned(),
                        unix_now_ms(),
                    )
                    .map(|_| ())
                })
        };
        return match restore_single {
            Ok(()) => Err(format!(
                "Windows split restore failed and single-host topology was restored: {error}"
            )),
            Err(restore_error) => Err(format!(
                "Windows split restore failed ({error}); failed to restore single-host topology: {restore_error}"
            )),
        };
    }

    Ok(json!({
        "ok": true,
        "action": "service_rollback_restore_split",
        "implementation": IMPLEMENTATION,
        "service_layout": "split_candidate_v1",
        "restored_generation": target_generation,
        "migration_id": reverse_id,
    }))
}

fn restore_windows_migration(
    paths: &WindowsPaths,
    snapshot: &WindowsMigrationSnapshot,
) -> Result<(), String> {
    restore_artifact_bytes([
        (
            paths.current_generation.as_path(),
            &snapshot.current_generation,
        ),
        (paths.link_enabled.as_path(), &snapshot.link_enabled),
        (paths.startup_shortcut.as_path(), &snapshot.startup_shortcut),
        (
            paths.runtime_control_path().as_path(),
            &snapshot.runtime_control,
        ),
        (
            paths.runtime_status_path().as_path(),
            &snapshot.runtime_status,
        ),
    ])
}

/// Maintain the stable per-user `herdr-mcp` PATH entry after a successful
/// Windows service install/upgrade. Named instances keep their default entry
/// (consistent with the Unix ownership contract).
fn ensure_windows_user_cli(paths: &WindowsPaths) -> Result<String, String> {
    if paths.instance_name.is_some() {
        return Ok("skipped".to_owned());
    }
    let link = crate::user_cli::ensure_link(&paths.home, &paths.current_binary)?;
    Ok(format!("{}", link.path.to_string_lossy()))
}

fn remove_windows_user_cli(paths: &WindowsPaths) -> Result<bool, String> {
    if paths.instance_name.is_some() {
        return Ok(false);
    }
    crate::user_cli::remove_link_if_owned(&paths.home, &paths.current_binary)
}

fn uninstall() -> Result<(), String> {
    let paths = WindowsPaths::discover()?;
    let _lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    stop_managed_process(&paths.host_process, HOST_KIND)?;
    remove_autostart_if_owned(&paths)?;
    set_link_enabled(&paths, false)?;
    let user_cli_removed = remove_windows_user_cli(&paths)?;
    print_json(&json!({
        "ok": true,
        "action": "service_uninstall",
        "implementation": IMPLEMENTATION,
        "autostart_removed": true,
        "link_disabled": true,
        "credentials_preserved": true,
        "runtime_generations_preserved": true,
        "user_cli_removed": user_cli_removed,
    }))
}

fn status_value() -> Result<Value, String> {
    let paths = WindowsPaths::discover()?;
    let autostart_registered = autostart_registered(&paths)?;
    let loaded = managed_process_active(&paths.host_process, HOST_KIND)?;
    let healthy = health_once(paths.port);
    let link_enabled = link_enabled(&paths)?;
    let link_loaded = loaded && health_link_ready(paths.port);
    Ok(json!({
        "ok": autostart_registered && loaded && healthy && (!link_enabled || link_loaded),
        "implementation": IMPLEMENTATION,
        "label": paths.run_value_name,
        "autostart_registered": autostart_registered,
        "autostart_method": "startup-folder-shortcut",
        "autostart_path": paths.startup_shortcut,
        "legacy_run_registered": legacy_run_registered(&paths)?,
        "loaded": loaded,
        "healthy": healthy,
        "generation": current_generation(&paths),
        "current_target": current_generation(&paths),
        "runtime_current": paths.current_binary,
        "link_enabled": link_enabled,
        "link_loaded": link_loaded,
        "generation_rollback_available": is_generation_rollback_available(&paths),
        "service_layout": "single_host_v1",
        "owner": "windows-host",
        "link_label": paths.link_label,
    }))
}

fn start_runtime(paths: &WindowsPaths) -> Result<(), String> {
    let mut boundary = RealWindowsBoundary;
    start_runtime_with(paths, &mut boundary)
}

fn start_runtime_with(
    paths: &WindowsPaths,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    let port = paths.port.to_string();
    let spawned = boundary.spawn_managed_process(
        paths,
        HOST_KIND,
        &["host", "run", "--port", &port],
        &paths.host_process,
        &paths.host_log,
    )?;
    if let Err(error) = wait_for_health_for_with(
        paths,
        &paths.host_process,
        HOST_KIND,
        &paths.host_log,
        boundary,
    ) {
        if spawned {
            boundary
                .stop_managed_process(&paths.host_process, HOST_KIND)
                .ok();
        }
        return Err(error);
    }

    // Herdr is an independent user-owned runtime. Keep herdr-mcp itself
    // available even if Herdr is temporarily absent, but recover the ordinary
    // Windows login path automatically when `tui` is active and an installed
    // Herdr server is not running. EventCache remains responsible for
    // reconnecting after startup.
    boundary.ensure_herdr_dependency(paths, &paths.host_log)?;
    Ok(())
}

fn ensure_herdr_dependency_running(paths: &WindowsPaths) -> Result<bool, String> {
    if herdr_dependency_reachable(paths) {
        return Ok(false);
    }

    let binary = crate::workstation::find_herdr_executable().ok_or_else(|| {
        "Herdr is not running and herdr.exe is not discoverable; install Herdr or make its executable available to the current user"
            .to_owned()
    })?;
    let mut child = Command::new(&binary)
        .arg("server")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .env("HERDR_SOCKET_PATH", &paths.herdr_socket)
        .env_remove("CLOUDFLARE_API_TOKEN")
        .env_remove("HERDR_EDGE_TOKEN")
        .env_remove("HERDR_LINK_TOKEN")
        .env_remove("HERDR_MCP_CLIENT_SECRET")
        .env_remove("HERDR_MCP_TOKEN")
        .env("HERDR_MCP_SERVICE_LAYOUT", "single_host_v1")
        .env_remove("LINK_SHARED_SECRET")
        .env_remove("STATIC_MCP_BEARER_SECRET")
        .spawn()
        .map_err(|error| {
            format!(
                "cannot start installed Herdr server {}: {error}",
                binary.display()
            )
        })?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if herdr_dependency_reachable(paths) {
            return Ok(true);
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("cannot inspect started Herdr server: {error}"))?
        {
            return Err(format!(
                "started Herdr server exited before its API became reachable: {status}"
            ));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "started Herdr server did not make {} reachable within 15 seconds",
                paths.herdr_socket.display()
            ));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn herdr_dependency_reachable(paths: &WindowsPaths) -> bool {
    crate::herdr::HerdrClient::new(&paths.herdr_socket)
        .call_with_timeout("ping", json!({}), Duration::from_millis(250))
        .is_ok()
}

fn record_herdr_dependency_warning_to(log_path: &Path, error: &str) {
    let message = format!("warning: Herdr dependency startup did not complete: {error}");
    eprintln!("{message}");
    if let Ok(mut log) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(log, "{message}");
    }
}

fn start_link(paths: &WindowsPaths) -> Result<(), String> {
    stop_managed_process(&paths.host_process, HOST_KIND)?;
    start_runtime(paths)
}

fn start_managed_process(
    paths: &WindowsPaths,
    kind: &str,
    args: &[&str],
    record_path: &Path,
    log_path: &Path,
) -> Result<bool, String> {
    let generation = current_generation(paths)
        .ok_or_else(|| "Windows runtime/current generation marker is missing".to_owned())?;
    if !paths.current_binary.is_file() {
        return Err("Windows runtime/current binary is missing".to_owned());
    }
    if let Some(record) = read_process_record(record_path, kind)? {
        if process_record_active(&record)? {
            if record.generation != generation {
                return Err(format!(
                    "Windows {kind} process {} is already running generation {} instead of {generation}",
                    record.pid, record.generation
                ));
            }
            return Ok(false);
        }
        remove_process_record(record_path)?;
    }

    let log = open_startup_log(log_path, kind)?;
    let stderr = log
        .try_clone()
        .map_err(|error| format!("cannot clone Windows {kind} startup log handle: {error}"))?;
    let mut command = Command::new(&paths.current_binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr))
        .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
        .env_remove("CLOUDFLARE_API_TOKEN")
        .env_remove("CLOUDFLARE_ACCOUNT_ID")
        .env_remove("HERDR_MCP_TOKEN")
        .env("HERDR_RUNTIME_GENERATION", &generation);
    if let Some(instance) = paths.instance_name.as_deref() {
        command.env("HERDR_MCP_INSTANCE", instance);
    }
    if kind == HOST_KIND {
        command.env(SERVICE_LAYOUT_ENV_KEY, ServiceLayout::SingleHostV1.as_str());
    } else {
        command.env_remove(SERVICE_LAYOUT_ENV_KEY);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start Windows {kind} process: {error}"))?;
    let creation_time_100ns = process_creation_time_from_handle(child.as_raw_handle() as HANDLE)
        .map_err(|error| {
            let _ = child.kill();
            format!("cannot identify Windows {kind} process: {error}")
        })?;
    let record = ManagedProcessRecord {
        schema_version: PROCESS_RECORD_SCHEMA,
        kind: kind.to_owned(),
        pid: child.id(),
        creation_time_100ns,
        generation,
    };
    if let Err(error) = write_process_record(record_path, &record) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    drop(child);
    Ok(true)
}

fn managed_process_active(path: &Path, kind: &str) -> Result<bool, String> {
    let Some(record) = read_process_record(path, kind)? else {
        return Ok(false);
    };
    process_record_active(&record)
}

fn process_record_active(record: &ManagedProcessRecord) -> Result<bool, String> {
    let Some(handle) = open_process(
        record.pid,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
    )?
    else {
        return Ok(false);
    };
    let wait = unsafe { WaitForSingleObject(handle.0, 0) };
    if wait == WAIT_OBJECT_0 {
        return Ok(false);
    }
    if wait != WAIT_TIMEOUT {
        return Err(format!(
            "cannot inspect Windows process {} wait state: {wait}",
            record.pid
        ));
    }
    Ok(process_creation_time_from_handle(handle.0)? == record.creation_time_100ns)
}

fn stop_managed_process(path: &Path, kind: &str) -> Result<bool, String> {
    let Some(record) = read_process_record(path, kind)? else {
        return Ok(false);
    };
    let Some(handle) = open_process(
        record.pid,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
    )?
    else {
        remove_process_record(path)?;
        return Ok(false);
    };
    let wait = unsafe { WaitForSingleObject(handle.0, 0) };
    if wait == WAIT_OBJECT_0 {
        remove_process_record(path)?;
        return Ok(false);
    }
    if wait != WAIT_TIMEOUT {
        return Err(format!(
            "cannot inspect Windows {kind} process {} wait state: {wait}",
            record.pid
        ));
    }
    let actual_creation = process_creation_time_from_handle(handle.0)?;
    if actual_creation != record.creation_time_100ns {
        remove_process_record(path)?;
        return Ok(false);
    }
    if unsafe { TerminateProcess(handle.0, 0) } == 0 {
        return Err(format!(
            "cannot stop Windows {kind} process {}: Win32 error {}",
            record.pid,
            unsafe { GetLastError() }
        ));
    }
    let wait = unsafe { WaitForSingleObject(handle.0, PROCESS_STOP_BUDGET_MS) };
    if wait != WAIT_OBJECT_0 {
        return Err(format!(
            "Windows {kind} process {} did not stop within {}ms (wait={wait})",
            record.pid, PROCESS_STOP_BUDGET_MS
        ));
    }
    remove_process_record(path)?;
    Ok(true)
}

fn open_process(pid: u32, access: u32) -> Result<Option<OwnedHandle>, String> {
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if !handle.is_null() {
        return Ok(Some(OwnedHandle(handle)));
    }
    let error = unsafe { GetLastError() };
    if error == ERROR_INVALID_PARAMETER {
        Ok(None)
    } else {
        Err(format!(
            "cannot open managed Windows process {pid}: Win32 error {error}"
        ))
    }
}

fn process_creation_time_from_handle(handle: HANDLE) -> Result<u64, String> {
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } == 0 {
        return Err(format!(
            "GetProcessTimes failed with Win32 error {}",
            unsafe { GetLastError() }
        ));
    }
    Ok(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

fn read_process_record(path: &Path, kind: &str) -> Result<Option<ManagedProcessRecord>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect Windows {kind} process record {}: {error}",
                path.display()
            ));
        }
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || metadata.len() > PROCESS_RECORD_MAX_BYTES
    {
        return Err(format!(
            "Windows {kind} process record is not a bounded regular file: {}",
            path.display()
        ));
    }
    let bytes = fs::read(path)
        .map_err(|error| format!("cannot read Windows {kind} process record: {error}"))?;
    let record: ManagedProcessRecord = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid Windows {kind} process record: {error}"))?;
    if record.schema_version != PROCESS_RECORD_SCHEMA
        || record.kind != kind
        || record.pid == 0
        || record.creation_time_100ns == 0
        || !valid_generation_id(&record.generation)
    {
        return Err(format!("invalid Windows {kind} process record fields"));
    }
    Ok(Some(record))
}

fn write_process_record(path: &Path, record: &ManagedProcessRecord) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Windows process record has no parent directory".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create Windows process record directory: {error}"))?;
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec(record)
        .map_err(|error| format!("cannot encode Windows process record: {error}"))?;
    fs::write(&temp, bytes)
        .map_err(|error| format!("cannot stage Windows process record: {error}"))?;
    if path.exists() {
        fs::remove_file(path)
            .map_err(|error| format!("cannot replace Windows process record: {error}"))?;
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot activate Windows process record: {error}")
    })
}

fn remove_process_record(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot remove Windows process record {}: {error}",
            path.display()
        )),
    }
}

fn autostart_arguments(paths: &WindowsPaths) -> String {
    let mut args = Vec::new();
    if let Some(instance) = paths.instance_name.as_deref() {
        args.push("--instance".to_owned());
        args.push(quote_windows_arg(instance));
    }
    args.push("service".to_owned());
    args.push("start".to_owned());
    args.join(" ")
}

fn autostart_command(paths: &WindowsPaths) -> Result<String, String> {
    let binary = paths
        .current_binary
        .to_str()
        .ok_or_else(|| "Windows runtime path is not valid UTF-8".to_owned())?;
    Ok(format!(
        "{} {}",
        quote_windows_arg(binary),
        autostart_arguments(paths)
    ))
}

fn quote_windows_arg(value: &str) -> String {
    if !value.is_empty() && !value.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        return value.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in value.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn expected_startup_shortcut(paths: &WindowsPaths) -> lnks::Shortcut {
    lnks::ShortcutBuilder::new(paths.current_binary.clone())
        .arguments(autostart_arguments(paths))
        .working_dir(paths.current_dir.clone())
        .description(format!("Start {}", paths.run_value_name))
        .window_state(lnks::WindowState::Minimized)
        .build()
}

fn same_windows_path(left: &Path, right: &Path) -> bool {
    let left = fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right = fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    left.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
}

fn startup_shortcut_matches(paths: &WindowsPaths, shortcut: &lnks::Shortcut) -> bool {
    shortcut
        .target_path
        .as_deref()
        .is_some_and(|target| same_windows_path(target, &paths.current_binary))
        && shortcut.arguments.as_deref() == Some(autostart_arguments(paths).as_str())
        && shortcut
            .working_dir
            .as_deref()
            .is_some_and(|directory| same_windows_path(directory, &paths.current_dir))
}

fn startup_shortcut_owned(paths: &WindowsPaths) -> Result<bool, String> {
    if !paths.startup_shortcut.exists() {
        return Ok(false);
    }
    let shortcut = lnks::Shortcut::load(&paths.startup_shortcut).map_err(|error| {
        format!(
            "cannot inspect Windows Startup shortcut {}: {error}",
            paths.startup_shortcut.display()
        )
    })?;
    if !startup_shortcut_matches(paths, &shortcut) {
        return Err(format!(
            "Windows Startup shortcut {} is not owned by this installation",
            paths.startup_shortcut.display()
        ));
    }
    Ok(true)
}

fn ensure_startup_shortcut(paths: &WindowsPaths) -> Result<(), String> {
    if startup_shortcut_owned(paths)? {
        return Ok(());
    }
    let parent = paths
        .startup_shortcut
        .parent()
        .ok_or_else(|| "Windows Startup shortcut has no parent directory".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create Windows Startup directory: {error}"))?;
    let temp = paths
        .startup_shortcut
        .with_extension(format!("tmp-{}.lnk", std::process::id()));
    let _ = fs::remove_file(&temp);
    let expected = expected_startup_shortcut(paths);
    expected
        .save(&temp)
        .map_err(|error| format!("cannot stage Windows Startup shortcut: {error}"))?;
    let observed = lnks::Shortcut::load(&temp)
        .map_err(|error| format!("cannot verify staged Windows Startup shortcut: {error}"))?;
    if !startup_shortcut_matches(paths, &observed) {
        let _ = fs::remove_file(&temp);
        return Err("Windows Startup shortcut failed read-after-write verification".to_owned());
    }
    fs::rename(&temp, &paths.startup_shortcut).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot activate Windows Startup shortcut: {error}")
    })?;
    if !startup_shortcut_owned(paths)? {
        return Err("Windows Startup shortcut disappeared after activation".to_owned());
    }
    Ok(())
}

fn remove_startup_shortcut_if_owned(paths: &WindowsPaths) -> Result<(), String> {
    if !startup_shortcut_owned(paths)? {
        return Ok(());
    }
    fs::remove_file(&paths.startup_shortcut).map_err(|error| {
        format!(
            "cannot remove Windows Startup shortcut {}: {error}",
            paths.startup_shortcut.display()
        )
    })
}

fn require_autostart(paths: &WindowsPaths) -> Result<(), String> {
    if autostart_registered(paths)? {
        Ok(())
    } else {
        Err("Windows user Startup shortcut is not installed; run `herdr-mcp install`".to_owned())
    }
}

fn autostart_registered(paths: &WindowsPaths) -> Result<bool, String> {
    startup_shortcut_owned(paths)
}

fn legacy_run_registered(paths: &WindowsPaths) -> Result<bool, String> {
    Ok(read_run_value(&paths.run_value_name)?.as_deref()
        == Some(autostart_command(paths)?.as_str()))
}

fn remove_autostart_if_owned(paths: &WindowsPaths) -> Result<(), String> {
    let legacy_run = read_run_value(&paths.run_value_name)?;
    if let Some(existing) = legacy_run.as_deref()
        && existing != autostart_command(paths)?
    {
        return Err(format!(
            "legacy HKCU Run value '{}' is not owned by this installation; refusing to delete it",
            paths.run_value_name
        ));
    }
    remove_startup_shortcut_if_owned(paths)?;
    if legacy_run.is_some() {
        delete_run_value(&paths.run_value_name)?;
    }
    Ok(())
}

fn restore_run_value(name: &str, value: Option<&str>) -> Result<(), String> {
    match value {
        Some(value) => set_run_value(name, value),
        None => delete_run_value(name),
    }
}

fn open_run_key_read() -> Result<Option<OwnedRegistryKey>, String> {
    let subkey = wide_z(RUN_KEY);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "cannot open HKCU Run key for read: Win32 error {status}"
        ));
    }
    Ok(Some(OwnedRegistryKey(key)))
}

fn open_run_key_write() -> Result<OwnedRegistryKey, String> {
    let subkey = wide_z(RUN_KEY);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "cannot open HKCU Run key for write: Win32 error {status}"
        ));
    }
    Ok(OwnedRegistryKey(key))
}

fn read_run_value(name: &str) -> Result<Option<String>, String> {
    let Some(key) = open_run_key_read()? else {
        return Ok(None);
    };
    read_registry_string(key.0, name)
}

fn read_registry_string(key: HKEY, name: &str) -> Result<Option<String>, String> {
    let name_w = wide_z(name);
    let mut value_type = 0u32;
    let mut byte_len = 0u32;
    let status = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            std::ptr::null_mut(),
            &mut byte_len,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "cannot query HKCU Run value '{name}': Win32 error {status}"
        ));
    }
    if value_type != REG_SZ || byte_len == 0 || byte_len > 16 * 1024 || !byte_len.is_multiple_of(2)
    {
        return Err(format!("HKCU Run value '{name}' is not a bounded REG_SZ"));
    }
    let mut data = vec![0u16; byte_len as usize / 2];
    let mut actual_len = byte_len;
    let status = unsafe {
        RegQueryValueExW(
            key,
            name_w.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            data.as_mut_ptr().cast::<u8>(),
            &mut actual_len,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "cannot read HKCU Run value '{name}': Win32 error {status}"
        ));
    }
    if !actual_len.is_multiple_of(2) || actual_len as usize > data.len() * 2 {
        return Err(format!(
            "HKCU Run value '{name}' returned an invalid length"
        ));
    }
    data.truncate(actual_len as usize / 2);
    while data.last() == Some(&0) {
        data.pop();
    }
    String::from_utf16(&data)
        .map(Some)
        .map_err(|_| format!("HKCU Run value '{name}' is not valid UTF-16"))
}

fn set_run_value(name: &str, value: &str) -> Result<(), String> {
    let key = open_run_key_write()?;
    let name_w = wide_z(name);
    let value_w = wide_z(value);
    let bytes = value_w
        .len()
        .checked_mul(2)
        .and_then(|len| u32::try_from(len).ok())
        .ok_or_else(|| "HKCU Run value is too large".to_owned())?;
    let status = unsafe {
        RegSetValueExW(
            key.0,
            name_w.as_ptr(),
            0,
            REG_SZ,
            value_w.as_ptr().cast::<u8>(),
            bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "cannot set HKCU Run value '{name}': Win32 error {status}"
        ));
    }
    let observed = read_registry_string(key.0, name)?;
    if observed.as_deref() != Some(value) {
        return Err(format!(
            "HKCU Run value '{name}' failed read-after-write verification"
        ));
    }
    Ok(())
}

fn delete_run_value(name: &str) -> Result<(), String> {
    let Some(key) = open_run_key_read_write()? else {
        return Ok(());
    };
    let name_w = wide_z(name);
    let status = unsafe { RegDeleteValueW(key.0, name_w.as_ptr()) };
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(format!(
            "cannot delete HKCU Run value '{name}': Win32 error {status}"
        ));
    }
    Ok(())
}

fn open_run_key_read_write() -> Result<Option<OwnedRegistryKey>, String> {
    let subkey = wide_z(RUN_KEY);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            &mut key,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(format!(
            "cannot open HKCU Run key for mutation: Win32 error {status}"
        ));
    }
    Ok(Some(OwnedRegistryKey(key)))
}

fn wide_z(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn link_enabled(paths: &WindowsPaths) -> Result<bool, String> {
    match fs::symlink_metadata(&paths.link_enabled) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => Err(format!(
            "Windows Link enable marker is not a regular file: {}",
            paths.link_enabled.display()
        )),
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "cannot inspect Windows Link enable marker: {error}"
        )),
    }
}

fn set_link_enabled(paths: &WindowsPaths, enabled: bool) -> Result<(), String> {
    if !enabled {
        return match fs::remove_file(&paths.link_enabled) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("cannot remove Windows Link enable marker: {error}")),
        };
    }
    let parent = paths
        .link_enabled
        .parent()
        .ok_or_else(|| "Windows Link enable marker has no parent".to_owned())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create Windows Link state directory: {error}"))?;
    let temp = paths
        .link_enabled
        .with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&temp, b"1\n")
        .map_err(|error| format!("cannot stage Windows Link enable marker: {error}"))?;
    if paths.link_enabled.exists() {
        fs::remove_file(&paths.link_enabled)
            .map_err(|error| format!("cannot replace Windows Link enable marker: {error}"))?;
    }
    fs::rename(&temp, &paths.link_enabled).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot activate Windows Link enable marker: {error}")
    })
}

fn activate_generation(
    paths: &WindowsPaths,
    generation_binary: &Path,
    generation_id: &str,
    expected_sha: &str,
) -> Result<(), String> {
    // The `herdr-mcp.cmd` shim runs this very binary, so a CLI started through
    // runtime/current can be asked to activate its own content. Windows cannot
    // delete a running image, so re-activating identical content only updates
    // the generation marker.
    if paths.current_binary.exists()
        && file_sha256(&paths.current_binary).is_ok_and(|sha| sha == expected_sha)
    {
        retire_old_binaries(&paths.current_binary);
        return write_generation_marker(&paths.current_generation, generation_id);
    }
    let temp_binary = paths
        .current_dir
        .join(format!(".herdr-mcp-{}.exe", std::process::id()));
    let _ = fs::remove_file(&temp_binary);
    copy_verified(generation_binary, &temp_binary, expected_sha)?;
    if paths.current_binary.exists() {
        // Windows permits renaming a running image but not deleting it, so the
        // previous binary is parked beside it and swept up once its process
        // has exited.
        rename_replaced_binary(&paths.current_binary).map_err(|error| {
            let _ = fs::remove_file(&temp_binary);
            format!("cannot replace stopped Windows runtime/current binary: {error}")
        })?;
    }
    fs::rename(&temp_binary, &paths.current_binary).map_err(|error| {
        let _ = fs::remove_file(&temp_binary);
        format!("cannot activate Windows runtime/current binary: {error}")
    })?;
    retire_old_binaries(&paths.current_binary);
    write_generation_marker(&paths.current_generation, generation_id)
}

/// Move the currently installed `herdr-mcp.exe` aside so a new image can take
/// its place.
fn rename_replaced_binary(current: &Path) -> Result<(), std::io::Error> {
    let mut last = None;
    for suffix in ["old".to_owned(), format!("old-{}", std::process::id())] {
        let parked = sibling_with_suffix(current, &suffix);
        // Best effort: a still-running previous image keeps its parked file.
        let _ = fs::remove_file(&parked);
        match fs::rename(current, &parked) {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error),
        }
    }
    Err(last.expect("at least one parked name is attempted"))
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// Best-effort removal of parked `.old` images left by earlier activations.
fn retire_old_binaries(current: &Path) {
    let Some(directory) = current.parent() else {
        return;
    };
    let prefix = sibling_with_suffix(current, "old")
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == prefix || name.starts_with(&format!("{prefix}-")) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn restore_generation(
    paths: &WindowsPaths,
    generation: Option<&str>,
    expected_sha: Option<&str>,
) -> Result<(), String> {
    restore_generation_with(paths, generation, expected_sha, &mut RealWindowsBoundary)
}

fn restore_generation_with(
    paths: &WindowsPaths,
    generation: Option<&str>,
    expected_sha: Option<&str>,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    let Some(generation) = generation else {
        let _ = fs::remove_file(&paths.current_binary);
        let _ = fs::remove_file(&paths.current_generation);
        return Ok(());
    };
    if !valid_generation_id(generation) {
        return Err("cannot restore invalid Windows generation id".to_owned());
    }
    let expected_sha = expected_sha.ok_or_else(|| {
        format!("cannot restore Windows generation {generation} without expected SHA-256")
    })?;
    if !valid_sha256_hex(expected_sha) {
        return Err(format!(
            "cannot restore Windows generation {generation} with invalid expected SHA-256"
        ));
    }
    let source = paths.generations_dir.join(generation).join("herdr-mcp.exe");
    boundary.activate_generation(paths, &source, generation, expected_sha)
}

fn current_generation(paths: &WindowsPaths) -> Option<String> {
    fs::read_to_string(&paths.current_generation)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| valid_generation_id(value))
}

fn write_generation_marker(path: &Path, generation: &str) -> Result<(), String> {
    if !valid_generation_id(generation) {
        return Err("invalid Windows generation id".to_owned());
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&temp, format!("{generation}\n"))
        .map_err(|error| format!("cannot stage Windows generation marker: {error}"))?;
    if path.exists() {
        fs::remove_file(path)
            .map_err(|error| format!("cannot replace Windows generation marker: {error}"))?;
    }
    fs::rename(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        format!("cannot activate Windows generation marker: {error}")
    })
}

fn runtime_token_service() -> Result<String, String> {
    let runtime = RuntimePaths::discover()?;
    Ok(match runtime.instance.name() {
        None => RUNTIME_TOKEN_SERVICE.to_owned(),
        Some(name) => format!("{RUNTIME_TOKEN_SERVICE}-{name}"),
    })
}

fn ensure_runtime_token() -> Result<(), String> {
    if runtime_token().is_ok() {
        return Ok(());
    }
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| format!("cannot generate Windows runtime token: {error}"))?;
    let token = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let account = current_account()?;
    let service = runtime_token_service()?;
    crate::credential_store::store(&service, &account, &token)
}

fn runtime_token() -> Result<String, String> {
    let account = current_account()?;
    let service = runtime_token_service()?;
    crate::credential_store::load(&service, &account)
}

fn current_account() -> Result<String, String> {
    env::var("USERNAME")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty() && value.len() <= 255 && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| "USERNAME is required for Windows service management".to_owned())
}

fn wait_for_health_for_with(
    paths: &WindowsPaths,
    record_path: &Path,
    kind: &str,
    log_path: &Path,
    boundary: &mut dyn WindowsLifecycleBoundary,
) -> Result<(), String> {
    let deadline = Instant::now() + boundary.health_budget();
    loop {
        if boundary.health_once(paths.port) {
            return Ok(());
        }
        if !boundary.managed_process_active(record_path, kind)? {
            return Err(format!(
                "Windows Herdr MCP runtime exited before becoming healthy on 127.0.0.1:{}{}",
                paths.port,
                startup_log_diagnostic(log_path)
            ));
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(boundary.poll_interval());
    }
    Err(format!(
        "Windows Herdr MCP runtime did not become healthy on 127.0.0.1:{}{}",
        paths.port,
        startup_log_diagnostic(log_path)
    ))
}

fn open_startup_log(path: &Path, kind: &str) -> Result<File, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create Windows {kind} log directory: {error}"))?;
    }
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|error| format!("cannot open Windows {kind} startup log: {error}"))
}

fn startup_log_diagnostic(path: &Path) -> String {
    match read_startup_log_tail(path) {
        Ok(text) if text.trim().is_empty() => String::new(),
        Ok(text) => format!("; startup log tail: {}", text.trim()),
        Err(error) => format!("; startup log unavailable: {error}"),
    }
}

fn read_startup_log_tail(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?
        .len();
    let start = len.saturating_sub(STARTUP_LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))
        .map_err(|error| format!("cannot seek {}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(STARTUP_LOG_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn health_once(port: u16) -> bool {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .and_then(|client| client.get(format!("http://127.0.0.1:{port}/health")).send())
        .is_ok_and(|response| response.status().is_success())
}

fn health_link_ready(port: u16) -> bool {
    inspect_health_link(port).is_ok_and(|obs| obs.ready)
}

fn inspect_health_link(port: u16) -> Result<LinkHealthObservation, String> {
    let body = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .and_then(|client| client.get(format!("http://127.0.0.1:{port}/health")).send())
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.json::<Value>())
        .map_err(|error| format!("cannot inspect /health on 127.0.0.1:{port}: {error}"))?;
    let state = body
        .pointer("/single_host/subsystems/link/state")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let transport_state = body
        .pointer("/single_host/subsystems/link/transport_state")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reason = body
        .pointer("/single_host/subsystems/link/reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(LinkHealthObservation {
        ready: state.as_deref() == Some("ready"),
        state,
        transport_state,
        reason,
    })
}

fn copy_verified(source: &Path, target: &Path, expected_sha: &str) -> Result<(), String> {
    if target.exists() {
        fs::remove_file(target)
            .map_err(|error| format!("cannot replace {}: {error}", target.display()))?;
    }
    fs::copy(source, target).map_err(|error| {
        format!(
            "cannot copy Windows runtime {} -> {}: {error}",
            source.display(),
            target.display()
        )
    })?;
    if file_sha256(target)? != expected_sha {
        let _ = fs::remove_file(target);
        return Err("Windows runtime copy failed SHA-256 verification".to_owned());
    }
    Ok(())
}

fn print_json(value: &Value) -> Result<(), String> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)
        .map_err(|error| format!("cannot encode Windows service result: {error}"))?;
    stdout
        .write_all(b"\n")
        .map_err(|error| format!("cannot write Windows service result: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_snapshot_restore_preserves_artifact_bytes() {
        let root = env::temp_dir().join(unique_test_name("herdr-mcp-migration-snapshot"));
        fs::create_dir_all(&root).unwrap();
        let paths = [
            "generation",
            "runtime.json",
            "link.json",
            "enabled",
            "startup.lnk",
        ]
        .map(|name| root.join(name));
        let contents = [
            b"rust-old".as_slice(),
            b"runtime-old",
            b"link-old",
            b"1\n",
            b"shortcut",
        ];
        for (path, bytes) in paths.iter().zip(contents) {
            fs::write(path, bytes).unwrap();
        }
        let snapshot = paths
            .iter()
            .map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>();
        for path in &paths {
            fs::write(path, b"new").unwrap();
        }
        let snapshot = paths
            .iter()
            .zip(snapshot)
            .map(|(path, bytes)| (path.as_path(), Some(bytes)))
            .collect::<Vec<_>>();
        restore_artifact_bytes(snapshot.iter().map(|(path, bytes)| (*path, bytes))).unwrap();
        for (path, expected) in paths.iter().zip(contents) {
            assert_eq!(fs::read(path).unwrap(), expected);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_single_host_record_is_idempotent() {
        let root = env::temp_dir().join(unique_test_name("herdr-mcp-single-host"));
        fs::create_dir_all(&root).unwrap();
        let record = root.join("host.json");
        let value = ManagedProcessRecord {
            schema_version: PROCESS_RECORD_SCHEMA,
            kind: HOST_KIND.to_owned(),
            pid: 1,
            creation_time_100ns: 1,
            generation: "rust-test".to_owned(),
        };
        write_process_record(&record, &value).unwrap();
        let first = fs::read(&record).unwrap();
        write_process_record(&record, &value).unwrap();
        assert_eq!(fs::read(&record).unwrap(), first);
        assert!(!root.join("windows-link-process.json").exists());
        let _ = fs::remove_dir_all(root);
    }

    fn unique_test_name(prefix: &str) -> String {
        format!("{prefix}-{}", std::process::id())
    }

    #[test]
    fn hkcu_run_value_round_trip_requires_no_machine_scope() {
        let name = unique_test_name("Herdr MCP UAT");
        let value = r#"\"C:\Windows\System32\cmd.exe\" /c exit"#;
        delete_run_value(&name).unwrap();
        set_run_value(&name, value).unwrap();
        assert_eq!(read_run_value(&name).unwrap().as_deref(), Some(value));
        delete_run_value(&name).unwrap();
        assert_eq!(read_run_value(&name).unwrap(), None);
    }

    #[test]
    fn detached_process_record_stops_only_the_exact_process() {
        let root = env::temp_dir().join(unique_test_name("herdr-mcp-process-test"));
        fs::create_dir_all(&root).unwrap();
        let record_path = root.join("process.json");
        let binary = PathBuf::from("powershell.exe");
        let child = Command::new(&binary)
            .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let record = ManagedProcessRecord {
            schema_version: PROCESS_RECORD_SCHEMA,
            kind: "test".to_owned(),
            pid: child.id(),
            creation_time_100ns: process_creation_time_from_handle(child.as_raw_handle() as HANDLE)
                .unwrap(),
            generation: "rust-test".to_owned(),
        };
        write_process_record(&record_path, &record).unwrap();
        drop(child);
        assert!(managed_process_active(&record_path, "test").unwrap());
        assert!(stop_managed_process(&record_path, "test").unwrap());
        assert!(!record_path.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn windows_argument_quoting_handles_spaces_and_quotes() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg("two words"), "\"two words\"");
        assert_eq!(quote_windows_arg(""), "\"\"");
        assert_eq!(quote_windows_arg("a\\\"b"), "\"a\\\\\\\"b\"");
    }

    struct SpawnRecord {
        binary_bytes: Vec<u8>,
        kind: String,
        args: Vec<String>,
    }

    struct FakeWindowsBoundary {
        legacy_bytes: Vec<u8>,
        new_bytes: Vec<u8>,
        legacy_gen: String,
        new_gen: String,
        next_pid: u32,
        active_records: std::collections::BTreeMap<PathBuf, ManagedProcessRecord>,
        healthy_port: Option<u16>,
        spawns: Vec<SpawnRecord>,
        stops: Vec<(PathBuf, String)>,
        fail_new_host_start: Option<String>,
        fail_activate_for_generation: Option<(String, String)>,
        fail_legacy_candidate_start: Option<String>,
        fail_reconcile_link_after_control_write: Option<String>,
        fail_link_ready: Option<String>,
        fail_stop_host_for_generation: Option<(String, String)>,
        fail_stage_rollback_record: Option<String>,
        fail_commit_rollback_record: Option<String>,
        config_dir: Option<PathBuf>,
        edge_url_env: Option<String>,
        legacy_supports_host: bool,
        run_value: Option<String>,
    }

    impl FakeWindowsBoundary {
        fn new(legacy_gen: &str, new_gen: &str, legacy_bytes: &[u8], new_bytes: &[u8]) -> Self {
            Self {
                legacy_bytes: legacy_bytes.to_vec(),
                new_bytes: new_bytes.to_vec(),
                legacy_gen: legacy_gen.to_owned(),
                new_gen: new_gen.to_owned(),
                next_pid: 20_000,
                active_records: std::collections::BTreeMap::new(),
                healthy_port: None,
                spawns: Vec::new(),
                stops: Vec::new(),
                fail_new_host_start: None,
                fail_activate_for_generation: None,
                fail_legacy_candidate_start: None,
                fail_reconcile_link_after_control_write: None,
                fail_link_ready: None,
                fail_stop_host_for_generation: None,
                fail_stage_rollback_record: None,
                fail_commit_rollback_record: None,
                config_dir: None,
                edge_url_env: None,
                legacy_supports_host: false,
                run_value: None,
            }
        }

        fn seed_active(&mut self, record_path: &Path, record: &ManagedProcessRecord) {
            write_process_record(record_path, record).unwrap();
            self.active_records
                .insert(record_path.to_path_buf(), record.clone());
        }
    }

    impl WindowsLifecycleBoundary for FakeWindowsBoundary {
        fn stop_managed_process(&mut self, path: &Path, kind: &str) -> Result<bool, String> {
            self.stops.push((path.to_path_buf(), kind.to_owned()));
            if kind == HOST_KIND
                && let Some((target_gen, err)) = &self.fail_stop_host_for_generation
                && self
                    .active_records
                    .get(path)
                    .is_some_and(|record| record.generation == *target_gen)
            {
                return Err(err.clone());
            }
            let was_active = self.active_records.remove(path).is_some();
            remove_process_record(path)?;
            if self.healthy_port.is_some() && matches!(kind, HOST_KIND | RUNTIME_KIND) {
                self.healthy_port = None;
            }
            Ok(was_active)
        }

        fn managed_process_active(&mut self, path: &Path, kind: &str) -> Result<bool, String> {
            let Some(disk) = read_process_record(path, kind)? else {
                return Ok(false);
            };
            Ok(self.active_records.get(path) == Some(&disk))
        }

        fn spawn_managed_process(
            &mut self,
            paths: &WindowsPaths,
            kind: &str,
            args: &[&str],
            record_path: &Path,
            log_path: &Path,
        ) -> Result<bool, String> {
            let binary_bytes = fs::read(&paths.current_binary)
                .map_err(|error| format!("cannot read current binary: {error}"))?;
            self.spawns.push(SpawnRecord {
                binary_bytes: binary_bytes.clone(),
                kind: kind.to_owned(),
                args: args.iter().map(|s| (*s).to_owned()).collect(),
            });

            if binary_bytes == self.new_bytes
                && args.first().copied() == Some("host")
                && let Some(err) = self.fail_new_host_start.clone()
            {
                return Err(err);
            }

            if binary_bytes == self.legacy_bytes
                && args.first().copied() == Some("candidate")
                && let Some(err) = self.fail_legacy_candidate_start.clone()
            {
                return Err(err);
            }

            // v1.4.1 has no `host` subcommand: it immediately exits non-zero.
            if !self.legacy_supports_host
                && binary_bytes == self.legacy_bytes
                && args.first().copied() == Some("host")
            {
                if let Some(parent) = log_path.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(log_path, b"error: unrecognized subcommand 'host'\n").unwrap();
                let dead = ManagedProcessRecord {
                    schema_version: PROCESS_RECORD_SCHEMA,
                    kind: kind.to_owned(),
                    pid: self.next_pid,
                    creation_time_100ns: 1_000,
                    generation: self.legacy_gen.clone(),
                };
                self.next_pid += 1;
                write_process_record(record_path, &dead)?;
                return Ok(true);
            }

            self.next_pid += 1;
            let pid = self.next_pid;
            let generation = current_generation(paths).unwrap_or_else(|| self.new_gen.clone());
            let record = ManagedProcessRecord {
                schema_version: PROCESS_RECORD_SCHEMA,
                kind: kind.to_owned(),
                pid,
                creation_time_100ns: 9_000 + u64::from(pid),
                generation,
            };
            write_process_record(record_path, &record)?;
            self.active_records
                .insert(record_path.to_path_buf(), record);

            if (binary_bytes == self.legacy_bytes
                && (args.first().copied() == Some("candidate")
                    || (self.legacy_supports_host && args.first().copied() == Some("host"))))
                || (binary_bytes == self.new_bytes && args.first().copied() == Some("host"))
            {
                self.healthy_port = Some(paths.port);
            }
            Ok(true)
        }

        fn health_once(&mut self, port: u16) -> bool {
            self.healthy_port == Some(port)
        }

        fn link_required(&self, paths: &WindowsPaths) -> Result<bool, String> {
            let instance = paths.instance_id()?;
            let (config, _) =
                Config::read_only_for_instance(&paths.config_dir.join("config.json"), &instance)?;
            let mut env_map = std::collections::HashMap::new();
            if let Some(url) = &self.edge_url_env {
                env_map.insert("HERDR_EDGE_URL".to_owned(), url.clone());
            }
            Ok(host_link_configured_for_config(&config, &env_map))
        }

        fn health_link_status(&mut self, _port: u16) -> Result<LinkHealthObservation, String> {
            if let Some(reason) = &self.fail_link_ready {
                return Ok(LinkHealthObservation {
                    ready: false,
                    state: Some("degraded".to_owned()),
                    transport_state: Some("offline".to_owned()),
                    reason: Some(reason.clone()),
                });
            }
            if let Some(config_dir) = &self.config_dir {
                let link_record_path = config_dir.join("runtime").join("windows-link-process.json");
                let link_active = self.active_records.contains_key(&link_record_path);
                let stop_proof = migration_journal::read_split_link_stop_proof(config_dir);
                let require_stop_proof = !migration_journal::has_no_migration_journal(config_dir)
                    || link_record_path.exists();
                let probe = crate::link::handover::LegacyLinkHandoverProbe::with_probes(
                    require_stop_proof,
                    |_label| Some(false),
                    Some(Box::new(move || Some(link_active))),
                    stop_proof,
                );
                if let crate::link::handover::SplitToSingleHandover::Blocked(evidence) =
                    probe.assess()
                {
                    return Ok(LinkHealthObservation {
                        ready: false,
                        state: Some("degraded".to_owned()),
                        transport_state: Some("offline".to_owned()),
                        reason: Some(format!(
                            "{}:{}",
                            crate::link::handover::HANDOVER_BLOCKED_REASON,
                            evidence.join(",")
                        )),
                    });
                }
            }
            Ok(LinkHealthObservation {
                ready: true,
                state: Some("ready".to_owned()),
                transport_state: Some("online".to_owned()),
                reason: None,
            })
        }

        fn health_budget(&self) -> Duration {
            Duration::from_millis(20)
        }

        fn link_ready_budget(&self) -> Duration {
            Duration::from_millis(20)
        }

        fn poll_interval(&self) -> Duration {
            Duration::from_millis(1)
        }

        fn post_link_spawn_delay(&mut self) {}

        fn activate_generation(
            &mut self,
            paths: &WindowsPaths,
            generation_binary: &Path,
            generation_id: &str,
            expected_sha: &str,
        ) -> Result<(), String> {
            if let Some((target_gen, err)) = &self.fail_activate_for_generation
                && target_gen == generation_id
            {
                return Err(err.clone());
            }
            activate_generation(paths, generation_binary, generation_id, expected_sha)
        }

        fn ensure_startup_shortcut(&mut self, paths: &WindowsPaths) -> Result<(), String> {
            ensure_startup_shortcut(paths)
        }

        fn read_run_value(&self, _name: &str) -> Result<Option<String>, String> {
            Ok(self.run_value.clone())
        }

        fn delete_run_value(&mut self, _name: &str) -> Result<(), String> {
            self.run_value = None;
            Ok(())
        }

        fn restore_run_value(&mut self, _name: &str, value: Option<&str>) -> Result<(), String> {
            self.run_value = value.map(str::to_owned);
            Ok(())
        }

        fn reconcile_link(&mut self, paths: &WindowsPaths) -> Result<(), String> {
            if let Some(err) = self.fail_reconcile_link_after_control_write.clone() {
                fs::write(
                    paths.runtime_control_path(),
                    format!("{{\"desired_active\":\"{}\"}}\n", self.new_gen),
                )
                .unwrap();
                fs::write(
                    paths.runtime_status_path(),
                    format!("{{\"active_generation\":\"{}\"}}\n", self.new_gen),
                )
                .unwrap();
                return Err(err);
            }
            if paths.runtime_control_path().is_file()
                && let Some(gen_id) = current_generation(paths)
                && let Ok(bytes) = fs::read(paths.runtime_control_path())
                && let Ok(mut doc) = serde_json::from_slice::<Value>(&bytes)
                && let Some(obj) = doc.as_object_mut()
            {
                obj.insert("desired_active".to_owned(), json!(gen_id));
                fs::write(
                    paths.runtime_control_path(),
                    serde_json::to_vec(&doc).unwrap(),
                )
                .unwrap();
            }
            Ok(())
        }

        fn ensure_herdr_dependency(
            &mut self,
            _paths: &WindowsPaths,
            _log_path: &Path,
        ) -> Result<(), String> {
            Ok(())
        }

        fn stage_rollback_record(
            &mut self,
            path: &Path,
            record: &WindowsRollbackRecord,
        ) -> Result<StagedRollbackRecord, String> {
            if let Some(err) = &self.fail_stage_rollback_record {
                return Err(err.clone());
            }
            StagedRollbackRecord::stage(path, record)
        }

        fn commit_rollback_record(&mut self, staged: StagedRollbackRecord) -> Result<(), String> {
            if let Some(err) = &self.fail_commit_rollback_record {
                drop(staged);
                return Err(err.clone());
            }
            staged.commit()
        }
    }

    use crate::windows_rollback::read_rollback_record;

    struct MigrationFixture {
        root: PathBuf,
        paths: WindowsPaths,
        legacy_gen: String,
        new_gen: String,
        legacy_bytes: Vec<u8>,
        new_bytes: Vec<u8>,
        legacy_sha: String,
        new_sha: String,
        new_bin: PathBuf,
        shortcut_bytes: Vec<u8>,
        config_bytes: Vec<u8>,
        state_db_bytes: Vec<u8>,
    }

    impl MigrationFixture {
        fn new(name: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = env::temp_dir().join(format!(
                "herdr-win-restore-{name}-{}-{unique}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            let config_dir = root.join("config");
            let runtime_root = config_dir.join("runtime");
            let generations_dir = runtime_root.join("generations");
            let current_dir = runtime_root.join("current");
            let startup_dir = root.join("startup");
            fs::create_dir_all(&generations_dir).unwrap();
            fs::create_dir_all(&current_dir).unwrap();
            fs::create_dir_all(&startup_dir).unwrap();

            let legacy_bytes = b"fake-v1.4.1-exe".to_vec();
            let new_bytes = b"fake-v1.5.0-exe".to_vec();
            let legacy_sha = format!("{:x}", Sha256::digest(&legacy_bytes));
            let new_sha = format!("{:x}", Sha256::digest(&new_bytes));
            let legacy_gen = format!("rust-{}", &legacy_sha[..16]);
            let new_gen = format!("rust-{}", &new_sha[..16]);

            let legacy_bin = generations_dir.join(&legacy_gen).join("herdr-mcp.exe");
            fs::create_dir_all(legacy_bin.parent().unwrap()).unwrap();
            fs::write(&legacy_bin, &legacy_bytes).unwrap();
            fs::create_dir_all(generations_dir.join(&new_gen)).unwrap();
            let new_bin = generations_dir.join(&new_gen).join("herdr-mcp.exe");
            fs::write(&new_bin, &new_bytes).unwrap();

            let current_binary = current_dir.join("herdr-mcp.exe");
            let current_generation = current_dir.join("generation");
            fs::write(&current_binary, &legacy_bytes).unwrap();
            fs::write(&current_generation, format!("{legacy_gen}\n")).unwrap();

            let config_bytes = b"{\"runtime\":{\"port\":18772}}\n".to_vec();
            fs::write(config_dir.join("config.json"), &config_bytes).unwrap();
            let mut store = StateStore::open_in_dir(&config_dir, "state").unwrap();
            store
                .stage_runtime_generation(
                    &legacy_gen,
                    &legacy_bin.to_string_lossy(),
                    &legacy_sha,
                    "service-install",
                    10,
                )
                .unwrap();
            store.activate_runtime_generation(&legacy_gen, 11).unwrap();
            store
                .stage_runtime_generation(
                    &new_gen,
                    &new_bin.to_string_lossy(),
                    &new_sha,
                    "service-install",
                    20,
                )
                .unwrap();
            drop(store);
            let state_db_bytes = fs::read(config_dir.join("state.db")).unwrap();

            let paths = WindowsPaths {
                home: root.join("home"),
                config_dir: config_dir.clone(),
                generations_dir,
                current_dir: current_dir.clone(),
                current_binary,
                current_generation,
                host_process: runtime_root.join("windows-host-process.json"),
                host_log: runtime_root.join("windows-host-startup.log"),
                link_enabled: runtime_root.join("windows-link-enabled"),
                startup_shortcut: startup_dir.join("Herdr MCP Runtime.lnk"),
                port: 18772,
                herdr_socket: PathBuf::from(r"\\.\pipe\herdr-test"),
                run_value_name: "Herdr MCP Runtime".to_owned(),
                link_label: "Herdr MCP Link".to_owned(),
                instance_name: None,
            };

            expected_startup_shortcut(&paths)
                .save(&paths.startup_shortcut)
                .unwrap();
            let shortcut_bytes = fs::read(&paths.startup_shortcut).unwrap();

            Self {
                root,
                paths,
                legacy_gen,
                new_gen,
                legacy_bytes,
                new_bytes,
                legacy_sha,
                new_sha,
                new_bin,
                shortcut_bytes,
                config_bytes,
                state_db_bytes,
            }
        }

        fn seed_legacy_processes(&self, boundary: &mut FakeWindowsBoundary) {
            boundary.seed_active(
                &self.paths.legacy_runtime_process(),
                &ManagedProcessRecord {
                    schema_version: PROCESS_RECORD_SCHEMA,
                    kind: RUNTIME_KIND.to_owned(),
                    pid: 11_000,
                    creation_time_100ns: 4_444,
                    generation: self.legacy_gen.clone(),
                },
            );
            boundary.seed_active(
                &self.paths.legacy_link_process(),
                &ManagedProcessRecord {
                    schema_version: PROCESS_RECORD_SCHEMA,
                    kind: LINK_KIND.to_owned(),
                    pid: 10_972,
                    creation_time_100ns: 3_333,
                    generation: self.legacy_gen.clone(),
                },
            );
        }

        fn install_ctx<'a>(
            &'a self,
            migration: Option<(
                crate::service_manager::ServiceMutationLease,
                WindowsMigrationSnapshot,
                migration_journal::PersistedMigrationJournal,
            )>,
        ) -> InstallContext<'a> {
            let (lease, migration) = match migration {
                Some((lease, snapshot, journal)) => (lease, Some((snapshot, journal))),
                None => (
                    ServiceMutationLease::acquire(&self.paths.config_dir).unwrap(),
                    None,
                ),
            };
            InstallContext {
                lease,
                paths: &self.paths,
                generation_binary: &self.new_bin,
                generation_id: &self.new_gen,
                sha: &self.new_sha,
                previous_generation: Some(&self.legacy_gen),
                previous_generation_sha: Some(&self.legacy_sha),
                previous_startup_shortcut: true,
                previous_legacy_run: false,
                previous_link_enabled: link_enabled(&self.paths).unwrap_or(false),
                migration,
            }
        }
    }

    impl Drop for MigrationFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn legacy_migration_activation_failure_restores_and_restarts_legacy_topology() {
        let fx = MigrationFixture::new("activate-fail");
        set_link_enabled(&fx.paths, true).unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        fx.seed_legacy_processes(&mut boundary);
        boundary.fail_new_host_start = Some("injected host activation failure".to_owned());

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        assert!(migration.is_some());

        let err = install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap_err();

        assert!(
            err.contains("injected host activation failure"),
            "original error masked: {err}"
        );
        assert!(err.contains("restored"), "restore outcome missing: {err}");
        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.legacy_bytes);
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.legacy_gen.as_str())
        );
        assert_eq!(
            fs::read(&fx.paths.startup_shortcut).unwrap(),
            fx.shortcut_bytes
        );

        let port_str = fx.paths.port.to_string();
        assert!(
            boundary.spawns.iter().any(|spawn| {
                spawn.binary_bytes == fx.legacy_bytes
                    && spawn.kind == RUNTIME_KIND
                    && spawn.args == ["candidate", "--port", port_str.as_str()]
            }),
            "restored exe must be spawned as legacy candidate"
        );
        assert!(
            boundary.spawns.iter().any(|spawn| {
                spawn.binary_bytes == fx.legacy_bytes
                    && spawn.kind == LINK_KIND
                    && spawn.args == ["link", "run"]
            }),
            "restored exe must be spawned as legacy link run"
        );
        assert!(
            !boundary.spawns.iter().any(|spawn| {
                spawn.binary_bytes == fx.legacy_bytes
                    && spawn.args.first().map(String::as_str) == Some("host")
            }),
            "must never invoke `host` on restored 1.4.1 exe"
        );
        assert!(
            boundary
                .stops
                .iter()
                .any(|(path, kind)| path == &fx.paths.legacy_runtime_process()
                    && kind == RUNTIME_KIND)
        );

        let runtime_rec = read_process_record(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
            .unwrap()
            .expect("legacy runtime record should exist");
        let link_rec = read_process_record(&fx.paths.legacy_link_process(), LINK_KIND)
            .unwrap()
            .expect("legacy link record should exist");
        assert_ne!(runtime_rec.pid, 11_000);
        assert_ne!(link_rec.pid, 10_972);
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
                .unwrap()
        );
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_link_process(), LINK_KIND)
                .unwrap()
        );
        assert!(!fx.paths.host_process.exists());
        assert_eq!(
            fs::read(fx.paths.config_dir.join("config.json")).unwrap(),
            fx.config_bytes
        );
        assert_eq!(
            fs::read(fx.paths.config_dir.join("state.db")).unwrap(),
            fx.state_db_bytes
        );
        assert_eq!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::RolledBack
        );

        // Retry install must succeed after clean pre-commit rollback.
        boundary.fail_new_host_start = None;
        let retry_migration =
            legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        assert!(retry_migration.is_some());
        install_cutover_with(fx.install_ctx(retry_migration), &mut boundary).unwrap();
        assert_eq!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::AlreadyCommitted
        );
    }

    #[test]
    fn legacy_migration_activation_failure_without_link_only_restarts_candidate() {
        let fx = MigrationFixture::new("no-link");
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.seed_active(
            &fx.paths.legacy_runtime_process(),
            &ManagedProcessRecord {
                schema_version: PROCESS_RECORD_SCHEMA,
                kind: RUNTIME_KIND.to_owned(),
                pid: 11_000,
                creation_time_100ns: 4_444,
                generation: fx.legacy_gen.clone(),
            },
        );
        boundary.fail_new_host_start = Some("injected host activation failure".to_owned());

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        let err = install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap_err();

        assert!(err.contains("injected host activation failure"));
        assert!(err.contains("restored"));
        let port_str = fx.paths.port.to_string();
        assert!(boundary.spawns.iter().any(|spawn| {
            spawn.binary_bytes == fx.legacy_bytes
                && spawn.kind == RUNTIME_KIND
                && spawn.args == ["candidate", "--port", port_str.as_str()]
        }));
        assert!(
            !boundary
                .spawns
                .iter()
                .any(|spawn| spawn.kind == LINK_KIND && spawn.args == ["link", "run"])
        );
        assert!(!link_enabled(&fx.paths).unwrap());
        assert!(!fx.paths.legacy_link_process().exists());
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
                .unwrap()
        );
    }

    #[test]
    fn legacy_migration_activate_generation_failure_restores_legacy_topology() {
        let fx = MigrationFixture::new("activate-gen-fail");
        set_link_enabled(&fx.paths, true).unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        fx.seed_legacy_processes(&mut boundary);
        boundary.fail_activate_for_generation = Some((
            fx.new_gen.clone(),
            "injected activate_generation failure".to_owned(),
        ));

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        let err = install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap_err();

        assert!(err.contains("injected activate_generation failure"));
        assert!(err.contains("restored"));
        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.legacy_bytes);
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.legacy_gen.as_str())
        );
        assert_eq!(
            fs::read(&fx.paths.startup_shortcut).unwrap(),
            fx.shortcut_bytes
        );

        let runtime_rec = read_process_record(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
            .unwrap()
            .unwrap();
        let link_rec = read_process_record(&fx.paths.legacy_link_process(), LINK_KIND)
            .unwrap()
            .unwrap();
        assert_ne!(runtime_rec.pid, 11_000);
        assert_ne!(link_rec.pid, 10_972);
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
                .unwrap()
        );
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_link_process(), LINK_KIND)
                .unwrap()
        );
        assert_eq!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::RolledBack
        );
    }

    #[test]
    fn legacy_migration_reconcile_link_failure_restores_runtime_control_and_legacy_topology() {
        let fx = MigrationFixture::new("reconcile-fail");
        set_link_enabled(&fx.paths, true).unwrap();
        let orig_control = format!("{{\"desired_active\":\"{}\"}}\n", fx.legacy_gen).into_bytes();
        let orig_status = format!("{{\"active_generation\":\"{}\"}}\n", fx.legacy_gen).into_bytes();
        fs::write(fx.paths.runtime_control_path(), &orig_control).unwrap();
        fs::write(fx.paths.runtime_status_path(), &orig_status).unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        fx.seed_legacy_processes(&mut boundary);
        boundary.fail_reconcile_link_after_control_write =
            Some("injected reconcile_link failure".to_owned());

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        let err = install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap_err();

        assert!(err.contains("injected reconcile_link failure"));
        assert!(err.contains("restored"));
        assert!(!fx.paths.host_process.exists());
        assert_eq!(
            fs::read(fx.paths.runtime_control_path()).unwrap(),
            orig_control
        );
        assert_eq!(
            fs::read(fx.paths.runtime_status_path()).unwrap(),
            orig_status
        );
        assert_eq!(
            fs::read(fx.paths.config_dir.join("config.json")).unwrap(),
            fx.config_bytes
        );
        assert_eq!(
            fs::read(fx.paths.config_dir.join("state.db")).unwrap(),
            fx.state_db_bytes
        );
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
                .unwrap()
        );
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_link_process(), LINK_KIND)
                .unwrap()
        );
    }

    #[test]
    fn legacy_migration_restore_failure_surfaces_both_original_and_restore_errors() {
        let fx = MigrationFixture::new("restore-fail");
        set_link_enabled(&fx.paths, true).unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        fx.seed_legacy_processes(&mut boundary);
        boundary.fail_new_host_start = Some("injected host activation failure".to_owned());
        boundary.fail_legacy_candidate_start =
            Some("injected legacy candidate restart failure".to_owned());

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        let err = install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap_err();

        assert!(err.contains("injected host activation failure"));
        assert!(err.contains("injected legacy candidate restart failure"));
        assert!(err.contains("failed to restore previous active generation"));
        assert!(matches!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::Blocked {
                reason: "migration_rollback_interrupted",
                ..
            }
        ));
    }

    #[test]
    fn single_host_upgrade_failure_keeps_single_host_restore_path() {
        let fx = MigrationFixture::new("single-host-restore");
        set_link_enabled(&fx.paths, true).unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        boundary.seed_active(
            &fx.paths.host_process,
            &ManagedProcessRecord {
                schema_version: PROCESS_RECORD_SCHEMA,
                kind: HOST_KIND.to_owned(),
                pid: 12_000,
                creation_time_100ns: 5_555,
                generation: fx.legacy_gen.clone(),
            },
        );
        boundary.fail_new_host_start = Some("injected single-host upgrade failure".to_owned());

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        assert!(migration.is_none());

        let err = install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap_err();

        assert!(err.contains("injected single-host upgrade failure"));
        assert!(err.contains("restored"));
        let port_str = fx.paths.port.to_string();
        assert!(boundary.spawns.iter().any(|spawn| {
            spawn.binary_bytes == fx.legacy_bytes
                && spawn.kind == HOST_KIND
                && spawn.args == ["host", "run", "--port", port_str.as_str()]
        }));
        assert!(
            !boundary
                .spawns
                .iter()
                .any(|spawn| matches!(spawn.kind.as_str(), RUNTIME_KIND | LINK_KIND))
        );
        assert!(!fx.paths.legacy_runtime_process().exists());
        assert!(!fx.paths.legacy_link_process().exists());
        let host_rec = read_process_record(&fx.paths.host_process, HOST_KIND)
            .unwrap()
            .expect("host process record should be restored");
        assert_ne!(host_rec.pid, 12_000);
        assert!(
            boundary
                .managed_process_active(&fx.paths.host_process, HOST_KIND)
                .unwrap()
        );
    }

    #[test]
    fn legacy_migration_success_records_split_link_stop_proof_and_admits_host_link() {
        let fx = MigrationFixture::new("proof-success");
        set_link_enabled(&fx.paths, true).unwrap();
        fs::write(
            fx.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.config_dir = Some(fx.paths.config_dir.clone());
        fx.seed_legacy_processes(&mut boundary);

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        assert!(migration.is_some());
        install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap();

        assert_eq!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::AlreadyCommitted
        );
        let proof = migration_journal::read_split_link_stop_proof(&fx.paths.config_dir)
            .expect("split_link_stop_proof must be recorded in committed journal");
        assert_eq!(proof.captured_pid, Some(10_972));
        assert!(proof.pid_exited);
        assert!(!fx.paths.legacy_link_process().exists());
        assert!(!fx.paths.legacy_runtime_process().exists());
        assert!(
            boundary
                .managed_process_active(&fx.paths.host_process, HOST_KIND)
                .unwrap()
        );

        let probe = crate::link::handover::LegacyLinkHandoverProbe::with_probes(
            true,
            |_label| Some(false),
            Some(Box::new(|| Some(false))),
            Some(proof),
        );
        assert_eq!(
            probe.assess(),
            crate::link::handover::SplitToSingleHandover::Clear
        );
    }

    #[test]
    fn legacy_migration_post_cutover_link_failure_rolls_back_to_legacy_topology() {
        let fx = MigrationFixture::new("link-verify-fail");
        set_link_enabled(&fx.paths, true).unwrap();
        fs::write(
            fx.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.config_dir = Some(fx.paths.config_dir.clone());
        boundary.fail_link_ready =
            Some("stale_external_link_owner:split_link_stop_proof_missing".to_owned());
        fx.seed_legacy_processes(&mut boundary);

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        let err = install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap_err();

        assert!(err.contains("Windows single-host Link did not become ready"));
        assert!(err.contains("restored"));
        assert_eq!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::RolledBack
        );
        assert!(migration_journal::read_split_link_stop_proof(&fx.paths.config_dir).is_none());
        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.legacy_bytes);
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.legacy_gen.as_str())
        );
        assert!(!fx.paths.host_process.exists());
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
                .unwrap()
        );
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_link_process(), LINK_KIND)
                .unwrap()
        );
    }

    #[test]
    fn committed_migration_restore_split_and_manual_rollback_allow_reinstall_without_manual_cleanup()
     {
        let fx = MigrationFixture::new("restore-split");
        set_link_enabled(&fx.paths, true).unwrap();
        fs::write(
            fx.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.config_dir = Some(fx.paths.config_dir.clone());
        fx.seed_legacy_processes(&mut boundary);

        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap();
        assert_eq!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::AlreadyCommitted
        );

        // Sleep briefly so reverse commit timestamp strictly follows forward commit.
        thread::sleep(Duration::from_millis(2));
        let restore_result = restore_split_with(&fx.paths, &mut boundary).unwrap();
        assert_eq!(restore_result["ok"], true);
        assert_eq!(restore_result["service_layout"], "split_candidate_v1");
        assert_eq!(restore_result["restored_generation"], fx.legacy_gen);
        assert!(!fx.paths.host_process.exists());
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_runtime_process(), RUNTIME_KIND)
                .unwrap()
        );
        assert!(
            boundary
                .managed_process_active(&fx.paths.legacy_link_process(), LINK_KIND)
                .unwrap()
        );
        assert!(migration_journal::read_split_link_stop_proof(&fx.paths.config_dir).is_none());

        // Reinstall 1.5 without touching migration/ directory.
        thread::sleep(Duration::from_millis(2));
        let retry = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        assert!(retry.is_some());
        install_cutover_with(fx.install_ctx(retry), &mut boundary).unwrap();
        assert!(migration_journal::read_split_link_stop_proof(&fx.paths.config_dir).is_some());

        // Simulate manual T3 §4.6 rollback (leaving committed forward journal on disk)
        // followed by 1.5 reinstall without manual journal cleanup.
        boundary
            .stop_managed_process(&fx.paths.host_process, HOST_KIND)
            .unwrap();
        restore_generation(&fx.paths, Some(&fx.legacy_gen), Some(&fx.legacy_sha)).unwrap();
        fx.seed_legacy_processes(&mut boundary);
        let manual_retry = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        assert!(manual_retry.is_some());
        install_cutover_with(fx.install_ctx(manual_retry), &mut boundary).unwrap();
        assert!(
            boundary
                .managed_process_active(&fx.paths.host_process, HOST_KIND)
                .unwrap()
        );
    }

    #[test]
    fn windows_fresh_install_without_journal_admits_link_and_blocks_live_legacy_link() {
        let fx = MigrationFixture::new("fresh-no-journal");
        // Clear legacy generation & processes to simulate a clean fresh Windows install.
        let _ = fs::remove_file(&fx.paths.current_binary);
        let _ = fs::remove_file(&fx.paths.current_generation);
        fs::write(
            fx.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.config_dir = Some(fx.paths.config_dir.clone());
        assert!(migration_journal::has_no_migration_journal(
            &fx.paths.config_dir
        ));
        assert!(
            legacy_migration(&fx.paths, &fx.new_gen, None)
                .unwrap()
                .is_none()
        );

        let fresh_ctx = InstallContext {
            lease: ServiceMutationLease::acquire(&fx.paths.config_dir).unwrap(),
            paths: &fx.paths,
            generation_binary: &fx.new_bin,
            generation_id: &fx.new_gen,
            sha: &fx.new_sha,
            previous_generation: None,
            previous_generation_sha: None,
            previous_startup_shortcut: false,
            previous_legacy_run: false,
            previous_link_enabled: false,
            migration: None,
        };
        install_cutover_with(fresh_ctx, &mut boundary).unwrap();
        assert!(
            boundary
                .managed_process_active(&fx.paths.host_process, HOST_KIND)
                .unwrap()
        );

        let clean_probe = crate::link::handover::LegacyLinkHandoverProbe::with_probes(
            false,
            |_label| Some(false),
            Some(Box::new(|| Some(false))),
            None,
        );
        assert_eq!(
            clean_probe.assess(),
            crate::link::handover::SplitToSingleHandover::Clear
        );

        // If a real legacy split Link process is running, handover still blocks dual ownership.
        let live_legacy_probe = crate::link::handover::LegacyLinkHandoverProbe::with_probes(
            false,
            |_label| Some(false),
            Some(Box::new(|| Some(true))),
            None,
        );
        assert_eq!(
            live_legacy_probe.assess(),
            crate::link::handover::SplitToSingleHandover::Blocked(vec![
                "windows_legacy_link:process_active".to_owned()
            ])
        );
    }

    #[test]
    fn single_host_upgrade_and_public_rollback_restores_generation_shortcut_run_link_and_records() {
        let fx = MigrationFixture::new("public-rollback");
        set_link_enabled(&fx.paths, true).unwrap();
        let orig_control = format!("{{\"desired_active\":\"{}\"}}\n", fx.legacy_gen).into_bytes();
        let orig_status = format!("{{\"active_generation\":\"{}\"}}\n", fx.legacy_gen).into_bytes();
        fs::write(fx.paths.runtime_control_path(), &orig_control).unwrap();
        fs::write(fx.paths.runtime_status_path(), &orig_status).unwrap();

        let legacy_run = autostart_command(&fx.paths).unwrap();
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        boundary.run_value = Some(legacy_run.clone());
        boundary.seed_active(
            &fx.paths.host_process,
            &ManagedProcessRecord {
                schema_version: PROCESS_RECORD_SCHEMA,
                kind: HOST_KIND.to_owned(),
                pid: 12_000,
                creation_time_100ns: 5_555,
                generation: fx.legacy_gen.clone(),
            },
        );

        let mut ctx = fx.install_ctx(None);
        ctx.previous_legacy_run = true;
        install_cutover_with(ctx, &mut boundary).unwrap();

        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.new_gen.as_str())
        );
        assert_eq!(boundary.run_value, None);
        assert!(fx.paths.rollback_record().is_file());
        assert!(is_generation_rollback_available(&fx.paths));

        // Simulate upgrade-time mutations to Link switch, runtime-control/status, and shortcut.
        set_link_enabled(&fx.paths, false).unwrap();
        fs::remove_file(&fx.paths.startup_shortcut).unwrap();
        fs::write(
            fx.paths.runtime_control_path(),
            format!("{{\"desired_active\":\"{}\"}}\n", fx.new_gen),
        )
        .unwrap();
        fs::write(
            fx.paths.runtime_status_path(),
            format!("{{\"active_generation\":\"{}\"}}\n", fx.new_gen),
        )
        .unwrap();

        let result = rollback_with(&fx.paths, &mut boundary).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["action"], "service_rollback");
        assert_eq!(result["service_layout"], "single_host_v1");
        assert_eq!(result["generation"], fx.legacy_gen);
        assert_eq!(result["restored_generation"], fx.legacy_gen);
        assert_eq!(result["previous_generation"], fx.new_gen);

        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.legacy_bytes);
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.legacy_gen.as_str())
        );
        assert!(startup_shortcut_owned(&fx.paths).unwrap());
        assert_eq!(boundary.run_value.as_deref(), Some(legacy_run.as_str()));
        assert!(link_enabled(&fx.paths).unwrap());
        let control: Value =
            serde_json::from_slice(&fs::read(fx.paths.runtime_control_path()).unwrap()).unwrap();
        assert_eq!(control["desired_active"], fx.legacy_gen);
        assert!(fx.paths.runtime_status_path().is_file());
        assert!(
            boundary
                .managed_process_active(&fx.paths.host_process, HOST_KIND)
                .unwrap()
        );
        let host_rec = read_process_record(&fx.paths.host_process, HOST_KIND)
            .unwrap()
            .unwrap();
        assert_eq!(host_rec.generation, fx.legacy_gen);

        let swapped = read_rollback_record(&fx.paths.rollback_record())
            .unwrap()
            .expect("rollback record must swap to previous active generation");
        assert_eq!(swapped.previous_generation, fx.new_gen);
        assert!(!swapped.previous_legacy_run);
    }

    #[test]
    fn public_rollback_refuses_cleanly_when_no_previous_generation_exists() {
        let fx = MigrationFixture::new("rollback-none");
        let _ = fs::remove_file(&fx.paths.current_binary);
        let _ = fs::remove_file(&fx.paths.current_generation);

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        let fresh_ctx = InstallContext {
            lease: ServiceMutationLease::acquire(&fx.paths.config_dir).unwrap(),
            paths: &fx.paths,
            generation_binary: &fx.new_bin,
            generation_id: &fx.new_gen,
            sha: &fx.new_sha,
            previous_generation: None,
            previous_generation_sha: None,
            previous_startup_shortcut: false,
            previous_legacy_run: false,
            previous_link_enabled: false,
            migration: None,
        };
        install_cutover_with(fresh_ctx, &mut boundary).unwrap();

        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("no recorded previous generation"), "{err}");
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.new_gen.as_str())
        );
    }

    #[test]
    fn public_rollback_refuses_when_mutation_lease_is_held() {
        let fx = MigrationFixture::new("rollback-lease");
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();

        let _held = ServiceMutationLease::acquire(&fx.paths.config_dir).unwrap();
        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(
            err.contains("another service mutation is in progress"),
            "{err}"
        );
    }

    #[test]
    fn public_rollback_failure_transactionally_restores_active_generation() {
        let fx = MigrationFixture::new("rollback-fail-restore");
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();

        // Make host startup fail when rolling back to legacy_gen (which no longer supports host).
        boundary.legacy_supports_host = false;
        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("restored"), "{err}");
        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.new_bytes);
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.new_gen.as_str())
        );
        assert!(
            boundary
                .managed_process_active(&fx.paths.host_process, HOST_KIND)
                .unwrap()
        );
    }

    #[test]
    fn public_rollback_after_split_migration_directs_to_restore_split() {
        let fx = MigrationFixture::new("rollback-split-hint");
        set_link_enabled(&fx.paths, true).unwrap();
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        fx.seed_legacy_processes(&mut boundary);
        let migration = legacy_migration(&fx.paths, &fx.new_gen, Some(&fx.legacy_gen)).unwrap();
        install_cutover_with(fx.install_ctx(migration), &mut boundary).unwrap();

        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("--restore-split"), "{err}");
    }

    #[test]
    fn reinstalling_same_generation_preserves_rollback_record() {
        let fx = MigrationFixture::new("rollback-reinstall-same");
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();
        assert_eq!(
            read_rollback_record(&fx.paths.rollback_record())
                .unwrap()
                .unwrap()
                .previous_generation,
            fx.legacy_gen
        );

        let same_ctx = InstallContext {
            lease: ServiceMutationLease::acquire(&fx.paths.config_dir).unwrap(),
            paths: &fx.paths,
            generation_binary: &fx.new_bin,
            generation_id: &fx.new_gen,
            sha: &fx.new_sha,
            previous_generation: Some(&fx.new_gen),
            previous_generation_sha: Some(&fx.new_sha),
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: false,
            migration: None,
        };
        install_cutover_with(same_ctx, &mut boundary).unwrap();
        assert_eq!(
            read_rollback_record(&fx.paths.rollback_record())
                .unwrap()
                .unwrap()
                .previous_generation,
            fx.legacy_gen
        );
    }

    #[test]
    fn public_rollback_rejects_tampered_record_with_no_side_effects() {
        let fx = MigrationFixture::new("rollback-tampered");
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();
        boundary.stops.clear();
        boundary.spawns.clear();

        fs::write(
            fx.paths.rollback_record(),
            format!(
                r#"{{"schema_version":2,"previous_generation":"{}","previous_startup_shortcut":true,"previous_legacy_run":false,"previous_link_enabled":false,"previous_run_value":"calc.exe"}}"#,
                fx.legacy_gen
            ),
        )
        .unwrap();
        assert!(!is_generation_rollback_available(&fx.paths));

        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("invalid Windows rollback record"), "{err}");
        assert!(boundary.stops.is_empty());
        assert!(boundary.spawns.is_empty());
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.new_gen.as_str())
        );
        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.new_bytes);
    }

    #[test]
    fn public_rollback_rejects_target_binary_hash_mismatch_before_stop() {
        let fx = MigrationFixture::new("rollback-hash-mismatch");
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();
        boundary.stops.clear();
        boundary.spawns.clear();

        fs::write(
            fx.paths
                .generations_dir
                .join(&fx.legacy_gen)
                .join("herdr-mcp.exe"),
            b"tampered-target-exe",
        )
        .unwrap();
        assert!(!is_generation_rollback_available(&fx.paths));

        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("failed SHA-256 verification"), "{err}");
        assert!(boundary.stops.is_empty());
        assert!(boundary.spawns.is_empty());
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.new_gen.as_str())
        );
    }

    #[test]
    fn public_rollback_record_commit_failure_switches_back_and_preserves_old_record() {
        let fx = MigrationFixture::new("rollback-commit-fail");
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();

        boundary.fail_stage_rollback_record = Some("injected record stage failure".to_owned());
        let stage_err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(
            stage_err.contains("injected record stage failure"),
            "{stage_err}"
        );
        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.new_bytes);
        boundary.fail_stage_rollback_record = None;

        boundary.fail_commit_rollback_record = Some("injected record commit failure".to_owned());
        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("injected record commit failure"), "{err}");
        assert!(err.contains("was restored"), "{err}");
        assert_eq!(fs::read(&fx.paths.current_binary).unwrap(), fx.new_bytes);
        assert_eq!(
            current_generation(&fx.paths).as_deref(),
            Some(fx.new_gen.as_str())
        );
        assert_eq!(
            read_rollback_record(&fx.paths.rollback_record())
                .unwrap()
                .unwrap()
                .previous_generation,
            fx.legacy_gen
        );
        let store = StateStore::open_in_dir(&fx.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            fx.new_gen
        );
    }

    #[test]
    fn public_rollback_recovery_failure_surfaces_honest_failure() {
        let fx = MigrationFixture::new("rollback-recovery-fail");
        set_link_enabled(&fx.paths, true).unwrap();
        fs::write(
            fx.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();

        // Force rollback to fail during commit AND recovery to fail stopping the target host.
        boundary.fail_commit_rollback_record = Some("injected commit failure".to_owned());
        boundary.fail_stop_host_for_generation = Some((
            fx.legacy_gen.clone(),
            "injected recovery stop failure".to_owned(),
        ));
        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("injected commit failure"), "{err}");
        assert!(err.contains("injected recovery stop failure"), "{err}");
        assert!(
            err.contains("failed to restore previous active generation"),
            "{err}"
        );
        assert!(!err.contains("was restored"), "{err}");

        // Also test recovery failure when Link verification fails during recovery.
        let fx_link = MigrationFixture::new("rollback-recovery-link-fail");
        set_link_enabled(&fx_link.paths, true).unwrap();
        fs::write(
            fx_link.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();
        let mut link_boundary = FakeWindowsBoundary::new(
            &fx_link.legacy_gen,
            &fx_link.new_gen,
            &fx_link.legacy_bytes,
            &fx_link.new_bytes,
        );
        link_boundary.legacy_supports_host = true;
        install_cutover_with(fx_link.install_ctx(None), &mut link_boundary).unwrap();

        link_boundary.fail_link_ready = Some("injected link ready failure".to_owned());
        let err = rollback_with(&fx_link.paths, &mut link_boundary).unwrap_err();
        assert!(
            err.contains("failed to restore previous active generation"),
            "{err}"
        );
        assert!(err.contains("Link did not become ready"), "{err}");
        assert!(!err.contains("was restored"), "{err}");
    }

    #[test]
    fn public_rollback_rejects_failed_staged_candidate_and_real_legacy_adoption_requires_active_exe()
     {
        let fx = MigrationFixture::new("real-adopt-staged");
        fs::remove_file(fx.paths.config_dir.join("state.db")).unwrap();

        let lease = ServiceMutationLease::acquire(&fx.paths.config_dir).unwrap();
        // Missing runtime/current binary must refuse pre-ledger adoption without registering legacy_gen.
        fs::remove_file(&fx.paths.current_binary).unwrap();
        let err = prepare_install_with_lease(
            &fx.paths,
            &lease,
            &fx.new_gen,
            &fx.new_bin,
            &fx.new_sha,
            Some(&fx.legacy_gen),
        )
        .unwrap_err();
        assert!(err.contains("missing or unreadable"), "{err}");
        assert!(
            crate::state_store::read_runtime_generation_readonly(
                &fx.paths.config_dir,
                &fx.legacy_gen
            )
            .unwrap()
            .is_none()
        );

        // Restoring active exe allows real pre-ledger adoption and install.
        fs::write(&fx.paths.current_binary, &fx.legacy_bytes).unwrap();
        let (migration, prev_sha) = prepare_install_with_lease(
            &fx.paths,
            &lease,
            &fx.new_gen,
            &fx.new_bin,
            &fx.new_sha,
            Some(&fx.legacy_gen),
        )
        .unwrap();
        assert!(migration.is_none());
        assert_eq!(prev_sha.as_deref(), Some(fx.legacy_sha.as_str()));

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        boundary.seed_active(
            &fx.paths.host_process,
            &ManagedProcessRecord {
                schema_version: PROCESS_RECORD_SCHEMA,
                kind: HOST_KIND.to_owned(),
                pid: 12_000,
                creation_time_100ns: 5_555,
                generation: fx.legacy_gen.clone(),
            },
        );
        let ctx = InstallContext {
            lease,
            paths: &fx.paths,
            generation_binary: &fx.new_bin,
            generation_id: &fx.new_gen,
            sha: &fx.new_sha,
            previous_generation: Some(&fx.legacy_gen),
            previous_generation_sha: prev_sha.as_deref(),
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: false,
            migration: None,
        };
        install_cutover_with(ctx, &mut boundary).unwrap();

        // Stage a failed 3rd generation without activating it, tamper rollback record to target it.
        let bad_bytes = b"failed-candidate-exe".to_vec();
        let bad_sha = format!("{:x}", Sha256::digest(&bad_bytes));
        let bad_gen = format!("rust-{}", &bad_sha[..16]);
        let bad_bin = fx
            .paths
            .generations_dir
            .join(&bad_gen)
            .join("herdr-mcp.exe");
        fs::create_dir_all(bad_bin.parent().unwrap()).unwrap();
        fs::write(&bad_bin, &bad_bytes).unwrap();
        let store = StateStore::open_in_dir(&fx.paths.config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &bad_gen,
                &bad_bin.to_string_lossy(),
                &bad_sha,
                "service-install",
                999,
            )
            .unwrap();
        drop(store);

        let saved_record = fs::read(fx.paths.rollback_record()).unwrap();
        let tampered_record = WindowsRollbackRecord {
            schema_version: WINDOWS_ROLLBACK_SCHEMA,
            previous_generation: bad_gen,
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: false,
        };
        crate::windows_rollback::write_rollback_record(
            &fx.paths.rollback_record(),
            &tampered_record,
        )
        .unwrap();
        boundary.stops.clear();
        boundary.spawns.clear();
        assert!(!is_generation_rollback_available(&fx.paths));
        let err = rollback_with(&fx.paths, &mut boundary).unwrap_err();
        assert!(err.contains("never been activated"), "{err}");
        assert!(boundary.stops.is_empty());
        assert!(boundary.spawns.is_empty());

        // Restoring original rollback record allows rolling back to adopted legacy_gen.
        fs::write(fx.paths.rollback_record(), saved_record).unwrap();
        let result = rollback_with(&fx.paths, &mut boundary).unwrap();
        assert_eq!(result["restored_generation"], fx.legacy_gen);
    }

    #[test]
    fn recovery_and_rollback_reconcile_and_verify_link_when_edge_configured_despite_previous_link_disabled()
     {
        let fx = MigrationFixture::new("link-recovery-edge-cfg");
        fs::write(
            fx.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();
        set_link_enabled(&fx.paths, false).unwrap();
        fs::write(
            fx.paths.runtime_control_path(),
            format!("{{\"desired_active\":\"{}\"}}\n", fx.legacy_gen),
        )
        .unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.legacy_supports_host = true;
        install_cutover_with(fx.install_ctx(None), &mut boundary).unwrap();

        // Simulate stale control file before rollback even though previous_link_enabled was false.
        fs::write(
            fx.paths.runtime_control_path(),
            format!("{{\"desired_active\":\"{}\"}}\n", fx.new_gen),
        )
        .unwrap();
        let result = rollback_with(&fx.paths, &mut boundary).unwrap();
        assert_eq!(result["restored_generation"], fx.legacy_gen);
        let control: Value =
            serde_json::from_slice(&fs::read(fx.paths.runtime_control_path()).unwrap()).unwrap();
        assert_eq!(control["desired_active"], fx.legacy_gen);

        // If Link fails during recovery even with previous_link_enabled=false, recovery must fail honestly.
        let fx_degraded = MigrationFixture::new("link-recovery-edge-degraded");
        fs::write(
            fx_degraded.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();
        set_link_enabled(&fx_degraded.paths, false).unwrap();
        let mut degraded_boundary = FakeWindowsBoundary::new(
            &fx_degraded.legacy_gen,
            &fx_degraded.new_gen,
            &fx_degraded.legacy_bytes,
            &fx_degraded.new_bytes,
        );
        degraded_boundary.legacy_supports_host = true;
        install_cutover_with(fx_degraded.install_ctx(None), &mut degraded_boundary).unwrap();

        degraded_boundary.fail_link_ready =
            Some("degraded link with previous_link_enabled=false".to_owned());
        let err = rollback_with(&fx_degraded.paths, &mut degraded_boundary).unwrap_err();
        assert!(
            err.contains("failed to restore previous active generation"),
            "{err}"
        );
        assert!(err.contains("Link did not become ready"), "{err}");
    }

    #[test]
    fn legacy_migration_preflight_verification_failure_leaves_no_journal_and_allows_retry() {
        let fx = MigrationFixture::new("preflight-no-journal");
        fs::remove_file(fx.paths.config_dir.join("state.db")).unwrap();

        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        fx.seed_legacy_processes(&mut boundary);

        // Corrupt runtime/current exe before preflight: verification must fail BEFORE opening journal.
        fs::write(&fx.paths.current_binary, b"corrupted-active-exe").unwrap();
        let lease = ServiceMutationLease::acquire(&fx.paths.config_dir).unwrap();
        let err = prepare_install_with_lease(
            &fx.paths,
            &lease,
            &fx.new_gen,
            &fx.new_bin,
            &fx.new_sha,
            Some(&fx.legacy_gen),
        )
        .unwrap_err();
        assert!(err.contains("does not match previous generation"), "{err}");
        assert!(migration_journal::has_no_migration_journal(
            &fx.paths.config_dir
        ));
        assert!(!fx.paths.config_dir.join("state.db").exists());

        // Fixing runtime/current exe allows immediate retry without manual journal cleanup.
        fs::write(&fx.paths.current_binary, &fx.legacy_bytes).unwrap();
        let (migration, prev_sha) = prepare_install_with_lease(
            &fx.paths,
            &lease,
            &fx.new_gen,
            &fx.new_bin,
            &fx.new_sha,
            Some(&fx.legacy_gen),
        )
        .unwrap();
        assert!(migration.is_some());
        let ctx = InstallContext {
            lease,
            paths: &fx.paths,
            generation_binary: &fx.new_bin,
            generation_id: &fx.new_gen,
            sha: &fx.new_sha,
            previous_generation: Some(&fx.legacy_gen),
            previous_generation_sha: prev_sha.as_deref(),
            previous_startup_shortcut: true,
            previous_legacy_run: false,
            previous_link_enabled: false,
            migration,
        };
        install_cutover_with(ctx, &mut boundary).unwrap();
        assert_eq!(
            migration_journal::inspect_resume_state(&fx.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::AlreadyCommitted
        );
    }

    #[test]
    fn split_migration_syncs_ledger_before_commit_and_restore_split_syncs_active_generation() {
        // 1. Pre-commit ledger write failure aborts migration instead of failing post-commit.
        let fx_abort = MigrationFixture::new("split-precommit-ledger-fail");
        fs::remove_file(fx_abort.paths.config_dir.join("state.db")).unwrap();
        let mut abort_boundary = FakeWindowsBoundary::new(
            &fx_abort.legacy_gen,
            &fx_abort.new_gen,
            &fx_abort.legacy_bytes,
            &fx_abort.new_bytes,
        );
        fx_abort.seed_legacy_processes(&mut abort_boundary);
        let lease = ServiceMutationLease::acquire(&fx_abort.paths.config_dir).unwrap();
        let (migration, prev_sha) = prepare_install_with_lease(
            &fx_abort.paths,
            &lease,
            &fx_abort.new_gen,
            &fx_abort.new_bin,
            &fx_abort.new_sha,
            Some(&fx_abort.legacy_gen),
        )
        .unwrap();
        // Inject a conflicting ledger entry for new_gen after preflight so ledger sync fails pre-commit.
        let store = StateStore::open_in_dir(&fx_abort.paths.config_dir, "state").unwrap();
        store
            .stage_runtime_generation(
                &fx_abort.new_gen,
                &fx_abort.new_bin.to_string_lossy(),
                "0000000000000000000000000000000000000000000000000000000000000000",
                "tampered",
                50,
            )
            .unwrap();
        drop(store);
        let err = install_cutover_with(
            InstallContext {
                lease,
                paths: &fx_abort.paths,
                generation_binary: &fx_abort.new_bin,
                generation_id: &fx_abort.new_gen,
                sha: &fx_abort.new_sha,
                previous_generation: Some(&fx_abort.legacy_gen),
                previous_generation_sha: prev_sha.as_deref(),
                previous_startup_shortcut: true,
                previous_legacy_run: false,
                previous_link_enabled: false,
                migration,
            },
            &mut abort_boundary,
        )
        .unwrap_err();
        assert!(err.contains("ledger SHA-256 mismatch"), "{err}");
        assert!(err.contains("restored"), "{err}");
        assert_eq!(
            migration_journal::inspect_resume_state(&fx_abort.paths.config_dir).outcome,
            migration_journal::ResumeOutcome::RolledBack
        );

        // 2. Clean pre-ledger split cutover adopts legacy_gen, activates new_gen, and restore_split syncs back.
        let fx = MigrationFixture::new("split-ledger-roundtrip");
        fs::remove_file(fx.paths.config_dir.join("state.db")).unwrap();
        set_link_enabled(&fx.paths, true).unwrap();
        fs::write(
            fx.paths.config_dir.join("config.json"),
            b"{\"runtime\":{\"port\":18772},\"edge\":{\"device_id\":\"dev_01ARZ3NDEKTSV4RRFFQ69G5FAV\",\"public_origin\":\"https://edge.example\"}}\n",
        )
        .unwrap();
        let mut boundary =
            FakeWindowsBoundary::new(&fx.legacy_gen, &fx.new_gen, &fx.legacy_bytes, &fx.new_bytes);
        boundary.config_dir = Some(fx.paths.config_dir.clone());
        fx.seed_legacy_processes(&mut boundary);
        let lease = ServiceMutationLease::acquire(&fx.paths.config_dir).unwrap();
        let (migration, prev_sha) = prepare_install_with_lease(
            &fx.paths,
            &lease,
            &fx.new_gen,
            &fx.new_bin,
            &fx.new_sha,
            Some(&fx.legacy_gen),
        )
        .unwrap();
        install_cutover_with(
            InstallContext {
                lease,
                paths: &fx.paths,
                generation_binary: &fx.new_bin,
                generation_id: &fx.new_gen,
                sha: &fx.new_sha,
                previous_generation: Some(&fx.legacy_gen),
                previous_generation_sha: prev_sha.as_deref(),
                previous_startup_shortcut: true,
                previous_legacy_run: false,
                previous_link_enabled: true,
                migration,
            },
            &mut boundary,
        )
        .unwrap();

        let store = StateStore::open_in_dir(&fx.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            fx.new_gen
        );
        let prev_rec = store.runtime_generation(&fx.legacy_gen).unwrap().unwrap();
        assert_eq!(prev_rec.state, "previous");
        assert!(is_activated_generation_record(&prev_rec));
        drop(store);

        thread::sleep(Duration::from_millis(2));
        restore_split_with(&fx.paths, &mut boundary).unwrap();
        let store = StateStore::open_in_dir(&fx.paths.config_dir, "state").unwrap();
        assert_eq!(
            store
                .active_runtime_generation()
                .unwrap()
                .unwrap()
                .generation_id,
            fx.legacy_gen
        );
        assert_eq!(
            store
                .runtime_generation(&fx.new_gen)
                .unwrap()
                .unwrap()
                .state,
            "previous"
        );
    }
}
