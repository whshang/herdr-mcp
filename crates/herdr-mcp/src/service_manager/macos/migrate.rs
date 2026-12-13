//! Production split→single migration executor, explicit post-commit reverse
//! migration, dry-run inventory, and pre-commit abort handler for macOS.
//!
//! Safety boundaries:
//! - Never auto-restores the four-process layout once `cutover_committed=true`.
//! - Always stops old Link (`link-prod` / legacy `link`) and persists exit proof
//!   before the single host is allowed to start and connect.
//! - Retains the TCC broker unchanged (`broker_retirement_state = retained_compatibility`).
//! - Never logs, prints, or serializes secrets (`HERDR_MCP_TOKEN`, `HERDR_LINK_TOKEN`).

use super::*;
use crate::config::Config;
use crate::link::handover::SplitLinkStopProof;
use crate::link::ownership::launchd_label_loaded_state;
use crate::local_signing_identity::app_bundle::{bundle_manifest_sha256, verify_app_bundle};
use crate::migration_journal::{
    self, AppBundleJournalState, AppBundleRenameStage, MigrationJournalSummary, ResumeOutcome,
    executor,
    preflight::{self, PreflightInventory},
};
use crate::single_host::{HostOwnerMode, MigrationStepKind, RollbackMarkers, SingleHostLiveProbes};
use crate::tcc_auth::{self, TCC_REAUTH_NEXT_STEP, TccUpdateGateDecision};

const BROKER_RETENTION_STATE: &str = "retained_compatibility";
const MIGRATION_EVIDENCE_PREFIX: &str = "evidence-";
const TCC_REVERSE_WARNING: &str = "reverse migration may cross a TCC identity boundary; protected access may require re-authorization after the split topology is restored";
const RUNTIME_CONTROL_FILES: [&str; 4] = [
    "runtime-control.json",
    "runtime-status.json",
    "runtime-control-prod.json",
    "runtime-status-prod.json",
];
/// Status documents are outputs of a running `link run` owner: its runtime
/// control loop rewrites them (fresh `updated_at_ms`) on its first tick after
/// every start. They can only be compared byte-for-byte while no owner runs.
const RUNTIME_STATUS_FILES: [&str; 2] = ["runtime-status.json", "runtime-status-prod.json"];
const HOST_CARRYOVER_ENV_KEYS: [&str; 10] = [
    "HERDR_MCP_RUNTIME_BACKEND",
    "NO_PROXY",
    "no_proxy",
    "HERDR_EDGE_URL",
    "HERDR_WORKSTATION_ID",
    "HERDR_LINK_TOKEN",
    "HERDR_LINK_KEYCHAIN_SERVICE",
    "HERDR_PUBLIC_ORIGIN",
    "HERDR_LINK_UPSTREAM_ORIGIN",
    "HERDR_DEVICE_NAME",
];

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FailureCheckpoint {
    BeforeCutover,
    AfterOldLinkStop,
    AfterOldServerStop,
    AfterOldSupervisorStop,
    AfterPlistAndCurrentSwitch,
    AfterHostBootstrapBeforeHealth,
    BeforeJournalCommit,
    AfterCommitCleanup,
    ReverseAfterSplitLinkStart,
}

impl FailureCheckpoint {
    fn label(self) -> &'static str {
        match self {
            Self::BeforeCutover => "before_cutover",
            Self::AfterOldLinkStop => "after_old_link_stop",
            Self::AfterOldServerStop => "after_old_server_stop",
            Self::AfterOldSupervisorStop => "after_old_supervisor_stop",
            Self::AfterPlistAndCurrentSwitch => "after_plist_and_current_switch",
            Self::AfterHostBootstrapBeforeHealth => "after_host_bootstrap_before_health",
            Self::BeforeJournalCommit => "before_journal_commit",
            Self::AfterCommitCleanup => "after_commit_cleanup",
            Self::ReverseAfterSplitLinkStart => "reverse_after_split_link_start",
        }
    }
}

fn check_injected_failure(
    inject: Option<FailureCheckpoint>,
    at: FailureCheckpoint,
) -> Result<(), String> {
    if inject == Some(at) {
        return Err(format!("injected failure at {}", at.label()));
    }
    Ok(())
}

struct LaunchdProbeSnapshot {
    link_prod_label: String,
    legacy_link_label: String,
    supervisor_label: String,
    mcp_loaded: Option<bool>,
    watchdog_loaded: Option<bool>,
    health_watchdog_loaded: Option<bool>,
    link_loaded: Option<bool>,
    legacy_link_loaded: Option<bool>,
    supervisor_loaded: Option<bool>,
}

impl LaunchdProbeSnapshot {
    fn capture(paths: &ServicePaths) -> Self {
        let link_prod_label = paths.instance.link_prod_label();
        let legacy_link_label = paths.instance.legacy_link_label();
        let supervisor_label = paths.instance.supervisor_label();
        Self {
            mcp_loaded: launchd_label_loaded_state(&paths.service_label),
            watchdog_loaded: launchd_label_loaded_state(&paths.watchdog_label),
            health_watchdog_loaded: launchd_label_loaded_state(&paths.health_watchdog_label),
            link_loaded: launchd_label_loaded_state(&link_prod_label),
            legacy_link_loaded: launchd_label_loaded_state(&legacy_link_label),
            supervisor_loaded: launchd_label_loaded_state(&supervisor_label),
            link_prod_label,
            legacy_link_label,
            supervisor_label,
        }
    }

    fn require_all_known(&self) -> Result<(), String> {
        for (label, state) in [
            (self.link_prod_label.as_str(), self.link_loaded),
            (self.legacy_link_label.as_str(), self.legacy_link_loaded),
            (self.supervisor_label.as_str(), self.supervisor_loaded),
        ] {
            if state.is_none() {
                return Err(format!("launchd state is unknown for {label}"));
            }
        }
        if self.mcp_loaded.is_none() {
            return Err("launchd state is unknown for service".to_owned());
        }
        if self.watchdog_loaded.is_none() {
            return Err("launchd state is unknown for watchdog".to_owned());
        }
        if self.health_watchdog_loaded.is_none() {
            return Err("launchd state is unknown for health-watchdog".to_owned());
        }
        Ok(())
    }
}

struct TopologyBackup {
    server_plist: Vec<u8>,
    server_was_loaded: bool,
    server_descriptor: ServiceDescriptor,
    watchdog_plist: Option<Vec<u8>>,
    watchdog_was_loaded: bool,
    health_watchdog_plist: Option<Vec<u8>>,
    health_watchdog_was_loaded: bool,
    link_prod_plist: Option<Vec<u8>>,
    link_prod_was_loaded: bool,
    legacy_link_plist: Option<Vec<u8>>,
    legacy_link_was_loaded: bool,
    supervisor_plist: Option<Vec<u8>>,
    supervisor_was_loaded: bool,
    previous_current: Option<PathBuf>,
    previous_generation: String,
    runtime_control_files: Vec<(String, Vec<u8>)>,
    plist_hashes_before: BTreeMap<String, Option<String>>,
}

#[derive(Default)]
struct CutoverProgress {
    old_health_watchdog_stopped: bool,
    old_link_stopped: bool,
    old_legacy_link_stopped: bool,
    old_watchdog_stopped: bool,
    old_server_stopped: bool,
    old_supervisor_stopped: bool,
    plist_or_current_mutated: bool,
    host_bootstrapped: bool,
    old_app_moved_to_backup: bool,
    new_app_moved_to_stable: bool,
}

pub(crate) fn run_host_migrate(
    execute: bool,
    force_tcc: bool,
    restore_split: bool,
    app: bool,
) -> Result<ExitCode, String> {
    if restore_split {
        if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
            return Err(
                "host migrate --restore-split cannot run inside a managed herdr_exec session; run from an independent terminal"
                    .to_owned(),
            );
        }
        let paths = ServicePaths::discover()?;
        return execute_reverse_migration(&paths, None);
    }
    if !execute {
        return run_dry_run();
    }
    if env::var_os("HERDR_MCP_EXEC_ID").is_some() {
        return Err(
            "host migrate --execute cannot run inside a managed herdr_exec session; run from an independent terminal"
                .to_owned(),
        );
    }
    let paths = ServicePaths::discover()?;
    execute_host_migration(&paths, force_tcc, app, None)
}

fn now_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn emit_progress(phase: &str, message: &str) {
    eprintln!("[herdr-mcp host migrate] {phase}: {message}");
}

fn print_json(value: &Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value)
            .map_err(|error| format!("cannot encode migration JSON: {error}"))?
    );
    Ok(())
}

fn load_read_only_config(paths: &ServicePaths) -> Option<Config> {
    let config_file = paths.config_dir.join("config.json");
    Config::read_only_for_instance(&config_file, &paths.instance)
        .ok()
        .map(|(config, _)| config)
}

fn capture_live_preflight_with_health(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    config: Option<&Config>,
    tcc_snapshot: &crate::tcc_auth::RuntimeTccAuthSnapshot,
    health: Option<&Value>,
) -> PreflightInventory {
    let health_ok = health.and_then(|value| value.get("ok").and_then(Value::as_bool)) == Some(true);
    let probes = SingleHostLiveProbes {
        mcp_loaded: launchd.mcp_loaded,
        mcp_running: Some(health_ok),
        link_loaded: launchd.link_loaded,
        link_running: None,
        supervisor_loaded: launchd.supervisor_loaded,
        supervisor_running: None,
        runtime_tcc_auth: Some(tcc_snapshot),
        ..SingleHostLiveProbes::default()
    };
    preflight::capture_preflight_inventory_with_health_watchdog(
        &paths.home,
        &paths.config_dir,
        &paths.instance,
        config,
        &probes,
        launchd.watchdog_loaded,
        launchd.health_watchdog_loaded,
        now_ms_u64(),
    )
}

fn capture_live_preflight(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    config: Option<&Config>,
    tcc_snapshot: &crate::tcc_auth::RuntimeTccAuthSnapshot,
) -> PreflightInventory {
    let health = fetch_health_payload(paths.port);
    capture_live_preflight_with_health(paths, launchd, config, tcc_snapshot, health.as_ref())
}

fn run_dry_run() -> Result<ExitCode, String> {
    let paths = ServicePaths::discover()?;
    let launchd = LaunchdProbeSnapshot::capture(&paths);
    let config = load_read_only_config(&paths);
    let tcc_snapshot = tcc_auth::collect_runtime_tcc_auth(&paths.config_dir, false);
    let inventory = capture_live_preflight(&paths, &launchd, config.as_ref(), &tcc_snapshot);
    let journal_summary: MigrationJournalSummary =
        migration_journal::probe_doctor_summary(&paths.config_dir);

    let target_is_app = paths
        .config_dir
        .join("local-signing-identity.json")
        .exists()
        || app_tx::first_grant::has_pending_first_app_record(&paths.config_dir)
            .ok()
            .unwrap_or(false)
        || installed_service_layout(&paths.home, &paths.config_dir, &paths.instance)
            == Some(ServiceLayout::SingleHostAppV1);
    let tcc_next_step = tcc_next_step_for_target(target_is_app);

    emit_progress(
        "dry_run",
        "This update changes herdr-mcp from 3-4 background processes to one protected host process.",
    );
    emit_progress(
        "inventory",
        &format!(
            "preflight_ok={} tcc_state={} broker_retirement_state={BROKER_RETENTION_STATE}",
            inventory.preflight_ok,
            tcc_snapshot.authorization_state.as_str()
        ),
    );
    if !tcc_snapshot.ready {
        emit_progress("authorization_required", tcc_next_step);
    }

    let output = json!({
        "ok": inventory.preflight_ok,
        "mode": "dry_run",
        "instance": paths.instance.name().unwrap_or("default"),
        "preflight_ok": inventory.preflight_ok,
        "preflight_issues": inventory.preflight_issues,
        "broker_retirement_state": BROKER_RETENTION_STATE,
        "tcc_authorization": tcc_snapshot,
        "inventory": inventory,
        "migration_journal": journal_summary,
        "next_action": if !inventory.preflight_ok {
            Some("resolve preflight_issues before running herdr-mcp host migrate --execute")
        } else if !tcc_snapshot.ready {
            Some(tcc_next_step)
        } else {
            Some("herdr-mcp host migrate --execute")
        },
    });
    print_json(&output)?;
    Ok(if inventory.preflight_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

fn prepare_target_generation(paths: &ServicePaths) -> Result<PreparedGeneration, String> {
    let signing_state = paths.config_dir.join("local-signing-identity.json");
    if !signing_state.exists() {
        return prepare_generation(paths);
    }
    let migration_dir = paths.config_dir.join("migration");
    ensure_secure_dir(&migration_dir)?;
    let temp_binary = migration_dir.join(format!(".staging-resign-{}", std::process::id()));
    let _ = fs::remove_file(&temp_binary);
    atomic_copy_executable(&paths.source_binary, &temp_binary)?;
    let resign = crate::local_signing_identity::macos::resign_staged_generation(
        &paths.config_dir,
        &temp_binary,
        || Ok(()),
    );
    let prepared = match resign {
        Ok(_) => {
            let mut staged_paths = paths.clone();
            staged_paths.source_binary = temp_binary.clone();
            prepare_generation(&staged_paths)
        }
        Err(error) => Err(error),
    };
    let _ = fs::remove_file(&temp_binary);
    prepared
}

fn read_plist_env(bytes: Option<&[u8]>) -> Result<BTreeMap<String, String>, String> {
    let Some(bytes) = bytes else {
        return Ok(BTreeMap::new());
    };
    let value = PlistValue::from_reader(Cursor::new(bytes))
        .map_err(|error| format!("cannot parse plist env: {error}"))?;
    let env = value
        .as_dictionary()
        .and_then(|dict| dict.get("EnvironmentVariables"))
        .and_then(PlistValue::as_dictionary)
        .map(|dict| {
            dict.iter()
                .filter_map(|(k, v)| v.as_string().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    Ok(env)
}

fn plist_path_for(paths: &ServicePaths, label: &str) -> PathBuf {
    paths
        .home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{label}.plist"))
}

fn capture_topology_backup(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    previous_generation: &str,
    expected_single_host: bool,
) -> Result<TopologyBackup, String> {
    let server_plist = read_optional_bounded(&paths.plist, 256 * 1024)?
        .ok_or_else(|| "service plist missing before cutover".to_owned())?;
    let server_descriptor = describe_service(Some(&server_plist), paths)?;
    let actual_single_host = server_descriptor
        .layout
        .is_some_and(ServiceLayout::is_single_host);
    if server_descriptor.kind != ServiceKind::Rust
        || server_descriptor.layout.is_none()
        || actual_single_host != expected_single_host
    {
        return Err(format!(
            "existing service plist is not the expected Rust {} topology",
            if expected_single_host {
                "single-host"
            } else {
                "split_candidate_v1"
            }
        ));
    }
    let watchdog_plist = read_optional_bounded(&paths.watchdog_plist, 256 * 1024)?;
    if watchdog_plist.is_some() && !watchdog_is_legacy_owned(watchdog_plist.as_deref())? {
        return Err("existing watchdog plist is not owned by herdr-mcp".to_owned());
    }
    let health_watchdog_plist = read_optional_bounded(&paths.health_watchdog_plist, 256 * 1024)?;
    if health_watchdog_plist.is_none() && launchd.health_watchdog_loaded == Some(true) {
        return Err("health watchdog is loaded without an inspectable plist".to_owned());
    }
    if health_watchdog_plist.is_some()
        && !health_watchdog_is_owned(
            health_watchdog_plist.as_deref(),
            &paths.health_watchdog_label,
        )?
    {
        return Err("existing health watchdog plist is not owned by herdr-mcp".to_owned());
    }
    let link_prod_plist =
        read_optional_bounded(&plist_path_for(paths, &launchd.link_prod_label), 256 * 1024)?;
    let legacy_link_plist = read_optional_bounded(
        &plist_path_for(paths, &launchd.legacy_link_label),
        256 * 1024,
    )?;
    let supervisor_plist = read_optional_bounded(
        &plist_path_for(paths, &launchd.supervisor_label),
        256 * 1024,
    )?;
    let previous_current = current_target(paths)?;
    let mut runtime_control_files = Vec::new();
    for file_name in RUNTIME_CONTROL_FILES {
        if let Some(bytes) = read_optional_bounded(&paths.config_dir.join(file_name), 256 * 1024)? {
            runtime_control_files.push((file_name.to_owned(), bytes));
        }
    }
    let mut plist_hashes_before = BTreeMap::new();
    for (key, bytes) in [
        ("server", Some(server_plist.as_slice())),
        ("watchdog", watchdog_plist.as_deref()),
        ("health_watchdog", health_watchdog_plist.as_deref()),
        ("link_prod", link_prod_plist.as_deref()),
        ("legacy_link", legacy_link_plist.as_deref()),
        ("supervisor", supervisor_plist.as_deref()),
    ] {
        plist_hashes_before.insert(key.to_owned(), bytes.map(sha256_hex));
    }
    Ok(TopologyBackup {
        server_plist,
        server_was_loaded: launchd.mcp_loaded == Some(true),
        server_descriptor,
        watchdog_plist,
        watchdog_was_loaded: launchd.watchdog_loaded == Some(true),
        health_watchdog_plist,
        health_watchdog_was_loaded: launchd.health_watchdog_loaded == Some(true),
        link_prod_plist,
        link_prod_was_loaded: launchd.link_loaded == Some(true),
        legacy_link_plist,
        legacy_link_was_loaded: launchd.legacy_link_loaded == Some(true),
        supervisor_plist,
        supervisor_was_loaded: launchd.supervisor_loaded == Some(true),
        previous_current,
        previous_generation: previous_generation.to_owned(),
        runtime_control_files,
        plist_hashes_before,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Public (evidence) projection of `journal.rollback`. The journal itself keeps
/// real backup paths because rollback must restore them; evidence is a
/// shareable record, so it carries only presence, a controlled file name inside
/// the managed backup directory, and the backup's SHA-256.
fn public_rollback_backups(paths: &ServicePaths, rollback: &RollbackMarkers) -> Value {
    json!({
        "previous_generation": rollback.previous_generation,
        "previous_owner_mode": rollback.previous_owner_mode,
        "previous_broker_revision": rollback.previous_broker_revision,
        "reauthorization_may_be_required": rollback.reauthorization_may_be_required,
        "legacy_four_process_restore_allowed": rollback.legacy_four_process_restore_allowed,
        "previous_server_plist_backup": public_backup_ref(paths, rollback.previous_server_plist_backup.as_deref()),
        "previous_link_plist_backup": public_backup_ref(paths, rollback.previous_link_plist_backup.as_deref()),
        "previous_supervisor_plist_backup": public_backup_ref(paths, rollback.previous_supervisor_plist_backup.as_deref()),
    })
}

/// One evidence backup reference: `null` when absent, otherwise the bare file
/// name plus the SHA-256 of its bytes. Never the absolute path. Only a file
/// directly inside the managed backup directory contributes a name or hash.
fn public_backup_ref(paths: &ServicePaths, backup: Option<&str>) -> Value {
    let Some(backup) = backup else {
        return Value::Null;
    };
    let path = PathBuf::from(backup);
    let managed = path.parent() == Some(paths.backups_dir.as_path());
    let file_name = if managed {
        path.file_name()
            .map(|name| Value::String(name.to_string_lossy().into_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let sha256 = if managed {
        read_optional_bounded(&path, 256 * 1024)
            .ok()
            .flatten()
            .map(|bytes| Value::String(sha256_hex(&bytes)))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    json!({
        "present": true,
        "file_name": file_name,
        "sha256": sha256,
    })
}

fn verify_inventory_matches_backup(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    expected: &PreflightInventory,
) -> Result<(), String> {
    let check_hash = |path: &Path, expected_sha: Option<&str>, name: &str| -> Result<(), String> {
        let current = read_optional_bounded(path, 256 * 1024)?.map(|b| sha256_hex(&b));
        if current.as_deref() != expected_sha {
            return Err(format!("{name} changed after journal was opened"));
        }
        Ok(())
    };
    check_hash(
        &paths.plist,
        expected.server_plist.sha256.as_deref(),
        "server plist",
    )?;
    if let Some(expected_hw) = expected.health_watchdog_plist.as_ref() {
        check_hash(
            &paths.health_watchdog_plist,
            expected_hw.sha256.as_deref(),
            "health watchdog plist",
        )?;
    }
    check_hash(
        &plist_path_for(paths, &launchd.link_prod_label),
        expected.link_prod_plist.sha256.as_deref(),
        "link-prod plist",
    )?;
    check_hash(
        &plist_path_for(paths, &launchd.supervisor_label),
        expected.supervisor_plist.sha256.as_deref(),
        "supervisor plist",
    )?;
    let current_gen = current_target(paths)?
        .as_deref()
        .and_then(generation_id_from_target)
        .map(str::to_owned);
    if current_gen.as_deref() != expected.generation_ledger.current_generation.as_deref() {
        return Err("runtime/current changed after journal was opened".to_owned());
    }
    Ok(())
}

fn build_host_plist(
    paths: &ServicePaths,
    backup: &TopologyBackup,
    target_gen: &PreparedGeneration,
    target_layout: ServiceLayout,
) -> Result<(Vec<u8>, Option<ServiceDescriptor>), String> {
    let mut env = service_environment(paths, &backup.server_descriptor.env, target_gen)?;
    let link_env = read_plist_env(backup.link_prod_plist.as_deref())?;
    for key in HOST_CARRYOVER_ENV_KEYS {
        if let Some(value) = backup
            .server_descriptor
            .env
            .get(key)
            .or_else(|| link_env.get(key))
            .filter(|v| !v.is_empty())
        {
            env.insert(key.to_owned(), value.clone());
        }
    }
    let plist_bytes = encode_service_plist_for_layout(paths, &env, target_layout)?;
    let descriptor = if target_layout == ServiceLayout::SingleHostAppV1 {
        // Stable bundle is staged as a sibling `.new` and not yet renamed into place.
        None
    } else {
        let descriptor = describe_service(Some(&plist_bytes), paths)?;
        if descriptor.kind != ServiceKind::Rust || descriptor.layout != Some(target_layout) {
            return Err("staged host plist failed single_host_v1 validation".to_owned());
        }
        Some(descriptor)
    };
    Ok((plist_bytes, descriptor))
}

fn stop_launchd_job_and_wait(label: &str) -> Result<Option<u64>, String> {
    let pid = launchd_service_pid(label);
    let booted = request_bootout(label)?;
    if let Some(pid) = pid {
        wait_host_stopped(label, pid)?;
    } else if booted {
        wait_launchd_absent(label, LAUNCHD_BOOTOUT_BUDGET)?;
    }
    if launchd_label_loaded_state(label) != Some(false) {
        return Err(format!("could not prove launchd job {label} is absent"));
    }
    Ok(pid)
}

fn restore_optional_plist(path: &Path, bytes: Option<&[u8]>) -> Result<(), String> {
    match bytes {
        Some(bytes) => atomic_write_fsynced(path, bytes, 0o600),
        None => remove_regular_file(path),
    }
}

fn control_backup_bytes<'a>(backup: &'a TopologyBackup, file_name: &str) -> Option<&'a [u8]> {
    backup
        .runtime_control_files
        .iter()
        .find(|(name, _)| name == file_name)
        .map(|(_, bytes)| bytes.as_slice())
}

fn restore_topology_artifacts(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    backup: &TopologyBackup,
) -> Result<(), String> {
    atomic_write_fsynced(&paths.plist, &backup.server_plist, 0o600)?;
    restore_current(paths, backup.previous_current.as_deref())?;
    restore_optional_plist(&paths.watchdog_plist, backup.watchdog_plist.as_deref())?;
    restore_optional_plist(
        &paths.health_watchdog_plist,
        backup.health_watchdog_plist.as_deref(),
    )?;
    restore_optional_plist(
        &plist_path_for(paths, &launchd.link_prod_label),
        backup.link_prod_plist.as_deref(),
    )?;
    restore_optional_plist(
        &plist_path_for(paths, &launchd.legacy_link_label),
        backup.legacy_link_plist.as_deref(),
    )?;
    restore_optional_plist(
        &plist_path_for(paths, &launchd.supervisor_label),
        backup.supervisor_plist.as_deref(),
    )?;
    for file_name in RUNTIME_CONTROL_FILES {
        match control_backup_bytes(backup, file_name) {
            Some(bytes) => atomic_write_fsynced(&paths.config_dir.join(file_name), bytes, 0o600)?,
            None => remove_regular_file(&paths.config_dir.join(file_name))?,
        }
    }
    let mut store = StateStore::open_in_dir(&paths.config_dir, "state")?;
    store.activate_runtime_generation(&backup.previous_generation, now_ms_i64())?;
    Ok(())
}

fn start_topology_services_with<Loaded, Bootstrap, WaitHealth, WaitStarted>(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    backup: &TopologyBackup,
    loaded: Loaded,
    mut bootstrap: Bootstrap,
    mut wait_health: WaitHealth,
    mut wait_started: WaitStarted,
) -> Result<(), String>
where
    Loaded: Fn(&str) -> Option<bool>,
    Bootstrap: FnMut(&Path, &str) -> Result<(), String>,
    WaitHealth: FnMut(&ServiceDescriptor, u16, &str) -> Result<(), String>,
    WaitStarted: FnMut(&str) -> Result<(), String>,
{
    if backup.server_was_loaded {
        if loaded(&paths.service_label) != Some(true) {
            bootstrap(&paths.plist, &paths.service_label)?;
        }
        wait_health(&backup.server_descriptor, paths.port, &paths.service_label)?;
    }
    if backup.watchdog_was_loaded
        && backup.watchdog_plist.is_some()
        && loaded(&paths.watchdog_label) != Some(true)
    {
        bootstrap(&paths.watchdog_plist, &paths.watchdog_label)?;
    }
    if backup.health_watchdog_was_loaded
        && backup.health_watchdog_plist.is_some()
        && loaded(&paths.health_watchdog_label) != Some(true)
    {
        bootstrap(&paths.health_watchdog_plist, &paths.health_watchdog_label)?;
    }
    if backup.supervisor_was_loaded
        && backup.supervisor_plist.is_some()
        && loaded(&launchd.supervisor_label) != Some(true)
    {
        bootstrap(
            &plist_path_for(paths, &launchd.supervisor_label),
            &launchd.supervisor_label,
        )?;
        wait_started(&launchd.supervisor_label)?;
    }
    if backup.link_prod_was_loaded
        && backup.link_prod_plist.is_some()
        && loaded(&launchd.link_prod_label) != Some(true)
    {
        bootstrap(
            &plist_path_for(paths, &launchd.link_prod_label),
            &launchd.link_prod_label,
        )?;
        wait_started(&launchd.link_prod_label)?;
    }
    if backup.legacy_link_was_loaded
        && backup.legacy_link_plist.is_some()
        && loaded(&launchd.legacy_link_label) != Some(true)
    {
        bootstrap(
            &plist_path_for(paths, &launchd.legacy_link_label),
            &launchd.legacy_link_label,
        )?;
        wait_started(&launchd.legacy_link_label)?;
    }
    Ok(())
}

fn start_topology_services(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    backup: &TopologyBackup,
) -> Result<(), String> {
    start_topology_services_with(
        paths,
        launchd,
        backup,
        launchd_label_loaded_state,
        bootstrap_with_retry,
        wait_for_service_health,
        wait_for_launchd_started,
    )
}

fn restore_topology_backup(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    backup: &TopologyBackup,
) -> Result<(), String> {
    restore_topology_artifacts(paths, launchd, backup)?;
    for file_name in RUNTIME_STATUS_FILES {
        verify_file_bytes(
            &paths.config_dir.join(file_name),
            control_backup_bytes(backup, file_name),
            file_name,
        )?;
    }
    start_topology_services(paths, launchd, backup)
}

fn verify_file_bytes(path: &Path, expected: Option<&[u8]>, name: &str) -> Result<(), String> {
    let actual = read_optional_bounded(path, 256 * 1024)?;
    if actual.as_deref() != expected {
        return Err(format!("{name} does not match the migration backup"));
    }
    Ok(())
}

fn verify_topology_matches_backup_with<Loaded>(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    backup: &TopologyBackup,
    loaded: Loaded,
) -> Result<(), String>
where
    Loaded: Fn(&str) -> Option<bool>,
{
    verify_file_bytes(&paths.plist, Some(&backup.server_plist), "server plist")?;
    verify_file_bytes(
        &paths.watchdog_plist,
        backup.watchdog_plist.as_deref(),
        "watchdog plist",
    )?;
    verify_file_bytes(
        &paths.health_watchdog_plist,
        backup.health_watchdog_plist.as_deref(),
        "health watchdog plist",
    )?;
    verify_file_bytes(
        &plist_path_for(paths, &launchd.link_prod_label),
        backup.link_prod_plist.as_deref(),
        "link-prod plist",
    )?;
    verify_file_bytes(
        &plist_path_for(paths, &launchd.legacy_link_label),
        backup.legacy_link_plist.as_deref(),
        "legacy link plist",
    )?;
    verify_file_bytes(
        &plist_path_for(paths, &launchd.supervisor_label),
        backup.supervisor_plist.as_deref(),
        "supervisor plist",
    )?;
    // Status files were verified before the services started; a restarted
    // Link legitimately rewrites them, so only migration-owned inputs are
    // compared here.
    for file_name in RUNTIME_CONTROL_FILES
        .into_iter()
        .filter(|name| !RUNTIME_STATUS_FILES.contains(name))
    {
        verify_file_bytes(
            &paths.config_dir.join(file_name),
            control_backup_bytes(backup, file_name),
            file_name,
        )?;
    }
    if current_target(paths)? != backup.previous_current {
        return Err("runtime/current does not match the migration backup".to_owned());
    }
    for (label, expected) in [
        (&paths.service_label, backup.server_was_loaded),
        (&paths.watchdog_label, backup.watchdog_was_loaded),
        (
            &paths.health_watchdog_label,
            backup.health_watchdog_was_loaded,
        ),
        (&launchd.link_prod_label, backup.link_prod_was_loaded),
        (&launchd.legacy_link_label, backup.legacy_link_was_loaded),
        (&launchd.supervisor_label, backup.supervisor_was_loaded),
    ] {
        if loaded(label) != Some(expected) {
            return Err(format!(
                "launchd loaded state for {label} does not match the migration backup"
            ));
        }
    }
    Ok(())
}

fn verify_topology_matches_backup(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    backup: &TopologyBackup,
) -> Result<(), String> {
    verify_topology_matches_backup_with(paths, launchd, backup, launchd_label_loaded_state)
}

fn stop_split_topology_with<Loaded, StopJob>(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    loaded: Loaded,
    mut stop_job: StopJob,
) -> Result<(), String>
where
    Loaded: Fn(&str) -> Option<bool>,
    StopJob: FnMut(&str) -> Result<Option<u64>, String>,
{
    for label in [
        &paths.health_watchdog_label,
        &launchd.link_prod_label,
        &launchd.legacy_link_label,
        &launchd.supervisor_label,
        &paths.watchdog_label,
        &paths.service_label,
    ] {
        match loaded(label) {
            Some(true) => {
                stop_job(label)?;
            }
            Some(false) => {}
            None => return Err(format!("launchd state is unknown for {label}")),
        }
    }
    Ok(())
}

fn stop_split_topology(paths: &ServicePaths, launchd: &LaunchdProbeSnapshot) -> Result<(), String> {
    stop_split_topology_with(
        paths,
        launchd,
        launchd_label_loaded_state,
        stop_launchd_job_and_wait,
    )
}

fn retire_health_watchdog_in_cutover_with<Loaded, StopJob>(
    paths: &ServicePaths,
    launchd_loaded: Option<bool>,
    loaded: Loaded,
    mut stop_job: StopJob,
) -> Result<bool, String>
where
    Loaded: Fn(&str) -> Option<bool>,
    StopJob: FnMut(&str) -> Result<Option<u64>, String>,
{
    if launchd_loaded == Some(true) || loaded(&paths.health_watchdog_label) == Some(true) {
        stop_job(&paths.health_watchdog_label)?;
        return Ok(true);
    }
    Ok(false)
}

fn staged_plist_path_for(paths: &ServicePaths, migration_id: &str) -> PathBuf {
    paths
        .config_dir
        .join("migration")
        .join(format!("staged-host-{migration_id}.plist"))
}

#[allow(clippy::too_many_arguments)]
fn abort_before_commit(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    migration_id: &str,
    launchd: &LaunchdProbeSnapshot,
    backup: &TopologyBackup,
    progress: &CutoverProgress,
    staged_app: Option<&app_tx::StagedHostAppUpdate>,
    old_app_backup_path: Option<&Path>,
    prev_app_marker_bytes: Option<&[u8]>,
    app_journal_state: Option<&mut AppBundleJournalState>,
    reason: &str,
) -> Result<(), String> {
    let staged_plist_path = staged_plist_path_for(paths, migration_id);
    emit_progress("pre_commit_abort", reason);
    executor::begin_pre_commit_abort(
        &paths.config_dir,
        lease,
        migration_id,
        reason.to_owned(),
        now_ms_u64(),
    )?;

    if progress.host_bootstrapped {
        stop_launchd_job_and_wait(&paths.service_label)?;
    }

    if let Some(app) = staged_app {
        if progress.new_app_moved_to_stable
            && fs::symlink_metadata(&paths.stable_app_bundle).is_ok()
        {
            fs::rename(&paths.stable_app_bundle, &app.staging_bundle_path).map_err(|error| {
                format!("cannot move failed stable app back to staging during abort: {error}")
            })?;
        }
        if progress.old_app_moved_to_backup
            && let Some(backup_path) = old_app_backup_path
        {
            fs::rename(backup_path, &paths.stable_app_bundle).map_err(|error| {
                format!("cannot restore previous stable app from backup during abort: {error}")
            })?;
            sync_dir(&paths.applications_dir)?;
        }
        app_tx::restore_app_layout_marker_bytes(paths, prev_app_marker_bytes)?;
        if let Some(state) = app_journal_state {
            state.rename_stage = AppBundleRenameStage::RestoredOld;
            let _ = executor::update_app_bundle_state(
                &paths.config_dir,
                lease,
                migration_id,
                state.clone(),
                now_ms_u64(),
            );
        }
        if fs::symlink_metadata(&app.staging_bundle_path).is_ok() {
            let _ = fs::remove_dir_all(&app.staging_bundle_path);
        }
    }

    restore_topology_backup(paths, launchd, backup)?;
    let _ = remove_regular_file(&staged_plist_path);

    executor::complete_pre_commit_abort(
        &paths.config_dir,
        lease,
        migration_id,
        format!("restored exact four-process layout after: {reason}"),
        now_ms_u64(),
    )?;
    emit_progress(
        "pre_commit_abort_complete",
        "four-process layout restored byte-for-byte",
    );
    Ok(())
}

fn migration_archive_dir(paths: &ServicePaths, migration_id: &str) -> PathBuf {
    paths
        .config_dir
        .join("migration")
        .join(format!("archive-{migration_id}"))
}

/// Persist the complete split topology needed by a post-commit reverse
/// migration. The journal retains hashes/loaded state; the archive carries the
/// exact bytes for artifacts whose ownership belongs to the migration itself.
fn write_forward_archive(
    paths: &ServicePaths,
    migration_id: &str,
    backup: &TopologyBackup,
) -> Result<(), String> {
    let archive = migration_archive_dir(paths, migration_id);
    ensure_secure_dir(&archive)?;
    for (file_name, bytes) in [
        ("server.plist", Some(backup.server_plist.as_slice())),
        ("watchdog.plist", backup.watchdog_plist.as_deref()),
        (
            "health-watchdog.plist",
            backup.health_watchdog_plist.as_deref(),
        ),
        ("link-prod.plist", backup.link_prod_plist.as_deref()),
        ("legacy-link.plist", backup.legacy_link_plist.as_deref()),
        ("supervisor.plist", backup.supervisor_plist.as_deref()),
    ] {
        if let Some(bytes) = bytes {
            atomic_write_fsynced(&archive.join(file_name), bytes, 0o600)?;
        }
    }
    for (file_name, bytes) in &backup.runtime_control_files {
        atomic_write_fsynced(&archive.join(file_name), bytes, 0o600)?;
    }
    sync_dir(&archive)
}

fn run_post_commit_cleanup(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
    migration_id: &str,
    staged_plist_path: &Path,
    old_app_backup_path: Option<&Path>,
    inject: Option<FailureCheckpoint>,
) -> Result<(), String> {
    check_injected_failure(inject, FailureCheckpoint::AfterCommitCleanup)?;
    for label in [
        &launchd.link_prod_label,
        &launchd.legacy_link_label,
        &launchd.supervisor_label,
    ] {
        if launchd_label_loaded_state(label) != Some(false) {
            return Err(format!(
                "sidecar {label} is still loaded during post-commit cleanup"
            ));
        }
        remove_regular_file(&plist_path_for(paths, label))?;
    }
    let archive_dir = migration_archive_dir(paths, migration_id);
    for file_name in ["runtime-control-prod.json", "runtime-status-prod.json"] {
        let src = paths.config_dir.join(file_name);
        if let Some(bytes) = read_optional_bounded(&src, 256 * 1024)? {
            ensure_secure_dir(&archive_dir)?;
            atomic_write_fsynced(&archive_dir.join(file_name), &bytes, 0o600)?;
            remove_regular_file(&src)?;
        }
    }
    if let Some(backup_path) = old_app_backup_path
        && fs::symlink_metadata(backup_path).is_ok()
    {
        fs::remove_dir_all(backup_path).map_err(|error| {
            format!(
                "cannot remove pre-cutover app backup {}: {error}",
                backup_path.display()
            )
        })?;
        sync_dir(&paths.applications_dir)?;
    }
    remove_regular_file(staged_plist_path)?;
    Ok(())
}

fn write_evidence(
    paths: &ServicePaths,
    migration_id: &str,
    evidence: &Value,
) -> Result<PathBuf, String> {
    let dir = paths.config_dir.join("migration");
    ensure_secure_dir(&dir)?;
    let path = dir.join(format!("{MIGRATION_EVIDENCE_PREFIX}{migration_id}.json"));
    let mut bytes = serde_json::to_vec_pretty(evidence)
        .map_err(|error| format!("cannot encode migration evidence: {error}"))?;
    bytes.push(b'\n');
    atomic_write_fsynced(&path, &bytes, 0o600)?;
    Ok(path)
}

fn collect_plist_hashes_after(
    paths: &ServicePaths,
    launchd: &LaunchdProbeSnapshot,
) -> BTreeMap<String, Option<String>> {
    let mut map = BTreeMap::new();
    for (key, path) in [
        ("server", paths.plist.clone()),
        ("watchdog", paths.watchdog_plist.clone()),
        ("health_watchdog", paths.health_watchdog_plist.clone()),
        ("link_prod", plist_path_for(paths, &launchd.link_prod_label)),
        (
            "legacy_link",
            plist_path_for(paths, &launchd.legacy_link_label),
        ),
        (
            "supervisor",
            plist_path_for(paths, &launchd.supervisor_label),
        ),
    ] {
        let digest = read_optional_bounded(&path, 256 * 1024)
            .ok()
            .flatten()
            .map(|b| sha256_hex(&b));
        map.insert(key.to_owned(), digest);
    }
    map
}

pub(super) fn tcc_next_step_for_target(target_is_app: bool) -> &'static str {
    if target_is_app {
        tcc_auth::TCC_GRANT_NEXT_STEP
    } else {
        TCC_REAUTH_NEXT_STEP
    }
}

fn pause_for_first_app_grant(explicit_app: bool) -> Result<ExitCode, String> {
    let resume_command = if explicit_app {
        emit_progress("authorization_required", tcc_auth::TCC_GRANT_NEXT_STEP);
        "herdr-mcp host migrate --execute --app"
    } else {
        "herdr-mcp host migrate --execute"
    };
    print_json(&json!({
        "ok": false,
        "paused": true,
        "switched": false,
        "reason": "authorization_required",
        "authorization_state": "required",
        "next_action": tcc_auth::TCC_GRANT_NEXT_STEP,
        "resume_command": resume_command,
    }))?;
    Ok(ExitCode::from(2))
}

pub(super) fn should_pause_for_first_app_grant(
    use_app_bundle: bool,
    confirmed_bridge_generation: impl FnOnce() -> Result<bool, String>,
) -> Result<bool, String> {
    if use_app_bundle {
        return Ok(false);
    }
    confirmed_bridge_generation()
}

fn verify_migration_journal_allows_single_host_app(config_dir: &Path) -> Result<(), String> {
    let resume = migration_journal::inspect_resume_state(config_dir);
    match &resume.outcome {
        ResumeOutcome::None => Ok(()),
        ResumeOutcome::AlreadyCommitted => {
            let persisted = resume
                .journal
                .as_ref()
                .ok_or_else(|| "committed migration journal missing payload".to_owned())?;
            if persisted.journal.to_mode == HostOwnerMode::SingleHost {
                Ok(())
            } else {
                Err("existing migration journal is not a committed single-host transition; refusing app switch".to_owned())
            }
        }
        ResumeOutcome::RolledBack => {
            let persisted = resume
                .journal
                .as_ref()
                .ok_or_else(|| "rolled-back migration journal missing payload".to_owned())?;
            if persisted.journal.from_mode == HostOwnerMode::SingleHost {
                Ok(())
            } else {
                Err("existing rolled-back migration journal does not target single-host; inspect before app switch".to_owned())
            }
        }
        ResumeOutcome::AwaitingTccAuthorization => Err(
            "existing bare-host migration is paused awaiting TCC authorization; cannot retarget to Herdr MCP.app"
                .to_owned(),
        ),
        ResumeOutcome::Blocked { reason, detail, .. } => Err(format!(
            "existing migration journal is blocked ({reason}): {detail}"
        )),
        other => Err(format!(
            "existing migration journal is in unexpected state {other:?}; resolve before running host migrate --execute --app"
        )),
    }
}

fn verify_migration_journal_allows_split_app(config_dir: &Path) -> Result<(), String> {
    let resume = migration_journal::inspect_resume_state(config_dir);
    match &resume.outcome {
        ResumeOutcome::None | ResumeOutcome::RolledBack => Ok(()),
        ResumeOutcome::AlreadyCommitted => {
            let id = resume
                .journal
                .as_ref()
                .map(|j| j.journal.migration_id.as_str())
                .unwrap_or("unknown");
            Err(format!(
                "migration '{id}' is already committed; automatic four-process restore or re-migration is forbidden"
            ))
        }
        ResumeOutcome::AwaitingTccAuthorization => Err(
            "existing bare-host migration is paused awaiting TCC authorization; cannot retarget to Herdr MCP.app"
                .to_owned(),
        ),
        ResumeOutcome::Blocked { reason, detail, .. } => Err(format!(
            "existing migration journal is blocked ({reason}): {detail}"
        )),
        other => Err(format!(
            "existing migration journal is in unexpected state {other:?}; resolve before running host migrate"
        )),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VerifiedInstalledPayload {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
}

pub(super) fn resolve_staged_app_version(
    paths: &ServicePaths,
    payload_path: &Path,
    preflight_health: Option<&Value>,
    caller_version: &str,
) -> String {
    let is_self_payload = matches!(
        (
            fs::canonicalize(payload_path),
            fs::canonicalize(&paths.orchestrator_binary),
        ),
        (Ok(source), Ok(orchestrator)) if source == orchestrator
    );
    if is_self_payload {
        return caller_version.to_owned();
    }
    preflight_health
        .and_then(version_from_health)
        .unwrap_or_else(|| caller_version.to_owned())
}

pub(super) fn commit_migration_generation_transition(
    config_dir: &Path,
    previous_generation: &str,
    target_generation: &str,
    staged_app: Option<&app_tx::StagedHostAppUpdate>,
    reused_installed_payload: bool,
    health: &Value,
    caller_commit: Option<&str>,
) -> Result<GenerationTransitionRecord, String> {
    let mut store = StateStore::open_in_dir(config_dir, "state")?;
    let installed_ledger_commit = if reused_installed_payload {
        store
            .latest_generation_transition()
            .ok()
            .flatten()
            .filter(|t| t.new_generation.as_deref() == Some(previous_generation))
            .and_then(|t| t.new_source_commit)
    } else {
        None
    };
    let new_source_commit = match staged_app {
        Some(app) => source_commit_from_health(health)
            .or(installed_ledger_commit)
            .or_else(|| {
                app.is_self_payload
                    .then(|| caller_commit.filter(|s| !s.is_empty()).map(str::to_owned))
                    .flatten()
            }),
        None => caller_commit.filter(|s| !s.is_empty()).map(str::to_owned),
    };
    let transition = GenerationTransitionRecord {
        timestamp_ms: now_ms_i64(),
        previous_generation: Some(previous_generation.to_owned()),
        new_generation: Some(target_generation.to_owned()),
        previous_source_commit: None,
        new_source_commit,
        trigger: "host_migrate".to_owned(),
    };
    store.activate_runtime_generation_with_transition(
        target_generation,
        None,
        transition.timestamp_ms,
        &transition,
    )?;
    Ok(transition)
}

fn resolve_verified_installed_payload(
    paths: &ServicePaths,
    active: &crate::state_store::RuntimeGenerationRecord,
) -> Result<VerifiedInstalledPayload, String> {
    let Some((installed_binary, installed_sha)) =
        inspect_installed_generation_binary(paths, &active.generation_id)?
    else {
        return Err(format!(
            "installed runtime binary for managed generation {} is missing",
            active.generation_id
        ));
    };
    if !installed_sha.eq_ignore_ascii_case(&active.sha256) {
        return Err(format!(
            "installed generation {} sha256 mismatch against ledger",
            active.generation_id
        ));
    }
    let meta = fs::symlink_metadata(&installed_binary).map_err(|error| {
        format!(
            "cannot inspect installed generation binary {}: {error}",
            installed_binary.display()
        )
    })?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(format!(
            "installed runtime binary {} is not an executable file",
            installed_binary.display()
        ));
    }
    Ok(VerifiedInstalledPayload {
        path: installed_binary,
        sha256: active.sha256.clone(),
    })
}

pub(super) fn resolve_split_app_source(
    paths: &ServicePaths,
    previous_generation: &str,
) -> Result<VerifiedInstalledPayload, String> {
    verify_migration_journal_allows_split_app(&paths.config_dir)?;
    let existing_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?.ok_or_else(|| {
        "host migrate --execute --app requires an existing owned Rust service plist".to_owned()
    })?;
    let existing = describe_service(Some(&existing_bytes), paths)?;
    if existing.kind != ServiceKind::Rust {
        return Err("host migrate --execute --app requires an owned Rust service plist".to_owned());
    }
    let (_, active) = verify_active_managed_generation(paths, &existing)?;
    if active.generation_id != previous_generation {
        return Err("preflight generation does not match active managed generation".to_owned());
    }
    resolve_verified_installed_payload(paths, &active)
}

pub(super) fn execute_app_single_host_branch_with(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    ops: &dyn app_tx::AppTransactionOps,
    init_identity: impl FnOnce(&ServicePaths) -> Result<(), String>,
) -> Result<Option<ExitCode>, String> {
    let existing_bytes = read_optional_bounded(&paths.plist, 256 * 1024)?.ok_or_else(|| {
        "host migrate --execute --app requires an existing owned Rust service plist".to_owned()
    })?;
    let existing = describe_service(Some(&existing_bytes), paths)?;
    if existing.kind != ServiceKind::Rust {
        return Err("host migrate --execute --app requires an owned Rust service plist".to_owned());
    }
    match existing.layout {
        Some(ServiceLayout::SingleHostV1) => {
            let (_, active) = verify_active_managed_generation(paths, &existing)?;
            let installed_payload = resolve_verified_installed_payload(paths, &active)?;
            verify_migration_journal_allows_single_host_app(&paths.config_dir)?;
            init_identity(paths)?;
            match app_tx::run_app_bundle_update_with_expected_sha256(
                paths,
                lease,
                &installed_payload.path,
                Some(&installed_payload.sha256),
                env!("CARGO_PKG_VERSION"),
                ops,
            ) {
                Ok(result) => {
                    print_json(&result)?;
                    Ok(Some(ExitCode::SUCCESS))
                }
                Err(error) if error == tcc_auth::FIRST_APP_GRANT_REQUIRED => {
                    Ok(Some(pause_for_first_app_grant(true)?))
                }
                Err(error) => Err(error),
            }
        }
        Some(ServiceLayout::SingleHostAppV1) => {
            let (_, active) = verify_active_managed_generation(paths, &existing)?;
            let current_gen = active.generation_id;
            verify_migration_journal_allows_single_host_app(&paths.config_dir)?;
            let identity = ops.expected_identity(&paths.config_dir)?;
            let meta = app_tx::read_app_bundle_metadata(paths, &current_gen)?;
            if crate::local_signing_identity::compare_requirements(
                Some(&meta.designated_requirement),
                Some(&identity.designated_requirement),
            ) != crate::local_signing_identity::IdentityContinuity::Same
                || !meta
                    .certificate_fingerprint
                    .eq_ignore_ascii_case(&identity.certificate_fingerprint)
            {
                return Err(
                    "existing single_host_app_v1 identity does not match expected pinned identity"
                        .to_owned(),
                );
            }
            ops.verify_bundle(
                &paths.stable_app_bundle,
                &identity,
                Some(&meta.manifest_sha256),
                Some(&meta.executable_sha256),
            )?;
            print_json(&json!({
                "ok": true,
                "already_migrated": true,
                "switched": false,
                "layout": ServiceLayout::SingleHostAppV1.as_str(),
                "generation": current_gen,
                "app_bundle": paths.stable_app_bundle,
            }))?;
            Ok(Some(ExitCode::SUCCESS))
        }
        Some(ServiceLayout::SplitCandidateV1) => Ok(None),
        None => Err(
            "host migrate --execute --app refused: unknown or unsupported service layout"
                .to_owned(),
        ),
    }
}

pub(super) fn execute_host_migration(
    paths: &ServicePaths,
    force_tcc: bool,
    app: bool,
    inject: Option<FailureCheckpoint>,
) -> Result<ExitCode, String> {
    let lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    app_tx::recover_unfinished_app_transaction_if_needed(
        paths,
        &lease,
        &app_tx::RealAppTransactionOps,
    )?;
    crate::qualification::ensure_generation_change_allowed_in(
        &paths.config_dir,
        &crate::qualification::generation_trigger("host_migrate"),
    )?;
    if app
        && let Some(code) = execute_app_single_host_branch_with(
            paths,
            &lease,
            &app_tx::RealAppTransactionOps,
            |p| app_tx::first_grant::ensure_local_signing_identity(p).map(|_| ()),
        )?
    {
        return Ok(code);
    }
    let total_start = Instant::now();
    let mut phase_durations_ms: BTreeMap<String, u64> = BTreeMap::new();
    let elapsed_ms =
        |since: Instant| -> u64 { since.elapsed().as_millis().try_into().unwrap_or(u64::MAX) };

    let phase_start = Instant::now();
    let launchd = LaunchdProbeSnapshot::capture(paths);
    launchd.require_all_known()?;
    let config = load_read_only_config(paths);
    let tcc_snapshot = tcc_auth::collect_runtime_tcc_auth(&paths.config_dir, false);
    let preflight_health = fetch_health_payload(paths.port);
    let inventory = capture_live_preflight_with_health(
        paths,
        &launchd,
        config.as_ref(),
        &tcc_snapshot,
        preflight_health.as_ref(),
    );
    if !inventory.preflight_ok {
        return Err(format!(
            "host migration preflight blocked: {}",
            inventory.preflight_issues.join("; ")
        ));
    }
    let previous_generation = inventory
        .generation_ledger
        .current_generation
        .clone()
        .ok_or_else(|| "preflight inventory missing current generation".to_owned())?;
    let backup = capture_topology_backup(paths, &launchd, &previous_generation, false)?;
    if backup.link_prod_plist.is_some() && inventory.link_prod_plist.owned != Some(true) {
        return Err("existing link-prod plist is not owned by managed runtime".to_owned());
    }
    if backup.supervisor_plist.is_some() && inventory.supervisor_plist.owned != Some(true) {
        return Err("existing supervisor plist is not owned by herdr-mcp".to_owned());
    }
    let verified_split_payload = if app {
        let payload = resolve_split_app_source(paths, &previous_generation)?;
        app_tx::first_grant::ensure_local_signing_identity(paths)?;
        Some(payload)
    } else {
        None
    };
    let use_app_bundle = paths
        .config_dir
        .join("local-signing-identity.json")
        .exists();
    if should_pause_for_first_app_grant(use_app_bundle, || {
        crate::updater::is_confirmed_bridge_generation(&paths.config_dir)
    })? {
        return pause_for_first_app_grant(false);
    }
    let mut staged_app = if use_app_bundle {
        let (payload_path, expected_sha256) = match verified_split_payload.as_ref() {
            Some(payload) => (payload.path.as_path(), Some(payload.sha256.as_str())),
            None => (paths.source_binary.as_path(), None),
        };
        let staged_version = resolve_staged_app_version(
            paths,
            payload_path,
            preflight_health.as_ref(),
            env!("CARGO_PKG_VERSION"),
        );
        Some(app_tx::stage_app_bundle_update_with_expected_sha256(
            paths,
            payload_path,
            expected_sha256,
            &staged_version,
            &app_tx::RealAppTransactionOps,
        )?)
    } else {
        None
    };
    if let Some(staged) = staged_app.as_ref()
        && let Err(error) = app_tx::first_grant::require(
            paths,
            &previous_generation,
            staged,
            &app_tx::RealAppTransactionOps,
        )
    {
        staged_app.take().unwrap().cleanup();
        if error == tcc_auth::FIRST_APP_GRANT_REQUIRED {
            return pause_for_first_app_grant(app);
        }
        return Err(error);
    }
    let mut target_gen = if let Some(app) = staged_app.as_ref() {
        PreparedGeneration {
            generation_id: app.generation_id.clone(),
            sha256: app.verified.manifest_sha256.clone(),
            binary: app.executable_path().to_path_buf(),
        }
    } else {
        prepare_target_generation(paths)?
    };
    let target_layout = if use_app_bundle {
        ServiceLayout::SingleHostAppV1
    } else {
        ServiceLayout::SingleHostV1
    };
    phase_durations_ms.insert("inventory_and_stage".to_owned(), elapsed_ms(phase_start));

    let resume = migration_journal::inspect_resume_state(&paths.config_dir);
    let (migration_id, resumed_from_tcc) = match &resume.outcome {
        ResumeOutcome::AlreadyCommitted => {
            if let Some(app) = staged_app.take() {
                app.cleanup();
            }
            let id = resume
                .journal
                .as_ref()
                .map(|j| j.journal.migration_id.as_str())
                .unwrap_or("unknown");
            return Err(format!(
                "migration '{id}' is already committed; automatic four-process restore or re-migration is forbidden"
            ));
        }
        ResumeOutcome::AwaitingTccAuthorization => {
            let persisted = resume
                .journal
                .as_ref()
                .ok_or_else(|| "awaiting TCC journal missing payload".to_owned())?;
            if persisted.journal.target_generation != target_gen.generation_id {
                if let Some(app) = staged_app.take() {
                    app.cleanup();
                }
                return Err(format!(
                    "target generation changed since TCC pause (expected {}, got {})",
                    persisted.journal.target_generation, target_gen.generation_id
                ));
            }
            if let Some(expected_inv) = persisted.preflight_inventory.as_ref()
                && let Err(error) = verify_inventory_matches_backup(paths, &launchd, expected_inv)
            {
                if let Some(app) = staged_app.take() {
                    app.cleanup();
                }
                return Err(error);
            }
            (persisted.journal.migration_id.clone(), true)
        }
        ResumeOutcome::None | ResumeOutcome::RolledBack => {
            let opened = match executor::open_planned(
                &paths.config_dir,
                &lease,
                &target_gen.generation_id,
                &inventory,
                now_ms_u64(),
            ) {
                Ok(opened) => opened,
                Err(error) => {
                    if let Some(app) = staged_app.take() {
                        app.cleanup();
                    }
                    return Err(error);
                }
            };
            let id = opened.journal.migration_id.clone();
            executor::begin_step(
                &paths.config_dir,
                &lease,
                &id,
                MigrationStepKind::Inventory,
                None,
                now_ms_u64(),
            )?;
            executor::complete_step(
                &paths.config_dir,
                &lease,
                &id,
                MigrationStepKind::Inventory,
                Some("preflight_inventory_captured".to_owned()),
                now_ms_u64(),
            )?;
            emit_progress("inventory", &format!("opened journal {id}"));
            (id, false)
        }
        ResumeOutcome::Blocked { reason, detail, .. } => {
            if let Some(app) = staged_app.take() {
                app.cleanup();
            }
            return Err(format!(
                "existing migration journal is blocked ({reason}): {detail}"
            ));
        }
        other => {
            if let Some(app) = staged_app.take() {
                app.cleanup();
            }
            return Err(format!(
                "existing migration journal is in unexpected state {other:?}; resolve before running host migrate"
            ));
        }
    };

    let staged_plist_path = staged_plist_path_for(paths, &migration_id);
    let (staged_host_plist, mut staged_descriptor) =
        match build_host_plist(paths, &backup, &target_gen, target_layout) {
            Ok(built) => built,
            Err(error) => {
                if let Some(app) = staged_app.take() {
                    app.cleanup();
                }
                return Err(error);
            }
        };

    if !resumed_from_tcc {
        executor::begin_step(
            &paths.config_dir,
            &lease,
            &migration_id,
            MigrationStepKind::StageGeneration,
            None,
            now_ms_u64(),
        )?;
        if let Some(app) = staged_app.as_ref() {
            if let Err(error) = app_tx::archive_app_bundle_generation(
                paths,
                &target_gen.generation_id,
                &app.staging_bundle_path,
                &app.verified,
                &app.tx_id,
                &app_tx::RealAppTransactionOps,
            ) {
                if let Some(app) = staged_app.take() {
                    app.cleanup();
                }
                let _ = executor::fail_step(
                    &paths.config_dir,
                    &lease,
                    &migration_id,
                    MigrationStepKind::StageGeneration,
                    error.clone(),
                    now_ms_u64(),
                );
                return Err(error);
            }
            target_gen.binary = paths.generation_app_executable(&target_gen.generation_id);
            let staged_sha =
                bundle_manifest_sha256(&paths.generation_app_bundle(&target_gen.generation_id))?;
            if staged_sha != target_gen.sha256 {
                if let Some(app) = staged_app.take() {
                    app.cleanup();
                }
                let detail = "staged target app bundle checksum mismatch".to_owned();
                let _ = executor::fail_step(
                    &paths.config_dir,
                    &lease,
                    &migration_id,
                    MigrationStepKind::StageGeneration,
                    detail.clone(),
                    now_ms_u64(),
                );
                return Err(detail);
            }
        } else {
            let staged_sha = file_sha256(&target_gen.binary)?;
            if staged_sha != target_gen.sha256 {
                let detail = "staged target generation checksum mismatch".to_owned();
                let _ = executor::fail_step(
                    &paths.config_dir,
                    &lease,
                    &migration_id,
                    MigrationStepKind::StageGeneration,
                    detail.clone(),
                    now_ms_u64(),
                );
                return Err(detail);
            }
        }
        let store = StateStore::open_in_dir(&paths.config_dir, "state")?;
        store.stage_runtime_generation(
            &target_gen.generation_id,
            target_gen.binary.to_string_lossy().as_ref(),
            &target_gen.sha256,
            "host_migrate",
            now_ms_i64(),
        )?;
        executor::complete_step(
            &paths.config_dir,
            &lease,
            &migration_id,
            MigrationStepKind::StageGeneration,
            Some(format!("staged_generation={}", target_gen.generation_id)),
            now_ms_u64(),
        )?;
        emit_progress("staged", &target_gen.generation_id);

        executor::begin_step(
            &paths.config_dir,
            &lease,
            &migration_id,
            MigrationStepKind::StageHostService,
            None,
            now_ms_u64(),
        )?;
        atomic_write_fsynced(&staged_plist_path, &staged_host_plist, 0o600)?;
        let server_backup = Some(backup_bytes(paths, "migrate-server", &backup.server_plist)?);
        let link_backup = backup
            .link_prod_plist
            .as_deref()
            .map(|bytes| backup_bytes(paths, "migrate-link-prod", bytes))
            .transpose()?;
        let supervisor_backup = backup
            .supervisor_plist
            .as_deref()
            .map(|bytes| backup_bytes(paths, "migrate-supervisor", bytes))
            .transpose()?;
        executor::record_rollback_backups(
            &paths.config_dir,
            &lease,
            &migration_id,
            server_backup,
            link_backup,
            supervisor_backup,
            now_ms_u64(),
        )?;
        write_forward_archive(paths, &migration_id, &backup)?;
        if let Err(error) = check_injected_failure(inject, FailureCheckpoint::BeforeCutover) {
            if let Some(app) = staged_app.take() {
                app.cleanup();
            }
            let _ = remove_regular_file(&staged_plist_path);
            let _ = executor::fail_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::StageHostService,
                error.clone(),
                now_ms_u64(),
            );
            return Err(error);
        }
        executor::complete_step(
            &paths.config_dir,
            &lease,
            &migration_id,
            MigrationStepKind::StageHostService,
            Some(format!(
                "staged_{}_plist_and_backups",
                target_layout.as_str()
            )),
            now_ms_u64(),
        )?;
        emit_progress(
            "stage_host_service",
            "staged host plist and four-process backups",
        );
    } else {
        if staged_app.is_some() {
            target_gen.binary = paths.generation_app_executable(&target_gen.generation_id);
        }
        atomic_write_fsynced(&staged_plist_path, &staged_host_plist, 0o600)?;
    }

    // Step 3: TCC authorization checkpoint.
    let identity_probe_path = staged_app
        .as_ref()
        .map_or(target_gen.binary.as_path(), |app| app.executable_path());
    let candidate_identity = tcc_auth::inspect_runtime_code_identity(identity_probe_path);
    let gate = if use_app_bundle {
        TccUpdateGateDecision::Proceed
    } else {
        tcc_auth::evaluate_tcc_update_gate(
            true,
            force_tcc,
            false,
            &tcc_snapshot,
            &candidate_identity,
            env!("CARGO_PKG_VERSION"),
            "host-migrate",
            None,
            now_ms_u64(),
        )
    };
    match gate {
        TccUpdateGateDecision::Pause(pause_record) => {
            if let Some(app) = staged_app.take() {
                app.cleanup();
            }
            executor::pause_for_tcc(
                &paths.config_dir,
                &lease,
                &migration_id,
                pause_record.reason.clone(),
                now_ms_u64(),
            )?;
            let _ = remove_regular_file(&staged_plist_path);
            emit_progress("authorization_required", TCC_REAUTH_NEXT_STEP);
            print_json(&json!({
                "ok": false,
                "mode": "execute",
                "paused": true,
                "migration_id": migration_id,
                "reason": "tcc_authorization_required",
                "detail": pause_record.reason,
                "authorization_state": tcc_snapshot.authorization_state,
                "next_action": TCC_REAUTH_NEXT_STEP,
                "resume_command": "herdr-mcp host migrate --execute [--force]",
            }))?;
            return Ok(ExitCode::from(2));
        }
        TccUpdateGateDecision::Proceed => {
            executor::begin_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::VerifyTccAuthorization,
                None,
                now_ms_u64(),
            )?;
            executor::complete_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::VerifyTccAuthorization,
                Some("tcc_granted".to_owned()),
                now_ms_u64(),
            )?;
            emit_progress("authorization_verified", "tcc_granted");
        }
        TccUpdateGateDecision::ProceedForced { reason, .. } => {
            executor::begin_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::VerifyTccAuthorization,
                None,
                now_ms_u64(),
            )?;
            executor::complete_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::VerifyTccAuthorization,
                Some(format!("explicit_force_tcc_operator_ack:{reason}")),
                now_ms_u64(),
            )?;
            emit_progress("authorization_forced", &reason);
        }
    }

    if let Err(error) = verify_inventory_matches_backup(paths, &launchd, &inventory) {
        if let Some(app) = staged_app.take() {
            app.cleanup();
        }
        return Err(error);
    }

    let old_app_backup_path = staged_app
        .as_ref()
        .filter(|_| fs::symlink_metadata(&paths.stable_app_bundle).is_ok())
        .map(|app| app_tx::sibling_backup_path(paths, &app.tx_id));
    let old_app_hash =
        if staged_app.is_some() && fs::symlink_metadata(&paths.stable_app_bundle).is_ok() {
            Some(bundle_manifest_sha256(&paths.stable_app_bundle)?)
        } else {
            None
        };
    let prev_app_marker_bytes =
        read_optional_bounded(&app_tx::app_layout_marker_path(paths), 64 * 1024)?;
    let mut app_journal_state = staged_app.as_ref().map(|app| AppBundleJournalState {
        app_path: paths.stable_app_bundle.to_string_lossy().into_owned(),
        staging_path: Some(app.staging_bundle_path.to_string_lossy().into_owned()),
        backup_path: old_app_backup_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        old_bundle_sha256: old_app_hash.clone(),
        new_bundle_sha256: app.verified.manifest_sha256.clone(),
        old_generation_id: Some(backup.previous_generation.clone()),
        new_generation_id: target_gen.generation_id.clone(),
        signing_certificate_fingerprint: app.verified.identity.certificate_fingerprint.clone(),
        signing_designated_requirement: app.verified.identity.designated_requirement.clone(),
        rename_stage: AppBundleRenameStage::Staged,
        previous_owner_pid: launchd_service_pid(&paths.service_label),
        new_owner_pid: None,
        owner_launch_id: Some(paths.service_label.clone()),
    });
    if let Some(state) = app_journal_state.as_ref() {
        executor::update_app_bundle_state(
            &paths.config_dir,
            &lease,
            &migration_id,
            state.clone(),
            now_ms_u64(),
        )?;
    }

    // Steps 4 & 5: Cutover + post-cutover health proof + commit.
    let cutover_start = Instant::now();
    executor::begin_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::CutoverServices,
        Some("pre_cutover_four_process_backup".to_owned()),
        now_ms_u64(),
    )?;
    let mut progress = CutoverProgress::default();
    let commit_result: Result<(u64, Value), String> = (|| {
        if retire_health_watchdog_in_cutover_with(
            paths,
            launchd.health_watchdog_loaded,
            launchd_label_loaded_state,
            stop_launchd_job_and_wait,
        )? {
            progress.old_health_watchdog_stopped = true;
        }
        let mut captured_link_pid = None;
        if launchd.link_loaded == Some(true)
            || launchd_label_loaded_state(&launchd.link_prod_label) == Some(true)
        {
            captured_link_pid = stop_launchd_job_and_wait(&launchd.link_prod_label)?;
            progress.old_link_stopped = true;
        }
        if launchd.legacy_link_loaded == Some(true)
            || launchd_label_loaded_state(&launchd.legacy_link_label) == Some(true)
        {
            let legacy_pid = stop_launchd_job_and_wait(&launchd.legacy_link_label)?;
            captured_link_pid = captured_link_pid.or(legacy_pid);
            progress.old_legacy_link_stopped = true;
        }
        if launchd_label_loaded_state(&launchd.link_prod_label) != Some(false)
            || launchd_label_loaded_state(&launchd.legacy_link_label) != Some(false)
        {
            return Err("old Link job could not be proven absent".to_owned());
        }
        let proof = SplitLinkStopProof {
            captured_pid: captured_link_pid.and_then(|pid| u32::try_from(pid).ok()),
            pid_exited: true,
        };
        executor::record_split_link_stop_proof(
            &paths.config_dir,
            &lease,
            &migration_id,
            proof,
            now_ms_u64(),
        )?;
        emit_progress("old_link_stopped", &launchd.link_prod_label);
        check_injected_failure(inject, FailureCheckpoint::AfterOldLinkStop)?;

        if launchd.watchdog_loaded == Some(true) {
            stop_launchd_job_and_wait(&paths.watchdog_label)?;
            progress.old_watchdog_stopped = true;
        }
        if launchd.mcp_loaded == Some(true)
            || launchd_label_loaded_state(&paths.service_label) == Some(true)
        {
            stop_launchd_job_and_wait(&paths.service_label)?;
            progress.old_server_stopped = true;
        }
        emit_progress("old_server_stopped", &paths.service_label);
        check_injected_failure(inject, FailureCheckpoint::AfterOldServerStop)?;

        if launchd.supervisor_loaded == Some(true)
            || launchd_label_loaded_state(&launchd.supervisor_label) == Some(true)
        {
            stop_launchd_job_and_wait(&launchd.supervisor_label)?;
            progress.old_supervisor_stopped = true;
        }
        emit_progress("old_supervisor_stopped", &launchd.supervisor_label);
        check_injected_failure(inject, FailureCheckpoint::AfterOldSupervisorStop)?;

        if let Some(state) = app_journal_state.as_mut() {
            state.rename_stage = AppBundleRenameStage::OldHostStopped;
            executor::update_app_bundle_state(
                &paths.config_dir,
                &lease,
                &migration_id,
                state.clone(),
                now_ms_u64(),
            )?;
        }

        if let Some(app) = staged_app.as_ref() {
            if let Some(backup_path) = old_app_backup_path.as_ref() {
                fs::rename(&paths.stable_app_bundle, backup_path).map_err(|error| {
                    format!("cannot move existing stable app bundle to backup: {error}")
                })?;
                sync_dir(&paths.applications_dir)?;
                progress.old_app_moved_to_backup = true;
                if let Some(state) = app_journal_state.as_mut() {
                    state.rename_stage = AppBundleRenameStage::OldMovedToBackup;
                    executor::update_app_bundle_state(
                        &paths.config_dir,
                        &lease,
                        &migration_id,
                        state.clone(),
                        now_ms_u64(),
                    )?;
                }
            }
            fs::rename(&app.staging_bundle_path, &paths.stable_app_bundle).map_err(|error| {
                format!("cannot rename staged app bundle to stable path: {error}")
            })?;
            sync_dir(&paths.applications_dir)?;
            progress.new_app_moved_to_stable = true;
            if let Some(state) = app_journal_state.as_mut() {
                state.rename_stage = AppBundleRenameStage::NewMovedToStable;
                executor::update_app_bundle_state(
                    &paths.config_dir,
                    &lease,
                    &migration_id,
                    state.clone(),
                    now_ms_u64(),
                )?;
            }
        }

        progress.plist_or_current_mutated = true;
        if backup.watchdog_plist.is_some() {
            remove_regular_file(&paths.watchdog_plist)?;
        }
        if backup.health_watchdog_plist.is_some() {
            remove_regular_file(&paths.health_watchdog_plist)?;
        }
        atomic_write_fsynced(&paths.plist, &staged_host_plist, 0o600)?;
        switch_current(paths, &target_gen)?;
        if let Some(app) = staged_app.as_ref() {
            let marker = app_tx::layout_marker_from_verified(
                paths,
                &target_gen.generation_id,
                &app.verified,
            );
            let mut marker_bytes = serde_json::to_vec_pretty(&marker)
                .map_err(|error| format!("cannot encode app-layout.json: {error}"))?;
            marker_bytes.push(b'\n');
            atomic_write_fsynced(&app_tx::app_layout_marker_path(paths), &marker_bytes, 0o600)?;
            let validated = describe_service(Some(&staged_host_plist), paths)?;
            if validated.kind != ServiceKind::Rust
                || validated.layout != Some(ServiceLayout::SingleHostAppV1)
            {
                return Err("migrated host plist failed single_host_app_v1 validation".to_owned());
            }
            staged_descriptor = Some(validated);
            if let Some(state) = app_journal_state.as_mut() {
                state.rename_stage = AppBundleRenameStage::PlistAndCurrentUpdated;
                executor::update_app_bundle_state(
                    &paths.config_dir,
                    &lease,
                    &migration_id,
                    state.clone(),
                    now_ms_u64(),
                )?;
            }
        }
        check_injected_failure(inject, FailureCheckpoint::AfterPlistAndCurrentSwitch)?;

        emit_progress("single_host_starting", &paths.service_label);
        progress.host_bootstrapped = true;
        bootstrap_with_retry(&paths.plist, &paths.service_label)?;
        if let Some(state) = app_journal_state.as_mut() {
            state.rename_stage = AppBundleRenameStage::Bootstrapped;
            executor::update_app_bundle_state(
                &paths.config_dir,
                &lease,
                &migration_id,
                state.clone(),
                now_ms_u64(),
            )?;
        }
        check_injected_failure(inject, FailureCheckpoint::AfterHostBootstrapBeforeHealth)?;

        executor::complete_step(
            &paths.config_dir,
            &lease,
            &migration_id,
            MigrationStepKind::CutoverServices,
            Some("single_host_bootstrapped".to_owned()),
            now_ms_u64(),
        )?;
        executor::begin_step(
            &paths.config_dir,
            &lease,
            &migration_id,
            MigrationStepKind::VerifyPostCutover,
            Some("verify_single_host_ready".to_owned()),
            now_ms_u64(),
        )?;

        let active_descriptor = staged_descriptor
            .as_ref()
            .ok_or_else(|| "single-host descriptor missing after cutover".to_owned())?;
        if let Some(app) = staged_app.as_ref() {
            verify_app_bundle(
                &paths.stable_app_bundle,
                &app.verified.identity,
                Some(&app.verified.manifest_sha256),
                Some(&app.verified.executable_sha256),
            )?;
        }
        wait_for_service_health(active_descriptor, paths.port, &paths.service_label)?;
        if !mcp_discover_once(active_descriptor, paths.port) {
            return Err("single-host MCP discover probe failed".to_owned());
        }
        for label in [
            &paths.watchdog_label,
            &paths.health_watchdog_label,
            &launchd.link_prod_label,
            &launchd.legacy_link_label,
            &launchd.supervisor_label,
        ] {
            if launchd_label_loaded_state(label) != Some(false) {
                return Err(format!("sidecar {label} reappeared after single-host boot"));
            }
        }
        let resolved_gen = current_target(paths)?
            .as_deref()
            .and_then(generation_id_from_target)
            .map(str::to_owned);
        if resolved_gen.as_deref() != Some(target_gen.generation_id.as_str()) {
            return Err("runtime/current does not point to target generation".to_owned());
        }
        let host_pid = launchd_service_pid(&paths.service_label)
            .ok_or_else(|| "single-host PID missing after health check".to_owned())?;
        let health = fetch_health_payload(paths.port)
            .ok_or_else(|| "single-host /health unreadable after verification".to_owned())?;

        check_injected_failure(inject, FailureCheckpoint::BeforeJournalCommit)?;

        commit_migration_generation_transition(
            &paths.config_dir,
            &backup.previous_generation,
            &target_gen.generation_id,
            staged_app.as_ref(),
            verified_split_payload.is_some(),
            &health,
            crate::runtime_meta::compiled_source_commit(),
        )?;
        if let Some(state) = app_journal_state.as_mut() {
            state.new_owner_pid = Some(host_pid);
            state.rename_stage = AppBundleRenameStage::Committed;
            executor::update_app_bundle_state(
                &paths.config_dir,
                &lease,
                &migration_id,
                state.clone(),
                now_ms_u64(),
            )?;
        }
        executor::complete_step(
            &paths.config_dir,
            &lease,
            &migration_id,
            MigrationStepKind::VerifyPostCutover,
            Some("single_host_committed".to_owned()),
            now_ms_u64(),
        )?;
        Ok((host_pid, health))
    })();

    let (host_pid, health) = match commit_result {
        Ok(ok) => {
            phase_durations_ms.insert("cutover_and_commit".to_owned(), elapsed_ms(cutover_start));
            emit_progress("single_host_ready", &format!("pid={}", ok.0));
            ok
        }
        Err(error) => {
            let abort_start = Instant::now();
            let abort_res = abort_before_commit(
                paths,
                &lease,
                &migration_id,
                &launchd,
                &backup,
                &progress,
                staged_app.as_ref(),
                old_app_backup_path.as_deref(),
                prev_app_marker_bytes.as_deref(),
                app_journal_state.as_mut(),
                &error,
            );
            phase_durations_ms.insert("pre_commit_abort".to_owned(), elapsed_ms(abort_start));
            let plist_hashes_after = collect_plist_hashes_after(paths, &launchd);
            let _ = write_evidence(
                paths,
                &migration_id,
                &json!({
                    "schema_version": 1,
                    "migration_id": migration_id,
                    "state": if abort_res.is_ok() { "rolled_back" } else { "rolling_back" },
                    "cutover_committed": false,
                    "abort_reason": error,
                    "abort_succeeded": abort_res.is_ok(),
                    "abort_error": abort_res.as_ref().err(),
                    "broker_retirement_state": BROKER_RETENTION_STATE,
                    "plist_hashes_before": backup.plist_hashes_before,
                    "plist_hashes_after": plist_hashes_after,
                    "phase_durations_ms": phase_durations_ms,
                }),
            );
            return match abort_res {
                Ok(()) => Err(format!(
                    "host migration aborted before commit and restored exact four-process layout: {error}"
                )),
                Err(abort_err) => Err(format!(
                    "host migration failed ({error}) and pre-commit abort encountered error: {abort_err}"
                )),
            };
        }
    };

    // Step 6: Post-commit cleanup. Committed migrations NEVER auto-restore.
    let cleanup_start = Instant::now();
    let cleanup_res = run_post_commit_cleanup(
        paths,
        &launchd,
        &migration_id,
        &staged_plist_path,
        old_app_backup_path.as_deref(),
        inject,
    );
    phase_durations_ms.insert("post_commit_cleanup".to_owned(), elapsed_ms(cleanup_start));
    phase_durations_ms.insert("total".to_owned(), elapsed_ms(total_start));
    let plist_hashes_after = collect_plist_hashes_after(paths, &launchd);
    let journal_after = migration_journal::inspect_resume_state(&paths.config_dir)
        .journal
        .map(|p| p.journal);

    let evidence = json!({
        "schema_version": 1,
        "migration_id": migration_id,
        "state": "committed",
        "cutover_committed": true,
        "legacy_four_process_restore_allowed": false,
        "host_pid": host_pid,
        "active_generation": target_gen.generation_id,
        "previous_generation": backup.previous_generation,
        "broker_retirement_state": BROKER_RETENTION_STATE,
        "plist_hashes_before": backup.plist_hashes_before,
        "plist_hashes_after": plist_hashes_after,
        "phase_durations_ms": phase_durations_ms,
        "rollback_backups": journal_after
            .as_ref()
            .map(|j| public_rollback_backups(paths, &j.rollback)),
        "single_host_health": health.get("single_host"),
        "post_commit_cleanup_ok": cleanup_res.is_ok(),
        "post_commit_cleanup_error": cleanup_res.as_ref().err(),
    });
    let evidence_path = write_evidence(paths, &migration_id, &evidence)?;

    if let Err(cleanup_error) = cleanup_res {
        return Err(format!(
            "migration already committed; automatic four-process restore is forbidden; post-commit cleanup needs attention ({cleanup_error}); evidence={}",
            evidence_path.display()
        ));
    }

    emit_progress(
        "rollback_evidence_available",
        &format!("evidence={}", evidence_path.display()),
    );
    print_json(&json!({
        "ok": true,
        "mode": "execute",
        "migration_id": migration_id,
        "cutover_committed": true,
        "host_pid": host_pid,
        "active_generation": target_gen.generation_id,
        "previous_generation": backup.previous_generation,
        "broker_retirement_state": BROKER_RETENTION_STATE,
        "evidence_path": evidence_path.to_string_lossy(),
        "phase_durations_ms": evidence["phase_durations_ms"],
    }))?;
    Ok(ExitCode::SUCCESS)
}

fn read_archive_artifact(
    archive: &Path,
    file_name: &str,
    expected_sha256: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let bytes = read_optional_bounded(&archive.join(file_name), 256 * 1024)?;
    let actual = bytes.as_deref().map(sha256_hex);
    if actual.as_deref() != expected_sha256 {
        return Err(format!(
            "archived {file_name} hash does not match the forward migration journal"
        ));
    }
    Ok(bytes)
}

fn archived_loaded_state(present: bool, loaded: Option<bool>, name: &str) -> Result<bool, String> {
    if present && loaded.is_none() {
        return Err(format!(
            "forward migration journal has unknown loaded state for {name}"
        ));
    }
    Ok(present && loaded == Some(true))
}

fn load_forward_split_backup(
    paths: &ServicePaths,
    forward: &migration_journal::PersistedMigrationJournal,
) -> Result<TopologyBackup, String> {
    let inventory = forward
        .preflight_inventory
        .as_ref()
        .ok_or_else(|| "forward migration journal is missing its preflight inventory".to_owned())?;
    let journal = &forward.journal;
    let previous_generation = journal.rollback.previous_generation.clone();
    if inventory.generation_ledger.current_generation.as_deref() != Some(&previous_generation) {
        return Err("forward migration journal generation does not match its inventory".to_owned());
    }
    let archive = migration_archive_dir(paths, &journal.migration_id);
    let server_plist = read_archive_artifact(
        &archive,
        "server.plist",
        inventory.server_plist.sha256.as_deref(),
    )?
    .ok_or_else(|| "forward migration archive is missing server.plist".to_owned())?;
    let watchdog_plist = read_archive_artifact(
        &archive,
        "watchdog.plist",
        inventory.watchdog_plist.sha256.as_deref(),
    )?;
    let (health_watchdog_plist, health_watchdog_was_loaded) = if let Some(hw_inv) =
        inventory.health_watchdog_plist.as_ref()
    {
        let plist =
            read_archive_artifact(&archive, "health-watchdog.plist", hw_inv.sha256.as_deref())?;
        let was_loaded = archived_loaded_state(plist.is_some(), hw_inv.loaded, "health-watchdog")?;
        (plist, was_loaded)
    } else {
        (None, false)
    };
    let link_prod_plist = read_archive_artifact(
        &archive,
        "link-prod.plist",
        inventory.link_prod_plist.sha256.as_deref(),
    )?;
    let legacy_link_plist = read_archive_artifact(
        &archive,
        "legacy-link.plist",
        inventory.legacy_link_plist.sha256.as_deref(),
    )?;
    let supervisor_plist = read_archive_artifact(
        &archive,
        "supervisor.plist",
        inventory.supervisor_plist.sha256.as_deref(),
    )?;
    let server_descriptor = describe_service(Some(&server_plist), paths)?;
    if server_descriptor.kind != ServiceKind::Rust
        || server_descriptor.layout != Some(ServiceLayout::SplitCandidateV1)
    {
        return Err("forward migration server backup is not a split Rust candidate".to_owned());
    }
    let server_was_loaded = archived_loaded_state(true, inventory.server_plist.loaded, "server")?;
    let watchdog_was_loaded = archived_loaded_state(
        watchdog_plist.is_some(),
        inventory.watchdog_plist.loaded,
        "watchdog",
    )?;
    let link_prod_was_loaded = archived_loaded_state(
        link_prod_plist.is_some(),
        inventory.link_prod_plist.loaded,
        "link-prod",
    )?;
    let legacy_link_was_loaded = archived_loaded_state(
        legacy_link_plist.is_some(),
        inventory.legacy_link_plist.loaded,
        "legacy link",
    )?;
    let supervisor_was_loaded = archived_loaded_state(
        supervisor_plist.is_some(),
        inventory.supervisor_plist.loaded,
        "supervisor",
    )?;
    if link_prod_was_loaded && legacy_link_was_loaded {
        return Err("forward migration inventory contains two loaded Link owners".to_owned());
    }

    let mut runtime_control_files = Vec::new();
    for file in &inventory.runtime_control_files {
        if let Some(bytes) =
            read_archive_artifact(&archive, &file.file_name, file.sha256.as_deref())?
        {
            runtime_control_files.push((file.file_name.clone(), bytes));
        }
    }
    let mut plist_hashes_before = BTreeMap::new();
    for (key, bytes) in [
        ("server", Some(server_plist.as_slice())),
        ("watchdog", watchdog_plist.as_deref()),
        ("health_watchdog", health_watchdog_plist.as_deref()),
        ("link_prod", link_prod_plist.as_deref()),
        ("legacy_link", legacy_link_plist.as_deref()),
        ("supervisor", supervisor_plist.as_deref()),
    ] {
        plist_hashes_before.insert(key.to_owned(), bytes.map(sha256_hex));
    }
    Ok(TopologyBackup {
        server_plist,
        server_was_loaded,
        server_descriptor,
        watchdog_plist,
        watchdog_was_loaded,
        health_watchdog_plist,
        health_watchdog_was_loaded,
        link_prod_plist,
        link_prod_was_loaded,
        legacy_link_plist,
        legacy_link_was_loaded,
        supervisor_plist,
        supervisor_was_loaded,
        previous_current: Some(PathBuf::from("generations").join(&previous_generation)),
        previous_generation,
        runtime_control_files,
        plist_hashes_before,
    })
}

fn optional_file_sha256(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => file_sha256(path).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

fn verify_broker_compatibility_unchanged(
    paths: &ServicePaths,
    inventory: &preflight::PreflightInventory,
) -> Result<(), String> {
    let broker = crate::tcc_broker::broker_path(&paths.config_dir);
    let metadata = crate::tcc_broker::broker_metadata_path(&paths.config_dir);
    if optional_file_sha256(&broker)?.as_deref() != inventory.broker.binary_sha256.as_deref() {
        return Err("TCC broker binary changed since the forward migration".to_owned());
    }
    let metadata_sha = optional_file_sha256(&metadata)?;
    if metadata_sha.as_deref() != inventory.broker.metadata_sha256.as_deref() {
        return Err("TCC broker metadata changed since the forward migration".to_owned());
    }
    Ok(())
}

fn redacted_tcc_evidence(snapshot: &crate::tcc_auth::RuntimeTccAuthSnapshot) -> Value {
    json!({
        "authorization_state": snapshot.authorization_state,
        "ready": snapshot.ready,
        "probe": snapshot.probe,
    })
}

fn redact_evidence_paths(paths: &ServicePaths, text: &str) -> String {
    text.replace(&paths.home.to_string_lossy().into_owned(), "<home>")
        .replace(&paths.config_dir.to_string_lossy().into_owned(), "<config>")
}

fn reverse_evidence_checklist() -> Value {
    json!([
        {"item":"owner online; run from an independent terminal, never herdr_exec or a launchd one-shot submission","status":"implementation_only_not_executed"},
        {"item":"capture read-only service status, doctor JSON, launchd state, generation target, Link status, and TCC status","status":"implementation_only_not_executed"},
        {"item":"confirm reverse command and stop conditions with the owner before mutation","status":"implementation_only_not_executed"},
        {"item":"stop the single host before any external Link may start; verify at most one Edge owner","status":"implementation_only_not_executed"},
        {"item":"restore archived split artifacts, verify byte identity and split health, then commit the reverse journal","status":"implementation_only_not_executed"},
        {"item":"warn that TCC reauthorization may be required and verify permissions after reverse","status":"implementation_only_not_executed"}
    ])
}

fn write_reverse_failure_evidence(
    paths: &ServicePaths,
    migration_id: &str,
    forward_migration_id: &str,
    reason: &str,
    recovery: &Result<(), String>,
    phase_durations_ms: &BTreeMap<String, u64>,
) {
    let _ = write_evidence(
        paths,
        migration_id,
        &json!({
            "schema_version": 1,
            "migration_id": migration_id,
            "forward_migration_id": forward_migration_id,
            "mode": "post_commit_reverse",
            "state": if recovery.is_ok() { "rolled_back" } else { "rolling_back" },
            "cutover_committed": false,
            "reverse_reason": redact_evidence_paths(paths, reason),
            "single_host_restore_succeeded": recovery.is_ok(),
            "single_host_restore_error": recovery
                .as_ref()
                .err()
                .map(|error| redact_evidence_paths(paths, error)),
            "broker_retirement_state": BROKER_RETENTION_STATE,
            "production_drill_checklist": reverse_evidence_checklist(),
            "phase_durations_ms": phase_durations_ms,
        }),
    );
}

fn recover_failed_reverse(
    paths: &ServicePaths,
    lease: &ServiceMutationLease,
    migration_id: &str,
    launchd: &LaunchdProbeSnapshot,
    host_backup: &TopologyBackup,
    reason: &str,
) -> Result<(), String> {
    emit_progress("reverse_restore_single_host", reason);
    executor::begin_pre_commit_abort(
        &paths.config_dir,
        lease,
        migration_id,
        reason.to_owned(),
        now_ms_u64(),
    )?;
    stop_split_topology(paths, launchd)?;
    restore_topology_backup(paths, launchd, host_backup)?;
    verify_topology_matches_backup(paths, launchd, host_backup)?;
    executor::complete_pre_commit_abort(
        &paths.config_dir,
        lease,
        migration_id,
        "restored exact single-host state after failed reverse migration".to_owned(),
        now_ms_u64(),
    )?;
    emit_progress(
        "reverse_restore_single_host_complete",
        "single-host layout restored byte-for-byte",
    );
    Ok(())
}

pub(super) fn execute_reverse_migration(
    paths: &ServicePaths,
    inject: Option<FailureCheckpoint>,
) -> Result<ExitCode, String> {
    let lease = ServiceMutationLease::acquire(&paths.config_dir)?;
    app_tx::recover_unfinished_app_transaction_if_needed(
        paths,
        &lease,
        &app_tx::RealAppTransactionOps,
    )?;
    crate::qualification::ensure_generation_change_allowed_in(
        &paths.config_dir,
        &crate::qualification::generation_trigger("host_reverse_migration"),
    )?;
    let total_start = Instant::now();
    let mut phase_durations_ms: BTreeMap<String, u64> = BTreeMap::new();
    let elapsed_ms =
        |since: Instant| -> u64 { since.elapsed().as_millis().try_into().unwrap_or(u64::MAX) };

    let phase_start = Instant::now();
    let forward = executor::latest_macos_forward_cutover(&paths.config_dir)?
        .ok_or_else(|| "no committed macOS split-to-single-host migration to reverse".to_owned())?;
    let launchd = LaunchdProbeSnapshot::capture(paths);
    launchd.require_all_known()?;
    let forward_id = forward.journal.migration_id.clone();
    let forward_inventory = forward
        .preflight_inventory
        .clone()
        .ok_or_else(|| "forward migration journal is missing its preflight inventory".to_owned())?;
    let split_backup = load_forward_split_backup(paths, &forward)?;
    let target_generation = forward.journal.rollback.previous_generation.clone();
    let target_binary = paths
        .generations_dir
        .join(&target_generation)
        .join("herdr-mcp");
    let target_sha = file_sha256(&target_binary)?;
    if Some(target_sha.as_str())
        != forward_inventory
            .generation_ledger
            .ledger_active_sha256
            .as_deref()
    {
        return Err(
            "split recovery generation content no longer matches the forward inventory".to_owned(),
        );
    }

    let current_target_value = current_target(paths)?
        .ok_or_else(|| "runtime/current is missing before reverse migration".to_owned())?;
    let current_generation = generation_id_from_target(&current_target_value)
        .map(str::to_owned)
        .ok_or_else(|| "runtime/current does not point at a managed generation".to_owned())?;
    let host_backup = capture_topology_backup(paths, &launchd, &current_generation, true)?;
    if host_backup.server_was_loaded {
        wait_for_service_health(
            &host_backup.server_descriptor,
            paths.port,
            &paths.service_label,
        )?;
    }
    for (label, loaded, present) in [
        (
            launchd.link_prod_label.as_str(),
            launchd.link_loaded,
            host_backup.link_prod_plist.is_some(),
        ),
        (
            launchd.legacy_link_label.as_str(),
            launchd.legacy_link_loaded,
            host_backup.legacy_link_plist.is_some(),
        ),
        (
            launchd.supervisor_label.as_str(),
            launchd.supervisor_loaded,
            host_backup.supervisor_plist.is_some(),
        ),
    ] {
        if loaded != Some(false) || present {
            return Err(format!(
                "sidecar {label} reappeared in single-host mode; reverse migration refuses foreign ownership"
            ));
        }
    }
    for file_name in ["runtime-control-prod.json", "runtime-status-prod.json"] {
        if read_optional_bounded(&paths.config_dir.join(file_name), 256 * 1024)?.is_some() {
            return Err(format!(
                "{file_name} remains in single-host mode; resolve post-commit cleanup before reverse"
            ));
        }
    }
    verify_broker_compatibility_unchanged(paths, &forward_inventory)?;
    if let Some(expected_device) = forward_inventory.link_prod_plist.device_id.as_deref() {
        let configured = load_read_only_config(paths).and_then(|config| config.edge_device_id);
        if configured.as_deref() != Some(expected_device) {
            return Err(
                "enrollment changed since forward cutover; refusing to restore a stale split Link"
                    .to_owned(),
            );
        }
    }
    let tcc_before = tcc_auth::collect_runtime_tcc_auth(&paths.config_dir, false);
    phase_durations_ms.insert("reverse_preflight".to_owned(), elapsed_ms(phase_start));

    let opened =
        executor::open_macos_reverse(&lease, &target_generation, current_generation.clone())?;
    let migration_id = opened.journal.migration_id.clone();
    executor::begin_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::Inventory,
        None,
        now_ms_u64(),
    )?;
    executor::complete_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::Inventory,
        Some(format!("forward_migration={forward_id}")),
        now_ms_u64(),
    )?;
    executor::begin_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::StageGeneration,
        None,
        now_ms_u64(),
    )?;
    executor::complete_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::StageGeneration,
        Some(format!("validated_generation={target_generation}")),
        now_ms_u64(),
    )?;
    executor::begin_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::StageHostService,
        None,
        now_ms_u64(),
    )?;
    let host_server_backup = backup_bytes(paths, "reverse-host", &host_backup.server_plist)?;
    executor::record_rollback_backups(
        &paths.config_dir,
        &lease,
        &migration_id,
        Some(host_server_backup),
        None,
        None,
        now_ms_u64(),
    )?;
    executor::complete_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::StageHostService,
        Some("single_host_recovery_backup_recorded".to_owned()),
        now_ms_u64(),
    )?;

    emit_progress("tcc_reauthorization_warning", TCC_REVERSE_WARNING);
    executor::begin_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::VerifyTccAuthorization,
        None,
        now_ms_u64(),
    )?;
    executor::complete_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::VerifyTccAuthorization,
        Some("reverse_tcc_reauthorization_warning_recorded".to_owned()),
        now_ms_u64(),
    )?;

    let cutover_start = Instant::now();
    executor::begin_step(
        &paths.config_dir,
        &lease,
        &migration_id,
        MigrationStepKind::CutoverServices,
        Some("single_host_recovery_backup".to_owned()),
        now_ms_u64(),
    )?;
    let reverse_result: Result<(Option<u64>, crate::tcc_auth::RuntimeTccAuthSnapshot), String> =
        (|| {
            let mut host_pid = None;
            if host_backup.server_was_loaded
                || launchd_label_loaded_state(&paths.service_label) == Some(true)
            {
                host_pid = stop_launchd_job_and_wait(&paths.service_label)?;
            }
            emit_progress("single_host_stopped", &paths.service_label);
            restore_topology_backup(paths, &launchd, &split_backup)?;
            emit_progress("split_topology_started", &launchd.link_prod_label);
            check_injected_failure(inject, FailureCheckpoint::ReverseAfterSplitLinkStart)?;
            executor::complete_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::CutoverServices,
                Some("split_topology_started".to_owned()),
                now_ms_u64(),
            )?;
            executor::begin_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::VerifyPostCutover,
                Some("verify_split_topology".to_owned()),
                now_ms_u64(),
            )?;
            verify_topology_matches_backup(paths, &launchd, &split_backup)?;
            if split_backup.server_was_loaded
                && !mcp_discover_once(&split_backup.server_descriptor, paths.port)
            {
                return Err("restored split MCP discover probe failed".to_owned());
            }
            let tcc_after = tcc_auth::collect_runtime_tcc_auth(&paths.config_dir, false);
            if !tcc_after.ready {
                emit_progress("authorization_required", TCC_REAUTH_NEXT_STEP);
            }
            executor::complete_step(
                &paths.config_dir,
                &lease,
                &migration_id,
                MigrationStepKind::VerifyPostCutover,
                Some(format!(
                    "split_topology_verified;tcc_state={}",
                    tcc_after.authorization_state.as_str()
                )),
                now_ms_u64(),
            )?;
            Ok((host_pid, tcc_after))
        })();

    let (host_pid, tcc_after) = match reverse_result {
        Ok(ok) => {
            phase_durations_ms.insert(
                "reverse_cutover_and_commit".to_owned(),
                elapsed_ms(cutover_start),
            );
            ok
        }
        Err(error) => {
            let recovery = recover_failed_reverse(
                paths,
                &lease,
                &migration_id,
                &launchd,
                &host_backup,
                &error,
            );
            write_reverse_failure_evidence(
                paths,
                &migration_id,
                &forward_id,
                &error,
                &recovery,
                &phase_durations_ms,
            );
            return match recovery {
                Ok(()) => Err(format!(
                    "reverse migration failed before commit and restored exact single-host state: {error}"
                )),
                Err(recovery_error) => Err(format!(
                    "reverse migration failed ({error}) and single-host recovery also failed: {recovery_error}"
                )),
            };
        }
    };

    phase_durations_ms.insert("total".to_owned(), elapsed_ms(total_start));
    let plist_hashes_after = collect_plist_hashes_after(paths, &launchd);
    let byte_identical = plist_hashes_after == split_backup.plist_hashes_before;
    let evidence = json!({
        "schema_version": 1,
        "migration_id": migration_id,
        "forward_migration_id": forward_id,
        "mode": "post_commit_reverse",
        "state": "committed",
        "cutover_committed": true,
        "explicit_operator_intent": "herdr-mcp host migrate --restore-split",
        "stopped_single_host_pid": host_pid,
        "active_generation": target_generation,
        "previous_single_host_generation": current_generation,
        "broker_retirement_state": BROKER_RETENTION_STATE,
        "byte_identical_plists": byte_identical,
        "split_plist_hashes_expected": split_backup.plist_hashes_before,
        "plist_hashes_after": plist_hashes_after,
        "tcc_reauthorization_warning": TCC_REVERSE_WARNING,
        "tcc_before": redacted_tcc_evidence(&tcc_before),
        "tcc_after": redacted_tcc_evidence(&tcc_after),
        "tcc_reauthorization_required_after": !tcc_after.ready,
        "production_drill_checklist": reverse_evidence_checklist(),
        "phase_durations_ms": phase_durations_ms,
    });
    let evidence_path = write_evidence(paths, &migration_id, &evidence)?;
    emit_progress(
        "reverse_evidence_available",
        &format!("evidence={}", evidence_path.display()),
    );
    print_json(&json!({
        "ok": true,
        "mode": "post_commit_reverse",
        "migration_id": migration_id,
        "forward_migration_id": forward_id,
        "cutover_committed": true,
        "active_generation": target_generation,
        "byte_identical_plists": byte_identical,
        "tcc_authorization_state": tcc_after.authorization_state,
        "tcc_reauthorization_required_after": !tcc_after.ready,
        "evidence_path": evidence_path.to_string_lossy(),
    }))?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::tests::{FakeEdgeSessions, spawn_counted_fake_edge};
    use crate::link::handover::LegacyLinkHandoverProbe;
    use crate::single_host::{HostOwnerMode, MigrationJournalState, MigrationStepStatus};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug, PartialEq, Eq)]
    struct FixtureSnapshot {
        server_plist: Vec<u8>,
        link_prod_plist: Vec<u8>,
        supervisor_plist: Vec<u8>,
        current_target: PathBuf,
        control_prod: Vec<u8>,
        status_prod: Vec<u8>,
        broker_bin: Vec<u8>,
        broker_meta: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct SingleHostSnapshot {
        server_plist: Vec<u8>,
        current_target: PathBuf,
        control_base: Option<Vec<u8>>,
        status_base: Option<Vec<u8>>,
        broker_bin: Vec<u8>,
        broker_meta: Vec<u8>,
    }

    struct FixtureCleanup {
        root: PathBuf,
        labels: Vec<String>,
    }

    impl Drop for FixtureCleanup {
        fn drop(&mut self) {
            for label in &self.labels {
                let _ = stop_launchd_job_and_wait(label);
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// A killed or aborted fixture test process cannot run its Drop cleanup,
    /// leaving `dev.herdr-mcp.p14f-<pid>-<seq>.*` jobs that keep respawning
    /// fixture binaries under /tmp. The instance label carries the owning test
    /// process PID, so a later fixture start reaps every p14f job whose owner
    /// is dead. Never touches labels outside the p14f- namespace.
    fn reap_stale_p14f_launchd_jobs() {
        let Ok(output) = Command::new("/bin/launchctl").arg("list").output() else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            let Some(label) = line.split_whitespace().nth(2) else {
                continue;
            };
            let alive = |pid: u32| pid == std::process::id() || owner_alive(pid);
            if stale_p14f_owner_pid(label, alive).is_none() {
                continue;
            }
            // Only the stale fixture job is removed, by bootout of its exact
            // label. No signal is ever sent to a PID: a PID read before bootout
            // may be reused, so killing it could hit an unrelated process. If
            // bootout fails or the label survives, log it and leave the job
            // alone; the starting fixture picks a collision-free ephemeral port.
            if let Err(error) = stop_launchd_job_and_wait(label) {
                eprintln!("p14f reaper: skip stale launchd job {label}: {error}");
            }
        }
    }

    /// `Some(owner_pid)` when `label` is a fixture-scoped
    /// `dev.herdr-mcp.p14f-<pid>-<seq>.<kind>` label whose owning test process is
    /// dead. Anything outside that namespace (the production `dev.herdr-mcp.*`
    /// jobs, `dev.herdr.headless-server`, other `dev.herdr-mcp.p14fx-*` labels,
    /// live owners, malformed pid/seq) never matches.
    fn stale_p14f_owner_pid(label: &str, owner_alive: impl Fn(u32) -> bool) -> Option<u32> {
        let pattern = regex::Regex::new(
            r"^dev\.herdr-mcp\.p14f-(\d+)-\d+\.(server|watchdog|health-watchdog|link|link-prod|herdr-supervisor)$",
        )
        .ok()?;
        let caps = pattern.captures(label)?;
        let owner_pid: u32 = caps[1].parse().ok().filter(|pid| *pid > 0)?;
        if owner_alive(owner_pid) {
            return None;
        }
        Some(owner_pid)
    }

    fn owner_alive(pid: u32) -> bool {
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[test]
    fn p14f_reaper_matches_jobs_whose_owner_is_dead() {
        for label in [
            "dev.herdr-mcp.p14f-4242-7.server",
            "dev.herdr-mcp.p14f-4242-7.link-prod",
            "dev.herdr-mcp.p14f-4242-7.herdr-supervisor",
        ] {
            assert_eq!(
                stale_p14f_owner_pid(label, |_| false),
                Some(4242),
                "{label} must be reapable"
            );
        }
    }

    #[test]
    fn p14f_reaper_never_matches_production_or_live_jobs() {
        for label in [
            "dev.herdr-mcp.server",
            "dev.herdr-mcp.link-prod",
            "dev.herdr-mcp.herdr-supervisor",
            "dev.herdr-mcp.auto-update",
            "dev.herdr.headless-server",
            "dev.herdr-mcp.p14fx-4242-7.server",
        ] {
            assert_eq!(
                stale_p14f_owner_pid(label, |_| false),
                None,
                "{label} must never be reaped"
            );
        }
        assert_eq!(
            stale_p14f_owner_pid("dev.herdr-mcp.p14f-4242-7.server", |_| true),
            None,
            "a live owner pid must never be reaped"
        );
        for label in [
            "dev.herdr-mcp.p14f-abc-7.server",
            "dev.herdr-mcp.p14f-4242-x.server",
            "dev.herdr-mcp.p14f-0-7.server",
        ] {
            assert_eq!(
                stale_p14f_owner_pid(label, |_| false),
                None,
                "{label} has a malformed pid/seq"
            );
        }
    }

    struct IsolatedFourProcessFixture {
        _env_guard: crate::test_env::TestEnvGuard,
        _cleanup: FixtureCleanup,
        config: PathBuf,
        binary: PathBuf,
        instance: InstanceId,
        paths: ServicePaths,
        link_prod_label: String,
        supervisor_label: String,
        link_prod_plist: PathBuf,
        supervisor_plist: PathBuf,
        broker_bin: PathBuf,
        broker_meta: PathBuf,
        control_prod: PathBuf,
        status_prod: PathBuf,
        edge: FakeEdgeSessions,
        _edge_runtime: tokio::runtime::Runtime,
        _edge_server: tokio::task::JoinHandle<()>,
    }

    impl IsolatedFourProcessFixture {
        fn new(tag: &str) -> Option<Self> {
            let env_guard = crate::test_env::lock();
            if crate::service_lifecycle::probe_gui_domain_active().map(|(active, _)| active)
                != Ok(true)
            {
                eprintln!("SKIP {tag}: user launchd GUI domain is unavailable");
                return None;
            }
            reap_stale_p14f_launchd_jobs();
            let binary =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/herdr-mcp");
            let binary = env::var_os("HERDR_TEST_UPDATE_BINARY")
                .map(PathBuf::from)
                .unwrap_or(binary);
            assert!(
                binary.is_file(),
                "build target/debug/herdr-mcp before running P1-4F rehearsal tests"
            );

            let seq = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let instance_name = format!("p14f-{}-{seq}", std::process::id());
            let instance = InstanceId::parse(&instance_name).unwrap();
            let root = super::super::tests::root(&format!("p14f-{tag}"));
            let home = root.join("home");
            let config = root.join("config");
            let source = root.join("source-bin");
            fs::create_dir_all(&config).unwrap();
            fs::copy(&binary, &source).unwrap();
            assert!(
                Command::new("/usr/bin/codesign")
                    .args(["--force", "--sign", "-", "--identifier", "isolated.p14f"])
                    .arg(&source)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );

            let mut paths = ServicePaths::for_values(
                instance.clone(),
                home,
                config.clone(),
                source,
                binary.clone(),
                root.join("herdr.sock"),
            );
            // Collision-free port selection: the hash-port space (8800..=8999)
            // collides across parallel suites and orphan listeners. Bind the
            // wildcard port and read back the kernel-assigned port. The
            // bind-then-release window is unavoidable because the server is a
            // launchd child that cannot inherit a pre-bound socket; the stale
            // job reaper above removes the historical collision source.
            let ephemeral = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            paths.port = ephemeral.local_addr().unwrap().port();
            drop(ephemeral);
            let link_prod_label = instance.link_prod_label();
            let supervisor_label = instance.supervisor_label();
            let cleanup = FixtureCleanup {
                root,
                labels: vec![
                    link_prod_label.clone(),
                    supervisor_label.clone(),
                    paths.service_label.clone(),
                    paths.watchdog_label.clone(),
                    paths.health_watchdog_label.clone(),
                ],
            };
            for label in [
                paths.service_label.as_str(),
                link_prod_label.as_str(),
                supervisor_label.as_str(),
            ] {
                assert_eq!(launchd_label_loaded_state(label), Some(false));
            }

            let edge_runtime = tokio::runtime::Runtime::new().unwrap();
            let (edge_addr, edge, edge_server) = edge_runtime.block_on(spawn_counted_fake_edge());
            let device_id = "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV";
            let edge_ws = format!("ws://{edge_addr}/ws");
            let cfg_json = json!({
                "runtime": { "backend": "none", "port": paths.port },
                "edge": { "device_id": device_id }
            });
            atomic_write_fsynced(
                &config.join("config.json"),
                serde_json::to_string_pretty(&cfg_json).unwrap().as_bytes(),
                0o600,
            )
            .unwrap();

            let initial = prepare_generation(&paths).unwrap();
            switch_current(&paths, &initial).unwrap();
            {
                let mut state = StateStore::open_in_dir(&config, "state").unwrap();
                state
                    .stage_runtime_generation(
                        &initial.generation_id,
                        initial.binary.to_string_lossy().as_ref(),
                        &initial.sha256,
                        "isolated",
                        1,
                    )
                    .unwrap();
                state
                    .activate_runtime_generation(&initial.generation_id, 2)
                    .unwrap();
            }

            fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
            let mut server_env = service_environment(&paths, &BTreeMap::new(), &initial).unwrap();
            server_env.remove("HERDR_EXTENSION_IPC_SOCKET");
            server_env.extend([
                ("HERDR_MCP_RUNTIME_BACKEND".into(), "none".into()),
                ("NO_PROXY".into(), "127.0.0.1,localhost,::1".into()),
                ("no_proxy".into(), "127.0.0.1,localhost,::1".into()),
            ]);
            let server_plist = encode_service_plist_for_layout(
                &paths,
                &server_env,
                ServiceLayout::SplitCandidateV1,
            )
            .unwrap();
            atomic_write_fsynced(&paths.plist, &server_plist, 0o600).unwrap();

            let runtime_token = server_env.get("HERDR_MCP_TOKEN").unwrap().clone();
            let link_prod_plist = plist_path_for(&paths, &link_prod_label);
            let link_plist_bytes = Self::encode_link_plist(
                &paths,
                &link_prod_label,
                &edge_ws,
                device_id,
                &runtime_token,
            );
            atomic_write_fsynced(&link_prod_plist, &link_plist_bytes, 0o600).unwrap();

            let supervisor_state_path = config.join("herdr-supervisor-state.json");
            atomic_write_fsynced(
                &supervisor_state_path,
                br#"{"schema_version":1,"desired_running":false,"health_state":"user_stopped","last_reason":"isolated_fixture","failure_streak":0,"attempts_total":0,"last_transition_at_ms":1,"last_attempt_at_ms":null,"owned_pid":null}"#,
                0o600,
            )
            .unwrap();
            let supervisor_plist = plist_path_for(&paths, &supervisor_label);
            let supervisor_bytes = Self::encode_supervisor_plist(&paths, &supervisor_label);
            atomic_write_fsynced(&supervisor_plist, &supervisor_bytes, 0o600).unwrap();

            let broker_bin = crate::tcc_broker::broker_path(&config);
            let broker_meta = crate::tcc_broker::broker_metadata_path(&config);
            ensure_secure_dir(broker_bin.parent().unwrap()).unwrap();
            atomic_write_fsynced(&broker_bin, b"isolated-fake-broker-bytes", 0o700).unwrap();
            atomic_write_fsynced(
                &broker_meta,
                format!(
                    "{{\"schema_version\":1,\"compat_revision\":{},\"preferred_signing_identifier\":\"{}\"}}",
                    crate::tcc_broker::BROKER_COMPAT_REVISION,
                    crate::tcc_broker::BROKER_SIGNING_IDENTIFIER
                )
                .as_bytes(),
                0o600,
            )
            .unwrap();

            let control_prod = config.join("runtime-control-prod.json");
            let status_prod = config.join("runtime-status-prod.json");
            atomic_write_fsynced(
                &control_prod,
                format!(
                    "{{\"revision\":1,\"desired_active\":\"{}\"}}",
                    initial.generation_id
                )
                .as_bytes(),
                0o600,
            )
            .unwrap();
            atomic_write_fsynced(
                &status_prod,
                format!(
                    "{{\"processed_revision\":1,\"outcome\":\"ok\",\"manager\":{{\"active_generation\":\"{}\"}}}}",
                    initial.generation_id
                )
                .as_bytes(),
                0o600,
            )
            .unwrap();

            bootstrap_with_retry(&paths.plist, &paths.service_label).unwrap();
            wait_for_service_health(
                &describe_service(Some(&server_plist), &paths).unwrap(),
                paths.port,
                &paths.service_label,
            )
            .unwrap_or_else(|error| {
                let log = fs::read_to_string(&paths.log_path).unwrap_or_default();
                let pid = launchd_service_pid(&paths.service_label);
                panic!("candidate health failed ({error}); pid={pid:?}; log={log}");
            });
            bootstrap_with_retry(&supervisor_plist, &supervisor_label).unwrap();
            wait_for_launchd_started(&supervisor_label).unwrap();
            bootstrap_with_retry(&link_prod_plist, &link_prod_label).unwrap();
            wait_for_launchd_started(&link_prod_label).unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && edge.live.load(Ordering::SeqCst) < 1 {
                thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(edge.live.load(Ordering::SeqCst), 1, "old link must connect");
            assert_eq!(edge.max_live.load(Ordering::SeqCst), 1);

            Some(Self {
                _env_guard: env_guard,
                _cleanup: cleanup,
                config,
                binary,
                instance,
                paths,
                link_prod_label,
                supervisor_label,
                link_prod_plist,
                supervisor_plist,
                broker_bin,
                broker_meta,
                control_prod,
                status_prod,
                edge,
                _edge_runtime: edge_runtime,
                _edge_server: edge_server,
            })
        }

        fn encode_link_plist(
            paths: &ServicePaths,
            label: &str,
            edge_ws: &str,
            device_id: &str,
            runtime_token: &str,
        ) -> Vec<u8> {
            let mut root = Dictionary::new();
            root.insert("Label".into(), PlistValue::String(label.into()));
            root.insert(
                "ProgramArguments".into(),
                PlistValue::Array(vec![
                    PlistValue::String(paths.current_binary.to_string_lossy().into_owned()),
                    PlistValue::String("link".into()),
                    PlistValue::String("run".into()),
                ]),
            );
            let mut env = Dictionary::new();
            for (k, v) in [
                ("HOME", paths.home.to_string_lossy().as_ref()),
                (
                    "HERDR_MCP_CONFIG_DIR",
                    paths.config_dir.to_string_lossy().as_ref(),
                ),
                (
                    "HERDR_MCP_STATE_DIR",
                    paths.config_dir.to_string_lossy().as_ref(),
                ),
                ("HERDR_MCP_INSTANCE", paths.instance.name().unwrap()),
                (
                    "HERDR_RUNTIME_CONTROL_DIR",
                    paths.config_dir.to_string_lossy().as_ref(),
                ),
                ("HERDR_EDGE_URL", edge_ws),
                ("HERDR_WORKSTATION_ID", device_id),
                ("HERDR_LINK_TOKEN", "isolated-link-token"),
                ("HERDR_MCP_TOKEN", runtime_token),
                (
                    "HERDR_MCP_ENDPOINT",
                    &format!("http://127.0.0.1:{}", paths.port),
                ),
                ("NO_PROXY", "127.0.0.1,localhost,::1"),
                ("no_proxy", "127.0.0.1,localhost,::1"),
            ] {
                env.insert(k.into(), PlistValue::String(v.into()));
            }
            root.insert("EnvironmentVariables".into(), PlistValue::Dictionary(env));
            root.insert("RunAtLoad".into(), PlistValue::Boolean(true));
            root.insert("KeepAlive".into(), PlistValue::Boolean(true));
            root.insert(
                "StandardOutPath".into(),
                PlistValue::String(
                    paths
                        .config_dir
                        .join("link.log")
                        .to_string_lossy()
                        .into_owned(),
                ),
            );
            root.insert(
                "StandardErrorPath".into(),
                PlistValue::String(
                    paths
                        .config_dir
                        .join("link.log")
                        .to_string_lossy()
                        .into_owned(),
                ),
            );
            let mut bytes = Vec::new();
            PlistValue::Dictionary(root)
                .to_writer_xml(&mut bytes)
                .unwrap();
            bytes
        }

        fn encode_supervisor_plist(paths: &ServicePaths, label: &str) -> Vec<u8> {
            let mut root = Dictionary::new();
            root.insert("Label".into(), PlistValue::String(label.into()));
            root.insert(
                "ProgramArguments".into(),
                PlistValue::Array(vec![
                    PlistValue::String(paths.current_binary.to_string_lossy().into_owned()),
                    PlistValue::String("herdr-supervisor".into()),
                    PlistValue::String("run".into()),
                ]),
            );
            let mut env = Dictionary::new();
            for (k, v) in [
                ("HOME", paths.home.to_string_lossy().as_ref()),
                (
                    "HERDR_MCP_CONFIG_DIR",
                    paths.config_dir.to_string_lossy().as_ref(),
                ),
                (
                    "HERDR_MCP_STATE_DIR",
                    paths.config_dir.to_string_lossy().as_ref(),
                ),
                ("HERDR_MCP_RUNTIME_BACKEND", "tui"),
                (
                    "HERDR_SOCKET_PATH",
                    paths.herdr_socket.to_string_lossy().as_ref(),
                ),
                ("PATH", "/usr/bin:/bin"),
            ] {
                env.insert(k.into(), PlistValue::String(v.into()));
            }
            root.insert("EnvironmentVariables".into(), PlistValue::Dictionary(env));
            root.insert("RunAtLoad".into(), PlistValue::Boolean(true));
            root.insert("KeepAlive".into(), PlistValue::Boolean(true));
            root.insert(
                "StandardOutPath".into(),
                PlistValue::String(
                    paths
                        .config_dir
                        .join("supervisor.log")
                        .to_string_lossy()
                        .into_owned(),
                ),
            );
            root.insert(
                "StandardErrorPath".into(),
                PlistValue::String(
                    paths
                        .config_dir
                        .join("supervisor.log")
                        .to_string_lossy()
                        .into_owned(),
                ),
            );
            let mut bytes = Vec::new();
            PlistValue::Dictionary(root)
                .to_writer_xml(&mut bytes)
                .unwrap();
            bytes
        }

        fn run_cli(&self, args: &[&str]) -> crate::child_process::BoundedOutput {
            let mut cmd = Command::new(&self.binary);
            cmd.args(args)
                .env_clear()
                .env("HOME", &self.paths.home)
                .env("HERDR_MCP_CONFIG_DIR", &self.config)
                .env("HERDR_MCP_STATE_DIR", &self.config)
                .env("HERDR_MCP_INSTANCE", self.instance.name().unwrap())
                .env("HERDR_MCP_PORT", self.paths.port.to_string())
                .env("HERDR_SOCKET_PATH", &self.paths.herdr_socket)
                .env("PATH", "/usr/bin:/bin")
                .env("NO_PROXY", "127.0.0.1,localhost,::1")
                .env("no_proxy", "127.0.0.1,localhost,::1")
                .env("TMPDIR", std::env::temp_dir());
            crate::child_process::run_bounded_output(&mut cmd, Duration::from_secs(60), 256 * 1024)
                .unwrap()
                .unwrap()
        }

        fn snapshot_bytes(&self) -> FixtureSnapshot {
            FixtureSnapshot {
                server_plist: fs::read(&self.paths.plist).unwrap(),
                link_prod_plist: fs::read(&self.link_prod_plist).unwrap(),
                supervisor_plist: fs::read(&self.supervisor_plist).unwrap(),
                current_target: current_target(&self.paths).unwrap().unwrap(),
                control_prod: fs::read(&self.control_prod).unwrap(),
                status_prod: fs::read(&self.status_prod).unwrap(),
                broker_bin: fs::read(&self.broker_bin).unwrap(),
                broker_meta: fs::read(&self.broker_meta).unwrap(),
            }
        }

        fn snapshot_single_host_bytes(&self) -> SingleHostSnapshot {
            SingleHostSnapshot {
                server_plist: fs::read(&self.paths.plist).unwrap(),
                current_target: current_target(&self.paths).unwrap().unwrap(),
                control_base: fs::read(self.config.join("runtime-control.json")).ok(),
                status_base: fs::read(self.config.join("runtime-status.json")).ok(),
                broker_bin: fs::read(&self.broker_bin).unwrap(),
                broker_meta: fs::read(&self.broker_meta).unwrap(),
            }
        }
    }

    fn persisted_journals(config: &Path) -> Vec<migration_journal::PersistedMigrationJournal> {
        let mut journals = Vec::new();
        for entry in fs::read_dir(config.join("migration")).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("migration-journal-") && name.ends_with(".json") {
                journals.push(
                    migration_journal::PersistedMigrationJournal::parse_and_validate(
                        &fs::read(entry.path()).unwrap(),
                    )
                    .unwrap(),
                );
            }
        }
        journals
    }

    #[test]
    fn user_runs_read_only_host_migrate_dry_run_inventory_on_four_process_fixture() {
        let Some(fx) = IsolatedFourProcessFixture::new("dryrun") else {
            return;
        };
        let before = fx.snapshot_bytes();
        let pids_before = (
            launchd_service_pid(&fx.paths.service_label),
            launchd_service_pid(&fx.link_prod_label),
            launchd_service_pid(&fx.supervisor_label),
        );

        let output = fx.run_cli(&["host", "migrate", "--dry-run"]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "dry-run failed: {stderr}\n{stdout}"
        );
        let parsed: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["mode"], "dry_run");
        assert_eq!(parsed["preflight_ok"], true);
        assert_eq!(parsed["broker_retirement_state"], BROKER_RETENTION_STATE);
        assert_eq!(parsed["inventory"]["owner_mode"], "separate_launch_agents");
        assert!(!stdout.contains("isolated-link-token"));
        assert!(!stderr.contains("isolated-link-token"));
        assert!(!fx.config.join("migration").exists());
        assert_eq!(fx.snapshot_bytes(), before);
        assert_eq!(
            (
                launchd_service_pid(&fx.paths.service_label),
                launchd_service_pid(&fx.link_prod_label),
                launchd_service_pid(&fx.supervisor_label),
            ),
            pids_before
        );
        assert_eq!(fx.edge.max_live.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn user_migrates_four_process_fixture_with_tcc_pause_resume_and_single_link() {
        let Some(fx) = IsolatedFourProcessFixture::new("migrate") else {
            return;
        };
        let before = fx.snapshot_bytes();
        let old_link_pid = launchd_service_pid(&fx.link_prod_label).unwrap();

        // 1. Without --force, TCC pause leaves 4-process fixture intact and proof absent.
        let pause = fx.run_cli(&["host", "migrate", "--execute"]);
        assert_eq!(
            pause.status.code(),
            Some(2),
            "expected TCC pause exit 2: {}",
            String::from_utf8_lossy(&pause.stderr)
        );
        let pause_json: Value = serde_json::from_slice(&pause.stdout).unwrap();
        assert_eq!(pause_json["paused"], true);
        assert_eq!(pause_json["reason"], "tcc_authorization_required");
        assert_eq!(fx.snapshot_bytes(), before);
        let paused_resume = migration_journal::inspect_resume_state(&fx.config);
        assert_eq!(
            paused_resume.outcome,
            ResumeOutcome::AwaitingTccAuthorization
        );
        assert!(migration_journal::read_split_link_stop_proof(&fx.config).is_none());
        let blocked_probe = LegacyLinkHandoverProbe::with_launchd_probe(
            |_| Some(false),
            migration_journal::read_split_link_stop_proof(&fx.config),
        );
        assert_eq!(
            blocked_probe.assess().blocked_reason().as_deref(),
            Some("stale_external_link_owner:split_link_stop_proof_missing")
        );

        // 2. Resume with --execute --force and verify single-host ownership + 1 Link max.
        let apply = fx.run_cli(&["host", "migrate", "--execute", "--force"]);
        let stdout = String::from_utf8_lossy(&apply.stdout);
        let stderr = String::from_utf8_lossy(&apply.stderr);
        assert!(apply.status.success(), "execute failed: {stderr}\n{stdout}");
        let apply_json: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(apply_json["ok"], true);
        assert_eq!(apply_json["cutover_committed"], true);
        assert_eq!(
            apply_json["broker_retirement_state"],
            BROKER_RETENTION_STATE
        );
        assert!(stderr.contains("old_link_stopped"));
        assert!(stderr.contains("single_host_ready"));

        let server_bytes = fs::read(&fx.paths.plist).unwrap();
        let desc = describe_service(Some(&server_bytes), &fx.paths).unwrap();
        assert_eq!(desc.layout, Some(ServiceLayout::SingleHostV1));
        assert!(mcp_discover_once(&desc, fx.paths.port));
        let health = fetch_health_payload(fx.paths.port).unwrap();
        assert_eq!(health["single_host"]["mode"], "single_host");
        assert_eq!(launchd_label_loaded_state(&fx.link_prod_label), Some(false));
        assert_eq!(
            launchd_label_loaded_state(&fx.supervisor_label),
            Some(false)
        );
        assert!(!fx.link_prod_plist.exists());
        assert!(!fx.supervisor_plist.exists());
        assert!(!fx.control_prod.exists());
        assert_eq!(fs::read(&fx.broker_bin).unwrap(), before.broker_bin);
        assert_eq!(fs::read(&fx.broker_meta).unwrap(), before.broker_meta);

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && fx.edge.live.load(Ordering::SeqCst) < 1 {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(fx.edge.live.load(Ordering::SeqCst), 1);
        assert_eq!(fx.edge.max_live.load(Ordering::SeqCst), 1);
        assert!(fx.edge.sessions.load(Ordering::SeqCst) >= 2);

        let proof = migration_journal::read_split_link_stop_proof(&fx.config).unwrap();
        assert_eq!(proof.captured_pid, Some(old_link_pid as u32));
        assert!(proof.pid_exited);
        assert_eq!(
            LegacyLinkHandoverProbe::with_launchd_probe(|_| Some(false), Some(proof)).assess(),
            crate::link::handover::SplitToSingleHandover::Clear
        );

        let evidence_path = PathBuf::from(apply_json["evidence_path"].as_str().unwrap());
        let evidence_text = fs::read_to_string(&evidence_path).unwrap();
        assert!(!evidence_text.contains("isolated-link-token"));
        // Evidence is a shareable record: no absolute backup paths, no home
        // directory, no credential fields.
        assert!(!evidence_text.contains("/Users/"));
        assert!(!evidence_text.contains(&fx.paths.home.to_string_lossy().into_owned()));
        assert!(!evidence_text.contains(&fx.config.to_string_lossy().into_owned()));
        for forbidden in [
            "HERDR_MCP_TOKEN",
            "HERDR_LINK_TOKEN",
            "token",
            "credential",
            "secret",
        ] {
            assert!(
                !evidence_text
                    .to_lowercase()
                    .contains(&forbidden.to_lowercase()),
                "evidence must not mention {forbidden}"
            );
        }
        let evidence: Value = serde_json::from_str(&evidence_text).unwrap();
        let backups = &evidence["rollback_backups"];
        let journal = migration_journal::inspect_resume_state(&fx.config)
            .journal
            .unwrap()
            .journal;
        assert_eq!(
            backups["previous_generation"],
            json!(journal.rollback.previous_generation)
        );
        for (key, journal_path) in [
            (
                "previous_server_plist_backup",
                journal.rollback.previous_server_plist_backup.clone(),
            ),
            (
                "previous_link_plist_backup",
                journal.rollback.previous_link_plist_backup.clone(),
            ),
            (
                "previous_supervisor_plist_backup",
                journal.rollback.previous_supervisor_plist_backup.clone(),
            ),
        ] {
            let entry = &backups[key];
            assert_eq!(entry["present"], json!(true), "{key} must report presence");
            let file_name = entry["file_name"].as_str().unwrap();
            assert!(
                !file_name.contains('/'),
                "{key} must expose only a bare file name: {file_name}"
            );
            let sha256 = entry["sha256"].as_str().unwrap();
            assert_eq!(sha256.len(), 64, "{key} must carry a sha256 digest");
            assert!(sha256.chars().all(|c| c.is_ascii_hexdigit()));
            // The journal itself keeps the real path rollback needs.
            let journal_path = journal_path.unwrap();
            assert_eq!(
                PathBuf::from(&journal_path),
                fx.paths.backups_dir.join(file_name)
            );
            assert_eq!(sha256, sha256_hex(&fs::read(&journal_path).unwrap()));
        }

        let migration_id = apply_json["migration_id"].as_str().unwrap();
        let lease = ServiceMutationLease::acquire(&fx.config).unwrap();
        assert!(
            executor::begin_pre_commit_abort(
                &fx.config,
                &lease,
                migration_id,
                "must refuse after commit".into(),
                now_ms_u64()
            )
            .is_err()
        );
        drop(lease);

        let second = fx.run_cli(&["host", "migrate", "--execute", "--force"]);
        assert!(!second.status.success());
    }

    #[test]
    fn user_aborts_before_commit_at_every_destructive_checkpoint_and_never_auto_restores_after_commit()
     {
        let Some(fx) = IsolatedFourProcessFixture::new("abort-matrix") else {
            return;
        };
        let baseline = fx.snapshot_bytes();

        for checkpoint in [
            FailureCheckpoint::BeforeCutover,
            FailureCheckpoint::AfterOldLinkStop,
            FailureCheckpoint::AfterOldServerStop,
            FailureCheckpoint::AfterOldSupervisorStop,
            FailureCheckpoint::AfterPlistAndCurrentSwitch,
            FailureCheckpoint::AfterHostBootstrapBeforeHealth,
            FailureCheckpoint::BeforeJournalCommit,
        ] {
            let err = execute_host_migration(&fx.paths, true, false, Some(checkpoint)).unwrap_err();
            assert!(
                err.contains(checkpoint.label()),
                "expected {} error, got: {err}",
                checkpoint.label()
            );
            assert_eq!(
                fx.snapshot_bytes(),
                baseline,
                "artifacts drifted after pre-commit abort at {}",
                checkpoint.label()
            );
            assert!(launchd_service_pid(&fx.paths.service_label).is_some());
            assert!(launchd_service_pid(&fx.link_prod_label).is_some());
            assert!(launchd_service_pid(&fx.supervisor_label).is_some());
            let server_desc = describe_service(Some(&baseline.server_plist), &fx.paths).unwrap();
            assert!(mcp_discover_once(&server_desc, fx.paths.port));
            assert_eq!(fx.edge.max_live.load(Ordering::SeqCst), 1);
            assert!(migration_journal::read_split_link_stop_proof(&fx.config).is_none());

            let resume = migration_journal::inspect_resume_state(&fx.config);
            let journal = resume.journal.unwrap().journal;
            if checkpoint == FailureCheckpoint::BeforeCutover {
                assert_eq!(journal.state, MigrationJournalState::Failed);
                // Reset the non-destructive Failed journal before the next destructive checkpoint.
                fs::remove_dir_all(fx.config.join("migration")).unwrap();
            } else {
                assert_eq!(journal.state, MigrationJournalState::RolledBack);
                assert!(
                    journal
                        .steps
                        .iter()
                        .all(|s| s.status != MigrationStepStatus::InProgress)
                );
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && fx.edge.live.load(Ordering::SeqCst) < 1 {
                thread::sleep(Duration::from_millis(25));
            }
            assert_eq!(fx.edge.live.load(Ordering::SeqCst), 1);
            assert_eq!(fx.edge.max_live.load(Ordering::SeqCst), 1);
        }

        // Post-commit cleanup failure MUST NOT auto-restore the 4-process layout.
        let post_err = execute_host_migration(
            &fx.paths,
            true,
            false,
            Some(FailureCheckpoint::AfterCommitCleanup),
        )
        .unwrap_err();
        assert!(post_err.contains("already committed"));
        let server_bytes = fs::read(&fx.paths.plist).unwrap();
        let desc = describe_service(Some(&server_bytes), &fx.paths).unwrap();
        assert_eq!(desc.layout, Some(ServiceLayout::SingleHostV1));
        assert!(mcp_discover_once(&desc, fx.paths.port));
        assert_eq!(launchd_label_loaded_state(&fx.link_prod_label), Some(false));
        assert_eq!(
            launchd_label_loaded_state(&fx.supervisor_label),
            Some(false)
        );
        let committed = migration_journal::inspect_resume_state(&fx.config)
            .journal
            .unwrap()
            .journal;
        assert_eq!(committed.state, MigrationJournalState::Committed);
        assert!(committed.cutover_committed);
        assert!(!committed.rollback.legacy_four_process_restore_allowed);
        assert_eq!(fx.edge.max_live.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn user_reverses_committed_single_host_to_split_only_with_restore_split_intent() {
        let Some(fx) = IsolatedFourProcessFixture::new("reverse") else {
            return;
        };
        let original = fx.snapshot_bytes();

        let premature = fx.run_cli(&["host", "migrate", "--restore-split"]);
        assert!(!premature.status.success());
        assert!(
            String::from_utf8_lossy(&premature.stderr)
                .contains("no committed macOS split-to-single-host migration")
        );
        assert_eq!(fx.snapshot_bytes(), original);

        execute_host_migration(&fx.paths, true, false, None).unwrap();
        let host_server = fs::read(&fx.paths.plist).unwrap();
        assert_eq!(
            describe_service(Some(&host_server), &fx.paths)
                .unwrap()
                .layout,
            Some(ServiceLayout::SingleHostV1)
        );
        let forward_id = migration_journal::inspect_resume_state(&fx.config)
            .journal
            .unwrap()
            .journal
            .migration_id;

        // A committed forward migration remains irreversible through the ordinary
        // forward command; only the separate explicit reverse spelling may proceed.
        let ordinary = fx.run_cli(&["host", "migrate", "--execute", "--force"]);
        assert!(!ordinary.status.success());

        let output = fx.run_cli(&["host", "migrate", "--restore-split"]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "reverse failed: {stderr}
{stdout}"
        );
        assert!(stderr.contains("TCC identity boundary"));
        let parsed: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["mode"], "post_commit_reverse");
        assert_eq!(parsed["forward_migration_id"], json!(forward_id));
        assert_eq!(parsed["cutover_committed"], true);
        assert_eq!(parsed["byte_identical_plists"], true);

        assert_eq!(fx.snapshot_bytes(), original);
        assert!(launchd_service_pid(&fx.paths.service_label).is_some());
        assert!(launchd_service_pid(&fx.link_prod_label).is_some());
        assert!(launchd_service_pid(&fx.supervisor_label).is_some());
        assert_eq!(launchd_label_loaded_state(&fx.link_prod_label), Some(true));
        assert_eq!(launchd_label_loaded_state(&fx.supervisor_label), Some(true));
        let split_desc = describe_service(Some(&original.server_plist), &fx.paths).unwrap();
        assert!(mcp_discover_once(&split_desc, fx.paths.port));
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && fx.edge.live.load(Ordering::SeqCst) < 1 {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(fx.edge.live.load(Ordering::SeqCst), 1);
        assert_eq!(fx.edge.max_live.load(Ordering::SeqCst), 1);

        let reverse_id = parsed["migration_id"].as_str().unwrap();
        let reverse_journal = persisted_journals(&fx.config)
            .into_iter()
            .find(|persisted| persisted.journal.migration_id == reverse_id)
            .unwrap()
            .journal;
        assert_eq!(reverse_journal.state, MigrationJournalState::Committed);
        assert_eq!(reverse_journal.from_mode, HostOwnerMode::SingleHost);
        assert_eq!(reverse_journal.to_mode, HostOwnerMode::SeparateLaunchAgents);
        assert!(reverse_journal.cutover_committed);
        assert!(!reverse_journal.rollback.legacy_four_process_restore_allowed);

        let evidence_path = PathBuf::from(parsed["evidence_path"].as_str().unwrap());
        let evidence_text = fs::read_to_string(&evidence_path).unwrap();
        assert!(!evidence_text.contains("isolated-link-token"));
        assert!(!evidence_text.contains("/Users/"));
        assert!(!evidence_text.contains(&fx.paths.home.to_string_lossy().into_owned()));
        assert!(!evidence_text.contains(&fx.config.to_string_lossy().into_owned()));
        for forbidden in [
            "HERDR_MCP_TOKEN",
            "HERDR_LINK_TOKEN",
            "token",
            "credential",
            "secret",
        ] {
            assert!(
                !evidence_text
                    .to_lowercase()
                    .contains(&forbidden.to_lowercase()),
                "reverse evidence must not mention {forbidden}"
            );
        }
        let evidence: Value = serde_json::from_str(&evidence_text).unwrap();
        assert_eq!(evidence["broker_retirement_state"], BROKER_RETENTION_STATE);
        assert_eq!(evidence["byte_identical_plists"], true);
        assert!(
            evidence["production_drill_checklist"]
                .as_array()
                .unwrap()
                .len()
                >= 5
        );
        assert!(
            evidence["tcc_reauthorization_warning"]
                .as_str()
                .unwrap()
                .contains("TCC identity boundary")
        );
    }

    #[test]
    fn failed_reverse_after_split_link_start_restores_single_host_exactly() {
        let Some(fx) = IsolatedFourProcessFixture::new("reverse-failure") else {
            return;
        };
        execute_host_migration(&fx.paths, true, false, None).unwrap();
        let host_before = fx.snapshot_single_host_bytes();

        let err = execute_reverse_migration(
            &fx.paths,
            Some(FailureCheckpoint::ReverseAfterSplitLinkStart),
        )
        .unwrap_err();
        assert!(
            err.contains("restored exact single-host state"),
            "unexpected reverse failure: {err}"
        );
        assert!(err.contains(FailureCheckpoint::ReverseAfterSplitLinkStart.label()));

        assert_eq!(fx.snapshot_single_host_bytes(), host_before);
        assert!(!fx.link_prod_plist.exists());
        assert!(!fx.supervisor_plist.exists());
        assert!(!fx.control_prod.exists());
        assert!(!fx.status_prod.exists());
        assert_eq!(launchd_label_loaded_state(&fx.link_prod_label), Some(false));
        assert_eq!(
            launchd_label_loaded_state(&fx.supervisor_label),
            Some(false)
        );
        assert!(launchd_service_pid(&fx.paths.service_label).is_some());
        let host_desc = describe_service(Some(&host_before.server_plist), &fx.paths).unwrap();
        assert_eq!(host_desc.layout, Some(ServiceLayout::SingleHostV1));
        assert!(mcp_discover_once(&host_desc, fx.paths.port));
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && fx.edge.live.load(Ordering::SeqCst) < 1 {
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(fx.edge.live.load(Ordering::SeqCst), 1);
        assert_eq!(fx.edge.max_live.load(Ordering::SeqCst), 1);

        let reverse_journal = persisted_journals(&fx.config)
            .into_iter()
            .find(|persisted| {
                persisted.journal.from_mode == HostOwnerMode::SingleHost
                    && persisted.journal.to_mode == HostOwnerMode::SeparateLaunchAgents
            })
            .unwrap()
            .journal;
        assert_eq!(reverse_journal.state, MigrationJournalState::RolledBack);
        assert!(!reverse_journal.cutover_committed);

        let reverse_evidence = fs::read_dir(fx.config.join("migration"))
            .unwrap()
            .filter_map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name()?.to_string_lossy();
                if name.starts_with("evidence-") {
                    let text = fs::read_to_string(&path).ok()?;
                    let value: Value = serde_json::from_str(&text).ok()?;
                    (value["mode"] == "post_commit_reverse").then_some((text, value))
                } else {
                    None
                }
            })
            .next()
            .unwrap();
        assert_eq!(reverse_evidence.1["state"], "rolled_back");
        assert_eq!(reverse_evidence.1["single_host_restore_succeeded"], true);
        assert!(!reverse_evidence.0.contains("isolated-link-token"));
        assert!(!reverse_evidence.0.contains("/Users/"));
    }

    #[test]
    fn user_migrates_split_topology_retiring_health_watchdog_and_restores_on_abort_or_reverse() {
        let seq = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let instance_name = format!("hw-mig-{}-{seq}", std::process::id());
        let instance = InstanceId::parse(&instance_name).unwrap();
        let root = super::super::tests::root("hw-migrate");
        let home = root.join("home");
        let config = root.join("config");
        let bin_dir = root.join("bin");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        let source_bin = bin_dir.join("herdr-mcp");
        let orch_bin = bin_dir.join("herdr-mcp-orch");
        atomic_write_fsynced(&source_bin, b"fake-source-binary-v1", 0o700).unwrap();
        atomic_write_fsynced(&orch_bin, b"fake-orch-binary-v1", 0o700).unwrap();

        let paths = ServicePaths::for_values(
            instance.clone(),
            home,
            config.clone(),
            source_bin,
            orch_bin,
            root.join("herdr.sock"),
        );
        let link_prod_label = instance.link_prod_label();
        let legacy_link_label = instance.legacy_link_label();
        let supervisor_label = instance.supervisor_label();

        let cfg_json = json!({
            "runtime": { "backend": "none", "port": paths.port },
            "edge": { "device_id": "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV" }
        });
        atomic_write_fsynced(
            &config.join("config.json"),
            serde_json::to_string_pretty(&cfg_json).unwrap().as_bytes(),
            0o600,
        )
        .unwrap();

        let initial = prepare_generation(&paths).unwrap();
        switch_current(&paths, &initial).unwrap();
        {
            let mut state = StateStore::open_in_dir(&config, "state").unwrap();
            state
                .stage_runtime_generation(
                    &initial.generation_id,
                    initial.binary.to_string_lossy().as_ref(),
                    &initial.sha256,
                    "test",
                    1,
                )
                .unwrap();
            state
                .activate_runtime_generation(&initial.generation_id, 2)
                .unwrap();
        }

        fs::create_dir_all(paths.plist.parent().unwrap()).unwrap();
        let server_env = service_environment(&paths, &BTreeMap::new(), &initial).unwrap();
        let server_plist =
            encode_service_plist_for_layout(&paths, &server_env, ServiceLayout::SplitCandidateV1)
                .unwrap();
        atomic_write_fsynced(&paths.plist, &server_plist, 0o600).unwrap();
        let link_prod_plist = plist_path_for(&paths, &link_prod_label);
        atomic_write_fsynced(
            &link_prod_plist,
            &IsolatedFourProcessFixture::encode_link_plist(
                &paths,
                &link_prod_label,
                "ws://127.0.0.1:9/ws",
                "dev_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                server_env.get("HERDR_MCP_TOKEN").unwrap(),
            ),
            0o600,
        )
        .unwrap();
        let supervisor_plist = plist_path_for(&paths, &supervisor_label);
        atomic_write_fsynced(
            &supervisor_plist,
            &IsolatedFourProcessFixture::encode_supervisor_plist(&paths, &supervisor_label),
            0o600,
        )
        .unwrap();

        let health_watchdog_bytes = super::super::tests::watchdog_plist_bytes(
            &paths.health_watchdog_label,
            &config.join("health-watchdog.sh").to_string_lossy(),
        );

        let loaded_map = std::cell::RefCell::new(BTreeMap::from([
            (paths.service_label.clone(), true),
            (paths.watchdog_label.clone(), false),
            (paths.health_watchdog_label.clone(), true),
            (link_prod_label.clone(), true),
            (legacy_link_label.clone(), false),
            (supervisor_label.clone(), true),
        ]));
        let snapshot_from = |map: &std::cell::RefCell<BTreeMap<String, bool>>| {
            let map = map.borrow();
            LaunchdProbeSnapshot {
                link_prod_label: link_prod_label.clone(),
                legacy_link_label: legacy_link_label.clone(),
                supervisor_label: supervisor_label.clone(),
                mcp_loaded: map.get(&paths.service_label).copied(),
                watchdog_loaded: map.get(&paths.watchdog_label).copied(),
                health_watchdog_loaded: map.get(&paths.health_watchdog_label).copied(),
                link_loaded: map.get(&link_prod_label).copied(),
                legacy_link_loaded: map.get(&legacy_link_label).copied(),
                supervisor_loaded: map.get(&supervisor_label).copied(),
            }
        };

        // 1. Loaded without plist fails closed.
        let missing_plist_err = capture_topology_backup(
            &paths,
            &snapshot_from(&loaded_map),
            &initial.generation_id,
            false,
        )
        .err()
        .unwrap();
        assert!(missing_plist_err.contains("without an inspectable plist"));

        // 2. Foreign/unowned health-watchdog plist fails closed.
        let foreign_hw = super::super::tests::watchdog_plist_bytes(
            &paths.health_watchdog_label,
            "/tmp/foreign-agent.sh",
        );
        atomic_write_fsynced(&paths.health_watchdog_plist, &foreign_hw, 0o600).unwrap();
        let foreign_err = capture_topology_backup(
            &paths,
            &snapshot_from(&loaded_map),
            &initial.generation_id,
            false,
        )
        .err()
        .unwrap();
        assert!(foreign_err.contains("not owned by herdr-mcp"));

        // 3. Valid owned health-watchdog plist is captured in preflight & backup.
        atomic_write_fsynced(&paths.health_watchdog_plist, &health_watchdog_bytes, 0o600).unwrap();
        let launchd = snapshot_from(&loaded_map);
        launchd.require_all_known().unwrap();

        let probes = SingleHostLiveProbes {
            mcp_loaded: launchd.mcp_loaded,
            mcp_running: Some(true),
            link_loaded: launchd.link_loaded,
            supervisor_loaded: launchd.supervisor_loaded,
            ..SingleHostLiveProbes::default()
        };
        let inventory = preflight::capture_preflight_inventory_with_health_watchdog(
            &paths.home,
            &paths.config_dir,
            &paths.instance,
            None,
            &probes,
            launchd.watchdog_loaded,
            launchd.health_watchdog_loaded,
            1_700_000_000_000,
        );
        assert!(
            inventory.preflight_ok,
            "unexpected preflight issues: {:?}",
            inventory.preflight_issues
        );
        let hw_inv = inventory.health_watchdog_plist.as_ref().unwrap();
        assert!(hw_inv.present);
        assert_eq!(hw_inv.loaded, Some(true));
        assert_eq!(
            hw_inv.sha256.as_deref(),
            Some(sha256_hex(&health_watchdog_bytes).as_str())
        );

        let backup =
            capture_topology_backup(&paths, &launchd, &initial.generation_id, false).unwrap();
        assert_eq!(
            backup.health_watchdog_plist.as_deref(),
            Some(health_watchdog_bytes.as_slice())
        );
        assert!(backup.health_watchdog_was_loaded);

        let lease = ServiceMutationLease::acquire(&config).unwrap();
        let opened = migration_journal::executor::open_planned(
            &config,
            &lease,
            &initial.generation_id,
            &inventory,
            1_700_000_000_001,
        )
        .unwrap();
        let migration_id = opened.journal.migration_id.clone();
        write_forward_archive(&paths, &migration_id, &backup).unwrap();

        // 4. Cutover stops and removes health-watchdog along with other split sidecars.
        let mut stopped = Vec::new();
        let hw_stopped = retire_health_watchdog_in_cutover_with(
            &paths,
            launchd.health_watchdog_loaded,
            |label| loaded_map.borrow().get(label).copied(),
            |label| {
                stopped.push(label.to_owned());
                loaded_map.borrow_mut().insert(label.to_owned(), false);
                Ok(Some(7001))
            },
        )
        .unwrap();
        assert!(hw_stopped);
        assert_eq!(stopped, vec![paths.health_watchdog_label.clone()]);
        stop_split_topology_with(
            &paths,
            &launchd,
            |label| loaded_map.borrow().get(label).copied(),
            |label| {
                stopped.push(label.to_owned());
                loaded_map.borrow_mut().insert(label.to_owned(), false);
                Ok(Some(7002))
            },
        )
        .unwrap();
        remove_regular_file(&paths.health_watchdog_plist).unwrap();
        remove_regular_file(&link_prod_plist).unwrap();
        remove_regular_file(&supervisor_plist).unwrap();
        let host_plist =
            encode_service_plist_for_layout(&paths, &server_env, ServiceLayout::SingleHostV1)
                .unwrap();
        atomic_write_fsynced(&paths.plist, &host_plist, 0o600).unwrap();
        loaded_map
            .borrow_mut()
            .insert(paths.service_label.clone(), true);
        assert!(!paths.health_watchdog_plist.exists());
        assert!(!loaded_map.borrow()[&paths.health_watchdog_label]);

        // 5. Pre-commit abort restore brings health-watchdog plist and loaded state back byte-for-byte.
        restore_topology_artifacts(&paths, &launchd, &backup).unwrap();
        let mut bootstrapped = Vec::new();
        start_topology_services_with(
            &paths,
            &launchd,
            &backup,
            |label| loaded_map.borrow().get(label).copied(),
            |plist, label| {
                assert!(plist.is_file());
                bootstrapped.push(label.to_owned());
                loaded_map.borrow_mut().insert(label.to_owned(), true);
                Ok(())
            },
            |_, _, _| Ok(()),
            |_| Ok(()),
        )
        .unwrap();
        assert!(bootstrapped.contains(&paths.health_watchdog_label));
        verify_topology_matches_backup_with(&paths, &launchd, &backup, |label| {
            loaded_map.borrow().get(label).copied()
        })
        .unwrap();
        assert_eq!(
            fs::read(&paths.health_watchdog_plist).unwrap(),
            health_watchdog_bytes
        );

        // 6. Post-commit reverse loads health-watchdog from forward archive and restores it byte-for-byte.
        stop_split_topology_with(
            &paths,
            &launchd,
            |label| loaded_map.borrow().get(label).copied(),
            |label| {
                loaded_map.borrow_mut().insert(label.to_owned(), false);
                Ok(None)
            },
        )
        .unwrap();
        remove_regular_file(&paths.health_watchdog_plist).unwrap();
        remove_regular_file(&link_prod_plist).unwrap();
        remove_regular_file(&supervisor_plist).unwrap();
        atomic_write_fsynced(&paths.plist, &host_plist, 0o600).unwrap();
        loaded_map
            .borrow_mut()
            .insert(paths.service_label.clone(), true);

        let split_backup = load_forward_split_backup(&paths, &opened).unwrap();
        assert_eq!(
            split_backup.health_watchdog_plist.as_deref(),
            Some(health_watchdog_bytes.as_slice())
        );
        assert!(split_backup.health_watchdog_was_loaded);

        restore_topology_artifacts(&paths, &launchd, &split_backup).unwrap();
        start_topology_services_with(
            &paths,
            &launchd,
            &split_backup,
            |label| loaded_map.borrow().get(label).copied(),
            |_, label| {
                loaded_map.borrow_mut().insert(label.to_owned(), true);
                Ok(())
            },
            |_, _, _| Ok(()),
            |_| Ok(()),
        )
        .unwrap();
        verify_topology_matches_backup_with(&paths, &launchd, &split_backup, |label| {
            loaded_map.borrow().get(label).copied()
        })
        .unwrap();
        let hashes_after = collect_plist_hashes_after(&paths, &launchd);
        assert_eq!(hashes_after, split_backup.plist_hashes_before);

        // 7. Failed reverse recovery stops split (including health-watchdog) and restores single-host cleanly.
        let host_launchd = LaunchdProbeSnapshot {
            mcp_loaded: Some(true),
            watchdog_loaded: Some(false),
            health_watchdog_loaded: Some(false),
            link_loaded: Some(false),
            legacy_link_loaded: Some(false),
            supervisor_loaded: Some(false),
            link_prod_label: link_prod_label.clone(),
            legacy_link_label: legacy_link_label.clone(),
            supervisor_label: supervisor_label.clone(),
        };
        remove_regular_file(&paths.health_watchdog_plist).unwrap();
        atomic_write_fsynced(&paths.plist, &host_plist, 0o600).unwrap();
        let host_backup =
            capture_topology_backup(&paths, &host_launchd, &initial.generation_id, true).unwrap();
        // Simulate split already started before failure checkpoint.
        atomic_write_fsynced(&paths.plist, &server_plist, 0o600).unwrap();
        atomic_write_fsynced(&paths.health_watchdog_plist, &health_watchdog_bytes, 0o600).unwrap();
        loaded_map
            .borrow_mut()
            .insert(paths.health_watchdog_label.clone(), true);
        stop_split_topology_with(
            &paths,
            &launchd,
            |label| loaded_map.borrow().get(label).copied(),
            |label| {
                loaded_map.borrow_mut().insert(label.to_owned(), false);
                Ok(None)
            },
        )
        .unwrap();
        restore_topology_artifacts(&paths, &host_launchd, &host_backup).unwrap();
        start_topology_services_with(
            &paths,
            &host_launchd,
            &host_backup,
            |label| loaded_map.borrow().get(label).copied(),
            |_, label| {
                loaded_map.borrow_mut().insert(label.to_owned(), true);
                Ok(())
            },
            |_, _, _| Ok(()),
            |_| Ok(()),
        )
        .unwrap();
        verify_topology_matches_backup_with(&paths, &host_launchd, &host_backup, |label| {
            loaded_map.borrow().get(label).copied()
        })
        .unwrap();
        assert!(!paths.health_watchdog_plist.exists());
        assert!(!loaded_map.borrow()[&paths.health_watchdog_label]);

        drop(lease);
        fs::remove_dir_all(root).unwrap();
    }
}
